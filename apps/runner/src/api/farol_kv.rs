//! Typed v2 KV browse/write routes (Farol stack spec §4.2–4.3).
//!
//! The dashboard's KV surface talks to the namespace cells through the same
//! `cello kv` CLI the Void revalidate path uses: bindings come from the
//! addressed target's deployed `kv_namespaces` config, and every route
//! accepts `?target=` like the D1/R2 data routes. Reads need
//! `project:data:read`; writes need `project:data:write`, shed with 503
//! `mutation_busy` past the shared mutation lane, and run inside the audited
//! `attempted`/`ok`/`failed` lifecycle. `?key=` is always query-encoded (keys
//! are arbitrary strings), and values are capped at [`KV_VALUE_CAP`] bytes:
//! reads truncate with `x-noite-truncated: 1`, writes refuse past the cap.
//! Scope is checked before any existence lookup, like the D1/R2 handlers.

use axum::{
    body::{Body, Bytes},
    extract::{Extension, Path, Query, Request, State},
    http::{header, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::host::storage as host_storage;
use crate::service::storage as svc;
use crate::AppState;

use super::farol_data::{resolve_scope, run_mutation, scrub_error, segment, TargetQuery};

/// Read/write cap for one KV value through the dashboard (1 MiB, matching
/// Cello's inline-value threshold and the other dashboard preview caps).
pub const KV_VALUE_CAP: usize = 1024 * 1024;
/// Default key-listing page size.
pub const KV_LIST_DEFAULT: u32 = 100;
/// Hard key-listing page cap: one below Cello's 1000-row listing ceiling so
/// the look-ahead row still yields a cursor on a full page.
pub const KV_LIST_MAX: u32 = 999;
/// Largest listing prefix/cursor handed to `cello kv list`.
const KV_LIST_INPUT_CAP: usize = 2048;

/// One namespace bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvNamespaceView {
    /// App-facing binding name (`env.CACHE`).
    pub binding: String,
    /// Cello namespace id (`kv_namespaces[].id`).
    pub namespace_id: String,
}

/// One KV key in a listing.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvKeyView {
    pub name: String,
    /// Absolute expiry as Unix seconds, when the key expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration: Option<i64>,
    /// Stored metadata object, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// One bounded KV listing page.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvKeysPage {
    pub keys: Vec<KvKeyView>,
    /// Continuation cursor when more keys remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One KV write outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvPutResult {
    pub ok: bool,
    pub key: String,
    pub bytes: u64,
}

/// One KV delete outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvDeleteResult {
    pub ok: bool,
}

/// `GET .../data/kv/{binding}` query.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct KvListQuery {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `.../data/kv/{binding}/value?key=` query.
#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct KvValueQuery {
    /// Key inside the namespace (arbitrary string, up to 512 bytes).
    pub key: String,
}

/// v2 route table for KV data routes. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/projects/{project_id}/data/kv", get(list_kv_handler))
        .farol_route(
            "/projects/{project_id}/data/kv/{binding}",
            get(list_keys_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/kv/{binding}/value",
            get(get_value_handler)
                .put(put_value_handler)
                .delete(delete_value_handler),
        )
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_kv_handler,
        list_keys_handler,
        get_value_handler,
        put_value_handler,
        delete_value_handler
    ),
    components(schemas(KvNamespaceView, KvKeyView, KvKeysPage, KvPutResult, KvDeleteResult))
)]
pub(super) struct KvApi;

fn validate_key(key: &str) -> Result<(), KvError> {
    host_storage::kv::valid_key(key).map_err(KvError::InvalidKey)
}

fn validate_list_input(value: &str, what: &'static str) -> Result<(), ApiError> {
    if value.len() > KV_LIST_INPUT_CAP {
        return Err(ApiError::bad(format!("{what} is too long")));
    }
    if value.chars().any(|c| c == '\0') {
        return Err(ApiError::bad(format!("invalid {what}")));
    }
    Ok(())
}

