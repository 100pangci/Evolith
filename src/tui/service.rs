// SPDX-License-Identifier: MPL-2.0
use crate::{
    experiments::{Experiment, Spec},
    genome, project,
    store::{self, Config, ModelEntry, Origin, Store},
    trace,
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Agent,
    Sessions,
    Models,
    Genome,
    Checkpoints,
    Training,
    Benchmark,
    Probe,
    Trace,
    Project,
    Settings,
}

impl Page {
    pub const NAV: [Page; 11] = [
        Self::Agent,
        Self::Sessions,
        Self::Models,
        Self::Genome,
        Self::Checkpoints,
        Self::Training,
        Self::Benchmark,
        Self::Probe,
        Self::Trace,
        Self::Project,
        Self::Settings,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Sessions => "Sessions",
            Self::Models => "Models",
            Self::Genome => "Genome",
            Self::Checkpoints => "Checkpoints",
            Self::Training => "Training",
            Self::Benchmark => "Benchmarks",
            Self::Probe => "Model probes",
            Self::Trace => "Trace inspector",
            Self::Project => "Workspace",
            Self::Settings => "Settings",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Agent => "Enter send · Shift+Enter newline · Ctrl+C cancel",
            Self::Sessions => "Enter open · /new · /rename · /branch · /delete",
            Self::Models => "Enter choose · /model-add · /model-edit · /model-test · /archive",
            Self::Genome => "/genome-edit · /genome-set · /genome-import · /genome-default",
            Self::Checkpoints => "Enter inspect · /checkpoint · /rollback · /compare · /lock",
            Self::Training => {
                "Enter inspect · /training-setup · /pause · /resume · /stop · /candidate"
            }
            Self::Benchmark => "Enter inspect · /benchmark-setup · /export",
            Self::Probe => "Enter inspect · /probe-setup · /export",
            Self::Trace => "Enter inspect · /find · /replay · /trace-compare · /trace-export",
            Self::Project => "Enter preview · /files · /status · /diff",
            Self::Settings => "/settings-edit · /theme · Ctrl+P command palette",
        }
    }
}

#[derive(Clone, Default)]
pub struct Panel {
    pub rows: Vec<(String, String)>,
    pub body: String,
    pub detail: Vec<String>,
    pub scores: Vec<(String, u64)>,
    pub progress: Vec<(f64, f64)>,
    pub tradeoff: Vec<(f64, f64)>,
}

pub fn pretty(value: &impl serde::Serialize) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

pub fn model(store: &Store, id: Option<&str>) -> Result<ModelEntry> {
    let id = id.context("choose a model in Models")?;
    store.model(id)
}

