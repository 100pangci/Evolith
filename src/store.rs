// SPDX-License-Identifier: MPL-2.0
use crate::{genome, model::Model, runtime::Limits};
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_JSON: u64 = 16 * 1024 * 1024;

pub struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        // Release immediately even if another worker forked before exec closed
        // its inherited descriptor for this same open file description.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub model: Model,
    pub genome: Value,
    #[serde(default = "default_credential")]
    pub credential_env: String,
}

fn default_credential() -> String {
    "HARNESS_API_KEY".into()
}

impl Config {
    pub fn from_model(model: Model) -> Result<Self> {
        Ok(Self {
            model,
            genome: serde_json::from_str(genome::DEFAULT)?,
            credential_env: default_credential(),
        })
    }

    pub fn validate(&self) -> Result<()> {
        self.model.validate()?;
        genome::load(&self.genome)?;
        ensure!(self.credential_env.is_empty() || (
            self.credential_env.len() < 100
            && self.credential_env.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
            && ["KEY", "TOKEN", "PASSWORD", "SECRET"].iter().any(|name| self.credential_env.ends_with(name))
        ), "credential_env must name an environment variable ending in KEY, TOKEN, PASSWORD or SECRET");
        Ok(())
    }

    pub fn key(&self) -> Option<String> {
        std::env::var(&self.credential_env)
            .ok()
            .filter(|key| !key.is_empty())
    }

    pub fn hash(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub id: String,
    pub hash: String,
    pub parent: Option<String>,
    pub created_ms: u64,
    pub reason: String,
    pub source: String,
    pub config: Config,
    pub metrics: Option<Value>,
    #[serde(default)]
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub alias: String,
    pub locked: bool,
    pub archived: bool,
    pub active: String,
    #[serde(default)]
    pub active_epoch: u64,
    #[serde(default)]
    pub golden: Option<String>,
    #[serde(default)]
    pub strategies: BTreeMap<String, String>,
    pub history: Vec<Checkpoint>,
}

impl ModelEntry {
    fn set_active(&mut self, revision: &str) {
        if self.active != revision {
            self.active = revision.into();
            self.active_epoch += 1;
        }
    }

    pub fn active(&self) -> Result<&Checkpoint> {
        self.checkpoint(&self.active)
    }

    pub fn checkpoint(&self, revision: &str) -> Result<&Checkpoint> {
        self.history
            .iter()
            .find(|item| item.id == revision)
            .context("checkpoint missing")
    }

    pub fn strategy(&self, name: &str) -> Result<&Checkpoint> {
        let revision = self
            .strategies
            .get(name)
            .context("named strategy missing")?;
        let item = self.checkpoint(revision)?;
        let active = self.active()?;
        ensure!(
            item.config.model == active.config.model
                && item.config.credential_env == active.config.credential_env,
            "named strategy belongs to a previous model identity"
        );
        ensure!(item.hash == item.config.hash()?, "checkpoint hash mismatch");
        Ok(item)
    }

