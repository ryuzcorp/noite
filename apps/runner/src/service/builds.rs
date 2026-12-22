//! Non-serving build checks: draft admission, receipts, and bounded logs.
//!
//! The implementation behind `POST /api/v1/projects/{id}/builds` and the
//! status/log reads. Same layering as the other service modules: handlers
//! decode, call one function here, and encode.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::models::{now_iso, App};
use crate::AppState;
use crate::{deploy::builds, git::forge};

use super::limits::KeyRateLimiter;

/// Max `idempotencyKey` length (project-create/commits parity).
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Per-principal-per-project admission budget: a check runs a real build
/// (uid, cgroup, package install), so one principal may not queue them
/// without bound on any one project.
static BUILD_ADMISSION_LIMITER: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(60, Duration::from_secs(60)));

/// Limiter key for the build-admission budget: principal *and* project, the
/// same split as the commit-mutation budget.
pub(crate) fn admission_limit_key(principal_id: &str, project_id: &str) -> String {
    format!("build-admission:{principal_id}:{project_id}")
}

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
    /// Optional post-build check script: a `package.json` script *name* the
    /// worker runs after the build stage validates, in the build step's own
    /// sandbox (`^[a-z0-9][a-z0-9:_-]{0,63}$`, else 400). A failing script
    /// fails the build; a name `package.json` does not carry is `missing`
    /// and the build alone decides. Omitted runs no script at all.
    #[serde(default)]
    pub script: Option<String>,
}

/// One check script's outcome on a build receipt.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BuildScript {
    /// The requested `package.json` script name.
    pub name: String,
    /// `pending` (no result: never ran, interrupted, or cut by the run's
    /// time budget), `passed`, `failed` or `missing`.
    pub status: String,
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
    /// The requested check script and its outcome. Absent when no script
    /// was requested (and on every pre-313 receipt): no script ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<BuildScript>,
}

impl Build {
    fn from_row(row: builds::BuildRow) -> Self {
        let receipt_expires_at = row.receipt_expires_at();
        let script = match (row.script_name, row.script_status) {
            (Some(name), Some(status)) => Some(BuildScript { name, status }),
            _ => None,
        };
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
            script,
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

/// Whether `name` is a valid check script *name*
/// (`^[a-z0-9][a-z0-9:_-]{0,63}$`): a name, never a command. ASCII-only, so
/// byte indexing is exact.
pub(crate) fn valid_script_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes[1..]
            .iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b':' | b'_' | b'-'))
}

