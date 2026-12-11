// SPDX-License-Identifier: MPL-2.0
//! Native Genome mutations compatible with the original search.edit protocol.
use crate::genome;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const VERIFY:&str="Review the proposed answer and the workspace evidence. Verify it and correct any remaining problem.";
const GUIDANCE: &str =
    "Read the relevant code before editing. Check the behavior after applying the change.";

pub fn edit(base: &Value, axis: &str, choice: &Value) -> Result<Value> {
    genome::load(base)?;
    let mut g = base.clone();
    let entry = g["entry"].as_str().context("missing entry")?.to_owned();
    let mut stage = g["stages"][&entry].clone();
    let object = |value: &Value| -> bool {
        value
            .as_bool()
            .unwrap_or_else(|| value.as_u64().is_some_and(|x| x > 0))
    };
    match axis {
        "context" => {
            let c = choice
                .as_array()
                .context("context choice must be an array")?;
            ensure!(c.len() == 2, "context requires two values");
            stage["context"] = json!({"module":c[0]});
            if !c[1].is_null() {
                stage["context"]["keep"] = c[1].clone();
            }
        }
        "dispatch" => stage[axis] = choice.clone(),
        "temperature" => g[axis] = choice.clone(),
        "recovery" => {
            if choice == "stop" {
                stage["edges"]["tools_failed"] = json!("$fail");
            } else if stage["edges"]["api_failed"]
                .as_str()
                .is_some_and(|target| g["stages"].get(target).is_some())
            {
                stage["edges"]["tools_failed"] = stage["edges"]["api_failed"].clone();
            }
        }
        "guidance" => stage["instruction"] = json!(if object(choice) { GUIDANCE } else { "" }),
        "verify" => {
            if object(choice)
                && stage["edges"]["answer"] == "$finish"
                && g["stages"].get("verify").is_none()
                && g["stages"].as_object().unwrap().len() < 32
            {
                stage["edges"]["answer"] = json!("verify");
                g["stages"]["verify"] = json!({"context":{"module":"window@1","keep":4},"dispatch":stage["dispatch"],"instruction":VERIFY,"edges":{"tools_ok":"verify","tools_failed":"verify","answer":"$finish","api_failed":"$fail"}});
            } else if !object(choice)
                && stage["edges"]["answer"] == "verify"
                && g["stages"]["verify"]["instruction"] == VERIFY
            {
                stage["edges"]["answer"] = json!("$finish");
                if stage["low_budget"]["target"] == "verify" {
                    stage.as_object_mut().unwrap().remove("low_budget");
                }
            }
        }
        "loop_guard" => {
            if object(choice) {
                stage[axis] = json!({"module":"consecutive_calls@1","threshold":choice});
            } else {
                let s = stage.as_object_mut().unwrap();
                s.remove(axis);
                s.remove("on_repeat");
            }
        }
        "tool_order" => {
            let order = ["read", "search", "edit", "command"];
            g["tools"].as_array_mut().unwrap().sort_by_key(|tool| {
                let pos = order.iter().position(|k| tool["kind"] == *k).unwrap_or(4);
                if choice == "reverse" {
                    4 - pos
                } else {
                    pos
                }
            });
        }
        "tool_limit" => {
            for tool in g["tools"].as_array_mut().unwrap() {
                if matches!(tool["kind"].as_str(), Some("read" | "search")) {
                    if object(choice) {
                        tool["result_limit"] = choice.clone();
                    } else {
                        tool.as_object_mut().unwrap().remove("result_limit");
                    }
                }
            }
        }
        "output_budget" => {
            let cap = choice.as_u64().context("invalid output cap")?;
            g["max_output_tokens"] = choice.clone();
            for node in g["stages"].as_object_mut().unwrap().values_mut() {
                if node["max_output_tokens"].as_u64().unwrap_or(0) > cap {
                    node["max_output_tokens"] = choice.clone();
                }
            }
            if stage["max_output_tokens"].as_u64().unwrap_or(0) > cap {
                stage["max_output_tokens"] = choice.clone();
            }
        }
        "evidence" => {
            stage["context"] = if object(choice) {
                json!({"module":"evidence@1","keep":3,"evidence":choice})
            } else {
                json!({"module":"full@1"})
            }
        }
        "first_tools" => {
            let kinds: Vec<_> = g["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| matches!(tool["kind"].as_str(), Some("read" | "search")))
                .map(|tool| tool["kind"].clone())
                .collect();
            if object(choice) && !kinds.is_empty() {
                stage["first_expose"] = json!(kinds);
            } else {
                stage.as_object_mut().unwrap().remove("first_expose");
            }
        }
        "instruction_position" => {
            if stage["instruction"].as_str().is_some_and(|s| !s.is_empty()) {
                stage[axis] = choice.clone();
            }
        }
        "repeat_recovery" => {
            let target = stage["edges"]["api_failed"].clone();
            if object(choice)
                && target
                    .as_str()
                    .is_some_and(|s| s != entry && g["stages"].get(s).is_some())
            {
                stage["loop_guard"] = json!({"module":"consecutive_calls@1","threshold":2});
                stage["on_repeat"] = target;
            } else {
                stage.as_object_mut().unwrap().remove("on_repeat");
            }
        }
        "low_budget" => {
            if object(choice)
                && g["stages"].get("verify").is_some()
                && stage["edges"]["answer"] == "verify"
            {
                stage[axis] = json!({"requests_left":choice,"target":"verify"});
            } else if !object(choice) {
                stage.as_object_mut().unwrap().remove(axis);
            }
        }
        _ => anyhow::bail!("unknown mutation axis"),
    }
    g["stages"][&entry] = stage;
    let mut pending = vec![entry];
    let mut reachable = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if let Some(node) = g["stages"].get(&name) {
            if reachable.insert(name) {
                pending.extend(
                    node["edges"]
                        .as_object()
                        .unwrap()
                        .values()
                        .filter_map(|x| x.as_str().map(str::to_owned)),
                );
                for target in [&node["on_repeat"], &node["low_budget"]["target"]] {
                    if let Some(t) = target.as_str() {
                        pending.push(t.to_owned());
                    }
                }
            }
        }
    }
    g["stages"]
        .as_object_mut()
        .unwrap()
        .retain(|name, _| reachable.contains(name));
    genome::load(&g)?;
    Ok(g)
}