    pub fn golden(&self) -> Result<&Checkpoint> {
        if let Some(revision) = &self.golden {
            self.checkpoint(revision)
        } else {
            self.history.first().context("missing initial checkpoint")
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    User,
    Training,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub workdir: PathBuf,
    pub model_id: String,
    pub checkpoint: String,
    pub hash: String,
    pub config: Config,
    pub parent: Option<String>,
    pub created_ms: u64,
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub deterministic_test: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Turn {
    pub user: String,
    pub answer: String,
    pub status: String,
    pub trace: Option<String>,
    pub metrics: Value,
    #[serde(default)]
    pub code_checkpoint: Option<String>,
}

impl Session {
    pub fn context(&self) -> Vec<Value> {
        self.turns
            .iter()
            .rev()
            .filter(|turn| turn.status == "finished")
            .scan(0usize, |bytes, turn| {
                *bytes += turn.user.len() + turn.answer.len();
                (*bytes <= 128 * 1024).then_some(turn)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flat_map(|turn| {
                [
                    json!({"role":"user","content":turn.user}),
                    json!({"role":"assistant","content":turn.answer}),
                ]
            })
            .collect()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub default_model: Option<String>,
    pub theme: String,
    pub accent: Option<String>,
    pub trace_payloads: bool,
    pub project_checkpoints: bool,
    pub allow_read: bool,
    pub permission_rules: Vec<crate::control::Rule>,
    pub limits: Limits,
    pub command_palette_key: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_model: None,
            theme: "terminal".into(),
            accent: None,
            trace_payloads: false,
            project_checkpoints: false,
            allow_read: true,
            permission_rules: Vec::new(),
            limits: Limits {
                requests: 12,
                tokens: 1_000_000,
                seconds: 180,
                micro_usd: None,
            },
            command_palette_key: "p".into(),
        }
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}-{:x}",
        now(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn part(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && value.len() <= 80
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "invalid identifier"
    );
    Ok(value)
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
        "state directory must be owned by the current user"
    );
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_JSON,
        "data file exceeds size limit"
    );
    Ok(serde_json::from_reader(file.take(MAX_JSON + 1))?)
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("missing parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut file, value)?;
    ensure!(
        file.as_file().metadata()?.len() <= MAX_JSON,
        "data exceeds size limit"
    );
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn export<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    serde_json::to_writer_pretty(&file, value)?;
    file.sync_all()?;
    Ok(())
}

impl Store {
    pub fn default_root() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("EVOLITH_STATE_DIR") {
            return Ok(path.into());
        }
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .context("set EVOLITH_STATE_DIR or HOME")?;
        Ok(base.join("evolith"))
    }

    pub fn open(path: &Path) -> Result<Self> {
        private_dir(path)?;
        let root = path.canonicalize()?;
        for directory in [
            "models",
            "sessions",
            "traces",
            "experiments",
            "project-checkpoints",
        ] {
            private_dir(&root.join(directory))?;
        }
        Ok(Self { root })
    }

    pub fn workspace(&self, path: &Path) -> Result<PathBuf> {
        let path = path.canonicalize()?;
        ensure!(
            path.is_dir() && !path.starts_with(&self.root) && !self.root.starts_with(&path),
            "workspace overlaps the trusted state directory"
        );
        Ok(path)
    }

    pub fn lease_workspace(&self, path: &Path) -> Result<Lease> {
        let path = self.workspace(path)?;
        let hash = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
        let locks = self.root.join("workspace-locks");
        private_dir(&locks)?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(locks.join(hash))?;
        ensure!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "another Evolith session is running in this workspace"
        );
        Ok(Lease(file))
    }

    fn transaction<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.root.join("store.lock"))?;
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0,
            "cannot acquire store lock"
        );
        let _lease = Lease(lock);
        action()
    }

