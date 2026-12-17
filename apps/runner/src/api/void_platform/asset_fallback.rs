//! Hashed-asset fallback across deployments (Void design doc 0096).
//!
//! After a deployment cutover, a page loaded before it keeps requesting its
//! old content-addressed chunks, which the new deployment does not carry.
//! For a GET/HEAD under the active deployment's `hashedAssetsPrefix` whose
//! path misses on the routed deployment, the edge retries against this
//! runner endpoint. The runner serves the same path from one of the most
//! recent previous deployments of the same target (same project and
//! environment), but only when that deployment's Vite client manifest marks
//! the file immutable and the CAS bytes still hash to the old manifest.
//!
//! Rules ported from Void's dispatch (`serveRecentDeploymentAsset`, MIT):
//! HTML and navigation never fall back, only files marked immutable in
//! `/.vite/manifest.json` qualify, a failed lookup returns 204 so the kept
//! routed answer is never made worse, and every served fallback carries
//! `X-Noite-Asset-Fallback: <deployment id>`.
//!
//! This path is reached over loopback from the Go edge only; the handler
//! refuses non-loopback peers like the beacon intake.

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::{api::edge_beacon::LoopbackPeer, config::Config, AppState};

use super::deploy::{asset_ext, asset_key, cas_read, is_hex32, wrangler_asset_hash};

/// The build-provenance client manifest (Vite) inside a deployment's assets.
pub(crate) const VITE_CLIENT_MANIFEST_PATH: &str = "/.vite/manifest.json";
/// Response header naming the previous deployment that answered the request.
pub(crate) const FALLBACK_HEADER: &str = "x-noite-asset-fallback";
/// Cache policy for a content-addressed file the old manifest marked immutable.
pub(crate) const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
/// Longest asset pathname accepted from the edge.
const MAX_PATH_BYTES: usize = 8192;

/// Query parameters the edge sends: the escaped request pathname and whether
/// the client asked for HEAD (headers only, no body).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct FallbackQuery {
    path: Option<String>,
    head: Option<String>,
}

/// One resolved fallback asset ready to hand back to the edge.
pub(crate) struct FallbackAsset {
    pub(crate) bytes: Vec<u8>,
    pub(crate) content_type: &'static str,
    pub(crate) deployment_id: String,
}

/// Asset keys named by a deployment's stored asset manifest JSON.
pub(crate) fn manifest_asset_keys(project_id: &str, manifest_json: &str) -> Vec<String> {
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(manifest_json) else {
        return Vec::new();
    };
    manifest
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|meta| {
            meta.get("blake3")
                .and_then(|v| v.as_str())
                .or_else(|| meta.get("hash").and_then(|v| v.as_str()))
                .map(str::to_lowercase)
                .filter(|digest| is_hex32(digest))
                .map(|digest| asset_key(project_id, &digest))
        })
        .collect()
}

/// Most recent previous deployments of one target eligible for fallback:
/// they served traffic, no longer serve, are superseded or stopped, and
/// their last update is inside the time window. Newest first.
pub(crate) async fn recent_fallback_deployments(
    pool: &SqlitePool,
    target_id: &str,
    current_id: &str,
    limit: usize,
    cutoff: &str,
) -> sqlx::Result<Vec<(String, String)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT td.id, m.asset_manifest_json FROM target_deployment td \
         JOIN void_deployment_meta m ON m.deployment_id = td.id \
         JOIN deployment_served s ON s.deployment_id = td.id \
         WHERE td.target_id = ? AND td.id != ? \
           AND td.status IN ('superseded', 'stopped') \
           AND td.updated_at >= ? \
         ORDER BY td.updated_at DESC, td.generation DESC LIMIT ?",
    )
    .bind(target_id)
    .bind(current_id)
    .bind(cutoff)
    .bind(limit as i64)
    .fetch_all(pool)
    .await
}

