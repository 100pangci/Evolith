// SPDX-License-Identifier: MPL-2.0
use crate::{
    project,
    store::{self, Store},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MAX_FILE: u64 = 512 * 1024;
const MAX_CAPTURE: usize = 2 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Image {
    mode: u32,
    bytes: Vec<u8>,
}

impl Image {
    fn fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.mode.to_le_bytes());
        digest.update(&self.bytes);
        format!("{:x}", digest.finalize())
    }
}

pub struct Capture {
    files: BTreeMap<String, Option<Image>>,
}

#[derive(Serialize, Deserialize)]
struct Change {
    path: String,
    before: Option<Image>,
    after: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub root: PathBuf,
    pub created_ms: u64,
    changes: Vec<Change>,
}

fn path(root: &Path, file: &str) -> Result<PathBuf> {
    let mut resolved = root.to_owned();
    for piece in Path::new(file).components() {
        let Component::Normal(part) = piece else {
            anyhow::bail!("invalid tracked path")
        };
        ensure!(
            part != ".git",
            "Git metadata is outside code checkpoint scope"
        );
        resolved.push(part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) => ensure!(
                !meta.is_symlink(),
                "symbolic links are outside code checkpoint scope"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(resolved)
}

fn image(root: &Path, file: &str) -> Result<Option<Image>> {
    let path = path(root, file)?;
    let source = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = source.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.len() <= MAX_FILE,
        "unsupported tracked file {file}"
    );
    let mut bytes = Vec::new();
    source.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_FILE, "tracked file exceeds limit");
    Ok(Some(Image {
        mode: metadata.permissions().mode() & 0o777,
        bytes,
    }))
}

fn tracked(root: &Path) -> Result<BTreeSet<String>> {
    let names = project::git(root, &["ls-files", "--cached", "-z"])?;
    ensure!(
        names.is_empty() || names.ends_with('\0'),
        "tracked file list exceeds code checkpoint limit"
    );
    Ok(names
        .split_terminator('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

pub fn capture(root: &Path) -> Result<Capture> {
    let names = tracked(root)?;
    ensure!(
        names.len() <= 3000,
        "project checkpoint file count exceeds limit"
    );
    let mut size = 0;
    let mut files = BTreeMap::new();
    for name in names {
        let value = image(root, &name)?;
        size += value
            .as_ref()
            .map(|value| value.bytes.len())
            .unwrap_or_default();
        ensure!(
            size <= MAX_CAPTURE,
            "project checkpoint byte limit exceeded"
        );
        files.insert(name, value);
    }
    Ok(Capture { files })
}

impl Capture {
    pub fn finish(self, store: &Store, root: &Path) -> Result<Option<String>> {
        let mut updated = tracked(root)?;
        updated.extend(self.files.keys().cloned());
        let mut changes = Vec::new();
        let mut files = self.files;
        for path in updated {
            let before = files.remove(&path).flatten();
            let after = image(root, &path)?;
            if before != after {
                changes.push(Change {
                    path,
                    before,
                    after: after.map(|item| item.fingerprint()),
                });
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let id = store::id();
        let checkpoint = Checkpoint {
            id: id.clone(),
            root: root.to_owned(),
            created_ms: store::now(),
            changes,
        };
        store::export(&file(store, &id)?, &checkpoint)?;
        Ok(Some(id))
    }
}

fn file(store: &Store, id: &str) -> Result<PathBuf> {
    Ok(store
        .root
        .join("project-checkpoints")
        .join(format!("{}.json", store::part(id)?)))
}

pub fn lookup(store: &Store, root: &Path, id: &str) -> Result<Checkpoint> {
    let value: Checkpoint = store::read(&file(store, id)?)?;
    ensure!(
        value.id == id && value.root == store.workspace(root)?,
        "code checkpoint belongs to a different workspace"
    );
    Ok(value)
}

impl Checkpoint {
    pub fn preview(&self) -> String {
        self.changes
            .iter()
            .map(|change| {
                let action = match (&change.before, &change.after) {
                    (Some(_), Some(_)) => "restore previous tracked contents",
                    (Some(_), None) => "restore deleted tracked file",
                    _ => "remove file added to tracked paths",
                };
                format!("{} · {action}", change.path)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn restore(&self, store: &Store) -> Result<usize> {
        let _lease = store.lease_workspace(&self.root)?;
        let mut staged = Vec::new();
        for change in &self.changes {
            let observed = image(&self.root, &change.path)?;
            ensure!(
                observed.as_ref().map(Image::fingerprint) == change.after,
                "{} changed after the recorded turn",
                change.path
            );
            let name = path(&self.root, &change.path)?;
            let previous = change
                .before
                .as_ref()
                .map(|value| stage(&name, value))
                .transpose()?;
            let recover = observed
                .as_ref()
                .map(|value| stage(&name, value))
                .transpose()?;
            staged.push((name, previous, recover, change));
        }
        let mut applied: Vec<(PathBuf, Option<tempfile::NamedTempFile>)> = Vec::new();
        for (name, previous, recover, change) in staged {
            let operation = (|| {
                ensure!(
                    image(&self.root, &change.path)?
                        .as_ref()
                        .map(Image::fingerprint)
                        == change.after,
                    "{} changed during code recovery",
                    change.path
                );
                apply(&name, previous)
            })();
            if let Err(error) = operation {
                for (file, backup) in applied.into_iter().rev() {
                    apply(&file, backup)
                        .context("could not restore the post-turn state after an I/O failure")?;
                }
                return Err(error);
            }
            applied.push((name, recover));
        }
        Ok(applied.len())
    }
}

fn stage(name: &Path, image: &Image) -> Result<tempfile::NamedTempFile> {
    let mut staged =
        tempfile::NamedTempFile::new_in(name.parent().context("missing file parent")?)?;
    staged.write_all(&image.bytes)?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(image.mode))?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn apply(name: &Path, staged: Option<tempfile::NamedTempFile>) -> Result<()> {
    if let Some(staged) = staged {
        staged.persist(name)?;
    } else if name.exists() {
        fs::remove_file(name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_preexisting_work_and_refuses_later_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        fs::create_dir(&root)?;
        let store = Store::open(&dir.path().join("state"))?;
        project::git(&root, &["init", "-q"])?;
        fs::write(root.join("file.txt"), "staged\n")?;
        project::git(&root, &["add", "file.txt"])?;
        fs::write(root.join("file.txt"), "preexisting edit\n")?;
        let before = capture(&root)?;
        fs::write(root.join("file.txt"), "agent edit\n")?;
        let checkpoint = lookup(&store, &root, &before.finish(&store, &root)?.unwrap())?;
        fs::write(root.join("file.txt"), "later user edit\n")?;
        assert!(checkpoint.restore(&store).is_err());
        assert_eq!(
            fs::read_to_string(root.join("file.txt"))?,
            "later user edit\n"
        );
        fs::write(root.join("file.txt"), "agent edit\n")?;
        assert_eq!(checkpoint.restore(&store)?, 1);
        assert_eq!(
            fs::read_to_string(root.join("file.txt"))?,
            "preexisting edit\n"
        );
        assert_eq!(project::git(&root, &["show", ":file.txt"])?, "staged\n");
        Ok(())
    }
}
