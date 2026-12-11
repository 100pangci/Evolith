// SPDX-License-Identifier: MPL-2.0
//! Native, budgeted, paired validation. Legacy research commands remain intact.
use crate::{app, genome, runtime, sandbox, store, trace};
use anyhow::{ensure, Context, Result};
use clap::{Args, ValueEnum};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Quick,
    Standard,
    Deep,
}

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    model: String,
    /// Maximum estimated API spend for the entire experiment.
    #[arg(long)]
    budget_usd: f64,
    /// Trusted benchmark manifest; otherwise fetch the pinned research pilot (loopback tests use embedded fixtures).
    #[arg(long)]
    suite: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "quick")]
    mode: Mode,
    #[arg(long, default_value_t = 2)]
    repeats: u32,
    #[arg(long, default_value_t = 0.05)]
    min_gain: f64,
    #[arg(long, default_value_t = 0.15)]
    min_savings: f64,
    #[arg(long, default_value_t = 0.02)]
    noninferiority: f64,
    #[arg(long, default_value_t = 3600)]
    seconds: u64,
    /// Resume an existing validation without changing its plan.
    #[arg(long)]
    resume: Option<String>,
    #[arg(long, hide = true)]
    deterministic_test: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Case {
    id: String,
    project: String,
    family: String,
    task: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    mutable: BTreeSet<String>,
    check: Value,
    #[serde(default)]
    git: Option<Source>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Source {
    repo: PathBuf,
    commit: String,
    paths: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Plan {
    model_id: String,
    checkpoint: String,
    config: store::Config,
    budget: u64,
    mode: Mode,
    repeats: u32,
    min_gain: f64,
    min_savings: f64,
    noninferiority: f64,
    seconds: u64,
    deterministic: bool,
    suite_hash: String,
    real_sources: bool,
}
type Splits = BTreeMap<String, Vec<Case>>;

fn hash(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

fn relative(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name.split('/').all(|p| !p.is_empty()
                && !p.starts_with('.')
                && !p.ends_with(['.', ' '])
                && !p.contains(['\\', ':'])
                && !matches!(p, "target" | "node_modules" | "__pycache__")
                && crate::platform::normal_component(std::ffi::OsStr::new(p))),
        "invalid benchmark path"
    );
    let path = PathBuf::from(name);
    ensure!(!path.is_absolute(), "absolute benchmark path");
    Ok(path)
}

fn git_files(source: &Source, base: &Path) -> Result<BTreeMap<String, String>> {
    ensure!(
        matches!(source.commit.len(), 40 | 64)
            && source.commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "full Git commit required"
    );
    ensure!(
        (1..=256).contains(&source.paths.len()),
        "invalid Git path count"
    );
    let repo = base.join(&source.repo).canonicalize()?;
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let result = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()?;
        ensure!(result.status.success(), "Git fixture lookup failed");
        Ok(result.stdout)
    };
    ensure!(
        git(&["cat-file", "-t", &source.commit])? == b"commit\n",
        "fixture must pin a commit"
    );
    let mut files = BTreeMap::new();
    let mut total = 0;
    for name in &source.paths {
        relative(name)?;
        let row = String::from_utf8(git(&[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "-l",
            "--full-tree",
            &source.commit,
            "--",
            name,
        ])?)?;
        let (head, path) = row
            .strip_suffix('\0')
            .context("missing Git fixture")?
            .split_once('\t')
            .context("invalid Git tree row")?;
        let fields: Vec<_> = head.split_whitespace().collect();
        ensure!(
            path == name
                && fields.len() == 4
                && matches!(fields[0], "100644" | "100755")
                && fields[1] == "blob",
            "unsupported Git fixture"
        );
        let size: usize = fields[3].parse()?;
        total += size;
        ensure!(
            size <= 262144 && total <= 16 * 1024 * 1024,
            "Git fixture size limit"
        );
        let bytes = git(&["cat-file", "blob", fields[2]])?;
        ensure!(
            bytes.len() == size
                && files
                    .insert(name.clone(), String::from_utf8(bytes)?)
                    .is_none(),
            "invalid or duplicate Git file"
        );
    }
    Ok(files)
}

fn load_suite(path: Option<&Path>) -> Result<(Splits, bool)> {
    let value: Value = match path {
        Some(path) => store::read(path)?,
        None => serde_json::from_str(include_str!("../benchmark/coding.json"))?,
    };
    ensure!(value["version"] == 1, "unsupported suite version");
    let base = path.and_then(Path::parent).unwrap_or(Path::new("."));
    let mut ids = BTreeSet::new();
    let mut projects = BTreeMap::new();
    let mut repositories = BTreeMap::new();
    let mut real = true;
    let mut splits = BTreeMap::new();
    for split in ["probe", "train", "validation", "promotion", "heldout"] {
        let mut cases = Vec::new();
        for raw in value[split].as_array().context("missing benchmark split")? {
            let mut raw = raw.clone();
            if split == "probe" {
                if raw["project"].is_null() {
                    raw["project"] = raw["id"].clone();
                }
                if raw["family"].is_null() {
                    raw["family"] = json!("probe");
                }
            }
            let mut case: Case = serde_json::from_value(raw)?;
            ensure!(
                !case.id.is_empty()
                    && !case.project.is_empty()
                    && !case.family.is_empty()
                    && ids.insert(case.id.clone()),
                "invalid or duplicate case ID"
            );
            if split != "probe" {
                ensure!(
                    projects
                        .insert(case.project.clone(), split)
                        .is_none_or(|previous| previous == split),
                    "project crosses dataset splits"
                );
                real &= case.git.is_some()
                    && matches!(
                        case.check["kind"].as_str(),
                        Some("python_function" | "sandbox_script")
                    );
            }
            if let Some(source) = &case.git {
                ensure!(
                    case.files.is_empty(),
                    "Git source cannot be combined with inline files"
                );
                if split != "probe" {
                    let repository = base.join(&source.repo).canonicalize()?;
                    ensure!(
                        repositories
                            .insert(repository, split)
                            .is_none_or(|previous| previous == split),
                        "Git repository crosses dataset splits"
                    );
                }
                case.files = git_files(source, base)?;
            }
            for file in case.files.keys().chain(case.mutable.iter()) {
                relative(file)?;
            }
            match case.check["kind"].as_str() {
                Some("python_function") => {
                    relative(case.check["entry"].as_str().context("missing entry")?)?;
                    ensure!(
                        case.check["function"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty()
                                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')),
                        "invalid function"
                    );
                }
                Some("sandbox_script") => {}
                Some("answer" | "tool_answer" | "recovery_answer") => {
                    ensure!(case.check["want"].is_string(), "missing expected answer");
                }
                _ => anyhow::bail!("unsupported oracle"),
            }
            if matches!(
                case.check["kind"].as_str(),
                Some("python_function" | "sandbox_script")
            ) {
                let tests = case.check["tests"].as_array().context("missing tests")?;
                ensure!(
                    !tests.is_empty() && tests.iter().all(|t| t.get("want").is_some()),
                    "missing expected outputs"
                );
            }
            cases.push(case);
        }
        ensure!(!cases.is_empty(), "empty split {split}");
        splits.insert(split.to_owned(), cases);
    }
    Ok((splits, real))
}

fn architecture(root: &Path, case: &Case) -> Result<bool> {
    let mut found = BTreeSet::new();
    for (index, item) in walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .enumerate()
    {
        let item = item?;
        if index >= 5000 {
            return Ok(false);
        }
        let name = item
            .path()
            .strip_prefix(root)?
            .components()
            .map(|p| p.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if item.file_type().is_dir() {
            if !case
                .files
                .keys()
                .chain(case.mutable.iter())
                .any(|p| p.starts_with(&format!("{name}/")))
            {
                return Ok(false);
            }
            continue;
        }
        if !item.file_type().is_file()
            || crate::platform::is_link(&fs::symlink_metadata(item.path())?)
            || item.metadata()?.len() > 262144
        {
            return Ok(false);
        }
        if !crate::platform::single_link(&crate::platform::open_regular(item.path())?)? {
            return Ok(false);
        }
        if !case.mutable.contains(&name)
            && !case
                .files
                .get(&name)
                .is_some_and(|s| fs::read(item.path()).is_ok_and(|b| b == s.as_bytes()))
        {
            return Ok(false);
        }
        found.insert(name);
    }
    Ok(case
        .files
        .keys()
        .all(|p| case.mutable.contains(p) || found.contains(p)))
}

const DRIVER: &str = "import importlib.util,json,sys\nfrom pathlib import Path\nentry,fn,args=json.load(sys.stdin)\nsys.path.insert(0,str(Path.cwd()))\nspec=importlib.util.spec_from_file_location('submission',Path.cwd()/entry)\nm=importlib.util.module_from_spec(spec)\nspec.loader.exec_module(m)\nprint(json.dumps(getattr(m,fn)(*args),allow_nan=False))";

async fn acceptance(
    case: &Case,
    root: &Path,
    answer: &str,
    events: &[Value],
) -> Result<(bool, u64, bool)> {
    let rule = architecture(root, case)?;
    if !rule {
        return Ok((false, 0, false));
    }
    match case.check["kind"].as_str() {
        Some("python_function" | "sandbox_script") => {
            let mut passed = true;
            let mut regression = 0;
            for test in case.check["tests"].as_array().context("missing tests")? {
                let (script, input) = if case.check["kind"] == "python_function" {
                    (
                        DRIVER,
                        serde_json::to_vec(&json!([
                            case.check["entry"],
                            case.check["function"],
                            test["args"]
                        ]))?,
                    )
                } else {
                    (
                        test["script"]
                            .as_str()
                            .context("missing acceptance script")?,
                        Vec::new(),
                    )
                };
                ensure!(script.len() <= 8192, "acceptance script too large");
                let cmd = ["/usr/bin/python3", "-I", "-S", "-B", "-c", script].map(str::to_owned);
                let result =
                    sandbox::execute(root, &cmd, &input, false, Duration::from_secs(3)).await?;
                let valid = result.code == Some(0)
                    && !result.truncated
                    && serde_json::from_str::<Value>(&result.stdout)
                        .is_ok_and(|v| v == test["want"]);
                passed &= valid;
                if valid && test["regression"] == true {
                    regression += 1;
                }
            }
            Ok((passed, regression, true))
        }
        _ => {
            let tools: Vec<_> = events
                .iter()
                .filter(|e| e["event"] == "tool")
                .filter_map(|e| e["data"]["ok"].as_bool())
                .collect();
            let valid = answer.trim() == case.check["want"].as_str().unwrap_or_default()
                && match case.check["kind"].as_str() {
                    Some("tool_answer") => tools.contains(&true),
                    Some("recovery_answer") => tools
                        .iter()
                        .position(|v| !v)
                        .is_some_and(|i| tools[i + 1..].contains(&true)),
                    _ => true,
                };
            Ok((valid, 0, true))
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Trial {
    case: String,
    project: String,
    family: String,
    repeat: u32,
    success: bool,
    architecture_ok: bool,
    regressions: u64,
    status: String,
    metrics: runtime::Metrics,
    versions: BTreeSet<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_observed: u64,
    #[serde(default)]
    first_token_ms_sum: u64,
    #[serde(default)]
    first_token_samples: u64,
    #[serde(default)]
    omitted_messages: u64,
}

struct Runner {
    root: PathBuf,
    plan: Plan,
    db: Connection,
    started: Instant,
}

impl Runner {
    fn spent(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT COALESCE(SUM(charge),0) FROM trial", [], |r| {
                r.get(0)
            })?)
    }
    fn remaining(&self) -> Result<u64> {
        Ok(self.plan.budget.saturating_sub(self.spent()?))
    }
    async fn trial(
        &self,
        phase: &str,
        arm: &str,
        g: &Value,
        case: &Case,
        repeat: u32,
    ) -> Result<Option<Trial>> {
        let id = hash(&json!([phase, arm, case.id, repeat, g]))?;
        let previous = self
            .db
            .query_row("SELECT result FROM trial WHERE id=?1", [&id], |r| {
                r.get::<_, Option<String>>(0)
            });
        match previous {
            Ok(Some(row)) => {
                let trial: Trial = serde_json::from_str(&row)?;
                ensure!(
                    trial.status != "provider_budget_violation",
                    "provider previously exceeded reservation"
                );
                return Ok(Some(trial));
            }
            Ok(None) => return Ok(None), // interrupted request: reservation remains charged
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => return Err(e.into()),
        }
        let price = self
            .plan
            .config
            .model
            .pricing
            .as_ref()
            .context("declared pricing required")?;
        let decoded = genome::load(g)?;
        let max_output = decoded
            .stages
            .values()
            .filter_map(|s| s.max_output_tokens)
            .chain([decoded.max_output_tokens])
            .max()
            .unwrap_or(1024);
        let reserve = price
            .cost(crate::model::Usage {
                input: self.plan.config.model.context_limit,
                output: max_output,
                cached: None,
            })
            .saturating_mul(12)
            .max(1);
        let elapsed = self.started.elapsed().as_secs();
        let allowance = if matches!(phase, "probe" | "train" | "validation") {
            self.plan.budget / 2
        } else if phase == "promotion" {
            self.plan.budget * 3 / 4
        } else {
            self.plan.budget
        };
        if self.spent()?.saturating_add(reserve) > allowance
            || self.remaining()? < reserve
            || elapsed >= self.plan.seconds
        {
            return Ok(None);
        }
        self.db.execute(
            "INSERT INTO trial(id,phase,arm,charge,result) VALUES (?1,?2,?3,?4,NULL)",
            params![id, phase, arm, reserve],
        )?;
        let work = tempfile::tempdir_in(&self.root)?;
        for (name, content) in &case.files {
            let path = work.path().join(relative(name)?);
            fs::create_dir_all(path.parent().context("missing file parent")?)?;
            fs::write(path, content)?;
        }
        let trace_path = self.root.join("traces").join(format!("{id}.jsonl"));
        let commands = matches!(
            case.check["kind"].as_str(),
            Some("python_function" | "sandbox_script")
        );
        let model = self.plan.config.model.clone();
        let result = app::execute(
            app::Invocation {
                model,
                value: g.clone(),
                mode: if self.plan.deterministic {
                    "deterministic_test"
                } else {
                    "live"
                },
                limits: runtime::Limits {
                    requests: 12,
                    tokens: 250_000,
                    seconds: 90.min(self.plan.seconds - elapsed),
                    micro_usd: Some(reserve),
                },
                workdir: work.path().into(),
                trace: trace_path.clone(),
                trace_payloads: false,
                resume: false,
                allow_edit: !case.mutable.is_empty(),
                allow_command: commands,
                task: case.task.clone(),
                key: if self.plan.deterministic {
                    None
                } else {
                    self.plan.config.key()
                },
                prior: Vec::new(),
            },
            None,
            None,
        )
        .await;
        let summary = result?;
        let events = trace::read(&trace_path)?;
        let (success, regressions, architecture_ok) =
            acceptance(case, work.path(), &summary.answer, &events).await?;
        let responses: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "model_response")
            .collect();
        let versions = responses
            .iter()
            .filter_map(|e| {
                let m = e["data"]["server_model"].as_str()?;
                Some(format!(
                    "{m}|{}",
                    e["data"]["fingerprint"].as_str().unwrap_or("unreported")
                ))
            })
            .collect();
        let input_tokens = responses
            .iter()
            .filter_map(|e| e["data"]["usage"]["prompt_tokens"].as_u64())
            .sum();
        let output_tokens = responses
            .iter()
            .filter_map(|e| e["data"]["usage"]["completion_tokens"].as_u64())
            .sum();
        let cache_observed = responses
            .iter()
            .filter(|e| e["data"]["usage"]["cached"].is_u64())
            .count() as u64;
        let metrics = summary.metrics;
        let charge = metrics.accounted_micro_usd;
        let row = Trial {
            case: case.id.clone(),
            project: case.project.clone(),
            family: case.family.clone(),
            repeat,
            success,
            architecture_ok,
            regressions,
            status: summary.status,
            metrics,
            versions,
            input_tokens,
            output_tokens,
            cache_observed,
            first_token_ms_sum: responses
                .iter()
                .filter_map(|e| e["data"]["first_token_ms"].as_u64())
                .sum(),
            first_token_samples: responses
                .iter()
                .filter(|e| e["data"]["first_token_ms"].is_u64())
                .count() as u64,
            omitted_messages: events
                .iter()
                .filter(|e| e["event"] == "model_request")
                .filter_map(|e| e["data"]["omitted_messages"].as_u64())
                .sum(),
        };
        self.db.execute(
            "UPDATE trial SET charge=?1,result=?2 WHERE id=?3",
            params![charge, serde_json::to_string(&row)?, id],
        )?;
        ensure!(
            charge <= reserve && row.status != "provider_budget_violation",
            "provider exceeded declared reservation; experiment stopped"
        );
        eprintln!(
            "{phase}/{arm}: {} repeat {} success={} budget {}/{} microUSD",
            case.id,
            repeat,
            success,
            self.spent()?,
            self.plan.budget
        );
        Ok(Some(row))
    }
    async fn phase(
        &self,
        phase: &str,
        arms: &[(&str, &Value)],
        cases: &[Case],
        repeats: u32,
    ) -> Result<BTreeMap<String, Vec<Trial>>> {
        let mut rows: BTreeMap<_, Vec<_>> = arms
            .iter()
            .map(|(name, _)| (name.to_string(), Vec::new()))
            .collect();
        for repeat in 0..repeats {
            for (i, case) in cases.iter().enumerate() {
                for a in 0..arms.len() {
                    let (arm, g) = arms[(a + i + repeat as usize) % arms.len()];
                    if let Some(row) = self.trial(phase, arm, g, case, repeat).await? {
                        rows.get_mut(arm).unwrap().push(row);
                    } else {
                        return Ok(rows);
                    }
                }
            }
        }
        Ok(rows)
    }
}

fn valid(row: &Trial) -> bool {
    row.architecture_ok
        && row.metrics.api_failures == 0
        && row.metrics.requests > 0
        && row.metrics.usage_requests == row.metrics.requests
        && row.versions.len() == 1
        && row.status != "provider_budget_violation"
}
fn rate(rows: &[Trial]) -> f64 {
    rows.iter().filter(|r| r.success).count() as f64 / rows.len().max(1) as f64
}
fn cost(rows: &[Trial]) -> u64 {
    rows.iter().map(|r| r.metrics.accounted_micro_usd).sum()
}
fn summary(rows: &[Trial]) -> Value {
    let input: u64 = rows.iter().map(|r| r.input_tokens).sum();
    let cached: u64 = rows.iter().map(|r| r.metrics.cached_tokens).sum();
    let requests: u64 = rows.iter().map(|r| r.metrics.requests).sum();
    let observed: u64 = rows.iter().map(|r| r.cache_observed).sum();
    let first_samples: u64 = rows.iter().map(|r| r.first_token_samples).sum();
    json!({"first_token_mean_ms": (first_samples>0).then(||rows.iter().map(|r|r.first_token_ms_sum).sum::<u64>() as f64/first_samples as f64),"omitted_context_messages":rows.iter().map(|r|r.omitted_messages).sum::<u64>(),"runs":rows.len(),"success_rate":rate(rows),"cost_micro_usd":cost(rows),"input_tokens":input,"output_tokens":rows.iter().map(|r|r.output_tokens).sum::<u64>(),"cached_tokens":cached,"cache_observed_requests":observed,"cache_hit_rate":if input>0 && observed==requests {Some(cached as f64/input as f64)} else {None},"elapsed_ms":rows.iter().map(|r|r.metrics.elapsed_ms).sum::<u64>()})
}

// Repeats are clustered within projects, not falsely counted as independent samples.
// Distribution-free Hoeffding interval for bounded paired project means.
fn compare(left: &[Trial], right: &[Trial], expected: usize, plan: &Plan) -> Value {
    if left.len() != expected || right.len() != expected || expected == 0 {
        return json!({"decision":"Inconclusive","reason":"incomplete_pairs"});
    }
    let by_key: BTreeMap<_, _> = right.iter().map(|r| ((&r.case, r.repeat), r)).collect();
    let mut projects: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let mut versions = BTreeSet::new();
    let mut cost_projects: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    // Each trial is bounded by the shared 12-request reservation of the default output cap.
    let cap = plan
        .config
        .model
        .pricing
        .as_ref()
        .map(|p| {
            p.cost(crate::model::Usage {
                input: plan.config.model.context_limit,
                output: 1024,
                cached: None,
            })
            .saturating_mul(12)
            .max(1)
        })
        .unwrap_or(1) as f64;
    for before in left {
        let Some(after) = by_key.get(&(&before.case, before.repeat)) else {
            return json!({"decision":"Inconclusive","reason":"unmatched_pairs"});
        };
        if before.architecture_ok && !after.architecture_ok {
            return json!({"decision":"Regression","reason":"architecture_constraint"});
        }
        if !valid(before) || !valid(after) {
            return json!({"decision":"Inconclusive","reason":"invalid_trial_or_missing_metering"});
        }
        if after.regressions < before.regressions {
            return json!({"decision":"Regression","reason":"regression_checks"});
        }
        versions.extend(before.versions.iter().chain(after.versions.iter()));
        if before.metrics.accounted_micro_usd as f64 > cap
            || after.metrics.accounted_micro_usd as f64 > cap
        {
            return json!({"decision":"Inconclusive","reason":"cost_bound_exceeded"});
        }
        cost_projects.entry(&before.project).or_default().push(
            ((1.0 - plan.min_savings) * before.metrics.accounted_micro_usd as f64
                - after.metrics.accounted_micro_usd as f64)
                / cap,
        );
        projects
            .entry(&before.project)
            .or_default()
            .push(f64::from(after.success) - f64::from(before.success));
    }
    if versions.len() != 1 {
        return json!({"decision":"Inconclusive","reason":"model_identity_changed"});
    }
    let n = projects.len() as f64;
    let delta = projects
        .values()
        .map(|d| d.iter().sum::<f64>() / d.len() as f64)
        .sum::<f64>()
        / n;
    // Bonferroni adjustment for simultaneous success and cost intervals.
    let radius = (2.0 * (80.0_f64).ln() / n).sqrt();
    let lo = (delta - radius).max(-1.0);
    let hi = (delta + radius).min(1.0);
    let savings = (cost(left) > 0).then(|| 1.0 - cost(right) as f64 / cost(left) as f64);
    let cost_delta = cost_projects
        .values()
        .map(|d| d.iter().sum::<f64>() / d.len() as f64)
        .sum::<f64>()
        / n;
    let cost_lo = (cost_delta - radius).max(-1.0);
    let cost_hi = (cost_delta + radius).min(1.0);
    let decision = if hi < 0.0 {
        "Regression"
    } else if lo >= plan.min_gain {
        "Significant Improvement"
    } else if lo >= -plan.noninferiority && cost_lo > 0.0 {
        "Efficiency Improvement"
    } else if hi < plan.min_gain && lo >= -plan.noninferiority && cost_hi < 0.0 {
        "No Meaningful Improvement"
    } else {
        "Inconclusive"
    };
    json!({"decision":decision,"projects":n,"paired_success_delta":delta,"success_delta_ci95":[lo,hi],"cost_savings_fraction":savings,"cost_threshold_margin_ci95_micro_usd":[cost_lo*cap,cost_hi*cap],"cost_bound_micro_usd":cap,"server_versions":versions})
}

fn candidates(base: &Value, generation: usize, rows: &[Trial]) -> Vec<Value> {
    let mut failures = BTreeMap::new();
    for row in rows {
        if !row.success {
            if row.status == "finished" {
                *failures
                    .entry("finished_without_acceptance".into())
                    .or_insert(0) += 1;
            }
            if row.status == "budget_exhausted" {
                *failures.entry("resource_exhausted".into()).or_insert(0) += 1;
            }
            if row.omitted_messages > 0 {
                *failures
                    .entry("pruned_context_before_failure".into())
                    .or_insert(0) += 1;
            }
        }
        *failures.entry("repeated_batch".into()).or_insert(0) += row.metrics.repeated_batches;
        *failures.entry("multi_tool_responses".into()).or_insert(0) +=
            row.metrics.tools.saturating_sub(row.metrics.requests);
    }
    let mut result = Vec::new();
    for (axis, choice) in crate::mutation::prioritized(&failures, generation) {
        if let Ok(mut g) = crate::mutation::edit(base, axis, &choice) {
            if axis == "guidance" {
                // Keep the system prefix stable for full-Harness candidates.
                let entry = g["entry"].as_str().unwrap().to_owned();
                g["stages"][entry]["instruction_position"] = json!("task");
            }
            if g != *base && !result.contains(&g) {
                result.push(g);
            }
        }
        if result.len() == 3 {
            break;
        }
    }
    result
}

pub async fn run(options: Options) -> Result<()> {
    ensure!(
        options.budget_usd.is_finite()
            && options.budget_usd > 0.0
            && options.budget_usd <= 100_000.0,
        "invalid USD budget"
    );
    ensure!(
        (2..=100).contains(&options.repeats) && (1..=86400).contains(&options.seconds),
        "invalid repeats or time limit"
    );
    for threshold in [
        options.min_gain,
        options.min_savings,
        options.noninferiority,
    ] {
        ensure!((0.0..=1.0).contains(&threshold), "invalid threshold");
    }
    let store = store::Store::open(&store::Store::default_root()?)?;
    let model = store
        .models()?
        .into_iter()
        .find(|m| !m.archived && (m.id == options.model || m.alias == options.model))
        .context("stored model not found")?;
    let root = store
        .root
        .join("validations")
        .join(match options.resume.as_deref() {
            Some(id) => store::part(id)?.to_string(),
            None => store::id(),
        });
    crate::platform::private_dir(&store.root.join("validations"))?;
    crate::platform::private_dir(&root)?;
    crate::platform::private_dir(&root.join("traces"))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("run.lock"))?;
    lock.try_lock().context("validation already running")?;
    let (plan, splits): (Plan, Splits) = if options.resume.is_some() {
        let p: Plan = store::read(&root.join("plan.json"))?;
        ensure!(
            p.model_id == model.id
                && p.budget == (options.budget_usd * 1e6).floor() as u64
                && p.deterministic == options.deterministic_test,
            "resume identity or budget differs"
        );
        ensure!(
            p.config.hash()? == model.checkpoint(&p.checkpoint)?.hash,
            "stored checkpoint no longer matches validation plan"
        );
        let splits = store::read(&root.join("suite.snapshot.json"))?;
        ensure!(hash(&splits)? == p.suite_hash, "suite snapshot changed");
        (p, splits)
    } else {
        let default_suite = if options.suite.is_none() && !options.deterministic_test {
            let destination = store.root.join("research-pilot-v1");
            Some(tokio::task::spawn_blocking(move || prepare_research(&destination)).await??)
        } else {
            None
        };
        let (splits, real_sources) =
            load_suite(options.suite.as_deref().or(default_suite.as_deref()))?;
        let config = model.active()?.config.clone();
        config.validate()?;
        let plan = Plan {
            model_id: model.id.clone(),
            checkpoint: model.active.clone(),
            config,
            budget: (options.budget_usd * 1e6).floor() as u64,
            mode: options.mode,
            repeats: options.repeats,
            min_gain: options.min_gain,
            min_savings: options.min_savings,
            noninferiority: options.noninferiority,
            seconds: options.seconds,
            deterministic: options.deterministic_test,
            suite_hash: hash(&splits)?,
            real_sources,
        };
        store::export(&root.join("plan.json"), &plan)?;
        store::export(&root.join("suite.snapshot.json"), &splits)?;
        (plan, splits)
    };
    ensure!(
        plan.config.model.pricing.is_some(),
        "model must declare pricing before validation"
    );
    if plan.deterministic {
        let url = reqwest::Url::parse(&plan.config.model.base_url)?;
        ensure!(
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            "test service must be loopback"
        );
    }
    // Fail before spending on code tasks if the native sandbox cannot execute the oracle.
    if splits.values().flatten().any(|c| {
        matches!(
            c.check["kind"].as_str(),
            Some("python_function" | "sandbox_script")
        )
    }) {
        let temp = tempfile::tempdir_in(&root)?;
        let marker = temp.path().join("outside.txt");
        fs::write(&marker, "private")?;
        let work = temp.path().join("work");
        fs::create_dir(&work)?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let code = "import os,pathlib,socket,sys\nassert 'HARNESS_API_KEY' not in os.environ\ntry: pathlib.Path(sys.argv[1]).read_text()\nexcept OSError: pass\nelse: raise RuntimeError('host file visible')\ntry: socket.create_connection(('127.0.0.1',int(sys.argv[2])),timeout=1)\nexcept OSError: pass\nelse: raise RuntimeError('network accessible')\nif sys.platform=='linux':\n try: socket.socket()\n except PermissionError: pass\n else: raise RuntimeError('socket available')";
        let command = vec![
            "/usr/bin/python3".into(),
            "-I".into(),
            "-S".into(),
            "-c".into(),
            code.into(),
            marker.to_string_lossy().into_owned(),
            listener.local_addr()?.port().to_string(),
        ];
        let result = sandbox::execute(&work, &command, &[], false, Duration::from_secs(8)).await?;
        ensure!(result.code == Some(0), "native sandbox preflight failed");
    }
    let db = Connection::open(root.join("validation.sqlite3"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS trial(id TEXT PRIMARY KEY,phase TEXT NOT NULL,arm TEXT NOT NULL,charge INTEGER NOT NULL,result TEXT);")?;
    let runner = Runner {
        root: root.clone(),
        plan,
        db,
        started: Instant::now(),
    };
    let base: Value = serde_json::from_str(genome::DEFAULT)?;
    let probe = runner
        .phase("probe", &[("baseline", &base)], &splits["probe"], 1)
        .await?;
    let train = &splits["train"];
    let baseline = runner
        .phase("train", &[("baseline", &base)], train, 1)
        .await?;
    let mut selected = base.clone();
    let mut current = baseline["baseline"].clone();
    let mut history = Vec::new();
    let depth = match runner.plan.mode {
        Mode::Quick => 1,
        Mode::Standard => 3,
        Mode::Deep => 6,
    };
    let mut stagnant = 0;
    let mut prompt = base.clone();
    prompt["system"] = json!(format!(
        "{} Read relevant code before editing and verify the implemented behavior.",
        base["system"].as_str().unwrap_or_default()
    ));
    let prompt_trials = runner
        .phase("train", &[("prompt", &prompt)], train, 1)
        .await?;
    for generation in 0..depth {
        let mut improved = false;
        for (i, g) in candidates(&selected, generation, &current)
            .into_iter()
            .enumerate()
        {
            let name = format!("g{generation}-{i}");
            let rows = runner.phase("train", &[(&name, &g)], train, 1).await?;
            let result = &rows[&name];
            history.push(json!({"arm":name,"summary":summary(result)}));
            if result.len() == train.len()
                && current.len() == train.len()
                && result.iter().all(valid)
                && (rate(result) > rate(&current)
                    || (rate(result) == rate(&current) && cost(result) * 100 < cost(&current) * 85))
            {
                selected = g;
                current = result.clone();
                improved = true;
            }
        }
        if improved {
            stagnant = 0;
        } else {
            stagnant += 1;
        }
        if stagnant >= 2 {
            break;
        }
    }
    let validation = runner
        .phase(
            "validation",
            &[("baseline", &base), ("full", &selected)],
            &splits["validation"],
            runner.plan.repeats,
        )
        .await?;
    let expected = splits["validation"].len() * runner.plan.repeats as usize;
    if validation["full"].len() != expected
        || validation["baseline"].len() != expected
        || !validation["full"].iter().all(valid)
        || rate(&validation["full"]) < rate(&validation["baseline"])
    {
        selected = base.clone();
    }
    let frozen = root.join("frozen.json");
    if frozen.exists() {
        selected = store::read(&frozen)?;
    } else {
        store::export(&frozen, &selected)?;
    }
    let arms = [
        ("baseline", &base),
        ("prompt", &prompt),
        ("full", &selected),
    ];
    let promotion = runner
        .phase(
            "promotion",
            &arms,
            &splits["promotion"],
            runner.plan.repeats,
        )
        .await?;
    let heldout = runner
        .phase("heldout", &arms, &splits["heldout"], runner.plan.repeats)
        .await?;
    let mut comparison = compare(
        &heldout["baseline"],
        &heldout["full"],
        splits["heldout"].len() * runner.plan.repeats as usize,
        &runner.plan,
    );
    let promotion_comparison = compare(
        &promotion["baseline"],
        &promotion["full"],
        splits["promotion"].len() * runner.plan.repeats as usize,
        &runner.plan,
    );
    let training_cost: u64 = runner.db.query_row(
        "SELECT COALESCE(SUM(charge),0) FROM trial WHERE phase IN ('probe','train','validation')",
        [],
        |r| r.get(0),
    )?;
    let savings_per_task =
        if heldout["baseline"].len() == heldout["full"].len() && !heldout["full"].is_empty() {
            (cost(&heldout["baseline"]) as f64 - cost(&heldout["full"]) as f64)
                / heldout["full"].len() as f64
        } else {
            0.0
        };
    if runner.plan.deterministic || !runner.plan.real_sources {
        comparison["decision"] = json!("Inconclusive");
        comparison["evidence_scope"] = json!("development_only");
    }
    let all_versions: BTreeSet<String> = {
        let mut q = runner
            .db
            .prepare("SELECT result FROM trial WHERE result IS NOT NULL")?;
        let results = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        results
            .into_iter()
            .map(|r| serde_json::from_str::<Trial>(&r))
            .collect::<serde_json::Result<Vec<_>>>()?
            .into_iter()
            .flat_map(|r| r.versions)
            .collect()
    };
    if all_versions.len() != 1 {
        comparison["decision"] = json!("Inconclusive");
        comparison["reason"] = json!("model_identity_unstable_across_experiment");
    }
    let mut report = json!({"version":1,"model":runner.plan.config.model,"checkpoint":runner.plan.checkpoint,"plan":runner.plan,"root":root,"probe":probe,"search":history,"prompt_train":summary(&prompt_trials["prompt"]),"validation":validation,"promotion":promotion_comparison,"heldout":heldout.iter().map(|(a,r)|(a,summary(r))).collect::<BTreeMap<_,_>>(),"comparison":comparison,"prompt_comparison":compare(&heldout["baseline"],&heldout["prompt"],splits["heldout"].len()*runner.plan.repeats as usize,&runner.plan),"external":{"OpenCode":"not evaluated: no verified common protocol adapter","DSH":"not evaluated: optional adapter absent"},"spent_micro_usd":runner.spent()?,"training_micro_usd":training_cost,"estimated_break_even_tasks":if savings_per_task>0.0{Some((training_cost as f64/savings_per_task).ceil())}else{None}});
    if !runner.plan.deterministic
        && runner.plan.real_sources
        && selected != base
        && matches!(
            report["comparison"]["decision"].as_str(),
            Some("Significant Improvement" | "Efficiency Improvement")
        )
        && matches!(
            report["promotion"]["decision"].as_str(),
            Some("Significant Improvement" | "Efficiency Improvement")
        )
    {
        let mut config = runner.plan.config.clone();
        config.genome = selected;
        let saved=store.accept_training(&runner.plan.model_id,&runner.plan.checkpoint,config,json!({"profile":root.file_name().and_then(|v|v.to_str()).context("invalid validation identity")?,"validation":report["comparison"],"promotion":report["promotion"]}),None)?;
        report["saved_candidate"] = json!(saved.history.last().map(|c| c.id.clone()));
    }
    let path = root.join(format!("report-{}.json", store::id()));
    report["report_path"] = json!(path);
    store::export(&path, &report)?;
    crate::output(report)
}

pub fn prepare_research(destination: &Path) -> Result<PathBuf> {
    crate::platform::private_dir(destination)?;
    let manifest: Value = serde_json::from_str(include_str!("../benchmark/research-pilot.json"))?;
    let repos = destination.join("research-repos");
    crate::platform::private_dir(&repos)?;
    for (name, url) in [
        ("click", "https://github.com/pallets/click.git"),
        ("attrs", "https://github.com/python-attrs/attrs.git"),
        (
            "itsdangerous",
            "https://github.com/pallets/itsdangerous.git",
        ),
        ("packaging", "https://github.com/pypa/packaging.git"),
    ] {
        let case = ["train", "validation", "promotion", "heldout"]
            .iter()
            .flat_map(|s| manifest[*s].as_array().into_iter().flatten())
            .find(|c| c["project"] == name)
            .context("missing pinned project")?;
        let commit = case["git"]["commit"]
            .as_str()
            .context("missing pinned commit")?;
        let repo = repos.join(name);
        let git = |args: &[&str]| -> Result<()> {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()?;
            ensure!(
                status.success(),
                "cannot prepare pinned benchmark repository {name}"
            );
            Ok(())
        };
        crate::platform::private_dir(&repo)?;
        if !repo.join(".git").is_dir() {
            git(&["init", "--quiet"])?;
        }
        let exists = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?
            .success();
        if !exists {
            git(&["fetch", "--no-tags", "--depth=1", url, commit])?;
        }
    }
    let path = destination.join("research-pilot.json");
    if path.exists() {
        let previous: Value = store::read(&path)?;
        ensure!(
            previous == manifest,
            "existing suite differs from the bundled pilot; choose another destination"
        );
    } else {
        store::export(&path, &manifest)?;
    }
    // Verify every source and project split before returning.
    load_suite(Some(&path))?;
    Ok(path)
}
