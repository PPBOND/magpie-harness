//! Cache only the public model descriptors, scoped to the gateway and caller.
use crate::{DEFAULT_MODEL, EFFORTS, Store, wire::Gateway};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub struct Model {
    pub id: String,
    pub name: String,
    pub levels: Vec<String>,
    pub window: Option<u64>,
    pub limit: Option<u64>,
}
impl Model {
    pub fn effort<'a>(&'a self, wanted: &'a str) -> &'a str {
        if self.levels.iter().any(|v| v == wanted) {
            wanted
        } else {
            self.levels.first().map_or(wanted, String::as_str)
        }
    }
}

fn label(id: &str, name: &str) -> String {
    if let Some(model) = id.strip_prefix("claude/claude-") {
        let mut parts = model.rsplitn(3, '-');
        if let (Some(minor), Some(major), Some(family)) = (parts.next(), parts.next(), parts.next())
            && [minor, major]
                .iter()
                .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        {
            return format!("claude/{family} {major}.{minor}");
        }
    }
    name.into()
}

fn parse(data: &Value) -> Vec<Model> {
    let list = data["data"]
        .as_array()
        .or_else(|| data["models"].as_array());
    let mut seen = std::collections::HashSet::new();
    list.into_iter()
        .flatten()
        .filter_map(|v| {
            let valid =
                |s: &&str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
            let id = v["id"].as_str().map(str::trim).filter(valid)?;
            if !seen.insert(id) {
                return None;
            }
            let name = v["display_name"]
                .as_str()
                .or_else(|| v["name"].as_str())
                .filter(valid)
                .unwrap_or(id);
            let values = v["reasoning_levels"]
                .as_array()
                .or_else(|| v["supported_reasoning_levels"].as_array());
            let levels = EFFORTS
                .into_iter()
                .filter(|level| {
                    values.map_or_else(
                        || id.contains("opus-5-6"),
                        |all| {
                            all.iter().any(|e| {
                                e.as_str().or_else(|| e["effort"].as_str()) == Some(*level)
                            })
                        },
                    )
                })
                .map(String::from)
                .collect();
            Some(Model {
                id: id.into(),
                name: label(id, name),
                levels,
                window: v["context_window"]
                    .as_u64()
                    .or_else(|| v["context_length"].as_u64())
                    .filter(|n| *n >= 16384),
                limit: v["max_output_tokens"]
                    .as_u64()
                    .filter(|n| (1..=1_000_000).contains(n)),
            })
        })
        .take(1000)
        .collect()
}

async fn get(gw: &Gateway, path: &str) -> Result<Value> {
    ensure!(!gw.key.is_empty(), "Missing gateway key");
    let mut res = gw
        .http
        .get(format!("{}{}", gw.endpoint, path))
        .bearer_auth(&gw.key)
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    crate::wire::observe_upload(&gw.zstd, res.status(), res.headers());
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 4 * 1024 * 1024,
            "Model catalogue too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub async fn quota(gw: &Gateway) -> Result<Value> {
    let doc = get(gw, "/v1/magpie/quotas")
        .await
        .map_err(|_| anyhow::anyhow!("Quota unavailable"))?;
    let mut limits = vec![];
    for account in doc["data"].as_array().into_iter().flatten().take(32) {
        let provider = account["provider"].as_str().unwrap_or("Magpie");
        for window in account["windows"].as_array().into_iter().flatten().take(32) {
            let Some(name) = window["name"].as_str() else {
                continue;
            };
            let Some(used) = window["used"]
                .as_f64()
                .or_else(|| window["remaining"].as_f64().map(|r| 100. - r))
            else {
                continue;
            };
            if name.len() > 96
                || provider.len() > 48
                || name.contains(char::is_control)
                || provider.contains(char::is_control)
            {
                continue;
            }
            let short = name.replace("5 hours", "5h").replace("7 days", "7d");
            limits.push(json!({"label":format!("{provider} · {short}"),"usedPercent":used.clamp(0.,100.),"resetsAt":window["resetsAt"].as_str()}));
        }
    }
    Ok(Value::Array(limits))
}

async fn fetch(gw: &Gateway) -> Result<Vec<Model>> {
    let entries = parse(&get(gw, "/v1/models").await?);
    ensure!(!entries.is_empty(), "No models returned");
    Ok(entries)
}

pub async fn load(gw: &Gateway, db: &Store) -> Result<Vec<Model>> {
    if let Ok(ids) = std::env::var("MAGPIE_MODELS") {
        let entries =
            parse(&json!({"data":ids.split(',').map(|id|json!({"id":id})).collect::<Vec<_>>()}));
        ensure!(!entries.is_empty(), "Empty model list");
        return Ok(entries);
    }
    db.db.execute(
        "CREATE TABLE IF NOT EXISTS model_cache(scope BLOB PRIMARY KEY,stamp INTEGER,body TEXT)",
        [],
    )?;
    let digest = Sha256::new()
        .chain_update(gw.endpoint.as_bytes())
        .chain_update([0])
        .chain_update(gw.key.as_bytes())
        .finalize();
    let saved = db
        .db
        .query_row(
            "SELECT unixepoch()-stamp,body FROM model_cache WHERE scope=?",
            [&digest[..]],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let (age, body) = saved.unwrap_or((-1, String::new()));
    let cached = serde_json::from_str(&body)
        .ok()
        .map(|v| parse(&v))
        .unwrap_or_default();
    if (0..900).contains(&age) && !cached.is_empty() {
        return Ok(cached);
    }
    if !gw.key.is_empty()
        && let Ok(entries) = fetch(gw).await
    {
        let body = json!({"data":entries.iter().map(|m|json!({"id":m.id,"name":m.name,"reasoning_levels":m.levels,"max_output_tokens":m.limit,"context_window":m.window})).collect::<Vec<_>>()});
        db.db.execute(
            "INSERT OR REPLACE INTO model_cache VALUES(?1,unixepoch(),?2)",
            params![&digest[..], body.to_string()],
        )?;
        return Ok(entries);
    }
    if !cached.is_empty() {
        return Ok(cached);
    }
    eprintln!("Gateway model list unavailable. Using the compatibility default.");
    let model = parse(&json!({"data":[{"id":DEFAULT_MODEL,"name":"Claude Opus 5.6"}]}))
        .pop()
        .context("Invalid default")?;
    Ok(vec![model])
}
