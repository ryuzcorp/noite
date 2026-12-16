//! Non-serving build checks (stack spec §4.6): `POST /api/v1/projects/{id}/builds`
//! and the status/log reads. A caller proves a staged draft tree builds
//! before shipping it, without deploying anything.
//!
//! - `POST .../builds` body `{ref, idempotencyKey}`: `ref` must be a named
//!   draft (`refs/drafts/<id>`); the tip SHA is resolved once and pinned at
//!   admission into a runner-owned per-build bundle (see
//!   [`crate::host::builds`]), so the accepted work can never drift to newer
//!   bytes. Same key + same body replays the first build (`200`); the same
//!   key with a different body is `409 idempotency_key_mismatch`; a fresh
//!   admission answers `202`. All three routes need `project:deploy` on the
//!   project (a check is an unshipped artifact whose log names draft code),
//!   every read is project-confined (a foreign id is a 404), and admission is
//!   audited (`build.start`).
//! - `GET .../builds/{build_id}`: the receipt. Terminal rows expose the
//!   documented [`crate::host::builds::RECEIPT_TTL_SECS`] horizon; past it
//!   the read is a typed `410 build_receipt_expired` instead of a silent 404.
//! - `GET .../builds/{build_id}/log?offset=N`: the bounded log, byte-paged so
//!   a poller resumes exactly where it stopped. `eof` is true once the row is
//!   terminal and the caller read to the end.
//!
//! A build never creates a target, environment, deploy row, fleet or host,
//! and never moves desired/serving state: `host::builds` stops at the same
//! deploy-root validation the deploy pipeline uses, before its release step.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::farol_ingest::KeyRateLimiter;
use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::host::{builds, forge};
use crate::models::{now_iso, App};
use crate::AppState;

/// Max `idempotencyKey` length (project-create/commits parity).
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Per-principal admission budget: a check runs a real build (uid, cgroup,
/// package install), so one principal may not queue them without bound.
static BUILD_ADMISSION_LIMITER: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(60, Duration::from_secs(60)));

/// `POST /api/v1/projects/{project_id}/builds` body.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartBuildBody {
    /// Named draft ref to build: `refs/drafts/<id>`. Only a draft ref is
    /// accepted — a branch or bare sha names serving intent, which is a
    /// deploy, not a check.
    #[serde(rename = "ref")]
    pub source_ref: String,
    /// Stable retry key (required, non-empty, at most 128 bytes). Repeating
    /// it with the same body replays the first build; a different body is a
    /// 409. The field is required; an empty value is a 400 on the same route.
    pub idempotency_key: String,
}

/// One build receipt/status.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    /// Stable build id.
    pub id: String,
    /// Project the build belongs to.
    pub project_id: String,
    /// The draft ref that was built (`refs/drafts/<id>`).
    #[serde(rename = "ref")]
    pub source_ref: String,
    /// The exact commit pinned at admission.
    pub sha: String,
    /// `queued`, `running`, `success`, `failed` or `stale`. `stale` is a
    /// terminal outcome of unknown result (runner restart, lifetime cut,
    /// pinned input unavailable); newer code was never substituted.
    pub status: String,
    /// One-line failure reason for `failed`/`stale` receipts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether older log bytes were dropped from the bounded tail.
    pub log_truncated: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// End of the documented receipt read horizon (terminal rows only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_expires_at: Option<String>,
}

impl Build {
    fn from_row(row: builds::BuildRow) -> Self {
        let receipt_expires_at = row.receipt_expires_at();
        Self {
            id: row.id,
            project_id: row.project_id,
            source_ref: row.source_ref,
            sha: row.sha,
            status: row.status,
            error: row.error,
            log_truncated: row.log_truncated != 0,
            created_at: row.created_at,
            updated_at: row.updated_at,
            started_at: row.started_at,
            finished_at: row.finished_at,
            receipt_expires_at,
        }
    }
}

/// `GET .../builds/{build_id}/log` answer.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BuildLog {
    pub build_id: String,
    pub status: String,
    /// Log bytes from the requested `offset` to the current end (bounded
    /// tail; at most 64 KiB total).
    pub log: String,
    /// Byte offset this page starts at.
    pub offset: usize,
    /// Byte offset to pass as `offset` on the next poll.
    pub next_offset: usize,
    /// True once the build is terminal and the caller has read to the end.
    pub eof: bool,
    /// Whether older log bytes were dropped from the bounded tail.
    pub truncated: bool,
}

