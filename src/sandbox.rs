// SPDX-License-Identifier: MPL-2.0
use serde::Serialize;

#[derive(Serialize)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::execute;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::execute;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::execute;

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub async fn execute(
    _workspace: &std::path::Path,
    _argv: &[String],
    _stdin: &[u8],
    _writable: bool,
    _timeout: std::time::Duration,
) -> anyhow::Result<Output> {
    anyhow::bail!("required native sandbox is unavailable on {}; command execution and isolated experiments are blocked", std::env::consts::OS)
}

pub fn backend() -> &'static str {
    if cfg!(target_os = "linux") {
        "bubblewrap-seccomp"
    } else if cfg!(target_os = "windows") {
        "windows-lpac-job"
    } else if cfg!(target_os = "macos") {
        "macos-seatbelt-compat"
    } else {
        "unavailable"
    }
}
