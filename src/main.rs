// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

mod genome;
mod model;
mod runtime;
mod sandbox;
mod trace;
mod workspace;

use anyhow::{ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(version, about = "Evolith trainable coding-agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Execute a task with the selected model and Genome
    Run(RunArgs),
    /// Validate and resolve a Genome or Profile
    Validate {
        file: PathBuf,
        #[arg(long)]
        profile: bool,
    },
    /// Inspect, compare, export, or replay a trace
    Trace {
        #[command(subcommand)]
        command: TraceCommand,
    },
    /// Run objective benchmark cases
    Benchmark(Forward),
    /// Search for a model-specific Genome
    Train(Forward),
    /// Evaluate a Profile on a requested split
    Evaluate(Forward),
    /// Measure observable model behavior
    Probe(Forward),
    /// Manage versioned Profiles
    Profile(Forward),
    #[command(hide = true)]
    Sandbox(SandboxArgs),
}

#[derive(Args)]
#[command(trailing_var_arg = true, disable_help_flag = true)]
struct Forward {
    #[arg(allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Subcommand)]
enum TraceCommand {
    Inspect {
        file: PathBuf,
        #[arg(long)]
        event: Option<String>,
    },
    Export {
        file: PathBuf,
        output: PathBuf,
    },
    Compare {
        left: PathBuf,
        right: PathBuf,
    },
    Rerun {
        file: PathBuf,
        #[arg(long)]
        workdir: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        allow_edit: bool,
        #[arg(long)]
        allow_command: bool,
        #[arg(long)]
        trace_payloads: bool,
    },
    Replay {
        file: PathBuf,
    },
}

#[derive(Args)]
struct RunArgs {
    #[arg(long)]
    model: PathBuf,
    #[arg(long, conflicts_with = "profile")]
    genome: Option<PathBuf>,
    #[arg(long)]
    profile: Option<PathBuf>,
    #[arg(long)]
    task: String,
    #[arg(long, default_value = ".")]
    workdir: PathBuf,
    #[arg(long)]
    trace: PathBuf,
    #[arg(long)]
    trace_payloads: bool,
    #[arg(long)]
    progress: bool,
    #[arg(long, requires = "trace_payloads")]
    resume: bool,
    #[arg(long)]
    allow_edit: bool,
    #[arg(long)]
    allow_command: bool,
    #[arg(long, default_value_t = 12)]
    requests: u64,
    #[arg(long, default_value_t = 1_000_000)]
    tokens: u64,
    #[arg(long, default_value_t = 180)]
    seconds: u64,
    #[arg(long)]
    micro_usd: Option<u64>,
    #[arg(long, hide = true)]
    deterministic_test: bool,
}

#[derive(Args)]
struct SandboxArgs {
    #[arg(long)]
    workdir: PathBuf,
    #[arg(long, default_value_t = 10)]
    seconds: u64,
    #[arg(last = true, required = true)]
    argv: Vec<String>,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = fs::File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 4 * 1024 * 1024,
        "JSON file exceeds limit"
    );
    Ok(serde_json::from_reader(file)?)
}

fn output(mut value: Value) -> Result<()> {
    trace::Redactor::new()?.scrub(&mut value);
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}

fn profile(value: &Value) -> Result<()> {
    genome::validate_schema(value, genome::PROFILE_SCHEMA)?;
    genome::load(&value["genome"])?;
    let model: model::Model = serde_json::from_value(value["model"].clone())?;
    model.validate()?;
    ensure!(
        value["runtime"] == env!("CARGO_PKG_VERSION"),
        "incompatible runtime version"
    );
    Ok(())
}

fn start_event(events: &[Value]) -> Result<&Value> {
    let entry = events.first().context("missing session start")?;
    ensure!(
        entry["event"] == "start" && entry["data"]["runtime"] == env!("CARGO_PKG_VERSION"),
        "unsupported session start"
    );
    Ok(entry)
}

async fn run(args: RunArgs) -> Result<()> {
    let model: model::Model = read_json(&args.model)?;
    model.validate()?;
    let mode = if args.deterministic_test {
        let url = reqwest::Url::parse(&model.base_url)?;
        ensure!(
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            "test service must be loopback"
        );
        "deterministic_test"
    } else {
        "live"
    };
    let value = match (&args.genome, &args.profile) {
        (Some(path), _) => read_json(path)?,
        (_, Some(path)) => {
            let value: Value = read_json(path)?;
            profile(&value)?;
            ensure!(
                value["model"] == serde_json::to_value(&model)?,
                "profile model identity differs"
            );
            ensure!(value["mode"] == mode, "profile experiment mode differs");
            value["genome"].clone()
        }
        _ => serde_json::from_str(genome::DEFAULT)?,
    };
    let genome = genome::load(&value)?;
    let limits = runtime::Limits {
        requests: args.requests,
        tokens: args.tokens,
        seconds: args.seconds,
        micro_usd: args.micro_usd,
    };
    ensure!(
        (1..=86400).contains(&limits.seconds)
            && (1..=1000).contains(&limits.requests)
            && limits.tokens > 0,
        "invalid runtime limits"
    );
    ensure!(
        !args.resume || !model.echo_reasoning.unwrap_or(false),
        "reasoning-echo sessions cannot resume from a trace"
    );
    ensure!(
        limits.micro_usd.is_none() || model.pricing.is_some(),
        "cost limit requires model pricing"
    );
    let working = args.workdir.canonicalize()?;
    ensure!(
        working.is_dir() && working != Path::new("/"),
        "invalid working directory"
    );
    let parent = args
        .trace
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&working),
        "trace must be outside the working directory"
    );
    let path = parent.join(args.trace.file_name().context("trace filename required")?);
    ensure!(!path.is_symlink(), "trace cannot be a symbolic link");
    let permissions = json!({"edit":args.allow_edit,"command":args.allow_command});
    let genome_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?));
    let identity_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&model)?));
    let metadata = json!({
        "runtime":env!("CARGO_PKG_VERSION"),"mode":mode,"permissions":permissions,
        "genome":{"schema_version":value["schema_version"],"name":value["name"],"sha256":genome_hash},
        "model":{"id":model.id,"provider":model.provider,"checkpoint":model.checkpoint,"sha256":identity_hash}
    });
    let header =
        json!({"model":model,"genome":value,"task":args.task,"limits":limits,"workspace":working});
    let workspace = Arc::new(workspace::Workspace {
        root: working,
        allow_edit: args.allow_edit,
        allow_command: args.allow_command,
    });
    let mut trace = trace::Trace::open(&path, args.trace_payloads, args.resume)?;
    let snapshot = workspace.snapshot()?;
    let state = if args.resume {
        let events = trace::read(&path)?;
        let start = start_event(&events)?;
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
    let key = if args.deterministic_test {
        None
    } else {
        std::env::var("HARNESS_API_KEY").ok()
    };
    let adapter = model::Adapter::new(&model, key)?;
    let (notices, progress) = if args.progress {
        let (sender, mut receiver) = tokio::sync::broadcast::channel::<Value>(64);
        let subscriber = tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => eprintln!("{event}"),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        eprintln!("progress skipped {count} events; consult the trace");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        (Some(sender), Some(subscriber))
    } else {
        (None, None)
    };
    let runner = runtime::Run {
        model: &model,
        genome: &genome,
        task: &args.task,
        limits: &limits,
        events: trace::EventBus {
            journal: Some(&mut trace),
            notices,
        },
        backend: runtime::Backend::Live { adapter, workspace },
    };
    let result = tokio::select! {
        result = runner.run(state) => result.and_then(|summary| output(serde_json::to_value(summary)?)),
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into).and_then(|_| Err(anyhow::anyhow!("run cancelled"))),
    };
    if let Some(subscriber) = progress {
        subscriber.await?;
    }
    result
}