/// Every asset key referenced by the recent fallback deployments of every
/// target, used by CAS GC so a page loaded before a cutover can still fetch
/// its old chunks.
pub(crate) async fn recent_fallback_asset_keys(
    pool: &SqlitePool,
    limit: usize,
    cutoff: &str,
) -> sqlx::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT app_id, asset_manifest_json FROM ( \
           SELECT t.app_id AS app_id, m.asset_manifest_json AS asset_manifest_json, \
                  ROW_NUMBER() OVER ( \
                    PARTITION BY td.target_id ORDER BY td.updated_at DESC, td.generation DESC \
                  ) AS rn \
           FROM target_deployment td \
           JOIN deployment_target t ON t.id = td.target_id \
           JOIN void_deployment_meta m ON m.deployment_id = td.id \
           JOIN deployment_served s ON s.deployment_id = td.id \
           WHERE td.id != COALESCE(t.serving_deployment_id, '') \
             AND td.status IN ('superseded', 'stopped') \
             AND td.updated_at >= ? \
         ) WHERE rn <= ?",
    )
    .bind(cutoff)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    let mut keys = Vec::new();
    for (app_id, manifest_json) in rows {
        keys.extend(manifest_asset_keys(&app_id, &manifest_json));
    }
    Ok(keys)
}

/// Whether one project's recent fallback deployments still name an asset
/// digest, with the same selection as [`recent_fallback_deployments`]. Used
/// by the CAS GC's last-moment recheck under the key lock.
pub(crate) async fn recent_fallback_references_asset(
    pool: &SqlitePool,
    app_id: &str,
    digest: &str,
    limit: usize,
    cutoff: &str,
) -> sqlx::Result<bool> {
    if limit == 0 {
        return Ok(false);
    }
    let key = asset_key(app_id, digest);
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT asset_manifest_json FROM ( \
           SELECT m.asset_manifest_json AS asset_manifest_json, \
                  ROW_NUMBER() OVER ( \
                    PARTITION BY td.target_id ORDER BY td.updated_at DESC, td.generation DESC \
                  ) AS rn \
           FROM target_deployment td \
           JOIN deployment_target t ON t.id = td.target_id \
           JOIN void_deployment_meta m ON m.deployment_id = td.id \
           JOIN deployment_served s ON s.deployment_id = td.id \
           WHERE t.app_id = ? AND td.id != COALESCE(t.serving_deployment_id, '') \
             AND td.status IN ('superseded', 'stopped') \
             AND td.updated_at >= ? \
         ) WHERE rn <= ?",
    )
    .bind(app_id)
    .bind(cutoff)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .any(|(manifest_json,)| manifest_asset_keys(app_id, manifest_json).contains(&key)))
}