    fn model_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .root
            .join("models")
            .join(part(id)?)
            .join("versions.json"))
    }

    pub fn model(&self, id: &str) -> Result<ModelEntry> {
        read(&self.model_path(id)?)
    }

    pub fn models(&self) -> Result<Vec<ModelEntry>> {
        let mut models = Vec::new();
        for entry in fs::read_dir(self.root.join("models"))? {
            let path = entry?.path().join("versions.json");
            if path.is_file() {
                models.push(read::<ModelEntry>(&path)?);
            }
        }
        models.sort_by(|a, b| a.alias.cmp(&b.alias));
        Ok(models)
    }

    pub fn create_model(&self, alias: &str, config: Config) -> Result<ModelEntry> {
        ensure!(
            !alias.trim().is_empty() && alias.len() <= 128,
            "invalid model alias"
        );
        config.validate()?;
        self.transaction(|| {
            let checkpoint = checkpoint(config, None, "initial configuration", Origin::User, None)?;
            let entry = ModelEntry {
                id: id(),
                alias: alias.trim().into(),
                locked: false,
                archived: false,
                active: checkpoint.id.clone(),
                active_epoch: 0,
                golden: Some(checkpoint.id.clone()),
                strategies: BTreeMap::new(),
                history: vec![checkpoint],
            };
            let path = self.model_path(&entry.id)?;
            private_dir(path.parent().context("missing model directory")?)?;
            save(&path, &entry)?;
            Ok(entry)
        })
    }

    pub fn update_model(
        &self,
        id: &str,
        change: impl FnOnce(&mut ModelEntry) -> Result<()>,
    ) -> Result<ModelEntry> {
        self.transaction(|| {
            let mut entry = self.model(id)?;
            change(&mut entry)?;
            save(&self.model_path(id)?, &entry)?;
            Ok(entry)
        })
    }

    pub fn set_strategy(&self, id: &str, name: &str, revision: &str) -> Result<ModelEntry> {
        part(name)?;
        self.update_model(id, |entry| {
            let item = entry.checkpoint(revision)?;
            item.config.validate()?;
            entry
                .strategies
                .insert(name.to_owned(), revision.to_owned());
            entry.strategy(name)?;
            Ok(())
        })
    }

    pub fn set_golden(&self, id: &str, revision: &str) -> Result<ModelEntry> {
        self.update_model(id, |entry| {
            let item = entry.checkpoint(revision)?;
            item.config.validate()?;
            ensure!(item.hash == item.config.hash()?, "checkpoint hash mismatch");
            entry.golden = Some(revision.into());
            Ok(())
        })
    }

    pub fn import_profile(&self, id: &str, file: &Path) -> Result<ModelEntry> {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let mut bytes = Vec::new();
        File::open(file)?
            .take(MAX_JSON + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_JSON, "profile exceeds size limit");
        let profile: Value = serde_json::from_slice(&bytes)?;
        crate::profile(&profile)?;
        ensure!(
            profile["mode"] == "live",
            "profile import requires live provenance"
        );
        let script = "import hashlib, json, sys
p = json.load(sys.stdin)
identity = p.pop('id')
canonical = json.dumps(p, ensure_ascii=False, sort_keys=True, separators=(',', ':'), allow_nan=False)
sys.exit(hashlib.sha256(canonical.encode()).hexdigest() != identity)";
        let mut check = Command::new("python3")
            .args(["-I", "-S", "-c", script])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let sent = check
            .stdin
            .take()
            .context("missing profile input")?
            .write_all(&bytes);
        let status = check.wait()?;
        sent?;
        ensure!(status.success(), "Profile content hash differs");
        let entry = self.model(id)?;
        let mut config = entry.active()?.config.clone();
        ensure!(
            profile["model"] == serde_json::to_value(&config.model)?,
            "profile model identity differs"
        );
        config.genome = profile["genome"].clone();
        self.commit(
            id,
            config,
            Commit {
                parent: &entry.active,
                reason: "Imported Profile",
                origin: Origin::User,
                activate: false,
                metrics: Some(json!({"profile":profile["id"]})),
            },
        )
    }

    pub fn commit(&self, id: &str, config: Config, spec: Commit<'_>) -> Result<ModelEntry> {
        config.validate()?;
        self.update_model(id, |entry| {
            ensure!(
                entry.history.iter().any(|item| item.id == spec.parent),
                "checkpoint parent missing"
            );
            ensure!(
                !spec.activate || entry.active == spec.parent,
                "active checkpoint changed; reload before activating"
            );
            ensure!(
                !spec.activate || spec.origin == Origin::User,
                "training activation requires promotion evidence"
            );
            let item = checkpoint(
                config,
                Some(spec.parent.into()),
                spec.reason,
                spec.origin,
                spec.metrics,
            )?;
            if spec.activate {
                entry.set_active(&item.id);
            }
            entry.history.push(item);
            Ok(())
        })
    }

    pub fn accept_training(
        &self,
        id: &str,
        parent: &str,
        config: Config,
        metrics: Value,
        expected_active_epoch: Option<u64>,
    ) -> Result<ModelEntry> {
        config.validate()?;
        let profile = metrics["profile"]
            .as_str()
            .context("missing result profile identity")?
            .to_owned();
        self.update_model(id, |entry| {
            let previous = entry.checkpoint(parent)?;
            ensure!(
                serde_json::to_value(&previous.config.model)?
                    == serde_json::to_value(&config.model)?
                    && previous.config.credential_env == config.credential_env,
                "training cannot change the model identity or credential reference"
            );
            if entry.history.iter().any(|item| {
                item.metrics
                    .as_ref()
                    .and_then(|value| value["profile"].as_str())
                    == Some(&profile)
            }) {
                return Ok(());
            }
            let item = checkpoint(
                config,
                Some(parent.into()),
                "Optimizer candidate",
                Origin::Training,
                Some(metrics),
            )?;
            if expected_active_epoch == Some(entry.active_epoch)
                && !entry.locked
                && !entry.archived
                && entry.active == parent
                && item
                    .metrics
                    .as_ref()
                    .is_some_and(|metrics| metrics["promotion"]["decision"] == "approved")
            {
                entry.set_active(&item.id);
            }
            entry.history.push(item);
            Ok(())
        })
    }

    pub fn retire_model(&self, id: &str) -> Result<()> {
        self.transaction(|| {
            let item = self.model(id)?;
            ensure!(item.archived, "archive the model before removing it");
            let trash = self.root.join("retired-models");
            private_dir(&trash)?;
            let previous = self.model_path(id)?;
            fs::rename(
                previous.parent().context("missing model directory")?,
                trash.join(part(id)?),
            )?;
            Ok(())
        })
    }

    pub fn activate(&self, id: &str, revision: &str, origin: Origin) -> Result<ModelEntry> {
        self.update_model(id, |entry| {
            ensure!(
                origin == Origin::User,
                "training activation requires promotion evidence"
            );
            let item = entry
                .history
                .iter()
                .find(|item| item.id == revision)
                .context("checkpoint missing")?;
            item.config.validate()?;
            ensure!(item.hash == item.config.hash()?, "checkpoint hash mismatch");
            entry.set_active(revision);
            Ok(())
        })
    }

    pub fn settings(&self) -> Result<Settings> {
        let path = self.root.join("settings.json");
        if path.exists() {
            read(&path)
        } else {
            Ok(Settings::default())
        }
    }

    pub fn update_settings(&self, value: &Settings) -> Result<()> {
        ensure!(
            matches!(value.theme.as_str(), "terminal" | "dark" | "light"),
            "invalid theme"
        );
        ensure!(
            value.command_palette_key.chars().count() == 1
                && value
                    .command_palette_key
                    .bytes()
                    .all(|c| c.is_ascii_lowercase()),
            "palette key must contain one lowercase ASCII letter"
        );
        if let Some(accent) = &value.accent {
            ensure!(
                accent.len() == 7
                    && accent.starts_with('#')
                    && accent[1..].bytes().all(|c| c.is_ascii_hexdigit()),
                "accent must use #RRGGBB"
            );
        }
        ensure!(
            value.limits.requests > 0
                && value.limits.requests <= 1000
                && value.limits.seconds > 0
                && value.limits.seconds <= 86400
                && value.limits.tokens > 0,
            "invalid turn limits"
        );
        ensure!(
            value.permission_rules.len() <= 256,
            "too many permission rules"
        );
        for rule in &value.permission_rules {
            rule.validate()?;
        }
        self.transaction(|| save(&self.root.join("settings.json"), value))
    }

    fn session_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .root
            .join("sessions")
            .join(format!("{}.json", part(id)?)))
    }

    pub fn session(&self, id: &str) -> Result<Session> {
        read(&self.session_path(id)?)
    }

    pub fn sessions(&self) -> Result<Vec<(String, String)>> {
        let mut values = Vec::new();
        for item in fs::read_dir(self.root.join("sessions"))? {
            let path = item?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let item: Session = read(&path)?;
                values.push((item.id, item.title));
            }
        }
        values.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(values)
    }

    pub fn create_session(
        &self,
        model: &ModelEntry,
        path: &Path,
        deterministic_test: bool,
        strategy: Option<&str>,
    ) -> Result<Session> {
        let workdir = self.workspace(path)?;
        self.transaction(|| {
            let model = self.model(&model.id)?;
            ensure!(!model.archived, "model is archived");
            let checkpoint = match strategy {
                Some(name) => model.strategy(name)?,
                None => model.active()?,
            };
            let session = Session {
                id: id(),
                title: "New session".into(),
                workdir,
                model_id: model.id.clone(),
                checkpoint: checkpoint.id.clone(),
                hash: checkpoint.hash.clone(),
                config: checkpoint.config.clone(),
                parent: None,
                created_ms: now(),
                turns: Vec::new(),
                deterministic_test,
            };
            save(&self.session_path(&session.id)?, &session)?;
            Ok(session)
        })
    }

    pub fn branch(&self, base: &Session) -> Result<Session> {
        let mut session = base.clone();
        session.id = id();
        session.parent = Some(base.id.clone());
        session.created_ms = now();
        session.title = format!("{} · branch", base.title);
        self.transaction(|| save(&self.session_path(&session.id)?, &session))?;
        Ok(session)
    }

    pub fn change_session(
        &self,
        id: &str,
        change: impl FnOnce(&mut Session) -> Result<()>,
    ) -> Result<Session> {
        self.transaction(|| {
            let mut session = self.session(id)?;
            change(&mut session)?;
            save(&self.session_path(id)?, &session)?;
            Ok(session)
        })
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.transaction(|| Ok(fs::remove_file(self.session_path(id)?)?))
    }
}

