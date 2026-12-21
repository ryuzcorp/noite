//! Tenant KV namespaces over the fleet's `/_cello/admin/v1` HTTP API.
//!
//! List/get/put/delete carry the namespace id from the deployed
//! `kv_namespaces` entry, and the cell validates every key, value and
//! expiry bound itself. A missing key reads as `key not found` so the
//! service maps it to 404 without leaking the cell's wording.

use anyhow::Context;
use base64::Engine as _;
use serde_json::Value;

use super::admin::{self, Admin};
use crate::config::Config;
use crate::data::storage::TargetStore;

/// Maximum KV key length accepted by Cello (bytes).
pub const MAX_KEY_BYTES: usize = 512;
/// Largest page the namespace serves.
pub const MAX_LIST_LIMIT: usize = 1000;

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

/// One `POST /kv/*` call: the answered operation document, or the backend
/// error. A 404 is always the missing key (`key not found`, as the CLI
/// mapped every not-found wording), so the service maps it without leaking
/// the cell's wording; anything else stays an anyhow chain the boundary
/// scrubs.
async fn kv_call(admin: &Admin, action: &str, body: Value) -> anyhow::Result<Value> {
    let (status, bytes) = admin
        .post_json(&format!("/kv/{action}"), &body, admin::KV_TIMEOUT)
        .await?;
    if status == reqwest::StatusCode::OK {
        return serde_json::from_slice(&bytes)
            .with_context(|| format!("parse the kv {action} reply as JSON"));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("key not found");
    }
    Err(super::d1::refused("kv", action, status, &bytes))
}

/// List one bounded page of keys under `prefix`, resuming after `cursor`.
/// The namespace reports the continuation as the last key name, so the page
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
    let admin = Admin::resolve(cfg, pool, store).await?;
    // Leave room for the look-ahead row: a full page at the namespace
    // ceiling must still answer a cursor instead of silently stopping.
    let want = limit.clamp(1, MAX_LIST_LIMIT - 1);
    let fetch = want + 1;
    let mut body = serde_json::json!({
        "namespace": namespace_id,
        "limit": fetch,
    });
    if !prefix.is_empty() {
        body["prefix"] = Value::String(prefix.to_string());
    }
    if !cursor.is_empty() {
        body["after"] = Value::String(cursor.to_string());
    }
    let value = kv_call(&admin, "list", body).await?;
    let mut keys = Vec::new();
    for entry in value
        .get("keys")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let expiration = entry.get("expiration").and_then(Value::as_i64);
        let metadata = entry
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
    let admin = Admin::resolve(cfg, pool, store).await?;
    let value = kv_call(
        &admin,
        "get",
        serde_json::json!({ "namespace": namespace_id, "key": key }),
    )
    .await?;
    if value.get("found").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("key not found");
    }
    decode_value(&value)
}

/// Write one key: the value rides base64 in the JSON body, never the argv
/// (binary and whitespace-heavy values need no spool file anymore).
pub async fn kv_put(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    store: TargetStore<'_>,
    namespace_id: &str,
    key: &str,
    value: &[u8],
) -> anyhow::Result<()> {
    let admin = Admin::resolve(cfg, pool, store).await?;
    let value = kv_call(
        &admin,
        "put",
        serde_json::json!({
            "namespace": namespace_id,
            "key": key,
            "value_base64": base64::engine::general_purpose::STANDARD.encode(value),
        }),
    )
    .await?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("fleet kv put failed: the cell refused without an answer");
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
    let admin = Admin::resolve(cfg, pool, store).await?;
    let value = kv_call(
        &admin,
        "delete",
        serde_json::json!({ "namespace": namespace_id, "keys": [key] }),
    )
    .await?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("fleet kv delete failed: the cell refused without an answer");
    }
    Ok(())
}

/// The namespace's bytes for one operator read: a large value crosses as
/// base64 with its encoding named; a small one crosses as a byte array.
/// Either way the answer carries what was stored, not a rendering of it.
fn decode_value(result: &Value) -> anyhow::Result<Vec<u8>> {
    if result.get("valueEncoding").and_then(Value::as_str) == Some("base64") {
        return result
            .get("value")
            .and_then(Value::as_str)
            .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
            .with_context(|| "the namespace reply carried invalid base64");
    }
    result
        .get("value")
        .and_then(Value::as_array)
        .map(|bytes| {
            bytes
                .iter()
                .filter_map(|byte| byte.as_u64().map(|byte| byte as u8))
                .collect()
        })
        .with_context(|| "the namespace reply carried no value")
}

