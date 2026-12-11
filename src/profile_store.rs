// SPDX-License-Identifier: MPL-2.0
//! Compatible with optimizer.common.encode/digest and the existing Profiles directory.
use crate::store;
use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    store: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    List,
    Active,
    Import { file: PathBuf },
    Export { id: String, file: PathBuf },
    Compare { id: String, other: String },
    Rollback { id: String },
}

fn python_number(n: &serde_json::Number) -> String {
    if !n.is_f64() {
        return n.to_string();
    }
    let repr = format!("{:?}", n.as_f64().expect("finite JSON float"));
    if let Some((mantissa, exponent)) = repr.split_once('e') {
        let exponent: i32 = exponent.parse().expect("valid exponent");
        format!(
            "{mantissa}e{}{abs:02}",
            if exponent < 0 { "-" } else { "+" },
            abs = exponent.abs()
        )
    } else {
        repr
    }
}
fn encode(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Number(n) => out.push_str(&python_number(n)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode(item, out)?;
            }
            out.push(']');
        }
        Value::Object(items) => {
            out.push('{');
            let mut entries: Vec<_> = items.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k)?);
                out.push(':');
                encode(v, out)?;
            }
            out.push('}');
        }
        _ => out.push_str(&serde_json::to_string(value)?),
    }
    Ok(())
}
pub fn digest(value: &Value) -> Result<String> {
    let mut canonical = String::new();
    encode(value, &mut canonical)?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}
fn safe_id(id: &str) -> Result<&str> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid Profile ID"
    );
    Ok(id)
}
pub fn verify_hash(value: &Value) -> Result<()> {
    let id = safe_id(value["id"].as_str().context("missing profile identity")?)?;
    let mut content = value.clone();
    content
        .as_object_mut()
        .context("invalid Profile object")?
        .remove("id");
    ensure!(digest(&content)? == id, "Profile content hash differs");
    Ok(())
}
fn lookup(root: &Path, id: &str) -> Result<Value> {
    store::read(&root.join(format!("{}.json", safe_id(id)?)))
}
pub fn run(options: Options) -> Result<()> {
    let root = match options.store {
        Some(p) => p,
        None => store::Store::default_root()?.join("profiles"),
    };
    crate::platform::private_dir(&root)?;
    let root = root.canonicalize()?;
    let lock = crate::platform::private_options(&mut OpenOptions::new())
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".lock"))?;
    lock.lock()?;
    let index = root.join("active.json");
    let mut active: Value = if index.exists() {
        store::read(&index)?
    } else {
        json!({})
    };
    let result = match options.action {
        Action::Active => active,
        Action::List => {
            let mut files = fs::read_dir(&root)?.collect::<std::io::Result<Vec<_>>>()?;
            files.sort_by_key(|e| e.file_name());
            let mut items = Vec::new();
            for file in files {
                let path = file.path();
                if path.extension().is_some_and(|v| v == "json")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| safe_id(s).is_ok())
                {
                    let value: Value = store::read(&path)?;
                    items.push(json!({"id":value["id"],"model":value["model"],"created_at":value["created_at"],"mode":value["mode"],"active":active.as_object().context("invalid active Profile index")?.values().any(|v|v==&value["id"])}));
                }
            }
            json!(items)
        }
        Action::Import { file } => {
            let item: Value = store::read(&file)?;
            crate::profile(&item)?;
            verify_hash(&item)?;
            let id = item["id"].as_str().unwrap();
            let target = root.join(format!("{id}.json"));
            if target.exists() {
                ensure!(
                    store::read::<Value>(&target)? == item,
                    "Profile ID collision"
                );
            } else {
                store::export(&target, &item)?;
            }
            json!({"id":id,"file":target,"status":"challenger"})
        }
        Action::Rollback { id } => {
            let item = lookup(&root, &id)?;
            verify_hash(&item)?;
            active[digest(&json!([item["model"], item["mode"]]))?] = json!(id);
            store::save(&index, &active)?;
            json!({"active":id,"file":root.join(format!("{id}.json"))})
        }
        Action::Export { id, file } => {
            let item = lookup(&root, &id)?;
            verify_hash(&item)?;
            store::export(&file, &item)?;
            json!({"file":file})
        }
        Action::Compare { id, other } => {
            let item = lookup(&root, &id)?;
            let other = lookup(&root, &other)?;
            let fields = |v: &Value| -> Value {
                json!(["model", "genome", "validation", "promotion", "heldout"]
                    .iter()
                    .map(|&k| (k, v[k].clone()))
                    .collect::<std::collections::BTreeMap<_, _>>())
            };
            json!({"same_model":item["model"]==other["model"],"same_suite":item["suite_hash"]==other["suite_hash"],"same_mode":item["mode"]==other["mode"],"left":fields(&item),"right":fields(&other)})
        }
    };
    crate::output(result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn python_canonical_digest() {
        let value = serde_json::from_str(r#"{"values":[1e-7,1e-5,1e-4,1e16,1e15,1.0,-0.0,0.3333333333333333,0.09452865480086614,1.2345678901234567,"中文\n"],"z":true}"#).unwrap();
        assert_eq!(
            super::digest(&value).unwrap(),
            "e7d1f13cc39faa6950fc5a5efd224a153bf83fc9d9ce663543966e2a6566439b"
        );
    }
}
