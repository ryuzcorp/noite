//! The deploy handshake: preflight, direct-to-runner asset/Worker
//! uploads, manifest-only finalize, SSE progress, cancel, rollback.
//!
//! Bytes land content-addressed in the runner's store
//! (`void-uploads/cas/…`); finalize stages them into a synthetic Void build
//! tree, commits it to the app's mirror, lays the tip bundle, and advances
//! the production target with the `upload` intent. The stock driver +
//! pipeline then run it (staged fleet, D1 migrate, activate, publish) while
//! this module translates attempt states into Void deploy events.

use axum::{
    extract::{Extension, Path as AxPath, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Scope},
    host::s3,
    models::now_iso,
    AppState,
};

use super::{
    err,
    events::last_seq,
    manifest::{validate_manifest_with_capabilities, Refusal},
    projects::app_scoped,
    schema::apply_schema,
};

const MAX_UPLOAD_URLS_BATCH: usize = 5000;
const MAX_WORKER_CODE_BYTES: u64 = 64 * 1024 * 1024;
/// One declared asset may not exceed this: the PUT reads the whole body
/// into memory, so an unbounded declared size is an unbounded allocation
/// on a deploy-scoped credential. Matches the route body cap.
const MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;
/// One deploy manifest may not exceed this (canonical JSON bytes): the
/// deployments list materialises stored manifests per row, so an unbounded
/// manifest is an unbounded per-row allocation on a read credential.
/// Real CLI manifests are a few KB; 512 KiB leaves wide headroom.
const MAX_MANIFEST_JSON_BYTES: usize = 512 * 1024;
const UPLOAD_TTL_SECS: i64 = 1800;

fn hex32_token(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(prefix.len() + 64);
    out.push_str(prefix);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn digest(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    super::hex(hasher.finalize().as_slice())
}

pub(super) fn is_hex32(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `void-uploads/cas/a/{project_id}/{blake3}` and the per-project module
/// store `…/w/{project_id}/{sha256}` live in the runner's bucket next to the
/// git mirrors: content-addressed, never rewritten. Asset keys are
/// project-scoped (the Void contract's `assets/{projectId}/{blake3}` shape)
/// and Worker store keys match upstream's
/// `workerModuleKey(projectId, sha256)`: a project's bytes must never be
/// referenced or read by another project. Legacy (pre-1.15) Worker uploads
/// still use the global `…/w/{sha256}` key, but finalize only reads those
/// behind the per-project staging-row check.
pub(super) fn asset_key(project_id: &str, blake3: &str) -> String {
    format!("void-uploads/cas/a/{project_id}/{blake3}")
}

/// The CLI's asset identity (its `computeAssetHash`, matching Wrangler's
/// `hashFile`): BLAKE3 over `base64(content) + ext`, first 32 hex chars.
/// `ext` is the path extension without the dot. Raw-content BLAKE3 never
/// matches: verify uploads with size + MD5 (both raw-content digests) and
/// check this label at finalize, where the asset path is known.
pub(super) fn wrangler_asset_hash(bytes: &[u8], ext: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut input = Vec::with_capacity(b64.len() + ext.len());
    input.extend_from_slice(b64.as_bytes());
    input.extend_from_slice(ext.as_bytes());
    blake3::hash(&input).to_hex().to_string()[..32].to_string()
}

/// Extension for [`wrangler_asset_hash`]: node's `path.extname(path).slice(1)`.
pub(super) fn asset_ext(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base.rfind('.') {
        Some(0) | None => "",
        Some(i) => &base[i + 1..],
    }
}

pub(super) async fn cas_has(cfg: &crate::config::Config, key: &str) -> bool {
    s3::s3_object_exists(cfg, &cfg.s3_bucket, key).await
}

pub(super) async fn cas_read(cfg: &crate::config::Config, key: &str) -> anyhow::Result<Vec<u8>> {
    // Unique scratch path: concurrent uploads/finalizes of the same digest
    // must never read or delete each other's transfer file.
    let dest = std::env::temp_dir().join(format!(
        "void-cas-{}-{}.bin",
        digest(key),
        crate::models::new_id()
    ));
    s3::s3_cp_download(cfg, &format!("s3://{}/{}", cfg.s3_bucket, key), &dest).await?;
    let bytes = tokio::fs::read(&dest).await?;
    let _ = tokio::fs::remove_file(&dest).await;
    Ok(bytes)
}

#[cfg(test)]
async fn cas_write(cfg: &crate::config::Config, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
    // Unique scratch path: concurrent writers of the same digest must never
    // truncate or delete each other's transfer file.
    let dest = std::env::temp_dir().join(format!(
        "void-cas-{}-{}.bin",
        digest(key),
        crate::models::new_id()
    ));
    tokio::fs::write(&dest, bytes).await?;
    let result = cas_upload_file(cfg, key, &dest).await;
    let _ = tokio::fs::remove_file(&dest).await;
    result
}

async fn cas_upload_file(
    cfg: &crate::config::Config,
    key: &str,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    s3::s3_cp_upload(cfg, path, key)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))
}

// ---------------------------------------------------------------------------
// preflight + upload URLs
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct AssetEntry {
    hash: Option<String>,
    size: Option<i64>,
}

#[derive(Deserialize)]
pub(crate) struct PreflightBody {
    #[serde(rename = "assetManifest")]
    asset_manifest: Option<std::collections::HashMap<String, AssetEntry>>,
}

/// LIST pages one preflight may walk under the project's asset CAS prefix;
/// 10 pages cover 10,000 assets. Past this cap, unresolved digests are
/// checked with bounded-concurrency HEADs instead of an unbounded listing.
const PREFLIGHT_ASSET_LIST_PAGES: usize = 10;
const PREFLIGHT_ASSET_LIST_PAGE_KEYS: usize = 1000;
const PREFLIGHT_ASSET_HEAD_CONCURRENCY: usize = 16;

/// Resolve which distinct requested asset digests are present in the
/// project's CAS. One paginated LIST covers the common case (stopping as soon
/// as every requested digest is found); after a page cap or a listing error,
/// remaining digests fall back to bounded-concurrency HEADs. Missing stays
/// absent from the result.
async fn present_carried_asset_digests(
    cfg: &crate::config::Config,
    app_id: &str,
    digests: &[String],
    max_pages: usize,
    page_keys: usize,
    head_concurrency: usize,
) -> std::collections::HashSet<String> {
    use futures::stream::{self, StreamExt};
    let wanted: std::collections::HashSet<String> = digests.iter().cloned().collect();
    if wanted.is_empty() {
        return wanted;
    }
    let prefix = format!("void-uploads/cas/a/{app_id}/");
    let mut found = std::collections::HashSet::new();
    let mut continuation: Option<String> = None;
    for _ in 0..max_pages.max(1) {
        if found.len() == wanted.len() {
            break;
        }
        let listed = s3::s3_list_page(
            cfg,
            &cfg.s3_bucket,
            &prefix,
            None,
            page_keys.clamp(1, 1000),
            continuation.as_deref(),
        )
        .await;
        let page = match listed {
            Ok(page) => page,
            Err(e) => {
                tracing::warn!(
                    error = %format!("{e:#}"),
                    "void CAS preflight asset list failed; falling back to HEAD"
                );
                break;
            }
        };
        for object in &page.objects {
            if let Some(digest) = object.key.strip_prefix(&prefix) {
                if wanted.contains(digest) {
                    found.insert(digest.to_string());
                }
            }
        }
        continuation = page.next;
        if continuation.is_none() {
            break;
        }
    }
    let unresolved: Vec<String> = wanted.difference(&found).cloned().collect();
    if !unresolved.is_empty() {
        let results: Vec<(String, bool)> =
            stream::iter(unresolved.into_iter().map(|digest| async move {
                let present =
                    s3::s3_object_exists(cfg, &cfg.s3_bucket, &asset_key(app_id, &digest)).await;
                (digest, present)
            }))
            .buffer_unordered(head_concurrency.max(1))
            .collect()
            .await;
        for (digest, present) in results {
            if present {
                found.insert(digest);
            }
        }
    }
    found
}

pub async fn preflight_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    AxPath(id): AxPath<String>,
    Json(body): Json<PreflightBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let manifest = body.asset_manifest.unwrap_or_default();
    let total = manifest.len();
    let active = active_asset_manifest(&state, &app.id).await;
    let mut checked: Vec<(String, bool, Option<String>)> = Vec::with_capacity(total);
    for (path, entry) in &manifest {
        let hit = active
            .as_ref()
            .and_then(|m| m.get(path))
            .and_then(|v| v.as_object());
        let same = hit.is_some_and(|obj| {
            obj.get("blake3")
                .and_then(Value::as_str)
                .or_else(|| obj.get("hash").and_then(Value::as_str))
                == entry.hash.as_deref()
                && obj.get("size").and_then(Value::as_i64) == entry.size
        });
        let digest = entry
            .hash
            .as_deref()
            .map(str::to_lowercase)
            .filter(|digest| is_hex32(digest));
        checked.push((path.clone(), same, digest));
    }
    // Deduplicate digests before probing the store: a site with many files
    // sharing content checks each digest once.
    let mut distinct: Vec<String> = checked
        .iter()
        .filter(|(_, same, _)| *same)
        .filter_map(|(_, _, digest)| digest.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    distinct.retain(|digest| !digest.is_empty());
    let present = present_carried_asset_digests(
        &state.config,
        &app.id,
        &distinct,
        PREFLIGHT_ASSET_LIST_PAGES,
        PREFLIGHT_ASSET_LIST_PAGE_KEYS,
        PREFLIGHT_ASSET_HEAD_CONCURRENCY,
    )
    .await;
    let mut needed = Vec::new();
    for (path, same, digest) in checked {
        // A carried asset whose CAS blob was collected or lost must be
        // re-uploaded: the stock CLI skips anything preflight calls cached
        // and never retries the deploy's missing-asset refusal on its own.
        let ready = same
            && digest
                .as_deref()
                .is_some_and(|digest| present.contains(digest));
        if !ready {
            needed.push(path);
        }
    }
    let skipped = total.saturating_sub(needed.len());
    (
        StatusCode::OK,
        Json(json!({ "needed": needed, "total": total, "skipped": skipped })),
    )
        .into_response()
}

async fn active_asset_manifest(state: &AppState, app_id: &str) -> Option<Value> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT asset_manifest_json FROM void_deployment_meta WHERE deployment_id = (
            SELECT serving_deployment_id FROM deployment_target
            WHERE app_id = ? AND source_ref = 'production'
        )",
    )
    .bind(app_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    row.and_then(|(raw,)| serde_json::from_str(&raw).ok())
}

#[derive(Deserialize)]
pub(crate) struct UploadAsset {
    blake3: Option<String>,
    md5: Option<String>,
    size: Option<i64>,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct UploadUrlsBody {
    assets: Option<Vec<UploadAsset>>,
}

fn validate_upload_asset(
    asset: &UploadAsset,
    index: usize,
) -> Result<(String, String, i64), String> {
    let bad = |detail: &str| format!("invalid assets[{index}]: {detail}");
    let blake3 = asset
        .blake3
        .as_deref()
        .filter(|s| is_hex32(s))
        .ok_or_else(|| bad("blake3 must be 32 lowercase hex characters"))?;
    let md5 = asset
        .md5
        .as_deref()
        .filter(|s| is_hex32(s))
        .ok_or_else(|| bad("md5 must be 32 lowercase hex characters"))?;
    let size = asset
        .size
        .filter(|s| *s >= 0)
        .ok_or_else(|| bad("size must be a non-negative integer"))?;
    if size as u64 > MAX_ASSET_BYTES {
        return Err(bad(&format!(
            "size must not exceed {} MiB",
            MAX_ASSET_BYTES / 1024 / 1024
        )));
    }
    if asset
        .content_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return Err(bad("contentType must be a non-empty string"));
    }
    Ok((blake3.to_lowercase(), md5.to_lowercase(), size))
}