fn body_hash(source_ref: &str, script: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_ref.as_bytes());
    // A request without `script` hashes exactly as before (byte for byte),
    // so old receipts replay unchanged; any script joins the hash, so the
    // same key with a different script is a 409.
    if let Some(name) = script {
        hasher.update([0u8]);
        hasher.update(b"script");
        hasher.update([0u8]);
        hasher.update(name.as_bytes());
    }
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
    let app = match super::projects::resolve_scoped_project(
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
    let script = match body.script.as_deref() {
        None => None,
        Some(name) if valid_script_name(name) => Some(name.to_string()),
        Some(_) => {
            audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
            return Err(ApiError::bad(
                "script must be a package.json script name: 1-64 characters, lowercase letters, digits, ':' '_' '-'",
            ));
        }
    };
    // Same principal+project keying as the commit-mutation budget: one
    // service principal fronting many projects gets a full budget per
    // project. The app id (not the path value) is canonical here because
    // the check runs after project resolution.
    let limit = BUILD_ADMISSION_LIMITER.decision(
        &admission_limit_key(&access.principal_id, &app.id),
        Instant::now(),
    );
    if let Err(retry_after) = limit {
        audit_start(&state.pool, access, Some(&app.id), None, "denied").await;
        return Err(ApiError::rate_limited(retry_after.as_secs().max(1)));
    }
    // Replay first: an accepted build is pinned, so the ref may have moved
    // or been deleted since — the retry still names the attempt it created.
    let hash = body_hash(&source_ref, script.as_deref());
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
    let input_key = builds::pin_ref(&build_id);
    // Pin the exact source while holding the app's WAL lock: pushes and
    // delete serialize on it, so the pushed pin is provably the commit
    // resolved above. The guard is held through the admission transaction
    // so a delete cannot win between pin and row.
    let _pin_guard = state.wal.lock(&app.slug).await;
    let Some(current) = crate::db::get_app(&state.pool, &app.id)
        .await
        .map_err(internal)?
    else {
        return Err(ApiError::not_found("project not found"));
    };
    // A rename that committed while this admission waited for the lock
    // moved the slug; the lock we hold belongs to the freed one, so retrying
    // under the new slug is the only safe answer. Pins are keyed by project
    // id, so the retry pins the same repo either way.
    if current.slug != app.slug {
        return Err(ApiError::busy(
            "project_moved",
            "the project was renamed while this build was admitted; retry",
        ));
    }
    if let Err(e) =
        builds::pin_input(&state.pool, &state.config, &app.id, &bare, &build_id, &sha).await
    {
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
        script.as_deref(),
    )
    .await;
    match admission {
        Ok(Some(row)) => {
            audit_start(&state.pool, access, Some(&app.id), Some(&row.sha), "ok").await;
            Ok((Build::from_row(row), true))
        }
        Ok(None) => {
            // A concurrent request with the same key won after our pin: drop
            // the orphan pin (no committed row names it) and replay the
            // winner, including its horizon.
            let _ = builds::unpin_input(&state.pool, &state.config, &app.id, &build_id).await;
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
            let _ = builds::unpin_input(&state.pool, &state.config, &app.id, &build_id).await;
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
    script: Option<&str>,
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
    // A requested script starts `pending` (never ran): the worker moves it
    // to its outcome, and an interrupted run leaves it there.
    let script_status = script.map(|_| builds::SCRIPT_PENDING);
    sqlx::query(
        "INSERT INTO project_build \
         (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
          script_name, script_status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'queued', '▸ queued\n', 0, ?, ?, ?, ?)",
    )
    .bind(build_id)
    .bind(&app.id)
    .bind(source_ref)
    .bind(sha)
    .bind(input_key)
    .bind(script)
    .bind(script_status)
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
        script_name: script.map(str::to_string),
        script_status: script_status.map(str::to_string),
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
    let app = super::projects::resolve_scoped_project(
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
    let app = super::projects::resolve_scoped_project(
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The script-name gate is a name, never a command: the contract's
    /// `^[a-z0-9][a-z0-9:_-]{0,63}$`, byte-exact.
    #[test]
    fn script_name_validation_matches_the_contract() {
        for valid in ["a", "0", "verify", "lint:check_all-9", &"a".repeat(64)] {
            assert!(valid_script_name(valid), "{valid:?}");
        }
        for invalid in [
            "",
            "Verify",
            "VERIFY",
            "verify test",
            "verify;rm -rf /",
            "../escape",
            "-lead",
            "_lead",
            ":lead",
            "a:b;c",
            &"a".repeat(65),
            "é",
        ] {
            assert!(!valid_script_name(invalid), "{invalid:?}");
        }
    }

    /// The idempotency hash: omitting `script` hashes exactly as before
    /// (`sha256(ref)`, byte for byte), and any script joins the hash so the
    /// same key with a different script is a 409.
    #[test]
    fn body_hash_pins_omitted_and_scripts() {
        assert_eq!(
            body_hash("refs/drafts/d1", None),
            "a140e9d68445bca43385457e1f4efae19825ad0606c1f49e63ddb6301a22d91b"
        );
        assert_eq!(
            body_hash("refs/drafts/d1", Some("verify")),
            "ee31dcad663e17052300719e5fa8a0bee3544bf6f6d9b7d6634b2d64cf96a474"
        );
        assert_ne!(
            body_hash("refs/drafts/d1", Some("verify")),
            body_hash("refs/drafts/d1", Some("lint"))
        );
    }
}
