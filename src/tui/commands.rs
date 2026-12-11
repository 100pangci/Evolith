// SPDX-License-Identifier: MPL-2.0
use anyhow::{ensure, Context, Result};

pub const COMMANDS: &[(&str, &str)] = &[
    ("help", "Commands and shortcuts"),
    ("new", "New session with the selected model"),
    ("sessions", "Browse and resume sessions"),
    ("model", "Select a model"),
    ("models", "Browse model configurations"),
    ("model-add", "Add a provider and model"),
    ("model-edit", "Edit connection configuration"),
    ("model-test", "Test a real model connection"),
    ("archive", "Archive selected model"),
    ("default-model", "Use selected model for new sessions"),
    ("genome", "Browse active Genome"),
    ("genome-edit", "Edit and validate Genome JSON"),
    ("genome-set", "Set a Genome JSON pointer"),
    ("genome-default", "Restore default Genome as a checkpoint"),
    ("checkpoints", "Browse checkpoint history"),
    ("checkpoint", "Create an immutable checkpoint"),
    ("rollback", "Activate a historical checkpoint"),
    ("golden", "Mark a reviewed stable checkpoint"),
    ("strategy", "Name a reviewed task-specific checkpoint"),
    (
        "profile-import",
        "Verify and save a community Profile candidate",
    ),
    ("lock", "Lock configuration against automated activation"),
    ("unlock", "Unlock automated activation"),
    ("label", "Annotate a checkpoint"),
    ("compare", "Compare two checkpoint revisions"),
    ("train", "Open training dashboard"),
    (
        "validate-benefit",
        "Validate the selected model: /validate-benefit USD [quick|standard|deep] [suite]",
    ),
    (
        "benefit-results",
        "Show the latest native validation report",
    ),
    ("training-setup", "Configure and start optimizer"),
    ("pause", "Pause after in-flight trials"),
    ("resume", "Resume admission or restart saved training"),
    ("stop", "Stop training at the next trial boundary"),
    (
        "candidate",
        "Save winning Profile as a candidate checkpoint",
    ),
    ("benchmark", "Open benchmark results"),
    ("benchmark-setup", "Configure and run a benchmark"),
    (
        "frontier-setup",
        "Compare Genomes at different resource levels",
    ),
    ("probe", "Open model measurements"),
    (
        "fingerprint",
        "Inspect stored evidence for the selected model",
    ),
    ("probe-setup", "Configure and run model probes"),
    ("experiment", "Open an experiment"),
    ("trace", "Inspect an execution trace"),
    ("replay", "Replay a recorded execution"),
    ("trace-compare", "Compare trace outcomes"),
    ("trace-export", "Export a JSONL trace"),
    ("chart", "Choose rates, progress or quality–Token tradeoff"),
    ("suite", "Browse visible benchmark task descriptions"),
    (
        "experiment-compare",
        "Compare two measured experiment results",
    ),
    (
        "project-checkpoint",
        "Preview or restore a tracked-file checkpoint",
    ),
    (
        "rerun",
        "Start a new run from a trace and matching worktree",
    ),
    ("diff", "View staged and working-tree Git diffs"),
    ("status", "View Git status and branch"),
    ("files", "Search files"),
    ("open", "Preview a workspace file"),
    ("settings", "Settings and effective configuration"),
    ("settings-edit", "Edit application settings"),
    ("theme", "Set theme: terminal, dark, light"),
    ("find", "Filter the current page"),
    ("history", "Show an older page of conversation history"),
    ("search", "Search conversation content"),
    ("rename", "Rename current session"),
    ("branch", "Branch current session"),
    ("delete", "Delete current session after confirmation"),
    ("export", "Export the current view or session"),
    ("profile-export", "Export the selected experiment Profile"),
    ("genome-import", "Import Genome JSON as a candidate"),
    (
        "checkpoint-import",
        "Import an exported checkpoint as a candidate",
    ),
    ("checkpoint-export", "Export a checkpoint"),
    ("copy", "Copy selected text through the terminal clipboard"),
    ("model-delete", "Remove an archived model from the catalog"),
    ("exit", "Exit Evolith"),
];

pub fn parse(input: &str) -> Result<Option<(&str, &str)>> {
    if input.starts_with("//") || !input.starts_with('/') {
        return Ok(None);
    }
    let input = &input[1..];
    let (name, args) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let name = COMMANDS
        .iter()
        .find(|(command, _)| *command == name)
        .map(|(command, _)| *command)
        .context("unknown command · use /help")?;
    Ok(Some((name, args.trim())))
}

pub fn matches(query: &str, name: &str) -> bool {
    let mut letters = name.chars().flat_map(char::to_lowercase);
    query
        .chars()
        .flat_map(char::to_lowercase)
        .all(|wanted| letters.any(|letter| letter == wanted))
}

pub fn arg(value: &str) -> Result<&str> {
    ensure!(!value.is_empty(), "argument is required");
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slash_has_an_explicit_user_input_boundary() {
        assert!(parse("Analyze /lock").unwrap().is_none());
        assert!(parse("//lock").unwrap().is_none());
        assert_eq!(parse("/lock").unwrap(), Some(("lock", "")));
        assert!(parse("/usr/bin/sh").is_err());
    }
}