pub async fn upload_urls_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    Json(body): Json<UploadUrlsBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let assets = body.assets.unwrap_or_default();
    if assets.len() > MAX_UPLOAD_URLS_BATCH {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            format!("at most {MAX_UPLOAD_URLS_BATCH} assets per batch"),
        );
    }
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    // Expired upload rows never accumulate: every batch mints prune them.
    let now = now_iso();
    let _ = sqlx::query("DELETE FROM void_upload WHERE expires_at <= ?")
        .bind(&now)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query("DELETE FROM void_worker_store_staging WHERE expires_at <= ?")
        .bind(&now)
        .execute(&state.pool)
        .await;
    let origin = super::discovery::api_origin(
        &state.config,
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost"),
    );
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(UPLOAD_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut urls = serde_json::Map::new();
    for (index, asset) in assets.iter().enumerate() {
        let (blake3, md5, size) = match validate_upload_asset(asset, index) {
            Ok(valid) => valid,
            Err(detail) => return err(StatusCode::BAD_REQUEST, "invalid_request", detail),
        };
        let token = hex32_token("vu_a");
        if sqlx::query(
            "INSERT INTO void_upload (token_digest, project_id, kind, staging_id, name, blake3, md5, size, created_at, expires_at) \
             VALUES (?, ?, 'asset', '', ?, ?, ?, ?, ?, ?)",
        )
        .bind(digest(&token))
        .bind(&app.id)
        .bind(&blake3)
        .bind(&blake3)
        .bind(&md5)
        .bind(size)
        .bind(&now)
        .bind(&expires)
        .execute(&state.pool)
        .await
        .is_err()
        {
            return err(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", "authority unavailable".into());
        }
        urls.insert(
            blake3,
            json!({ "url": format!("{origin}/void-upload/asset/{token}"), "headers": {} }),
        );
    }
    (StatusCode::OK, Json(json!({ "urls": urls }))).into_response()
}

#[derive(Deserialize, Clone)]
pub(crate) struct WorkerModule {
    name: Option<String>,
    size: Option<i64>,
    sha256: Option<String>,
    /// `void` 1.15 store uploads sign the module's MD5 into the upload.
    md5: Option<String>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct OriginalSourcesUpload {
    size: Option<i64>,
    sha256: Option<String>,
    md5: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WorkerUploadBody {
    modules: Option<Vec<WorkerModule>>,
    store: Option<bool>,
    #[serde(rename = "originalSources")]
    original_sources: Option<OriginalSourcesUpload>,
}

/// The deployment's original sources are never part of the Worker bundle; the
/// CLI sends them with `store: true` for security scans. Bound them like one
/// Worker's code so an anonymous deploy token cannot request an unbounded PUT.
const MAX_ORIGINAL_SOURCES_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn worker_key(project_id: &str, sha256: &str) -> String {
    format!("void-uploads/cas/w/{project_id}/{sha256}")
}

pub(super) fn legacy_worker_key(sha256: &str) -> String {
    format!("void-uploads/cas/w/{sha256}")
}

fn validate_original_sources(
    size: Option<i64>,
    sha256: Option<&str>,
) -> Result<(String, i64), String> {
    let sha256 = sha256
        .filter(|s| is_sha256(s))
        .ok_or_else(|| "originalSources.sha256 must be 64 lowercase hex characters".to_string())?
        .to_lowercase();
    let size = size
        .filter(|s| *s >= 0)
        .ok_or_else(|| "originalSources.size must be a non-negative integer".to_string())?;
    if size as u64 > MAX_ORIGINAL_SOURCES_BYTES {
        return Err(format!(
            "originalSources.size must not exceed {} MiB",
            MAX_ORIGINAL_SOURCES_BYTES / 1024 / 1024
        ));
    }
    Ok((sha256, size))
}

fn module_name_error(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("must not be empty");
    }
    if name.bytes().any(|b| b.is_ascii_control()) {
        return Some("must not contain control characters");
    }
    if name.contains('\\') {
        return Some("must use forward slashes");
    }
    if name.starts_with('/') {
        return Some("must be a relative path");
    }
    if name
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == ".." || s == ".git")
    {
        return Some("must not contain empty, \".\", \"..\" or \".git\" path segments");
    }
    // The staged tree's own config: a module named `wrangler.json(c)` would
    // land on top of the generated config and bypass every manifest
    // refusal (sandbox, workflows, services, containers).
    if name.eq_ignore_ascii_case("wrangler.json") || name.eq_ignore_ascii_case("wrangler.jsonc") {
        return Some("is reserved");
    }
    if name.eq_ignore_ascii_case("metadata") {
        return Some("is reserved");
    }
    // The staged default sandbox recipe (stack spec §14 slice 2): the driver
    // writes it beside the generated config, so a module under this name
    // would replace the pinned image with tenant bytes.
    if name.eq_ignore_ascii_case(super::manifest::SANDBOX_DEFAULT_DOCKERFILE_NAME) {
        return Some("is reserved");
    }
    let lower = name.to_lowercase();
    if !(lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
        || lower.ends_with(".wasm")
        || lower.ends_with(".map")
        || lower.ends_with(".txt")
        || lower.ends_with(".json"))
    {
        return Some("must end in .js, .mjs, .cjs, .wasm, .map, .txt or .json");
    }
    None
}

pub async fn worker_upload_urls_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    Json(body): Json<WorkerUploadBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let WorkerUploadBody {
        modules,
        store,
        original_sources,
    } = body;
    let store = store.unwrap_or(false);
    let modules = modules.unwrap_or_default();
    if modules.is_empty() || modules.len() > MAX_UPLOAD_URLS_BATCH {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("modules must be an array of 1 to {MAX_UPLOAD_URLS_BATCH} modules"),
        );
    }
    if !store && original_sources.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "originalSources requires store: true".into(),
        );
    }
    let mut seen = std::collections::HashSet::new();
    let mut code_bytes: u64 = 0;
    // (name, size, sha256, md5) validated in request order.
    let mut validated: Vec<(String, i64, String, String)> = Vec::with_capacity(modules.len());
    for (index, module) in modules.iter().enumerate() {
        let name = module.name.as_deref().unwrap_or("");
        if let Some(problem) = module_name_error(name) {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("modules[{index}].name {name:?} {problem}"),
            );
        }
        if !seen.insert(name.to_string()) {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("modules[{index}].name {name:?} is listed twice"),
            );
        }
        let size = module.size.unwrap_or(-1);
        if size < 0 {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("modules[{index}].size must be a non-negative integer"),
            );
        }
        let sha256 = match module.sha256.as_deref().filter(|s| is_sha256(s)) {
            Some(sha) => sha.to_lowercase(),
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("modules[{index}].sha256 must be 64 lowercase hex characters"),
                );
            }
        };
        let md5 = if store {
            match module.md5.as_deref().filter(|s| is_hex32(s)) {
                Some(md5) => md5.to_lowercase(),
                None => {
                    return err(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        format!("modules[{index}].md5 must be 32 lowercase hex characters"),
                    );
                }
            }
        } else {
            String::new()
        };
        // Source maps count toward the cap too: uncapped `.map` uploads
        // are the same memory/disk exhaustion vector as code.
        code_bytes = code_bytes.saturating_add(size as u64);
        validated.push((name.to_string(), size, sha256, md5));
    }
    let original = match original_sources.as_ref() {
        Some(orig) => {
            let (sha256, size) = match validate_original_sources(orig.size, orig.sha256.as_deref())
            {
                Ok(valid) => valid,
                Err(detail) => return err(StatusCode::BAD_REQUEST, "invalid_request", detail),
            };
            if orig.md5.as_deref().filter(|s| is_hex32(s)).is_none() {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "originalSources.md5 must be 32 lowercase hex characters".into(),
                );
            }
            Some((
                sha256,
                size,
                orig.md5.clone().unwrap_or_default().to_lowercase(),
            ))
        }
        None => None,
    };
    // Original sources share the per-batch wire limit with Worker modules.
    code_bytes = code_bytes.saturating_add(
        original
            .as_ref()
            .map(|(_, size, _)| *size as u64)
            .unwrap_or(0),
    );
    if code_bytes > MAX_WORKER_CODE_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": "worker_too_large",
                "message": format!("The Worker and its original sources are {} MiB, and this platform allows 64 MiB.", code_bytes / 1024 / 1024),
            })),
        )
            .into_response();
    }
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    // The staging id must be a UUID: the CLI validates `workerInput.id`
    // against the UUID shape when it finalizes.
    let staging_id = crate::models::new_id();
    let now = now_iso();
    let _ = sqlx::query("DELETE FROM void_upload WHERE expires_at <= ?")
        .bind(&now)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query("DELETE FROM void_worker_store_staging WHERE expires_at <= ?")
        .bind(&now)
        .execute(&state.pool)
        .await;
    let origin = super::discovery::api_origin(
        &state.config,
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost"),
    );
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(UPLOAD_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    if store {
        // Project-scoped content-addressed module store: one upload URL per
        // distinct hash this project's store does not already hold. The
        // original-sources blob lives in the same project store, never as a
        // Worker module. The staging row proves this batch id belongs to the
        // project even when every hash is already stored (uploads: {}).
        if sqlx::query(
            "INSERT INTO void_worker_store_staging (staging_id, project_id, created_at, expires_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&staging_id)
        .bind(&app.id)
        .bind(&now)
        .bind(&expires)
        .execute(&state.pool)
        .await
        .is_err()
        {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
        let mut queued: Vec<(String, String, String, i64)> = Vec::new();
        let mut queued_hashes = std::collections::HashSet::new();
        for (name, size, sha256, md5) in &validated {
            if queued_hashes.insert(sha256.clone()) {
                queued.push((sha256.clone(), name.clone(), md5.clone(), *size));
            }
        }
        if let Some((sha256, size, md5)) = &original {
            if queued_hashes.insert(sha256.clone()) {
                queued.push((
                    sha256.clone(),
                    "original sources".to_string(),
                    md5.clone(),
                    *size,
                ));
            }
        }
        let mut uploads = serde_json::Map::new();
        for (sha256, name, md5, size) in queued {
            if cas_has(&state.config, &worker_key(&app.id, &sha256)).await {
                continue;
            }
            let token = hex32_token("vu_w");
            if sqlx::query(
                "INSERT INTO void_upload (token_digest, project_id, kind, store, staging_id, name, md5, sha256, size, created_at, expires_at) \
                 VALUES (?, ?, 'worker', 1, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(digest(&token))
            .bind(&app.id)
            .bind(&staging_id)
            .bind(&name)
            .bind(&md5)
            .bind(&sha256)
            .bind(size)
            .bind(&now)
            .bind(&expires)
            .execute(&state.pool)
            .await
            .is_err()
            {
                return err(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", "authority unavailable".into());
            }
            uploads.insert(
                sha256,
                json!({ "url": format!("{origin}/void-upload/worker/{token}"), "headers": {} }),
            );
        }
        return (
            StatusCode::OK,
            Json(json!({ "id": staging_id, "uploads": uploads })),
        )
            .into_response();
    }
    // Legacy per-module upload (void <= 1.14): one URL per declared module, in
    // request order.
    let mut urls = Vec::new();
    for (name, size, sha256, _md5) in &validated {
        let token = hex32_token("vu_w");
        if sqlx::query(
            "INSERT INTO void_upload (token_digest, project_id, kind, staging_id, name, sha256, size, created_at, expires_at) \
             VALUES (?, ?, 'worker', ?, ?, ?, ?, ?, ?)",
        )
        .bind(digest(&token))
        .bind(&app.id)
        .bind(&staging_id)
        .bind(name)
        .bind(sha256)
        .bind(size)
        .bind(&now)
        .bind(&expires)
        .execute(&state.pool)
        .await
        .is_err()
        {
            return err(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", "authority unavailable".into());
        }
        urls.push(json!({ "url": format!("{origin}/void-upload/worker/{token}"), "headers": {} }));
    }
    (
        StatusCode::OK,
        Json(json!({ "id": staging_id, "urls": urls })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// upload PUTs (public router: the token in the path is the credential)
// ---------------------------------------------------------------------------

struct UploadExpectation {
    project_id: String,
    store: bool,
    blake3: Option<String>,
    md5: Option<String>,
    sha256: Option<String>,
    size: i64,
}
/// One upload URL row: the declared digest/size the PUT must reproduce.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
type UploadRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    i64,
);

async fn take_expectation(
    pool: &sqlx::SqlitePool,
    token: &str,
    kind: &str,
) -> Result<UploadExpectation, StatusCode> {
    let row: Option<UploadRow> = sqlx::query_as(
        "SELECT project_id, kind, staging_id, name, blake3, md5, sha256, size, received, store \
         FROM void_upload WHERE token_digest = ? AND kind = ? AND expires_at > ?",
    )
    .bind(digest(token))
    .bind(kind)
    .bind(now_iso())
    .fetch_optional(pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some((project_id, _kind, _staging_id, _name, blake3, md5, sha256, size, received, store)) =
        row
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    if received != 0 {
        return Err(StatusCode::GONE);
    }
    Ok(UploadExpectation {
        project_id,
        store: store != 0,
        blake3,
        md5,
        sha256,
        size,
    })
}

/// Digest/size checks, CAS write, and the single-use mark for one uploaded
/// body. The body is streamed to a scratch file while it is hashed, so the
/// runner never holds a whole upload in memory.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
async fn receive_streamed(
    state: &AppState,
    token: &str,
    kind: &str,
    exp: &UploadExpectation,
    body: axum::body::Body,
) -> Result<(), axum::response::Response> {
    let dest = std::env::temp_dir().join(format!(
        "void-upload-{}-{}.bin",
        digest(token),
        crate::models::new_id()
    ));
    let result = stream_and_store(state, token, kind, exp, body, &dest).await;
    let _ = tokio::fs::remove_file(&dest).await;
    result
}

#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
async fn stream_and_store(
    state: &AppState,
    token: &str,
    kind: &str,
    exp: &UploadExpectation,
    body: axum::body::Body,
    dest: &std::path::Path,
) -> Result<(), axum::response::Response> {
    use futures::StreamExt as _;
    use sha2::{Digest as _, Sha256};
    use tokio::io::AsyncWriteExt as _;

    let mut file = match tokio::fs::File::create(dest).await {
        Ok(file) => file,
        Err(e) => {
            tracing::error!(error = %e, "void upload scratch create failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "store unavailable".into(),
            ));
        }
    };
    let limit = (exp.size.max(0) as u64 + 1024 * 1024).min(MAX_ASSET_BYTES + 1024 * 1024);
    let mut md5 = md5::Context::new();
    let mut sha256 = Sha256::new();
    let mut total: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(_) => {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "uploaded bytes could not be read".into(),
                ));
            }
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > limit {
            return Err(err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request",
                "uploaded bytes exceed the declared size".into(),
            ));
        }
        md5.consume(&chunk);
        sha256.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            tracing::error!(error = %e, "void upload scratch write failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "store unavailable".into(),
            ));
        }
    }
    if let Err(e) = file.flush().await {
        tracing::error!(error = %e, "void upload scratch flush failed");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "store unavailable".into(),
        ));
    }
    drop(file);

    let received_md5 = format!("{:x}", md5.finalize());
    let received_sha256 = super::hex(sha256.finalize().as_slice());
    let size_ok = total as i64 == exp.size;
    let (key, received_digest) = if kind == "asset" {
        // Size + MD5 are raw-content digests, rechecked here; a mismatch
        // keeps the URL unspent so the CLI can retry the PUT. The `blake3`
        // label is NOT a raw-content hash (it is BLAKE3 over
        // `base64(content) + ext`), so it is checked at finalize in
        // `drive_upload`, where the asset path — and hence the ext — is
        // known. Keys stay project-scoped regardless.
        if !size_ok || Some(received_md5.as_str()) != exp.md5.as_deref() {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "uploaded bytes do not match the declared size or digest".into(),
            ));
        }
        (
            asset_key(&exp.project_id, exp.blake3.as_deref().unwrap_or("")),
            received_md5,
        )
    } else {
        // Store uploads declare both SHA-256 and MD5; legacy uploads only
        // SHA-256. Every declared digest must match, and the byte count must
        // equal the declared size.
        let md5_matches = exp
            .md5
            .as_deref()
            .filter(|declared| !declared.is_empty())
            .is_none_or(|declared| declared == received_md5);
        if !size_ok || Some(received_sha256.clone()) != exp.sha256 || !md5_matches {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "uploaded bytes do not match the declared size or digest".into(),
            ));
        }
        let sha256 = exp.sha256.as_deref().unwrap_or("");
        let key = if exp.store {
            worker_key(&exp.project_id, sha256)
        } else {
            legacy_worker_key(sha256)
        };
        (key, received_sha256)
    };
    // Serialize the write and its received-mark with the GC's final
    // check-and-delete for this key: if the GC wins the lock first, this PUT
    // lands fresh bytes after the delete; if this PUT wins, its unexpired
    // upload row makes the GC skip the key.
    let _cas_guard = super::cas_gc::lock_cas_key(&key).await;
    if let Err(e) = cas_upload_file(&state.config, &key, dest).await {
        tracing::error!(error = %e, key = %key, "void CAS write failed");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "store unavailable".into(),
        ));
    }
    let marked = if kind == "asset" {
        sqlx::query("UPDATE void_upload SET received = 1, received_size = ?, received_md5 = ? WHERE token_digest = ? AND received = 0")
            .bind(total as i64).bind(&received_digest).bind(digest(token))
    } else {
        sqlx::query("UPDATE void_upload SET received = 1, received_size = ?, received_sha256 = ? WHERE token_digest = ? AND received = 0")
            .bind(total as i64).bind(&received_digest).bind(digest(token))
    }
    .execute(&state.pool)
    .await;
    match marked {
        Ok(hit) if hit.rows_affected() == 1 => Ok(()),
        _ => Err(err(
            StatusCode::GONE,
            "gone",
            "upload URL already spent".into(),
        )),
    }
}