/// `GET .../builds/{build_id}/log` query.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct BuildLogQuery {
    /// Byte offset to resume from (the previous `nextOffset`); absent/0
    /// returns the whole bounded tail.
    #[serde(default)]
    #[param(required = false, minimum = 0)]
    pub offset: Option<usize>,
}

/// v2 route table for this module (parent merges it under the scoped-grant
/// middleware).
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/projects/{project_id}/builds", post(start_build_handler))
        .farol_route(
            "/projects/{project_id}/builds/{build_id}",
            get(build_status_handler),
        )
        .farol_route(
            "/projects/{project_id}/builds/{build_id}/log",
            get(build_log_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(start_build_handler, build_status_handler, build_log_handler),
    components(schemas(StartBuildBody, Build, BuildLog))
)]
pub(super) struct BuildsApi;

fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDeploy, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant cannot build this project"))
    }
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %e, "build check datastore failure");
    ApiError::internal_fixed("build check store unavailable")
}

/// Audit one admission outcome (append failure never fails the request).
async fn audit_start(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    let entry = authority::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: "build.start".to_string(),
        project_id: project_id.map(str::to_string),
        target_id: None,
        sha: sha.map(str::to_string),
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::write_audit(pool, &entry).await {
        tracing::warn!(error = %format!("{e:#}"), "build admission audit write failed");
    }
}

fn idem_key(raw: &str) -> Result<String, ApiError> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(ApiError::bad("idempotencyKey is required"));
    }
    if key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(ApiError::bad("idempotencyKey is at most 128 bytes"));
    }
    Ok(key.to_string())
}

fn body_hash(source_ref: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_ref.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn idempotency_mismatch() -> ApiError {
    ApiError::conflict_code(
        "idempotency_key_mismatch",
        "idempotency key was already used for a different request",
    )
}

/// Load the receipt one key names plus the body hash it stored: `None` when
/// absent or self-healed (a receipt whose row no longer exists is dropped so
/// the key can be reused).
async fn receipt_build(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
) -> Result<Option<(builds::BuildRow, String)>, ApiError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT build_id, body_hash FROM build_idempotency WHERE project_id = ? AND idem_key = ?",
    )
    .bind(project_id)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some((build_id, hash)) = row else {
        return Ok(None);
    };
    match builds::get(pool, project_id, &build_id)
        .await
        .map_err(internal)?
    {
        Some(row) => Ok(Some((row, hash))),
        None => {
            let _ =
                sqlx::query("DELETE FROM build_idempotency WHERE project_id = ? AND idem_key = ?")
                    .bind(project_id)
                    .bind(key)
                    .execute(pool)
                    .await;
            Ok(None)
        }
    }
}