/// The cutoff timestamp for the configured fallback time bound.
pub(crate) fn fallback_cutoff(cfg: &Config) -> String {
    let window = cfg.void_asset_fallback_window_s.min(i64::MAX as u64) as i64;
    (Utc::now() - Duration::seconds(window)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// `GET /v1/edge/asset-fallback`: the edge's retry for a hashed asset the
/// routed deployment answered with a 404 or the not-found HTML shell.
/// 200 with the old bytes and [`FALLBACK_HEADER`] when one qualifies; 204
/// otherwise (including storage failures: a fallback never worsens the
/// routed response).
pub async fn handler(
    State(state): State<AppState>,
    _peer: LoopbackPeer,
    headers: HeaderMap,
    Query(query): Query<FallbackQuery>,
) -> Response {
    let Some(project_id) = header_text(&headers, "x-noite-asset-project") else {
        return (StatusCode::BAD_REQUEST, "missing project").into_response();
    };
    if !valid_id(project_id, 128) {
        return (StatusCode::BAD_REQUEST, "invalid project").into_response();
    }
    let environment_id = match headers.get("x-noite-asset-env") {
        Some(_) => match header_text(&headers, "x-noite-asset-env") {
            Some(value) if valid_id(value, 128) => Some(value.to_string()),
            _ => return (StatusCode::BAD_REQUEST, "invalid environment").into_response(),
        },
        None => None,
    };
    let Some(path) = query.path.as_deref() else {
        return (StatusCode::BAD_REQUEST, "missing path").into_response();
    };
    if path.len() > MAX_PATH_BYTES
        || !path.starts_with('/')
        || path.chars().any(|c| c.is_control() || c == '\\')
    {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let head = matches!(query.head.as_deref(), Some("1") | Some("true"));
    match lookup_asset(&state, project_id, environment_id.as_deref(), path).await {
        Ok(Some(asset)) => {
            let length = asset.bytes.len();
            let body = if head {
                Body::empty()
            } else {
                Body::from(asset.bytes)
            };
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            if let Ok(value) = asset.content_type.parse() {
                headers.insert("content-type", value);
            }
            headers.insert("cache-control", IMMUTABLE_CACHE_CONTROL.parse().unwrap());
            headers.insert(FALLBACK_HEADER, asset.deployment_id.parse().unwrap());
            // Content-Length is the asset's byte length even for HEAD.
            if let Ok(value) = length.to_string().parse() {
                headers.insert("content-length", value);
            }
            response
        }
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "void asset fallback lookup failed");
            StatusCode::NO_CONTENT.into_response()
        }
    }
}

/// Resolve one asset from the active deployment's recent predecessors.
async fn lookup_asset(
    state: &AppState,
    project_id: &str,
    environment_id: Option<&str>,
    escaped_path: &str,
) -> anyhow::Result<Option<FallbackAsset>> {
    let target: Option<(String, Option<String>)> = match environment_id {
        Some(env_id) => {
            sqlx::query_as(
                "SELECT t.id, t.serving_deployment_id FROM deployment_target t \
                 JOIN environment e ON e.app_id = t.app_id AND e.git_ref = t.source_ref \
                 WHERE t.app_id = ? AND e.id = ? AND t.kind = 'preview'",
            )
            .bind(project_id)
            .bind(env_id)
            .fetch_optional(&state.pool)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT t.id, t.serving_deployment_id FROM deployment_target t \
                 WHERE t.app_id = ? AND t.kind = 'production' AND t.source_ref = 'production'",
            )
            .bind(project_id)
            .fetch_optional(&state.pool)
            .await?
        }
    };
    let Some((target_id, Some(current_id))) = target else {
        return Ok(None);
    };
    let current_manifest: Option<(String,)> =
        sqlx::query_as("SELECT manifest_json FROM void_deployment_meta WHERE deployment_id = ?")
            .bind(&current_id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((current_manifest,)) = current_manifest else {
        return Ok(None);
    };
    let current: serde_json::Value = serde_json::from_str(&current_manifest)?;
    let Some(prefix) = current
        .get("hashedAssetsPrefix")
        .and_then(serde_json::Value::as_str)
        .filter(|prefix| !prefix.is_empty())
    else {
        return Ok(None);
    };
    if !escaped_path.starts_with(&format!("/{prefix}/")) || is_html_path(escaped_path) {
        return Ok(None);
    }
    let cfg = state.config.as_ref();
    let cutoff = fallback_cutoff(cfg);
    let rows = recent_fallback_deployments(
        &state.pool,
        &target_id,
        &current_id,
        cfg.void_asset_fallback_deploys,
        &cutoff,
    )
    .await?;
    for (deployment_id, manifest_json) in rows {
        if let Some(asset) = asset_from_deployment(
            cfg,
            project_id,
            &deployment_id,
            &manifest_json,
            escaped_path,
        )
        .await
        {
            return Ok(Some(asset));
        }
    }
    Ok(None)
}

fn is_html_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".html") || lower.ends_with(".htm")
}

fn entry_digest(meta: &serde_json::Value) -> Option<String> {
    meta.get("blake3")
        .and_then(serde_json::Value::as_str)
        .or_else(|| meta.get("hash").and_then(serde_json::Value::as_str))
        .map(str::to_lowercase)
        .filter(|digest| is_hex32(digest))
}

/// Percent-decode a pathname (RFC 3986 escapes only); invalid escapes or
/// invalid UTF-8 return `None`, so lookup keeps the raw pathname only.
fn percent_decode_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Validate the Vite client manifest shape (`isClientManifest` in
/// `@void/edge`) and collect every entry's `immutableFiles`.
fn client_manifest_immutable_files(raw: &[u8]) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let obj = value.as_object()?;
    let mut immutable = Vec::new();
    for entry in obj.values() {
        let entry = entry.as_object()?;
        if entry.get("file").is_some_and(|file| !file.is_string()) {
            return None;
        }
        for key in ["imports", "css", "immutableFiles"] {
            let Some(list) = entry.get(key) else {
                continue;
            };
            let list = list.as_array()?;
            if !list.iter().all(serde_json::Value::is_string) {
                return None;
            }
            if key == "immutableFiles" {
                immutable.extend(
                    list.iter()
                        .filter_map(|item| item.as_str().map(str::to_string)),
                );
            }
        }
    }
    Some(immutable)
}