async fn trace_command(command: TraceCommand) -> Result<()> {
    match command {
        TraceCommand::Inspect { file, event } => {
            for entry in trace::read(&file)? {
                if event.as_ref().is_none_or(|name| entry["event"] == *name) {
                    println!("{}", serde_json::to_string(&entry)?);
                }
            }
        }
        TraceCommand::Export { file, output } => {
            trace::read(&file)?;
            let mut destination = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(output)?;
            io::copy(&mut fs::File::open(file)?, &mut destination)?;
            destination.flush()?;
        }
        TraceCommand::Compare { left, right } => {
            let finish = |path| -> Result<Value> {
                let events = trace::read(path)?;
                let event = events
                    .iter()
                    .find(|event| event["event"] == "finish")
                    .context("missing finish event")?;
                Ok(event["data"].clone())
            };
            output(json!({"left":finish(&left)?,"right":finish(&right)?}))?;
        }
        TraceCommand::Rerun {
            file,
            workdir,
            output,
            allow_edit,
            allow_command,
            trace_payloads,
        } => {
            let events = trace::read(&file)?;
            let start = start_event(&events)?;
            ensure!(
                start["data"]["mode"] == "live" && start["data"]["payload_redacted"] != true,
                "rerun requires an unredacted live session header"
            );
            ensure!(
                start["data"]["permissions"] == json!({"edit":allow_edit,"command":allow_command}),
                "rerun requires original permissions"
            );
            let header = &start["payload"];
            let task = header["task"].as_str().context("trace payloads required")?;
            let limits: runtime::Limits = serde_json::from_value(header["limits"].clone())?;
            let mut model = tempfile::NamedTempFile::new()?;
            serde_json::to_writer(&mut model, &header["model"])?;
            let mut genome = tempfile::NamedTempFile::new()?;
            serde_json::to_writer(&mut genome, &header["genome"])?;
            let recorded = events
                .iter()
                .find(|event| event["event"] == "workspace_start")
                .context("missing starting workspace")?;
            let workspace = workspace::Workspace {
                root: workdir.canonicalize()?,
                allow_edit,
                allow_command,
            };
            ensure!(
                serde_json::to_value(workspace.snapshot()?)? == recorded["data"]["files"],
                "rerun workspace does not match the recorded starting state"
            );
            run(RunArgs {
                model: model.path().to_owned(),
                genome: Some(genome.path().to_owned()),
                profile: None,
                task: task.to_owned(),
                workdir,
                trace: output,
                trace_payloads,
                progress: false,
                resume: false,
                allow_edit,
                allow_command,
                requests: limits.requests,
                tokens: limits.tokens,
                seconds: limits.seconds,
                micro_usd: limits.micro_usd,
                deterministic_test: false,
            })
            .await?;
        }
        TraceCommand::Replay { file } => {
            let events = trace::read(&file)?;
            let header = &start_event(&events)?["payload"];
            let expected = events
                .iter()
                .find(|event| event["event"] == "finish")
                .context("replay requires a completed session")?;
            let model: model::Model = serde_json::from_value(header["model"].clone())
                .context("trace payloads required")?;
            let genome = genome::load(&header["genome"])?;
            let limits: runtime::Limits = serde_json::from_value(header["limits"].clone())?;
            let task = header["task"].as_str().context("missing original task")?;
            let runner = runtime::Run {
                model: &model,
                genome: &genome,
                limits: &limits,
                task,
                events: trace::EventBus {
                    journal: None,
                    notices: None,
                },
                backend: runtime::Backend::recorded(&events)?,
            };
            let state = runtime::State::fresh(&genome, Default::default());
            let actual = serde_json::to_value(runner.run(state).await?)?;
            let mut normalized = actual.clone();
            normalized["metrics"]["elapsed_ms"] =
                expected["payload"]["metrics"]["elapsed_ms"].clone();
            ensure!(
                normalized == expected["payload"],
                "replayed outcome diverged"
            );
            output(json!({"mode":"recorded_replay","summary":actual}))?;
        }
    }
    Ok(())
}