pub struct Commit<'a> {
    pub parent: &'a str,
    pub reason: &'a str,
    pub origin: Origin,
    pub activate: bool,
    pub metrics: Option<Value>,
}

fn checkpoint(
    config: Config,
    parent: Option<String>,
    reason: &str,
    origin: Origin,
    metrics: Option<Value>,
) -> Result<Checkpoint> {
    ensure!(
        !reason.trim().is_empty() && reason.len() <= 4096,
        "invalid checkpoint reason"
    );
    Ok(Checkpoint {
        id: id(),
        hash: config.hash()?,
        parent,
        created_ms: now(),
        reason: reason.into(),
        source: if origin == Origin::User {
            "manual".into()
        } else {
            "training".into()
        },
        config,
        metrics,
        label: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_models_keep_manual_activation_and_immutable_session_pins() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let store = Store::open(home.path())?;
        let config = Config::from_model(serde_json::from_str(include_str!(
            "../benchmark/model.example.json"
        ))?)?;
        let first = store.create_model("Alpha", config.clone())?;
        let second = store.create_model("Beta", config.clone())?;
        let pinned = store.create_session(&first, work.path(), false, None)?;
        store.update_model(&first.id, |item| {
            item.locked = true;
            Ok(())
        })?;
        let mut newer = config;
        newer.genome["temperature"] = json!(0.7);
        let spec = |activate| Commit {
            parent: &first.active,
            reason: "trial",
            origin: Origin::Training,
            activate,
            metrics: None,
        };
        assert!(store.commit(&first.id, newer.clone(), spec(true)).is_err());
        let candidate = store.commit(&first.id, newer, spec(false))?;
        let revision = &candidate.history.last().unwrap().id;
        assert!(store
            .activate(&first.id, revision, Origin::Training)
            .is_err());
        let changed = store.activate(&first.id, revision, Origin::User)?;
        assert!(changed.locked);
        assert_eq!(changed.history.len(), 2);
        let previous = store.activate(&first.id, &first.active, Origin::User)?;
        assert!(previous.locked);
        assert_eq!(previous.history.len(), 2);
        store.set_strategy(&first.id, "refactor", revision)?;
        let named = store.create_session(&first, work.path(), false, Some("refactor"))?;
        assert_eq!(named.checkpoint, *revision);
        assert_eq!(store.model(&first.id)?.active, first.active);
        assert_eq!(store.session(&pinned.id)?.checkpoint, first.active);
        assert_ne!(store.model(&second.id)?.id, first.id);
        assert!(!store.model(&second.id)?.locked);
        assert!(store.workspace(home.path()).is_err());
        Ok(())
    }

    #[test]
    fn auto_activation_is_idempotent_and_respects_lock_and_parent() -> Result<()> {
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path())?;
        let config = Config::from_model(serde_json::from_str(include_str!(
            "../benchmark/model.example.json"
        ))?)?;
        let model = store.create_model("Alpha", config.clone())?;
        store.update_model(&model.id, |model| {
            model.locked = true;
            Ok(())
        })?;
        let locked = store.accept_training(
            &model.id,
            &model.active,
            config.clone(),
            json!({"profile":"one","promotion":{"decision":"approved"}}),
            Some(0),
        )?;
        assert_eq!(locked.active, model.active);
        assert_eq!(locked.history.len(), 2);
        store.update_model(&model.id, |model| {
            model.locked = false;
            Ok(())
        })?;
        let updated = store.accept_training(
            &model.id,
            &model.active,
            config.clone(),
            json!({"profile":"two","promotion":{"decision":"approved"}}),
            Some(0),
        )?;
        assert_ne!(updated.active, model.active);
        let stale = store.accept_training(
            &model.id,
            &model.active,
            config.clone(),
            json!({"profile":"three","promotion":{"decision":"approved"}}),
            Some(0),
        )?;
        assert_eq!(stale.active, updated.active);
        let duplicate = store.accept_training(
            &model.id,
            &model.active,
            config,
            json!({"profile":"three","promotion":{"decision":"approved"}}),
            Some(0),
        )?;
        assert_eq!(duplicate.history.len(), 4);
        assert_eq!(duplicate.active, updated.active);
        let rolled_back = store.activate(&model.id, &model.active, Origin::User)?;
        let after_rollback = store.accept_training(
            &model.id,
            &model.active,
            rolled_back.active()?.config.clone(),
            json!({"profile":"four","promotion":{"decision":"approved"}}),
            Some(model.active_epoch),
        )?;
        assert_eq!(after_rollback.active, model.active);
        assert_eq!(after_rollback.history.len(), 5);
        Ok(())
    }

    #[test]
    fn workspace_lease_prevents_competing_turns() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let store = Store::open(home.path())?;
        let grant = store.lease_workspace(work.path())?;
        assert!(store.lease_workspace(work.path()).is_err());
        drop(grant);
        assert!(store.lease_workspace(work.path()).is_ok());
        Ok(())
    }
}
