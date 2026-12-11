// SPDX-License-Identifier: MPL-2.0
//! Native LPAC launch, with a suspended process assigned to a kill-on-close Job.
//! Work is staged rather than changing ACLs on the user's actual project.
use super::Output;
use crate::platform::{
    self,
    windows::{check, directory_acl, handle},
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::ConvertSidToStringSidW, Isolation::*, *},
    Storage::FileSystem::*,
    System::{
        Com::CoTaskMemFree, JobObjects::*, Pipes::*, Threading::*,
        WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
    },
};

const MAX_TREE: usize = 5000;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const READ_EXEC: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const MODIFY: u32 = READ_EXEC | FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD;

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

struct Profile {
    name: Vec<u16>,
    sid: PSID,
}
impl Profile {
    fn new() -> Result<Self> {
        let random = tempfile::Builder::new().prefix("evolith").tempdir()?;
        let name = wide(random.path().file_name().context("missing profile name")?);
        let label = wide("Evolith isolated command");
        let mut sid = null_mut();
        let result = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                label.as_ptr(),
                label.as_ptr(),
                null(),
                0,
                &mut sid,
            )
        };
        ensure!(
            result == 0 && !sid.is_null(),
            "cannot create AppContainer profile: HRESULT {result:#x}"
        );
        Ok(Self { name, sid })
    }

    fn folder(&self) -> Result<PathBuf> {
        unsafe {
            let mut sid = null_mut();
            check(ConvertSidToStringSidW(self.sid, &mut sid))?;
            let mut folder = null_mut();
            let result = GetAppContainerFolderPath(sid, &mut folder);
            LocalFree(sid.cast());
            ensure!(
                result == 0 && !folder.is_null(),
                "cannot locate LPAC data folder: HRESULT {result:#x}"
            );
            let length = (0..).find(|&i| *folder.add(i) == 0).unwrap();
            let path = PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(
                folder, length,
            )));
            CoTaskMemFree(folder.cast());
            ensure!(path.is_absolute(), "invalid LPAC data folder");
            Ok(path)
        }
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        unsafe {
            DeleteAppContainerProfile(self.name.as_ptr());
            FreeSid(self.sid);
        }
    }
}

#[derive(PartialEq, Eq)]
enum Entry {
    Dir,
    File(Vec<u8>),
}
type Tree = BTreeMap<PathBuf, Entry>;

fn tree(root: &Path) -> Result<Tree> {
    let mut result = Tree::new();
    let mut total = 0;
    for (count, entry) in walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .enumerate()
    {
        ensure!(count < MAX_TREE, "sandbox workspace entry limit exceeded");
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            !platform::is_link(&meta),
            "reparse points are not allowed in isolated workspace: {}",
            path.display()
        );
        let relative = path.strip_prefix(root)?.to_owned();
        ensure!(
            relative
                .components()
                .all(|c| matches!(c, Component::Normal(name) if platform::normal_component(name))),
            "invalid sandbox path"
        );
        let item = if meta.is_dir() {
            Entry::Dir
        } else {
            let file = platform::open_regular(path)?;
            ensure!(
                platform::single_link(&file)?,
                "hard links and special files are forbidden in isolated workspace"
            );
            ensure!(meta.len() <= MAX_BYTES as u64, "sandbox file exceeds limit");
            let mut bytes = Vec::new();
            file.take((MAX_BYTES - total + 1) as u64)
                .read_to_end(&mut bytes)?;
            total += bytes.len();
            ensure!(total <= MAX_BYTES, "sandbox workspace byte limit exceeded");
            Entry::File(bytes)
        };
        result.insert(relative, item);
    }
    Ok(result)
}

fn materialize(root: &Path, snapshot: &Tree) -> Result<()> {
    for (name, entry) in snapshot {
        let path = root.join(name);
        match entry {
            Entry::Dir => fs::create_dir(&path)?,
            Entry::File(bytes) => fs::write(path, bytes)?,
        }
    }
    Ok(())
}

