// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::io::{Seek, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_OUTPUT: usize = 32768;

#[derive(Serialize)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

fn filter() -> Result<std::fs::File> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;

    const LD_ABS: u16 = 0x20;
    const JEQ: u16 = 0x15;
    const JGE: u16 = 0x35;
    const RET: u16 = 0x06;
    const KILL: u32 = 0x80000000;
    const DENY: u32 = 0x00050000 | libc::EPERM as u32;
    const ALLOW: u32 = 0x7fff0000;
    let mut file = tempfile::tempfile()?;
    let mut emit = |code: u16, jt: u8, jf: u8, k: u32| -> Result<()> {
        file.write_all(&code.to_ne_bytes())?;
        file.write_all(&[jt, jf])?;
        file.write_all(&k.to_ne_bytes())?;
        Ok(())
    };
    emit(LD_ABS, 0, 0, 4)?;
    emit(JEQ, 1, 0, ARCH)?;
    emit(RET, 0, 0, KILL)?;
    emit(LD_ABS, 0, 0, 0)?;
    emit(JGE, 0, 1, 0x40000000)?;
    emit(RET, 0, 0, KILL)?;
    for syscall in [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ] {
        emit(JEQ, 0, 1, syscall as u32)?;
        emit(RET, 0, 0, DENY)?;
    }
    emit(RET, 0, 0, ALLOW)?;
    file.rewind()?;
    Ok(file)
}

async fn captured(mut stream: impl AsyncRead + Unpin) -> std::io::Result<(String, bool)> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 4096];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let keep = read.min(MAX_OUTPUT - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= read != keep;
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

pub async fn execute(
    workspace: &Path,
    argv: &[String],
    stdin: &[u8],
    writable: bool,
    timeout: Duration,
) -> Result<Output> {
    ensure!(
        !argv.is_empty() && argv.len() <= 128 && argv.iter().all(|arg| arg.len() <= 8192),
        "invalid argv"
    );
    ensure!(
        !workspace.starts_with("/usr") && !workspace.starts_with("/bin"),
        "workspace overlaps sandbox toolchain"
    );
    let filter = filter()?;
    let fd = filter.as_raw_fd();
    let mut command = Command::new("/usr/bin/bwrap");
    command
        .env_clear()
        .kill_on_drop(true)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--size",
            "67108864",
            "--tmpfs",
            "/tmp",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "LC_ALL",
            "C.UTF-8",
            "--setenv",
            "PYTHONDONTWRITEBYTECODE",
            "1",
            "--seccomp",
            &fd.to_string(),
            if writable { "--bind" } else { "--ro-bind" },
        ])
        .arg(workspace)
        .args([
            "/work",
            "--chdir",
            "/work",
            "--",
            "/usr/bin/prlimit",
            "--as=536870912",
            "--fsize=8388608",
            "--nofile=64",
            "--cpu=15",
            "--core=0",
            "--",
        ])
        .args(argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Only the filter descriptor is deliberately inherited across exec.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("could not launch Bubblewrap")?;
    let mut input = child.stdin.take().context("sandbox stdin")?;
    let stdout = child.stdout.take().context("sandbox stdout")?;
    let stderr = child.stderr.take().context("sandbox stderr")?;
    let write = async {
        let result = input.write_all(stdin).await;
        drop(input);
        match result {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let (status, (stdout, out_cut), (stderr, err_cut), ()) =
        match tokio::time::timeout(timeout, async {
            tokio::try_join!(child.wait(), captured(stdout), captured(stderr), write)
        })
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                let _ = child.kill().await;
                anyhow::bail!("sandbox command timed out");
            }
        };
    Ok(Output {
        code: status.code(),
        stdout,
        stderr,
        truncated: out_cut || err_cut,
    })
}