/// Token-first PUT: the upload token is looked up *before* a byte of the
/// body is read, and the body is streamed to a scratch file while bounded
/// by the declared size (1 MiB of framing slack, never more than the asset
/// cap + slack even if the row predates the declared-size cap). Anonymous
/// callers can no longer buffer 64 MiB per request before any check runs,
/// and an upload never allocates the whole body in memory.
async fn put_bounded(
    state: &AppState,
    token: &str,
    kind: &str,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let exp = match take_expectation(&state.pool, token, kind).await {
        Ok(exp) => exp,
        Err(StatusCode::GONE) => {
            return err(StatusCode::GONE, "gone", "upload URL already spent".into());
        }
        Err(StatusCode::SERVICE_UNAVAILABLE) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
        Err(_) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "unknown or expired upload URL".into(),
            );
        }
    };
    match receive_streamed(state, token, kind, &exp, request.into_body()).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(res) => res,
    }
}

pub async fn put_asset_handler(
    State(state): State<AppState>,
    AxPath(token): AxPath<String>,
    request: axum::extract::Request,
) -> impl IntoResponse {
    put_bounded(&state, token.trim(), "asset", request).await
}

pub async fn put_worker_handler(
    State(state): State<AppState>,
    AxPath(token): AxPath<String>,
    request: axum::extract::Request,
) -> impl IntoResponse {
    put_bounded(&state, token.trim(), "worker", request).await
}

// ---------------------------------------------------------------------------
// finalize: manifest-only deploy
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[allow(dead_code)] // frozen wire body: the deploy POST sends these fields; the resolver reads a subset
pub(crate) struct DeployPayload {
    manifest: Option<Value>,
    #[serde(rename = "assetManifest")]
    asset_manifest: Option<std::collections::HashMap<String, Value>>,
    #[serde(rename = "workerFiles")]
    worker_files: Option<std::collections::HashMap<String, String>>,
    #[serde(rename = "workerInput")]
    worker_input: Option<WorkerInputRef>,
    source: Option<String>,
    commit: Option<String>,
    #[serde(rename = "repositoryUrl")]
    repository_url: Option<String>,
    #[serde(rename = "commitUrl")]
    commit_url: Option<String>,
    #[serde(rename = "gitRef")]
    git_ref: Option<String>,
    preflight: Option<String>,
    #[serde(rename = "securityPackages")]
    security_packages: Option<Value>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct WorkerOriginalSourcesRef {
    size: Option<i64>,
    sha256: Option<String>,
}

#[derive(Deserialize, Clone)]
pub(crate) struct WorkerInputRef {
    id: Option<String>,
    modules: Option<Vec<WorkerModule>>,
    store: Option<bool>,
    #[serde(rename = "originalSources")]
    original_sources: Option<WorkerOriginalSourcesRef>,
}

/// Original sources retained with a deployment, separately from its Worker
/// modules: the blob lives in the project's module store keyed by `sha256`.
#[derive(Clone)]
pub(super) struct StagedOriginalSources {
    pub(super) sha256: String,
    pub(super) size: i64,
}

/// The staged upload: every module's bytes, verified against its digest.
struct StagedWorker {
    modules: Vec<(String, Vec<u8>)>,
    original_sources: Option<StagedOriginalSources>,
    /// CAS object keys this deployment references (worker modules and
    /// original sources, or legacy global module keys). Pinned by
    /// `resolve_worker` until the deployment's blob rows are recorded.
    cas_keys: Vec<String>,
}

/// The CLI's 1.15 retry shape: admission found stored modules missing, so it
/// uploads the named hashes again once and resubmits.
fn worker_modules_missing_response(missing: &[String]) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "worker_modules_missing",
            "message": format!(
                "{} Worker module{} are no longer stored. Upload them again.",
                missing.len(),
                if missing.len() == 1 { "" } else { "s" }
            ),
            "missing": missing,
        })),
    )
        .into_response()
}

#[allow(clippy::result_large_err)]
fn verify_uploaded_bytes(
    label: &str,
    sha256: &str,
    size: i64,
    bytes: &[u8],
) -> Result<(), axum::response::Response> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = super::hex(hasher.finalize().as_slice());
    if actual != sha256 || bytes.len() as i64 != size {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
            format!("{label} changed after upload; re-run the upload step"),
        ));
    }
    Ok(())
}

async fn store_missing_hashes(
    state: &AppState,
    project_id: &str,
    hashes: &[String],
) -> Vec<String> {
    let mut missing = Vec::new();
    let mut checked = std::collections::HashSet::new();
    for sha256 in hashes {
        if !checked.insert(sha256.clone()) {
            continue;
        }
        if !cas_has(&state.config, &worker_key(project_id, sha256)).await {
            missing.push(sha256.clone());
        }
    }
    missing
}

#[allow(clippy::result_large_err)]
async fn read_store_cas(
    state: &AppState,
    project_id: &str,
    sha256: &str,
    declared: &[String],
) -> Result<Vec<u8>, axum::response::Response> {
    match cas_read(&state.config, &worker_key(project_id, sha256)).await {
        Ok(bytes) => Ok(bytes),
        Err(e) => {
            tracing::error!(error = %e, "void CAS read failed");
            // The blob can vanish between the presence check and the read;
            // the CLI only retries on the 409 missing response, so re-check
            // every declared hash instead of surfacing a terminal 503.
            let missing = store_missing_hashes(state, project_id, declared).await;
            if !missing.is_empty() {
                Err(worker_modules_missing_response(&missing))
            } else {
                Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "store unavailable".into(),
                ))
            }
        }
    }
}

#[allow(clippy::result_large_err)]
async fn read_legacy_cas(
    state: &AppState,
    sha256: &str,
) -> Result<Vec<u8>, axum::response::Response> {
    cas_read(&state.config, &legacy_worker_key(sha256))
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "void CAS read failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "store unavailable".into(),
            )
        })
}

