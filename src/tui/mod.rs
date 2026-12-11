// SPDX-License-Identifier: MPL-2.0
mod commands;
mod editor;
mod render;
mod service;

use crate::{
    app,
    control::{Approval, Decision, Gate},
    experiments, project,
    store::{self, Config, ModelEntry, Origin, Session, Settings, Store, Turn},
    trace,
};
use anyhow::{ensure, Context, Result};
use clap::Args;
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use editor::{clean, Editor};
use futures_util::StreamExt;
use ratatui::{backend::CrosstermBackend, Terminal};
use serde_json::Value;
use service::{Form, Page, Panel};
use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Args, Default)]
pub struct Options {
    #[arg(long, conflicts_with = "session")]
    model: Option<String>,
    #[arg(long)]
    workdir: Option<PathBuf>,
    #[arg(long)]
    session: Option<String>,
    #[arg(long, hide = true)]
    deterministic_test: bool,
}

struct TerminalMode;

impl TerminalMode {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
    }
}

#[derive(Clone, Copy, Default)]
enum Graph {
    #[default]
    Rates,
    Progress,
    Tradeoff,
}

enum Update {
    Panel(Page, Panel),
    Detail(String),
    Session(Box<Session>),
    Selected(Box<ModelEntry>),
    Form(Form, String),
    Saved(Box<service::Saved>),
    Turn(Turn),
    RunError(String),
    Standalone(String),
    Restore(Box<crate::project_checkpoint::Checkpoint>),
    Git(PathBuf, String),
    Settings(Box<Settings>),
    Validation(String, String),
    Experiment(String, Panel),
    Notice(String),
}

struct Rerun {
    store: Store,
    output: mpsc::UnboundedSender<Result<Update>>,
    root: PathBuf,
    name: String,
    config: Config,
    recv: oneshot::Receiver<()>,
}

struct State {
    store: Store,
    workdir: PathBuf,
    page: Page,
    panel: Panel,
    detail: String,
    selection: usize,
    filter: String,
    chat_filter: String,
    history_page: usize,
    scroll: usize,
    browser_focus: bool,
    sidebar: bool,
    editor: Editor,
    form: Option<Form>,
    saving: bool,
    form_error: String,
    last_edit: Instant,
    validated: String,
    palette: bool,
    palette_editor: Editor,
    palette_row: usize,
    recent: VecDeque<String>,
    history: Vec<String>,
    history_index: Option<usize>,
    model: Option<ModelEntry>,
    session: Option<Session>,
    settings: Settings,
    pending: VecDeque<String>,
    loading_session: bool,
    request_cancel: Option<oneshot::Sender<()>>,
    current_task: String,
    stream: String,
    answer_live: String,
    reasoning: String,
    show_reasoning: bool,
    show_tool_results: bool,
    live_tools: VecDeque<String>,
    latest_usage: Value,
    alerts: Option<String>,
    approval: Option<Approval>,
    approval_scroll: u16,
    ask_delete: bool,
    ask_model_delete: Option<String>,
    git_branch: String,
    ask_restore: Option<Box<crate::project_checkpoint::Checkpoint>>,
    experiment_id: Option<String>,
    experiment_panel: bool,
    graph: Graph,
    trace_id: Option<String>,
    status: String,
    dirty: bool,
    sender: mpsc::UnboundedSender<Result<Update>>,
    deterministic_test: bool,
    selecting: bool,
    selected_line: Option<usize>,
    pending_rerun: Option<Rerun>,
}