fn apply(root: &Path, before: &Tree, after: &Tree) -> Result<()> {
    ensure!(
        &tree(root)? == before,
        "host workspace changed while isolated command ran; refusing to overwrite"
    );
    // Reject case-only renames instead of conflating two names on NTFS.
    let folded: BTreeMap<_, _> = before
        .keys()
        .map(|name| (name.to_string_lossy().to_lowercase(), name))
        .collect();
    for name in after.keys() {
        if let Some(old) = folded.get(&name.to_string_lossy().to_lowercase()) {
            ensure!(*old == name, "case-only sandbox rename is not supported");
        }
    }
    // Reject file/directory kind changes: callers can perform them as separate commands.
    for (name, old) in before {
        if let Some(new) = after.get(name) {
            ensure!(
                std::mem::discriminant(old) == std::mem::discriminant(new),
                "sandbox changed file type: {}",
                name.display()
            );
        }
    }
    for (name, entry) in after {
        if before.get(name) == Some(entry) {
            continue;
        }
        let path = root.join(name);
        match entry {
            Entry::Dir => fs::create_dir(&path)?,
            Entry::File(bytes) => {
                let mut file =
                    tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
                file.write_all(bytes)?;
                if path.exists() {
                    file.as_file()
                        .set_permissions(fs::metadata(&path)?.permissions())?;
                }
                file.as_file().sync_all()?;
                if before.contains_key(name) {
                    file.persist(&path)?;
                } else {
                    file.persist_noclobber(&path)?;
                }
            }
        }
    }
    for (name, entry) in before.iter().rev() {
        if !after.contains_key(name) {
            match entry {
                Entry::Dir => fs::remove_dir(root.join(name))?,
                Entry::File(_) => fs::remove_file(root.join(name))?,
            }
        }
    }
    Ok(())
}

fn low_integrity(path: &Path, system: &Path) -> Result<()> {
    let result = std::process::Command::new(system.join("System32/icacls.exe"))
        .arg(path)
        .args(["/setintegritylevel", "(OI)(CI)L", "/Q"])
        .output()?;
    ensure!(
        result.status.success(),
        "cannot set low integrity workspace: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn pipe(child_reads: bool) -> Result<(OwnedHandle, OwnedHandle)> {
    unsafe {
        let mut read = null_mut();
        let mut write = null_mut();
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        check(CreatePipe(&mut read, &mut write, &sa, 0))?;
        let read = handle(read)?;
        let write = handle(write)?;
        let (child, parent) = if child_reads {
            (read, write)
        } else {
            (write, read)
        };
        check(SetHandleInformation(
            parent.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            0,
        ))?;
        Ok((child, parent))
    }
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

fn attribute<T>(list: &Attributes, key: u32, value: &T) -> Result<()> {
    unsafe {
        check(UpdateProcThreadAttribute(
            list.0,
            0,
            key as usize,
            (value as *const T).cast(),
            size_of::<T>(),
            null_mut(),
            null(),
        ))
    }
}

fn quote(value: &str) -> String {
    // CommandLineToArgvW / MSVC CRT quoting; arguments never pass through a shell.
    let mut result = String::from("\"");
    let mut slashes = 0;
    for c in value.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                result.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                result.push(c);
                slashes = 0;
            }
            _ => {
                result.extend(std::iter::repeat_n('\\', slashes));
                result.push(c);
                slashes = 0;
            }
        }
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

fn captured(handle: OwnedHandle) -> Result<(String, bool)> {
    let mut file = File::from(handle);
    let mut buf = [0; 4096];
    let mut bytes = Vec::new();
    let mut cut = false;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let keep = n.min(32768 - bytes.len());
        bytes.extend_from_slice(&buf[..keep]);
        cut |= keep < n;
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), cut))
}

