//! Tenant KV namespaces over `cello kv`.
//!
//! The CLI is the only transport to the namespace cell: list/get/put/delete
//! carry the namespace id from the deployed `kv_namespaces` entry, the fleet
//! credentials from the addressed target's scope, and the cell validates every
//! key, value and expiry bound itself. A missing key reads as `key not found`
//! so the service maps it to 404 without leaking the cell's wording.

use std::time::Duration;

use anyhow::Context;
use serde_json::Value;

use crate::config::Config;
use crate::host::exec;
use crate::host::s3;
use crate::host::storage::TargetStore;

/// Maximum KV key length accepted by Cello (bytes).
pub const MAX_KEY_BYTES: usize = 512;
/// Largest page `cello kv list` serves.
pub const MAX_LIST_LIMIT: usize = 1000;

/// One `cello kv` subprocess's deadline: finding the fleet and calling the
/// namespace cell, bounded like the other operator commands.
const CELLO_KV_TIMEOUT: Duration = Duration::from_secs(30);

/// One listed key with its optional Wrangler-shaped fields.
#[derive(Debug, Clone, PartialEq)]
pub struct KvKey {
    pub name: String,
    pub expiration: Option<i64>,
    pub metadata: Option<Value>,
}

/// One namespace listing page plus the continuation cursor when more keys
/// remain.
#[derive(Debug, Clone)]
pub struct KvPage {
    pub keys: Vec<KvKey>,
    pub next_cursor: Option<String>,
}

async fn run_kv(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    verb: &str,
    rest: Vec<String>,
) -> anyhow::Result<exec::CmdOutput> {
    let env_owned = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let mut args = vec!["kv".to_string(), verb.to_string()];
    args.extend(rest);
    args.push("--bucket".into());
    args.push(store.bucket().into());
    args.push("--endpoint".into());
    args.push(cfg.s3_endpoint.clone());
    args.push("--region".into());
    args.push(cfg.aws_region.clone());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    exec::run_cmd_output_stdin(
        &cfg.cello_bin,
        &refs,
        Some(&[]),
        None,
        &env,
        CELLO_KV_TIMEOUT,
    )
    .await
    .with_context(|| format!("spawn cello kv {verb}"))
}

fn failure(verb: &str, output: &exec::CmdOutput) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = format!("{stderr}\n{stdout}");
    if text.contains("no key") || text.contains("not found") || text.contains("not_found") {
        return anyhow::anyhow!("key not found");
    }
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no message");
    let line: String = line.chars().take(240).collect();
    anyhow::anyhow!("cello kv {verb} failed: {line}")
}

/// List one bounded page of keys under `prefix`, resuming after `cursor`.
/// The Cello CLI reports the continuation as the last key name, so the page
/// requests `limit + 1` rows to know whether a next page exists.
pub async fn kv_list(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    namespace_id: &str,
    prefix: &str,
    cursor: &str,
    limit: usize,
) -> anyhow::Result<KvPage> {
    // Leave room for the look-ahead row: a full page at the Cello ceiling
    // must still answer a cursor instead of silently stopping.
    let want = limit.clamp(1, MAX_LIST_LIMIT - 1);
    let fetch = want + 1;
    let mut rest = vec![namespace_id.to_string(), "--json".to_string()];
    if !prefix.is_empty() {
        rest.push("--prefix".into());
        rest.push(prefix.to_string());
    }
    if !cursor.is_empty() {
        rest.push("--after".into());
        rest.push(cursor.to_string());
    }
    rest.push("--limit".into());
    rest.push(fetch.to_string());
    let output = run_kv(cfg, pool, store, "list", rest).await?;
    if !output.status.success() {
        return Err(failure("list", &output));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut keys = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value: Value = serde_json::from_str(line).context("parse cello kv list --json")?;
        let Some(name) = value
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let expiration = value.get("expiration").and_then(Value::as_i64);
        let metadata = value
            .get("metadata")
            .filter(|metadata| !metadata.is_null())
            .cloned();
        keys.push(KvKey {
            name: name.to_string(),
            expiration,
            metadata,
        });
    }
    let next_cursor = if keys.len() > want {
        let next = keys[want - 1].name.clone();
        keys.truncate(want);
        Some(next)
    } else {
        None
    };
    Ok(KvPage { keys, next_cursor })
}

