// SPDX-License-Identifier: MPL-2.0
//! Host-specific primitives. Security-sensitive callers must not silently fall back.
use anyhow::{ensure, Context, Result};
use std::fs::{self, File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub mod windows;

pub fn private_options(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !is_link(&metadata),
        "invalid state directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "state directory must be owned by the current user"
        );
        if metadata.mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(windows)]
    windows::directory_acl(path, None)?;
    Ok(())
}

pub fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Includes junctions and other reparse points, not only symlinks.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(unix)]
    {
        metadata.is_symlink()
    }
}

pub fn normal_component(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    #[cfg(windows)]
    {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if name.contains(':')
            || name.ends_with(['.', ' '])
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit()
        {
            return false;
        }
    }
    !name.is_empty()
}

pub fn open_regular(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    options.open(path)
}

pub fn single_link(file: &File) -> Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.nlink() == 1)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        windows::check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
        Ok(info.nNumberOfLinks == 1)
    }
}

pub fn mode(metadata: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(windows)]
    {
        if metadata.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

pub fn set_mode(file: &File, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        file.set_permissions(permissions)?;
    }
    Ok(())
}

pub fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(windows)]
    let _ = path; // Windows replacement uses the OS rename operation, not POSIX directory fsync.
    Ok(())
}

pub fn state_base() -> Result<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_STATE_HOME") {
        return Ok(base.into());
    }
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .context("set EVOLITH_STATE_DIR or LOCALAPPDATA");
    #[cfg(unix)]
    return std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/state"))
        .context("set EVOLITH_STATE_DIR or HOME");
}

pub fn python() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("EVOLITH_PYTHON") {
        return Ok(path.into());
    }
    let executable = std::env::current_exe()?;
    let root = executable
        .parent()
        .context("missing executable directory")?;
    let bundled = root.join(if cfg!(windows) {
        "python/python.exe"
    } else {
        "python/bin/python3"
    });
    if bundled.is_file() {
        return Ok(bundled);
    }
    Ok(PathBuf::from(if cfg!(windows) {
        "python.exe"
    } else {
        "python3"
    }))
}

pub async fn termination_signal() -> Result<()> {
    #[cfg(unix)]
    {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?
            .recv()
            .await;
        Ok(())
    }
    #[cfg(windows)]
    {
        tokio::signal::windows::ctrl_break()?.recv().await;
        Ok(())
    }
}

/// Run the existing optimizer even with Windows embeddable Python's isolated sys.path.
pub const OPTIMIZER_BOOTSTRAP: &str = "import runpy,sys,os; p=sys.argv.pop(1); sys.argv[0]=p; sys.path.insert(0,os.path.dirname(p)); runpy.run_path(p,run_name='__main__')";
