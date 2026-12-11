// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

mod app;
mod control;
mod experiments;
mod export;
mod genome;
mod model;
mod mutation;
mod platform;
mod profile_store;
mod project;
mod project_checkpoint;
mod rank;
mod runtime;
mod sandbox;
mod setup;
mod store;
mod strategy;
mod trace;
mod tui;
mod validation;
mod workspace;

use anyhow::{ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(version, about = "Evolith trainable coding-agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Add a model interactively with system credentials
    Setup(setup::Options),
    /// Start the interactive terminal application
    Tui(tui::Options),
    /// Manage model configurations and checkpoints
    ModelStore {
        #[command(subcommand)]
        command: StoreCommand,
    },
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
    /// Manage isolated experiments pinned to a Model Store checkpoint
    Experiment {
        #[command(subcommand)]
        command: ExperimentCommand,
    },
    /// Export experiment configuration, results, ledger, and traces
    ExportExperiment(export::Options),
    /// Build and check an isolated context ranking candidate
    Strategy(strategy::Options),
    /// Compare tested Genomes across resource levels
    Frontier(Forward),
    /// Run objective benchmark cases
    Benchmark(Forward),
    /// Run a budgeted native paired Harness benefit validation
    ValidateBenefit(validation::Options),
    #[command(hide = true)]
    MutateGenome {
        file: PathBuf,
        axis: String,
        choice: String,
    },
    /// Fetch the pinned real-project research pilot (no API calls)
    PrepareBenchmark { destination: PathBuf },
    /// Search for a model-specific Genome
    Train(Forward),
    /// Evaluate a Profile on a requested split
    Evaluate(Forward),
    /// Measure observable model behavior
    Probe(Forward),
    /// Manage versioned Profiles
    Profile(profile_store::Options),
    #[command(hide = true)]
    AcceptExperiment { state: PathBuf, id: String },
    /// Report platform and isolation backend (availability is not a security test)
    Platform,
    #[command(hide = true)]
    Sandbox(SandboxArgs),
}

#[derive(Subcommand)]
enum StoreCommand {
    List,
    Add {
        alias: String,
        config: PathBuf,
    },
    Show {
        id: String,
    },
    Fingerprint {
        id: String,
    },
    Lock {
        id: String,
    },
    Unlock {
        id: String,
    },
    Activate {
        id: String,
        checkpoint: String,
    },
    Golden {
        id: String,
        checkpoint: Option<String>,
    },
    Strategy {
        id: String,
        name: String,
        checkpoint: String,
    },
    ImportProfile {
        id: String,
        profile: PathBuf,
    },
    Commit {
        id: String,
        config: PathBuf,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        activate: bool,
    },
}

fn model_store(command: StoreCommand) -> Result<()> {
    use crate::store::{Commit, Config, Origin, Store};
    let store = Store::open(&Store::default_root()?)?;
    let value = match command {
        StoreCommand::List => serde_json::to_value(store.models()?)?,
        StoreCommand::Add { alias, config } => {
            let config: Value = read_json(&config)?;
            let config = if config.get("model").is_some() {
                serde_json::from_value::<Config>(config)?
            } else {
                Config::from_model(serde_json::from_value(config)?)?
            };
            serde_json::to_value(store.create_model(&alias, config)?)?
        }
        StoreCommand::Show { id } => serde_json::to_value(store.model(&id)?)?,
        StoreCommand::Fingerprint { id } => experiments::fingerprints(&store, &id)?,
        StoreCommand::Lock { id } => serde_json::to_value(store.update_model(&id, |entry| {
            entry.locked = true;
            Ok(())
        })?)?,
        StoreCommand::Unlock { id } => serde_json::to_value(store.update_model(&id, |entry| {
            entry.locked = false;
            Ok(())
        })?)?,
        StoreCommand::Activate { id, checkpoint } => {
            serde_json::to_value(store.activate(&id, &checkpoint, Origin::User)?)?
        }
        StoreCommand::Golden { id, checkpoint } => {
            if let Some(checkpoint) = checkpoint {
                serde_json::to_value(store.set_golden(&id, &checkpoint)?)?
            } else {
                serde_json::to_value(store.model(&id)?.golden()?)?
            }
        }
        StoreCommand::Strategy {
            id,
            name,
            checkpoint,
        } => serde_json::to_value(store.set_strategy(&id, &name, &checkpoint)?)?,
        StoreCommand::ImportProfile { id, profile } => {
            serde_json::to_value(store.import_profile(&id, &profile)?)?
        }
        StoreCommand::Commit {
            id,
            config,
            reason,
            activate,
        } => {
            let current = store.model(&id)?;
            let config = read_json(&config)?;
            serde_json::to_value(store.commit(
                &id,
                config,
                Commit {
                    parent: &current.active,
                    reason: &reason,
                    origin: Origin::User,
                    activate,
                    metrics: None,
                },
            )?)?
        }
    };
    output(value)
}

#[derive(Subcommand)]
enum ExperimentCommand {
    List,
    Start {
        model: String,
        spec: PathBuf,
        #[arg(long, default_value = "train")]
        kind: String,
        #[arg(long)]
        checkpoint: Option<String>,
    },
    Show {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Stop {
        id: String,
    },
    SaveCandidate {
        id: String,
    },
}

async fn experiment_command(command: ExperimentCommand) -> Result<()> {
    use crate::experiments::{self, Experiment};
    let store = store::Store::open(&store::Store::default_root()?)?;
    let find = |id: &str| -> Result<Experiment> {
        store::read(
            &store
                .root
                .join("experiments")
                .join(store::part(id)?)
                .join("experiment.json"),
        )
    };
    match command {
        ExperimentCommand::List => output(serde_json::to_value(Experiment::list(&store)?)?),
        ExperimentCommand::Start {
            model,
            spec,
            kind,
            checkpoint,
        } => {
            let model = store
                .models()?
                .into_iter()
                .find(|item| !item.archived && (item.id == model || item.alias == model))
                .context("model not found")?;
            let parent = match checkpoint {
                Some(checkpoint) => model.checkpoint(&checkpoint)?,
                None => model.active()?,
            };
            let run = Experiment::create(
                &store,
                &kind,
                &model.id,
                &parent.id,
                parent.config.clone(),
                read_json(&spec)?,
                false,
            )?;
            eprintln!("Experiment {}", run.id);
            experiments::launch(store.clone(), run.clone(), false).await?;
            output(run.dashboard(&store)?)
        }
        ExperimentCommand::Show { id } => output(find(&id)?.dashboard(&store)?),
        ExperimentCommand::Pause { id } => find(&id)?.control(&store, "pause"),
        ExperimentCommand::Stop { id } => find(&id)?.control(&store, "stop"),
        ExperimentCommand::Resume { id } => {
            let run = find(&id)?;
            run.control(&store, "run")?;
            if !experiments::running(&store, &run)? {
                experiments::launch(store.clone(), run.clone(), false).await?;
            }
            output(run.dashboard(&store)?)
        }
        ExperimentCommand::SaveCandidate { id } => experiments::accept(&store, &id, false),
    }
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
    #[arg(long, conflicts_with_all = ["genome", "profile"])]
    strategy: Option<String>,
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
    #[arg(long, default_value_t = false)]
    writable: bool,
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
    let stored = if args.model.is_file()
        || args.model.components().count() > 1
        || args.model.extension().is_some_and(|ext| ext == "json")
    {
        None
    } else {
        let catalog = store::Store::open(&store::Store::default_root()?)?;
        let name = args.model.to_string_lossy();
        let entry = catalog
            .models()?
            .into_iter()
            .find(|entry| !entry.archived && (entry.id == name || entry.alias == name))
            .context("stored model not found")?;
        let checkpoint = match args.strategy.as_deref() {
            Some(name) => entry.strategy(name)?,
            None => entry.active()?,
        };
        Some(checkpoint.config.clone())
    };
    if stored.is_some() {
        store::Store::open(&store::Store::default_root()?)?.workspace(&args.workdir)?;
    } else {
        ensure!(
            args.strategy.is_none(),
            "named strategies require a stored model"
        );
    }
    let model: model::Model = if let Some(config) = &stored {
        config.model.clone()
    } else {
        read_json(&args.model)?
    };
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
        _ => {
            if let Some(config) = &stored {
                config.genome.clone()
            } else {
                serde_json::from_str(genome::DEFAULT)?
            }
        }
    };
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
    let request = app::Invocation {
        model,
        value,
        mode,
        limits: runtime::Limits {
            requests: args.requests,
            tokens: args.tokens,
            seconds: args.seconds,
            micro_usd: args.micro_usd,
        },
        workdir: args.workdir,
        trace: args.trace,
        trace_payloads: args.trace_payloads,
        resume: args.resume,
        allow_edit: args.allow_edit,
        allow_command: args.allow_command,
        task: args.task,
        key: if args.deterministic_test {
            None
        } else if let Some(config) = &stored {
            config.key()
        } else {
            std::env::var("HARNESS_API_KEY").ok()
        },
        prior: Vec::new(),
    };
    let result = tokio::select! {
        result = app::execute(request, None, notices) => result.and_then(|summary| output(serde_json::to_value(summary)?)),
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
        TraceCommand::Export { file, output } => export_trace(&file, &output)?,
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
            output: destination,
            allow_edit,
            allow_command,
            trace_payloads,
        } => {
            let input = app::trace_invocation(
                &file,
                workdir,
                destination,
                app::RerunAuthorization::Environment,
                trace_payloads,
                Some((allow_edit, allow_command)),
            )
            .await?;
            let result = tokio::select! {
                result=app::execute(input,None,None)=>result,
                signal=tokio::signal::ctrl_c()=>{
                    signal?;
                    anyhow::bail!("rerun cancelled");
                }
            };
            output(serde_json::to_value(result?)?)?;
        }
        TraceCommand::Replay { file } => output(replay(&file).await?)?,
    }
    Ok(())
}