/// Content type sniff for raw KV bytes: JSON object/array, UTF-8 text, else
/// binary. HTML never gets an HTML media type: tenant-controlled bytes are
/// served as `text/plain` with `nosniff`, sandbox CSP and attachment headers.
fn sniff_content_type(bytes: &[u8]) -> &'static str {
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|byte| byte.is_ascii_whitespace())
        .take(16)
        .collect::<Vec<u8>>();
    if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
        return "application/json";
    }
    if std::str::from_utf8(bytes).is_ok()
        && !bytes
            .iter()
            .any(|byte| *byte < 0x20 && !matches!(*byte, b'\n' | b'\r' | b'\t'))
    {
        return "text/plain; charset=utf-8";
    }
    "application/octet-stream"
}

/// KV route error: key validation answers 400 `invalid_key`; scope and
/// backend errors keep the ApiError mapping.
pub(crate) enum KvError {
    Api(ApiError),
    InvalidKey(&'static str),
}

impl From<ApiError> for KvError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl IntoResponse for KvError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::InvalidKey(message) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "code": "invalid_key", "message": message })),
            )
                .into_response(),
        }
    }
}

/// List the KV bindings of the addressed target. Needs `project:data:read`.
pub async fn kv_bindings(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<Vec<KvNamespaceView>, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.kv.read",
    )
    .await?;
    let rows = svc::kv_namespaces(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(scrub_error)?;
    Ok(rows
        .into_iter()
        .map(|row| KvNamespaceView {
            binding: row.binding,
            namespace_id: row.namespace_id,
        })
        .collect())
}

/// One KV key listing page. Needs `project:data:read`.
pub async fn kv_keys(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    binding: &str,
    query: KvListQuery,
) -> Result<KvKeysPage, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.kv.read",
    )
    .await?;
    let binding = segment(binding, "binding")?.to_string();
    let prefix = query.prefix.unwrap_or_default();
    let cursor = query.cursor.unwrap_or_default();
    validate_list_input(&prefix, "prefix")?;
    validate_list_input(&cursor, "cursor")?;
    let limit = query.limit.unwrap_or(KV_LIST_DEFAULT).clamp(1, KV_LIST_MAX) as usize;
    let page = svc::kv_keys(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        &binding,
        &prefix,
        &cursor,
        limit,
    )
    .await
    .map_err(scrub_error)?;
    Ok(KvKeysPage {
        keys: page
            .keys
            .into_iter()
            .map(|key| KvKeyView {
                name: key.name,
                expiration: key.expiration,
                metadata: key.metadata,
            })
            .collect(),
        next_cursor: page.next_cursor,
    })
}

/// One key's bytes, truncated at [`KV_VALUE_CAP`]. Needs `project:data:read`.
pub async fn kv_value(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    binding: &str,
    key: &str,
) -> Result<(Vec<u8>, bool), KvError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.kv.read",
    )
    .await?;
    let binding = segment(binding, "binding")?.to_string();
    validate_key(key)?;
    let mut bytes = svc::kv_get(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        &binding,
        key,
    )
    .await
    .map_err(scrub_error)?;
    let truncated = bytes.len() > KV_VALUE_CAP;
    bytes.truncate(KV_VALUE_CAP);
    Ok((bytes, truncated))
}

/// Write one key. Needs `project:data:write`; the mutation lane and audit
/// lifecycle are shared with the other data mutations.
pub async fn kv_put_value(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    binding: &str,
    key: &str,
    value: Bytes,
) -> Result<KvPutResult, KvError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.kv.put",
    )
    .await?;
    let binding = segment(binding, "binding")?.to_string();
    validate_key(key)?;
    let key = key.to_string();
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
        state,
        access,
        "data.kv.put",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let bytes = value.len() as u64;
            svc::kv_put(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &binding,
                &key,
                &value,
            )
            .await
            .map_err(scrub_error)?;
            Ok(KvPutResult {
                ok: true,
                key,
                bytes,
            })
        },
    )
    .await
}