/// Read one CAS blob and prove the stored bytes still match the manifest's
/// content hash label (and declared size, when present).
async fn verified_cas_bytes(
    cfg: &Config,
    project_id: &str,
    digest: &str,
    path: &str,
    manifest_meta: &serde_json::Value,
) -> Option<Vec<u8>> {
    let bytes = cas_read(cfg, &asset_key(project_id, digest)).await.ok()?;
    if wrangler_asset_hash(&bytes, asset_ext(path)) != digest {
        return None;
    }
    if let Some(size) = manifest_meta
        .get("size")
        .and_then(serde_json::Value::as_i64)
    {
        if size >= 0 && size as usize != bytes.len() {
            return None;
        }
    }
    Some(bytes)
}

async fn asset_from_deployment(
    cfg: &Config,
    project_id: &str,
    deployment_id: &str,
    manifest_json: &str,
    escaped_path: &str,
) -> Option<FallbackAsset> {
    let manifest: serde_json::Value = serde_json::from_str(manifest_json).ok()?;
    let obj = manifest.as_object()?;
    let (path, meta) = match obj
        .get(escaped_path)
        .map(|meta| (escaped_path.to_string(), meta))
    {
        Some(found) => found,
        None => {
            let decoded = percent_decode_path(escaped_path)?;
            if decoded == escaped_path {
                return None;
            }
            let meta = obj.get(&decoded)?;
            (decoded, meta)
        }
    };
    let digest = entry_digest(meta)?;
    let vite_digest = entry_digest(obj.get(VITE_CLIENT_MANIFEST_PATH)?)?;
    let vite_meta = obj.get(VITE_CLIENT_MANIFEST_PATH)?;
    let vite_bytes = verified_cas_bytes(
        cfg,
        project_id,
        &vite_digest,
        VITE_CLIENT_MANIFEST_PATH,
        vite_meta,
    )
    .await?;
    let immutable = client_manifest_immutable_files(&vite_bytes)?;
    let relative = path.strip_prefix('/')?;
    if !immutable.iter().any(|file| file == relative) {
        return None;
    }
    let bytes = verified_cas_bytes(cfg, project_id, &digest, &path, meta).await?;
    Some(FallbackAsset {
        bytes,
        content_type: content_type_for(&path),
        deployment_id: deployment_id.to_string(),
    })
}

