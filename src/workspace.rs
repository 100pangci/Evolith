// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use crate::{genome::ToolKind, platform, sandbox};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use walkdir::WalkDir;

const MAX_FILE: u64 = 256 * 1024;
const MAX_TREE_ENTRIES: usize = 5000;

pub struct Workspace {
    pub root: PathBuf,
    pub allow_edit: bool,
    pub allow_command: bool,
}

fn visible(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            !lower.starts_with('.')
                && !matches!(
                    lower.as_str(),
                    "target" | "node_modules" | "__pycache__" | "credentials" | "secrets"
                )
                && !lower.ends_with(".pem")
                && !lower.ends_with(".key")
                && !lower.ends_with(".p12")
        })
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    let file = platform::open_regular(path)?;
    ensure!(
        platform::single_link(&file)?,
        "expected a regular file with one link"
    );
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_FILE, "file exceeds byte limit");
    Ok(bytes)
}

impl Workspace {
    fn path(&self, relative: &str, allow_missing: bool) -> Result<PathBuf> {
        let mut current = self.root.clone();
        let mut components = Path::new(relative).components().peekable();
        ensure!(!relative.is_empty(), "expected a relative workspace path");
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                bail!("expected a workspace-relative path")
            };
            ensure!(
                platform::normal_component(name) && visible(Path::new(name)),
                "path excluded from file tools"
            );
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) => ensure!(
                    !platform::is_link(&metadata) && (metadata.is_file() || metadata.is_dir()),
                    "special paths are forbidden"
                ),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && allow_missing
                        && components.peek().is_none() => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Windows short-name aliases must not bypass hidden/credential exclusions.
        #[cfg(windows)]
        if current.exists() {
            let canonical = current.canonicalize()?;
            let relative = canonical
                .strip_prefix(&self.root)
                .context("path outside workspace")?;
            ensure!(relative.components().all(|part| matches!(part, Component::Normal(name) if platform::normal_component(name) && visible(Path::new(name)))), "aliased path excluded from file tools");
            return Ok(canonical);
        }
        Ok(current)
    }

    fn entries<'a>(
        &self,
        root: &'a Path,
    ) -> impl Iterator<Item = walkdir::Result<walkdir::DirEntry>> + 'a {
        WalkDir::new(root)
            .sort_by_file_name()
            .max_depth(32)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || (visible(entry.path())
                        && fs::symlink_metadata(entry.path())
                            .is_ok_and(|meta| !platform::is_link(&meta)))
            })
            .take(MAX_TREE_ENTRIES + 1)
    }

    pub fn snapshot(&self) -> Result<BTreeMap<String, String>> {
        let mut result = BTreeMap::new();
        for (index, entry) in self.entries(&self.root).enumerate() {
            ensure!(
                index < MAX_TREE_ENTRIES,
                "workspace snapshot entry limit exceeded"
            );
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let metadata = entry.metadata()?;
            let fingerprint = if metadata.len() > MAX_FILE
                || !platform::single_link(&platform::open_regular(entry.path())?)?
            {
                format!("metadata:{}:{:?}", metadata.len(), metadata.modified()?)
            } else {
                format!("{:x}", Sha256::digest(read_file(entry.path())?))
            };
            result.insert(
                entry
                    .path()
                    .strip_prefix(&self.root)?
                    .to_string_lossy()
                    .into_owned(),
                fingerprint,
            );
        }
        Ok(result)
    }

    pub async fn apply(&self, kind: ToolKind, value: Value, deadline: Duration) -> Result<Value> {
        match kind {
            ToolKind::Read => {
                let args: ReadArgs = serde_json::from_value(value)?;
                ensure!(args.start > 0 && args.count > 0, "lines are one-based");
                let path = self.path(&args.path, false)?;
                let text = String::from_utf8(read_file(&path)?)?;
                let lines: Vec<_> = text
                    .lines()
                    .skip(args.start - 1)
                    .take(args.count.min(500))
                    .map(|line| line.chars().take(500).collect::<String>())
                    .collect();
                Ok(json!({"ok":true,"start":args.start,"lines":lines}))
            }
            ToolKind::Search => {
                let args: SearchArgs = serde_json::from_value(value)?;
                ensure!(args.limit > 0, "expected positive result limit");
                let root = match args.path {
                    Some(path) => self.path(&path, false)?,
                    None => self.root.clone(),
                };
                let limit = args.limit.min(100);
                let mut hits = Vec::new();
                let mut scanned = 0;
                for entry in self.entries(&root) {
                    let entry = entry?;
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    scanned += 1;
                    let path = entry.path().strip_prefix(&self.root)?;
                    if args.query.is_empty() {
                        hits.push(json!({"path":path}));
                    } else if let Ok(bytes) = read_file(entry.path()) {
                        if let Ok(text) = String::from_utf8(bytes) {
                            for (index, line) in text.lines().enumerate() {
                                if line.contains(&args.query) {
                                    hits.push(json!({"path":path,"line":index+1,"text":line.chars().take(500).collect::<String>()}));
                                    if hits.len() == limit {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if hits.len() == limit {
                        break;
                    }
                }
                Ok(
                    json!({"ok":true,"files_scanned":scanned,"possibly_truncated":hits.len()==limit || scanned>=MAX_TREE_ENTRIES,"hits":hits}),
                )
            }
            ToolKind::Edit => {
                ensure!(self.allow_edit, "edit permission denied");
                let args: EditArgs = serde_json::from_value(value)?;
                let path = self.path(&args.path, true)?;
                let (replacement, known, permissions) = if path.exists() {
                    let bytes = read_file(&path)?;
                    let text = std::str::from_utf8(&bytes)?;
                    ensure!(
                        !args.old.is_empty() && text.match_indices(&args.old).count() == 1,
                        "edit requires exactly one nonempty match"
                    );
                    (
                        text.replacen(&args.old, &args.new, 1),
                        true,
                        Some(fs::metadata(&path)?.permissions()),
                    )
                } else {
                    ensure!(args.old.is_empty(), "file does not exist");
                    (args.new, false, None)
                };
                ensure!(
                    replacement.len() as u64 <= MAX_FILE,
                    "replacement exceeds byte limit"
                );
                let mut staged =
                    tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
                staged.write_all(replacement.as_bytes())?;
                if let Some(permissions) = permissions {
                    staged.as_file().set_permissions(permissions)?;
                }
                if known {
                    staged.persist(&path)?;
                } else {
                    staged.persist_noclobber(&path)?;
                }
                Ok(json!({"ok":true,"path":args.path,"bytes":replacement.len()}))
            }
            ToolKind::Command => {
                ensure!(self.allow_command, "command permission denied");
                let args: CommandArgs = serde_json::from_value(value)?;
                let result = sandbox::execute(
                    &self.root,
                    &args.argv,
                    &[],
                    self.allow_edit,
                    deadline.min(Duration::from_secs(30)),
                )
                .await?;
                Ok(json!({"ok":result.code == Some(0),"process":result}))
            }
        }
    }
}

fn one() -> usize {
    1
}
fn hundred() -> usize {
    100
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default = "one")]
    start: usize,
    #[serde(default = "hundred")]
    count: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    path: Option<String>,
    #[serde(default = "hundred")]
    limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandArgs {
    argv: Vec<String>,
}
