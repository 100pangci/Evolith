// SPDX-License-Identifier: MPL-2.0
use crate::{
    control::{Gate, Notices},
    genome, model, runtime,
    store::{self, Config, Store, Turn},
    trace, workspace,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::oneshot;

pub struct Invocation {
    pub model: model::Model,
    pub value: Value,
    pub mode: &'static str,
    pub limits: runtime::Limits,
    pub workdir: PathBuf,
    pub trace: PathBuf,
    pub trace_payloads: bool,
    pub resume: bool,
    pub allow_edit: bool,
    pub allow_command: bool,
    pub task: String,
    pub key: Option<String>,
    pub prior: Vec<Value>,
}

pub async fn execute(
    input: Invocation,
    gate: Option<Gate>,
    notices: Option<Notices>,
) -> Result<runtime::Summary> {
    let model = input.model;
    let value = input.value;
    let limits = input.limits;
    let mode = input.mode;
    let key = input.key;
    let prior = input.prior;
    if mode == "deterministic_test" {
        let url = reqwest::Url::parse(&model.base_url)?;
        ensure!(
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            "test service must be loopback"
        );
    }
    let genome = genome::load(&value)?;
    ensure!(
        (1..=86400).contains(&limits.seconds)
            && (1..=1000).contains(&limits.requests)
            && limits.tokens > 0,
        "invalid runtime limits"
    );
    ensure!(
        !input.resume || !model.echo_reasoning.unwrap_or(false),
        "reasoning-echo sessions cannot resume from a trace"
    );
    ensure!(
        limits.micro_usd.is_none() || model.pricing.is_some(),
        "cost limit requires model pricing"
    );
    let working = input.workdir.canonicalize()?;
    if let Ok(state) = Store::default_root().and_then(|path| Ok(path.canonicalize()?)) {
        ensure!(
            !state.starts_with(&working),
            "workspace exposes the trusted state directory"
        );
    }
    ensure!(
        working.is_dir() && working != Path::new("/"),
        "invalid working directory"
    );
    let parent = input
        .trace
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&working),
        "trace must be outside the working directory"
    );
    let path = parent.join(input.trace.file_name().context("trace filename required")?);
    ensure!(!path.is_symlink(), "trace cannot be a symbolic link");
    let permissions = json!({"edit":input.allow_edit,"command":input.allow_command});
    let genome_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?));
    let identity_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&model)?));
    let metadata = json!({
        "runtime":env!("CARGO_PKG_VERSION"),"mode":mode,"permissions":permissions,
        "genome":{"schema_version":value["schema_version"],"name":value["name"],"sha256":genome_hash},
        "model":{"id":model.id,"provider":model.provider,"checkpoint":model.checkpoint,"sha256":identity_hash}
    });
    let mut header =
        json!({"model":model,"genome":value,"task":input.task,"limits":limits,"workspace":working});
    if !prior.is_empty() {
        header["prior"] = json!(prior);
    }
    let workspace = Arc::new(workspace::Workspace {
        root: working,
        allow_edit: input.allow_edit,
        allow_command: input.allow_command,
    });
    let mut trace = trace::Trace::open(&path, input.trace_payloads, input.resume)?;
    if let Some(secret) = key.as_deref() {
        trace.add_secret(secret);
    }
    let snapshot = {
        let workspace = workspace.clone();
        tokio::task::spawn_blocking(move || workspace.snapshot()).await??
    };
    let state = if input.resume {
        let events = trace::read(&path)?;
        let start = crate::start_event(&events)?;
        ensure!(
            start["data"] == metadata && start["payload"] == header,
            "resume requires original model, task, options and workspace"
        );
        runtime::State::resume(&events, &snapshot)?
    } else {
        trace.event("start", metadata, Some(header))?;
        trace.event("workspace_start", json!({"files":snapshot}), None)?;
        runtime::State::fresh(&genome, snapshot)
    };
    let adapter = model::Adapter::new(&model, key)?;
    let mut summary = runtime::Run {
        model: &model,
        genome: &genome,
        task: &input.task,
        prior: &prior,
        limits: &limits,
        events: trace::EventBus {
            journal: Some(&mut trace),
            notices,
        },
        backend: runtime::Backend::Live {
            adapter,
            workspace,
            gate,
        },
    }
    .run(state)
    .await?;
    summary.answer = trace.redact_text(&summary.answer);
    Ok(summary)
}