// Failure signals are derived from the existing runtime metrics, never from
// model-supplied scores. Choices stay within the established Genome schema.
pub fn prioritized(
    failures: &BTreeMap<String, u64>,
    generation: usize,
) -> Vec<(&'static str, Value)> {
    let mut options = vec![
        ("verify", json!(true), "finished_without_acceptance"),
        ("repeat_recovery", json!(true), "repeated_batch"),
        ("loop_guard", json!(4), "repeated_batch"),
        ("evidence", json!(4), "pruned_context_before_failure"),
        ("first_tools", json!(true), "edit_failed"),
        ("context", json!(["window@1", 6]), "resource_exhausted"),
        ("guidance", json!(true), "no_workspace_progress"),
        ("dispatch", json!("read_parallel@1"), "multi_tool_responses"),
        ("temperature", json!(0.0), ""),
        ("output_budget", json!(512), ""),
        ("instruction_position", json!("task"), ""),
        ("temperature", json!(0.3), ""),
        ("context", json!(["full@1", null]), ""),
        ("loop_guard", json!(2), ""),
    ];
    let size = options.len();
    options.rotate_left((generation * 3) % size);
    options.sort_by_key(|(_, _, signal)| {
        std::cmp::Reverse(failures.get(*signal).copied().unwrap_or(0))
    });
    options.into_iter().map(|(a, v, _)| (a, v)).collect()
}