/// MCP/HTTP shared admission: pin a named draft's exact tip and queue one
/// non-serving build. Returns `(build, created)`.
pub async fn start_build(
    state: &AppState,
    access: &Access,
    project: &str,
    body: StartBuildBody,
) -> Result<(Build, bool), ApiError> {
    let project = project.trim();
    let app = match super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await
    {
        Ok(app) => app,
        Err(error) => {
            if matches!(error, ApiError::Forbidden(_)) {
                // Scope denials are admissions too: audit them (no project id,
                // the path value is unvalidated before the scope check).
                audit_start(&state.pool, access, None, None, "denied").await;
            }
            return Err(error);
        }
    };
    let source_ref = body.source_ref.trim().to_string();
    if !forge::is_draft_ref(&source_ref) {
        audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
        return Err(ApiError::bad(
            "ref must be a named draft ref (refs/drafts/<id>); branches and shas are deploy inputs",
        ));
    }
    let key = idem_key(&body.idempotency_key)?;
    let limit = BUILD_ADMISSION_LIMITER.decision(
        &format!("build-admission:{}", access.principal_id),
        Instant::now(),
    );
    if let Err(retry_after) = limit {
        audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
        return Err(ApiError::rate_limited(retry_after.as_secs().max(1)));
    }
    // Replay first: an accepted build is pinned, so the ref may have moved
    // or been deleted since — the retry still names the attempt it created.
    let hash = body_hash(&source_ref);
    if let Some((row, stored)) = receipt_build(&state.pool, &app.id, &key).await? {
        if stored != hash {
            audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
            return Err(idempotency_mismatch());
        }
        if expired(&row) {
            audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "denied").await;
            return Err(ApiError::gone_code(
                "build_receipt_expired",
                "the accepted build receipt is past its 24 hour read horizon; use a new idempotencyKey",
            ));
        }
        audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "ok").await;
        return Ok((Build::from_row(row), false));
    }
    // Resolve the draft tip once. Everything after this point is pinned to
    // `sha`; the ref is never re-read by the worker.
    let bare = forge::read_mirror(state, &app.slug).await.map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "build admission: project mirror unavailable");
        ApiError::internal_fixed("project mirror unavailable")
    })?;
    let sha = forge::resolve_ref(&bare, &source_ref).await.map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("not found") {
            ApiError::not_found("unknown draft ref (commit to refs/drafts/<id> first)")
        } else {
            tracing::warn!(error = %msg, "build admission: draft ref did not resolve");
            ApiError::bad("draft ref is invalid")
        }
    })?;
    // A pre-check keeps an obviously capped project from pinning bytes; the
    // authoritative check runs inside the admission transaction below.
    let active = builds::active_count(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    if active >= builds::MAX_ACTIVE_PER_PROJECT {
        audit_start(&state.pool, access, Some(&app.id), Some(&sha), "denied").await;
        return Err(ApiError::busy(
            "build_queue_full",
            "this project already has the maximum number of queued or running builds",
        ));
    }
    let build_id = crate::models::new_id();
    let input_key = builds::input_key(&app.slug, &build_id);
    // Pin the exact source while holding the app's WAL lock: pushes, server
    // ref moves, rename and delete serialize on it, so the copied bundle is
    // provably the commit resolved above. The guard is held through the
    // admission transaction so a delete cannot win between pin and row.
    let _pin_guard = state.wal.lock(&app.slug).await;
    let Some(current) = crate::db::get_app(&state.pool, &app.id)
        .await
        .map_err(internal)?
    else {
        return Err(ApiError::not_found("project not found"));
    };
    // A rename that committed while this admission waited for the lock
    // moved the slug; the lock we hold belongs to the freed one, so retrying
    // under the new slug is the only safe answer (never write a pin under a
    // prefix the renamed app no longer owns).
    if current.slug != app.slug {
        return Err(ApiError::busy(
            "project_moved",
            "the project was renamed while this build was admitted; retry",
        ));
    }
    if let Err(e) = builds::pin_input(state, &app, &build_id, &source_ref, &sha, &input_key).await {
        tracing::warn!(
            slug = %app.slug,
            sha = %sha,
            error = %format!("{e:#}"),
            "build admission: could not pin the source"
        );
        audit_start(&state.pool, access, Some(&app.id), Some(&sha), "failed").await;
        return Err(ApiError::busy(
            "build_input_unavailable",
            "the project source could not be pinned for a build; retry shortly",
        ));
    }
    let admission = admit(
        state,
        access,
        &app,
        &source_ref,
        &sha,
        &key,
        &hash,
        &build_id,
        &input_key,
    )
    .await;
    match admission {
        Ok(Some(row)) => {
            audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "ok").await;
            Ok((Build::from_row(row), true))
        }
        Ok(None) => {
            // A concurrent request with the same key won after our pin: drop
            // the orphan object (no committed row names it) and replay the
            // winner, including its horizon.
            let _ = crate::host::s3::s3_delete_key(&state.config, &input_key).await;
            let (row, _) = receipt_build(&state.pool, &app.id, &key)
                .await?
                .ok_or_else(|| ApiError::internal_fixed("idempotency receipt vanished"))?;
            if expired(&row) {
                audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "denied").await;
                return Err(ApiError::gone_code(
                    "build_receipt_expired",
                    "the accepted build receipt is past its 24 hour read horizon; use a new idempotencyKey",
                ));
            }
            audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "ok").await;
            Ok((Build::from_row(row), false))
        }
        // `admit` only fails before it commits (pin/cap/conflict): the pin is
        // unreferenced and may be dropped. A committed admission never
        // reaches this arm, so a live receipt's pin is never deleted.
        Err(e) => {
            let _ = crate::host::s3::s3_delete_key(&state.config, &input_key).await;
            Err(e)
        }
    }
}

