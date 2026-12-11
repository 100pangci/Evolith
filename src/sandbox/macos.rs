// SPDX-License-Identifier: MPL-2.0
//! Seatbelt compatibility backend. sandbox-exec is deprecated, so capability
//! probes are mandatory; missing support never falls back to host execution.
use super::Output;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const SANDBOX: &str = "/usr/bin/sandbox-exec";
const MAX_OUTPUT: usize = 32768;
const MEMORY_BUDGET: u64 = 512 * 1024 * 1024;

fn task_info(pid: libc::pid_t) -> std::io::Result<libc::proc_taskinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

async fn memory_watch(pid: libc::pid_t) -> Result<()> {
    loop {
        match task_info(pid) {
            Ok(info) => ensure!(
                info.pti_resident_size <= MEMORY_BUDGET,
                "macOS sandbox exceeded resident memory budget"
            ),
            // The child may have exited between the wait and a sampling tick.
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                std::future::pending::<()>().await;
            }
            Err(err) => return Err(err).context("cannot monitor sandbox memory"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[derive(Deserialize)]
struct Python {
    executable: PathBuf,
    prefix: PathBuf,
    stdlib: PathBuf,
    platstdlib: PathBuf,
    libdir: Option<PathBuf>,
    library: Option<String>,
    #[serde(default)]
    startup_virtual_size: u64,
}

fn python() -> Result<Python> {
    let executable = std::env::var_os("EVOLITH_SANDBOX_PYTHON")
        .map(PathBuf::from)
        .unwrap_or(crate::platform::python()?);
    use std::io::{BufRead, BufReader};
    // Measure the actual interpreter image, not just the pre-exec Rust image:
    // dyld/shared-cache reservations may differ after exec.
    let mut child=std::process::Command::new(executable).args(["-I", "-S", "-c", "import json,sys,sysconfig; print(json.dumps(dict(executable=sys.executable,prefix=sys.base_prefix,stdlib=sysconfig.get_path('stdlib'),platstdlib=sysconfig.get_path('platstdlib'),libdir=sysconfig.get_config_var('LIBDIR'),library=sysconfig.get_config_var('LDLIBRARY'))),flush=True); sys.stdin.read(1)"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let result = (|| -> Result<Python> {
        let mut stdout = BufReader::new(child.stdout.take().context("missing interpreter stdout")?);
        let mut line = String::new();
        ensure!(
            stdout.read_line(&mut line)? > 0 && line.len() < 16384,
            "cannot locate native Python runtime"
        );
        let mut python: Python = serde_json::from_str(&line)?;
        python.startup_virtual_size = task_info(child.id() as libc::pid_t)?.pti_virtual_size;
        Ok(python)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let mut python = result?;
    python.executable = python.executable.canonicalize()?;
    python.prefix = python.prefix.canonicalize()?;
    python.stdlib = python.stdlib.canonicalize()?;
    python.platstdlib = python.platstdlib.canonicalize()?;
    Ok(python)
}

fn policy(writable: bool, python: &Python) -> (String, Vec<(String, PathBuf)>) {
    let mut parameters = vec![
        ("PYTHON".into(), python.executable.clone()),
        ("STDLIB".into(), python.stdlib.clone()),
        ("PLATSTDLIB".into(), python.platstdlib.clone()),
    ];
    let mut profile = String::from(
        r#"(version 1)
(deny default)
(deny network*)
(deny process-fork)
(allow sysctl-read)
(allow process-exec (literal (param "PYTHON")) (subpath "/usr/bin") (subpath "/bin") (subpath (param "WORKSPACE")))
(allow file-read* file-map-executable (subpath "/System/Library") (subpath "/usr/lib") (subpath "/usr/bin") (subpath "/bin") (subpath "/private/var/db/dyld") (subpath "/private/var/db/timezone") (literal "/dev/null") (literal "/dev/urandom") (literal "/dev/random") (literal (param "PYTHON")) (subpath (param "STDLIB")) (subpath (param "PLATSTDLIB")) (subpath (param "WORKSPACE")) (subpath (param "SCRATCH")))
(allow file-write* (subpath (param "SCRATCH")) (literal "/dev/null"))
"#,
    );
    // Python.org framework builds require their framework binary and resources.
    // Never allow a broad /usr/local, /opt, /Library or home prefix.
    if python
        .prefix
        .to_string_lossy()
        .contains("/Python.framework/Versions/")
    {
        parameters.push(("FRAMEWORK".into(), python.prefix.clone()));
        profile
            .push_str("(allow file-read* file-map-executable (subpath (param \"FRAMEWORK\")))\n");
    }
    if let (Some(dir), Some(lib)) = (&python.libdir, &python.library) {
        if let Ok(path) = dir.join(lib).canonicalize() {
            parameters.push(("PYLIB".into(), path));
            profile
                .push_str("(allow file-read* file-map-executable (literal (param \"PYLIB\")))\n");
        }
    }
    if writable {
        profile.push_str("(allow file-write* (subpath (param \"WORKSPACE\")))\n");
    }
    (profile, parameters)
}

async fn capture(mut stream: impl AsyncRead + Unpin) -> std::io::Result<(String, bool)> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 4096];
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        let keep = n.min(MAX_OUTPUT - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= keep != n;
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

async fn run(
    workspace: &Path,
    argv: &[String],
    stdin: &[u8],
    writable: bool,
    timeout: Duration,
    python: &Python,
) -> Result<Output> {
    ensure!(
        Path::new(SANDBOX).is_file(),
        "macOS Seatbelt compatibility launcher unavailable"
    );
    ensure!(
        !argv.is_empty() && argv.len() <= 128 && argv.iter().all(|arg| arg.len() <= 8192),
        "invalid argv"
    );
    let workspace = workspace.canonicalize()?;
    for path in [Path::new("/System"), Path::new("/usr"), Path::new("/bin")] {
        ensure!(
            !workspace.starts_with(path) && !path.starts_with(&workspace),
            "workspace overlaps trusted system toolchain"
        );
    }
    for path in [&python.executable, &python.stdlib, &python.platstdlib] {
        ensure!(
            !path.starts_with(&workspace) && !workspace.starts_with(path),
            "workspace overlaps trusted Python runtime"
        );
    }
    // Reject links that could expose content outside the authorized workspace.
    for (count, entry) in walkdir::WalkDir::new(&workspace)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .enumerate()
    {
        ensure!(count < 5000, "sandbox workspace entry limit exceeded");
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        ensure!(
            !crate::platform::is_link(&meta)
                && (meta.is_dir()
                    || (meta.is_file()
                        && crate::platform::single_link(&crate::platform::open_regular(
                            entry.path()
                        )?)?)),
            "sandbox workspace contains a link or special file"
        );
    }
    let temp = tempfile::tempdir()?;
    let scratch = temp.path().canonicalize()?;
    let (profile, mut parameters) = policy(writable, python);
    parameters.extend([
        ("WORKSPACE".into(), workspace.clone()),
        ("SCRATCH".into(), scratch.clone()),
    ]);
    let mut command = Command::new(SANDBOX);
    command
        .env_clear()
        .kill_on_drop(true)
        .current_dir(&workspace)
        .env("HOME", &scratch)
        .env("TMPDIR", &scratch)
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "en_US.UTF-8")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    for (name, value) in parameters {
        command.args([
            "-D",
            &format!(
                "{}={}",
                name,
                value.to_str().context("non-UTF-8 sandbox path")?
            ),
        ]);
    }
    command.args(["-p", &profile]);
    if matches!(argv[0].as_str(), "python" | "python3" | "/usr/bin/python3") {
        command.arg(&python.executable);
    } else if Path::new(&argv[0]).is_absolute() {
        command.arg(&argv[0]);
    } else if argv[0].contains('/') {
        command.arg(workspace.join(&argv[0]));
    } else {
        command.arg(Path::new("/usr/bin").join(&argv[0]));
    }
    command
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let interpreter_reservation =
        if matches!(argv[0].as_str(), "python" | "python3" | "/usr/bin/python3") {
            python.startup_virtual_size
        } else {
            0
        };
    unsafe {
        command.pre_exec(move || {
            // Darwin reserves a large VM region at process startup (particularly
            // arm64). An absolute 512 MiB RLIMIT_AS is rejected by the kernel.
            // Limit additional address space and independently monitor RSS.
            let baseline = task_info(libc::getpid())?
                .pti_virtual_size
                .max(interpreter_reservation);
            let address_limit = baseline
                .checked_add(MEMORY_BUDGET)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            for (resource, maximum) in [
                (libc::RLIMIT_CPU, 15),
                (libc::RLIMIT_FSIZE, 8 * 1024 * 1024),
                (libc::RLIMIT_NOFILE, 64),
                (libc::RLIMIT_CORE, 0),
                (libc::RLIMIT_AS, address_limit),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: maximum,
                    rlim_max: maximum,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("cannot launch macOS Seatbelt sandbox")?;
    let pid = child.id().context("missing sandbox process ID")? as libc::pid_t;
    let mut input = child.stdin.take().context("missing sandbox stdin")?;
    let stdout = child.stdout.take().context("missing sandbox stdout")?;
    let stderr = child.stderr.take().context("missing sandbox stderr")?;
    let write = async {
        let result = input.write_all(stdin).await;
        drop(input);
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let (status, (stdout, out_cut), (stderr, err_cut), ()) =
        match tokio::time::timeout(timeout, async {
            tokio::select! {
                biased;
                result = async { tokio::try_join!(child.wait(), capture(stdout), capture(stderr), write).map_err(anyhow::Error::from) } => result,
                watch = memory_watch(pid) => {
                    watch?;
                    anyhow::bail!("macOS sandbox memory monitor stopped unexpectedly")
                }
            }
        })
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => {
                let _ = child.kill().await;
                return Err(err);
            }
            Err(_) => {
                let _ = child.kill().await;
                anyhow::bail!("sandbox command timed out");
            }
        };
    use std::os::unix::process::ExitStatusExt;
    if let Some(signal) = status.signal() {
        anyhow::bail!("macOS isolated command terminated by signal {signal} (stderr: {stderr})");
    }
    Ok(Output {
        code: status.code(),
        stdout,
        stderr,
        truncated: out_cut || err_cut,
    })
}

async fn verified_python() -> Result<&'static Python> {
    static VERIFIED: tokio::sync::OnceCell<Python> = tokio::sync::OnceCell::const_new();
    VERIFIED
        .get_or_try_init(|| async {
            let python = tokio::task::spawn_blocking(python).await??;
            let root = tempfile::tempdir()?;
            let work = root.path().join("work");
            std::fs::create_dir(&work)?;
            std::fs::write(work.join("allowed.txt"), "allowed")?;
            let secret = root.path().join("outside.txt");
            std::fs::write(&secret, "secret")?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let code = r#"import os,sys,pathlib,socket,subprocess
assert pathlib.Path('allowed.txt').read_text() == 'allowed'
assert 'HARNESS_API_KEY' not in os.environ
try: pathlib.Path(sys.argv[1]).read_text()
except OSError: pass
else: raise RuntimeError('host file readable')
try: pathlib.Path('allowed.txt').write_text('modified')
except OSError: pass
else: raise RuntimeError('readonly workspace writable')
try: socket.create_connection(('127.0.0.1', int(sys.argv[2])), timeout=1)
except OSError: pass
else: raise RuntimeError('network accessible')
try: pid = os.fork()
except OSError: pass
else:
    if pid == 0: os._exit(1)
    os.waitpid(pid, 0)
    raise RuntimeError('process fork available')
try: subprocess.run([sys.executable,'-c','pass'],check=True)
except OSError: pass
else: raise RuntimeError('subprocess creation available')
print('isolated')"#;
            let argv = vec![
                "python3".into(),
                "-I".into(),
                "-S".into(),
                "-c".into(),
                code.into(),
                secret.to_string_lossy().into_owned(),
                listener.local_addr()?.port().to_string(),
            ];
            let result = run(&work, &argv, &[], false, Duration::from_secs(8), &python).await?;
            ensure!(
                result.code == Some(0) && result.stdout.trim() == "isolated",
                "required macOS isolation probe failed: {}",
                result.stderr
            );
            Ok::<Python, anyhow::Error>(python)
        })
        .await
}

pub async fn execute(
    workspace: &Path,
    argv: &[String],
    stdin: &[u8],
    writable: bool,
    timeout: Duration,
) -> Result<Output> {
    run(
        workspace,
        argv,
        stdin,
        writable,
        timeout,
        verified_python().await?,
    )
    .await
}