pub(super) fn refusal_response(refusal: &Refusal) -> axum::response::Response {
    use axum::response::IntoResponse;
    (refusal.status(), axum::Json(refusal.body())).into_response()
}
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
async fn resolve_worker(
    state: &AppState,
    app_id: &str,
    payload: &DeployPayload,
    pin_owner: &str,
) -> Result<StagedWorker, axum::response::Response> {
    let bad = |detail: String| err(StatusCode::BAD_REQUEST, "invalid_manifest", detail);
    // Workerless deploys (`type: static/spa`) carry no Worker modules: the
    // asset manifest alone finalizes. A Worker beside a static manifest is
    // refused (it has nowhere to run) rather than silently dropped.
    let workerless = payload.manifest.as_ref().is_some_and(|m| {
        matches!(
            m.get("type").and_then(Value::as_str),
            Some("static" | "spa")
        )
    });
    if workerless {
        if payload.worker_files.is_some() || payload.worker_input.is_some() {
            return Err(bad(
                "static/spa deployments carry no Worker; deploy without worker modules".into(),
            ));
        }
        return Ok(StagedWorker {
            modules: Vec::new(),
            original_sources: None,
            cas_keys: Vec::new(),
        });
    }
    match (&payload.worker_files, &payload.worker_input) {
        (Some(_), Some(_)) => Err(bad(
            "workerFiles and workerInput are mutually exclusive".into()
        )),
        (None, None) => Err(bad("a Worker is required: upload modules first".into())),
        (Some(files), None) => {
            if files.is_empty() {
                return Err(bad("workerFiles must not be empty".into()));
            }
            let mut seen = std::collections::HashSet::new();
            let mut modules = Vec::new();
            let mut code_bytes: u64 = 0;
            for (name, b64) in files {
                if let Some(problem) = module_name_error(name) {
                    return Err(bad(format!("workerFiles entry {name:?} {problem}")));
                }
                if !seen.insert(name.clone()) {
                    return Err(bad(format!("workerFiles entry {name:?} is listed twice")));
                }
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|_| bad(format!("workerFiles entry {name:?} is not valid base64")))?;
                code_bytes = code_bytes.saturating_add(bytes.len() as u64);
                modules.push((name.clone(), bytes));
            }
            if code_bytes > MAX_WORKER_CODE_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({ "error": "worker_too_large", "message": "The Worker exceeds this platform's 64 MiB code limit." })),
                )
                    .into_response());
            }
            // A fresh random staging directory per deploy: two concurrent
            // deploys never share one temp tree and mix files.
            Ok(StagedWorker {
                modules,
                original_sources: None,
                cas_keys: Vec::new(),
            })
        }
        (None, Some(input)) => {
            let id = input.id.clone().unwrap_or_default();
            if uuid::Uuid::parse_str(&id).is_err() {
                return Err(bad(
                    "workerInput.id must be the id returned by /deploy/worker-upload-urls".into(),
                ));
            }
            let declared = input.modules.clone().unwrap_or_default();
            if declared.is_empty() || declared.len() > MAX_UPLOAD_URLS_BATCH {
                return Err(bad(format!(
                    "workerInput.modules must be an array of 1 to {MAX_UPLOAD_URLS_BATCH} modules"
                )));
            }
            let store = input.store == Some(true);
            if !store && input.original_sources.is_some() {
                return Err(bad(
                    "originalSources requires workerInput.store: true".into()
                ));
            }
            if store {
                let mut normalized: Vec<(String, String, i64)> = Vec::with_capacity(declared.len());
                let mut seen = std::collections::HashSet::new();
                let mut code_bytes: u64 = 0;
                for (index, module) in declared.iter().enumerate() {
                    let name = module.name.clone().unwrap_or_default();
                    if let Some(problem) = module_name_error(&name) {
                        return Err(bad(format!(
                            "workerInput.modules[{index}].name {name:?} {problem}"
                        )));
                    }
                    if !seen.insert(name.clone()) {
                        return Err(bad(format!(
                            "workerInput.modules[{index}].name {name:?} is listed twice"
                        )));
                    }
                    let sha256 = module.sha256.clone().unwrap_or_default().to_lowercase();
                    if !is_sha256(&sha256) {
                        return Err(bad(format!(
                            "workerInput.modules[{index}].sha256 must be 64 lowercase hex characters"
                        )));
                    }
                    let size = module.size.unwrap_or(-1);
                    if size < 0 {
                        return Err(bad(format!(
                            "workerInput.modules[{index}].size must be a non-negative integer"
                        )));
                    }
                    code_bytes = code_bytes.saturating_add(size as u64);
                    normalized.push((name, sha256, size));
                }
                let original = match input.original_sources.as_ref() {
                    Some(orig) => {
                        let (sha256, size) =
                            match validate_original_sources(orig.size, orig.sha256.as_deref()) {
                                Ok(valid) => valid,
                                Err(detail) => return Err(bad(detail)),
                            };
                        Some((sha256, size))
                    }
                    None => None,
                };
                code_bytes = code_bytes
                    .saturating_add(original.as_ref().map(|(_, size)| *size as u64).unwrap_or(0));
                if code_bytes > MAX_WORKER_CODE_BYTES {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        Json(json!({
                            "error": "worker_too_large",
                            "message": "The Worker and its original sources exceed this platform's 64 MiB code limit.",
                        })),
                    )
                        .into_response());
                }
                // A store batch id must belong to this project's live staging
                // row: an arbitrary UUID or another project's id is refused
                // even when the declared hashes are already in this project's
                // store.
                let staged: Option<(i64,)> = sqlx::query_as(
                    "SELECT 1 FROM void_worker_store_staging \
                     WHERE staging_id = ? AND project_id = ? AND expires_at > ?",
                )
                .bind(&id)
                .bind(app_id)
                .bind(now_iso())
                .fetch_optional(&state.pool)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "void store staging lookup failed");
                    err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "temporarily_unavailable",
                        "authority unavailable".into(),
                    )
                })?;
                if staged.is_none() {
                    return Err(bad(
                        "workerInput.id must be the id returned by this project's /deploy/worker-upload-urls"
                            .into(),
                    ));
                }
                let mut declared_hashes: Vec<String> = Vec::new();
                let mut checked = std::collections::HashSet::new();
                for sha256 in normalized
                    .iter()
                    .map(|(_, sha256, _)| sha256.clone())
                    .chain(original.iter().map(|(sha256, _)| sha256.clone()))
                {
                    if checked.insert(sha256.clone()) {
                        declared_hashes.push(sha256);
                    }
                }
                let cas_keys: Vec<String> = declared_hashes
                    .iter()
                    .map(|sha256| worker_key(app_id, sha256))
                    .collect();
                // Pin before the existence check and byte reads so a
                // concurrent CAS GC neither deletes an already-stored hash
                // this batch found nor a freshly staged one.
                super::cas_gc::pin_cas_keys(&state.pool, pin_owner, &cas_keys)
                    .await
                    .map_err(|e| {
                        tracing::error!(error = %e, "void CAS pin failed");
                        err(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "temporarily_unavailable",
                            "authority unavailable".into(),
                        )
                    })?;
                // Check the whole project store before reading any bytes: a
                // module lost between upload and admission returns the CLI's
                // retry shape naming every missing hash (original sources
                // included).
                let missing = store_missing_hashes(state, app_id, &declared_hashes).await;
                if !missing.is_empty() {
                    return Err(worker_modules_missing_response(&missing));
                }
                let mut modules = Vec::with_capacity(normalized.len());
                for (name, sha256, size) in normalized {
                    let bytes = read_store_cas(state, app_id, &sha256, &declared_hashes).await?;
                    verify_uploaded_bytes(
                        &format!("worker module {name:?}"),
                        &sha256,
                        size,
                        &bytes,
                    )?;
                    modules.push((name, bytes));
                }
                let original_sources = match original {
                    Some((sha256, size)) => {
                        let bytes =
                            read_store_cas(state, app_id, &sha256, &declared_hashes).await?;
                        verify_uploaded_bytes("original sources", &sha256, size, &bytes)?;
                        Some(StagedOriginalSources { sha256, size })
                    }
                    None => None,
                };
                return Ok(StagedWorker {
                    modules,
                    original_sources,
                    cas_keys,
                });
            }
            // The modules must be the rows this upload batch minted: every
            // declared module matches a received row for this staging id and
            // project, so `workerInput.id` cannot borrow another deploy's
            // bytes out of the global content store.
            let uploaded: std::collections::HashMap<String, (String, i64)> =
                sqlx::query_as::<_, (String, Option<String>, i64)>(
                    "SELECT name, sha256, size FROM void_upload WHERE staging_id = ? AND project_id = ? \
                     AND kind = 'worker' AND received = 1 AND expires_at > ?",
                )
                .bind(&id)
                .bind(app_id)
                .bind(now_iso())
                .fetch_all(&state.pool)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "void upload lookup failed");
                    err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "temporarily_unavailable",
                        "authority unavailable".into(),
                    )
                })?
                .into_iter()
                .filter_map(|(name, sha, size)| sha.map(|sha| (name, (sha, size))))
                .collect();
            let cas_keys: Vec<String> = declared
                .iter()
                .filter_map(|module| module.sha256.as_deref())
                .filter(|sha| is_sha256(sha))
                .map(|sha| legacy_worker_key(&sha.to_lowercase()))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            super::cas_gc::pin_cas_keys(&state.pool, pin_owner, &cas_keys)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "void CAS pin failed");
                    err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "temporarily_unavailable",
                        "authority unavailable".into(),
                    )
                })?;
            let mut seen = std::collections::HashSet::new();
            let mut modules = Vec::new();
            for (index, module) in declared.iter().enumerate() {
                let name = module.name.clone().unwrap_or_default();
                if let Some(problem) = module_name_error(&name) {
                    return Err(bad(format!(
                        "workerInput.modules[{index}].name {name:?} {problem}"
                    )));
                }
                if !seen.insert(name.clone()) {
                    return Err(bad(format!(
                        "workerInput.modules[{index}].name {name:?} is listed twice"
                    )));
                }
                let sha256 = module.sha256.clone().unwrap_or_default().to_lowercase();
                if !is_sha256(&sha256) {
                    return Err(bad(format!(
                        "workerInput.modules[{index}].sha256 must be 64 lowercase hex characters"
                    )));
                }
                match uploaded.get(&name) {
                    Some((row_sha, row_size))
                        if row_sha == &sha256 && *row_size == module.size.unwrap_or(-1) => {}
                    _ => {
                        return Err(bad(format!(
                            "worker module {name:?} was never uploaded; re-run the upload step"
                        )));
                    }
                }
                let key = legacy_worker_key(&sha256);
                if !cas_has(&state.config, &key).await {
                    return Err(bad(format!(
                        "worker module {name:?} was never uploaded; re-run the upload step"
                    )));
                }
                let bytes = read_legacy_cas(state, &sha256).await?;
                // Re-hash: the store key names the expected bytes, but the
                // declared size is client input — only the digest proves the
                // bytes are the uploaded module.
                verify_uploaded_bytes(
                    &format!("worker module {name:?}"),
                    &sha256,
                    module.size.unwrap_or(-1),
                    &bytes,
                )?;
                modules.push((name, bytes));
            }
            Ok(StagedWorker {
                modules,
                original_sources: None,
                cas_keys,
            })
        }
    }
}

/// The CLI's contract: `x-void-deploy-idempotency-key` replays the earlier
/// receipt instead of starting a second deployment.
async fn idempotent_receipt(state: &AppState, app_id: &str, headers: &HeaderMap) -> Option<String> {
    let key = headers
        .get("x-void-deploy-idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())?;
    sqlx::query_as::<_, (String,)>(
        "SELECT deployment_id FROM deployment_idempotency WHERE project_id = ? AND idem_key = ?",
    )
    .bind(app_id)
    .bind(key)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None)
    .map(|(id,)| id)
}
/// Whether the install's public edge upgrades HTTP itself: an https origin
/// with Caddy automatic HTTPS (Caddy 308s port 80 itself, pinned by the
/// Caddyfile tests) or tunnel ingress in front of that origin. Plain HTTP
/// never reaches the fleet then, so `alwaysUseHttps: true` is safe to
/// accept; any other install refuses it instead of shipping a worker
/// upgrade loop.
pub(super) fn edge_enforces_https(cfg: &crate::config::Config) -> bool {
    cfg.public_api_origin().starts_with("https://") && (cfg.auto_https || cfg.tunnel_ingress)
}