/// The admission transaction: re-check the receipt and the cap, then write
/// the row and its receipt together. `Ok(None)` means another request with
/// the same key won the race.
#[allow(clippy::too_many_arguments)] // the admission row's own fields
async fn admit(
    state: &AppState,
    access: &Access,
    app: &App,
    source_ref: &str,
    sha: &str,
    key: &str,
    hash: &str,
    build_id: &str,
    input_key: &str,
) -> Result<Option<builds::BuildRow>, ApiError> {
    let mut tx = authority::begin_immediate(&state.pool)
        .await
        .map_err(internal)?;
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT build_id, body_hash FROM build_idempotency WHERE project_id = ? AND idem_key = ?",
    )
    .bind(&app.id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    if let Some((build_id, stored)) = existing {
        tx.rollback().await.ok();
        if stored != hash {
            audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
            return Err(idempotency_mismatch());
        }
        // Another admission with this key won between the pre-check and the
        // transaction: the caller drops its orphan pin and replays that row
        // (200), not a second created result.
        return match builds::get(&state.pool, &app.id, &build_id)
            .await
            .map_err(internal)?
        {
            Some(_) => Ok(None),
            None => Err(ApiError::internal("idempotency receipt lost its build row")),
        };
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM project_build WHERE project_id = ? AND status IN ('queued','running')",
    )
    .bind(&app.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    if active >= builds::MAX_ACTIVE_PER_PROJECT {
        tx.rollback().await.ok();
        audit_start(&state.pool, access, Some(&app.id), Some(sha), "denied").await;
        return Err(ApiError::busy(
            "build_queue_full",
            "this project already has the maximum number of queued or running builds",
        ));
    }
    let now = now_iso();
    sqlx::query(
        "INSERT INTO project_build \
         (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'queued', '▸ queued\n', 0, ?, ?)",
    )
    .bind(build_id)
    .bind(&app.id)
    .bind(source_ref)
    .bind(sha)
    .bind(input_key)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    sqlx::query(
        "INSERT INTO build_idempotency \
         (project_id, idem_key, principal_id, build_id, body_hash, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&app.id)
    .bind(key)
    .bind(&access.principal_id)
    .bind(build_id)
    .bind(hash)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    // Constructed from the values just committed: a post-commit read failure
    // must never make the caller drop a pin a live row names.
    Ok(Some(builds::BuildRow {
        id: build_id.to_string(),
        project_id: app.id.clone(),
        source_ref: source_ref.to_string(),
        sha: sha.to_string(),
        input_key: input_key.to_string(),
        status: "queued".to_string(),
        error: None,
        log: "▸ queued\n".to_string(),
        log_truncated: 0,
        log_seq_base: 0,
        created_at: now.clone(),
        updated_at: now,
        started_at: None,
        finished_at: None,
    }))
}

fn expired(row: &builds::BuildRow) -> bool {
    row.receipt_expired(chrono::Utc::now())
}

/// MCP/HTTP shared read: one build receipt, project-confined.
pub async fn get_build(
    state: &AppState,
    access: &Access,
    project: &str,
    build_id: &str,
) -> Result<Build, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project.trim(),
        require_project_deploy,
    )
    .await?;
    let row = builds::get(&state.pool, &app.id, build_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("build not found"))?;
    if expired(&row) {
        return Err(ApiError::gone_code(
            "build_receipt_expired",
            "this build receipt is past its 24 hour read horizon",
        ));
    }
    Ok(Build::from_row(row))
}