/// Guard a key before it reaches the fleet: non-empty, bounded, no NUL
/// bytes, and never starting with `-` (option-shaped input stays out of
/// every transport, CLI or HTTP).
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
    fn values_decode_both_wire_shapes() {
        // A large value crosses as base64 with its encoding named; a small
        // one crosses as a byte array.
        let big = decode_value(&serde_json::json!({
            "found": true,
            "value": base64::engine::general_purpose::STANDARD.encode(b"hello"),
            "valueEncoding": "base64",
        }))
        .expect("base64 value");
        assert_eq!(big, b"hello");
        let small = decode_value(&serde_json::json!({"found": true, "value": [104, 105]}))
            .expect("array value");
        assert_eq!(small, b"hi");
        assert!(decode_value(&serde_json::json!({"found": true})).is_err());
        assert!(decode_value(&serde_json::json!({
            "found": true,
            "value": "!!!",
            "valueEncoding": "base64",
        }))
        .is_err());
    }

    /// One pointed test app: the memory pool carries the app row, and the
    /// fake's port and token are wired in.
    async fn test_setup() -> (
        Config,
        sqlx::SqlitePool,
        crate::data::storage::fake_admin::FakeAdmin,
        crate::models::App,
    ) {
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-kv', 'kvapp', 'kvapp', 'kvapp.localhost', 'git/kvapp', 's3://noite/fleets/kvapp', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("app row");
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let port = fake.addr.port() as i64;
        crate::credentials::cache_operator_token_for_test("app:app-kv", &fake.token());
        let app = crate::models::App {
            id: "app-kv".into(),
            slug: "kvapp".into(),
            name: "kvapp".into(),
            user_id: "local".into(),
            status: crate::models::AppStatus::Running,
            subdomain: "kvapp.localhost".into(),
            git_prefix: "git/kvapp".into(),
            fleet_bucket: "s3://noite/fleets/kvapp".into(),
            listen_port: None,
            internal_port: Some(port),
            last_deploy_sha: None,
            last_error: None,
            desired_state: crate::models::DesiredState::Running,
            created_at: "t".into(),
            updated_at: "t".into(),
            asleep_since: None,
            woke_at: None,
            deployed_config: None,
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        };
        (crate::config::config_for_tests(), pool, fake, app)
    }

    fn test_store(app: &crate::models::App) -> TargetStore<'_> {
        TargetStore { app, env: None }
    }

    /// Listing requests `limit + 1` rows and turns the look-ahead row into
    /// the continuation cursor.
    #[tokio::test]
    async fn list_pages_with_lookahead_cursor() {
        let (cfg, pool, fake, app) = test_setup().await;
        for key in ["k1", "k2", "k3"] {
            fake.kv_insert("ns-1", key, key.as_bytes().to_vec(), None, None);
        }
        let page = kv_list(&cfg, &pool, test_store(&app), "ns-1", "", "", 2)
            .await
            .expect("list");
        assert_eq!(page.keys.len(), 2);
        assert_eq!(page.keys[0].name, "k1");
        assert_eq!(page.next_cursor.as_deref(), Some("k2"));
        // The runner asked for one past the page it serves.
        let lists = fake.bodies("/_cello/admin/v1/kv/list");
        assert_eq!(lists.len(), 1, "{lists:?}");
        let sent: serde_json::Value = serde_json::from_str(&lists[0]).expect("list body");
        assert_eq!(sent["namespace"], "ns-1");
        assert_eq!(sent["limit"], 3);
    }

    /// Reads decode the namespace's bytes; a missing key reads as the 404
    /// the service maps without leaking the cell's wording.
    #[tokio::test]
    async fn get_decodes_bytes_and_missing_404s() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.kv_insert("ns-1", "bin", b"a\0b".to_vec(), Some(1700000000), None);
        let bytes = kv_get(&cfg, &pool, test_store(&app), "ns-1", "bin")
            .await
            .expect("get");
        assert_eq!(bytes, b"a\0b");
        let error = kv_get(&cfg, &pool, test_store(&app), "ns-1", "gone")
            .await
            .expect_err("missing key");
        assert_eq!(format!("{error:#}"), "key not found");
    }

    /// Writes ride base64 in the JSON body; deletes remove, and removing an
    /// absent key still succeeds.
    #[tokio::test]
    async fn put_roundtrips_and_delete_removes() {
        let (cfg, pool, _fake, app) = test_setup().await;
        kv_put(&cfg, &pool, test_store(&app), "ns-1", "k", b"v\0alue")
            .await
            .expect("put");
        assert_eq!(
            kv_get(&cfg, &pool, test_store(&app), "ns-1", "k")
                .await
                .expect("get"),
            b"v\0alue"
        );
        kv_delete(&cfg, &pool, test_store(&app), "ns-1", "k")
            .await
            .expect("delete");
        let error = kv_get(&cfg, &pool, test_store(&app), "ns-1", "k")
            .await
            .expect_err("deleted key");
        assert_eq!(format!("{error:#}"), "key not found");
        kv_delete(&cfg, &pool, test_store(&app), "ns-1", "k")
            .await
            .expect("absent delete succeeds");
    }

    /// A parked fleet has no internal listener to dial: the call fails
    /// before any HTTP.
    #[tokio::test]
    async fn parked_fleet_bails_before_http() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        let mut app = test_setup().await.3;
        app.internal_port = None;
        let error = kv_list(
            &crate::config::config_for_tests(),
            &pool,
            test_store(&app),
            "ns-1",
            "",
            "",
            10,
        )
        .await
        .expect_err("parked fleet");
        assert!(
            format!("{error:#}").contains("no internal listener"),
            "{error:#}"
        );
    }
}