pub fn panel(store: &Store, page: Page, model_id: Option<&str>, workdir: &Path) -> Result<Panel> {
    let mut panel = Panel::default();
    match page {
        Page::Agent => {}
        Page::Sessions => {
            panel.rows = store.sessions()?;
        }
        Page::Models => {
            let default = store.settings()?.default_model;
            for entry in store.models()? {
                let active = entry.active()?;
                panel.rows.push((
                    entry.id.clone(),
                    format!(
                        "{} · {} / {}{}{}",
                        entry.alias,
                        active.config.model.provider,
                        active.config.model.id,
                        if entry.locked { " · locked" } else { "" },
                        if entry.archived { " · archived" } else { "" }
                    ),
                ));
                panel.detail.push(pretty(&json!({"alias":entry.alias,"default":default.as_deref()==Some(&entry.id),
                    "locked":entry.locked,"archived":entry.archived,"active":entry.active,"model":active.config.model,
                    "credential_env":active.config.credential_env,"history":entry.history.len(),
                    "training_runs":Experiment::list(store)?.iter().filter(|run| run.model_id==entry.id).count()}))?);
            }
        }
        Page::Genome => {
            let entry = model(store, model_id)?;
            let active = entry.active()?;
            let graph = active.config.genome["stages"]
                .as_object()
                .context("missing stages")?;
            panel.rows = graph
                .iter()
                .map(|(name, stage)| {
                    (
                        name.clone(),
                        format!(
                            "{name} · {} · {}",
                            stage["context"]["module"].as_str().unwrap_or(""),
                            stage["dispatch"].as_str().unwrap_or("")
                        ),
                    )
                })
                .collect();
            panel.detail = graph.values().map(pretty).collect::<Result<_>>()?;
            panel.body = format!(
                "{} · {}\nCheckpoint {} · {}\n{}\n\nState transitions\n{}\n\n{}",
                entry.alias,
                if entry.locked { "locked" } else { "unlocked" },
                active.id,
                active.hash,
                active.config.genome["system"].as_str().unwrap_or(""),
                graph
                    .iter()
                    .map(|(name, stage)| format!(
                        "{name} → {}",
                        stage["edges"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(event, target)| format!(
                                "{event} {}",
                                target.as_str().unwrap_or("")
                            ))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    ))
                    .collect::<Vec<_>>()
                    .join("\n"),
                pretty(&active.config.genome)?
            );
        }
        Page::Checkpoints => {
            let entry = model(store, model_id)?;
            panel.body = format!(
                "{} · {} · active {}",
                entry.alias,
                if entry.locked { "locked" } else { "unlocked" },
                entry.active
            );
            for item in entry.history.iter().rev() {
                panel.rows.push((
                    item.id.clone(),
                    format!(
                        "{} {} · {} · {}",
                        if item.id == entry.active {
                            "●"
                        } else {
                            "○"
                        },
                        item.id,
                        item.source,
                        item.reason
                    ),
                ));
                panel.detail.push(pretty(item)?);
            }
        }
        Page::Training | Page::Benchmark | Page::Probe => {
            let kind = match page {
                Page::Training => "train",
                Page::Benchmark => "benchmark",
                _ => "probe",
            };
            for run in Experiment::list(store)?
                .into_iter()
                .filter(|run| run.kind == kind || (kind == "benchmark" && run.kind == "frontier"))
            {
                panel.rows.push((
                    run.id.clone(),
                    format!(
                        "{} · {} / {}",
                        run.id, run.config.model.provider, run.config.model.id
                    ),
                ));
            }
        }
        Page::Trace => {
            let mut rows = std::fs::read_dir(store.root.join("traces"))?
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with(".jsonl"))
                .collect::<Vec<_>>();
            rows.sort_by(|a, b| b.cmp(a));
            panel.rows = rows.into_iter().map(|name| (name.clone(), name)).collect();
        }
        Page::Project => {
            panel.rows = project::files(workdir, "")
                .into_iter()
                .map(|name| (name.clone(), name))
                .collect();
            panel.body = project::status(workdir)
                .unwrap_or_else(|_| format!("Workspace\n{}", workdir.display()));
        }
        Page::Settings => {
            let settings = store.settings()?;
            let model_count = store.models()?.len();
            let fields=[
                ("General",format!("Application settings · {}
Launch model: {}",store.root.join("settings.json").display(),settings.default_model.as_deref().unwrap_or("first available"))),
                ("Appearance",format!("Theme: {}
Accent: {}",settings.theme,settings.accent.as_deref().unwrap_or("theme default"))),
                ("Keybindings",format!("Ctrl+{} palette · Ctrl+Q quit
Ctrl+C cancel turn · Alt+C cancel current model request
F1–F11 pages · Ctrl+S submit/config save",settings.command_palette_key)),
                ("Models",format!("{model_count} configured model(s)
Use Models to edit a scoped versioned configuration.")),
                ("Agent",pretty(&settings.limits)?),
                ("Permissions",format!("Read and search enabled: {}
Persisted exact rules:
{}
Unmatched mutating operations require a user decision.",settings.allow_read,pretty(&settings.permission_rules)?)),
                ("Training","Budgets and optimizer settings are committed per experiment from /training-setup.".into()),
                ("Storage",format!("Local state: {}
The session record pins its model and checkpoint.",store.root.display())),
                ("Network","Endpoint, pricing and credential environment reference come from the pinned model configuration.".into()),
                ("Privacy",format!("Keep full trace payloads: {}
Credential values and streaming reasoning stay out of trace payloads.",settings.trace_payloads)),
                ("Diagnostics",format!("Evolith {}
Runtime: Rust · terminal frontend: Ratatui
Benchmark sandbox: Bubblewrap",env!("CARGO_PKG_VERSION"))),
            ];
            for (name, body) in fields {
                panel.rows.push((name.into(), name.into()));
                panel.detail.push(body);
            }
        }
    }
    Ok(panel)
}

pub fn trace_path(store: &Store, name: &str) -> Result<PathBuf> {
    let id = name.strip_suffix(".jsonl").unwrap_or(name);
    Ok(store
        .root
        .join("traces")
        .join(format!("{}.jsonl", store::part(id)?)))
}

pub fn trace_panel(store: &Store, name: &str) -> Result<Panel> {
    let file = trace_path(store, name)?;
    let events = trace::read(&file)?;
    let can_replay = events
        .iter()
        .any(|entry| entry["event"] == "finish" && entry.get("payload").is_some())
        && !events
            .iter()
            .any(|entry| entry["data"]["payload_redacted"] == true);
    let mut panel = Panel {
        body: format!(
            "{} · {} events · {}\n\nSelect an event and press Enter to inspect.",
            file.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(name),
            events.len(),
            if can_replay {
                "recorded replay available"
            } else {
                "recorded replay unavailable"
            }
        ),
        ..Panel::default()
    };
    for event in events.iter().rev().take(400) {
        let sequence = event["seq"].to_string();
        let kind = event["event"].as_str().unwrap_or("");
        let state = event["data"]["stage"]
            .as_str()
            .or_else(|| event["data"]["name"].as_str())
            .unwrap_or("");
        panel.rows.push((
            sequence.clone(),
            format!("{sequence:<5} {kind:<19} {state}"),
        ));
        panel
            .detail
            .push(pretty(event)?.chars().take(52_000).collect());
    }
    Ok(panel)
}

pub fn experiment(store: &Store, id: &str) -> Result<Experiment> {
    store::read(
        &store
            .root
            .join("experiments")
            .join(store::part(id)?)
            .join("experiment.json"),
    )
}

fn result_line(name: &str, value: &Value) -> String {
    let count = value["runs"].as_u64().unwrap_or_default();
    let passed = value["successes"].as_u64().unwrap_or_default();
    let tokens = value["metrics"]["accounted_tokens"]
        .as_u64()
        .unwrap_or_default();
    let time = value["metrics"]["elapsed_ms"].as_u64().unwrap_or_default();
    let cost = value["metrics"]["priced_requests"]
        .as_u64()
        .filter(|x| *x > 0)
        .and_then(|_| value["metrics"]["measured_micro_usd"].as_u64())
        .map(|usd| format!("est ${:.6}", usd as f64 / 1e6))
        .unwrap_or_else(|| "cost —".into());
    format!(
        "{name:<21} {passed:>2}/{count:<2} pass   {tokens:>9} tok   {:>7.2}s   {cost}",
        time as f64 / 1000.0
    )
}

pub fn dashboard(store: &Store, id: &str) -> Result<Panel> {
    let run = experiment(store, id)?;
    let data = run.dashboard(store)?;
    let mode = data["mode"].as_str().unwrap_or("unavailable");
    let mut body = format!(
        "{} · {} / {}
{} · {} · pinned checkpoint {}

",
        run.id, run.config.model.provider, run.config.model.id, run.kind, mode, run.checkpoint
    );
    let mut panel = Panel {
        progress: run.trial_progress(store).unwrap_or_default(),
        ..Panel::default()
    };
    if let Some(selected) = data["selected"].as_str() {
        body.push_str(&format!(
            "Selected  {selected}
Pareto    {}
",
            data["pareto"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if let Some(tokens) = data["budget"]["accounted_tokens"].as_u64() {
            body.push_str(&format!(
                "Budget    {tokens}/{} tokens · {} concurrent
",
                run.spec.budget_tokens, run.spec.concurrency
            ));
        }
        let decision = &data["promotion_decision"];
        if let Some(status) = decision["decision"].as_str() {
            body.push_str(&format!(
                "Promotion {status} · {}\n",
                decision["reason"].as_str().unwrap_or("")
            ));
        }
        for generation in data["generations"].as_array().into_iter().flatten() {
            let number = generation["generation"].as_u64().unwrap_or_default();
            let incumbent = generation["incumbent"].as_str().unwrap_or_default();
            body.push_str(&format!("Generation {number} · {incumbent}\n"));
            for candidate in generation["candidates"].as_array().into_iter().flatten() {
                let name = candidate["name"].as_str().unwrap_or_default();
                let axis = candidate["change"]["axis"].as_str().unwrap_or_default();
                panel.rows.push((
                    name.into(),
                    format!("{name} · generation {number} · {axis}"),
                ));
                panel.detail.push(pretty(candidate)?);
            }
        }
        for (name, probe) in data["fingerprint"]["probes"]
            .as_object()
            .into_iter()
            .flatten()
        {
            body.push_str(&result_line(name, probe));
            body.push('\n');
        }
        for (split, title) in [
            ("train", "Training"),
            ("validation", "Validation"),
            ("promotion", "Promotion evaluation"),
            ("heldout", "Historical holdout evaluation"),
        ] {
            if !data[split].is_object() {
                continue;
            }
            body.push_str(&format!(
                "
{title}
"
            ));
            for (name, row) in data[split].as_object().into_iter().flatten() {
                body.push_str(&result_line(name, row));
                body.push('\n');
                if split == "validation" {
                    if let Some(score) = row["success_rate"].as_f64() {
                        if let Some(tokens) = row["metrics"]["accounted_tokens"].as_f64() {
                            panel.tradeoff.push((tokens, score * 100.0));
                        }
                        panel
                            .scores
                            .push((name.clone(), (score * 100.0).round() as u64));
                    }
                }
            }
        }
    } else if let Some(measurements) = data["measurements"].as_object() {
        for (name, row) in measurements {
            let summary = &row["summary"];
            body.push_str(&result_line(name, summary));
            body.push('\n');
            panel
                .rows
                .push((name.clone(), format!("{name} · {}", row["limits"])));
            panel.detail.push(pretty(row)?);
            if let (Some(tokens), Some(rate)) = (
                summary["metrics"]["accounted_tokens"].as_f64(),
                summary["success_rate"].as_f64(),
            ) {
                panel.tradeoff.push((tokens, rate * 100.0));
            }
        }
    } else if let Some(summary) = data["summary"].as_object() {
        body.push_str(&format!(
            "Suite {}
Measured {}

{}
",
            data["suite_hash"].as_str().unwrap_or(""),
            data["created_at"].as_str().unwrap_or(""),
            result_line(
                data["split"].as_str().unwrap_or("measurements"),
                &Value::Object(summary.clone())
            )
        ));
        for (name, row) in data["observations"].as_object().into_iter().flatten() {
            body.push_str(&result_line(name, row));
            body.push('\n');
            if let Some(score) = row["success_rate"].as_f64() {
                panel
                    .scores
                    .push((name.clone(), (score * 100.0).round() as u64));
            }
        }
        for case in data["cases"].as_array().into_iter().flatten().take(200) {
            let name = case["case"].as_str().unwrap_or("case");
            panel.rows.push((
                name.into(),
                format!(
                    "{name} · {} · {}",
                    if case["success"] == true {
                        "passed"
                    } else {
                        "failed"
                    },
                    case["status"].as_str().unwrap_or("")
                ),
            ));
            panel.detail.push(pretty(case)?);
        }
    } else {
        let control = data["control"]["desired"].as_str().unwrap_or("run");
        let phase = data["progress"]["phase"].as_str().unwrap_or("initializing");
        for generation in data["generations"].as_array().into_iter().flatten() {
            if let (Some(number), Some(incumbent), Some(tokens)) = (
                generation["generation"].as_u64(),
                generation["incumbent"].as_str(),
                generation["cost"]["accounted_tokens"].as_u64(),
            ) {
                body.push_str(&format!(
                    "Generation {number} · {incumbent} · {tokens} tokens\n"
                ));
            }
        }
        body.push_str(&format!(
            "Phase     {phase}
Control   {control}
Process   {}

",
            data["process"]["status"].as_str().unwrap_or("preparing")
        ));
        let running = data["progress"]["running"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        body.push_str(&format!(
            "In flight {}
Remaining {}

",
            running.join(", "),
            data["progress"]["remaining"].as_u64().unwrap_or(0)
        ));
        for row in data["trials"].as_array().into_iter().flatten() {
            body.push_str(&format!(
                "{} · {} trials · {} tokens reserved or charged
",
                row["status"].as_str().unwrap_or(""),
                row["count"],
                row["accounted_tokens"]
            ));
        }
        body.push_str(&format!(
            "Limit     {} tokens · {}s · {} concurrent
USD cap   {}
",
            run.spec.budget_tokens,
            run.spec.budget_seconds,
            run.spec.concurrency,
            run.spec
                .budget_micro_usd
                .map(|cost| format!("${:.6}", cost as f64 / 1e6))
                .unwrap_or_else(|| "unset".into())
        ));
    }
    let errors = run.path(store).join("stderr.log");
    if let Ok(file) = std::fs::read_to_string(errors) {
        if !file.trim().is_empty() {
            body.push_str(
                "
Optimizer log
",
            );
            body.extend(
                file.chars()
                    .rev()
                    .take(1500)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev(),
            );
        }
    }
    panel.body = body;
    Ok(panel)
}

pub fn compare_experiments(store: &Store, left: &str, right: &str) -> Result<String> {
    let mut details = Vec::new();
    for id in [left, right] {
        let run = experiment(store, id)?;
        let report = run.report(store)?;
        let (split, result) = if let Some(name) = report["selected"].as_str() {
            if report["promotion"][name].is_object() {
                ("promotion", &report["promotion"][name])
            } else if report["heldout"][name].is_object() {
                ("heldout", &report["heldout"][name])
            } else {
                ("validation", &report["validation"][name])
            }
        } else {
            (
                report["split"].as_str().unwrap_or("unknown"),
                &report["summary"],
            )
        };
        details.push(format!(
            "{} / {} · {} · {} · {}
{}",
            run.config.model.provider,
            run.config.model.id,
            report["mode"].as_str().unwrap_or(""),
            split,
            report["suite_hash"]
                .as_str()
                .unwrap_or("see Profile suite hash"),
            result_line(id, result)
        ));
    }
    Ok(details.join(
        "

",
    ))
}

pub fn browse_suite(path: Option<&Path>) -> Result<Panel> {
    let suite: Value = path
        .map(store::read)
        .transpose()?
        .unwrap_or(serde_json::from_str(include_str!(
            "../../benchmark/coding.json"
        ))?);
    let mut panel = Panel {
        body: format!(
            "{} · version {}
Select a task to inspect its visible input.",
            suite["name"].as_str().unwrap_or("suite"),
            suite["version"]
        ),
        ..Panel::default()
    };
    for split in ["train", "validation", "promotion", "heldout", "probe"] {
        for case in suite[split].as_array().into_iter().flatten() {
            let id = case["id"].as_str().unwrap_or("");
            panel.rows.push((id.into(), format!("{split:<11} {id}")));
            panel
                .detail
                .push(case["task"].as_str().unwrap_or("").into());
        }
    }
    Ok(panel)
}

pub fn compare(store: &Store, model_id: &str, a: &str, b: &str) -> Result<String> {
    let entry = store.model(model_id)?;
    let lookup = |id| {
        entry
            .history
            .iter()
            .find(|item| item.id == id)
            .context("checkpoint not found")
    };
    let left = pretty(lookup(a)?)?;
    let right = pretty(lookup(b)?)?;
    Ok(TextDiff::from_lines(&left, &right)
        .iter_all_changes()
        .map(|change| {
            let mark = match change.tag() {
                ChangeTag::Equal => " ",
                ChangeTag::Delete => "-",
                ChangeTag::Insert => "+",
            };
            format!("{mark}{change}")
        })
        .collect())
}

#[derive(Clone, Debug)]
pub enum Form {
    CreateModel,
    EditModel(String, String),
    Genome(String, String),
    Settings,
    Experiment(String, String, String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewModel {
    alias: String,
    config: Config,
}

pub fn form(store: &Store, kind: &Form) -> Result<String> {
    match kind {
        Form::CreateModel => {
            let model = serde_json::from_str(include_str!("../../benchmark/model.example.json"))?;
            pretty(&json!({"alias":"New model","config":Config::from_model(model)?}))
        }
        Form::EditModel(id, _) => pretty(&store.model(id)?.active()?.config),
        Form::Genome(id, _) => pretty(&store.model(id)?.active()?.config.genome),
        Form::Settings => pretty(&store.settings()?),
        Form::Experiment(kind, ..) if kind == "frontier" => pretty(&Spec {
            split: "validation".into(),
            frontier_plan: Some(json!({
                "levels":[
                    {"requests":6,"tokens_per_run":125000,"seconds_per_run":45},
                    {"requests":12,"tokens_per_run":250000,"seconds_per_run":90}
                ],
                "genomes":{}
            })),
            ..Spec::default()
        }),
        Form::Experiment(..) => pretty(&Spec::default()),
    }
}

#[derive(Default)]
pub struct Saved {
    pub model: Option<String>,
    pub experiment: Option<Experiment>,
}

pub fn save_form(
    store: &Store,
    kind: &Form,
    text: &str,
    workdir: &Path,
    deterministic_test: bool,
) -> Result<Saved> {
    let mut result = Saved::default();
    match kind {
        Form::CreateModel => {
            let value: NewModel = serde_json::from_str(text)?;
            result.model = Some(store.create_model(&value.alias, value.config)?.id);
        }
        Form::EditModel(id, parent) | Form::Genome(id, parent) => {
            let value: Value = serde_json::from_str(text)?;
            let entry = store.model(id)?;
            let mut config = entry
                .history
                .iter()
                .find(|item| item.id == *parent)
                .context("checkpoint missing")?
                .config
                .clone();
            let genome_edit = matches!(kind, Form::Genome(..));
            if genome_edit {
                config.genome = value;
            } else {
                config = serde_json::from_value(value)?;
            }
            store.commit(
                id,
                config,
                store::Commit {
                    parent,
                    reason: if genome_edit {
                        "Genome candidate"
                    } else {
                        "Connection configuration"
                    },
                    origin: Origin::User,
                    activate: !genome_edit,
                    metrics: None,
                },
            )?;
            result.model = Some(id.clone());
        }
        Form::Settings => store.update_settings(&serde_json::from_str(text)?)?,
        Form::Experiment(kind, id, checkpoint) => {
            let entry = store.model(id)?;
            let item = entry
                .history
                .iter()
                .find(|item| &item.id == checkpoint)
                .context("checkpoint missing")?;
            let mut spec: Spec = serde_json::from_str(text)?;
            if let Some(path) = &spec.suite {
                let path = path.canonicalize()?;
                ensure!(
                    !path.starts_with(workdir),
                    "use a custom suite outside the agent workspace"
                );
                spec.suite = Some(path);
            }
            result.experiment = Some(Experiment::create(
                store,
                kind,
                id,
                checkpoint,
                item.config.clone(),
                spec,
                deterministic_test,
            )?);
        }
    }
    Ok(result)
}

pub fn candidate(store: &Store, id: &str) -> Result<()> {
    crate::experiments::accept(store, id, false)
}

pub fn genome_change(
    store: &Store,
    id: &str,
    transform: impl FnOnce(&mut Value) -> Result<()>,
    reason: &str,
    activate: bool,
) -> Result<()> {
    let entry = store.model(id)?;
    let mut config = entry.active()?.config.clone();
    transform(&mut config.genome)?;
    store.commit(
        id,
        config,
        store::Commit {
            parent: &entry.active,
            reason,
            origin: Origin::User,
            activate,
            metrics: None,
        },
    )?;
    Ok(())
}

pub fn validate_form(kind: &Form, draft: &str) -> Result<()> {
    match kind {
        Form::Genome(..) => {
            genome::load(&serde_json::from_str(draft)?)?;
        }
        Form::CreateModel => serde_json::from_str::<NewModel>(draft)?.config.validate()?,
        Form::EditModel(..) => serde_json::from_str::<Config>(draft)?.validate()?,
        Form::Settings => {
            serde_json::from_str::<store::Settings>(draft)?;
        }
        Form::Experiment(..) => {
            serde_json::from_str::<Spec>(draft)?;
        }
    }
    Ok(())
}