fn forward(command: &str, args: Forward) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let project = std::env::var_os("EVOLITH_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let entry = project.join("optimizer/main.py");
    ensure!(
        entry.is_file(),
        "optimizer entry missing; set EVOLITH_PROJECT to the source root"
    );
    let error = std::process::Command::new("python3")
        .arg(entry)
        .arg(command)
        .args(args.args)
        .env("EVOLITH_BIN", std::env::current_exe()?)
        .exec();
    Err(error.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Run(args) => run(args).await,
        Command::Validate {
            file,
            profile: is_profile,
        } => {
            let value = read_json(&file)?;
            if is_profile {
                profile(&value)?;
            } else {
                genome::load(&value)?;
            }
            output(json!({"valid":true}))
        }
        Command::Trace { command } => trace_command(command).await,
        Command::Benchmark(args) => forward("benchmark", args),
        Command::Train(args) => forward("train", args),
        Command::Evaluate(args) => forward("evaluate", args),
        Command::Probe(args) => forward("probe", args),
        Command::Profile(args) => forward("profile", args),
        Command::Sandbox(args) => {
            ensure!((1..=30).contains(&args.seconds), "invalid sandbox timeout");
            let mut input = Vec::new();
            io::stdin().take(262145).read_to_end(&mut input)?;
            ensure!(input.len() <= 262144, "sandbox input too large");
            let root = args.workdir.canonicalize()?;
            ensure!(
                root.is_dir() && root != Path::new("/"),
                "invalid sandbox workspace"
            );
            let result = sandbox::execute(
                &root,
                &args.argv,
                &input,
                false,
                Duration::from_secs(args.seconds),
            )
            .await?;
            // This channel is consumed by the trusted evaluator; its output is not persisted.
            println!("{}", serde_json::to_string(&result)?);
            Ok(())
        }
    }
}
