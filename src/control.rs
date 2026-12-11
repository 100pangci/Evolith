// SPDX-License-Identifier: MPL-2.0
use crate::genome::ToolKind;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{broadcast, mpsc, oneshot};

pub type Notices = broadcast::Sender<Value>;

#[derive(Debug)]
pub struct Approval {
    pub name: String,
    pub arguments: Value,
    pub response: oneshot::Sender<Decision>,
}

#[derive(Clone, Copy, Debug)]
pub enum Decision {
    Deny,
    Once,
    Session,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rule {
    Edit { path: String, allow: bool },
    Command { argv: Vec<String>, allow: bool },
}

impl Rule {
    fn decision(&self, kind: ToolKind, args: &Value) -> Option<bool> {
        match (self, kind) {
            (Self::Edit { path, allow }, ToolKind::Edit)
                if args["path"].as_str() == Some(path.as_str()) =>
            {
                Some(*allow)
            }
            (Self::Command { argv, allow }, ToolKind::Command) if args["argv"] == json!(argv) => {
                Some(*allow)
            }
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Edit { path, .. } => ensure!(
                !path.is_empty()
                    && path.len() <= 4096
                    && std::path::Path::new(path)
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_))),
                "edit rule requires a relative path"
            ),
            Self::Command { argv, .. } => ensure!(
                !argv.is_empty() && argv.len() <= 128 && argv.iter().all(|arg| arg.len() <= 8192),
                "invalid command rule"
            ),
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Gate {
    pub requests: mpsc::Sender<Approval>,
    pub notices: Notices,
    pub reads: bool,
    pub rules: Vec<Rule>,
    pub cancel_request: broadcast::Sender<()>,
    grants: Arc<Mutex<BTreeSet<String>>>,
}

impl Gate {
    pub fn new(requests: mpsc::Sender<Approval>, notices: Notices, reads: bool) -> Self {
        Self {
            requests,
            notices,
            reads,
            grants: Arc::default(),
            rules: Vec::new(),
            cancel_request: broadcast::channel(2).0,
        }
    }

    pub fn fork(&self) -> Self {
        Self {
            grants: Arc::default(),
            ..self.clone()
        }
    }

    pub fn reset(&self) {
        self.grants.lock().expect("approval lock").clear();
    }

    pub async fn check(
        &self,
        kind: ToolKind,
        name: &str,
        args: &Value,
        deadline: Instant,
    ) -> Result<()> {
        if matches!(kind, ToolKind::Read | ToolKind::Search) {
            ensure!(self.reads, "session read policy denied access");
            return Ok(());
        }
        let mut allowed = false;
        for rule in &self.rules {
            if let Some(allow) = rule.decision(kind, args) {
                ensure!(allow, "user permission rule denied tool execution");
                allowed = true;
            }
        }
        if allowed {
            return Ok(());
        }
        let scope = match kind {
            ToolKind::Edit => format!("edit:{}", args["path"]),
            ToolKind::Command => format!("command:{}", args["argv"]),
            _ => unreachable!(),
        };
        if self.grants.lock().expect("approval lock").contains(&scope) {
            return Ok(());
        }
        let (response, answer) = oneshot::channel();
        let limit = tokio::time::Instant::from_std(deadline);
        let mut shown = args.clone();
        crate::trace::Redactor::new()?.scrub(&mut shown);
        let _ = self
            .notices
            .send(json!({"event":"tool_state","data":{"name":name,"state":"awaiting_approval"}}));
        tokio::time::timeout_at(
            limit,
            self.requests.send(Approval {
                name: name.into(),
                arguments: shown,
                response,
            }),
        )
        .await
        .context("approval deadline elapsed")?
        .map_err(|_| anyhow::anyhow!("approval receiver closed"))?;
        match tokio::time::timeout_at(limit, answer)
            .await
            .context("approval deadline elapsed")?
            .context("approval was cancelled")?
        {
            Decision::Deny => anyhow::bail!("user denied tool execution"),
            Decision::Once => {}
            Decision::Session => {
                self.grants.lock().expect("approval lock").insert(scope);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_trusted_decision_unblocks_write_and_scope_is_exact() {
        let (sender, mut requests) = mpsc::channel(4);
        let gate = Gate::new(sender, broadcast::channel(8).0, true);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        let arguments = json!({"path":"alpha.txt","new":"approve"});
        let await_scope = tokio::spawn({
            let gate = gate.clone();
            let arguments = arguments.clone();
            async move {
                gate.check(ToolKind::Edit, "edit", &arguments, deadline)
                    .await
            }
        });
        let approval = requests.recv().await.unwrap();
        assert!(!await_scope.is_finished());
        approval.response.send(Decision::Session).unwrap();
        assert!(await_scope.await.unwrap().is_ok());
        assert!(gate
            .check(ToolKind::Edit, "edit", &arguments, deadline)
            .await
            .is_ok());
        let different = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.check(
                    ToolKind::Edit,
                    "edit",
                    &json!({"path":"beta.txt"}),
                    deadline,
                )
                .await
            }
        });
        requests
            .recv()
            .await
            .unwrap()
            .response
            .send(Decision::Deny)
            .unwrap();
        assert!(different.await.unwrap().is_err());
    }
}