/// Delete one key. Needs `project:data:write`; audited through the same
/// mutation lifecycle as [`kv_put_value`].
pub async fn kv_delete_value(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    binding: &str,
    key: &str,
) -> Result<KvDeleteResult, KvError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.kv.delete",
    )
    .await?;
    let binding = segment(binding, "binding")?.to_string();
    validate_key(key)?;
    let key = key.to_string();
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
        state,
        access,
        "data.kv.delete",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            svc::kv_delete(&task_state, &task_app.id, task_env.as_ref(), &binding, &key)
                .await
                .map_err(scrub_error)?;
            Ok(KvDeleteResult { ok: true })
        },
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/kv",
    params(("project_id" = String, Path, description = "Project id or slug"), TargetQuery),
    responses((status = 200, description = "KV namespaces bound in the deployed config", body = Vec<KvNamespaceView>), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target")),
    security(("grant" = []))
)]
async fn list_kv_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<Vec<KvNamespaceView>>, ApiError> {
    kv_bindings(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/kv/{binding}",
    params(
        ("project_id" = String, Path, description = "Project id or slug"),
        ("binding" = String, Path, description = "KV binding name"),
        TargetQuery,
        KvListQuery
    ),
    responses((status = 200, description = "One KV key page", body = KvKeysPage), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target")),
    security(("grant" = []))
)]
async fn list_keys_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, binding)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(list): Query<KvListQuery>,
) -> Result<Json<KvKeysPage>, ApiError> {
    kv_keys(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &binding,
        list,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/kv/{binding}/value",
    params(
        ("project_id" = String, Path, description = "Project id or slug"),
        ("binding" = String, Path, description = "KV binding name"),
        KvValueQuery,
        TargetQuery
    ),
    responses((status = 200, description = "Raw KV value bytes, capped at 1 MiB (x-noite-truncated: 1 when capped); sent as an attachment with nosniff and a sandbox CSP"), (status = 400, description = "Invalid key"), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target"), (status = 404, description = "Key or namespace not found")),
    security(("grant" = []))
)]
async fn get_value_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, binding)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(value): Query<KvValueQuery>,
) -> Response {
    match kv_value(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &binding,
        &value.key,
    )
    .await
    {
        Ok((bytes, truncated)) => {
            let content_type = sniff_content_type(&bytes);
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = StatusCode::OK;
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            response.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            response.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment"),
            );
            if truncated {
                response.headers_mut().insert(
                    HeaderName::from_static("x-noite-truncated"),
                    HeaderValue::from_static("1"),
                );
            }
            response
        }
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/data/kv/{binding}/value",
    params(
        ("project_id" = String, Path, description = "Project id or slug"),
        ("binding" = String, Path, description = "KV binding name"),
        KvValueQuery,
        TargetQuery
    ),
    responses((status = 200, description = "KV write outcome", body = KvPutResult), (status = 400, description = "Invalid key"), (status = 403, description = "Denied: missing data write scope, target-scoped grant, or preview target"), (status = 413, description = "Value exceeds the 1 MiB cap")),
    security(("grant" = []))
)]
async fn put_value_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, binding)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(value): Query<KvValueQuery>,
    request: Request,
) -> Response {
    // Gate before buffering the body, like the R2 upload route: an
    // unauthorized caller learns 403 without making the runner spool bytes.
    if let Err(error) = super::farol_data::resolve_scope(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        Scope::ProjectDataWrite,
        "data.kv.put",
    )
    .await
    {
        return error.into_response();
    }
    let bytes = match axum::body::to_bytes(request.into_body(), KV_VALUE_CAP + 1).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("value exceeds the {KV_VALUE_CAP} byte cap"),
            )
                .into_response()
        }
    };
    if bytes.len() > KV_VALUE_CAP {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("value exceeds the {KV_VALUE_CAP} byte cap"),
        )
            .into_response();
    }
    match kv_put_value(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &binding,
        &value.key,
        bytes,
    )
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/data/kv/{binding}/value",
    params(
        ("project_id" = String, Path, description = "Project id or slug"),
        ("binding" = String, Path, description = "KV binding name"),
        KvValueQuery,
        TargetQuery
    ),
    responses((status = 200, description = "KV delete outcome", body = KvDeleteResult), (status = 400, description = "Invalid key"), (status = 403, description = "Denied: missing data write scope, target-scoped grant, or preview target")),
    security(("grant" = []))
)]
async fn delete_value_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, binding)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(value): Query<KvValueQuery>,
) -> Result<Json<KvDeleteResult>, KvError> {
    kv_delete_value(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &binding,
        &value.key,
    )
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::Resource;
    use crate::models::App;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request as AxumRequest};
    use std::os::unix::fs::PermissionsExt;
    use tower::ServiceExt;

    async fn grant_bearer(pool: &sqlx::SqlitePool, scopes: &[Scope], resource: Resource) -> String {
        let principal = crate::models::new_id();
        crate::authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn project_resource(app: &App) -> Resource {
        Resource::Project {
            project_id: app.id.clone(),
        }
    }

    async fn send_raw(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = AxumRequest::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = h
            .router
            .clone()
            .oneshot(
                builder
                    .body(body.map(Body::from).unwrap_or_else(Body::empty))
                    .expect("request"),
            )
            .await
            .expect("router");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, headers, bytes.to_vec())
    }

    async fn send_json(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: &str,
        body: Option<Vec<u8>>,
    ) -> (StatusCode, serde_json::Value) {
        let (status, _, bytes) = send_raw(
            h,
            method,
            path,
            Some(bearer),
            body,
            Some("application/octet-stream"),
        )
        .await;
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    fn fake_cello() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("noite-fake-kv-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("fake dir");
        let script = dir.join("cello");
        std::fs::write(
            &script,
            r#"#!/bin/sh
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ "$1" = "kv" ]; then shift; fi
verb=$1; shift
ns=$1; shift
printf '%s' "$ns" > "$dir/last-ns"
case "$verb" in
  list)
    while [ $# -gt 0 ]; do
      case "$1" in
        --prefix) printf '%s' "$2" > "$dir/last-prefix"; shift 2;;
        --after) printf '%s' "$2" > "$dir/last-after"; shift 2;;
        --limit) printf '%s' "$2" > "$dir/last-limit"; shift 2;;
        --json) shift;;
        --bucket|--endpoint|--region) shift 2;;
        *) shift;;
      esac
    done
    if [ -f "$dir/list.jsonl" ]; then cat "$dir/list.jsonl"; fi
    ;;
  get)
    key=$1
    printf '%s' "$key" > "$dir/get-key"
    if [ "$key" = "missing" ]; then
      printf 'no key "%s" in namespace "%s"\n' "$key" "$ns" >&2
      exit 1
    fi
    cat "$dir/value.bin"
    ;;
  put)
    key=$1; shift
    printf '%s' "$key" > "$dir/put-key"
    while [ $# -gt 0 ]; do
      case "$1" in
        --path) cp "$2" "$dir/put.bin"; shift 2;;
        --bucket|--endpoint|--region|--ttl|--expiration|--metadata) shift 2;;
        *) shift;;
      esac
    done
    ;;
  delete)
    printf '%s' "$1" > "$dir/delete-key"
    ;;
  *)
    printf 'unknown kv verb %s\n' "$verb" >&2
    exit 1
    ;;