async fn replay(file: &Path) -> Result<Value> {
    let events = trace::read(file)?;
    let header = &start_event(&events)?["payload"];
    let expected = events
        .iter()
        .find(|event| event["event"] == "finish")
        .context("replay requires a completed session")?;
    let model: model::Model =
        serde_json::from_value(header["model"].clone()).context("trace payloads required")?;
    let genome = genome::load(&header["genome"])?;
    let limits: runtime::Limits = serde_json::from_value(header["limits"].clone())?;
    let task = header["task"].as_str().context("missing original task")?;
    let runner = runtime::Run {
        model: &model,
        genome: &genome,
        limits: &limits,
        task,
        prior: header["prior"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
        events: trace::EventBus {
            journal: None,
            notices: None,
        },
        backend: runtime::Backend::recorded(&events)?,
    };
    let state = runtime::State::fresh(&genome, Default::default());
    let actual = serde_json::to_value(runner.run(state).await?)?;
    let mut normalized = actual.clone();
    normalized["metrics"]["elapsed_ms"] = expected["payload"]["metrics"]["elapsed_ms"].clone();
    ensure!(
        normalized == expected["payload"],
        "replayed outcome diverged"
    );
    Ok(json!({"mode":"recorded_replay","summary":actual}))
}

fn export_trace(file: &Path, output: &Path) -> Result<()> {
    trace::read(file)?;
    let mut destination = platform::private_options(&mut fs::OpenOptions::new())
        .create_new(true)
        .write(true)
        .open(output)?;
    io::copy(&mut fs::File::open(file)?, &mut destination)?;
    destination.flush()?;
    Ok(())
}

fn forward(command: &str, args: Forward) -> Result<()> {
    let executable = std::env::current_exe()?;
    let project = std::env::var_os("EVOLITH_PROJECT")
        .map(PathBuf::from)
        .or_else(|| {
            executable
                .parent()
                .filter(|root| root.join("optimizer/main.py").is_file())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let entry = project.join("optimizer/main.py");
    ensure!(
        entry.is_file(),
        "optimizer entry missing; keep the release package intact or set EVOLITH_PROJECT to the source root"
    );
    let mut child = std::process::Command::new(platform::python()?);
    child
        .args(["-I", "-c", platform::OPTIMIZER_BOOTSTRAP])
        .arg(entry)
        .arg(command)
        .args(args.args)
        .env("EVOLITH_BIN", executable);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(child.exec()).context(
            "cannot launch Python optimizer; install Python or keep the bundled runtime intact",
        )
    }
    #[cfg(windows)]
    {
        let status = child.status().context(
            "Python optimizer unavailable; install Python or keep the bundled runtime intact",
        )?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let command = Cli::parse().command;
    let Some(command) = command else {
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            return tui::run(tui::Options::default()).await;
        }
        use clap::CommandFactory;
        Cli::command().print_help()?;
        return Ok(());
    };
    match command {
        Command::Platform => output(
            json!({"os":std::env::consts::OS,"arch":std::env::consts::ARCH,"runtime":env!("CARGO_PKG_VERSION"),"sandbox_backend":sandbox::backend(),"requires_preflight":true,"resource_limits": match std::env::consts::OS { "macos" => json!({"cpu": "rlimit", "memory": "additional-virtual-address-space-and-sampled-rss", "child_processes": false, "hard_disk_quota": false}), "windows" => json!({"cpu": "job-object", "memory": "job-object", "child_processes": true, "hard_disk_quota": false}), "linux" => json!({"cpu": "rlimit", "memory": "rlimit-address-space", "child_processes": true, "hard_disk_quota": false}), _ => json!(null) }}),
        ),
        Command::Setup(options) => setup::run(options).await,
        Command::Tui(options) => tui::run(options).await,
        Command::ModelStore { command } => model_store(command),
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
        Command::Experiment { command } => experiment_command(command).await,
        Command::Frontier(args) => forward("frontier", args),
        Command::Strategy(args) => strategy::run(args),
        Command::ExportExperiment(args) => export::run(args),
        Command::Benchmark(args) => forward("benchmark", args),
        Command::ValidateBenefit(options) => validation::run(options).await,
        Command::MutateGenome { file, axis, choice } => output(mutation::edit(
            &read_json(&file)?,
            &axis,
            &serde_json::from_str(&choice)?,
        )?),
        Command::PrepareBenchmark { destination } => {
            output(json!({"suite":validation::prepare_research(&destination)?}))
        }
        Command::Train(args) => forward("train", args),
        Command::Evaluate(args) => forward("evaluate", args),
        Command::Probe(args) => forward("probe", args),
        Command::Profile(args) => profile_store::run(args),
        Command::AcceptExperiment { state, id } => {
            experiments::accept(&store::Store::open(&state)?, &id, true)?;
            output(json!({"accepted":true}))
        }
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
                args.writable,
                Duration::from_secs(args.seconds),
            )
            .await?;
            // This channel is consumed by the trusted evaluator; its output is not persisted.
            println!("{}", serde_json::to_string(&result)?);
            Ok(())
        }
    }
}