pub async fn chat(
    store: Store,
    session_id: String,
    task: String,
    gate: Gate,
    mut cancel: oneshot::Receiver<()>,
    deterministic_test: bool,
) -> Result<Turn> {
    let (session, settings) = {
        let store = store.clone();
        let id = session_id.clone();
        tokio::task::spawn_blocking(move || {
            Ok::<_, anyhow::Error>((store.session(&id)?, store.settings()?))
        })
        .await??
    };
    ensure!(
        session.deterministic_test == deterministic_test,
        "session uses a different experiment mode"
    );
    ensure!(
        session.hash == session.config.hash()?,
        "pinned session configuration has changed"
    );
    let working = store.workspace(&session.workdir)?;
    let _workspace_lease = store.lease_workspace(&working)?;
    let captured = if settings.project_checkpoints {
        let root = working.clone();
        let result =
            tokio::task::spawn_blocking(move || crate::project_checkpoint::capture(&root)).await?;
        match result {
            Ok(capture) => Some(capture),
            Err(error) => {
                let _ = gate
                    .notices
                    .send(json!({"event":"workspace_warning","data":{"text":error.to_string()}}));
                None
            }
        }
    } else {
        None
    };
    let project_root = working.clone();
    let trace_id = format!("{}-{}.jsonl", session.id, store::id());
    let request = Invocation {
        model: session.config.model.clone(),
        value: session.config.genome.clone(),
        mode: if deterministic_test {
            "deterministic_test"
        } else {
            "live"
        },
        limits: settings.limits,
        workdir: working,
        trace: store.root.join("traces").join(&trace_id),
        trace_payloads: settings.trace_payloads,
        resume: false,
        allow_edit: true,
        allow_command: true,
        task: task.clone(),
        key: if deterministic_test {
            None
        } else {
            session.config.key()
        },
        prior: session.context(),
    };
    let notices = Some(gate.notices.clone());
    let run = tokio::select! {
        result = execute(request, Some(gate), notices) => Some(result),
        _ = &mut cancel => None,
    };
    let mut turn = match run {
        Some(Ok(summary)) => Turn {
            user: task,
            answer: summary.answer,
            status: summary.status,
            trace: Some(trace_id),
            metrics: serde_json::to_value(summary.metrics)?,
            code_checkpoint: None,
        },
        Some(Err(error)) => Turn {
            user: task,
            answer: format!("{error:#}"),
            status: "error".into(),
            trace: Some(trace_id),
            metrics: Value::Null,
            code_checkpoint: None,
        },
        None => Turn {
            user: task,
            answer: String::new(),
            status: "cancelled".into(),
            trace: Some(trace_id),
            metrics: Value::Null,
            code_checkpoint: None,
        },
    };
    if let Some(captured) = captured {
        let store = store.clone();
        match tokio::task::spawn_blocking(move || captured.finish(&store, &project_root)).await? {
            Ok(id) => turn.code_checkpoint = id,
            Err(error) => turn.metrics["code_checkpoint_error"] = json!(error.to_string()),
        }
    }
    let mut redacted = serde_json::to_value(&turn)?;
    trace::Redactor::new()?.scrub(&mut redacted);
    turn = serde_json::from_value(redacted)?;
    let result = turn.clone();
    tokio::task::spawn_blocking(move || {
        store.change_session(&session_id, |session| {
            if session.turns.is_empty() {
                session.title = turn
                    .user
                    .lines()
                    .next()
                    .unwrap_or("New session")
                    .chars()
                    .take(72)
                    .collect();
            }
            session.turns.push(turn);
            Ok(())
        })
    })
    .await??;
    Ok(result)
}

pub async fn test_model(config: Config, deterministic_test: bool) -> Result<Value> {
    config.validate()?;
    let request = json!({"model":config.model.id,"messages":[{"role":"user","content":"Reply with OK."}],"stream":true});
    let started = std::time::Instant::now();
    if deterministic_test {
        let url = reqwest::Url::parse(&config.model.base_url)?;
        ensure!(
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            "test service must be loopback"
        );
    }
    let adapter = model::Adapter::new(
        &config.model,
        if deterministic_test {
            None
        } else {
            config.key()
        },
    )?;
    let reply = adapter
        .complete(&request, std::time::Duration::from_secs(30), None)
        .await?;
    Ok(
        json!({"server_model":reply.server_model,"usage":reply.usage,"latency_ms":started.elapsed().as_millis(),"finish_reason":reply.finish_reason}),
    )
}

pub enum RerunAuthorization {
    Environment,
    Pinned(Box<Config>),
}

pub async fn trace_invocation(
    file: &Path,
    root: PathBuf,
    destination: PathBuf,
    authorization: RerunAuthorization,
    trace_payloads: bool,
    permissions: Option<(bool, bool)>,
) -> Result<Invocation> {
    let file = file.to_owned();
    tokio::task::spawn_blocking(move || {
        let events = trace::read(&file)?;
        let start = crate::start_event(&events)?;
        ensure!(
            start["data"]["mode"] == "live" && start["data"]["payload_redacted"] != true,
            "rerun requires an unredacted live session header"
        );
        let header = &start["payload"];
        let model: model::Model =
            serde_json::from_value(header["model"].clone()).context("trace payloads required")?;
        let key = match authorization {
            RerunAuthorization::Environment => std::env::var("HARNESS_API_KEY").ok(),
            RerunAuthorization::Pinned(config) => {
                ensure!(
                    config.model == model,
                    "trace model does not match the selected credential scope"
                );
                config.key()
            }
        };
        let observed = &start["data"]["permissions"];
        let actual = (
            observed["edit"]
                .as_bool()
                .context("missing edit permission")?,
            observed["command"]
                .as_bool()
                .context("missing command permission")?,
        );
        ensure!(
            permissions.is_none_or(|value| value == actual),
            "rerun requires original permissions"
        );
        let workspace = workspace::Workspace {
            root: root.canonicalize()?,
            allow_edit: actual.0,
            allow_command: actual.1,
        };
        let recorded = events
            .iter()
            .find(|event| event["event"] == "workspace_start")
            .context("missing starting workspace")?;
        ensure!(
            serde_json::to_value(workspace.snapshot()?)? == recorded["data"]["files"],
            "rerun workspace does not match the recorded starting state"
        );
        Ok(Invocation {
            model,
            value: header["genome"].clone(),
            mode: "live",
            limits: serde_json::from_value(header["limits"].clone())?,
            workdir: workspace.root,
            trace: destination,
            trace_payloads,
            resume: false,
            allow_edit: actual.0,
            allow_command: actual.1,
            task: header["task"]
                .as_str()
                .context("missing recorded task")?
                .into(),
            key,
            prior: header["prior"].as_array().cloned().unwrap_or_default(),
        })
    })
    .await?
}
