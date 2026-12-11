// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use anyhow::{bail, ensure, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub id: String,
    pub provider: String,
    pub base_url: String,
    pub checkpoint: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_limit: u64,
    pub pricing: Option<Pricing>,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    pub include_stream_usage: Option<bool>,
    pub echo_reasoning: Option<bool>,
    pub output_token_field: Option<OutputTokenField>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputTokenField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input_micro_usd_per_million: u64,
    pub output_micro_usd_per_million: u64,
    pub cached_input_micro_usd_per_million: Option<u64>,
}

impl Pricing {
    pub fn cost(&self, usage: Usage) -> u64 {
        let cached = usage.cached.unwrap_or(0).min(usage.input);
        let sum = u128::from(usage.input - cached) * u128::from(self.input_micro_usd_per_million)
            + u128::from(cached)
                * u128::from(
                    self.cached_input_micro_usd_per_million
                        .unwrap_or(self.input_micro_usd_per_million),
                )
            + u128::from(usage.output) * u128::from(self.output_micro_usd_per_million);
        sum.div_ceil(1_000_000).min(u128::from(u64::MAX)) as u64
    }
}

impl Model {
    pub fn validate(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.base_url).context("invalid base URL")?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "base URL must not embed credentials, query, or fragment"
        );
        ensure!(
            url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
            "HTTPS or loopback HTTP required"
        );
        ensure!(
            !self.id.is_empty()
                && !self.provider.is_empty()
                && (1..=4_000_000).contains(&self.context_limit),
            "invalid model identity or context limit"
        );
        if let Some(pricing) = &self.pricing {
            ensure!(
                pricing.input_micro_usd_per_million <= 1_000_000_000_000
                    && pricing.output_micro_usd_per_million <= 1_000_000_000_000,
                "pricing exceeds supported range"
            );
            ensure!(
                pricing.cached_input_micro_usd_per_million.unwrap_or(0)
                    <= pricing.input_micro_usd_per_million,
                "cached price exceeds input price"
            );
        }
        Ok(())
    }
}

#[derive(Copy, Clone, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(rename = "prompt_tokens")]
    pub input: u64,
    #[serde(rename = "completion_tokens")]
    pub output: u64,
    #[serde(default)]
    pub cached: Option<u64>,
}

