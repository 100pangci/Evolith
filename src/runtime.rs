// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use crate::{
    genome::{self, Dispatch, Genome, InstructionPosition, ToolKind, ToolSpec},
    model::{self, Adapter, Model, Reply, Usage},
    trace::EventBus,
    workspace::Workspace,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Limits {
    pub requests: u64,
    pub tokens: u64,
    pub seconds: u64,
    pub micro_usd: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Metrics {
    pub requests: u64,
    pub tokens: u64,
    pub accounted_tokens: u64,
    pub cached_tokens: u64,
    pub usage_requests: u64,
    pub priced_requests: u64,
    pub accounted_micro_usd: u64,
    pub measured_micro_usd: u64,
    pub tools: u64,
    pub failed_tools: u64,
    pub repeated_batches: u64,
    pub suppressed_tools: u64,
    pub api_failures: u64,
    pub recovery_attempts: u64,
    pub recovery_successes: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct State {
    stage: String,
    rounds: Vec<Vec<Value>>,
    answer: String,
    metrics: Metrics,
    snapshot: BTreeMap<String, String>,
    previous_batch: Option<String>,
    successive_batches: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Summary {
    pub status: String,
    pub answer: String,
    pub metrics: Metrics,
}

impl State {
    pub fn fresh(genome: &Genome, snapshot: BTreeMap<String, String>) -> Self {
        Self {
            stage: genome.entry.clone(),
            rounds: Vec::new(),
            answer: String::new(),
            metrics: Metrics::default(),
            snapshot,
            previous_batch: None,
            successive_batches: 0,
        }
    }

    pub fn resume(events: &[Value], snapshot: &BTreeMap<String, String>) -> Result<Self> {
        ensure!(
            !events.iter().any(
                |event| event["event"] == "finish" || event["data"]["payload_redacted"] == true
            ),
            "finished or redacted session cannot resume"
        );
        let last = events.last().context("empty trace")?;
        ensure!(
            last["event"] == "checkpoint",
            "session ended during an uncommitted operation"
        );
        let state: Self = serde_json::from_value(last["payload"].clone())
            .context("session payloads are required for resume")?;
        ensure!(
            &state.snapshot == snapshot,
            "workspace changed since checkpoint"
        );
        Ok(state)
    }
}

#[derive(Deserialize)]
struct RecordedCall {
    name: String,
    arguments: String,
    result: Value,
}

pub enum Backend {
    Live {
        adapter: Adapter,
        workspace: Arc<Workspace>,
        gate: Option<crate::control::Gate>,
    },
    Replay(VecDeque<Value>),
}

impl Backend {
    async fn complete(&mut self, request: &Value, deadline: Duration) -> Result<Result<Reply>> {
        match self {
            Self::Live { adapter, gate, .. } => {
                if let Some(gate) = gate {
                    let mut cancel = gate.cancel_request.subscribe();
                    Ok(tokio::select! {
                        result=adapter.complete(request,deadline,Some(&gate.notices))=>result,
                        _=cancel.recv()=>Err(anyhow::anyhow!("current model request cancelled by user")),
                    })
                } else {
                    Ok(adapter.complete(request, deadline, None).await)
                }
            }
            Self::Replay(events) => {
                let event = next(events, "model_request")?;
                ensure!(
                    event["payload"] == *request,
                    "model request diverged on replay"
                );
                let event = events.pop_front().context("missing model result")?;
                match event["event"].as_str() {
                    Some("model_response") => {
                        Ok(Ok(serde_json::from_value(event["payload"].clone())?))
                    }
                    Some("model_error") => Ok(Err(anyhow::anyhow!("recorded API error"))),
                    _ => anyhow::bail!("unexpected replay event"),
                }
            }
        }
    }

    async fn tools(
        &mut self,
        calls: &[model::Call],
        tools: &[&ToolSpec],
        stage: &genome::Stage,
        deadline: Instant,
        suppress: bool,
    ) -> Result<Vec<Value>> {
        match self {
            Self::Live { .. } if suppress => Ok(calls
                .iter()
                .map(|_| {
                    json!({
                        "value":{"ok":false,"error":"strategy suppressed a repeated tool batch"},
                        "duration_ms":0
                    })
                })
                .collect()),
            Self::Live {
                workspace, gate, ..
            } => {
                let resolve =
                    |call: &model::Call| tools.iter().copied().find(|spec| spec.name == call.name);
                let mut results = Vec::new();
                let mut batch = Vec::new();
                for call in calls {
                    if let Some(gate) = gate.as_ref() {
                        let _ = gate.notices.send(json!({"event":"tool_state","data":{"name":call.name,"id":call.id,"state":"queued"}}));
                    }
                    let spec = resolve(call);
                    if matches!(stage.dispatch, Dispatch::ReadParallel)
                        && matches!(
                            spec.map(|tool| tool.kind),
                            Some(ToolKind::Read | ToolKind::Search)
                        )
                    {
                        batch.push(tool_task(
                            workspace.clone(),
                            spec,
                            call,
                            deadline,
                            gate.as_ref(),
                        ));
                    } else {
                        results.extend(futures_util::future::join_all(batch.drain(..)).await);
                        results.push(
                            tool_task(workspace.clone(), spec, call, deadline, gate.as_ref()).await,
                        );
                    }
                }
                results.extend(futures_util::future::join_all(batch).await);
                Ok(results)
            }
            Self::Replay(events) => calls
                .iter()
                .map(|call| {
                    let event = next(events, "tool")?;
                    let record: RecordedCall = serde_json::from_value(event["payload"].clone())?;
                    ensure!(
                        record.name == call.name && record.arguments == call.arguments,
                        "tool call diverged on replay"
                    );
                    Ok(record.result)
                })
                .collect(),
        }
    }

    pub fn recorded(events: &[Value]) -> Result<Self> {
        ensure!(
            !events
                .iter()
                .any(|event| event["data"]["payload_redacted"] == true),
            "replay requires unredacted payloads"
        );
        let entries = events
            .iter()
            .filter(|event| {
                matches!(
                    event["event"].as_str(),
                    Some("model_request" | "model_response" | "model_error" | "tool")
                )
            })
            .cloned()
            .collect();
        Ok(Self::Replay(entries))
    }
}

async fn tool_task(
    workspace: Arc<Workspace>,
    spec: Option<&ToolSpec>,
    call: &model::Call,
    deadline: Instant,
    gate: Option<&crate::control::Gate>,
) -> Value {
    let start = Instant::now();
    let mut failure = "tool_selection";
    let result: Result<Value> = async {
        let spec = spec.context("unknown tool name")?;
        failure = "tool_arguments";
        let args = spec.prepare(&call.arguments)?;
        let kind = spec.kind;
        failure = "tool_permission";
        if let Some(gate) = gate {
            gate.check(kind, &call.name, &args, deadline).await?;
            let _ = gate.notices.send(json!({"event":"tool_state","data":{"name":call.name,"id":call.id,"state":"running"}}));
        }
        failure = if kind == ToolKind::Edit { "edit_failed" } else { "tool_failed" };
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("time budget exhausted")?;
        if matches!(kind, ToolKind::Read | ToolKind::Search) {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(workspace.apply(kind, args, remaining))
            })
            .await?
        } else {
            workspace.apply(kind, args, remaining).await
        }
    }
    .await;
    let value = result.unwrap_or_else(|error| json!({"ok":false,"error":error.to_string()}));
    let duration = start.elapsed().as_millis() as u64;
    if let Some(gate) = gate {
        let mut data = json!({"name":call.name,"id":call.id,"state":if value["ok"]==true {"completed"} else {"failed"},"duration_ms":duration,"result":value});
        if let Ok(redactor) = crate::trace::Redactor::new() {
            redactor.scrub(&mut data);
        }
        let _ = gate.notices.send(json!({"event":"tool_state","data":data}));
    }
    json!({"value":value,"duration_ms":duration,"failure":if value["ok"] == true { None } else { Some(failure) }})
}

fn next(events: &mut VecDeque<Value>, kind: &str) -> Result<Value> {
    let event = events.pop_front().context("recorded events exhausted")?;
    ensure!(event["event"] == kind, "expected recorded {kind}");
    Ok(event)
}

pub struct Run<'a> {
    pub model: &'a Model,
    pub genome: &'a Genome,
    pub task: &'a str,
    pub prior: &'a [Value],
    pub limits: &'a Limits,
    pub events: EventBus<'a>,
    pub backend: Backend,
}

