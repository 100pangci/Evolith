// SPDX-License-Identifier: MPL-2.0
use crate::platform;
use crate::store::{self, Config, Store};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    #[default]
    Manual,
    SaveCandidate,
    ActivateIfUnlocked,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub suite: Option<PathBuf>,
    pub split: String,
    pub optimizer: String,
    pub code_candidates: bool,
    pub activation: Activation,
    pub search_space: Value,
    pub frontier_plan: Option<Value>,
    pub candidate_policy: String,
    pub candidates: u32,
    pub finalists: u32,
    pub generations: u32,
    pub patience: u32,
    pub concurrency: u32,
    pub repeats: u32,
    pub seed: i64,
    pub budget_tokens: u64,
    pub budget_micro_usd: Option<u64>,
    pub budget_seconds: u64,
    pub budget_requests: u64,
    pub max_promotion_micro_usd: Option<u64>,
    pub max_promotion_wall_ms: Option<u64>,
    pub requests: u32,
    pub tokens_per_run: u64,
    pub seconds_per_run: u64,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            suite: None,
            split: "train".into(),
            optimizer: "evolutionary".into(),
            code_candidates: false,
            activation: Activation::Manual,
            search_space: json!({}),
            frontier_plan: None,
            candidate_policy: "pareto".into(),
            candidates: 4,
            finalists: 2,
            generations: 3,
            patience: 3,
            concurrency: 1,
            repeats: 1,
            seed: 1,
            budget_tokens: 10_000_000,
            budget_micro_usd: None,
            budget_seconds: 3600,
            budget_requests: 10_000,
            max_promotion_micro_usd: None,
            max_promotion_wall_ms: None,
            requests: 12,
            tokens_per_run: 250_000,
            seconds_per_run: 90,
        }
    }
}