pub async fn deploy_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    Json(payload): Json<DeployPayload>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(e) = crate::service::fence::require_writable(&state.pool, &app.id).await {
        return e.into_response();
    }
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    // Idempotency first: a retried POST (same key) replays the receipt.
    if let Some(receipt) = idempotent_receipt(&state, &app.id, &headers).await {
        return stream_existing(state, app, receipt).await;
    }
    let Some(manifest) = payload.manifest.clone() else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
            "manifest is required and must be an object".into(),
        );
    };
    if manifest.to_string().len() > MAX_MANIFEST_JSON_BYTES {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
            format!(
                "manifest exceeds this platform's {} KiB limit",
                MAX_MANIFEST_JSON_BYTES / 1024
            ),
        );
    }
    let validated = match validate_manifest_with_capabilities(
        &manifest,
        edge_enforces_https(&state.config),
        !state.config.sandbox_disabled,
        state.config.void_proxy.email_enabled(),
        state.config.void_proxy.ai_enabled(),
    ) {
        Ok(validated) => validated,
        Err(refusal) => return refusal_response(&refusal),
    };
    // Eligibility before payload shape: a deploy to a non-Void (git-sourced)
    // project is refused no matter how complete the upload is.
    match super::drive::is_void_project(&state.pool, &app.id).await {
        Ok(true) => {}
        Ok(false) => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "void deploy targets a Void-created project; this project was created from git, so push there or create a Void project".into(),
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "void project check failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    }
    let pin_owner = crate::models::new_id();
    let staged = match resolve_worker(&state, &app.id, &payload, &pin_owner).await {
        Ok(staged) => staged,
        Err(res) => return res,
    };
    let mut pinned_keys = staged.cas_keys.clone();
    // The entry the pipeline boots: `workerMain` or the Void default. A
    // workerless deploy has no modules, so there is no entry to resolve.
    let workerless = matches!(super::manifest::manifest_type(&manifest), "static" | "spa");
    let entry = if workerless {
        String::new()
    } else {
        manifest
            .get("workerMain")
            .and_then(Value::as_str)
            .unwrap_or("index.js")
            .to_string()
    };
    if !workerless && !staged.modules.iter().any(|(name, _)| name == &entry) {
        super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
            format!("workerFiles must include the main module {entry:?}"),
        );
    }
    // Asset bytes: uploaded now, or carried from the active deployment
    // (preflight said to skip them — fail loudly if they are gone).
    let asset_manifest = payload.asset_manifest.clone().unwrap_or_default();
    let asset_keys: Vec<String> = asset_manifest
        .values()
        .filter_map(|meta| {
            meta.get("blake3")
                .and_then(Value::as_str)
                .or_else(|| meta.get("hash").and_then(Value::as_str))
        })
        .map(str::to_lowercase)
        .filter(|digest| is_hex32(digest))
        .map(|digest| asset_key(&app.id, &digest))
        .collect();
    if !asset_keys.is_empty() {
        if let Err(e) = super::cas_gc::pin_cas_keys(&state.pool, &pin_owner, &asset_keys).await {
            tracing::error!(error = %e, "void CAS pin failed");
            super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
        pinned_keys.extend(asset_keys);
    }
    let active = active_asset_manifest(&state, &app.id).await;
    for (path, meta) in &asset_manifest {
        let blake3 = meta
            .get("blake3")
            .and_then(Value::as_str)
            .or_else(|| meta.get("hash").and_then(Value::as_str));
        let Some(blake3) = blake3.map(str::to_lowercase) else {
            super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_manifest",
                format!("asset {path:?} needs a blake3"),
            );
        };
        // Validate the label before the existence check: the store lookup
        // must never run on an arbitrary client-controlled key.
        if !is_hex32(&blake3) {
            super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_manifest",
                format!("asset {path:?} needs a blake3"),
            );
        }
        if cas_has(&state.config, &asset_key(&app.id, &blake3)).await {
            continue;
        }
        let carried = active
            .as_ref()
            .and_then(|m| m.get(path))
            .and_then(|v| v.as_object())
            .and_then(|obj| {
                obj.get("blake3")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("hash").and_then(Value::as_str))
            })
            == Some(blake3.as_str());
        if !carried {
            super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_manifest",
                format!("asset {path:?} was never uploaded; re-run the upload step"),
            );
        }
        // The active deployment still names this asset, so the manifest
        // carries it forward, but the CAS blob is gone (expired GC or a
        // store loss). Refuse rather than silently dropping the file.
        super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_manifest",
            format!(
                "asset {path:?} was carried from the active deployment but is no longer stored; re-run the upload step"
            ),
        );
    }
    let key = headers
        .get("x-void-deploy-idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    let client_sha = payload
        .commit
        .clone()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| s.to_lowercase());
    let drive_result = super::drive::drive_upload(
        state.clone(),
        app.clone(),
        validated,
        asset_manifest,
        staged.modules,
        staged.cas_keys,
        staged.original_sources,
        entry,
        key,
        client_sha,
    )
    .await;
    match drive_result {
        Ok(receipt) => {
            super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            stream_existing(state, app, receipt).await
        }
        Err(res) => {
            // A deploy whose blob-reference write failed must keep its pins
            // until they expire instead of clearing them over missing rows.
            if res
                .extensions()
                .get::<super::drive::CasRefsUnrecorded>()
                .is_none()
            {
                super::cas_gc::clear_cas_pins(&state.pool, &pin_owner, &pinned_keys).await;
            }
            res
        }
    }
}

