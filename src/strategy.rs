// SPDX-License-Identifier: MPL-2.0
//! Restricted ranking source compiler. Source is parsed, never executed.
use crate::{genome, rank, store};
use anyhow::{ensure, Context, Result};
use clap::Args;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    genome: Option<PathBuf>,
    #[arg(long)]
    stage: Option<String>,
    #[arg(long, default_value_t = 3)]
    keep: usize,
    #[arg(long, default_value_t = 4)]
    recall: usize,
    #[arg(long, default_value_t = 12)]
    requests: u64,
    #[arg(long, default_value_t = 250_000)]
    tokens_per_run: u64,
    #[arg(long, default_value_t = 90)]
    seconds_per_run: u64,
}

struct Parser {
    tokens: Vec<String>,
    position: usize,
}
impl Parser {
    fn token(&self) -> &str {
        self.tokens
            .get(self.position)
            .map(String::as_str)
            .unwrap_or("")
    }
    fn take(&mut self, token: &str) -> bool {
        if self.token() == token {
            self.position += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, token: &str) -> Result<()> {
        ensure!(
            self.take(token),
            "unsupported ranking expression: expected {token}"
        );
        Ok(())
    }
    fn atom(&mut self, depth: usize) -> Result<Value> {
        ensure!(depth <= 32, "ranking expression nesting limit");
        if self.take("(") {
            let node = self.expression(depth + 1)?;
            self.expect(")")?;
            return Ok(node);
        }
        let negative = self.take("-");
        let token = self.token().to_owned();
        ensure!(
            !token.is_empty(),
            "unsupported ranking expression: missing operand"
        );
        self.position += 1;
        if !negative && matches!(token.as_str(), "age" | "successful_tools" | "edited") {
            return Ok(json!({"op":"metric","name":token}));
        }
        let number: i64 = token
            .parse()
            .context("unsupported ranking expression: expected metric or integer")?;
        ensure!((0..=64).contains(&number), "invalid ranking constant");
        Ok(json!({"op":"constant","value":if negative{-number}else{number}}))
    }
    fn product(&mut self, depth: usize) -> Result<Value> {
        let mut node = self.atom(depth)?;
        while self.take("*") {
            node = json!({"op":"mul","left":node,"right":self.atom(depth)?});
        }
        Ok(node)
    }
    fn sum(&mut self, depth: usize) -> Result<Value> {
        let mut node = self.product(depth)?;
        loop {
            let op = if self.take("+") {
                "add"
            } else if self.take("-") {
                "sub"
            } else {
                break;
            };
            node = json!({"op":op,"left":node,"right":self.product(depth)?});
        }
        Ok(node)
    }
    fn expression(&mut self, depth: usize) -> Result<Value> {
        ensure!(depth <= 32, "ranking expression nesting limit");
        let yes = self.sum(depth)?;
        if !self.take("if") {
            return Ok(yes);
        }
        let left = self.sum(depth)?;
        self.expect(">")?;
        let right = self.sum(depth)?;
        self.expect("else")?;
        let no = self.expression(depth + 1)?;
        Ok(json!({"op":"if_greater","left":left,"right":right,"yes":yes,"no":no}))
    }
}

pub fn compile(source: &str) -> Result<Value> {
    ensure!(
        source.len() <= 8192,
        "ranking candidate exceeds source size limit"
    );
    // Tokenize only the documented grammar. Reject quotes, attribute access,
    // indexing, exponentiation, calls, statements, and all other syntax.
    let mut tokens = Vec::new();
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' {
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            let mut text = String::from(c);
            while chars
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                text.push(chars.next().unwrap());
            }
            tokens.push(text);
        } else if "(),:+-*>".contains(c) {
            tokens.push(c.to_string());
        } else {
            anyhow::bail!("unsupported ranking expression: invalid character");
        }
        ensure!(tokens.len() <= 256, "ranking expression token limit");
    }
    let mut parser = Parser {
        tokens,
        position: 0,
    };
    for expected in [
        "def",
        "score",
        "(",
        "age",
        ",",
        "successful_tools",
        ",",
        "edited",
        ")",
        ":",
        "return",
    ] {
        parser.expect(expected)?;
    }
    let value = parser.expression(0)?;
    ensure!(
        parser.token().is_empty(),
        "unsupported ranking expression: trailing content"
    );
    let score: rank::Score = serde_json::from_value(value.clone())?;
    score.validate(0)?;
    Ok(value)
}
fn digest(value: &impl serde::Serialize) -> Result<String> {
    crate::profile_store::digest(&serde_json::to_value(value)?)
}
fn write(path: &std::path::Path, value: &Value) -> Result<()> {
    if path.exists() {
        ensure!(
            store::read::<Value>(path)? == *value,
            "candidate path collision"
        );
        Ok(())
    } else {
        store::export(path, value)
    }
}
pub fn run(args: Options) -> Result<()> {
    ensure!(
        args.keep <= 128
            && (1..=32).contains(&args.recall)
            && (1..=1000).contains(&args.requests)
            && (1..=1_000_000_000).contains(&args.tokens_per_run)
            && (1..=3600).contains(&args.seconds_per_run),
        "invalid strategy limits"
    );
    let source = std::fs::read_to_string(&args.source)?;
    let value = compile(&source)?;
    let score: rank::Score = serde_json::from_value(value.clone())?;
    let mut scores = Vec::new();
    for age in [1, 4, 1000] {
        for successful_tools in [0, 1, 64] {
            for edited in [0, 1] {
                scores.push(score.eval(&rank::Features {
                    age,
                    successful_tools,
                    edited,
                }));
            }
        }
    }
    let base: Value = if let Some(file) = args.genome {
        store::read(&file)?
    } else {
        serde_json::from_str(genome::DEFAULT)?
    };
    genome::load(&base)?;
    let mut candidate = base.clone();
    let stage = args
        .stage
        .unwrap_or_else(|| base["entry"].as_str().unwrap().to_owned());
    ensure!(
        candidate["stages"].get(&stage).is_some(),
        "unknown strategy stage"
    );
    candidate["stages"][stage]["context"] =
        json!({"module":"ranked@1","keep":args.keep,"recall":args.recall,"score":value});
    let name = format!("g_{}", &digest(&candidate)?[..16]);
    candidate["name"] = json!(name);
    genome::load(&candidate)?;
    crate::platform::private_dir(&args.state)?;
    let state = args.state.canonicalize()?;
    let file = state.join(format!("{name}.json"));
    let plan = state.join(format!("{name}-ablation.json"));
    write(&file, &candidate)?;
    write(
        &plan,
        &json!({"levels":[{"requests":args.requests,"tokens_per_run":args.tokens_per_run,"seconds_per_run":args.seconds_per_run}],"genomes":{"ranked":candidate,"control":base}}),
    )?;
    crate::output(
        json!({"genome":file,"ablation_plan":plan,"source_hash":digest(&source)?,"sandbox_test_scores":scores,"status":"challenger","evaluation":"native_static_parser"}),
    )
}
