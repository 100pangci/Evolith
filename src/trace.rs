// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use crate::platform;
use anyhow::{ensure, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct EventBus<'a> {
    pub journal: Option<&'a mut Trace>,
    pub notices: Option<tokio::sync::broadcast::Sender<Value>>,
}

impl EventBus<'_> {
    pub fn publish(&mut self, kind: &str, data: Value, payload: Option<Value>) -> Result<()> {
        if let Some(trace) = self.journal.as_deref_mut() {
            let notice = trace.event(kind, data, payload)?;
            if let Some(sender) = &self.notices {
                let _ = sender.send(notice);
            }
        }
        Ok(())
    }
}

pub struct Trace {
    file: File,
    _lease: File,
    sequence: usize,
    payloads: bool,
    redactor: Redactor,
}

pub struct Redactor {
    secrets: Vec<String>,
    patterns: Regex,
}

impl Redactor {
    pub fn new() -> Result<Self> {
        let mut secrets: Vec<_> = std::env::vars()
            .filter(|(name, value)| {
                let name = name.to_ascii_uppercase();
                let credential = matches!(
                    name.as_str(),
                    "HARNESS_API_KEY" | "OPENAI_API_KEY" | "DEEPSEEK_API_KEY"
                );
                !value.is_empty()
                    && (credential
                        || (value.len() >= 8
                            && [
                                "KEY",
                                "TOKEN",
                                "SECRET",
                                "PASSWORD",
                                "CREDENTIAL",
                                "AUTHORIZATION",
                            ]
                            .iter()
                            .any(|needle| name.contains(needle))))
            })
            .map(|(_, value)| value)
            .collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        let patterns = Regex::new(
            r#"(?i)bearer [a-z0-9._+/=-]+|(?:sk|ghp|gho|github_pat|xox[baprs])[-_][a-z0-9_-]{8,}|(?:api[_-]?key|password|secret|access[_-]?token)(?:["']?\s*)[:=]\s*["']?[^"'\s,;}{]{4,}|-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----"#,
        )?;
        Ok(Self { secrets, patterns })
    }

    fn string(&self, value: &str) -> String {
        let mut value = value.to_owned();
        for secret in &self.secrets {
            value = value.replace(secret, "[redacted]");
        }
        self.patterns.replace_all(&value, "[redacted]").into_owned()
    }

    pub fn scrub(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.string(text),
            Value::Array(values) => values.iter_mut().for_each(|item| self.scrub(item)),
            Value::Object(object) => {
                let original = std::mem::take(object);
                for (key, mut item) in original {
                    if matches!(
                        key.to_ascii_lowercase().as_str(),
                        "authorization"
                            | "api_key"
                            | "password"
                            | "access_token"
                            | "secret"
                            | "reasoning_content"
                    ) {
                        item = json!("[redacted]");
                    } else {
                        self.scrub(&mut item);
                    }
                    object.insert(self.string(&key), item);
                }
            }
            _ => {}
        }
    }
}

impl Trace {
    pub fn add_secret(&mut self, secret: &str) {
        if !secret.is_empty() {
            self.redactor.secrets.push(secret.to_owned());
            self.redactor
                .secrets
                .sort_by_key(|secret| std::cmp::Reverse(secret.len()));
            self.redactor.secrets.dedup();
        }
    }
    pub fn redact_text(&self, text: &str) -> String {
        self.redactor.string(text)
    }
    pub fn open(path: &Path, payloads: bool, resume: bool) -> Result<Self> {
        let sequence = if resume { read(path)?.len() } else { 0 };
        let mut options = OpenOptions::new();
        platform::private_options(options.append(true));
        if !resume {
            options.create_new(true);
        }
        let lease = platform::private_options(&mut OpenOptions::new())
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("trace-lock"))?;
        ensure!(lease.try_lock().is_ok(), "session trace is locked");
        let file = options.open(path)?;
        #[cfg(unix)]
        ensure!(file.try_lock().is_ok(), "session trace is locked");
        if resume {
            ensure!(
                read(path)?.len() == sequence,
                "trace changed while opening session"
            );
        }
        Ok(Self {
            file,
            _lease: lease,
            sequence,
            payloads,
            redactor: Redactor::new()?,
        })
    }

    pub fn event(
        &mut self,
        kind: &str,
        mut data: Value,
        mut payload: Option<Value>,
    ) -> Result<Value> {
        self.redactor.scrub(&mut data);
        if self.payloads {
            if let Some(value) = payload.as_mut() {
                let original = value.clone();
                self.redactor.scrub(value);
                if *value != original {
                    data["payload_redacted"] = json!(true);
                }
            }
        } else {
            payload = None;
        }
        let time_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        let mut event =
            json!({"v":1,"seq":self.sequence,"time_ms":time_ms,"event":kind,"data":data});
        let notice = event.clone();
        if let Some(payload) = payload {
            event["payload"] = payload;
        }
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.sequence += 1;
        Ok(notice)
    }
}

pub fn read(path: &Path) -> Result<Vec<Value>> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 256 * 1024 * 1024,
        "trace exceeds reader size limit"
    );
    BufReader::new(file)
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let event: Value = serde_json::from_str(&line?)
                .with_context(|| format!("invalid trace event {index}"))?;
            ensure!(
                event["v"] == 1 && event["seq"] == index,
                "invalid trace sequence at {index}"
            );
            Ok(event)
        })
        .collect()
}