impl State {
    fn spawn(&self, work: impl FnOnce() -> Result<Update> + Send + 'static) {
        let output = self.sender.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(work)
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            let _ = output.send(result);
        });
    }

    fn working(&self) -> bool {
        self.request_cancel.is_some() || !self.current_task.is_empty()
    }

    fn error(&mut self, error: impl std::fmt::Display) {
        self.alerts = Some(clean(&error.to_string()));
        self.dirty = true;
    }

    fn model_id(&self) -> Result<String> {
        self.model
            .as_ref()
            .map(|model| model.id.clone())
            .context("choose a model first")
    }

    fn revision(&self) -> Result<String> {
        self.model
            .as_ref()
            .map(|model| model.active.clone())
            .context("choose a model first")
    }

    fn session_id(&self) -> Result<String> {
        self.session
            .as_ref()
            .map(|session| session.id.clone())
            .context("no session selected")
    }

    fn refresh_git(&self) {
        let root = self.workdir.clone();
        self.spawn(move || {
            let branch = project::git(&root, &["branch", "--show-current"]).unwrap_or_default();
            Ok(Update::Git(root, branch.trim().into()))
        });
    }

    fn refresh(&self) {
        let (store, page, model, root) = (
            self.store.clone(),
            self.page,
            self.model.as_ref().map(|m| m.id.clone()),
            self.workdir.clone(),
        );
        let trace_id = self.trace_id.clone();
        let experiment_id = self
            .experiment_panel
            .then_some(self.experiment_id.clone())
            .flatten();
        self.spawn(move || {
            if let Some(id) = experiment_id {
                return Ok(Update::Experiment(
                    id.clone(),
                    service::dashboard(&store, &id)?,
                ));
            }
            let panel = if page == Page::Trace {
                if let Some(id) = trace_id {
                    service::trace_panel(&store, &id)?
                } else {
                    service::panel(&store, page, model.as_deref(), &root)?
                }
            } else {
                service::panel(&store, page, model.as_deref(), &root)?
            };
            Ok(Update::Panel(page, panel))
        });
    }

    fn refresh_settings(&self) {
        let store = self.store.clone();
        self.spawn(move || Ok(Update::Settings(Box::new(store.settings()?))));
    }

    fn goto(&mut self, page: Page) {
        self.page = page;
        if page == Page::Trace {
            self.trace_id = None;
        }
        self.panel = Panel::default();
        self.detail.clear();
        self.filter.clear();
        self.selection = 0;
        self.scroll = 0;
        self.browser_focus = page != Page::Agent;
        self.experiment_panel = false;
        self.status = page.hint().into();
        self.refresh();
    }

    fn open_form(&mut self, kind: Form) {
        let store = self.store.clone();
        self.spawn(move || {
            let draft = service::form(&store, &kind)?;
            Ok(Update::Form(kind, draft))
        });
    }

    fn open_session(&mut self, id: String) -> Result<()> {
        ensure!(
            !self.working() && self.pending.is_empty(),
            "finish or cancel the current session first"
        );
        let store = self.store.clone();
        let test = self.deterministic_test;
        self.loading_session = true;
        self.spawn(move || {
            let session = store.session(&id)?;
            store.workspace(&session.workdir)?;
            ensure!(
                session.deterministic_test == test,
                "session uses a different experiment mode"
            );
            Ok(Update::Session(Box::new(session)))
        });
        Ok(())
    }

    fn create_session(&mut self, strategy: Option<&str>) -> Result<()> {
        ensure!(!self.working(), "finish or cancel the current task first");
        let model = self.model.clone().context("choose a model in Models")?;
        let (store, path) = (self.store.clone(), self.workdir.clone());
        let test = self.deterministic_test;
        self.loading_session = true;
        let strategy = strategy.map(str::to_owned);
        self.spawn(move || {
            Ok(Update::Session(Box::new(store.create_session(
                &model,
                &path,
                test,
                strategy.as_deref(),
            )?)))
        });
        Ok(())
    }

    fn start_next(&mut self, gate: &Gate) {
        if self.working() || self.loading_session || self.pending.is_empty() {
            return;
        }
        let Some(session) = &self.session else {
            if let Err(error) = self.create_session(None) {
                if let Some(task) = self.pending.pop_front() {
                    self.editor.replace(task);
                }
                self.error(error);
            }
            return;
        };
        let task = self.pending.pop_front().unwrap_or_default();
        let id = session.id.clone();
        let store = self.store.clone();
        let (send, recv) = oneshot::channel();
        self.request_cancel = Some(send);
        self.current_task = task.clone();
        self.stream.clear();
        self.answer_live.clear();
        self.reasoning.clear();
        self.live_tools.clear();
        self.latest_usage = Value::Null;
        self.status = "Connecting".into();
        let gate = gate.clone();
        let out = self.sender.clone();
        let test = self.deterministic_test;
        tokio::spawn(async move {
            let result = app::chat(store, id, task, gate, recv, test).await;
            let _ = out.send(Ok(match result {
                Ok(turn) => Update::Turn(turn),
                Err(error) => Update::RunError(error.to_string()),
            }));
        });
    }

    fn run_rerun(&mut self, gate: &Gate) {
        let Some(Rerun {
            store,
            output,
            root,
            name,
            config,
            mut recv,
        }) = self.pending_rerun.take()
        else {
            return;
        };
        let gate = gate.fork();
        let notices = Some(gate.notices.clone());
        tokio::spawn(async move {
            let result = async {
                let root = store.workspace(&root)?;
                let _lease = store.lease_workspace(&root)?;
                let trace = service::trace_path(&store, &name)?;
                let new = format!("rerun-{}.jsonl", store::id());
                let invocation = app::trace_invocation(
                    &trace,
                    root,
                    store.root.join("traces").join(&new),
                    app::RerunAuthorization::Pinned(Box::new(config)),
                    true,
                    None,
                )
                .await?;
                let summary = tokio::select! {
                    result=app::execute(invocation,Some(gate),notices)=>result?,
                    _=&mut recv=>anyhow::bail!("rerun cancelled"),
                };
                Ok::<_, anyhow::Error>(format!(
                    "{new} · {}

{}",
                    summary.status, summary.answer
                ))
            }
            .await;
            let _ = output.send(Ok(match result {
                Ok(text) => Update::Standalone(text),
                Err(error) => Update::RunError(error.to_string()),
            }));
        });
    }

    fn stop_task(&mut self) {
        self.approval.take();
        self.pending.clear();
        if let Some(cancel) = self.request_cancel.take() {
            let _ = cancel.send(());
            self.status = "Cancelling current task".into();
        }
    }

    fn submit(&mut self) -> Result<()> {
        if self.saving {
            return Ok(());
        }
        if let Some(kind) = self.form.clone() {
            let (store, workdir, text) = (
                self.store.clone(),
                self.workdir.clone(),
                self.editor.text.clone(),
            );
            let test = self.deterministic_test;
            self.saving = true;
            self.spawn(move || {
                Ok(Update::Saved(Box::new(service::save_form(
                    &store, &kind, &text, &workdir, test,
                )?)))
            });
            return Ok(());
        }
        let raw = self.editor.text.trim().to_owned();
        if raw.is_empty() {
            return Ok(());
        }
        self.history.push(raw.clone());
        if self.history.len() > 128 {
            self.history.remove(0);
        }
        self.history_index = None;
        if let Some((command, args)) = commands::parse(&raw)? {
            if !self.execute(command, args)? {
                self.status = "Exit requested".into();
            }
        } else {
            ensure!(self.pending.len() < 32, "message queue is full");
            let task = raw
                .strip_prefix("//")
                .map(|text| format!("/{text}"))
                .unwrap_or(raw);
            let task = self.expand_references(&task)?;
            if self.page != Page::Agent {
                self.goto(Page::Agent);
            }
            self.pending.push_back(task);
        }
        self.editor = Editor::default();
        Ok(())
    }

    fn expand_references(&self, task: &str) -> Result<String> {
        // Only explicit start-of-line file references are resolved by the service.
        // Leave the actual reads to the model's normal read tool, with its permissions.
        let paths = task
            .lines()
            .filter_map(|line| line.strip_prefix("@").map(str::trim))
            .filter(|value| !value.is_empty())
            .take(16)
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return Ok(task.into());
        }
        for path in &paths {
            ensure!(
                std::path::Path::new(path)
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))),
                "file references require a relative path"
            );
        }
        Ok(format!(
            "{task}\n\nExplicit workspace references: {}",
            paths.join(", ")
        ))
    }

    fn open_experiment(&mut self, id: String) {
        self.experiment_id = Some(id.clone());
        self.experiment_panel = true;
        let store = self.store.clone();
        self.spawn(move || {
            let panel = service::dashboard(&store, &id)?;
            Ok(Update::Experiment(id, panel))
        });
    }

    fn launch(&self, run: experiments::Experiment) {
        let (store, output, test) = (
            self.store.clone(),
            self.sender.clone(),
            self.deterministic_test,
        );
        tokio::spawn(async move {
            let id = run.id.clone();
            let result = experiments::launch(store, run, test)
                .await
                .map(|()| Update::Notice(format!("Experiment {id} exited · inspect dashboard")));
            let _ = output.send(result);
        });
    }

    fn chosen(&self) -> Option<usize> {
        self.filtered().get(self.selection).copied()
    }

    fn filtered(&self) -> Vec<usize> {
        let filter = self.filter.to_lowercase();
        self.panel
            .rows
            .iter()
            .enumerate()
            .filter(|(_, (id, label))| {
                filter.is_empty()
                    || id.to_lowercase().contains(&filter)
                    || label.to_lowercase().contains(&filter)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn open_row(&mut self) -> Result<()> {
        let Some(index) = self.chosen() else {
            return Ok(());
        };
        let item = self.panel.rows[index].0.clone();
        match self.page {
            Page::Sessions => self.open_session(item)?,
            Page::Models => self.execute("model", &item).map(|_| ())?,
            Page::Trace if self.trace_id.is_none() => self.execute("trace", &item).map(|_| ())?,
            Page::Project => {
                let root = self.workdir.clone();
                self.spawn(move || Ok(Update::Detail(project::preview(&root, &item)?)));
            }
            Page::Training | Page::Benchmark | Page::Probe if !self.experiment_panel => {
                self.open_experiment(item)
            }
            _ => {
                self.detail = self.panel.detail.get(index).cloned().unwrap_or_default();
                self.scroll = 0;
            }
        }
        Ok(())
    }

    fn execute(&mut self, command: &str, args: &str) -> Result<bool> {
        use commands::arg;
        let store = self.store.clone();
        if self.recent.front().is_none_or(|name| name != command) {
            self.recent.retain(|name| name != command);
            self.recent.push_front(command.into());
            self.recent.truncate(12);
        }
        match command {
            "exit" => return Ok(false),
            "help" => {
                self.palette = true;
                self.palette_editor = Editor::default();
                self.palette_row = 0;
            }
            "new" => self.create_session((!args.is_empty()).then_some(args))?,
            "sessions" => self.goto(Page::Sessions),
            "models" => self.goto(Page::Models),
            "genome" => self.goto(Page::Genome),
            "checkpoints" => self.goto(Page::Checkpoints),
            "train" => self.goto(Page::Training),
            "validate-benefit" => {
                let id = self.model_id()?;
                let mut args = args.splitn(3, char::is_whitespace);
                let budget = args
                    .next()
                    .unwrap_or("")
                    .parse::<f64>()
                    .context("Usage: /validate-benefit USD [quick|standard|deep] [suite]")?;
                let mode = args.next().unwrap_or("quick");
                ensure!(
                    budget.is_finite()
                        && budget > 0.0
                        && matches!(mode, "quick" | "standard" | "deep"),
                    "invalid budget or mode"
                );
                let suite = args.next().map(str::to_owned);
                let output = self.sender.clone();
                let mut child = tokio::process::Command::new(std::env::current_exe()?);
                child.args([
                    "validate-benefit",
                    "--model",
                    &id,
                    "--budget-usd",
                    &budget.to_string(),
                    "--mode",
                    mode,
                ]);
                if let Some(suite) = suite {
                    child.arg("--suite").arg(suite);
                }
                if self.deterministic_test {
                    child.arg("--deterministic-test");
                }
                self.goto(Page::Training);
                tokio::spawn(async move {
                    let result = async {
                        let result = child.output().await?;
                        ensure!(
                            result.status.success(),
                            "validation failed: {}",
                            String::from_utf8_lossy(&result.stderr)
                        );
                        let value: Value = serde_json::from_slice(&result.stdout)?;
                        Ok(Update::Detail(service::pretty(&value)?))
                    }
                    .await;
                    let _ = output.send(result);
                });
            }
            "benefit-results" => {
                self.spawn(move || {
                    let mut paths = Vec::new();
                    for item in std::fs::read_dir(store.root.join("validations"))? {
                        for report in std::fs::read_dir(item?.path())?.filter_map(Result::ok) {
                            if report.file_name().to_string_lossy().starts_with("report-") {
                                paths.push((report.metadata()?.modified()?, report.path()));
                            }
                        }
                    }
                    paths.sort();
                    let path = &paths.last().context("No validation reports yet")?.1;
                    let value: Value = store::read(path)?;
                    Ok(Update::Detail(service::pretty(&value)?))
                });
            }

            "benchmark" => self.goto(Page::Benchmark),
            "probe" => self.goto(Page::Probe),
            "fingerprint" => {
                let id = self.model_id()?;
                self.spawn(move || {
                    let report = crate::experiments::fingerprints(&store, &id)?;
                    Ok(Update::Detail(service::pretty(&report)?))
                });
            }

            "settings" => self.goto(Page::Settings),
            "model" if args.is_empty() => self.goto(Page::Models),
            "model" => {
                let requested = args.to_owned();
                self.spawn(move || {
                    let entry = store
                        .models()?
                        .into_iter()
                        .find(|item| item.id == requested || item.alias == requested)
                        .context("model alias or ID not found")?;
                    ensure!(!entry.archived, "model is archived");
                    Ok(Update::Selected(Box::new(entry)))
                });
            }
            "model-add" => self.open_form(Form::CreateModel),
            "model-edit" => self.open_form(Form::EditModel(self.model_id()?, self.revision()?)),
            "genome-edit" => self.open_form(Form::Genome(self.model_id()?, self.revision()?)),
            "settings-edit" => self.open_form(Form::Settings),
            "model-test" => {
                let config = self
                    .model
                    .as_ref()
                    .context("choose a model")?
                    .active()?
                    .config
                    .clone();
                let output = self.sender.clone();
                let test = self.deterministic_test;
                tokio::spawn(async move {
                    let _ = output.send(
                        app::test_model(config, test)
                            .await
                            .and_then(|value| Ok(Update::Detail(service::pretty(&value)?))),
                    );
                });
            }
            "archive" | "lock" | "unlock" => {
                let id = self.model_id()?;
                let command = command.to_owned();
                self.spawn(move || {
                    Ok(Update::Selected(Box::new(store.update_model(
                        &id,
                        |entry| {
                            match command.as_str() {
                                "archive" => entry.archived = !entry.archived,
                                "lock" => entry.locked = true,
                                _ => entry.locked = false,
                            };
                            Ok(())
                        },
                    )?)))
                });
            }
            "model-delete" => {
                let id = if args.is_empty() {
                    self.model_id()?
                } else {
                    args.into()
                };
                self.ask_model_delete = Some(id);
            }
            "copy" => {
                use base64::Engine;
                let text = render::copy_text(self);
                ensure!(!text.is_empty(), "no content available to copy");
                let text: String = clean(&text).chars().take(16384).collect();
                let encoded = base64::engine::general_purpose::STANDARD.encode(text);
                let mut out = io::stdout().lock();
                write!(out, "\x1b]52;c;{encoded}\x07")?;
                out.flush()?;
                self.status = "Clipboard copy requested".into();
            }
            "default-model" => {
                let id = self.model_id()?;
                self.spawn(move || {
                    let mut cfg = store.settings()?;
                    cfg.default_model = Some(id);
                    store.update_settings(&cfg)?;
                    Ok(Update::Notice("Default model updated".into()))
                });
            }
            "checkpoint" | "genome-default" => {
                let id = self.model_id()?;
                let restore = command == "genome-default";
                let reason = if args.is_empty() {
                    if restore {
                        "Restore default Genome"
                    } else {
                        "Manual checkpoint"
                    }
                } else {
                    args
                }
                .to_owned();
                self.spawn(move || {
                    service::genome_change(
                        &store,
                        &id,
                        |value| {
                            if restore {
                                *value = serde_json::from_str(crate::genome::DEFAULT)?;
                            }
                            Ok(())
                        },
                        &reason,
                        true,
                    )?;
                    Ok(Update::Selected(Box::new(store.model(&id)?)))
                });
            }
            "genome-set" | "genome-import" | "checkpoint-import" => {
                let id = self.model_id()?;
                let args = arg(args)?.to_owned();
                let command = command.to_owned();
                self.spawn(move || {
                    if command == "checkpoint-import" {
                        let item: store::Checkpoint = store::read(&PathBuf::from(args))?;
                        ensure!(item.hash == item.config.hash()?, "checkpoint hash mismatch");
                        let current = store.model(&id)?;
                        store.commit(
                            &id,
                            item.config,
                            store::Commit {
                                parent: &current.active,
                                reason: "Imported checkpoint",
                                origin: Origin::User,
                                activate: false,
                                metrics: item.metrics,
                            },
                        )?;
                    } else {
                        service::genome_change(
                            &store,
                            &id,
                            |value| {
                                if command == "genome-import" {
                                    *value = store::read(&PathBuf::from(args))?;
                                } else {
                                    let (path, replacement) = args
                                        .split_once(' ')
                                        .context("use /genome-set /parameter JSON-value")?;
                                    *value
                                        .pointer_mut(path)
                                        .context("Genome JSON pointer not found")? =
                                        serde_json::from_str(replacement)?;
                                }
                                Ok(())
                            },
                            "Genome candidate",
                            false,
                        )?;
                    }
                    Ok(Update::Selected(Box::new(store.model(&id)?)))
                });
            }
            "rollback" => {
                let id = self.model_id()?;
                let revision = if args.is_empty() && self.page == Page::Checkpoints {
                    self.chosen()
                        .map(|index| self.panel.rows[index].0.clone())
                        .context("choose a checkpoint")?
                } else {
                    arg(args)?.to_owned()
                };
                self.spawn(move || {
                    Ok(Update::Selected(Box::new(store.activate(
                        &id,
                        &revision,
                        Origin::User,
                    )?)))
                });
            }
            "label" | "compare" | "checkpoint-export" => {
                let id = self.model_id()?;
                let (left, right) = arg(args)?
                    .split_once(' ')
                    .context("provide a checkpoint ID and a label, revision, or output path")?;
                let (left, right, command) =
                    (left.to_owned(), right.trim().to_owned(), command.to_owned());
                self.spawn(move || match command.as_str() {
                    "compare" => Ok(Update::Detail(service::compare(
                        &store, &id, &left, &right,
                    )?)),
                    "label" => {
                        let entry = store.update_model(&id, |entry| {
                            ensure!(right.len() <= 256, "label exceeds limit");
                            entry
                                .history
                                .iter_mut()
                                .find(|item| item.id == left)
                                .context("checkpoint not found")?
                                .label = right;
                            Ok(())
                        })?;
                        Ok(Update::Selected(Box::new(entry)))
                    }
                    _ => {
                        let entry = store.model(&id)?;
                        let item = entry
                            .history
                            .iter()
                            .find(|item| item.id == left)
                            .context("checkpoint not found")?;
                        store::export(&PathBuf::from(right), item)?;
                        Ok(Update::Notice("Checkpoint exported".into()))
                    }
                });
            }
            "training-setup" | "benchmark-setup" | "probe-setup" | "frontier-setup" => {
                let kind = match command {
                    "training-setup" => "train",
                    "benchmark-setup" => "benchmark",
                    "frontier-setup" => "frontier",
                    _ => "probe",
                };
                self.open_form(Form::Experiment(
                    kind.into(),
                    self.model_id()?,
                    if args.is_empty() {
                        self.revision()?
                    } else {
                        args.into()
                    },
                ));
            }
            "experiment" => self.open_experiment(arg(args)?.into()),
            "pause" | "resume" | "stop" => {
                let id = self
                    .experiment_id
                    .clone()
                    .context("open a training experiment first")?;
                let mode = match command {
                    "pause" => "pause",
                    "stop" => "stop",
                    _ => "run",
                };
                let (output, test) = (self.sender.clone(), self.deterministic_test);
                tokio::spawn(async move {
                    let result = async {
                        let (run, relaunch) = tokio::task::spawn_blocking({
                            let store = store.clone();
                            move || {
                                let run = service::experiment(&store, &id)?;
                                let restart = mode == "run" && !experiments::running(&store, &run)?;
                                run.control(&store, mode)?;
                                Ok::<_, anyhow::Error>((run, restart))
                            }
                        })
                        .await??;
                        if relaunch {
                            experiments::launch(store, run, test).await?;
                        }
                        Ok(Update::Notice(format!("Training control · {mode}")))
                    }
                    .await;
                    let _ = output.send(result);
                });
            }
            "golden" | "strategy" | "profile-import" => {
                let id = self.model_id()?;
                let command = command.to_owned();
                let args = arg(args)?.to_owned();
                self.spawn(move || {
                    let entry = match command.as_str() {
                        "golden" => store.set_golden(&id, &args)?,
                        "strategy" => {
                            let (name, checkpoint) = args
                                .split_once(' ')
                                .context("provide a strategy name and checkpoint")?;
                            store.set_strategy(&id, name, checkpoint.trim())?
                        }
                        _ => store.import_profile(&id, &PathBuf::from(args))?,
                    };
                    Ok(Update::Selected(Box::new(entry)))
                });
            }
            "candidate" | "profile-export" => {
                let id = self
                    .experiment_id
                    .clone()
                    .context("open a completed training experiment")?;
                let path = args.to_owned();
                let candidate = command == "candidate";
                self.spawn(move || {
                    if candidate {
                        service::candidate(&store, &id)?;
                    } else {
                        let run = service::experiment(&store, &id)?;
                        let value: Value = store::read(&run.path(&store).join("profile.json"))?;
                        store::export(&PathBuf::from(arg(&path)?), &value)?;
                    }
                    Ok(Update::Notice(
                        if candidate {
                            "Saved training candidate"
                        } else {
                            "Profile exported"
                        }
                        .into(),
                    ))
                });
            }
            "trace" if args.is_empty() => {
                self.trace_id = None;
                self.goto(Page::Trace);
            }
            "trace" => {
                let name = args.to_owned();
                self.page = Page::Trace;
                self.trace_id = Some(name.clone());
                self.selection = 0;
                self.scroll = 0;
                self.detail.clear();
                self.browser_focus = true;
                self.filter.clear();
                self.spawn(move || {
                    Ok(Update::Panel(
                        Page::Trace,
                        service::trace_panel(&store, &name)?,
                    ))
                });
            }
            "replay" => {
                let name = if args.is_empty() {
                    self.trace_id.clone().context("choose a trace")?
                } else {
                    args.into()
                };
                let output = self.sender.clone();
                tokio::spawn(async move {
                    let result = async {
                        let file = service::trace_path(&store, &name)?;
                        Ok(Update::Detail(service::pretty(
                            &crate::replay(&file).await?,
                        )?))
                    }
                    .await;
                    let _ = output.send(result);
                });
            }
            "chart" => {
                self.graph = match args {
                    "rates" => Graph::Rates,
                    "progress" => Graph::Progress,
                    "tradeoff" => Graph::Tradeoff,
                    _ => anyhow::bail!("use /chart rates, /chart progress or /chart tradeoff"),
                };
            }
            "suite" => {
                let path = (!args.is_empty()).then(|| PathBuf::from(args));
                self.goto(Page::Benchmark);
                self.experiment_panel = true;
                self.experiment_id = None;
                self.spawn(move || {
                    Ok(Update::Panel(
                        Page::Benchmark,
                        service::browse_suite(path.as_deref())?,
                    ))
                });
            }
            "experiment-compare" => {
                let (left, right) = arg(args)?
                    .split_once(' ')
                    .context("provide two experiment IDs")?;
                let (left, right) = (left.to_owned(), right.trim().to_owned());
                self.spawn(move || {
                    Ok(Update::Detail(service::compare_experiments(
                        &store, &left, &right,
                    )?))
                });
            }
            "project-checkpoint" => {
                let id = if args.is_empty() {
                    self.session.as_ref().and_then(|session| session.turns.iter().rev().find_map(|turn|turn.code_checkpoint.clone()))
                        .context("no project checkpoint captured; enable project_checkpoints in settings")?
                } else {
                    args.into()
                };
                let root = self.workdir.clone();
                self.spawn(move || {
                    Ok(Update::Restore(Box::new(
                        crate::project_checkpoint::lookup(&store, &root, &id)?,
                    )))
                });
            }
            "rerun" => {
                ensure!(!self.working(), "finish or cancel the current task first");
                let name = if args.is_empty() {
                    self.trace_id.clone().context("open a trace first")?
                } else {
                    args.into()
                };
                let config = self
                    .session
                    .as_ref()
                    .map(|session| session.config.clone())
                    .or_else(|| {
                        self.model
                            .as_ref()
                            .and_then(|model| model.active().ok())
                            .map(|item| item.config.clone())
                    })
                    .context("select the model used by the trace")?;
                let (send, recv) = oneshot::channel();
                self.request_cancel = Some(send);
                self.current_task = "Trace rerun".into();
                let output = self.sender.clone();
                let root = self.workdir.clone();
                // Use a fresh interactive approval gate for any writes in the rerun.
                self.pending_rerun = Some(Rerun {
                    store,
                    output,
                    root,
                    name,
                    config,
                    recv,
                });
            }
            "trace-compare" | "trace-export" => {
                let (left, right) = arg(args)?
                    .split_once(' ')
                    .context("provide a trace and a second trace or output path")?;
                let (left, right, compare) = (
                    left.to_owned(),
                    right.trim().to_owned(),
                    command == "trace-compare",
                );
                self.spawn(move || {
                    if compare {
                        let outcomes = [left, right]
                            .iter()
                            .map(|name| {
                                let events = trace::read(&service::trace_path(&store, name)?)?;
                                Ok(events
                                    .into_iter()
                                    .find(|event| event["event"] == "finish")
                                    .context("trace did not finish")?["data"]
                                    .clone())
                            })
                            .collect::<Result<Vec<_>>>()?;
                        Ok(Update::Detail(service::pretty(&outcomes)?))
                    } else {
                        crate::export_trace(
                            &service::trace_path(&store, &left)?,
                            &PathBuf::from(right),
                        )?;
                        Ok(Update::Notice("Trace exported".into()))
                    }
                });
            }
            "files" | "status" | "diff" | "open" => {
                let root = self.workdir.clone();
                let (command, args) = (command.to_owned(), args.to_owned());
                self.page = Page::Project;
                self.scroll = 0;
                self.detail.clear();
                self.browser_focus = true;
                self.spawn(move || {
                    let mut panel = Panel::default();
                    match command.as_str() {
                        "files" => {
                            panel.rows = project::files(&root, &args)
                                .into_iter()
                                .map(|name| (name.clone(), name))
                                .collect()
                        }
                        "diff" => panel.body = project::diff(&root)?,
                        "status" => panel.body = project::status(&root)?,
                        _ => panel.body = project::preview(&root, &args)?,
                    }
                    Ok(Update::Panel(Page::Project, panel))
                });
            }
            "theme" => {
                let theme = arg(args)?.to_owned();
                self.spawn(move || {
                    let mut settings = store.settings()?;
                    settings.theme = theme;
                    store.update_settings(&settings)?;
                    Ok(Update::Notice("Theme saved".into()))
                });
            }
            "find" => {
                self.filter = args.into();
                self.selection = 0;
                self.scroll = 0;
            }
            "history" => {
                self.history_page = arg(args)?.parse::<usize>()?.min(999);
                self.scroll = 0;
                self.selected_line = None;
                self.page = Page::Agent;
            }
            "search" => {
                self.chat_filter = args.to_lowercase();
                self.history_page = 0;
                self.scroll = 0;
                self.page = Page::Agent;
            }
            "rename" | "branch" => {
                ensure!(
                    !self.working() && self.pending.is_empty(),
                    "finish or cancel the current task first"
                );
                let id = self.session_id()?;
                let rename = command == "rename";
                let name = args.to_owned();
                self.spawn(move || {
                    let session = if rename {
                        let title = arg(&name)?;
                        store.change_session(&id, |session| {
                            session.title = title.chars().take(128).collect();
                            Ok(())
                        })?
                    } else {
                        store.branch(&store.session(&id)?)?
                    };
                    Ok(Update::Session(Box::new(session)))
                });
            }
            "delete" => {
                ensure!(
                    !self.working() && self.pending.is_empty(),
                    "finish or cancel the current task first"
                );
                let _ = self.session_id()?;
                self.ask_delete = true;
            }
            "export" => {
                let path = PathBuf::from(arg(args)?);
                let session = self.session.clone();
                let body = if self.detail.is_empty() {
                    self.panel.body.clone()
                } else {
                    self.detail.clone()
                };
                let use_session = self.page == Page::Agent || self.page == Page::Sessions;
                let experiment = self
                    .experiment_panel
                    .then_some(self.experiment_id.clone())
                    .flatten();
                self.spawn(move || {
                    if let Some(id) = experiment {
                        store::export(&path, &service::experiment(&store, &id)?.report(&store)?)?;
                    } else if use_session {
                        store::export(&path, &session.context("no session selected")?)?;
                    } else {
                        store::export(&path, &body)?;
                    }
                    Ok(Update::Notice("Export saved".into()))
                });
            }
            _ => anyhow::bail!("unknown command"),
        }
        Ok(true)
    }

    fn palette_items(&self) -> Vec<(&'static str, &'static str)> {
        let query = self.palette_editor.text.trim_start_matches('/');
        let mut rows: Vec<_> = commands::COMMANDS
            .iter()
            .copied()
            .filter(|(name, text)| {
                commands::matches(query, name)
                    || text.to_lowercase().contains(&query.to_lowercase())
            })
            .collect();
        if query.is_empty() {
            rows.sort_by_key(|(name, _)| {
                self.recent
                    .iter()
                    .position(|item| item == name)
                    .unwrap_or(usize::MAX)
            });
        }
        rows
    }

    fn key(&mut self, key: KeyEvent, gate: &Gate) -> Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(true);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Win32 console input cannot reliably distinguish bracketed paste from
        // typed characters. Require a deliberate modifier for positive choices.
        let affirmative = key.kind == KeyEventKind::Press && (!cfg!(windows) || ctrl);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && key.code == KeyCode::Char('c') {
            if self.working() {
                self.stop_task();
                return Ok(true);
            }
            if self.form.is_some() {
                self.form = None;
                self.editor = Editor::default();
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some(approval) = self.approval.as_ref() {
            if approval.response.is_closed() {
                self.approval.take();
                return Ok(true);
            }
            if matches!(
                key.code,
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down
            ) {
                self.approval_scroll = match key.code {
                    KeyCode::PageUp => self.approval_scroll.saturating_sub(8),
                    KeyCode::PageDown => self.approval_scroll.saturating_add(8),
                    KeyCode::Up => self.approval_scroll.saturating_sub(1),
                    _ => self.approval_scroll.saturating_add(1),
                };
                return Ok(true);
            }
            let decision = match key.code {
                KeyCode::Char('y') if affirmative => Some(Decision::Once),
                KeyCode::Char('s') if affirmative => Some(Decision::Session),
                KeyCode::Char('n') | KeyCode::Esc => Some(Decision::Deny),
                _ => None,
            };
            if let Some(decision) = decision {
                if let Some(approval) = self.approval.take() {
                    let _ = approval.response.send(decision);
                }
            }
            return Ok(true);
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && key.code == KeyCode::Char('c')
            && self.working()
        {
            let _ = gate.cancel_request.send(());
            return Ok(true);
        }
        if self.ask_restore.is_some() {
            if key.code == KeyCode::Char('y') && affirmative {
                if let Some(checkpoint) = self.ask_restore.take() {
                    let store = self.store.clone();
                    self.spawn(move || {
                        Ok(Update::Notice(format!(
                            "Restored {} tracked paths",
                            checkpoint.restore(&store)?
                        )))
                    });
                }
            } else if matches!(key.code, KeyCode::Esc | KeyCode::Char('n')) {
                self.ask_restore.take();
            }
            return Ok(true);
        }
        if self.ask_model_delete.is_some() {
            if key.code == KeyCode::Char('y') && affirmative {
                let id = self
                    .ask_model_delete
                    .take()
                    .context("model selection cleared")?;
                let store = self.store.clone();
                if self.model.as_ref().is_some_and(|item| item.id == id) {
                    self.model = None;
                }
                self.spawn(move || {
                    store.retire_model(&id)?;
                    Ok(Update::Notice("Archived model removed from catalog".into()))
                });
            } else if matches!(key.code, KeyCode::Esc | KeyCode::Char('n')) {
                self.ask_model_delete.take();
            }
            return Ok(true);
        }
        if self.ask_delete {
            if key.code == KeyCode::Char('y') && affirmative {
                let (store, id) = (self.store.clone(), self.session_id()?);
                self.spawn(move || {
                    store.delete_session(&id)?;
                    Ok(Update::Notice("Session deleted".into()))
                });
                self.session = None;
                self.goto(Page::Sessions);
            }
            if (key.code == KeyCode::Char('y') && affirmative)
                || matches!(key.code, KeyCode::Char('n') | KeyCode::Esc)
            {
                self.ask_delete = false;
            }
            return Ok(true);
        }
        if self.saving {
            return Ok(true);
        }
        if ctrl && key.code == KeyCode::Char('q') {
            return Ok(false);
        }
        if ctrl
            && matches!(key.code,KeyCode::Char(c) if self.settings.command_palette_key.starts_with(c))
        {
            self.palette = !self.palette;
            self.palette_row = 0;
            self.palette_editor = Editor::default();
            return Ok(true);
        }
        if self.palette {
            match key.code {
                KeyCode::Esc => self.palette = false,
                KeyCode::Down => {
                    self.palette_row =
                        (self.palette_row + 1).min(self.palette_items().len().saturating_sub(1))
                }
                KeyCode::Up => self.palette_row = self.palette_row.saturating_sub(1),
                KeyCode::Backspace => {
                    self.palette_editor.backspace();
                    self.palette_row = 0;
                }
                KeyCode::Char(c) if !ctrl => {
                    self.palette_editor.add(&c.to_string());
                    self.palette_row = 0;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    if let Some((name, _)) = self.palette_items().get(self.palette_row).copied() {
                        self.palette = false;
                        if key.code == KeyCode::Tab
                            || matches!(
                                name,
                                "model"
                                    | "rollback"
                                    | "compare"
                                    | "find"
                                    | "search"
                                    | "rename"
                                    | "export"
                                    | "theme"
                                    | "open"
                                    | "label"
                                    | "trace-export"
                                    | "trace-compare"
                                    | "profile-export"
                                    | "genome-import"
                                    | "genome-set"
                                    | "checkpoint-import"
                                    | "checkpoint-export"
                                    | "experiment"
                            )
                        {
                            self.editor.replace(format!("/{name} "));
                            self.browser_focus = false;
                        } else {
                            return self.execute(name, "");
                        }
                    }
                }
                _ => {}
            }
            return Ok(true);
        }
        if let KeyCode::F(index) = key.code {
            if index == 12 {
                self.sidebar = !self.sidebar;
                return Ok(true);
            }
            if let Some(page) = Page::NAV.get(index.saturating_sub(1) as usize).copied() {
                if self.form.is_none() {
                    self.goto(page);
                }
            }
            return Ok(true);
        }
        match key.code {
            KeyCode::Esc => {
                if self.form.take().is_some() {
                    self.editor = Editor::default();
                } else {
                    self.detail.clear();
                    self.browser_focus = false;
                    self.filter.clear();
                    self.selected_line = None;
                }
            }
            KeyCode::Tab if self.form.is_none() => {
                if self.editor.text.starts_with('/')
                    && !self.editor.text.contains(char::is_whitespace)
                {
                    self.palette = true;
                    self.palette_editor.replace(self.editor.text.clone());
                    self.palette_row = 0;
                } else if let Some(path) = self
                    .editor
                    .text
                    .lines()
                    .last()
                    .and_then(|line| line.strip_prefix('@'))
                {
                    let root = self.workdir.clone();
                    let query = path.trim().to_owned();
                    self.spawn(move || {
                        let files = project::files(&root, &query);
                        let mut panel = Panel {
                            body: "Enter to insert selected file reference".into(),
                            ..Panel::default()
                        };
                        panel.rows = files.into_iter().map(|name| (name.clone(), name)).collect();
                        Ok(Update::Panel(Page::Project, panel))
                    });
                    self.selecting = true;
                    self.page = Page::Project;
                    self.browser_focus = true;
                    self.selection = 0;
                } else {
                    self.browser_focus = !self.browser_focus;
                }
            }
            KeyCode::Char('/') if self.browser_focus && !ctrl => {
                self.browser_focus = false;
                self.editor.add("/");
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.show_reasoning = !self.show_reasoning
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.show_tool_results = !self.show_tool_results
            }
            KeyCode::Char('s') if ctrl => self.submit()?,
            KeyCode::Enter if self.browser_focus && self.form.is_none() => {
                if self.selecting {
                    if let Some(row) = self.chosen() {
                        let item = self.panel.rows[row].0.clone();
                        let previous = self
                            .editor
                            .text
                            .rsplit_once('\n')
                            .map(|(before, _)| format!("{before}\n"))
                            .unwrap_or_default();
                        self.editor.replace(format!("{previous}@{item}\n"));
                    }
                    self.selecting = false;
                    self.goto(Page::Agent);
                } else {
                    self.open_row()?;
                }
            }
            KeyCode::Up if self.browser_focus && self.form.is_none() => {
                self.selection = self.selection.saturating_sub(1)
            }
            KeyCode::Down if self.browser_focus && self.form.is_none() => {
                self.selection = (self.selection + 1).min(self.filtered().len().saturating_sub(1))
            }
            KeyCode::PageUp if self.page == Page::Agent => {
                self.scroll = self.scroll.saturating_add(12).min(60_000)
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(12),
            KeyCode::PageDown if self.page == Page::Agent => {
                self.scroll = self.scroll.saturating_sub(12)
            }
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(12).min(60_000),
            KeyCode::Char('z') if ctrl => self.editor.undo(),
            KeyCode::Char('y') if ctrl => self.editor.redo(),
            KeyCode::Up if self.form.is_none() && !self.editor.text.contains('\n') => {
                if !self.history.is_empty() {
                    let index = self
                        .history_index
                        .unwrap_or(self.history.len())
                        .saturating_sub(1);
                    self.history_index = Some(index);
                    self.editor.replace(self.history[index].clone());
                }
            }
            KeyCode::Down if self.form.is_none() && self.history_index.is_some() => {
                let index = self.history_index.unwrap_or(0) + 1;
                self.history_index = (index < self.history.len()).then_some(index);
                self.editor
                    .replace(self.history.get(index).cloned().unwrap_or_default());
            }
            KeyCode::Up => self.editor.vertical(false),
            KeyCode::Down => self.editor.vertical(true),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.start(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Enter if shift || self.form.is_some() => self.editor.add("\n"),
            KeyCode::Enter => self.submit()?,
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                self.browser_focus = false;
                self.editor.add(&c.to_string());
            }
            _ => {}
        }
        if self.status == "Exit requested" {
            return Ok(false);
        }
        self.last_edit = Instant::now();
        self.start_next(gate);
        self.run_rerun(gate);
        Ok(true)
    }

    fn update(&mut self, result: Result<Update>, gate: &Gate) {
        let event = match result {
            Ok(event) => event,
            Err(error) => {
                if self.loading_session {
                    if let Some(task) = self.pending.pop_front() {
                        self.editor.replace(task);
                    }
                    self.pending.clear();
                }
                self.loading_session = false;
                self.saving = false;
                self.error(error);
                return;
            }
        };
        match event {
            Update::Panel(page, panel) if self.page == page => {
                self.panel = panel;
                self.selection = self.selection.min(self.filtered().len().saturating_sub(1));
            }
            Update::Panel(..) => {}
            Update::Detail(detail) => {
                self.detail = detail;
                self.scroll = 0;
            }
            Update::Session(session) => {
                self.workdir = session.workdir.clone();
                self.refresh_git();
                let new = self.session.as_ref().is_none_or(|old| old.id != session.id);
                self.session = Some(*session);
                if new {
                    self.history_page = 0;
                    gate.reset();
                }
                self.loading_session = false;
                self.goto(Page::Agent);
            }
            Update::Selected(model) => {
                let status = if self.session.as_ref().is_some_and(|session| {
                    session.hash
                        != model
                            .active()
                            .map(|item| item.hash.clone())
                            .unwrap_or_default()
                }) {
                    "Model selection updated · use /new to start with its active checkpoint"
                } else {
                    "Model selection updated"
                };
                self.model = Some(*model);
                self.status = status.into();
                if self.page != Page::Agent {
                    self.refresh();
                }
            }
            Update::Form(kind, draft) => {
                self.form = Some(kind);
                self.editor.replace(draft);
                self.browser_focus = false;
                self.form_error.clear();
                self.last_edit = Instant::now();
            }
            Update::Saved(saved) => {
                self.saving = false;
                self.form = None;
                self.editor = Editor::default();
                self.status = "Saved".into();
                self.refresh_settings();
                if let Some(id) = saved.model {
                    let store = self.store.clone();
                    self.spawn(move || Ok(Update::Selected(Box::new(store.model(&id)?))));
                }
                if let Some(run) = saved.experiment {
                    self.goto(match run.kind.as_str() {
                        "train" => Page::Training,
                        "benchmark" | "frontier" => Page::Benchmark,
                        _ => Page::Probe,
                    });
                    self.open_experiment(run.id.clone());
                    self.launch(run);
                } else {
                    self.refresh();
                }
            }
            Update::Settings(settings) => self.settings = *settings,
            Update::Git(root, branch) => {
                if self.workdir == root {
                    self.git_branch = branch;
                }
            }
            Update::Restore(checkpoint) => self.ask_restore = Some(checkpoint),
            Update::Standalone(text) => {
                self.request_cancel = None;
                self.current_task.clear();
                self.approval.take();
                self.detail = text;
            }
            Update::RunError(error) => {
                self.request_cancel = None;
                self.current_task.clear();
                self.approval.take();
                self.error(error);
            }
            Update::Turn(turn) => {
                if let Some(session) = self.session.as_mut() {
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
                    session.turns.push(turn.clone());
                }
                self.status = turn.status.clone();
                self.request_cancel = None;
                self.current_task.clear();
                self.stream.clear();
                self.approval.take();
                self.scroll = 0;
            }
            Update::Validation(draft, verdict) => {
                if self.editor.text == draft {
                    self.form_error = verdict;
                }
            }
            Update::Experiment(id, panel) => {
                if self.experiment_panel && self.experiment_id.as_ref() == Some(&id) {
                    self.panel = panel;
                }
            }
            Update::Notice(notice) => {
                self.status = notice;
                self.refresh_settings();
                if !self.experiment_panel {
                    self.refresh();
                }
            }
        }
        self.dirty = true;
    }

    fn notice(&mut self, event: Value) {
        let data = &event["data"];
        match event["event"].as_str() {
            Some("model_request") => {
                self.stream.clear();
                self.reasoning.clear();
                self.status = format!("Model request · {}", data["stage"].as_str().unwrap_or(""));
            }
            Some("delta") => {
                if self.stream.len() < 512 * 1024 {
                    self.stream.push_str(data["text"].as_str().unwrap_or(""));
                }
                if self.reasoning.len() < 128 * 1024 {
                    self.reasoning
                        .push_str(data["reasoning"].as_str().unwrap_or(""));
                }
            }
            Some("model_response") => {
                self.latest_usage = data.clone();
                self.answer_live = std::mem::take(&mut self.stream);
                self.status = "Response received".into();
            }
            Some("model_error") => {
                self.error(data["error"].as_str().unwrap_or("model request failed"))
            }
            Some("tool_state") => {
                let name = data["name"].as_str().unwrap_or("tool");
                let phase = data["state"].as_str().unwrap_or("");
                let mut line = format!("{name} · {phase}");
                if let Some(duration) = data["duration_ms"].as_u64() {
                    line.push_str(&format!(" · {duration} ms"));
                }
                if data.get("result").is_some() {
                    line.push_str(&format!("\n{}", data["result"]));
                }
                self.live_tools.push_back(line.chars().take(4000).collect());
                if self.live_tools.len() > 48 {
                    self.live_tools.pop_front();
                }
            }
            Some("workspace") => {
                let changed = data["changed"].as_array().map(Vec::len).unwrap_or(0);
                let removed = data["removed"].as_array().map(Vec::len).unwrap_or(0);
                if changed + removed > 0 {
                    self.live_tools
                        .push_back(format!("Workspace · {changed} changed · {removed} removed"));
                }
            }
            _ => {}
        }
        self.dirty = true;
    }
}

async fn start(
    options: &Options,
    store: Store,
    output: mpsc::UnboundedSender<Result<Update>>,
) -> Result<State> {
    let path = options.workdir.clone().unwrap_or(std::env::current_dir()?);
    let workdir = path.canonicalize()?;
    ensure!(workdir.is_dir(), "workspace must be a directory");
    let session = options
        .session
        .as_deref()
        .map(|id| store.session(id))
        .transpose()?;
    let workdir = if let Some(session) = &session {
        ensure!(
            session.deterministic_test == options.deterministic_test,
            "session uses a different experiment mode"
        );
        let previous = store.workspace(&session.workdir)?;
        ensure!(
            options.workdir.is_none() || previous == workdir,
            "session is pinned to a different workspace"
        );
        previous
    } else {
        workdir
    };
    let settings = store.settings()?;
    let model = if let Some(path) = &options.model {
        let pathbuf = PathBuf::from(path);
        if pathbuf.is_file() {
            let config = Config::from_model(store::read(&pathbuf)?)?;
            let candidates = store.models()?;
            if let Some(entry) = candidates.into_iter().find(|entry| {
                !entry.archived
                    && entry.active().is_ok_and(|item| {
                        item.config.model == config.model
                            && item.config.credential_env == config.credential_env
                    })
            }) {
                Some(entry)
            } else {
                let alias = config.model.id.clone();
                Some(store.create_model(&alias, config)?)
            }
        } else {
            Some(
                store
                    .models()?
                    .into_iter()
                    .find(|entry| !entry.archived && (entry.id == *path || entry.alias == *path))
                    .context("model alias, ID or JSON file not found")?,
            )
        }
    } else {
        let models = store.models()?;
        let preferred = session
            .as_ref()
            .map(|session| session.model_id.as_str())
            .or(settings.default_model.as_deref());
        models
            .iter()
            .find(|item| Some(item.id.as_str()) == preferred)
            .cloned()
            .or_else(|| models.into_iter().find(|entry| !entry.archived))
    };
    Ok(State {
        store,
        workdir,
        page: Page::Agent,
        panel: Panel::default(),
        detail: String::new(),
        selection: 0,
        filter: String::new(),
        chat_filter: String::new(),
        history_page: 0,
        scroll: 0,
        browser_focus: false,
        sidebar: true,
        editor: Editor::default(),
        form: None,
        saving: false,
        form_error: String::new(),
        last_edit: Instant::now(),
        validated: String::new(),
        palette: false,
        palette_editor: Editor::default(),
        palette_row: 0,
        recent: VecDeque::new(),
        history: Vec::new(),
        history_index: None,
        model,
        session,
        settings,
        pending: VecDeque::new(),
        loading_session: false,
        request_cancel: None,
        current_task: String::new(),
        stream: String::new(),
        answer_live: String::new(),
        reasoning: String::new(),
        show_reasoning: false,
        show_tool_results: false,
        live_tools: VecDeque::new(),
        latest_usage: Value::Null,
        alerts: None,
        approval: None,
        approval_scroll: 0,
        ask_delete: false,
        ask_model_delete: None,
        git_branch: String::new(),
        ask_restore: None,
        experiment_id: None,
        experiment_panel: false,
        graph: Graph::Rates,
        trace_id: None,
        status: "Ready".into(),
        dirty: true,
        sender: output,
        deterministic_test: options.deterministic_test,
        selecting: false,
        selected_line: None,
        pending_rerun: None,
    })
}

pub async fn run(options: Options) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "TUI requires an interactive terminal"
    );
    let store = Store::open(&Store::default_root()?)?;
    let (send, mut updates) = mpsc::unbounded_channel();
    let mut state = start(&options, store, send).await?;
    state.refresh_git();
    let (notices, mut events) = broadcast::channel(512);
    let (requests, mut approvals) = mpsc::channel(8);
    let mut gate = Gate::new(requests, notices, state.settings.allow_read);
    gate.rules = state.settings.permission_rules.clone();
    let mut guard = Some(TerminalMode::enter()?);
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut input = EventStream::new();
    let mut frames = tokio::time::interval(Duration::from_millis(32));
    frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut refresh = tokio::time::interval(Duration::from_secs(2));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let signal = crate::platform::termination_signal();
    tokio::pin!(signal);
    loop {
        tokio::select! {
            result=&mut signal=>{result?;break},
            _=tokio::signal::ctrl_c()=>break,
            item=input.next()=>match item {
                Some(Ok(Event::Key(key)))=>{
                    if key.code==KeyCode::Char('e') && key.modifiers.contains(KeyModifiers::CONTROL) && state.approval.is_none() && !state.ask_delete && state.ask_restore.is_none() && state.ask_model_delete.is_none() {
                        drop(guard.take());
                        let edited=external_edit(&state.editor.text).await;
                        guard=Some(TerminalMode::enter()?);
                        terminal.clear()?;
                        match edited { Ok(text)=>state.editor.replace(text),Err(error)=>state.error(error) }
                    } else {
                        state.alerts=None;
                        match state.key(key,&gate) {Ok(true)=>{},Ok(false)=>break,Err(error)=>state.error(error)}
                    }
                    state.run_rerun(&gate);
                    state.dirty=true;
                }
                Some(Ok(Event::Paste(text)))=>{
                    if !state.saving && !state.ask_delete && state.ask_restore.is_none() && state.ask_model_delete.is_none() && state.approval.is_none() {
                        if state.palette {state.palette_editor.add(&clean(&text));state.palette_row=0;}
                        else {state.editor.add(&clean(&text));state.browser_focus=false;}
                        state.last_edit=Instant::now();state.dirty=true;
                    }
                }
                Some(Ok(Event::Mouse(mouse)))=>{
                    match mouse.kind {
                        MouseEventKind::ScrollUp if state.approval.is_some()=>state.approval_scroll=state.approval_scroll.saturating_sub(3),
                        MouseEventKind::ScrollDown if state.approval.is_some()=>state.approval_scroll=state.approval_scroll.saturating_add(3),
                        MouseEventKind::ScrollUp=>state.scroll=state.scroll.saturating_add(3).min(60_000),
                        MouseEventKind::ScrollDown=>state.scroll=state.scroll.saturating_sub(3),
                        MouseEventKind::Down(_)=>render::click(&mut state,terminal.size()?,mouse.column,mouse.row),
                        _=>{}
                    }
                    state.dirty=true;
                }
                Some(Ok(Event::Resize(..)))=>state.dirty=true,
                Some(Err(error))=>return Err(error.into()),
                None=>break,
                _=>{}
            },
            Some(request)=approvals.recv()=>{if !request.response.is_closed(){state.approval_scroll=0;state.approval=Some(request);state.dirty=true;}},
            notice=events.recv()=>match notice {
                Ok(notice)=>state.notice(notice),
                Err(broadcast::error::RecvError::Lagged(count))=>state.error(format!("Skipped {count} live events · see trace")),
                Err(_)=>{}
            },
            Some(update)=updates.recv()=>{
                state.update(update,&gate);
                gate.reads=state.settings.allow_read;
                gate.rules.clone_from(&state.settings.permission_rules);
                state.start_next(&gate);
            }
            _=refresh.tick()=>{
                if state.experiment_panel && matches!(state.page,Page::Training|Page::Benchmark|Page::Probe) {
                    if let Some(id)=state.experiment_id.clone(){state.open_experiment(id);}
                }
            }
            _=frames.tick()=>{
                if let Some(kind)=state.form.clone() {
                    if state.editor.text!=state.validated && state.last_edit.elapsed()>=Duration::from_millis(300) {
                        let draft=state.editor.text.clone();state.validated=draft.clone();
                        state.spawn(move || {
                            let verdict=service::validate_form(&kind,&draft).map_or_else(|error|error.to_string(),|()|"Valid".into());
                            Ok(Update::Validation(draft,verdict))
                        });
                    }
                }
                if state.dirty {terminal.draw(|frame|render::draw(frame,&state))?;state.dirty=false;}
            }
        }
    }
    state.stop_task();
    if state.working() {
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(event) = updates.recv().await {
                let done = matches!(event, Ok(Update::Turn(_)) | Err(_));
                if done {
                    break;
                }
            }
        })
        .await;
    }
    drop(guard);
    Ok(())
}

async fn external_edit(value: &str) -> Result<String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad.exe".into()
            } else {
                "vi".into()
            }
        });
    let mut args = editor.split_whitespace();
    let name = args.next().context("EDITOR is empty")?;
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(value.as_bytes())?;
    file.flush()?;
    let status = tokio::process::Command::new(name)
        .args(args)
        .arg(file.path())
        .status()
        .await?;
    ensure!(status.success(), "editor exited unsuccessfully");
    ensure!(
        file.path().metadata()?.len() <= 256 * 1024,
        "editor output is too large"
    );
    Ok(clean(&std::fs::read_to_string(file.path())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[tokio::test]
    async fn draws_each_page_on_narrow_and_wide_terminals() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let store = Store::open(home.path())?;
        let options = Options {
            workdir: Some(work.path().into()),
            ..Options::default()
        };
        let mut state = start(&options, store, mpsc::unbounded_channel().0).await?;
        for size in [(54, 16), (118, 30)] {
            let mut term = Terminal::new(TestBackend::new(size.0, size.1))?;
            for page in Page::NAV {
                state.page = page;
                term.draw(|frame| render::draw(frame, &state))?;
                let buffer = term.backend().buffer();
                let header = (0..size.0)
                    .map(|x| buffer[(x, 0)].symbol())
                    .collect::<String>();
                assert!(header.contains("EVOLITH"));
                assert!(header.contains(page.title()), "missing label for: {page:?}");
            }
            state.page = Page::Agent;
            state.current_task = "检查中文宽度".into();
            state.stream = "例".repeat(16000);
            term.draw(|frame| render::draw(frame, &state))?;
        }
        Ok(())
    }
}