impl Spec {
    fn validate(&self, config: &Config) -> Result<()> {
        ensure!(
            matches!(self.split.as_str(), "train" | "validation" | "heldout"),
            "invalid split"
        );
        ensure!(
            self.search_space.is_object(),
            "search_space must be a JSON object"
        );
        ensure!(
            matches!(self.candidate_policy.as_str(), "pareto" | "quality"),
            "unknown candidate retention policy"
        );
        ensure!(
            matches!(
                self.optimizer.as_str(),
                "random" | "coordinate" | "evolutionary" | "halving" | "bandit" | "llm-guided"
            ),
            "unavailable optimizer"
        );
        ensure!(
            (1..=100).contains(&self.candidates)
                && (1..=100).contains(&self.finalists)
                && (1..=100).contains(&self.generations)
                && (1..=100).contains(&self.patience)
                && (1..=100_000_000).contains(&self.budget_requests)
                && (1..=32).contains(&self.concurrency)
                && (1..=100).contains(&self.repeats)
                && (1..=1000).contains(&self.requests)
                && (1..=3600).contains(&self.seconds_per_run)
                && (1..=10_000_000).contains(&self.budget_seconds)
                && (1..=1_000_000_000).contains(&self.tokens_per_run)
                && (1..=1_000_000_000_000).contains(&self.budget_tokens),
            "invalid experiment limits"
        );
        ensure!(
            !self.code_candidates || self.optimizer == "llm-guided",
            "code candidates require LLM-guided search"
        );
        for cost in [self.budget_micro_usd, self.max_promotion_micro_usd]
            .into_iter()
            .flatten()
        {
            ensure!(
                cost > 0 && cost <= 1_000_000_000_000 && config.model.pricing.is_some(),
                "cost limit requires price information"
            );
        }
        ensure!(
            self.max_promotion_wall_ms
                .is_none_or(|value| (1..=3_600_000).contains(&value)),
            "invalid promotion latency limit"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Experiment {
    pub id: String,
    pub kind: String,
    pub model_id: String,
    pub checkpoint: String,
    #[serde(default)]
    pub active_epoch: Option<u64>,
    pub config: Config,
    pub spec: Spec,
    pub created_ms: u64,
    #[serde(default)]
    pub deterministic_test: bool,
}

impl Experiment {
    pub fn path(&self, store: &Store) -> PathBuf {
        store.root.join("experiments").join(&self.id)
    }

    pub fn create(
        store: &Store,
        kind: &str,
        model: &str,
        checkpoint: &str,
        config: Config,
        spec: Spec,
        deterministic_test: bool,
    ) -> Result<Self> {
        ensure!(
            matches!(kind, "train" | "benchmark" | "probe" | "frontier"),
            "unknown experiment"
        );
        if kind == "frontier" {
            ensure!(
                matches!(spec.split.as_str(), "train" | "validation"),
                "invalid frontier split"
            );
            let plan = spec
                .frontier_plan
                .as_ref()
                .context("frontier_plan is required")?;
            ensure!(
                plan["levels"].is_array(),
                "frontier_plan.levels must be an array"
            );
            if let Some(arms) = plan.get("genomes") {
                ensure!(
                    arms.as_object()
                        .is_some_and(|arms| arms.values().all(Value::is_object)),
                    "managed frontier arms must contain inline Genomes"
                );
            }
        }
        config.validate()?;
        spec.validate(&config)?;
        ensure!(
            deterministic_test || spec.budget_micro_usd.is_some(),
            "live experiments require an explicit USD budget and declared provider pricing"
        );
        let entry = store.model(model)?;
        ensure!(
            entry.checkpoint(checkpoint)?.hash == config.hash()?,
            "pinned configuration changed"
        );
        let run = Self {
            id: store::id(),
            kind: kind.into(),
            model_id: model.into(),
            checkpoint: checkpoint.into(),
            active_epoch: (entry.active == checkpoint).then_some(entry.active_epoch),
            config,
            spec,
            created_ms: store::now(),
            deterministic_test,
        };
        let root = run.path(store);
        fs::create_dir(&root)?;
        store::export(&root.join("experiment.json"), &run)?;
        store::export(&root.join("model.json"), &run.config.model)?;
        store::export(&root.join("genome.json"), &run.config.genome)?;
        store::export(&root.join("search-space.json"), &run.spec.search_space)?;
        if let Some(plan) = &run.spec.frontier_plan {
            store::export(&root.join("frontier-plan.json"), plan)?;
        }
        if let Some(suite) = &run.spec.suite {
            let canonical_suite = suite.canonicalize()?;
            let mut input: Value = store::read(&canonical_suite)?;
            for split in ["train", "validation", "promotion", "heldout", "probe"] {
                if let Some(cases) = input.get_mut(split).and_then(Value::as_array_mut) {
                    for case in cases {
                        if let Some(repo) = case["git"]["repo"].as_str() {
                            let path = canonical_suite
                                .parent()
                                .context("missing suite parent")?
                                .join(repo);
                            case["git"]["repo"] = serde_json::to_value(path)?;
                        }
                    }
                }
            }
            store::export(&root.join("suite.json"), &input)?;
        }
        Ok(run)
    }

    pub fn list(store: &Store) -> Result<Vec<Self>> {
        let mut result = Vec::new();
        for entry in fs::read_dir(store.root.join("experiments"))? {
            let file = entry?.path().join("experiment.json");
            if file.is_file() {
                result.push(store::read::<Self>(&file)?);
            }
        }
        result.sort_by_key(|item| std::cmp::Reverse(item.created_ms));
        Ok(result)
    }

    pub fn control(&self, store: &Store, mode: &str) -> Result<()> {
        ensure!(
            self.kind == "train" && matches!(mode, "run" | "pause" | "stop"),
            "control applies to training only"
        );
        let root = self.path(store);
        let mut staged = tempfile::NamedTempFile::new_in(&root)?;
        serde_json::to_writer(&mut staged, &json!({"desired":mode}))?;
        staged.persist(root.join("control.json"))?;
        Ok(())
    }

    pub fn report(&self, store: &Store) -> Result<Value> {
        let root = self.path(store);
        let direct = root.join("report.json");
        if direct.exists() {
            return store::read(&direct);
        }
        let mut reports = fs::read_dir(root)?
            .filter_map(|entry| entry.ok().map(|item| item.path().join("report.json")))
            .filter(|item| item.is_file())
            .collect::<Vec<_>>();
        reports.sort();
        store::read(reports.last().context("report not available")?)
    }

    pub fn trial_progress(&self, store: &Store) -> Result<Vec<(f64, f64)>> {
        let path = self.path(store).join("experiment.sqlite3");
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let db = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.busy_timeout(std::time::Duration::from_millis(250))?;
        let mut query=db.prepare("SELECT rowid, result FROM trial WHERE status='done' AND result IS NOT NULL ORDER BY rowid DESC LIMIT 200")?;
        let mut data = query
            .query_map([], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        data.reverse();
        let mut successes = 0;
        Ok(data
            .into_iter()
            .enumerate()
            .map(|(index, (sequence, result))| {
                successes += u32::from(
                    serde_json::from_str::<Value>(&result)
                        .is_ok_and(|value| value["success"] == true),
                );
                (
                    sequence as f64,
                    successes as f64 * 100.0 / (index + 1) as f64,
                )
            })
            .collect())
    }

    pub fn dashboard(&self, store: &Store) -> Result<Value> {
        let root = self.path(store);
        if let Ok(report) = self.report(store) {
            return Ok(report);
        }
        let progress: Value = store::read(&root.join("progress.json")).unwrap_or(Value::Null);
        let desired: Value = store::read(&root.join("control.json")).unwrap_or(Value::Null);
        let generations: Value = store::read(&root.join("generations.json")).unwrap_or(Value::Null);
        let state: Value = store::read(&root.join("process.json")).unwrap_or(Value::Null);
        let ledger = root.join("experiment.sqlite3");
        let mut trials = Vec::new();
        if ledger.is_file() {
            let db = rusqlite::Connection::open_with_flags(
                ledger,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            db.busy_timeout(std::time::Duration::from_millis(250))?;
            let mut query = db.prepare("SELECT status, COUNT(*), SUM(COALESCE(charged_tokens,reserved_tokens)), SUM(COALESCE(charged_cost,reserved_cost)) FROM trial GROUP BY status")?;
            for row in query.query_map([], |row| Ok(json!({
                "status":row.get::<_,String>(0)?,"count":row.get::<_,u64>(1)?,
                "accounted_tokens":row.get::<_,u64>(2)?,"accounted_micro_usd":row.get::<_,u64>(3)?
            })))? { trials.push(row?); }
        }
        Ok(
            json!({"mode":if self.deterministic_test {"deterministic_test"} else {"live"},"kind":self.kind,"progress":progress,"generations":generations,"control":desired,"process":state,"trials":trials,"limits":self.spec}),
        )
    }
}

pub fn fingerprints(store: &Store, id: &str) -> Result<Value> {
    let model = store.model(id)?;
    let identity = serde_json::to_value(&model.active()?.config.model)?;
    let observations: Vec<_> =
        Experiment::list(store)?
            .into_iter()
            .filter(|run| run.model_id == id)
            .filter_map(|run| {
                let report = run.report(store).ok()?;
                let fingerprint = report["fingerprint"].as_object()?;
                (fingerprint.get("model") == Some(&identity)).then(|| json!({
                "experiment": run.id, "checkpoint":run.checkpoint, "fingerprint":fingerprint,
            }))
            })
            .collect();
    Ok(json!({"model":identity,"observations":observations}))
}

const SOURCE: &[(&str, &str)] = &[
    ("optimizer/main.py", include_str!("../optimizer/main.py")),
    (
        "optimizer/exporting.py",
        include_str!("../optimizer/exporting.py"),
    ),
    (
        "optimizer/strategy.py",
        include_str!("../optimizer/strategy.py"),
    ),
    (
        "optimizer/frontier.py",
        include_str!("../optimizer/frontier.py"),
    ),
    (
        "optimizer/feedback.py",
        include_str!("../optimizer/feedback.py"),
    ),
    (
        "optimizer/promotion.py",
        include_str!("../optimizer/promotion.py"),
    ),
    (
        "optimizer/common.py",
        include_str!("../optimizer/common.py"),
    ),
    (
        "optimizer/evaluation.py",
        include_str!("../optimizer/evaluation.py"),
    ),
    (
        "optimizer/search.py",
        include_str!("../optimizer/search.py"),
    ),
    (
        "optimizer/platform_support.py",
        include_str!("../optimizer/platform_support.py"),
    ),
    (
        "optimizer/training.py",
        include_str!("../optimizer/training.py"),
    ),
    (
        "genomes/default.json",
        include_str!("../genomes/default.json"),
    ),
    (
        "benchmark/coding.json",
        include_str!("../benchmark/coding.json"),
    ),
];

fn usd(cost: u64) -> String {
    format!("{}.{:06}", cost / 1_000_000, cost % 1_000_000)
}

fn command(
    run: &Experiment,
    root: &Path,
    deterministic_test: bool,
) -> Result<tokio::process::Command> {
    let source = tempfile::tempdir_in(root)?;
    for (name, data) in SOURCE {
        let path = source.path().join(name);
        fs::create_dir_all(path.parent().context("invalid bundled path")?)?;
        fs::write(path, data)?;
    }
    let bin = source.path().join(if cfg!(windows) {
        "evolith.exe"
    } else {
        "evolith"
    });
    fs::copy(std::env::current_exe()?, &bin)?;
    #[cfg(unix)]
    platform::set_mode(&fs::File::open(&bin)?, 0o700)?;
    let mut command = tokio::process::Command::new(platform::python()?);
    command
        .args(["-I", "-c", platform::OPTIMIZER_BOOTSTRAP])
        .arg(source.path().join("optimizer/main.py"))
        .arg(&run.kind)
        .env("EVOLITH_BIN", &bin)
        .env("EVOLITH_PROJECT", source.path())
        .env("EVOLITH_BUNDLE_DIR", source.path())
        .env_remove("PYTHONPATH")
        .env_remove("PYTHONSTARTUP")
        .env_remove("HARNESS_API_KEY")
        .current_dir(source.path())
        .arg("--model")
        .arg(root.join("model.json"))
        .arg("--genome")
        .arg(root.join("genome.json"))
        .arg("--state")
        .arg(root);
    if deterministic_test {
        command.arg("--deterministic-test");
    } else if let Some(key) = run.config.key() {
        command.env("HARNESS_API_KEY", key);
    }
    if run.spec.suite.is_some() {
        command.arg("--suite").arg(root.join("suite.json"));
    }
    let spec = &run.spec;
    command.args([
        "--requests",
        &spec.requests.to_string(),
        "--tokens-per-run",
        &spec.tokens_per_run.to_string(),
        "--seconds-per-run",
        &spec.seconds_per_run.to_string(),
        "--repeats",
        &spec.repeats.to_string(),
        "--budget-tokens",
        &spec.budget_tokens.to_string(),
        "--budget-seconds",
        &spec.budget_seconds.to_string(),
        "--budget-requests",
        &spec.budget_requests.to_string(),
    ]);
    if let Some(cost) = spec.budget_micro_usd {
        command.args(["--budget-usd", &usd(cost)]);
    }
    if run.kind == "train" && !deterministic_test && spec.activation != Activation::Manual {
        command
            .env(
                "EVOLITH_ACCEPT_STATE",
                root.parent()
                    .and_then(Path::parent)
                    .context("invalid experiment directory")?,
            )
            .env("EVOLITH_ACCEPT_EXPERIMENT", &run.id);
    } else {
        command
            .env_remove("EVOLITH_ACCEPT_STATE")
            .env_remove("EVOLITH_ACCEPT_EXPERIMENT");
    }
    if run.kind == "train" {
        if spec.code_candidates {
            command.arg("--code-candidates");
        }
        command
            .arg("--search-space")
            .arg(root.join("search-space.json"))
            .arg("--candidate-policy")
            .arg(&spec.candidate_policy);
        command.args([
            "--interactive-control",
            "--optimizer",
            &spec.optimizer,
            "--seed",
            &spec.seed.to_string(),
            "--concurrency",
            &spec.concurrency.to_string(),
            "--candidates",
            &spec.candidates.to_string(),
            "--finalists",
            &spec.finalists.to_string(),
            "--generations",
            &spec.generations.to_string(),
            "--patience",
            &spec.patience.to_string(),
        ]);
        if let Some(cost) = spec.max_promotion_micro_usd {
            command.args(["--max-promotion-usd", &usd(cost)]);
        }
        if let Some(latency) = spec.max_promotion_wall_ms {
            command.args(["--max-promotion-wall-ms", &latency.to_string()]);
        }
    } else if run.kind == "frontier" {
        command.arg("--plan").arg(root.join("frontier-plan.json"));
        command.args(["--split", &spec.split]);
    } else if run.kind == "benchmark" {
        command.args(["--split", &spec.split]);
    }
    let logfile = |name| -> Result<_> {
        Ok(platform::private_options(&mut OpenOptions::new())
            .create(true)
            .append(true)
            .open(root.join(name))?)
    };
    command
        .stdin(Stdio::null())
        .stdout(logfile("stdout.json")?)
        .stderr(logfile("stderr.log")?);
    // Keep bundled runtime available after the UI exits. The experiment keeps a private copy.
    let _ = source.keep();
    Ok(command)
}

pub async fn launch(store: Store, run: Experiment, deterministic_test: bool) -> Result<()> {
    ensure!(
        run.deterministic_test == deterministic_test,
        "experiment mode differs from the current terminal mode"
    );
    let root = run.path(&store);
    let status_path = root.join("process.json");
    let mut command = tokio::task::spawn_blocking({
        let root = root.clone();
        let run = run.clone();
        move || command(&run, &root, deterministic_test)
    })
    .await??;
    let mut child = command.spawn()?;
    fs::write(
        &status_path,
        serde_json::to_vec(&json!({"status":"running","pid":child.id()}))?,
    )?;
    let status = child.wait().await?;
    fs::write(
        status_path,
        serde_json::to_vec(
            &json!({"status":if status.success() {"completed"} else {"stopped_or_failed"},"exit":status.code()}),
        )?,
    )?;
    ensure!(
        status.success(),
        "experiment stopped or failed; inspect {}",
        root.display()
    );
    Ok(())
}

pub fn running(store: &Store, run: &Experiment) -> Result<bool> {
    let path = run.path(store).join("experiment.lock");
    if !path.is_file() {
        return Ok(false);
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub fn accept(store: &Store, id: &str, respect_policy: bool) -> Result<()> {
    let run: Experiment = store::read(
        &store
            .root
            .join("experiments")
            .join(store::part(id)?)
            .join("experiment.json"),
    )?;
    ensure!(
        !run.deterministic_test && run.kind == "train",
        "candidate activation requires live training"
    );
    let profile: Value = store::read(&run.path(store).join("profile.json"))?;
    crate::profile(&profile)?;
    ensure!(
        profile["model"] == serde_json::to_value(&run.config.model)? && profile["mode"] == "live",
        "profile identity differs from experiment"
    );
    let report = run.report(store)?;
    let selection = report["selected"].as_str().context("missing selection")?;
    if selection == "baseline" {
        return Ok(());
    }
    let promotion = &profile["promotion"];
    fn ranked_contexts(genome: &Value) -> Vec<(&str, &Value)> {
        genome["stages"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, stage)| {
                (stage["context"]["module"] == "ranked@1")
                    .then_some((name.as_str(), &stage["context"]))
            })
            .collect()
    }
    let approved = ranked_contexts(&profile["genome"]) == ranked_contexts(&run.config.genome)
        && promotion["decision"] == "approved"
        && report["promotion_decision"] == *promotion
        && report["suite_hash"] == profile["suite_hash"]
        && promotion["suite_hash"] == profile["suite_hash"]
        && promotion["project_sign_p"]
            .as_f64()
            .is_some_and(|p| p <= 0.05)
        && report["promotion"][selection]["runs"]
            .as_u64()
            .is_some_and(|runs| runs > 0);
    let selected: Value = store::read(
        &run.path(store)
            .join("genomes")
            .join(format!("{}.json", store::part(selection)?)),
    )?;
    ensure!(
        selected == profile["genome"],
        "profile differs from frozen selection"
    );
    let mut config = run.config.clone();
    config.genome = selected;
    store.accept_training(
        &run.model_id,
        &run.checkpoint,
        config,
        json!({"validation":profile["validation"],"promotion":promotion,"profile":profile["id"]}),
        if respect_policy && approved && run.spec.activation == Activation::ActivateIfUnlocked {
            run.active_epoch
        } else {
            None
        },
    )?;
    Ok(())
}