// Verify the real suspended process token, not just the requested flags.
fn isolated_token(process: HANDLE) -> Result<()> {
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
        let token = handle(token)?;
        let mut is_container = 0u32;
        let mut size = 0;
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&mut is_container as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut size,
        ))?;
        ensure!(
            is_container == 1,
            "child did not receive an AppContainer token"
        );
        GetTokenInformation(
            token.as_raw_handle(),
            TokenCapabilities,
            null_mut(),
            0,
            &mut size,
        );
        ensure!(
            size >= size_of::<u32>() as u32,
            "cannot inspect child token capabilities"
        );
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenCapabilities,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        ensure!(
            *buffer.as_ptr().cast::<u32>() == 0,
            "child received unexpected capabilities"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // native process launch requires all explicit handles and limits
fn spawn(
    profile: &Profile,
    exe: &Path,
    argv: &[String],
    cwd: &Path,
    scratch: &Path,
    python: &Path,
    system: &Path,
    stdin: &[u8],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Output> {
    let (in_child, in_parent) = pipe(true)?;
    let (out_child, out_parent) = pipe(false)?;
    let (err_child, err_parent) = pipe(false)?;
    let handles = [
        in_child.as_raw_handle(),
        out_child.as_raw_handle(),
        err_child.as_raw_handle(),
    ];
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: profile.sid,
        Capabilities: null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let policy = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let mut len = 0;
    unsafe {
        InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut len);
    }
    ensure!(len > 0, "cannot size Windows process attributes");
    let mut storage = vec![0usize; len.div_ceil(size_of::<usize>())];
    let ptr = storage.as_mut_ptr().cast();
    unsafe {
        check(InitializeProcThreadAttributeList(ptr, 3, 0, &mut len))?;
    }
    let attrs = Attributes(ptr);
    attribute(&attrs, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &caps)?;
    attribute(
        &attrs,
        PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
        &policy,
    )?;
    attribute(&attrs, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    let job = handle(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_TIME
        | JOB_OBJECT_LIMIT_PROCESS_TIME;
    limits.BasicLimitInformation.ActiveProcessLimit = 32;
    limits.BasicLimitInformation.PerJobUserTimeLimit = 15 * 10_000_000;
    limits.BasicLimitInformation.PerProcessUserTimeLimit = 15 * 10_000_000;
    limits.JobMemoryLimit = 512 * 1024 * 1024;
    unsafe {
        check(SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attrs.0;
    let mut info = PROCESS_INFORMATION::default();
    let mut command = wide(
        std::iter::once(quote(&exe.to_string_lossy()))
            .chain(argv.iter().map(|arg| quote(arg)))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut env = BTreeMap::new();
    for key in [
        "APPDATA",
        "HOME",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "USERPROFILE",
    ] {
        env.insert(key, scratch.to_string_lossy().to_string());
    }
    env.insert(
        "PATH",
        format!("{};{}", python.display(), system.join("System32").display()),
    );
    env.insert("SYSTEMROOT", system.to_string_lossy().to_string());
    env.insert("WINDIR", system.to_string_lossy().to_string());
    env.insert("PYTHONIOENCODING", "utf-8".into());
    env.insert("PYTHONDONTWRITEBYTECODE", "1".into());
    let mut environment: Vec<u16> = env
        .iter()
        .flat_map(|(k, v)| wide(format!("{k}={v}")))
        .collect();
    environment.push(0);
    unsafe {
        check(CreateProcessW(
            wide(exe).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            wide(cwd).as_ptr(),
            &startup.StartupInfo,
            &mut info,
        ))
        .context("LPAC launch failed")?;
    }
    let process = handle(info.hProcess)?;
    let thread = handle(info.hThread)?;
    // No model-supplied instruction can run before assignment to the Job.
    unsafe {
        if let Err(error) = check(AssignProcessToJobObject(
            job.as_raw_handle(),
            process.as_raw_handle(),
        )) {
            TerminateProcess(process.as_raw_handle(), 1);
            return Err(error.context("cannot assign LPAC to Job"));
        }
        isolated_token(process.as_raw_handle())?;
        ensure!(
            ResumeThread(thread.as_raw_handle()) != u32::MAX,
            "cannot resume isolated process"
        );
    }
    drop((in_child, out_child, err_child));
    std::thread::scope(|scope| {
        let out = scope.spawn(|| captured(out_parent));
        let err = scope.spawn(|| captured(err_parent));
        let input = scope.spawn(|| {
            let _ = File::from(in_parent).write_all(stdin);
        });
        let started = Instant::now();
        let status = loop {
            let wait = unsafe { WaitForSingleObject(process.as_raw_handle(), 25) };
            if wait == WAIT_OBJECT_0 {
                break Ok(());
            }
            if wait != WAIT_TIMEOUT {
                break Err(anyhow::anyhow!("failed waiting for isolated process"));
            }
            if cancel.load(Ordering::Acquire) || started.elapsed() >= timeout {
                break Err(anyhow::anyhow!("sandbox command cancelled or timed out"));
            }
        };
        let mut code = 0;
        let exit = unsafe { check(GetExitCodeProcess(process.as_raw_handle(), &mut code)) };
        // Terminate the entire job and wait for every descendant before inspecting staged files.
        let terminate = unsafe { check(TerminateJobObject(job.as_raw_handle(), 1)) };
        let closed = Instant::now();
        let drained = loop {
            let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            let result = unsafe {
                check(QueryInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    null_mut(),
                ))
            };
            if let Err(error) = result {
                break Err(error);
            }
            if accounting.ActiveProcesses == 0 {
                break Ok(());
            }
            if closed.elapsed() >= Duration::from_secs(3) {
                break Err(anyhow::anyhow!("isolated process tree did not terminate"));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(job);
        input
            .join()
            .map_err(|_| anyhow::anyhow!("stdin worker panicked"))?;
        let (stdout, out_cut) = out
            .join()
            .map_err(|_| anyhow::anyhow!("stdout worker panicked"))??;
        let (stderr, err_cut) = err
            .join()
            .map_err(|_| anyhow::anyhow!("stderr worker panicked"))??;
        status?;
        exit?;
        terminate?;
        drained?;
        Ok(Output {
            code: Some(code as i32),
            stdout,
            stderr,
            truncated: out_cut || err_cut,
        })
    })
}

fn run(
    workspace: &Path,
    argv: &[String],
    stdin: &[u8],
    writable: bool,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Output> {
    ensure!(
        !argv.is_empty()
            && argv.len() <= 128
            && argv
                .iter()
                .all(|arg| arg.len() <= 8192 && !arg.contains('\0')),
        "invalid argv"
    );
    let system = PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot missing")?);
    let profile = Profile::new()?;
    // Use the OS-managed package data directory rather than relying on
    // traversal of the host user's TEMP hierarchy by the restricted token.
    let folder = profile.folder()?;
    fs::create_dir_all(&folder)?;
    let temp = tempfile::tempdir_in(&folder)?;
    directory_acl(temp.path(), Some((profile.sid, READ_EXEC)))?;
    let work = temp.path().join("work");
    let scratch = temp.path().join("tmp");
    let python = temp.path().join("python");
    for (path, access) in [
        (&work, if writable { MODIFY } else { READ_EXEC }),
        (&scratch, MODIFY),
        (&python, READ_EXEC),
    ] {
        fs::create_dir(path)?;
        directory_acl(path, Some((profile.sid, access)))?;
        if access == MODIFY {
            low_integrity(path, &system)?;
        }
    }
    let source_python = std::env::var_os("EVOLITH_SANDBOX_PYTHON")
        .map(PathBuf::from)
        .unwrap_or(platform::python()?);
    ensure!(source_python.is_absolute() && source_python.is_file(), "Windows isolated commands require bundled native Python; set EVOLITH_SANDBOX_PYTHON to its python.exe");
    let python_root = source_python.parent().context("missing Python directory")?;
    ensure!(
        python_root
            .read_dir()?
            .any(|p| p.is_ok_and(|p| p.path().extension().is_some_and(|ext| ext == "_pth"))),
        "Windows sandbox requires an embeddable Python distribution"
    );
    materialize(&python, &tree(python_root)?)?;
    let before = tree(workspace)?;
    materialize(&work, &before)?;
    let program = &argv[0];
    let exe = if matches!(
        program.as_str(),
        "python" | "python3" | "python.exe" | "/usr/bin/python3"
    ) {
        python.join("python.exe")
    } else if Path::new(program)
        .components()
        .all(|c| matches!(c, Component::Normal(name) if platform::normal_component(name)))
        && program.to_ascii_lowercase().ends_with(".exe")
    {
        let local = work.join(program);
        if local.is_file() {
            local
        } else if Path::new(program).components().count() == 1 {
            system.join("System32").join(program)
        } else {
            bail!("sandbox executable not in workspace");
        }
    } else {
        bail!("sandbox executable must be native Python, a workspace .exe, or a System32 executable name");
    };
    ensure!(
        exe.is_file(),
        "sandbox executable unavailable: {}",
        exe.display()
    );
    let output = spawn(
        &profile,
        &exe,
        &argv[1..],
        &work,
        &scratch,
        &python,
        &system,
        stdin,
        timeout,
        cancel,
    )?;
    ensure!(!cancel.load(Ordering::Acquire), "sandbox command cancelled");
    let after = tree(&work)?;
    if writable {
        apply(workspace, &before, &after)?;
    } else {
        ensure!(before == after, "read-only sandbox workspace changed");
    }
    Ok(output)
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

// A fresh LPAC must deny host reads, network access, and read-only writes before
// any model-controlled code is launched. Missing OS capabilities fail closed.
async fn preflight() -> Result<()> {
    static VERIFIED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    VERIFIED
        .get_or_try_init(|| async {
            let root = tempfile::tempdir()?;
            let work = root.path().join("work");
            fs::create_dir(&work)?;
            fs::write(work.join("allowed.txt"), "allowed")?;
            let host = root.path().join("host-secret.txt");
            fs::write(&host, "not authorized")?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            let code = r#"import os,sys,socket,pathlib
assert pathlib.Path('allowed.txt').read_text() == 'allowed'
assert 'HARNESS_API_KEY' not in os.environ
try: pathlib.Path(sys.argv[1]).read_text()
except OSError: pass
else: raise RuntimeError('host file accessible')
try: pathlib.Path('allowed.txt').write_text('modified')
except OSError: pass
else: raise RuntimeError('read-only file was writable')
try: socket.create_connection(('127.0.0.1', int(sys.argv[2])), timeout=1)
except OSError: pass
else: raise RuntimeError('network accessible')
print('isolated')"#;
            let argv = vec![
                "python3".into(),
                "-I".into(),
                "-S".into(),
                "-c".into(),
                code.into(),
                host.to_string_lossy().into_owned(),
                port.to_string(),
            ];
            let result = tokio::task::spawn_blocking(move || {
                run(
                    &work,
                    &argv,
                    &[],
                    false,
                    Duration::from_secs(8),
                    &AtomicBool::new(false),
                )
            })
            .await??;
            ensure!(
                result.code == Some(0) && result.stdout.trim() == "isolated",
                "required LPAC preflight failed (exit={:?}, stdout={:?}, stderr={:?})",
                result.code.map(|code| format!("{:#010x}", code as u32)),
                result.stdout,
                result.stderr
            );
            drop((root, listener));
            Ok::<(), anyhow::Error>(())
        })
        .await?;
    Ok(())
}

pub async fn execute(
    workspace: &Path,
    argv: &[String],
    stdin: &[u8],
    writable: bool,
    timeout: Duration,
) -> Result<Output> {
    preflight().await?;
    let guard = Cancel(Arc::new(AtomicBool::new(false)));
    let cancel = guard.0.clone();
    let workspace = workspace.to_owned();
    let argv = argv.to_owned();
    let stdin = stdin.to_owned();
    tokio::task::spawn_blocking(move || run(&workspace, &argv, &stdin, writable, timeout, &cancel))
        .await?
}