/// Read one key's raw bytes; missing keys answer `key not found`.
pub async fn kv_get(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    namespace_id: &str,
    key: &str,
) -> anyhow::Result<Vec<u8>> {
    let output = run_kv(
        cfg,
        pool,
        store,
        "get",
        vec![namespace_id.to_string(), key.to_string()],
    )
    .await?;
    if !output.status.success() {
        return Err(failure("get", &output));
    }
    Ok(output.stdout)
}

/// Write one key from a spool file (`--path`, never argv): the value may be
/// binary or whitespace-heavy, and argv caps are not a data contract.
pub async fn kv_put(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    namespace_id: &str,
    key: &str,
    value: &[u8],
) -> anyhow::Result<()> {
    let dir = exec::work_root(cfg).join("kv-put");
    tokio::fs::create_dir_all(&dir)
        .await
        .context("create kv spool dir")?;
    let path = dir.join(format!("{}.bin", crate::models::new_id()));
    tokio::fs::write(&path, value)
        .await
        .context("write kv value spool")?;
    let path_text = path
        .to_str()
        .context("kv spool path is not UTF-8")?
        .to_string();
    let output = run_kv(
        cfg,
        pool,
        store,
        "put",
        vec![
            namespace_id.to_string(),
            key.to_string(),
            "--path".into(),
            path_text,
        ],
    )
    .await;
    let _ = tokio::fs::remove_file(&path).await;
    let output = output?;
    if !output.status.success() {
        return Err(failure("put", &output));
    }
    Ok(())
}

/// Delete one key. Cello treats an absent key as a no-op.
pub async fn kv_delete(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    namespace_id: &str,
    key: &str,
) -> anyhow::Result<()> {
    let output = run_kv(
        cfg,
        pool,
        store,
        "delete",
        vec![namespace_id.to_string(), key.to_string()],
    )
    .await?;
    if !output.status.success() {
        return Err(failure("delete", &output));
    }
    Ok(())
}

/// Guard a key before it reaches Cello: non-empty, bounded, no NUL bytes,
/// and never starting with `-`. Cello's hand-written kv parser has no `--`
/// end-of-options marker: a dash-prefixed key would be read as a flag (or
/// `--help`, which exits 0 without doing the operation).
pub fn valid_key(key: &str) -> Result<(), &'static str> {
    if key.is_empty() {
        return Err("key is required");
    }
    if key.starts_with('-') {
        return Err("key must not start with '-'");
    }
    if key.len() > MAX_KEY_BYTES {
        return Err("key exceeds the 512 byte cap");
    }
    if key.bytes().any(|byte| byte == 0) {
        return Err("key contains a NUL byte");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_bounded() {
        assert!(valid_key("greet").is_ok());
        assert!(valid_key("").is_err());
        assert!(valid_key("-flag").is_err());
        assert!(valid_key("--help").is_err());
        assert!(valid_key(&"k".repeat(MAX_KEY_BYTES + 1)).is_err());
        assert!(valid_key("a\0b").is_err());
    }

    #[test]
    fn list_rows_parse_wrangler_fields() {
        // The JSONL row shape `cello kv list --json` prints (name,
        // expiration seconds or null, metadata object or null).
        let rows = [
            r#"{"name":"a","expiration":1700000000,"metadata":{"seeded":true}}"#,
            r#"{"name":"b","expiration":null,"metadata":null}"#,
        ];
        let parsed: Vec<(String, Option<i64>, Option<Value>)> = rows
            .iter()
            .map(|line| {
                let value: Value = serde_json::from_str(line).expect("row");
                (
                    value["name"].as_str().expect("name").to_string(),
                    value.get("expiration").and_then(Value::as_i64),
                    value.get("metadata").filter(|m| !m.is_null()).cloned(),
                )
            })
            .collect();
        assert_eq!(parsed[0].0, "a");
        assert_eq!(parsed[0].1, Some(1_700_000_000));
        assert_eq!(parsed[0].2, Some(serde_json::json!({"seeded": true})));
        assert_eq!(parsed[1].1, None);
        assert_eq!(parsed[1].2, None);
    }
}
