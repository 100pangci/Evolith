// SPDX-License-Identifier: MPL-2.0
use crate::{model, store};
use anyhow::{ensure, Context, Result};
use clap::Args;
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::time::Duration;

#[derive(Args)]
pub struct Options {
    /// A custom OpenAI-compatible endpoint (otherwise choose a provider).
    #[arg(long)]
    endpoint: Option<String>,
    /// Read the API key from this environment variable instead of storing it.
    #[arg(long)]
    key_env: Option<String>,
}

fn ask(label: &str, default: Option<&str>) -> Result<String> {
    print!(
        "{label}{}: ",
        default.map(|d| format!(" [{d}]")).unwrap_or_default()
    );
    io::stdout().flush()?;
    let mut input = String::new();
    ensure!(io::stdin().read_line(&mut input)? > 0, "setup cancelled");
    let value = input.trim();
    Ok(if value.is_empty() {
        default.unwrap_or_default().into()
    } else {
        value.into()
    })
}

pub fn credential_name(model: &model::Model) -> String {
    let identity = format!(
        "{}\0{}\0{}",
        model.provider,
        model.base_url.trim_end_matches('/'),
        model.id
    );
    format!(
        "EVOLITH_{}_KEY",
        format!("{:x}", Sha256::digest(identity)).to_ascii_uppercase()
    )
}
pub fn lookup(config: &store::Config) -> Option<String> {
    let scope = credential_name(&config.model);
    if !config.credential_env.starts_with(&scope) || !config.credential_env.ends_with("_KEY") {
        return None;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    return keyring::Entry::new("Evolith", &config.credential_env)
        .ok()?
        .get_password()
        .ok();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    None
}

async fn models(base: &str, key: &str) -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let response = client
        .get(format!("{}/models", base.trim_end_matches('/')))
        .bearer_auth(key)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("model list transport failed"))?;
    ensure!(
        response.status().is_success(),
        "model list HTTP {}",
        response.status()
    );
    let mut stream = response.bytes_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        data.extend_from_slice(&chunk.map_err(|_| anyhow::anyhow!("model list disconnected"))?);
        ensure!(data.len() <= 2 * 1024 * 1024, "model list too large");
    }
    let value: Value = serde_json::from_slice(&data)?;
    let mut names: Vec<_> = value["data"]
        .as_array()
        .context("invalid model list")?
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}
fn price(label: &str) -> Result<u64> {
    let dollars: f64 = ask(label, None)?.parse()?;
    ensure!(
        dollars.is_finite() && (0.0..=1_000_000.0).contains(&dollars),
        "invalid price"
    );
    Ok((dollars * 1_000_000.0).ceil() as u64)
}

pub async fn run(options: Options) -> Result<()> {
    let (provider, base) = if let Some(url) = options.endpoint {
        ("custom".to_owned(), url)
    } else {
        println!("1. DeepSeek\n2. OpenAI\n3. OpenAI-compatible provider");
        match ask("Provider", Some("1"))?.as_str() {
            "1" => ("deepseek".into(), "https://api.deepseek.com/v1".into()),
            "2" => ("openai".into(), "https://api.openai.com/v1".into()),
            "3" => (
                ask("Provider name", Some("custom"))?,
                ask("Base URL including API version", None)?,
            ),
            _ => anyhow::bail!("unknown provider"),
        }
    };
    let mut model = model::Model {
        id: "pending".into(),
        provider,
        base_url: base,
        checkpoint: None,
        reasoning_effort: None,
        context_limit: 32768,
        pricing: None,
        parallel_tool_calls: None,
        include_stream_usage: Some(true),
        echo_reasoning: None,
        output_token_field: None,
    };
    model.validate()?; // reject unsafe or credential-bearing URLs before sending key
    let key = match &options.key_env {
        Some(name) => std::env::var(name).context("credential environment variable is missing")?,
        None => rpassword::prompt_password("API key (hidden): ")?,
    };
    ensure!(!key.is_empty(), "empty API key");
    let list = models(&model.base_url, &key).await;
    if let Ok(names) = &list {
        for (i, name) in names.iter().take(100).enumerate() {
            println!("{}. {name}", i + 1);
        }
    } else {
        println!("Model list unavailable; supply model ID directly.");
    }
    let choice = ask("Model ID or number", None)?;
    model.id = list
        .ok()
        .and_then(|names| {
            choice
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .filter(|i| *i < 100)
                .and_then(|i| names.get(i).cloned())
        })
        .unwrap_or(choice);
    model.context_limit = ask("Context limit in tokens", Some("32768"))?.parse()?;
    if ask(
        "Configure API pricing for budgeted experiments? (y/n)",
        Some("y"),
    )? == "y"
    {
        let input = price("Input USD per million tokens")?;
        let output = price("Output USD per million tokens")?;
        let cached = ask(
            "Cached input USD per million tokens (blank = same as input)",
            None,
        )?;
        let cached = if cached.is_empty() {
            None
        } else {
            let p: f64 = cached.parse()?;
            ensure!(
                p.is_finite() && p >= 0.0 && p <= input as f64 / 1e6,
                "invalid cached price"
            );
            Some((p * 1e6).ceil() as u64)
        };
        model.pricing = Some(model::Pricing {
            input_micro_usd_per_million: input,
            output_micro_usd_per_million: output,
            cached_input_micro_usd_per_million: cached,
        });
    }
    model.validate()?;
    let alias = ask("Local model alias", Some(&model.id))?;
    let mut config = store::Config::from_model(model)?;
    config.credential_env = options.key_env.clone().unwrap_or_else(|| {
        format!(
            "{}_{}_KEY",
            credential_name(&config.model),
            format!("{:x}", Sha256::digest(store::id()))[..12].to_ascii_uppercase()
        )
    });
    config.validate()?;
    ensure!(
        key.len() < 8 || (!serde_json::to_string(&config)?.contains(&key) && !alias.contains(&key)),
        "provider returned credential material as configuration"
    );
    ensure!(
        ask(
            "Verify with one small streaming API request (may be billed)? (y/n)",
            Some("y")
        )? == "y",
        "setup cancelled before verification"
    );
    let adapter = model::Adapter::new(&config.model, Some(key.clone()))?;
    let request = model::request(
        &config.model,
        vec![json!({"role":"user","content":"Reply with OK."})],
        &[],
        0.1,
        32,
    );
    let reply = adapter
        .complete(&request, Duration::from_secs(30), None)
        .await?;
    println!(
        "Connection verified; server model: {}",
        reply
            .server_model
            .as_deref()
            .filter(|id| key.len() < 8 || !id.contains(&key))
            .unwrap_or("not reported")
    );
    if options.key_env.is_none() {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        keyring::Entry::new("Evolith", &config.credential_env)?
            .set_password(&key)
            .context("credential store unavailable; retry with --key-env")?;
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        anyhow::bail!("system credential store unavailable; use --key-env");
    }
    let store = store::Store::open(&store::Store::default_root()?)?;
    store.create_model(&alias, config)?;
    println!("Model added: {alias}. Run evolith to start.");
    Ok(())
}
