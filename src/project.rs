// SPDX-License-Identifier: MPL-2.0
use anyhow::{ensure, Context, Result};
use std::io::Read;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use walkdir::WalkDir;

const MAX_PREVIEW: u64 = 512 * 1024;

pub fn git(root: &Path, args: &[&str]) -> Result<String> {
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
            "-c",
            "core.autocrlf=false",
            "--no-pager",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .context("missing Git output")?
        .take(MAX_PREVIEW)
        .read_to_end(&mut output)?;
    if output.len() as u64 == MAX_PREVIEW {
        let _ = child.kill();
        let _ = child.wait();
    } else {
        ensure!(
            child.wait()?.success(),
            "Git command failed or workspace is not a repository"
        );
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

pub fn status(root: &Path) -> Result<String> {
    git(
        root,
        &["status", "--short", "--branch", "--untracked-files=normal"],
    )
}

pub fn diff(root: &Path) -> Result<String> {
    let staged = git(
        root,
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--patch",
        ],
    )?;
    let working = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--patch",
        ],
    )?;
    Ok(format!("Staged\n{staged}\nWorking tree\n{working}"))
}

pub fn files(root: &Path, query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    WalkDir::new(root)
        .max_depth(24)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || entry.file_name().to_str().is_some_and(|name| {
                    !name.starts_with('.')
                        && crate::platform::normal_component(entry.file_name())
                        && std::fs::symlink_metadata(entry.path())
                            .is_ok_and(|meta| !crate::platform::is_link(&meta))
                        && !matches!(name, "target" | "node_modules" | "__pycache__")
                })
        })
        .take(30_000)
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(root)
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .filter(|name| name.to_lowercase().contains(&query))
        .take(250)
        .collect()
}

pub fn preview(root: &Path, path: &str) -> Result<String> {
    ensure!(
        Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "expected a relative file path"
    );
    let file = root.join(path).canonicalize()?;
    ensure!(
        file.starts_with(root) && file.is_file(),
        "file outside workspace"
    );
    let mut text = String::new();
    std::fs::File::open(file)?
        .take(128 * 1024)
        .read_to_string(&mut text)?;
    Ok(text)
}