/// VOID_CONTENT_TYPES (same table as `packages/void/src/runtime/routing/worker.ts`).
fn content_type_for(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rfind('.')
        .map(|i| name[i..].to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        ".avif" => "image/avif",
        ".css" => "text/css; charset=utf-8",
        ".gif" => "image/gif",
        ".html" => "text/html; charset=utf-8",
        ".ico" => "image/x-icon",
        ".jpeg" | ".jpg" => "image/jpeg",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".json" => "application/json; charset=utf-8",
        ".png" => "image/png",
        ".svg" => "image/svg+xml",
        ".txt" => "text/plain; charset=utf-8",
        ".wasm" => "application/wasm",
        ".webp" => "image/webp",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn html_and_metadata_paths_are_refused() {
        assert!(is_html_path("/assets/page-abc.html"));
        assert!(is_html_path("/assets/page-ABC.HTM"));
        assert!(!is_html_path("/assets/main-abc.js"));
        assert!(!is_html_path("/assets/html-abc.txt"));
    }

    #[test]
    fn percent_decode_matches_void_safe_decode() {
        assert_eq!(
            percent_decode_path("/assets/oxc%20masthead.riv").as_deref(),
            Some("/assets/oxc masthead.riv")
        );
        assert_eq!(percent_decode_path("/assets/bad%ZZ.js"), None);
        assert_eq!(
            percent_decode_path("/assets/plain.js").as_deref(),
            Some("/assets/plain.js")
        );
    }

    #[test]
    fn client_manifest_requires_the_void_shape() {
        let good = br#"{"main":{"file":"assets/a.js","immutableFiles":["assets/a.js"]}}"#;
        assert_eq!(
            client_manifest_immutable_files(good),
            Some(vec!["assets/a.js".to_string()])
        );
        assert_eq!(client_manifest_immutable_files(br#"[]"#), None);
        assert_eq!(
            client_manifest_immutable_files(br#"{"main":{"immutableFiles":[1]}}"#),
            None
        );
        assert_eq!(
            client_manifest_immutable_files(br#"{"main":{"file":2}}"#),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::extract::Query;
    use axum::http::HeaderValue;

    use crate::models::now_iso;
    use crate::testutil::{seed_s3_object, spawn_stateful_s3_stub};

    type Objects = Arc<Mutex<std::collections::BTreeMap<String, String>>>;

    async fn test_state() -> (AppState, Objects) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        crate::deployment_target::store::apply_schema(&pool)
            .await
            .expect("targets schema");
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        let (endpoint, objects) = spawn_stateful_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("asset-fallback-test-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        cfg.void_cas_retention_s = 1800;
        cfg.void_cas_gc_batch = 250;
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: Utc::now(),
            source_maps: Default::default(),
        };
        let now = now_iso();
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_1', 'void-one', 't', 'void-one', 'g', 'b', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("app row");
        (state, objects)
    }

    async fn seed_target(state: &AppState, current: &str) {
        let now = now_iso();
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_1', 'app_1', 'production', 'production', ?, ?, ?)",
        )
        .bind(current)
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("target");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_deployment(
        state: &AppState,
        id: &str,
        generation: i64,
        status: &str,
        manifest_json: &str,
        asset_manifest_json: &str,
        updated_at: &str,
        served: bool,
    ) {
        let now = now_iso();
        sqlx::query(
            "INSERT INTO target_deployment \
             (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES (?, 'tgt_1', ?, 'sha', 'upload', ?, ?, ?)",
        )
        .bind(id)
        .bind(generation)
        .bind(status)
        .bind(updated_at)
        .bind(updated_at)
        .execute(&state.pool)
        .await
        .expect("deployment");
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES (?, NULL, 's', ?, 'd', ?, ?)",
        )
        .bind(id)
        .bind(manifest_json)
        .bind(asset_manifest_json)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("meta");
        if served {
            sqlx::query("INSERT INTO deployment_served (deployment_id, served_at) VALUES (?, ?)")
                .bind(id)
                .bind(updated_at)
                .execute(&state.pool)
                .await
                .expect("served");
        }
    }

    fn hash_asset(path: &str, bytes: &[u8]) -> String {
        wrangler_asset_hash(bytes, asset_ext(path))
    }

    fn seed_asset(objects: &Objects, path: &str, bytes: &[u8]) -> String {
        let digest = hash_asset(path, bytes);
        seed_s3_object(
            objects,
            &asset_key("app_1", &digest),
            std::str::from_utf8(bytes).expect("utf8"),
            None,
            &[],
        );
        digest
    }

    fn old_manifest(objects: &Objects, files: &[(&str, &[u8])], immutable: &[&str]) -> String {
        let mut manifest = serde_json::Map::new();
        for (path, bytes) in files {
            let digest = seed_asset(objects, path, bytes);
            manifest.insert(
                path.to_string(),
                serde_json::json!({"blake3": digest, "size": bytes.len()}),
            );
        }
        let entries: Vec<serde_json::Value> = immutable
            .iter()
            .map(|file| {
                serde_json::json!({
                    "file": file.trim_start_matches('/'),
                    "immutableFiles": [file.trim_start_matches('/')],
                })
            })
            .collect();
        let mut vite = serde_json::Map::new();
        for (i, entry) in entries.into_iter().enumerate() {
            vite.insert(format!("entry-{i}"), entry);
        }
        let vite_text = serde_json::Value::Object(vite).to_string();
        let vite_digest = seed_asset(objects, VITE_CLIENT_MANIFEST_PATH, vite_text.as_bytes());
        manifest.insert(
            VITE_CLIENT_MANIFEST_PATH.to_string(),
            serde_json::json!({"blake3": vite_digest, "size": vite_text.len()}),
        );
        serde_json::Value::Object(manifest).to_string()
    }

    fn headers(project: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            "x-noite-asset-project",
            HeaderValue::from_str(project).unwrap(),
        );
        h
    }

    async fn fetch(state: &AppState, project: &str, path: &str, head: bool) -> Response {
        handler(
            State(state.clone()),
            crate::api::edge_beacon::LoopbackPeer,
            headers(project),
            Query(FallbackQuery {
                path: Some(path.to_string()),
                head: head.then(|| "1".to_string()),
            }),
        )
        .await
    }

    async fn body_bytes(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body")
            .to_vec()
    }

    async fn standard_fixture(state: &AppState, store: &Objects) {
        seed_target(state, "dep-new").await;
        let now = now_iso();
        seed_deployment(
            state,
            "dep-new",
            2,
            "serving",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                store,
                &[("/assets/main-new222.js", b"console.log('new');")],
                &["/assets/main-new222.js"],
            ),
            &now,
            true,
        )
        .await;
        seed_deployment(
            state,
            "dep-old",
            1,
            "superseded",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                store,
                &[
                    ("/assets/main-old111.js", b"console.log('old');"),
                    ("/assets/config.json", b"{\"release\":1}"),
                ],
                &["/assets/main-old111.js"],
            ),
            &now,
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn serves_old_hashed_asset_with_fallback_header() {
        let (state, objects) = test_state().await;
        standard_fixture(&state, &objects).await;
        let response = fetch(&state, "app_1", "/assets/main-old111.js", false).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(FALLBACK_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("dep-old")
        );
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some(IMMUTABLE_CACHE_CONTROL)
        );
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        let body = body_bytes(response).await;
        assert_eq!(body, b"console.log('old');");

        let head = fetch(&state, "app_1", "/assets/main-old111.js", true).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok()),
            Some("19")
        );
        assert!(body_bytes(head).await.is_empty());
    }

    #[tokio::test]
    async fn never_falls_back_for_html_unhashed_or_non_immutable_files() {
        let (state, objects) = test_state().await;
        standard_fixture(&state, &objects).await;
        assert_eq!(
            fetch(&state, "app_1", "/assets/main-old111.html", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            fetch(&state, "app_1", "/main-old111.js", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        // Present in the old manifest but not marked immutable (a public file).
        assert_eq!(
            fetch(&state, "app_1", "/assets/config.json", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        // Only `/assets/` is the hashed prefix: a sibling directory is not.
        assert_eq!(
            fetch(&state, "app_1", "/assets-other/main-old111.js", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn hash_mismatch_does_not_fall_back() {
        let (state, objects) = test_state().await;
        seed_target(&state, "dep-new").await;
        let now = now_iso();
        seed_deployment(
            &state,
            "dep-new",
            2,
            "serving",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-new222.js", b"new")],
                &["/assets/main-new222.js"],
            ),
            &now,
            true,
        )
        .await;
        // The manifest names the old digest, but the CAS blob holds other bytes.
        let old_path = "/assets/main-old111.js";
        let digest = hash_asset(old_path, b"console.log('old');");
        let wrong_key = asset_key("app_1", &digest);
        seed_s3_object(&objects, &wrong_key, "tampered bytes", None, &[]);
        let asset_manifest = serde_json::json!({
            old_path: {"blake3": digest, "size": 19},
        });
        let mut vite = serde_json::Map::new();
        vite.insert(
            "main".to_string(),
            serde_json::json!({"file":"assets/main-old111.js","immutableFiles":["assets/main-old111.js"]}),
        );
        let vite_text = serde_json::Value::Object(vite).to_string();
        let vite_digest = seed_asset(&objects, VITE_CLIENT_MANIFEST_PATH, vite_text.as_bytes());
        let mut manifest = asset_manifest.as_object().unwrap().clone();
        manifest.insert(
            VITE_CLIENT_MANIFEST_PATH.to_string(),
            serde_json::json!({"blake3": vite_digest, "size": vite_text.len()}),
        );
        seed_deployment(
            &state,
            "dep-old",
            1,
            "superseded",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &serde_json::Value::Object(manifest).to_string(),
            &now,
            true,
        )
        .await;
        assert_eq!(
            fetch(&state, "app_1", old_path, false).await.status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn entries_beyond_limit_or_window_do_not_fall_back() {
        let (state, objects) = test_state().await;
        seed_target(&state, "dep-new").await;
        let now = now_iso();
        seed_deployment(
            &state,
            "dep-new",
            3,
            "serving",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-new.js", b"new")],
                &["/assets/main-new.js"],
            ),
            &now,
            true,
        )
        .await;
        seed_deployment(
            &state,
            "dep-mid",
            2,
            "superseded",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-mid.js", b"mid")],
                &["/assets/main-mid.js"],
            ),
            &now,
            true,
        )
        .await;
        seed_deployment(
            &state,
            "dep-old",
            1,
            "superseded",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-old111.js", b"console.log('old');")],
                &["/assets/main-old111.js"],
            ),
            &now,
            true,
        )
        .await;

        // limit 1 sees only dep-mid; dep-old is beyond the count.
        let mut cfg = (*state.config).clone();
        cfg.void_asset_fallback_deploys = 1;
        let mut limited = state.clone();
        limited.config = Arc::new(cfg);
        assert_eq!(
            fetch(&limited, "app_1", "/assets/main-old111.js", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let mut cfg = (*state.config).clone();
        cfg.void_asset_fallback_deploys = 2;
        let mut widened = state.clone();
        widened.config = Arc::new(cfg);
        assert_eq!(
            fetch(&widened, "app_1", "/assets/main-old111.js", false)
                .await
                .status(),
            StatusCode::OK
        );

        // A time bound excludes an old deployment even inside the count.
        let stale =
            (Utc::now() - Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = 'dep-old'")
            .bind(&stale)
            .execute(&state.pool)
            .await
            .expect("age deployment");
        let mut cfg = (*state.config).clone();
        cfg.void_asset_fallback_window_s = 3600;
        let mut narrowed = state.clone();
        narrowed.config = Arc::new(cfg);
        assert_eq!(
            fetch(&narrowed, "app_1", "/assets/main-old111.js", false)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn cas_gc_keeps_blobs_of_recent_fallback_deployments() {
        let (state, objects) = test_state().await;
        seed_target(&state, "dep-new").await;
        let now = now_iso();
        // Make the old asset object older than the GC retention window.
        let old_mtime =
            (Utc::now() - Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        seed_deployment(
            &state,
            "dep-new",
            2,
            "serving",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-new232.js", b"new")],
                &["/assets/main-new232.js"],
            ),
            &now,
            false,
        )
        .await;
        let old_asset = b"console.log('old');";
        seed_deployment(
            &state,
            "dep-old",
            1,
            "superseded",
            r#"{"version":7,"hashedAssetsPrefix":"assets"}"#,
            &old_manifest(
                &objects,
                &[("/assets/main-old111.js", old_asset)],
                &["/assets/main-old111.js"],
            ),
            &now,
            true,
        )
        .await;
        let digest = hash_asset("/assets/main-old111.js", old_asset);
        let old_key = asset_key("app_1", &digest);
        crate::testutil::seed_s3_object_mtime(&objects, &old_key, &old_mtime);
        // A marker blob row makes the pre-308 manifest fallback skip this
        // deployment, so only the explicit recent-fallback pin protects it.
        sqlx::query(
            "INSERT INTO void_deployment_blob (deployment_id, project_id, object_key, created_at) \
             VALUES ('dep-old', 'app_1', '', ?)",
        )
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("marker blob row");

        let report = crate::api::void_platform::cas_gc::sweep(&state.pool, &state.config)
            .await
            .expect("sweep");
        assert_eq!(report.deleted_blobs, 0, "{report:?}");
        assert!(objects.lock().unwrap().contains_key(&old_key));

        // Outside the fallback window the pin releases and the blob is collected.
        let stale =
            (Utc::now() - Duration::days(8)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = 'dep-old'")
            .bind(&stale)
            .execute(&state.pool)
            .await
            .expect("age deployment");
        let report = crate::api::void_platform::cas_gc::sweep(&state.pool, &state.config)
            .await
            .expect("sweep after window");
        assert!(report.deleted_blobs >= 1, "{report:?}");
        assert!(!objects.lock().unwrap().contains_key(&old_key));
    }

    #[tokio::test]
    async fn refuses_non_loopback_peer_via_router() {
        use tower::ServiceExt;
        let (state, _objects) = test_state().await;
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/v1/edge/asset-fallback?path=%2Fassets%2Fold.js")
            .header("x-noite-asset-project", "app_1")
            .body(axum::body::Body::empty())
            .unwrap();
        let mut req = req;
        req.extensions_mut().insert(axum::extract::ConnectInfo(
            "203.0.113.9:41000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = crate::api::router::router_for_tests(state)
            .oneshot(req)
            .await
            .expect("router");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