/// MCP/HTTP shared read: one build's bounded log page, project-confined.
pub async fn get_build_log(
    state: &AppState,
    access: &Access,
    project: &str,
    build_id: &str,
    query: BuildLogQuery,
) -> Result<BuildLog, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project.trim(),
        require_project_deploy,
    )
    .await?;
    let row = builds::get(&state.pool, &app.id, build_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("build not found"))?;
    if expired(&row) {
        return Err(ApiError::gone_code(
            "build_receipt_expired",
            "this build receipt is past its 24 hour read horizon",
        ));
    }
    let offset = query.offset.unwrap_or(0).min(row.log.len());
    // Never cut a UTF-8 sequence: a stored log is valid UTF-8, so advance to
    // the next boundary when the caller's offset lands inside a character.
    let mut start = offset;
    while start < row.log.len() && !row.log.is_char_boundary(start) {
        start += 1;
    }
    let log = row.log[start..].to_string();
    let next_offset = row.log.len();
    let eof = row.is_terminal();
    Ok(BuildLog {
        build_id: row.id,
        status: row.status,
        log,
        offset: start,
        next_offset,
        eof,
        truncated: row.log_truncated != 0,
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/builds",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = StartBuildBody,
    responses(
        (status = 202, description = "Build accepted (source pinned) and queued", body = Build),
        (status = 200, description = "Replay: the idempotency key already accepted this build", body = Build),
        (status = 409, description = "The idempotency key was used for a different request (typed code idempotency_key_mismatch)"),
        (status = 410, description = "The replayed receipt is past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn start_build_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<StartBuildBody>,
) -> Result<Response, ApiError> {
    let (build, created) = start_build(&state, &access, &project_id, body).await?;
    let status = if created {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(build)).into_response())
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/builds/{build_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("build_id" = String, Path, description = "Build id")
    ),
    responses(
        (status = 200, description = "The build receipt", body = Build),
        (status = 410, description = "Receipt past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn build_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, build_id)): Path<(String, String)>,
) -> Result<Json<Build>, ApiError> {
    get_build(&state, &access, &project_id, &build_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/builds/{build_id}/log",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("build_id" = String, Path, description = "Build id"),
        BuildLogQuery
    ),
    responses(
        (status = 200, description = "The bounded build log", body = BuildLog),
        (status = 410, description = "Receipt past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn build_log_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, build_id)): Path<(String, String)>,
    Query(query): Query<BuildLogQuery>,
) -> Result<Json<BuildLog>, ApiError> {
    get_build_log(&state, &access, &project_id, &build_id, query)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
        crate::host::exec::run_cmd(
            "git",
            args,
            Some(dir),
            &[
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ],
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    /// A project with one commit on `refs/drafts/<draft>` in the push mirror,
    /// published through the same CAS path a server-side commit uses.
    async fn seed_draft(h: &Harness, slug: &str, draft: &str) -> (crate::models::App, String) {
        let app = h.seed_app(slug).await;
        let work = h.dir.join(format!("work-{slug}-{draft}"));
        std::fs::create_dir_all(work.join("src")).expect("worktree");
        std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let bare = crate::host::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/drafts/seed",
            ],
        )
        .await;
        let refname = format!("refs/drafts/{draft}");
        crate::host::forge::publish_refname(&h.state, &app, &refname, None, Some(&sha))
            .await
            .expect("publish draft");
        (app, sha)
    }

    async fn grant_token(h: &Harness, scopes: &str, project: &str) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(crate::models::new_id())
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let pid: String =
            sqlx::query_scalar("SELECT id FROM principal ORDER BY rowid DESC LIMIT 1")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, 'project', ?, ?)",
        )
        .bind(crate::models::new_id())
        .bind(&pid)
        .bind(crate::authority::bearer_digest(&token))
        .bind(scopes)
        .bind(project)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn req(
        h: &Harness,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let bytes = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(bytes).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let raw = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()))
        };
        (status, value)
    }

    fn start_body(draft: &str, key: &str) -> Value {
        json!({ "ref": format!("refs/drafts/{draft}"), "idempotencyKey": key })
    }

    /// The pinned input object is a real git bundle that contains exactly the
    /// pinned sha — never a live ref's newer bytes.
    async fn pinned_bundle_heads(h: &Harness, slug: &str, app: &crate::models::App) -> Vec<String> {
        let key = format!("build-checks/{slug}/");
        let objects: Vec<String> = h.s3_objects.lock().unwrap().keys().cloned().collect();
        let mut found = Vec::new();
        for stored in objects {
            if !stored.ends_with(".bundle") || !stored.starts_with(&key) {
                continue;
            }
            let Some(bytes) = crate::testutil::stub_object_bytes(&h.s3_objects, &stored) else {
                continue;
            };
            let path = h
                .dir
                .join(format!("pinned-{}.bundle", stored.replace('/', "-")));
            std::fs::write(&path, bytes).unwrap();
            let out = crate::host::exec::run_cmd(
                "git",
                &["bundle", "list-heads", path.to_str().unwrap()],
                None,
                &[],
                std::time::Duration::from_secs(30),
            )
            .await
            .expect("bundle list-heads");
            found.extend(
                out.lines()
                    .filter_map(|line| line.split_whitespace().next().map(str::to_string)),
            );
        }
        let _ = app;
        found
    }

    #[tokio::test]
    async fn admission_rejects_bad_inputs_and_scopes() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-bad", "d1").await;
        let reader = grant_token(&h, r#"["project:read"]"#, &app.id).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        // Scope first: project:read cannot admit a build.
        let (status, _) = req(&h, "POST", &base, &reader, Some(start_body("d1", "k1"))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Scope-denied admissions are audited like other denials.
        let denied: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'build.start' AND outcome = 'denied'",
        )
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert!(denied >= 1, "denied admission must be audited");

        // Only a named draft ref is accepted.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &deploy,
            Some(json!({ "ref": "refs/heads/main", "idempotencyKey": "k2" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The key is required.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &deploy,
            Some(json!({ "ref": "refs/drafts/d1" })),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
            "a missing key is refused: {status}"
        );

        // An unknown draft is a 404, never an invented SHA.
        let (status, _) = req(&h, "POST", &base, &deploy, Some(start_body("nope", "k3"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Scope is checked before any existence lookup: a grant for one
        // project learns nothing about another (403, never a project oracle).
        let other = h.seed_app("builds-other").await;
        let other_grant = grant_token(&h, r#"["project:deploy"]"#, &other.id).await;
        let (status, _) = req(&h, "GET", &format!("{base}/anything"), &other_grant, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let _ = sha;
    }

    #[tokio::test]
    async fn admission_pins_exact_source_and_replays_without_deploy_state() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-pin", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "pin-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["sha"], sha.as_str());
        assert_eq!(body["ref"], "refs/drafts/d1");
        assert_eq!(body["status"], "queued");
        let build_id = body["id"].as_str().unwrap().to_string();

        // The accepted work is pinned in a runner-owned bundle that contains
        // the exact sha, so moving/deleting the draft cannot change it.
        let pinned = format!("build-checks/{}/{build_id}.bundle", app.slug);
        assert!(
            h.s3_objects.lock().unwrap().contains_key(&pinned),
            "pinned input missing"
        );
        assert!(
            pinned_bundle_heads(&h, &app.slug, &app)
                .await
                .contains(&sha),
            "pinned bundle does not carry the accepted sha"
        );
        crate::host::forge::publish_refname(&h.state, &app, "refs/drafts/d1", Some(&sha), None)
            .await
            .expect("delete draft");

        // Same key + body replays the same attempt, even after the ref moved.
        let (status, again) = req(&h, "POST", &base, &token, Some(start_body("d1", "pin-1"))).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], build_id);
        assert_eq!(again["sha"], sha.as_str());

        // No deploy machine state was touched: no target, no environment, no
        // deploy row, and the app still does not serve.
        let targets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployment_target")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        let envs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM environment")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        let deploys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!((targets, envs, deploys), (0, 0, 0));
        let fresh = crate::db::get_app(&h.state.pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.last_deploy_sha, None);
        assert_eq!(fresh.status, app.status);
    }

    #[tokio::test]
    async fn reused_key_with_different_body_is_a_typed_conflict() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-conflict", "d1").await;
        let (_, _) = seed_draft(&h, "builds-conflict-d2", "d2").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        // Publish d2 on the same app.
        let bare = crate::host::forge::read_mirror(&h.state, &app.slug)
            .await
            .unwrap();
        let sha = crate::host::forge::resolve_ref(&bare, "refs/drafts/d1")
            .await
            .unwrap();
        crate::host::forge::publish_refname(&h.state, &app, "refs/drafts/d2", None, Some(&sha))
            .await
            .unwrap();

        let (status, _) = req(&h, "POST", &base, &token, Some(start_body("d1", "shared"))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d2", "shared"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "idempotency_key_mismatch");
    }

    #[tokio::test]
    async fn per_project_queue_cap_and_reads_are_typed_and_confined() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-cap", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "cap-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let build_id = body["id"].as_str().unwrap().to_string();

        // Reads: own build works (deploy scope), a foreign project's id is a
        // 404 both for the receipt and its log.
        let (status, got) = req(&h, "GET", &format!("{base}/{build_id}"), &token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got["sha"], sha.as_str());
        let (status, log) = req(
            &h,
            "GET",
            &format!("{base}/{build_id}/log?offset=0"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(log["buildId"], build_id);
        assert_eq!(log["offset"], 0);
        assert_eq!(log["eof"], false);
        assert!(log["log"].as_str().unwrap().contains("queued"));
        let other = h.seed_app("builds-cap-other").await;
        let other_token = grant_token(&h, r#"["project:deploy"]"#, &other.id).await;
        let (status, _) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/builds/{build_id}", other.id),
            &other_token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = req(&h, "GET", &format!("{base}/no-such-build"), &token, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Queue bound: fill the remaining slots, then admission sheds load.
        for _ in 0..(builds::MAX_ACTIVE_PER_PROJECT - 1) {
            let now = now_iso();
            sqlx::query(
                "INSERT INTO project_build \
                 (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
                 VALUES (?, ?, 'refs/drafts/fill', ?, '', 'queued', '', 0, ?, ?)",
            )
            .bind(crate::models::new_id())
            .bind(&app.id)
            .bind(&sha)
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "cap-2"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "build_queue_full");

        // Terminal receipt past its horizon: typed 410 on both reads.
        let old = (chrono::Utc::now() - chrono::Duration::hours(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE project_build SET status = 'success', finished_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&build_id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, body) = req(&h, "GET", &format!("{base}/{build_id}"), &token, None).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["code"], "build_receipt_expired");
        let (status, _) = req(&h, "GET", &format!("{base}/{build_id}/log"), &token, None).await;
        assert_eq!(status, StatusCode::GONE);
    }

    #[tokio::test]
    async fn restart_recovery_is_stale_and_queue_sweep_fails_old_rows() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-recover", "d1").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, started_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/x/y.bundle', 'running', '', 0, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind(&sha)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::recover_running(&h.state.pool).await;
        let row = builds::get(&h.state.pool, &app.id, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "stale");
        assert!(row.error.unwrap().contains("restart"));
        assert!(row.log.contains("interrupted"));

        // A queued row past the queue bound fails with the reason on its log.
        let old = (chrono::Utc::now() - chrono::Duration::seconds(builds::QUEUE_MAX_SECS + 60))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let queued = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/x/z.bundle', 'queued', '', 0, ?, ?)",
        )
        .bind(&queued)
        .bind(&app.id)
        .bind(&sha)
        .bind(&old)
        .bind(&old)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::sweep(&h.state.pool, &h.state.config).await;
        let row = builds::get(&h.state.pool, &app.id, &queued)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.log.contains("timed out in the queue"));
    }

    /// The global heavy-job pool bounds checks against deploys/CI: with the
    /// (injected) gate held a drive pass claims nothing; releasing it lets
    /// the serving path claim and run the row. No sweep or process-global
    /// gate is involved, so neither timing nor test order can make this pass
    /// vacuously.
    #[tokio::test]
    async fn heavy_gate_bounds_cross_app_contention() {
        use crate::host::deploy::{HeavyGate, HeavyPriority};
        let h = Harness::new().await;
        let app = h.seed_app("builds-gate").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/builds-gate/missing.bundle', 'queued', '', 0, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let gate: &'static HeavyGate = Box::leak(Box::new(HeavyGate::new(1)));
        let held = gate.acquire(HeavyPriority::Preview).await;
        let pass = crate::host::builds::drive_one(
            &h.state.pool,
            &h.state.config,
            &h.state.deploying,
            gate,
        );
        tokio::pin!(pass);
        // `timeout` (not a raw sleep) is the repo's allowed wall-clock bound:
        // if the pass completed without a permit it would return inside the
        // window, so this assertion is what proves the gate blocked it.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut pass)
                .await
                .is_err(),
            "a pass without a heavy permit must not claim work"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM project_build WHERE id = ?")
            .bind(&id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!(status, "queued");
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut pass)
            .await
            .expect("pass after the permit is released")
            .expect("pass");
        // The pinned object is absent from the stub store: the run must close
        // `stale` (unknown), never `failed`.
        let (status, error): (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(status, "stale", "{error:?}");
    }

    /// GC only considers pins older than the cutoff, and the window rotates
    /// so every candidate is eventually examined.
    #[tokio::test]
    async fn gc_cutoff_rotation_and_row_existence() {
        let old = json!({
            "Key": "build-checks/slug/orphan.bundle",
            "LastModified": "2026-01-01T00:00:00.000Z"
        });
        let fresh = json!({
            "Key": "build-checks/slug/fresh.bundle",
            "LastModified": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
        let candidates = builds::orphan_pin_candidates(
            &[old, fresh],
            chrono::Utc::now() - chrono::Duration::hours(1),
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1, "orphan");
        assert_eq!(builds::rotated_indices(3, 2, 2), vec![2, 0]);
        assert_eq!(builds::rotated_indices(0, 0, 2), Vec::<usize>::new());

        let h = Harness::new().await;
        let app = h.seed_app("builds-gc").await;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES ('known-build', ?, 'refs/drafts/d1', ?, 'build-checks/builds-gc/known-build.bundle', 'success', '', 0, ?, ?)",
        )
        .bind(&app.id)
        .bind("d".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        {
            let mut store = h.s3_objects.lock().unwrap();
            store.insert(
                "build-checks/builds-gc/known-build.bundle".to_string(),
                "known".to_string(),
            );
            store.insert(
                "build-checks/builds-gc/orphan.bundle".to_string(),
                "orphan".to_string(),
            );
        }
        builds::gc_orphan_pins_pass(
            &h.state.pool,
            &h.state.config,
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .unwrap();
        let store = h.s3_objects.lock().unwrap();
        assert!(store.contains_key("build-checks/builds-gc/known-build.bundle"));
        assert!(
            !store.contains_key("build-checks/builds-gc/orphan.bundle"),
            "a pin with no row must be deleted"
        );
    }

    /// A rename between loading the row and the download is retried against
    /// the committed key, not failed on the stale one.
    #[tokio::test]
    async fn fetch_retries_a_renamed_pin_key() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-fetch-retry").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, ?, 'running', '', 0, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("e".repeat(40))
        .bind(format!("build-checks/old/{id}.bundle"))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        // Snapshot before the rename (the worker's loaded row).
        let stale_row = builds::get(&h.state.pool, &app.id, &id)
            .await
            .unwrap()
            .unwrap();
        let new_key = format!("build-checks/new/{id}.bundle");
        sqlx::query("UPDATE project_build SET input_key = ? WHERE id = ?")
            .bind(&new_key)
            .bind(&id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        h.s3_objects
            .lock()
            .unwrap()
            .insert(new_key.clone(), "not a git bundle".to_string());
        let work = h.dir.join("fetch-retry-work");
        std::fs::create_dir_all(&work).unwrap();
        let err = builds::fetch_pinned(&h.state.pool, &h.state.config, &stale_row, &work)
            .await
            .expect_err("the placeholder is not a bundle");
        assert!(
            format!("{err:#}").contains(&new_key),
            "must retry the committed key, got: {err:#}"
        );
    }

    /// Rename closes queued checks and rewrites every remaining key, so a
    /// running fetch retries the moved object and no key points at the old
    /// prefix.
    #[tokio::test]
    async fn rename_stales_queued_and_rewrites_pins() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-rename").await;
        let now = now_iso();
        for (id, status) in [("q1", "queued"), ("r1", "running")] {
            sqlx::query(
                "INSERT INTO project_build \
                 (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
                 VALUES (?, ?, 'refs/drafts/d1', ?, ?, ?, '', 0, ?, ?)",
            )
            .bind(id)
            .bind(&app.id)
            .bind("b".repeat(40))
            .bind(format!("build-checks/old-slug/{id}.bundle"))
            .bind(status)
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        builds::on_slug_moved(
            &h.state.pool,
            &app.id,
            "build-checks/old-slug/",
            "build-checks/new-slug/",
        )
        .await
        .unwrap();
        let (queued, key, error): (String, String, Option<String>) =
            sqlx::query_as("SELECT status, input_key, error FROM project_build WHERE id = 'q1'")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(queued, "stale");
        assert!(error.unwrap().contains("renamed"));
        assert_eq!(key, "build-checks/new-slug/q1.bundle");
        let (running, key): (String, String) =
            sqlx::query_as("SELECT status, input_key FROM project_build WHERE id = 'r1'")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(running, "running", "a running build must not be disturbed");
        assert_eq!(key, "build-checks/new-slug/r1.bundle");
    }

    /// A replay past the receipt horizon is a typed 410, not a forever-200
    /// burned key.
    #[tokio::test]
    async fn replay_after_expiry_is_typed_gone() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-expire", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "exp-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        let old = (chrono::Utc::now() - chrono::Duration::hours(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE project_build SET status = 'success', finished_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "exp-1"))).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["code"], "build_receipt_expired");
    }

    /// The measured builder stage persists on a running build row and
    /// survives the terminal close; a row that never ran the builder stays
    /// NULL (unknown, never 0) and a late write cannot attach to a row
    /// another writer already closed.
    #[tokio::test]
    async fn build_stage_measurement_persists_only_while_running() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-stage").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, started_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/builds-stage/x.bundle', 'running', '', 0, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::set_build_stage_ms(&h.state.pool, &id, 321)
            .await
            .expect("persist stage");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, Some(321));

        // The terminal close keeps the measured value; a late write is a
        // no-op because the row is no longer running.
        builds::close(&h.state.pool, &id, builds::SUCCESS, None, "✓ build ok\n")
            .await
            .expect("close");
        builds::set_build_stage_ms(&h.state.pool, &id, 999)
            .await
            .expect("late write is a no-op");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, Some(321), "a closed row keeps its measurement");

        // A queued row never ran the builder: unknown stays NULL.
        let queued = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, '', 'queued', '', 0, ?, ?)",
        )
        .bind(&queued)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::set_build_stage_ms(&h.state.pool, &queued, 42)
            .await
            .expect("queued row ignores the write");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&queued)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, None, "no builder stage is NULL, never 0");
    }
}
