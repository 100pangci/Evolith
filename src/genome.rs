// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT: &str = include_str!("../genomes/default.json");
pub const SCHEMA: &str = include_str!("../schemas/genome.schema.json");
pub const PROFILE_SCHEMA: &str = include_str!("../schemas/profile.schema.json");

#[derive(Deserialize)]
pub struct Genome {
    pub system: String,
    pub temperature: f64,
    pub max_output_tokens: u64,
    pub entry: String,
    pub stages: BTreeMap<String, Stage>,
    pub tools: Vec<ToolSpec>,
}

#[derive(Deserialize)]
pub struct Stage {
    pub context: Context,
    pub dispatch: Dispatch,
    pub instruction: String,
    pub edges: Edges,
    pub loop_guard: Option<LoopGuard>,
}

#[derive(Deserialize)]
#[serde(tag = "module")]
pub enum Context {
    #[serde(rename = "full@1")]
    Full,
    #[serde(rename = "window@1")]
    Window { keep: usize },
}

#[derive(Deserialize)]
pub enum Dispatch {
    #[serde(rename = "ordered@1")]
    Ordered,
    #[serde(rename = "read_parallel@1")]
    ReadParallel,
}

#[derive(Deserialize)]
#[serde(tag = "module")]
pub enum LoopGuard {
    #[serde(rename = "consecutive_calls@1")]
    ConsecutiveCalls { threshold: u64 },
}

impl LoopGuard {
    pub fn suppresses(&self, successive_batches: u64) -> bool {
        match self {
            Self::ConsecutiveCalls { threshold } => successive_batches >= *threshold,
        }
    }
}

#[derive(Deserialize)]
pub struct Edges {
    pub tools_ok: String,
    pub tools_failed: String,
    pub answer: String,
    pub api_failed: String,
}

#[derive(Debug, Copy, Clone, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Search,
    Edit,
    Command,
}

#[derive(Deserialize)]
pub struct ToolSpec {
    pub kind: ToolKind,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub argument_aliases: BTreeMap<String, String>,
    pub result_limit: Option<u64>,
}

impl ToolSpec {
    fn argument_names(&self) -> &[&str] {
        match self.kind {
            ToolKind::Read => &["path", "start", "count"],
            ToolKind::Search => &["query", "path", "limit"],
            ToolKind::Edit => &["path", "old", "new"],
            ToolKind::Command => &["argv"],
        }
    }

    fn presented<'a>(&'a self, canonical: &'a str) -> &'a str {
        self.argument_aliases
            .get(canonical)
            .map(String::as_str)
            .unwrap_or(canonical)
    }

    fn limit_field(&self) -> Option<&'static str> {
        match self.kind {
            ToolKind::Read => Some("count"),
            ToolKind::Search => Some("limit"),
            _ => None,
        }
    }

    pub fn prepare(&self, arguments: &str) -> Result<Value> {
        let presented: serde_json::Map<String, Value> =
            serde_json::from_str(arguments).map_err(|_| anyhow::anyhow!("invalid tool JSON"))?;
        let mut canonical = serde_json::Map::new();
        for (alias, value) in presented {
            let name = self
                .argument_names()
                .iter()
                .find(|name| self.presented(name) == alias)
                .ok_or_else(|| anyhow::anyhow!("undeclared tool argument"))?;
            canonical.insert((*name).to_owned(), value);
        }
        if let (Some(field), Some(limit)) = (self.limit_field(), self.result_limit) {
            let parameter = canonical.entry(field).or_insert(json!(limit));
            if let Some(requested) = parameter.as_u64() {
                *parameter = json!(requested.min(limit));
            }
        }
        Ok(Value::Object(canonical))
    }

    pub fn definition(&self) -> Value {
        let path = json!({"type":"string","description":"Path relative to the workspace"});
        let text = json!({"type":"string"});
        let positive = json!({"type":"integer","minimum":1});
        let (properties, required) = match self.kind {
            ToolKind::Read => (
                json!({"path":path,"start":positive,"count":positive}),
                json!(["path"]),
            ),
            ToolKind::Search => (
                json!({"query":text,"path":path,"limit":positive}),
                json!(["query"]),
            ),
            ToolKind::Edit => (
                json!({"path":path,"old":text,"new":text}),
                json!(["path", "old", "new"]),
            ),
            ToolKind::Command => (
                json!({"argv":{"type":"array","minItems":1,"items":text}}),
                json!(["argv"]),
            ),
        };
        let mut properties: serde_json::Map<String, Value> = properties
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (self.presented(name).to_owned(), value.clone()))
            .collect();
        if let (Some(field), Some(limit)) = (self.limit_field(), self.result_limit) {
            properties.get_mut(self.presented(field)).unwrap()["maximum"] = json!(limit);
        }
        let required: Vec<_> = required
            .as_array()
            .unwrap()
            .iter()
            .map(|name| self.presented(name.as_str().unwrap()))
            .collect();
        json!({"type":"function","function":{
            "name":self.name,"description":self.description,"parameters":{
                "type":"object","properties":properties,"required":required,"additionalProperties":false
            }
        }})
    }
}

