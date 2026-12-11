// SPDX-License-Identifier: MPL-2.0

use anyhow::{ensure, Result};
use serde::Deserialize;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Age,
    SuccessfulTools,
    Edited,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Score {
    Constant {
        value: i64,
    },
    Metric {
        name: Metric,
    },
    Add {
        left: Box<Score>,
        right: Box<Score>,
    },
    Sub {
        left: Box<Score>,
        right: Box<Score>,
    },
    Mul {
        left: Box<Score>,
        right: Box<Score>,
    },
    IfGreater {
        left: Box<Score>,
        right: Box<Score>,
        yes: Box<Score>,
        no: Box<Score>,
    },
}

pub struct Features {
    pub age: i64,
    pub successful_tools: i64,
    pub edited: i64,
}

impl Score {
    pub fn validate(&self, depth: usize) -> Result<()> {
        ensure!(depth <= 6, "context ranking expression is too deep");
        match self {
            Self::Constant { value } => {
                ensure!((-64..=64).contains(value), "invalid ranking constant")
            }
            Self::Metric { .. } => (),
            Self::Add { left, right } | Self::Sub { left, right } | Self::Mul { left, right } => {
                left.validate(depth + 1)?;
                right.validate(depth + 1)?;
            }
            Self::IfGreater {
                left,
                right,
                yes,
                no,
            } => {
                for score in [left, right, yes, no] {
                    score.validate(depth + 1)?;
                }
            }
        }
        Ok(())
    }

    pub fn eval(&self, data: &Features) -> i64 {
        match self {
            Self::Constant { value } => *value,
            Self::Metric { name } => match name {
                Metric::Age => data.age,
                Metric::SuccessfulTools => data.successful_tools,
                Metric::Edited => data.edited,
            },
            Self::Add { left, right } => left.eval(data).saturating_add(right.eval(data)),
            Self::Sub { left, right } => left.eval(data).saturating_sub(right.eval(data)),
            Self::Mul { left, right } => left.eval(data).saturating_mul(right.eval(data)),
            Self::IfGreater {
                left,
                right,
                yes,
                no,
            } => {
                if left.eval(data) > right.eval(data) {
                    yes.eval(data)
                } else {
                    no.eval(data)
                }
            }
        }
    }
}