/// Replays a known deployment's receipt + stored events (idempotent POST
/// or the tail of a just-created one).
async fn stream_existing(
    state: AppState,
    _app: crate::models::App,
    receipt: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let last = last_seq(&state.pool, &receipt).await;
    let body = tokio_stream::wrappers::ReceiverStream::new(super::drive::replay_then_live(
        state,
        receipt.clone(),
        last,
    ));
    let receipt_value: axum::http::HeaderValue = receipt
        .parse()
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("unknown"));
    (
        StatusCode::OK,
        [(
            axum::http::header::HeaderName::from_static("x-void-deployment-id"),
            receipt_value,
        )],
        axum::body::Body::from_stream(body),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_https_signal_needs_origin_and_edge() {
        // Plain-HTTP dev install: refused.
        let cfg = crate::config::config_for_tests();
        assert!(!edge_enforces_https(&cfg));
        // https origin but edge TLS off and no tunnel: refused.
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "apps.example.com".into();
        assert!(!edge_enforces_https(&cfg));
        // https origin + Caddy automatic HTTPS: accepted.
        cfg.auto_https = true;
        assert!(edge_enforces_https(&cfg));
        // https origin + tunnel ingress (Caddy off): accepted.
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "apps.example.com".into();
        cfg.tunnel_ingress = true;
        assert!(edge_enforces_https(&cfg));
    }

    /// Vectors from the stock CLI's `computeAssetHash`
    /// (BLAKE3 over `base64(content) + ext`, 32 hex chars).
    #[test]
    fn wrangler_asset_hash_matches_cli() {
        assert_eq!(
            wrangler_asset_hash(b"hello void", "js"),
            "ef356a7a17ea778659ce76de58d7d925"
        );
        assert_eq!(
            wrangler_asset_hash(b"hello void", ""),
            "6d19e2009dd6c90ca75cc6a148691c5e"
        );
        assert_eq!(
            wrangler_asset_hash(b"x", "map"),
            "32e42566e76d6c519f449f0a3dd1f263"
        );
        // Raw-content BLAKE3 never matches the label.
        assert_ne!(
            &blake3::hash(b"hello void").to_hex().to_string()[..32],
            "ef356a7a17ea778659ce76de58d7d925"
        );
    }

    #[test]
    fn asset_ext_matches_node_extname() {
        assert_eq!(asset_ext("/assets/app.js"), "js");
        assert_eq!(asset_ext("/assets/pages-client-CnCe6k_b.js.map"), "map");
        assert_eq!(asset_ext("/favicon.svg"), "svg");
        assert_eq!(asset_ext("/noext"), "");
        assert_eq!(asset_ext("/.wellknown"), "");
    }

    #[test]
    fn asset_keys_are_project_scoped() {
        let key = asset_key("some-app-id", &"a".repeat(32));
        assert!(key.contains("some-app-id"), "{key}");
        assert_ne!(
            asset_key("app-one", &"a".repeat(32)),
            asset_key("app-two", &"a".repeat(32))
        );
    }

    /// A module naming the staged config (or a `.git` segment) would
    /// replace the generated config or escape the tree: refused at the
    /// name check, before anything is staged.
    #[test]
    fn module_names_reserve_config_and_git() {
        assert!(module_name_error("wrangler.json").is_some());
        assert!(module_name_error("wrangler.jsonc").is_some());
        assert!(module_name_error("WRANGLER.JSON").is_some());
        assert!(module_name_error("sub/.git/x.js").is_some());
        assert!(module_name_error("sub/..\\x.js").is_some());
        assert!(module_name_error("worker.js").is_none());
        assert!(module_name_error("sub/worker.mjs").is_none());
    }

    async fn void_test_state_with_s3() -> AppState {
        with_s3_stub(void_test_state().await).await
    }

    async fn with_s3_stub(mut state: AppState) -> AppState {
        let (s3, _objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = state.config.work_dir.clone();
        cfg.s3_endpoint = s3.clone();
        cfg.s3_public_endpoint = s3;
        state.config = std::sync::Arc::new(cfg);
        state
    }

    use tower::ServiceExt;

    type StubObjects = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>;

    async fn void_test_state_with_s3_objects() -> (AppState, StubObjects) {
        let mut state = void_test_state().await;
        let (s3, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = state.config.work_dir.clone();
        cfg.s3_endpoint = s3.clone();
        cfg.s3_public_endpoint = s3;
        state.config = std::sync::Arc::new(cfg);
        (state, objects)
    }

    async fn seed_void_app_with_grant(state: &AppState) -> String {
        seed_void_app_with_id_and_grant(state, "app_1", "void-one").await
    }

    async fn seed_void_app_with_id_and_grant(state: &AppState, app_id: &str, slug: &str) -> String {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, 't', ?, 'g', 'b', ?, ?)",
        )
        .bind(app_id)
        .bind(slug)
        .bind(slug)
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(app_id)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("void project row");
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES ('deployer', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &crate::authority::NewGrant {
                principal_id: "deployer".to_string(),
                label: "test".to_string(),
                scopes: vec![crate::authority::Scope::ProjectDeploy],
                resource: crate::authority::Resource::Project {
                    project_id: app_id.to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        super::super::hex(Sha256::digest(bytes).as_slice())
    }

    fn md5_hex(bytes: &[u8]) -> String {
        format!("{:x}", md5::compute(bytes))
    }

    fn router_app(state: &AppState) -> axum::Router {
        super::super::public_router()
            .merge(super::super::router(state))
            .with_state(state.clone())
    }

    fn json_post(
        uri: &str,
        bearer: &str,
        body: serde_json::Value,
    ) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .header("x-noite-client-ip", "10.9.0.7")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request")
    }

    fn put_bytes(path: &str, bytes: Vec<u8>) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("PUT")
            .uri(path)
            .body(axum::body::Body::from(bytes))
            .expect("request")
    }

    fn upload_path(url: &str) -> String {
        let rest = url
            .split_once("/void-upload/")
            .map(|(_, rest)| rest)
            .expect("upload url");
        format!("/void-upload/{rest}")
    }

    async fn response_json(res: axum::response::Response) -> (StatusCode, serde_json::Value) {
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn void_test_state() -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        void_test_state_from_pool(pool)
    }

    fn void_test_state_from_pool(pool: sqlx::SqlitePool) -> AppState {
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-deploy-test-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool,
            config: std::sync::Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        }
    }

    /// The wrapper name is reserved at the router: an entry or module
    /// naming `__noite_edge.js` fails the deploy instead of replacing the
    /// generated dispatch. Driven through the real middleware + handler so
    /// the refusal is proven on the wire, not just in a helper.
    #[tokio::test]
    async fn wrapper_name_reserved_on_the_wire() {
        use axum::body::Body;
        use axum::http::Request;
        use base64::Engine as _;
        use tower::ServiceExt;
        let state = void_test_state().await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_1', 'void-one', 't', 'void-one', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES ('app_1', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("void project row");
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES ('deployer', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &crate::authority::NewGrant {
                principal_id: "deployer".to_string(),
                label: "test".to_string(),
                scopes: vec![crate::authority::Scope::ProjectDeploy],
                resource: crate::authority::Resource::Project {
                    project_id: "app_1".to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        let app = super::super::public_router()
            .merge(super::super::router(&state))
            .with_state(state.clone());
        let post = |payload: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri("/projects/app_1/deploy")
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .header("x-noite-client-ip", "10.9.0.7")
                .body(Body::from(payload.to_string()))
                .expect("request")
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode("export default {}");
        let rules = serde_json::json!([{"pattern": "/*", "headers": [["x-a", "b"]]}]);
        // Entry naming the wrapper: reserved.
        let res = app
            .clone()
            .oneshot(post(serde_json::json!({
                "manifest": {"version": 7, "workerMain": "__noite_edge.js", "headerRules": rules},
                "workerFiles": {"__noite_edge.js": b64},
            })))
            .await
            .expect("oneshot");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(
            body.get("message")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .contains("reserved"),
            "{body}"
        );
        // Module colliding with the wrapper: refused too.
        let app2 = super::super::public_router()
            .merge(super::super::router(&state))
            .with_state(state.clone());
        let res = app2
            .oneshot(post(serde_json::json!({
                "manifest": {"version": 7, "workerMain": "index.js", "headerRules": rules},
                "workerFiles": {"index.js": b64, "__noite_edge.js": b64},
            })))
            .await
            .expect("oneshot");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(
            body.get("message")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .contains("collides"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn discovery_and_capabilities_advertise_void_115() {
        use tower::ServiceExt;
        let state = void_test_state().await;
        let app = router_app(&state);
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri("/.well-known/void-platform")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("discovery");
        let (status, json) = response_json(res).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["platformVersion"], "1.18.1", "{json}");
        assert_eq!(json["workerModuleStore"], true, "{json}");
        assert_eq!(json["directWorkerUpload"], true, "{json}");
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri("/capabilities")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("capabilities");
        let (status, json) = response_json(res).await;
        assert_eq!(status, StatusCode::OK);
        for (name, want) in [
            ("skipMigrations", false),
            ("d1ReadReplication", false),
            ("browserRun", false),
            ("originalSources", true),
            ("flagship", false),
            ("images", false),
            ("workersAi", false),
            ("workerSettings", true),
        ] {
            assert_eq!(json[name], want, "{name}: {json}");
        }
        assert_eq!(json["acceptsExecutionPlans"], true, "{json}");
        assert_eq!(json["migrationProtocolVersion"], 2, "{json}");
        assert_eq!(json["supportedClassifierVersions"], serde_json::json!([1]));
    }

    #[tokio::test]
    async fn store_upload_returns_only_missing_hashes_and_reused_modules_resolve() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let existing = b"export default {}";
        let existing_sha = sha256_hex(existing);
        let new_bytes = b"export const answer = 42;";
        let new_sha = sha256_hex(new_bytes);
        let original = br#"{"version":1,"maps":{"index.js.map":{"sources":["index.ts"],"sourcesContent":["export const answer = 42;"]}}}"#;
        let original_sha = sha256_hex(original);
        cas_write(&state.config, &worker_key("app_1", &existing_sha), existing)
            .await
            .expect("seed CAS module");
        let body = serde_json::json!({
            "modules": [
                {"name": "index.js", "size": existing.len(), "sha256": existing_sha, "md5": md5_hex(existing)},
                {"name": "shared-a.js", "size": new_bytes.len(), "sha256": new_sha, "md5": md5_hex(new_bytes)},
                {"name": "shared-b.js", "size": new_bytes.len(), "sha256": new_sha, "md5": md5_hex(new_bytes)},
            ],
            "store": true,
            "originalSources": {
                "size": original.len(),
                "sha256": original_sha,
                "md5": md5_hex(original),
            },
        });
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    body,
                ))
                .await
                .expect("upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let id = json["id"].as_str().expect("id").to_string();
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "{json}");
        let uploads = json["uploads"].as_object().expect("uploads object");
        assert!(!uploads.contains_key(&existing_sha), "{json}");
        assert_eq!(uploads.len(), 2, "{json}");
        for sha in [&new_sha, &original_sha] {
            let entry = uploads
                .get(sha)
                .unwrap_or_else(|| panic!("missing {sha}: {json}"));
            assert!(entry["url"].as_str().is_some(), "{entry}");
            assert!(entry["headers"].as_object().is_some(), "{entry}");
        }
        // Upload the missing module and original sources through the minted URLs.
        let new_url = uploads.get(new_sha.as_str()).expect("new upload entry")["url"]
            .as_str()
            .expect("new url");
        let res = app
            .clone()
            .oneshot(put_bytes(&upload_path(new_url), new_bytes.to_vec()))
            .await
            .expect("put module");
        assert_eq!(res.status(), StatusCode::OK);
        let orig_url = uploads
            .get(original_sha.as_str())
            .expect("original upload entry")["url"]
            .as_str()
            .expect("orig url");
        let res = app
            .clone()
            .oneshot(put_bytes(&upload_path(orig_url), original.to_vec()))
            .await
            .expect("put original");
        assert_eq!(res.status(), StatusCode::OK);
        assert!(cas_has(&state.config, &worker_key("app_1", &new_sha)).await);
        assert!(cas_has(&state.config, &worker_key("app_1", &original_sha)).await);

        // Finalize resolves the unchanged module and uploaded bytes from the
        // project's CAS, and keeps original sources separately from the Worker.
        let payload: DeployPayload = serde_json::from_value(serde_json::json!({
            "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
            "workerInput": {
                "id": id,
                "store": true,
                "modules": [
                    {"name": "index.js", "size": existing.len(), "sha256": existing_sha},
                    {"name": "shared-a.js", "size": new_bytes.len(), "sha256": new_sha},
                ],
                "originalSources": {"size": original.len(), "sha256": original_sha},
            },
        }))
        .expect("payload");
        let staged = resolve_worker(&state, "app_1", &payload, "test-owner")
            .await
            .unwrap_or_else(|_| panic!("store finalize should resolve"));
        assert_eq!(staged.modules.len(), 2);
        assert_eq!(
            staged.modules[0],
            ("index.js".to_string(), existing.to_vec())
        );
        assert_eq!(
            staged.modules[1],
            ("shared-a.js".to_string(), new_bytes.to_vec())
        );

        // A hash absent from the store yields the CLI's 409 retry shape.
        let missing_module = "aa".repeat(32);
        let missing_original = "bb".repeat(32);
        let (status, missing_urls) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{
                            "name": "index.js",
                            "size": 4,
                            "sha256": missing_module,
                            "md5": md5_hex(b"1234"),
                        }],
                        "store": true,
                        "originalSources": {
                            "size": 3,
                            "sha256": missing_original,
                            "md5": md5_hex(b"abc"),
                        },
                    }),
                ))
                .await
                .expect("missing upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{missing_urls}");
        let missing_id = missing_urls["id"].as_str().expect("missing id");
        let missing_res = app
            .oneshot(json_post(
                "/projects/app_1/deploy",
                &bearer,
                serde_json::json!({
                    "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
                    "workerInput": {
                        "id": missing_id,
                        "store": true,
                        "modules": [{"name": "index.js", "size": 4, "sha256": missing_module}],
                        "originalSources": {"size": 3, "sha256": missing_original},
                    },
                }),
            ))
            .await
            .expect("missing finalize");
        let (status, json) = response_json(missing_res).await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "worker_modules_missing");
        assert_eq!(
            json["missing"],
            serde_json::json!([missing_module, missing_original])
        );
    }

    #[tokio::test]
    async fn store_module_store_is_project_scoped_across_tenants() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        let bearer_a = seed_void_app_with_id_and_grant(&state, "app_1", "void-one").await;
        let bearer_b = seed_void_app_with_id_and_grant(&state, "app_2", "void-two").await;
        let app = router_app(&state);
        let module_bytes = b"export const secret = 'tenant-a-secret';";
        let module_sha = sha256_hex(module_bytes);
        let original = br#"{"version":1,"maps":{"index.js.map":{"sources":["index.ts"],"sourcesContent":["tenant-a-secret"]}}}"#;
        let original_sha = sha256_hex(original);
        let upload_body = |store_original: bool| {
            let mut body = serde_json::json!({
                "modules": [{
                    "name": "index.js",
                    "size": module_bytes.len(),
                    "sha256": module_sha,
                    "md5": md5_hex(module_bytes),
                }],
                "store": true,
            });
            if store_original {
                body["originalSources"] = serde_json::json!({
                    "size": original.len(),
                    "sha256": original_sha,
                    "md5": md5_hex(original),
                });
            }
            body
        };
        // Tenant A stores a module and its original sources.
        let (status, json_a) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer_a,
                    upload_body(true),
                ))
                .await
                .expect("tenant A upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json_a}");
        let id_a = json_a["id"].as_str().expect("A id").to_string();
        let uploads_a = json_a["uploads"].as_object().expect("A uploads");
        for (bytes, sha) in [
            (&module_bytes[..], &module_sha),
            (&original[..], &original_sha),
        ] {
            let url = uploads_a
                .get(sha.as_str())
                .unwrap_or_else(|| panic!("missing {sha}: {json_a}"))["url"]
                .as_str()
                .expect("A upload url");
            let res = app
                .clone()
                .oneshot(put_bytes(&upload_path(url), bytes.to_vec()))
                .await
                .expect("A put");
            assert_eq!(res.status(), StatusCode::OK);
        }
        assert!(cas_has(&state.config, &worker_key("app_1", &module_sha)).await);
        assert!(cas_has(&state.config, &worker_key("app_1", &original_sha)).await);
        assert!(!cas_has(&state.config, &worker_key("app_2", &module_sha)).await);
        assert!(!cas_has(&state.config, &worker_key("app_2", &original_sha)).await);

        // Tenant B naming A's hashes gets fresh upload URLs (not an existence
        // oracle: A's store entries are not visible from B's project).
        let (status, json_b) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_2/deploy/worker-upload-urls",
                    &bearer_b,
                    upload_body(true),
                ))
                .await
                .expect("tenant B upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json_b}");
        let id_b = json_b["id"].as_str().expect("B id").to_string();
        let uploads_b = json_b["uploads"].as_object().expect("B uploads");
        assert!(uploads_b.contains_key(module_sha.as_str()), "{json_b}");
        assert!(uploads_b.contains_key(original_sha.as_str()), "{json_b}");

        // B finalizing without uploading its own copy gets the retry 409 and
        // never A's bytes.
        let finalize_b = |id: &str| {
            json_post(
                "/projects/app_2/deploy",
                &bearer_b,
                serde_json::json!({
                    "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
                    "workerInput": {
                        "id": id,
                        "store": true,
                        "modules": [{
                            "name": "index.js",
                            "size": module_bytes.len(),
                            "sha256": module_sha,
                        }],
                        "originalSources": {"size": original.len(), "sha256": original_sha},
                    },
                }),
            )
        };
        let (status, json) = response_json(
            app.clone()
                .oneshot(finalize_b(&id_b))
                .await
                .expect("tenant B missing finalize"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "worker_modules_missing", "{json}");
        assert_eq!(
            json["missing"],
            serde_json::json!([module_sha.clone(), original_sha.clone()])
        );
        assert!(!json.to_string().contains("tenant-a-secret"), "{json}");

        // A's staging id is not valid for B's project either.
        let (status, json) = response_json(
            app.clone()
                .oneshot(finalize_b(&id_a))
                .await
                .expect("tenant B cross-project staging id"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["error"], "invalid_manifest", "{json}");
        assert!(!json.to_string().contains("tenant-a-secret"), "{json}");

        // Reuse still works within the same project, even with every hash
        // already stored (empty uploads map, live staging id).
        let (status, json_a2) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer_a,
                    upload_body(true),
                ))
                .await
                .expect("tenant A reuse upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json_a2}");
        assert_eq!(json_a2["uploads"], serde_json::json!({}), "{json_a2}");
        let id_a2 = json_a2["id"].as_str().expect("A reuse id");
        let payload: DeployPayload = serde_json::from_value(serde_json::json!({
            "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
            "workerInput": {
                "id": id_a2,
                "store": true,
                "modules": [{
                    "name": "index.js",
                    "size": module_bytes.len(),
                    "sha256": module_sha,
                }],
                "originalSources": {"size": original.len(), "sha256": original_sha},
            },
        }))
        .expect("reuse payload");
        let staged = resolve_worker(&state, "app_1", &payload, "test-owner")
            .await
            .unwrap_or_else(|_| panic!("same-project reuse should resolve"));
        assert_eq!(
            staged.modules,
            vec![("index.js".to_string(), module_bytes.to_vec())]
        );
        assert_eq!(
            staged.original_sources.map(|o| (o.sha256, o.size)),
            Some((original_sha, original.len() as i64))
        );
    }

    #[tokio::test]
    async fn store_batch_cap_counts_original_sources() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let module_size = 40 * 1024 * 1024;
        let original_size = 30 * 1024 * 1024;
        let sha = "aa".repeat(32);
        let original_sha = "cc".repeat(32);
        let md5 = "bb".repeat(16);
        let body = serde_json::json!({
            "modules": [{
                "name": "index.js",
                "size": module_size,
                "sha256": sha,
                "md5": md5,
            }],
            "store": true,
            "originalSources": {
                "size": original_size,
                "sha256": original_sha,
                "md5": md5,
            },
        });
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    body,
                ))
                .await
                .expect("oversized upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{json}");
        assert_eq!(json["error"], "worker_too_large", "{json}");

        let (status, json) = response_json(
            app.oneshot(json_post(
                "/projects/app_1/deploy",
                &bearer,
                serde_json::json!({
                    "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
                    "workerInput": {
                        "id": uuid::Uuid::new_v4().to_string(),
                        "store": true,
                        "modules": [{
                            "name": "index.js",
                            "size": module_size,
                            "sha256": sha,
                        }],
                        "originalSources": {"size": original_size, "sha256": original_sha},
                    },
                }),
            ))
            .await
            .expect("oversized finalize"),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{json}");
        assert_eq!(json["error"], "worker_too_large", "{json}");
    }

    /// A large asset upload is streamed into the scratch file chunk by
    /// chunk: by the time the handler asks for the second chunk, the first
    /// is already on disk (so the whole body was never buffered), and the
    /// scratch file is gone once the PUT answers.
    #[tokio::test]
    async fn asset_upload_streams_without_buffering_whole_body() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tower::ServiceExt;
        let state = void_test_state_with_s3_objects().await.0;
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let chunk = 256 * 1024usize;
        let chunks: Vec<Vec<u8>> = (0..32)
            .map(|i| (0..chunk).map(|j| ((i * 31 + j) % 251) as u8).collect())
            .collect();
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 8 * 1024 * 1024);
        let bytes: Vec<u8> = chunks.iter().flatten().copied().collect();
        let md5 = md5_hex(&bytes);
        let blake3 = "ab".repeat(16);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/upload-urls",
                    &bearer,
                    serde_json::json!({
                        "assets": [{
                            "blake3": blake3,
                            "md5": md5,
                            "size": total,
                            "contentType": "application/octet-stream",
                        }],
                    }),
                ))
                .await
                .expect("upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][&blake3]["url"].as_str().expect("url");
        let token = url.rsplit('/').next().expect("token").to_string();
        let prefix = format!("void-upload-{}-", digest(&token));
        let first_len = chunks[0].len() as u64;
        let probe_ok = std::sync::Arc::new(AtomicBool::new(false));
        let probe_flag = probe_ok.clone();
        let probe_prefix = prefix.clone();
        let probe_dir = std::env::temp_dir();
        let mut index = 0usize;
        // `tokio::fs::File::write_all` hands bytes to a background write and
        // returns; the next write waits for that one to land. So when the
        // handler polls chunk 2, chunk 0 is on disk and chunk 1 may still be
        // in flight: between one and two chunks, never the whole 8 MiB body.
        let stream = futures::stream::iter(chunks.into_iter().map(move |chunk| {
            if index == 2 {
                let partial = std::fs::read_dir(&probe_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(&probe_prefix)
                            && entry
                                .metadata()
                                .map(|m| (first_len..=2 * first_len).contains(&m.len()))
                                .unwrap_or(false)
                    });
                if partial {
                    probe_flag.store(true, Ordering::SeqCst);
                }
            }
            index += 1;
            Ok::<axum::body::Bytes, axum::Error>(axum::body::Bytes::from(chunk))
        }));
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(upload_path(url))
            .body(axum::body::Body::from_stream(stream))
            .expect("request");
        let res = app.oneshot(request).await.expect("put stream");
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            probe_ok.load(Ordering::SeqCst),
            "earlier chunks must be on disk before the handler reads the third"
        );
        assert!(
            !std::fs::read_dir(std::env::temp_dir())
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix)),
            "scratch upload file must be removed"
        );
        let key = asset_key("app_1", &blake3);
        assert!(cas_has(&state.config, &key).await);
        assert_eq!(
            cas_read(&state.config, &key).await.expect("read").len(),
            total
        );
    }

    /// Hash and size mismatches are refused without spending the URL, and a
    /// store module declaring a wrong MD5 is refused even when its SHA-256
    /// matches. A correct retry then succeeds and spends the URL once.
    #[tokio::test]
    async fn upload_refuses_digest_and_size_mismatches() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3_objects().await.0;
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let bytes = b"hello void".to_vec();
        let md5 = md5_hex(&bytes);
        let blake3 = "cd".repeat(16);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/upload-urls",
                    &bearer,
                    serde_json::json!({
                        "assets": [{
                            "blake3": blake3,
                            "md5": md5,
                            "size": bytes.len(),
                            "contentType": "text/plain",
                        }],
                    }),
                ))
                .await
                .expect("upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][&blake3]["url"].as_str().expect("url");
        let path = upload_path(url);
        // Wrong MD5 (same size): refused, URL stays unspent.
        let res = app
            .clone()
            .oneshot(put_bytes(&path, b"HELLO VOID".to_vec()))
            .await
            .expect("wrong md5");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let token = url.rsplit('/').next().expect("token");
        let unspent: (i64,) =
            sqlx::query_as("SELECT received FROM void_upload WHERE token_digest = ?")
                .bind(digest(token))
                .fetch_one(&state.pool)
                .await
                .expect("row");
        assert_eq!(unspent.0, 0);
        // Wrong size (shorter than declared): also refused, still unspent.
        let res = app
            .clone()
            .oneshot(put_bytes(&path, b"hello".to_vec()))
            .await
            .expect("wrong size");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // Correct bytes succeed once; the second PUT is refused as spent.
        let res = app
            .clone()
            .oneshot(put_bytes(&path, bytes.clone()))
            .await
            .expect("correct");
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .clone()
            .oneshot(put_bytes(&path, bytes.clone()))
            .await
            .expect("replay");
        assert_eq!(res.status(), StatusCode::GONE);
        assert!(cas_has(&state.config, &asset_key("app_1", &blake3)).await);

        // Store module with a matching SHA-256 but a wrong declared MD5:
        // the declared digest mismatch is refused (the URL stays unspent).
        let module = b"export const answer = 42;".to_vec();
        let sha = sha256_hex(&module);
        let wrong_md5 = "00".repeat(16);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{
                            "name": "index.js",
                            "size": module.len(),
                            "sha256": sha,
                            "md5": wrong_md5,
                        }],
                        "store": true,
                    }),
                ))
                .await
                .expect("worker upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let module_url = json["uploads"][&sha]["url"].as_str().expect("module url");
        let res = app
            .oneshot(put_bytes(&upload_path(module_url), module.clone()))
            .await
            .expect("wrong module md5");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(!cas_has(&state.config, &worker_key("app_1", &sha)).await);
    }

    #[tokio::test]
    async fn store_read_failure_rechecks_and_returns_missing() {
        let state = void_test_state_with_s3().await;
        let missing = vec!["aa".repeat(32), "bb".repeat(32)];
        let res = read_store_cas(&state, "app_1", &missing[0], &missing)
            .await
            .expect_err("absent blob must not resolve");
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let (status, json) = response_json(res).await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "worker_modules_missing", "{json}");
        assert_eq!(json["missing"], serde_json::json!(missing), "{json}");
    }

    #[tokio::test]
    async fn upgrade_from_305_void_upload_allows_asset_legacy_and_store_uploads() {
        use tower::ServiceExt;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        {
            let mut conn = pool.acquire().await.expect("pool connection");
            sqlx::raw_sql(
                "CREATE TABLE void_upload (
                   token_digest TEXT PRIMARY KEY NOT NULL,
                   project_id TEXT NOT NULL,
                   kind TEXT NOT NULL,
                   staging_id TEXT NOT NULL,
                   name TEXT NOT NULL,
                   blake3 TEXT,
                   md5 TEXT,
                   sha256 TEXT,
                   size INTEGER NOT NULL,
                   received INTEGER NOT NULL DEFAULT 0,
                   received_size INTEGER,
                   received_md5 TEXT,
                   received_sha256 TEXT,
                   created_at TEXT NOT NULL,
                   expires_at TEXT NOT NULL
                 );
                 PRAGMA main.user_version = 305;",
            )
            .execute(&mut *conn)
            .await
            .expect("old-shape void_upload");
            crate::schema_version::apply(
                &mut conn,
                include_str!("../../../schema.sql"),
                crate::schema_version::SCHEMA_VERSION,
            )
            .await
            .expect("upgrade 305 -> 306");
        }
        let state = with_s3_stub(void_test_state_from_pool(pool)).await;
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('void_upload') WHERE name = 'store'",
        )
        .fetch_all(&state.pool)
        .await
        .expect("store column");
        assert_eq!(columns, vec!["store".to_string()]);
        let version: i64 = sqlx::query_scalar("PRAGMA main.user_version")
            .fetch_one(&state.pool)
            .await
            .expect("user_version");
        assert_eq!(version, crate::schema_version::SCHEMA_VERSION);
        assert_eq!(version, 310);

        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);

        let asset_bytes = b"asset bytes";
        let asset_blake = "ab".repeat(16);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/upload-urls",
                    &bearer,
                    serde_json::json!({"assets": [{
                        "blake3": asset_blake,
                        "md5": md5_hex(asset_bytes),
                        "size": asset_bytes.len(),
                        "contentType": "application/octet-stream",
                    }]}),
                ))
                .await
                .expect("asset upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][asset_blake.as_str()]["url"]
            .as_str()
            .expect("asset upload url");
        let res = app
            .clone()
            .oneshot(put_bytes(&upload_path(url), asset_bytes.to_vec()))
            .await
            .expect("asset put");
        assert_eq!(res.status(), StatusCode::OK);

        let legacy_bytes = b"export default 1;";
        let legacy_sha = sha256_hex(legacy_bytes);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{
                            "name": "index.js",
                            "size": legacy_bytes.len(),
                            "sha256": legacy_sha,
                        }],
                    }),
                ))
                .await
                .expect("legacy upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][0]["url"].as_str().expect("legacy upload url");
        let res = app
            .clone()
            .oneshot(put_bytes(&upload_path(url), legacy_bytes.to_vec()))
            .await
            .expect("legacy put");
        assert_eq!(res.status(), StatusCode::OK);

        let store_bytes = b"export default 2;";
        let store_sha = sha256_hex(store_bytes);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{
                            "name": "index.js",
                            "size": store_bytes.len(),
                            "sha256": store_sha,
                            "md5": md5_hex(store_bytes),
                        }],
                        "store": true,
                    }),
                ))
                .await
                .expect("store upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["uploads"][store_sha.as_str()]["url"]
            .as_str()
            .expect("store upload url");
        let res = app
            .oneshot(put_bytes(&upload_path(url), store_bytes.to_vec()))
            .await
            .expect("store put");
        assert_eq!(res.status(), StatusCode::OK);

        let store_flags: Vec<i64> =
            sqlx::query_scalar("SELECT store FROM void_upload ORDER BY rowid")
                .fetch_all(&state.pool)
                .await
                .expect("store flags");
        assert_eq!(store_flags, vec![0, 0, 1]);
    }

    #[tokio::test]
    async fn legacy_per_module_upload_still_works() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let bytes = b"export default {}";
        let sha = sha256_hex(bytes);
        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{"name": "index.js", "size": bytes.len(), "sha256": sha}],
                    }),
                ))
                .await
                .expect("legacy upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let id = json["id"].as_str().expect("id").to_string();
        let urls = json["urls"].as_array().expect("legacy urls array");
        assert_eq!(urls.len(), 1, "{json}");
        assert!(json.get("uploads").is_none(), "{json}");
        let url = urls[0]["url"].as_str().expect("url");
        let res = app
            .oneshot(put_bytes(&upload_path(url), bytes.to_vec()))
            .await
            .expect("put module");
        assert_eq!(res.status(), StatusCode::OK);
        let payload: DeployPayload = serde_json::from_value(serde_json::json!({
            "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js", "workerReadiness": true},
            "securityPackages": {"packages": []},
            "workerInput": {
                "id": id,
                "modules": [{"name": "index.js", "size": bytes.len(), "sha256": sha}],
            },
        }))
        .expect("payload");
        let staged = resolve_worker(&state, "app_1", &payload, "test-owner")
            .await
            .unwrap_or_else(|_| panic!("legacy finalize should resolve"));
        assert_eq!(
            staged.modules,
            vec![("index.js".to_string(), bytes.to_vec())]
        );
    }

    /// Race: the GC listed an old orphan and is about to delete it when a
    /// fresh PUT of the same hash lands. The PUT's unexpired upload row makes
    /// the GC's final recheck skip the key; the fresh bytes survive.
    #[tokio::test]
    async fn fresh_put_race_against_stale_gc_candidate_survives() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let bearer = seed_void_app_with_grant(&state).await;
        let app = router_app(&state);
        let bytes = b"fresh module bytes";
        let sha = sha256_hex(bytes);
        let key = legacy_worker_key(&sha);
        cas_write(&state.config, &key, b"stale bytes")
            .await
            .expect("seed stale blob");
        let parsed = super::super::cas_gc::parse_cas_key(&key);

        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/worker-upload-urls",
                    &bearer,
                    serde_json::json!({
                        "modules": [{"name": "index.js", "size": bytes.len(), "sha256": sha}],
                    }),
                ))
                .await
                .expect("upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][0]["url"].as_str().expect("url");
        let res = app
            .oneshot(put_bytes(&upload_path(url), bytes.to_vec()))
            .await
            .expect("put module");
        assert_eq!(res.status(), StatusCode::OK);

        // The GC's final step for the stale candidate re-checks references
        // under the key lock and must leave the freshly uploaded blob alone.
        let deleted = super::super::cas_gc::delete_unreferenced_key(
            &state.config,
            &state.pool,
            &key,
            &parsed,
            bytes.len() as u64,
            chrono::Utc::now(),
        )
        .await
        .expect("gc candidate delete");
        assert!(
            !deleted,
            "fresh PUT's unexpired upload row protects the blob"
        );
        let stored = cas_read(&state.config, &key).await.expect("read blob");
        assert_eq!(stored, bytes, "fresh bytes survived the GC race");
    }

    /// Race: a deploy finalizing a staged hash pins the key before reading
    /// it. The GC must skip the pinned blob, and only collect it after the
    /// pin is released (a failed finalize records no deployment reference).
    #[tokio::test]
    async fn staged_finalize_pin_blocks_gc_until_cleared() {
        let state = void_test_state_with_s3().await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let _bearer = seed_void_app_with_grant(&state).await;
        let bytes = b"module bytes for pin test";
        let sha = sha256_hex(bytes);
        let key = worker_key("app_1", &sha);
        cas_write(&state.config, &key, bytes)
            .await
            .expect("seed blob");
        let id = uuid::Uuid::new_v4().to_string();
        let expires = (chrono::Utc::now() + chrono::Duration::minutes(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        sqlx::query(
            "INSERT INTO void_worker_store_staging (staging_id, project_id, created_at, expires_at) \
             VALUES (?, 'app_1', ?, ?)",
        )
        .bind(&id)
        .bind(now_iso())
        .bind(&expires)
        .execute(&state.pool)
        .await
        .expect("staging row");
        let payload: DeployPayload = serde_json::from_value(serde_json::json!({
            "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js", "workerReadiness": true},
            "securityPackages": {"packages": []},
            "workerInput": {
                "id": id,
                "store": true,
                "modules": [{"name": "index.js", "size": bytes.len(), "sha256": sha}],
            },
        }))
        .expect("payload");
        let staged = resolve_worker(&state, "app_1", &payload, "test-owner")
            .await
            .unwrap_or_else(|_| panic!("store finalize should resolve"));
        assert_eq!(staged.cas_keys, vec![key.clone()]);
        let pinned: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM void_cas_pin WHERE object_key = ?")
                .bind(&key)
                .fetch_one(&state.pool)
                .await
                .expect("pin probe");
        assert_eq!(pinned, 1, "resolve_worker pins the finalized keys");

        // Simulate the batch expiring; the pin alone must protect the blob.
        sqlx::query("DELETE FROM void_worker_store_staging WHERE staging_id = ?")
            .bind(&id)
            .execute(&state.pool)
            .await
            .expect("expire staging");
        let report = super::super::cas_gc::sweep(&state.pool, &state.config)
            .await
            .expect("sweep");
        assert_eq!(report.deleted_blobs, 0, "pinned blob is not collected");
        assert!(cas_has(&state.config, &key).await);

        super::super::cas_gc::clear_cas_pins(&state.pool, "test-owner", &staged.cas_keys).await;
        let report = super::super::cas_gc::sweep(&state.pool, &state.config)
            .await
            .expect("sweep after pin clear");
        assert_eq!(report.deleted_blobs, 1);
        assert!(!cas_has(&state.config, &key).await);
    }

    /// A manifest that carries an asset from the active deployment forward
    /// must not silently drop it when its CAS blob is gone; the deploy fails
    /// with a clear retryable message.
    #[tokio::test]
    async fn carried_asset_with_missing_blob_fails_deploy() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let bearer = seed_void_app_with_grant(&state).await;
        let now = now_iso();
        let digest = "ab".repeat(16);
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_1', 'app_1', 'production', 'production', 'dep_active', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("target");
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_active', NULL, 's', '{}', 'd', ?, ?)",
        )
        .bind(serde_json::json!({"/index.html": {"blake3": digest}}).to_string())
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("active meta");
        let app = router_app(&state);
        let res = app
            .oneshot(json_post(
                "/projects/app_1/deploy",
                &bearer,
                serde_json::json!({
                    "manifest": {"version": 7, "type": "static", "bindings": {}},
                    "assetManifest": {"/index.html": {"blake3": digest}},
                }),
            ))
            .await
            .expect("deploy request");
        let (status, json) = response_json(res).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["error"], "invalid_manifest", "{json}");
        assert!(
            json["message"]
                .as_str()
                .unwrap_or_default()
                .contains("no longer stored"),
            "{json}"
        );
    }

    /// A carried asset whose blob is missing is marked needed by preflight
    /// (so stock void re-uploads instead of looping), and after that upload
    /// the deploy proceeds successfully.
    #[tokio::test]
    async fn preflight_reuploads_missing_carried_asset_and_deploy_succeeds() {
        use tower::ServiceExt;
        let state = void_test_state_with_s3().await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let bearer = seed_void_app_with_grant(&state).await;
        let now = now_iso();
        let bytes = b"<html><body>carried asset</body></html>";
        let digest = wrangler_asset_hash(bytes, "html");
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_1', 'app_1', 'production', 'production', 'dep_active', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("target");
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_active', NULL, 's', '{}', 'd', ?, ?)",
        )
        .bind(
            serde_json::json!({
                "/index.html": {"blake3": digest, "size": bytes.len()}
            })
            .to_string(),
        )
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("active meta");
        let app = router_app(&state);
        let preflight = |body: serde_json::Value| {
            app.clone()
                .oneshot(json_post("/projects/app_1/deploy/preflight", &bearer, body))
        };
        let (status, json) = response_json(
            preflight(serde_json::json!({
                "assetManifest": {"/index.html": {"hash": digest, "size": bytes.len()}},
            }))
            .await
            .expect("preflight"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["needed"], serde_json::json!(["/index.html"]), "{json}");
        assert_eq!(json["skipped"], 0, "{json}");

        let (status, json) = response_json(
            app.clone()
                .oneshot(json_post(
                    "/projects/app_1/deploy/upload-urls",
                    &bearer,
                    serde_json::json!({
                        "assets": [{
                            "blake3": digest,
                            "md5": md5_hex(bytes),
                            "size": bytes.len(),
                            "contentType": "text/html",
                        }],
                    }),
                ))
                .await
                .expect("upload urls"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let url = json["urls"][&digest]["url"].as_str().expect("upload url");
        let res = app
            .clone()
            .oneshot(put_bytes(&upload_path(url), bytes.to_vec()))
            .await
            .expect("put asset");
        assert_eq!(res.status(), StatusCode::OK);

        let (status, json) = response_json(
            preflight(serde_json::json!({
                "assetManifest": {"/index.html": {"hash": digest, "size": bytes.len()}},
            }))
            .await
            .expect("preflight after upload"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["needed"], serde_json::json!([]), "{json}");
        assert_eq!(json["skipped"], 1, "{json}");

        let res = app
            .oneshot(json_post(
                "/projects/app_1/deploy",
                &bearer,
                serde_json::json!({
                    "manifest": {"version": 7, "type": "static", "bindings": {}},
                    "assetManifest": {"/index.html": {"blake3": digest}},
                }),
            ))
            .await
            .expect("deploy request");
        assert_eq!(res.status(), StatusCode::OK);
    }

    async fn seed_active_asset_manifest(state: &AppState, assets: serde_json::Value) -> String {
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let bearer = seed_void_app_with_grant(state).await;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_1', 'app_1', 'production', 'production', 'dep_active', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("target");
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_active', NULL, 's', '{}', 'd', ?, ?)",
        )
        .bind(assets.to_string())
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("active meta");
        bearer
    }

    /// Duplicate digests are probed once; a carried asset whose blob is
    /// missing is reported needed.
    #[tokio::test]
    async fn preflight_dedupes_duplicate_digests_and_reports_missing() {
        let (state, objects) = void_test_state_with_s3_objects().await;
        let digest = "ab".repeat(16);
        let bearer = seed_active_asset_manifest(
            &state,
            serde_json::json!({
                "/a.html": {"blake3": digest, "size": 10},
                "/b.html": {"blake3": digest, "size": 10},
            }),
        )
        .await;
        let app = router_app(&state);
        let (status, json) = response_json(
            app.oneshot(json_post(
                "/projects/app_1/deploy/preflight",
                &bearer,
                serde_json::json!({
                    "assetManifest": {
                        "/a.html": {"hash": digest, "size": 10},
                        "/b.html": {"hash": digest, "size": 10},
                    },
                }),
            ))
            .await
            .expect("preflight"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let mut needed: Vec<String> = json["needed"]
            .as_array()
            .expect("needed")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        needed.sort();
        assert_eq!(needed, vec!["/a.html".to_string(), "/b.html".to_string()]);
        assert_eq!(
            crate::testutil::stub_s3_op_count(&objects, "HEAD"),
            1,
            "duplicate digest probed with one HEAD"
        );
        assert_eq!(crate::testutil::stub_s3_op_count(&objects, "LIST"), 1);
    }

    /// A missing carried asset (one path) is needed.
    #[tokio::test]
    async fn preflight_missing_asset_is_needed() {
        let (state, _objects) = void_test_state_with_s3_objects().await;
        let digest = "cd".repeat(16);
        let bearer = seed_active_asset_manifest(
            &state,
            serde_json::json!({"/missing.html": {"blake3": digest, "size": 4}}),
        )
        .await;
        let app = router_app(&state);
        let (status, json) = response_json(
            app.oneshot(json_post(
                "/projects/app_1/deploy/preflight",
                &bearer,
                serde_json::json!({
                    "assetManifest": {"/missing.html": {"hash": digest, "size": 4}},
                }),
            ))
            .await
            .expect("preflight"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["needed"],
            serde_json::json!(["/missing.html"]),
            "{json}"
        );
    }

    /// The asset listing follows continuation tokens across pages and finds
    /// an object on page 2 without any HEAD.
    #[tokio::test]
    async fn preflight_asset_listing_paginates() {
        let (state, objects) = void_test_state_with_s3_objects().await;
        for prefix in ["aa", "bb", "cc"] {
            let digest = prefix.repeat(16);
            crate::testutil::seed_s3_object(&objects, &asset_key("app_1", &digest), "x", None, &[]);
        }
        let target = "cc".repeat(16);
        let present = present_carried_asset_digests(
            &state.config,
            "app_1",
            std::slice::from_ref(&target),
            10,
            2,
            1,
        )
        .await;
        assert!(present.contains(&target));
        assert_eq!(crate::testutil::stub_s3_op_count(&objects, "LIST"), 2);
        assert_eq!(crate::testutil::stub_s3_op_count(&objects, "HEAD"), 0);
    }

    /// When the listing page cap is reached before the digest is seen, the
    /// remaining digest falls back to a HEAD (bounded concurrency) and a
    /// present object still resolves.
    #[tokio::test]
    async fn preflight_list_cap_falls_back_to_head() {
        let (state, objects) = void_test_state_with_s3_objects().await;
        for prefix in ["aa", "bb", "cc"] {
            let digest = prefix.repeat(16);
            crate::testutil::seed_s3_object(&objects, &asset_key("app_1", &digest), "x", None, &[]);
        }
        let target = "ff".repeat(16);
        crate::testutil::seed_s3_object(
            &objects,
            &asset_key("app_1", &target),
            "target",
            None,
            &[],
        );
        let missing = "ee".repeat(16);
        let present = present_carried_asset_digests(
            &state.config,
            "app_1",
            &[target.clone(), missing.clone()],
            1,
            2,
            2,
        )
        .await;
        assert!(
            present.contains(&target),
            "HEAD fallback resolves beyond cap"
        );
        assert!(!present.contains(&missing), "missing stays unresolved");
        assert_eq!(
            crate::testutil::stub_s3_op_count(&objects, "LIST"),
            1,
            "listing stopped at the page cap"
        );
        assert_eq!(
            crate::testutil::stub_s3_op_count(&objects, "HEAD"),
            2,
            "both unresolved digests checked with HEAD"
        );
    }
}