impl Usage {
    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Reply {
    pub content: String,
    pub calls: Vec<Call>,
    pub usage: Option<Usage>,
    pub reasoning_bytes: usize,
    #[serde(skip)]
    pub reasoning: String,
    pub finish_reason: Option<String>,
    pub server_model: Option<String>,
    pub fingerprint: Option<String>,
    #[serde(skip)]
    pub first_token_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

struct Stream {
    reply: Reply,
    calls: BTreeMap<u64, Call>,
    done: bool,
    echo_reasoning: bool,
    started: std::time::Instant,
}

impl Stream {
    fn new(echo_reasoning: bool) -> Self {
        Self {
            reply: Reply::default(),
            calls: BTreeMap::new(),
            done: false,
            echo_reasoning,
            started: std::time::Instant::now(),
        }
    }

    fn event(&mut self, data: &str, live: Option<&crate::control::Notices>) -> Result<()> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(data).map_err(|_| anyhow::anyhow!("malformed SSE JSON"))?;
        ensure!(
            value.get("error").is_none(),
            "provider reported a streaming error"
        );
        if let Some(model) = value["model"].as_str() {
            self.reply.server_model = Some(model.to_owned());
        }
        if let Some(fingerprint) = value["system_fingerprint"].as_str() {
            self.reply.fingerprint = Some(fingerprint.to_owned());
        }
        if value["usage"].is_object() {
            let mut usage: Usage =
                serde_json::from_value(value["usage"].clone()).context("invalid token usage")?;
            usage.cached = value["usage"]["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| value["usage"]["prompt_cache_hit_tokens"].as_u64());
            self.reply.usage = Some(usage);
        }
        for choice in value["choices"].as_array().into_iter().flatten() {
            ensure!(
                choice["index"].as_u64().unwrap_or(0) == 0,
                "unexpected choice index"
            );
            let delta = &choice["delta"];
            self.reply
                .content
                .push_str(delta["content"].as_str().unwrap_or_default());
            let reasoning = delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str())
                .unwrap_or_default();
            if self.reply.first_token_ms.is_none()
                && (!delta["content"].as_str().unwrap_or_default().is_empty()
                    || !reasoning.is_empty()
                    || delta["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty()))
            {
                self.reply.first_token_ms = Some(self.started.elapsed().as_millis() as u64);
            }
            if let Some(live) = live {
                let content = delta["content"].as_str().unwrap_or_default();
                if !content.is_empty() || !reasoning.is_empty() {
                    let _ = live.send(
                        json!({"event":"delta","data":{"text":content,"reasoning":reasoning}}),
                    );
                }
            }
            self.reply.reasoning_bytes += reasoning.len();
            if self.echo_reasoning {
                self.reply.reasoning.push_str(reasoning);
            }
            if let Some(reason) = choice["finish_reason"].as_str() {
                self.reply.finish_reason = Some(reason.to_owned());
            }
            for fragment in delta["tool_calls"].as_array().into_iter().flatten() {
                let index = fragment["index"]
                    .as_u64()
                    .context("missing tool-call index")?;
                ensure!(index < 64, "tool-call count limit exceeded");
                let call = self.calls.entry(index).or_default();
                if let Some(id) = fragment["id"].as_str() {
                    ensure!(
                        call.id.is_empty() || call.id == id,
                        "tool-call ID changed in stream"
                    );
                    call.id = id.to_owned();
                }
                call.name
                    .push_str(fragment["function"]["name"].as_str().unwrap_or_default());
                call.arguments.push_str(
                    fragment["function"]["arguments"]
                        .as_str()
                        .unwrap_or_default(),
                );
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Reply> {
        ensure!(
            self.done || self.reply.finish_reason.is_some(),
            "incomplete SSE response"
        );
        let reason = self.reply.finish_reason.as_deref();
        if reason == Some("length") {
            return Err(anyhow::anyhow!("model output limit").context(Failure::OutputLimit));
        }
        if matches!(reason, Some("content_filter" | "error")) {
            bail!("model response ended with {reason:?}");
        }
        let mut ids = std::collections::HashSet::new();
        for call in self.calls.values() {
            ensure!(
                !call.id.is_empty() && !call.name.is_empty() && ids.insert(&call.id),
                "invalid tool-call identity"
            );
        }
        self.reply.calls = self.calls.into_values().collect();
        ensure!(
            !self.reply.content.is_empty() || !self.reply.calls.is_empty(),
            "empty model response"
        );
        Ok(self.reply)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Provider,
    Protocol,
    OutputLimit,
}

impl Failure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider_error",
            Self::Protocol => "protocol_error",
            Self::OutputLimit => "output_limit",
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.as_str())
    }
}

impl std::error::Error for Failure {}

pub struct Adapter {
    client: reqwest::Client,
    endpoint: String,
    key: Option<String>,
    echo_reasoning: bool,
}

impl Adapter {
    pub fn new(model: &Model, key: Option<String>) -> Result<Self> {
        model.validate()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            endpoint: format!("{}/chat/completions", model.base_url.trim_end_matches('/')),
            key,
            echo_reasoning: model.echo_reasoning.unwrap_or(false),
        })
    }

    pub async fn complete(
        &self,
        request: &Value,
        deadline: Duration,
        live: Option<&crate::control::Notices>,
    ) -> Result<Reply> {
        let started = std::time::Instant::now();
        let mut post = self
            .client
            .post(&self.endpoint)
            .timeout(deadline)
            .json(request);
        if let Some(key) = &self.key {
            post = post.bearer_auth(key);
        }
        let response = post.send().await.map_err(|error| {
            anyhow::anyhow!("model transport failure (timeout: {})", error.is_timeout())
                .context(Failure::Provider)
        })?;
        let status = response.status();
        if !status.is_success() {
            let category = match status.as_u16() {
                400 | 415 | 422 => Failure::Protocol,
                _ => Failure::Provider,
            };
            return Err(anyhow::anyhow!("model HTTP {status}").context(category));
        }
        let mut body = response.bytes_stream();
        let mut parser = Stream::new(self.echo_reasoning);
        parser.started = started;
        let mut pending = Vec::new();
        let mut data = String::new();
        let mut size = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| {
                anyhow::anyhow!("model stream disconnected").context(Failure::Provider)
            })?;
            size += chunk.len();
            ensure!(
                size <= 4 * 1024 * 1024,
                "model response exceeded byte limit"
            );
            pending.extend_from_slice(&chunk);
            let mut consumed = 0;
            while let Some(relative) = pending[consumed..].iter().position(|byte| *byte == b'\n') {
                let end = consumed + relative;
                let line = std::str::from_utf8(&pending[consumed..end])?.trim_end_matches('\r');
                consumed = end + 1;
                if line.is_empty() && !data.is_empty() {
                    parser.event(data.trim_end_matches('\n'), live)?;
                    data.clear();
                } else if let Some(fragment) = line.strip_prefix("data:") {
                    data.push_str(fragment.strip_prefix(' ').unwrap_or(fragment));
                    data.push('\n');
                }
                if parser.done {
                    return parser.finish();
                }
            }
            pending.drain(..consumed);
        }
        if !pending.is_empty() {
            let line = std::str::from_utf8(&pending)?.trim_end_matches('\r');
            if let Some(fragment) = line.strip_prefix("data:") {
                data.push_str(fragment.strip_prefix(' ').unwrap_or(fragment));
            }
        }
        if !data.is_empty() {
            parser.event(data.trim_end_matches('\n'), live)?;
        }
        parser.finish()
    }
}

pub fn request(
    model: &Model,
    messages: Vec<Value>,
    tools: &[Value],
    temperature: f64,
    output: u64,
) -> Value {
    let mut value = json!({
        "model": model.id, "messages":messages, "tools": tools,
        "temperature":temperature,"stream":true
    });
    let field = match model.output_token_field {
        Some(OutputTokenField::MaxCompletionTokens) => "max_completion_tokens",
        _ => "max_tokens",
    };
    value[field] = json!(output);
    if model.include_stream_usage.unwrap_or(true) {
        value["stream_options"] = json!({"include_usage":true});
    }
    if let Some(effort) = &model.reasoning_effort {
        value["reasoning_effort"] = json!(effort);
    }
    if let Some(parallel) = model.parallel_tool_calls {
        value["parallel_tool_calls"] = json!(parallel);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn joins_calls_and_reports_usage() {
        let mut stream = Stream::new(true);
        stream.event(r#"{"choices":[{"index":0,"delta":{"reasoning_content":"secret","tool_calls":[{"index":0,"id":"x","function":{"name":"read","arguments":"{"}}]}}]}"#, None).unwrap();
        stream.event(r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":8}}}"#, None).unwrap();
        let reply = stream.finish().unwrap();
        assert_eq!(reply.calls[0].arguments, "{}");
        assert_eq!(reply.usage.unwrap().cached, Some(8));
        assert_eq!(reply.reasoning_bytes, 6);
        assert_eq!(reply.reasoning, "secret");
        assert!(!serde_json::to_string(&reply).unwrap().contains("secret"));
    }
}