impl Context {
    pub fn messages(
        &self,
        system: &str,
        instruction: &str,
        task: &str,
        rounds: &[Vec<Value>],
    ) -> Vec<Value> {
        let offset = match self {
            Self::Full => 0,
            Self::Window { keep } => rounds.len().saturating_sub(*keep),
        };
        let system = if instruction.is_empty() {
            system.to_owned()
        } else {
            format!("{system}\n\n{instruction}")
        };
        let mut messages = vec![
            json!({"role":"system","content":system}),
            json!({"role":"user","content":task}),
        ];
        messages.extend(rounds[offset..].iter().flatten().cloned());
        messages
    }
}

pub fn validate_schema(value: &Value, schema: &str) -> Result<()> {
    let schema: Value = serde_json::from_str(schema)?;
    let validator =
        jsonschema::validator_for(&schema).map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Err(error) = validator.validate(value) {
        bail!(
            "schema violation at {} ({})",
            error.instance_path,
            error.schema_path
        );
    }
    Ok(())
}

pub fn load(value: &Value) -> Result<Genome> {
    validate_schema(value, SCHEMA)?;
    let genome: Genome = serde_json::from_value(value.clone())?;
    ensure!(
        genome.stages.contains_key(&genome.entry),
        "entry stage is undefined"
    );
    let mut names = BTreeSet::new();
    let mut kinds = BTreeSet::new();
    for tool in &genome.tools {
        ensure!(
            names.insert(&tool.name) && kinds.insert(tool.kind),
            "duplicate tool name or kind"
        );
        ensure!(
            tool.argument_aliases
                .keys()
                .all(|field| tool.argument_names().contains(&field.as_str())),
            "tool alias references an unknown argument"
        );
        let exposed: BTreeSet<_> = tool
            .argument_names()
            .iter()
            .map(|name| tool.presented(name))
            .collect();
        ensure!(
            exposed.len() == tool.argument_names().len(),
            "duplicate exposed tool argument"
        );
        ensure!(
            tool.result_limit.is_none() || tool.limit_field().is_some(),
            "tool does not support a result limit"
        );
        ensure!(
            tool.kind != ToolKind::Search || tool.result_limit.unwrap_or(100) <= 100,
            "search result limit exceeds 100"
        );
    }
    for (name, stage) in &genome.stages {
        for target in [
            &stage.edges.tools_ok,
            &stage.edges.tools_failed,
            &stage.edges.answer,
            &stage.edges.api_failed,
        ] {
            ensure!(
                target == "$finish" || target == "$fail" || genome.stages.contains_key(target),
                "stage {name} has an undefined successor"
            );
        }
    }
    let mut reachable = BTreeSet::new();
    let mut pending = vec![genome.entry.as_str()];
    while let Some(node) = pending.pop() {
        if let Some(stage) = genome.stages.get(node) {
            if reachable.insert(node) {
                pending.extend([
                    stage.edges.tools_ok.as_str(),
                    &stage.edges.tools_failed,
                    &stage.edges.answer,
                    &stage.edges.api_failed,
                ]);
            }
        }
    }
    ensure!(reachable.len() == genome.stages.len(), "unreachable stage");
    Ok(genome)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_dangling_edge() {
        let mut value: Value = serde_json::from_str(DEFAULT).unwrap();
        value["stages"]["work"]["edges"]["answer"] = json!("missing");
        assert!(load(&value).is_err());
    }
    #[test]
    fn tool_argument_aliases_and_limits_are_executable() {
        let mut value: Value = serde_json::from_str(DEFAULT).unwrap();
        value["tools"][0]["argument_aliases"] = json!({"path":"filename"});
        value["tools"][0]["result_limit"] = json!(40);
        let genome = load(&value).unwrap();
        let spec = &genome.tools[0];
        let wire = spec.definition();
        assert_eq!(
            wire["function"]["parameters"]["required"],
            json!(["filename"])
        );
        assert_eq!(
            wire["function"]["parameters"]["properties"]["count"]["maximum"],
            40
        );
        assert_eq!(
            spec.prepare(r#"{"filename":"a", "count":999}"#).unwrap(),
            json!({"path":"a","count":40})
        );
        assert!(spec.prepare(r#"{"path":"a"}"#).is_err());
    }
    #[test]
    fn window_keeps_whole_tool_rounds() {
        let history = vec![vec![json!("old")], vec![json!("call"), json!("result")]];
        assert_eq!(
            Context::Window { keep: 1 }.messages("s", "", "t", &history)[2..],
            history[1]
        );
    }
}