impl Run<'_> {
    fn log(&mut self, name: &str, data: Value, payload: Option<Value>) -> Result<()> {
        self.events.publish(name, data, payload)
    }

    pub async fn run(mut self, mut state: State) -> Result<Summary> {
        let start = Instant::now();
        let elapsed = state.metrics.elapsed_ms;
        let wall =
            Duration::from_secs(self.limits.seconds).saturating_sub(Duration::from_millis(elapsed));
        let deadline = start + wall;
        let replay = matches!(self.backend, Backend::Replay(_));
        let mut budget_violated = false;
        self.log(
            "checkpoint",
            json!({"stage":state.stage}),
            Some(serde_json::to_value(&state)?),
        )?;
        let status = loop {
            let stage = self.genome.stages.get(&state.stage);
            let output = stage
                .and_then(|stage| stage.max_output_tokens)
                .unwrap_or(self.genome.max_output_tokens);
            let reserved = Usage {
                input: self.model.context_limit,
                output,
                cached: None,
            };
            let reserved_micro = self
                .model
                .pricing
                .as_ref()
                .map_or(0, |price| price.cost(reserved));
            let status = match state.stage.as_str() {
                "$finish" => Some("finished"),
                "$fail" => Some("failed"),
                _ if budget_violated => Some("provider_budget_violation"),
                _ if state.metrics.requests >= self.limits.requests
                    || state
                        .metrics
                        .accounted_tokens
                        .saturating_add(reserved.total())
                        > self.limits.tokens
                    || self.limits.micro_usd.is_some_and(|budget| {
                        state
                            .metrics
                            .accounted_micro_usd
                            .saturating_add(reserved_micro)
                            > budget
                    })
                    || (!replay && Instant::now() >= deadline) =>
                {
                    Some("budget_exhausted")
                }
                _ => None,
            };
            if let Some(status) = status {
                break status;
            }
            let stage = stage.context("current strategy stage missing")?;
            let first = state.metrics.requests == 0;
            let tools = stage.tools(&self.genome.tools, first);
            let definitions: Vec<_> = tools.iter().map(|tool| tool.definition()).collect();
            let instruction = match stage.instruction_position {
                InstructionPosition::System => stage.instruction.as_str(),
                InstructionPosition::FirstSystem if first => stage.instruction.as_str(),
                _ => "",
            };
            let task = if matches!(stage.instruction_position, InstructionPosition::Task)
                && !stage.instruction.is_empty()
            {
                std::borrow::Cow::Owned(format!("{}\n\n{}", self.task, stage.instruction))
            } else {
                std::borrow::Cow::Borrowed(self.task)
            };
            let mut messages =
                stage
                    .context
                    .messages(&self.genome.system, instruction, &task, &state.rounds);
            messages.splice(1..1, self.prior.iter().cloned());
            let request = model::request(
                self.model,
                messages,
                &definitions,
                stage.temperature.unwrap_or(self.genome.temperature),
                output,
            );
            if serde_json::to_vec(&request)?.len() > 2 * 1024 * 1024 {
                break "context_byte_limit";
            }
            if let Backend::Replay(events) = &self.backend {
                if events.is_empty() {
                    break "budget_exhausted";
                }
            }
            let sent = request["messages"].as_array().map_or(0, Vec::len);
            let available = 2 + self.prior.len() + state.rounds.iter().map(Vec::len).sum::<usize>();
            self.log(
                "model_request",
                json!({"stage":state.stage,"messages":sent,
                "omitted_messages":available.saturating_sub(sent),
                "reserved_tokens":reserved.total(),"reserved_micro_usd":reserved_micro}),
                Some(request.clone()),
            )?;
            state.metrics.requests += 1;
            let turn = Instant::now();
            let reply = self
                .backend
                .complete(
                    &request,
                    deadline
                        .saturating_duration_since(turn)
                        .min(Duration::from_secs(90)),
                )
                .await?;
            let duration = turn.elapsed().as_millis() as u64;
            let usage = reply.as_ref().ok().and_then(|reply| reply.usage);
            let measured = usage.unwrap_or(reserved);
            budget_violated = measured.input > reserved.input || measured.output > reserved.output;
            state.metrics.accounted_tokens = state
                .metrics
                .accounted_tokens
                .saturating_add(measured.total());
            if let Some(price) = &self.model.pricing {
                let cost = price.cost(measured);
                state.metrics.accounted_micro_usd =
                    state.metrics.accounted_micro_usd.saturating_add(cost);
                if usage.is_some() {
                    state.metrics.priced_requests += 1;
                    state.metrics.measured_micro_usd =
                        state.metrics.measured_micro_usd.saturating_add(cost);
                }
            }
            if let Some(usage) = usage {
                state.metrics.usage_requests += 1;
                state.metrics.tokens += usage.total();
                state.metrics.cached_tokens += usage.cached.unwrap_or(0);
            }
            let previous = state.stage.clone();
            let event = match reply {
                Err(error) => {
                    state.metrics.api_failures += 1;
                    state.previous_batch = None;
                    let kind = error
                        .downcast_ref::<model::Failure>()
                        .copied()
                        .unwrap_or(model::Failure::Protocol);
                    self.log(
                        "model_error",
                        json!({"duration_ms":duration,"kind":kind.as_str(),"error":format!("{error:#}")}),
                        None,
                    )?;
                    state.stage.clone_from(&stage.edges.api_failed);
                    "api_failed"
                }
                Ok(reply) => {
                    self.log("model_response", json!({"duration_ms":duration,"first_token_ms":reply.first_token_ms,"usage":reply.usage,"finish_reason":reply.finish_reason,"reasoning_bytes":reply.reasoning_bytes,"server_model":reply.server_model,"fingerprint":reply.fingerprint}), Some(serde_json::to_value(&reply)?))?;
                    if budget_violated {
                        break "provider_budget_violation";
                    }
                    state.answer.clone_from(&reply.content);
                    if reply.calls.is_empty() {
                        state.previous_batch = None;
                        state
                            .rounds
                            .push(vec![json!({"role":"assistant","content":reply.content})]);
                        state.stage.clone_from(&stage.edges.answer);
                        "answer"
                    } else {
                        let identity: Vec<_> = reply
                            .calls
                            .iter()
                            .map(|call| {
                                let args = serde_json::from_str::<Value>(&call.arguments)
                                    .unwrap_or_else(|_| json!(call.arguments));
                                json!([call.name, args])
                            })
                            .collect();
                        let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity)?));
                        if state.previous_batch.as_ref() == Some(&hash) {
                            state.successive_batches += 1;
                            state.metrics.repeated_batches += 1;
                        } else {
                            state.previous_batch = Some(hash);
                            state.successive_batches = 1;
                        }
                        let suppress = stage
                            .loop_guard
                            .as_ref()
                            .is_some_and(|guard| guard.suppresses(state.successive_batches));
                        let results = self
                            .backend
                            .tools(&reply.calls, &tools, stage, deadline, suppress)
                            .await?;
                        if suppress {
                            state.metrics.suppressed_tools += reply.calls.len() as u64;
                        }
                        let message_calls: Vec<_> = reply.calls.iter().map(|call| json!({
                            "id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}
                        })).collect();
                        let content = (!reply.content.is_empty()).then_some(&reply.content);
                        let mut assistant = json!({"role":"assistant","content":content,"tool_calls":message_calls});
                        if self.model.echo_reasoning.unwrap_or(false) {
                            assistant["reasoning_content"] = json!(reply.reasoning);
                        }
                        let mut round = vec![assistant];
                        let mut failed = false;
                        for (call, result) in reply.calls.iter().zip(results) {
                            let failure = result["failure"].clone();
                            let (value, duration) = if result.get("value").is_some()
                                && result.get("duration_ms").is_some()
                            {
                                (
                                    result["value"].clone(),
                                    result["duration_ms"].as_u64().unwrap_or_default(),
                                )
                            } else {
                                (result, 0)
                            };
                            let ok = value["ok"] == true;
                            failed |= !ok;
                            state.metrics.tools += 1;
                            state.metrics.failed_tools += u64::from(!ok);
                            let kind = tools
                                .iter()
                                .find(|spec| spec.name == call.name)
                                .map(|spec| spec.kind);
                            let read_fingerprint =
                                matches!(kind, Some(ToolKind::Read | ToolKind::Search)).then(
                                    || format!("{:x}", Sha256::digest(call.arguments.as_bytes())),
                                );
                            self.log("tool", json!({"name":call.name,"ok":ok,"suppressed":suppress,
                                "duration_ms":duration,"failure":failure,"read_fingerprint":read_fingerprint}),
                                Some(json!({"name":call.name,"arguments":call.arguments,"result":value})))?;
                            round.push(json!({"role":"tool","tool_call_id":call.id,"content":serde_json::to_string(&value)?}));
                        }
                        state.rounds.push(round);
                        if let Backend::Live { workspace, .. } = &self.backend {
                            let workspace = workspace.clone();
                            let snapshot =
                                tokio::task::spawn_blocking(move || workspace.snapshot()).await??;
                            let changed: Vec<_> = snapshot
                                .iter()
                                .filter(|(path, hash)| state.snapshot.get(*path) != Some(*hash))
                                .collect();
                            let removed: Vec<_> = state
                                .snapshot
                                .keys()
                                .filter(|path| !snapshot.contains_key(*path))
                                .collect();
                            self.log(
                                "workspace",
                                json!({"changed":changed,"removed":removed}),
                                None,
                            )?;
                            state.snapshot = snapshot;
                        }
                        if let Some(next) = stage.on_repeat.as_ref().filter(|_| suppress) {
                            state.stage.clone_from(next);
                            "repeat_guard"
                        } else if failed {
                            state.stage.clone_from(&stage.edges.tools_failed);
                            "tools_failed"
                        } else {
                            state.stage.clone_from(&stage.edges.tools_ok);
                            "tools_ok"
                        }
                    }
                }
            };
            if previous != self.genome.entry {
                state.metrics.recovery_attempts += 1;
                if event == "tools_ok" || (event == "answer" && state.stage == "$finish") {
                    state.metrics.recovery_successes += 1;
                }
            }
            state.metrics.elapsed_ms = elapsed + start.elapsed().as_millis() as u64;
            self.log(
                "transition",
                json!({"from":previous,"to":state.stage,"on":event}),
                None,
            )?;
            let requests_left = self.limits.requests.saturating_sub(state.metrics.requests);
            if let Some(fallback) = self
                .genome
                .stages
                .get(&state.stage)
                .and_then(|next| next.low_budget.as_ref())
                .filter(|fallback| {
                    requests_left > 0
                        && requests_left <= fallback.requests_left
                        && state.stage != fallback.target
                })
            {
                self.log(
                    "transition",
                    json!({
                        "from":state.stage,"to":fallback.target,"on":"low_request_budget",
                        "requests_left":requests_left,"threshold":fallback.requests_left,
                    }),
                    None,
                )?;
                state.stage.clone_from(&fallback.target);
            }
            self.log(
                "checkpoint",
                json!({"stage":state.stage}),
                Some(serde_json::to_value(&state)?),
            )?;
        };
        if let Backend::Replay(events) = &self.backend {
            ensure!(
                events.is_empty(),
                "replay finished before consuming recorded events"
            );
        }
        state.metrics.elapsed_ms = elapsed + start.elapsed().as_millis() as u64;
        let summary = Summary {
            status: status.into(),
            answer: state.answer,
            metrics: state.metrics,
        };
        let serialized = serde_json::to_value(&summary)?;
        self.log(
            "finish",
            json!({"status":summary.status,"metrics":summary.metrics}),
            Some(serialized),
        )?;
        Ok(summary)
    }
}