esac
"#,
        )
        .expect("write fake cello");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");
        script
    }

    async fn kv_fixture() -> (Harness, App, std::path::PathBuf, String) {
        let script = fake_cello();
        let fake_dir = script.parent().expect("fake dir").to_path_buf();
        let bin = script.to_string_lossy().into_owned();
        let h = Harness::with_config(|cfg| {
            cfg.cello_bin = bin;
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "fake kv cello".into(),
            };
        })
        .await;
        let app = h.seed_app("shop").await;
        let config = serde_json::json!({
            "name": "shop",
            "kv_namespaces": [
                {"binding": "KV", "id": "ns-1"},
                {"binding": "SESS", "id": "ns-2"},
            ],
        });
        let config_text = config.to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(config_text.as_str()))
            .await
            .expect("deployed config");
        let token = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
            project_resource(&app),
        )
        .await;
        (h, app, fake_dir, token)
    }

    #[tokio::test]
    async fn kv_browse_and_write_routes() {
        let (h, app, fake_dir, token) = kv_fixture().await;
        let base = format!("/api/v1/projects/{}/data/kv", app.id);

        let (status, body) = send_json(&h, "GET", &base, &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!([
                {"binding": "KV", "namespaceId": "ns-1"},
                {"binding": "SESS", "namespaceId": "ns-2"}
            ])
        );

        // Slugs resolve too.
        let (status, body) =
            send_json(&h, "GET", "/api/v1/projects/shop/data/kv", &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Key listing carries expiration and metadata only when present.
        std::fs::write(
            fake_dir.join("list.jsonl"),
            "{\"name\":\"a\",\"expiration\":1700000000,\"metadata\":{\"seeded\":true}}\n\
             {\"name\":\"b\",\"expiration\":null,\"metadata\":null}\n",
        )
        .expect("list fixture");
        let list_path = format!("{base}/KV?prefix=pre");
        let (status, body) = send_json(&h, "GET", &list_path, &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({
                "keys": [
                    {"name": "a", "expiration": 1700000000, "metadata": {"seeded": true}},
                    {"name": "b"}
                ]
            })
        );
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("last-ns"))
                .expect("ns marker")
                .as_str(),
            "ns-1"
        );
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("last-prefix")).expect("prefix marker"),
            "pre"
        );

        // Empty namespace listing.
        std::fs::remove_file(fake_dir.join("list.jsonl")).expect("remove list");
        let (status, body) = send_json(&h, "GET", &format!("{base}/KV"), &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({"keys": []}));

        // Raw value read: sniffed text content type, no truncation header.
        let value_path = format!("{base}/KV/value?key=greet");
        std::fs::write(fake_dir.join("value.bin"), b"hello").expect("value fixture");
        let (status, headers, bytes) =
            send_raw(&h, "GET", &value_path, Some(&token), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"hello");
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert!(!headers.contains_key("x-noite-truncated"));
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("get-key")).expect("get marker"),
            "greet"
        );

        // Missing key maps to 404.
        let (status, body) = send_json(
            &h,
            "GET",
            &format!("{base}/KV/value?key=missing"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        // Unknown binding is 404 before any backend work.
        let (status, _) = send_json(&h, "GET", &format!("{base}/NOPE"), &token, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // PUT writes through the spool file and reports bytes.
        let (status, body) =
            send_json(&h, "PUT", &value_path, &token, Some(b"new-value".to_vec())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({"ok": true, "key": "greet", "bytes": 9})
        );
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("put-key")).expect("put marker"),
            "greet"
        );
        assert_eq!(
            std::fs::read(fake_dir.join("put.bin")).expect("put body"),
            b"new-value"
        );

        // DELETE records the key.
        let (status, body) = send_json(&h, "DELETE", &value_path, &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({"ok": true}));
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("delete-key")).expect("delete marker"),
            "greet"
        );

        // Scope refusals: reads need data:read, writes need data:write.
        let reader = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectDataRead],
            project_resource(&app),
        )
        .await;
        let writer = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            project_resource(&app),
        )
        .await;
        let plain =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], project_resource(&app)).await;
        std::fs::remove_file(fake_dir.join("put-key")).expect("clear put marker");
        let (status, _) = send_json(&h, "PUT", &value_path, &reader, Some(b"nope".to_vec())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!fake_dir.join("put-key").exists(), "denied write never ran");
        let (status, _) = send_json(&h, "GET", &base, &writer, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(&h, "GET", &base, &plain, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&fake_dir);
        h.finish().await;
    }

    #[tokio::test]
    async fn kv_value_read_and_write_caps() {
        let (h, app, fake_dir, token) = kv_fixture().await;
        let base = format!("/api/v1/projects/{}/data/kv/KV/value?key=big", app.id);

        // A value past the 1 MiB read cap comes back truncated with the header.
        let big = vec![b'a'; KV_VALUE_CAP + 64];
        std::fs::write(fake_dir.join("value.bin"), &big).expect("big fixture");
        let (status, headers, bytes) = send_raw(&h, "GET", &base, Some(&token), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes.len(), KV_VALUE_CAP);
        assert_eq!(headers["x-noite-truncated"], "1");
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");

        // A write past the cap is refused before touching the backend.
        let (status, _, _) = send_raw(
            &h,
            "PUT",
            &base,
            Some(&token),
            Some(vec![b'b'; KV_VALUE_CAP + 1]),
            Some("application/octet-stream"),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            !fake_dir.join("put-key").exists(),
            "oversize write never ran"
        );

        // Exactly at the cap is accepted.
        let (status, _, body) = send_raw(
            &h,
            "PUT",
            &base,
            Some(&token),
            Some(vec![b'b'; KV_VALUE_CAP]),
            Some("application/octet-stream"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(parsed["bytes"], KV_VALUE_CAP as u64);

        let _ = std::fs::remove_dir_all(&fake_dir);
        h.finish().await;
    }

    #[tokio::test]
    async fn kv_html_values_are_text_and_sandboxed() {
        let (h, app, fake_dir, token) = kv_fixture().await;
        let html = b"<!doctype html><script>alert(1)</script>";
        std::fs::write(fake_dir.join("value.bin"), html).expect("html fixture");
        let path = format!("/api/v1/projects/{}/data/kv/KV/value?key=page", app.id);
        let (status, headers, bytes) = send_raw(&h, "GET", &path, Some(&token), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, html);
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["content-security-policy"], "sandbox");
        assert_eq!(headers["content-disposition"], "attachment");
        let _ = std::fs::remove_dir_all(&fake_dir);
        h.finish().await;
    }

    #[tokio::test]
    async fn kv_rejects_dash_keys_as_invalid_key() {
        let (h, app, fake_dir, token) = kv_fixture().await;
        let path = format!("/api/v1/projects/{}/data/kv/KV/value?key=--help", app.id);
        for (method, body) in [
            ("GET", None),
            ("PUT", Some(b"nope".to_vec())),
            ("DELETE", None),
        ] {
            let (status, body) = send_json(&h, method, &path, &token, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method}: {body}");
            assert_eq!(body["code"], "invalid_key", "{method}: {body}");
        }
        assert!(
            !fake_dir.join("put-key").exists() && !fake_dir.join("get-key").exists(),
            "dash keys must not reach cello"
        );
        let _ = std::fs::remove_dir_all(&fake_dir);
        h.finish().await;
    }

    #[tokio::test]
    async fn kv_full_page_at_max_limit_returns_cursor() {
        let (h, app, fake_dir, token) = kv_fixture().await;
        let lines: Vec<String> = (0..1000)
            .map(|index| format!("{{\"name\":\"k{index:03}\"}}"))
            .collect();
        std::fs::write(fake_dir.join("list.jsonl"), lines.join("\n") + "\n").expect("1000 keys");
        // `limit=1000` clamps to 999 so the 1000-row look-ahead still yields a
        // cursor instead of silently stopping.
        let path = format!("/api/v1/projects/{}/data/kv/KV?limit=1000", app.id);
        let (status, body) = send_json(&h, "GET", &path, &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let keys = body["keys"].as_array().expect("keys");
        assert_eq!(keys.len(), 999);
        assert_eq!(keys[0]["name"], "k000");
        assert_eq!(keys[998]["name"], "k998");
        assert_eq!(body["nextCursor"], "k998");
        assert_eq!(
            std::fs::read_to_string(fake_dir.join("last-limit")).expect("limit marker"),
            "1000"
        );
        let _ = std::fs::remove_dir_all(&fake_dir);
        h.finish().await;
    }
}
