// SPDX-License-Identifier: MPL-2.0
//! Snapshot experiment state without workspaces or executables.
use anyhow::{ensure, Context, Result};
use clap::Args;
use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    output: PathBuf,
}
fn regular(path: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    Ok(metadata.is_file() && !crate::platform::is_link(&metadata))
}
fn folder(path: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    Ok(metadata.is_dir() && !crate::platform::is_link(&metadata))
}
fn sorted_paths(path: &Path) -> Result<Vec<PathBuf>> {
    let mut items = fs::read_dir(path)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    items.sort();
    Ok(items)
}
fn add(archive: &mut ZipWriter<&mut fs::File>, source: &Path, name: &Path) -> Result<()> {
    ensure!(regular(source)?, "not a regular export file");
    let mut input = crate::platform::open_regular(source)?;
    ensure!(
        crate::platform::single_link(&input)?,
        "hard linked export file"
    );
    let name = name
        .components()
        .map(|p| p.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    archive.start_file(
        name,
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o600),
    )?;
    io::copy(&mut input, archive)?;
    Ok(())
}
pub fn run(args: Options) -> Result<()> {
    let state = args.state.canonicalize()?;
    ensure!(state.is_dir(), "experiment state must be a directory");
    let mut roots = vec![state.clone()];
    for path in sorted_paths(&state)? {
        if folder(&path)? && regular(&path.join("suite.snapshot.json"))? {
            roots.push(path);
        }
    }
    let mut locks = Vec::new();
    for root in &roots {
        let name = if root.join("plan.json").is_file() && root.join("validation.sqlite3").is_file()
        {
            "run.lock"
        } else {
            "experiment.lock"
        };
        let path = root.join(name);
        ensure!(!path.exists() || regular(&path)?, "invalid experiment lock");
        let lock = crate::platform::private_options(&mut OpenOptions::new())
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        lock.try_lock_shared().context("experiment is running")?;
        locks.push(lock);
    }
    let parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut zip = ZipWriter::new(staged.as_file_mut());
        for root in &roots {
            let mut files = Vec::new();
            for name in [
                "experiment.json",
                "model.json",
                "genome.json",
                "suite.snapshot.json",
                "probe-report.json",
                "search-space.json",
                "frontier-plan.json",
                "report.json",
                "profile.json",
                "fingerprint.json",
                "generations.json",
                "control.json",
                "progress.json",
                "plan.json",
                "frozen.json",
            ] {
                let path = root.join(name);
                if regular(&path)? {
                    files.push(path);
                }
            }
            for path in sorted_paths(root)? {
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.starts_with("report-") && s.ends_with(".json"))
                    && regular(&path)?
                {
                    files.push(path);
                }
            }
            for name in ["genomes", "traces", "strategies"] {
                let sub = root.join(name);
                if folder(&sub)? {
                    for path in sorted_paths(&sub)? {
                        if regular(&path)? {
                            files.push(path);
                        }
                    }
                }
            }
            for path in files {
                add(&mut zip, &path, path.strip_prefix(&state)?)?;
            }
            for name in ["experiment.sqlite3", "validation.sqlite3"] {
                let ledger = root.join(name);
                if regular(&ledger)? {
                    let snapshot = tempfile::tempdir_in(parent)?;
                    let destination = snapshot.path().join("ledger.sqlite3");
                    let source = rusqlite::Connection::open_with_flags(
                        &ledger,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )?;
                    source.backup(rusqlite::DatabaseName::Main, &destination, None)?;
                    add(&mut zip, &destination, ledger.strip_prefix(&state)?)?;
                }
            }
        }
        zip.finish()?;
    }
    staged.as_file().sync_all()?;
    staged.persist_noclobber(&args.output)?;
    drop(locks);
    crate::output(serde_json::json!({"archive":args.output,"mode":"experiment_export"}))
}
