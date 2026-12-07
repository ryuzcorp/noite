//! v2 ops reads and settings (Farol SPEC-V2 §4.3 dashboard parity).
//!
//! Thin typed adapters over the same services the `/v1` routes use
//! (`service::observe`, `service::errors`, `service::env`,
//! `service::apps`, `service::domains`, `service::limits`), gated by the
//! scoped-grant middleware instead of `RUNNER_TOKEN`:
//!
//! - deploy history (`GET .../deployments`, keyset, newest first) and the
//!   production + preview target list (`GET .../targets`): `project:read`.
//! - metrics / breakdown / version, app log history (non-stream), error
//!   issues + detail: `project:read`. Error triage is a mutation, so it
//!   needs `project:deploy` like every other state change here.
//! - env vars: names always served, values masked (`secret: true`) unless
//!   the row is a `FLAG_*` toggle holding `1`/`0` — the same rule the
//!   control worker's `redactEnv` applies, so values never reach a
//!   browser. List needs `project:read`; set/delete need
//!   `project:deploy`. There is deliberately no full-value export: the
//!   `.dev.vars` pull stays out of v2 entirely.
//! - settings (safe project fields + domains + limits) read/update, plus
//!   granular domain and limit routes: reads `project:read`, mutations
//!   `project:deploy`. Instance-only surfaces (telemetry toggles, update
//!   status, ingest keys, backups) stay out.
//!
//! Scope is verified before any existence lookup: a grant that cannot read
//! a project gets 403 whether or not the row exists. Every mutation
//! appends an audit row with no secret or application values (the audit
//! entry has no value field at all). A grant holding only
//! `project:preview` — without `project:read` — sees none of this, so
//! preview grants never reach production secrets (§4.2 credential
//! separation); target-scoped grants are project-external here and read
//! as 403 on every route.

use axum::{
    extract::{Path, Query, State},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::deployment_target::{PinReason, TargetKind};
use crate::service;
use crate::AppState;

use super::farol_projects::{Project, TargetAttempt};

/// Default page size for `GET .../deployments`.
const DEFAULT_LIMIT: u16 = 50;
/// Hard cap: one page never carries more than this many attempts.
const MAX_LIMIT: u16 = 100;
/// Hard cap on one log-history read: the merged view already bounds itself
/// to the freshest rings, this only trims the tail the dashboard renders.
const MAX_LOG_LINES: usize = 500;

/// Keyset page over one project's deployment attempts, newest first.
/// `next_cursor` carries the next page's `cursor`, `None` on the last page.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentPage {
    pub deployments: Vec<TargetAttempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET .../deployments`: keyset cursor plus the filters
/// the dashboard needs (`status` is one persisted lifecycle name,
/// `targetId` one target row id).
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentListQuery {
    pub cursor: Option<String>,
    pub limit: Option<u16>,
    pub status: Option<String>,
    pub target_id: Option<String>,
}

impl DeploymentListQuery {
    fn effective_limit(&self) -> i64 {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64
    }
}

/// One routable target as the v2 API serves it: the committed pointers
/// plus the newest attempt's outcome, so the dashboard can render
/// production + preview branches with status in one fetch.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TargetSummary {
    /// Target row id.
    pub id: String,
    /// Owning project id.
    pub project_id: String,
    /// `production` or `preview`.
    pub kind: String,
    /// `production`, or `refs/heads/<branch>` for a preview.
    pub source_ref: String,
    /// What the target wants; `None` before the first deploy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_sha: Option<String>,
    /// What serves traffic; `None` when never routed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    /// The attempt that produced `serving_sha`, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_deployment_id: Option<String>,
    /// Monotonic generation fencing stale completions.
    pub current_generation: i64,
    /// Operator stop/rollback pin, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_reason: Option<String>,
    /// Newest attempt's lifecycle, when the target has attempts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// Newest attempt's row id, when the target has attempts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_deployment_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// One env row as v2 serves it: the name always travels, the value only
/// when it is not a secret. Masked rows carry `value: ""` with
/// `secret: true`, so a missing value and a redacted one read the same.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvVarView {
    pub name: String,
    pub value: String,
    pub secret: bool,
    pub updated_at: String,
}

/// `POST .../env` body: which variable to write.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetEnvBody {
    pub name: String,
    pub value: String,
}

/// One custom domain as settings serve it: the claim state without the
/// verification token (a credential that must never reach the browser).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDomain {
    pub hostname: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
}

/// The app's own limit overrides (`None` = platform default).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsLimits {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    pub sleep_after_s: Option<i64>,
}

/// Project settings as v2 serves them: safe identity fields plus the
/// domains and limits the settings panel edits. Buckets, prefixes, ports,
/// keys, configs, and import sources are never projected.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSettings {
    pub project: Project,
    pub domains: Vec<SettingsDomain>,
    pub limits: SettingsLimits,
}

/// `PATCH .../settings` body: every field optional, only present fields
/// are applied. `desiredState` is `running`|`stopped`; limit fields take
/// `None` (default) or a value, mirroring the v1 limits contract.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchSettingsBody {
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default)]
    pub client_rpm: Option<Option<i64>>,
    #[serde(default)]
    pub app_rpm: Option<Option<i64>>,
    #[serde(default)]
    pub memory_mb: Option<Option<i64>>,
    #[serde(default)]
    pub sleep_after_s: Option<Option<i64>>,
}

/// `PATCH .../errors/{fingerprint}` body: triage one issue.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageErrorBody {
    pub status: String,
}

/// `POST .../domains` body: which hostname to claim.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AddDomainBody {
    pub hostname: String,
}

/// `POST .../domains/verify` body: which claim to prove.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerifyDomainBody {
    pub hostname: String,
}

/// `PUT .../limits` body: per-app overrides, `None` = platform default.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PutLimitsBody {
    #[serde(default)]
    pub client_rpm: Option<i64>,
    #[serde(default)]
    pub app_rpm: Option<i64>,
    #[serde(default)]
    pub memory_mb: Option<i64>,
    #[serde(default)]
    pub sleep_after_s: Option<i64>,
}

/// Query shape of the metrics/log/error reads: the optional preview
/// environment scope plus the window or status each service takes.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct ScopeQuery {
    #[serde(default)]
    pub environment_id: Option<String>,
    #[serde(default)]
    pub hours: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct ErrorListQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub environment_id: Option<String>,
}

/// v2 route table for this module. The parent merges it into the combined
/// `/v2` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/projects/{project_id}/deployments",
            get(list_deployments_handler),
        )
        .route(
            "/v2/projects/{project_id}/targets",
            get(list_targets_handler),
        )
        .route("/v2/projects/{project_id}/metrics", get(metrics_handler))
        .route(
            "/v2/projects/{project_id}/metrics/breakdown",
            get(breakdown_handler),
        )
        .route(
            "/v2/projects/{project_id}/metrics/version",
            get(metrics_version_handler),
        )
        .route("/v2/projects/{project_id}/logs", get(log_history_handler))
        .route("/v2/projects/{project_id}/errors", get(error_list_handler))
        .route(
            "/v2/projects/{project_id}/errors/{fingerprint}",
            get(error_detail_handler).patch(triage_error_handler),
        )
        .route(
            "/v2/projects/{project_id}/env",
            get(list_env_handler).post(set_env_handler),
        )
        .route(
            "/v2/projects/{project_id}/env/{name}",
            delete(delete_env_handler),
        )
        .route(
            "/v2/projects/{project_id}/settings",
            get(get_settings_handler).patch(patch_settings_handler),
        )
        .route(
            "/v2/projects/{project_id}/domains",
            get(list_domains_handler).post(add_domain_handler),
        )
        .route(
            "/v2/projects/{project_id}/domains/verify",
            post(verify_domain_handler),
        )
        .route(
            "/v2/projects/{project_id}/domains/{hostname}",
            delete(remove_domain_handler),
        )
        .route(
            "/v2/projects/{project_id}/limits",
            get(get_limits_handler).put(put_limits_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses. (Query shapes and raw-JSON
/// service payloads stay out of the schema components.)
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_deployments_handler,
        list_targets_handler,
        metrics_handler,
        breakdown_handler,
        metrics_version_handler,
        log_history_handler,
        error_list_handler,
        error_detail_handler,
        triage_error_handler,
        list_env_handler,
        set_env_handler,
        delete_env_handler,
        get_settings_handler,
        patch_settings_handler,
        list_domains_handler,
        add_domain_handler,
        verify_domain_handler,
        remove_domain_handler,
        get_limits_handler,
        put_limits_handler
    ),
    components(schemas(
        DeploymentPage,
        TargetAttempt,
        TargetSummary,
        EnvVarView,
        SetEnvBody,
        ProjectSettings,
        SettingsDomain,
        SettingsLimits,
        PatchSettingsBody,
        TriageErrorBody,
        AddDomainBody,
        VerifyDomainBody,
        PutLimitsBody
    ))
)]
pub(super) struct OpsApi;

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant does not allow this operation"))
    }
}

fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDeploy, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant does not allow this operation"))
    }
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself, it only logs. Carries no values — the entry type has no value
/// field, so a secret can never reach the audit trail through these paths.
async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    target_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: Some(project_id.to_string()),
            target_id: target_id.map(str::to_string),
            sha: sha.map(str::to_string),
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(action, error = %format!("{e:#}"), "audit append failed");
    }
}

fn internal(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{e:#}"), "ops datastore read failed");
    ApiError::internal("runner could not read the resource")
}

/// One deployment attempt row plus its target's ref, newest first. Status
/// and intent ride as plain strings: the list serves history, it never
/// branches on lifecycle.
#[derive(Debug, Clone, sqlx::FromRow)]
struct DeploymentHistoryRow {
    id: String,
    target_id: String,
    generation: i64,
    sha: String,
    intent: String,
    status: String,
    error: Option<String>,
    created_at: String,
    updated_at: String,
    source_ref: String,
}

impl DeploymentHistoryRow {
    fn attempt(&self, project_id: &str) -> TargetAttempt {
        TargetAttempt {
            id: self.id.clone(),
            project_id: project_id.to_string(),
            target_id: self.target_id.clone(),
            source_ref: self.source_ref.clone(),
            generation: self.generation,
            sha: self.sha.clone(),
            intent: self.intent.clone(),
            status: self.status.clone(),
            error: self.error.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// Cursor wire format `"<created_at>|<id>"`: timestamps sort newest-first,
/// the id breaks ties within one timestamp tick.
fn encode_cursor(row: &DeploymentHistoryRow) -> String {
    format!("{}|{}", row.created_at, row.id)
}

fn decode_cursor(cursor: &str) -> Result<(String, String), ApiError> {
    match cursor.split_once('|') {
        Some((ts, id)) if !ts.is_empty() && !id.is_empty() => Ok((ts.to_string(), id.to_string())),
        _ => Err(ApiError::bad("invalid cursor")),
    }
}

fn valid_status(status: &str) -> bool {
    matches!(
        status,
        "queued"
            | "building"
            | "checking"
            | "staging"
            | "migrating"
            | "activating"
            | "serving"
            | "superseded"
            | "failed"
            | "cancelled"
            | "stopped"
    )
}

/// MCP/HTTP shared read: one project's deployment attempts, newest first,
/// keyset-paginated with optional status/target filters. Previews read here
/// too — ownership is the project, never the target kind. A missing row
/// and an attempt owned by another project both read as empty pages, so
/// one project can never observe another's attempts.
pub async fn list_deployments(
    state: &AppState,
    access: &Access,
    project: &str,
    query: DeploymentListQuery,
) -> Result<DeploymentPage, ApiError> {
    require_project_read(access, project)?;
    let project = project.trim();
    if let Some(status) = &query.status {
        if !valid_status(status) {
            return Err(ApiError::bad("status must be a deployment lifecycle name"));
        }
    }
    let limit = query.effective_limit();
    let (cursor_ts, cursor_id) = match &query.cursor {
        Some(cursor) if !cursor.is_empty() => {
            let (ts, id) = decode_cursor(cursor)?;
            (Some(ts), Some(id))
        }
        _ => (None, None),
    };
    // Keyset over (created_at, id): a cursor naming a vanished attempt
    // still positions lexicographically.
    let rows: Vec<DeploymentHistoryRow> = sqlx::query_as(
        "SELECT d.id, d.target_id, d.generation, d.sha, d.intent, d.status, \
         d.error, d.created_at, d.updated_at, t.source_ref \
         FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
         WHERE t.app_id = ? \
         AND (? IS NULL OR t.id = ?) \
         AND (? IS NULL OR d.status = ?) \
         AND (? IS NULL OR d.created_at < ? OR (d.created_at = ? AND d.id < ?)) \
         ORDER BY d.created_at DESC, d.id DESC LIMIT ?",
    )
    .bind(project)
    .bind(query.target_id.as_deref())
    .bind(query.target_id.as_deref())
    .bind(query.status.as_deref())
    .bind(query.status.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_id.as_deref())
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let next_cursor = if rows.len() as i64 > limit {
        rows.get(limit as usize - 1).map(encode_cursor)
    } else {
        None
    };
    let deployments = rows
        .into_iter()
        .take(limit as usize)
        .map(|row| row.attempt(project))
        .collect();
    Ok(DeploymentPage {
        deployments,
        next_cursor,
    })
}

/// One target row plus its newest attempt's outcome, for the targets list.
#[derive(Debug, Clone, sqlx::FromRow)]
struct TargetListRow {
    id: String,
    app_id: String,
    kind: TargetKind,
    source_ref: String,
    desired_sha: Option<String>,
    current_generation: i64,
    serving_sha: Option<String>,
    serving_deployment_id: Option<String>,
    pinned_sha: Option<String>,
    pinned_reason: Option<PinReason>,
    created_at: String,
    updated_at: String,
    last_status: Option<String>,
    last_deployment_id: Option<String>,
}

/// MCP/HTTP shared read: the project's production target plus one row per
/// preview source ref, each with its newest attempt's outcome. Needs
/// `project:read` on the project.
pub async fn list_targets(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<TargetSummary>, ApiError> {
    require_project_read(access, project)?;
    let project = project.trim();
    let rows: Vec<TargetListRow> = sqlx::query_as(
        "SELECT t.id, t.app_id, t.kind, t.source_ref, t.desired_sha, \
         t.current_generation, t.serving_sha, t.serving_deployment_id, \
         t.pinned_sha, t.pinned_reason, t.created_at, t.updated_at, \
         (SELECT d.status FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_status, \
         (SELECT d.id FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_deployment_id \
         FROM deployment_target t WHERE t.app_id = ? ORDER BY t.source_ref",
    )
    .bind(project)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|row| TargetSummary {
            id: row.id,
            project_id: row.app_id,
            kind: row.kind.as_str().to_string(),
            source_ref: row.source_ref,
            desired_sha: row.desired_sha,
            serving_sha: row.serving_sha,
            serving_deployment_id: row.serving_deployment_id,
            current_generation: row.current_generation,
            pinned_sha: row.pinned_sha,
            pinned_reason: row.pinned_reason.map(|reason| reason.as_str().to_string()),
            last_status: row.last_status,
            last_deployment_id: row.last_deployment_id,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
        .collect())
}

/// MCP/HTTP shared read: hourly request/latency/CPU/status-mix counters
/// over `?hours=` for production or one preview environment. The service
/// pins the environment to the project; another app's environment reads
/// as not found.
pub async fn project_metrics(
    state: &AppState,
    access: &Access,
    project: &str,
    hours: Option<i64>,
    environment: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    require_project_read(access, project)?;
    service::observe::metrics(state, project.trim(), hours, environment).await
}

/// MCP/HTTP shared read: per-kind top values over one window, same scope
/// and auth as the counters read.
pub async fn project_breakdown(
    state: &AppState,
    access: &Access,
    project: &str,
    hours: Option<i64>,
    environment: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    require_project_read(access, project)?;
    service::observe::breakdown(state, project.trim(), hours, environment).await
}

/// MCP/HTTP shared read: the metrics version the dashboard polls before
/// its window queries.
pub async fn project_metrics_version(
    state: &AppState,
    access: &Access,
    project: &str,
    environment: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    require_project_read(access, project)?;
    service::observe::metrics_version(state, project.trim(), environment).await
}

/// MCP/HTTP shared read: the app's recent log history (non-stream), oldest
/// first, capped at [`MAX_LOG_LINES`] lines. Production and each preview
/// read only their own rings.
pub async fn app_log_history(
    state: &AppState,
    access: &Access,
    project: &str,
    environment: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<String>, ApiError> {
    require_project_read(access, project)?;
    let lines = service::observe::logs_lines(state, project.trim(), environment).await?;
    let take = limit.unwrap_or(MAX_LOG_LINES).clamp(1, MAX_LOG_LINES);
    Ok(if lines.len() > take {
        lines[lines.len() - take..].to_vec()
    } else {
        lines
    })
}

/// MCP/HTTP shared read: one status's error issues with counts. `status`
/// defaults to `open`, like the v1 read.
pub async fn error_list(
    state: &AppState,
    access: &Access,
    project: &str,
    status: Option<&str>,
    environment: Option<&str>,
) -> Result<service::errors::ErrorIssueList, ApiError> {
    require_project_read(access, project)?;
    service::errors::list_for(state, project.trim(), status.unwrap_or("open"), environment).await
}

/// MCP/HTTP shared read: one issue with its occurrences, frames and logs.
pub async fn error_detail(
    state: &AppState,
    access: &Access,
    project: &str,
    fingerprint: &str,
    environment: Option<&str>,
) -> Result<service::errors::ErrorIssueDetail, ApiError> {
    require_project_read(access, project)?;
    service::errors::get(state, project.trim(), fingerprint.trim(), environment).await
}

/// MCP/HTTP shared mutation: triage one issue (`open` | `resolved` |
/// `ignored`). Needs `project:deploy` — resolving an issue acknowledges it
/// on behalf of the project, so it is a state change, not a read.
pub async fn triage_error(
    state: &AppState,
    access: &Access,
    project: &str,
    fingerprint: &str,
    status: &str,
) -> Result<(), ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    service::errors::set_status(state, project, fingerprint.trim(), status.trim(), None).await?;
    audit_mutation(
        &state.pool,
        access,
        "error.triage",
        project,
        None,
        None,
        "ok",
    )
    .await;
    Ok(())
}

/// A `FLAG_*` toggle holding `1`/`0` renders as a switch, so its value
/// travels; every other variable is a secret and reads masked. Mirrors the
/// control worker's `redactEnv` rule runner-side, so no caller can widen it.
fn mask_value(name: &str, value: &str) -> (String, bool) {
    if name.starts_with("FLAG_") && (value == "0" || value == "1") {
        (value.to_string(), false)
    } else {
        (String::new(), true)
    }
}

fn mask_row(row: &crate::models::AppEnv) -> EnvVarView {
    let (value, secret) = mask_value(&row.name, &row.value);
    EnvVarView {
        name: row.name.clone(),
        value,
        secret,
        updated_at: row.updated_at.clone(),
    }
}

/// MCP/HTTP shared read: the project's env names with masked values.
/// Needs `project:read`; a preview-only grant (no read scope) reads as 403,
/// so preview grants never reach production secrets.
pub async fn list_env_masked(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<EnvVarView>, ApiError> {
    require_project_read(access, project)?;
    Ok(service::env::list(state, project.trim())
        .await?
        .iter()
        .map(mask_row)
        .collect())
}

/// MCP/HTTP shared mutation: write one variable. Needs `project:deploy`.
/// The audit row names the variable, never its value.
pub async fn set_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    name: &str,
    value: &str,
) -> Result<EnvVarView, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    let name = service::env::set(state, project, name, value).await?;
    audit_mutation(&state.pool, access, "env.set", project, None, None, "ok").await;
    let updated_at = crate::models::now_iso();
    let (value, secret) = mask_value(&name, value);
    Ok(EnvVarView {
        name,
        value,
        secret,
        updated_at,
    })
}

/// HTTP shared mutation: delete one variable. Needs `project:deploy`.
pub async fn delete_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    name: &str,
) -> Result<(), ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    service::env::delete(state, project, name.trim()).await?;
    audit_mutation(&state.pool, access, "env.delete", project, None, None, "ok").await;
    Ok(())
}

fn settings_domain(row: &crate::models::AppDomain) -> SettingsDomain {
    SettingsDomain {
        hostname: row.hostname.clone(),
        status: if row.is_verified() {
            "verified".to_string()
        } else {
            "pending".to_string()
        },
        verified_at: row.verified_at.clone(),
    }
}

fn settings_limits(view: &service::limits::LimitsView) -> SettingsLimits {
    SettingsLimits {
        client_rpm: view.client_rpm,
        app_rpm: view.app_rpm,
        memory_mb: view.memory_mb,
        sleep_after_s: view.sleep_after_s,
    }
}

/// MCP/HTTP shared read: safe project fields plus domains and limits.
/// Reads `project:read`; verification tokens and every other credential
/// stay out of the projection.
pub async fn get_settings(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSettings, ApiError> {
    require_project_read(access, project)?;
    let project = project.trim();
    let app = service::apps::get(state, project).await?;
    let domains = service::domains::list(state, project, Some("view")).await?;
    let limits = service::limits::get(state, project).await?;
    Ok(ProjectSettings {
        project: Project {
            id: app.id,
            slug: app.slug,
            name: app.name,
            status: app.status.as_str().to_string(),
            desired_state: app.desired_state.as_str().to_string(),
            serving_sha: app.last_deploy_sha,
            created_at: app.created_at,
            updated_at: app.updated_at,
        },
        domains: domains.iter().map(settings_domain).collect(),
        limits: settings_limits(&limits),
    })
}

/// MCP/HTTP shared mutation: apply the present settings fields. Needs
/// `project:deploy`. The v2 grant scope is the authorization here; the
/// legacy per-call role the services still take is satisfied from it.
pub async fn patch_settings(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PatchSettingsBody,
) -> Result<ProjectSettings, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    if let Some(desired) = body.desired_state.as_deref() {
        service::apps::patch(state, project, Some(desired)).await?;
    }
    if body.client_rpm.is_some()
        || body.app_rpm.is_some()
        || body.memory_mb.is_some()
        || body.sleep_after_s.is_some()
    {
        let current = service::limits::get(state, project).await?;
        let current_view = settings_limits(&current);
        service::limits::set(
            state,
            project,
            body.client_rpm.unwrap_or(current_view.client_rpm),
            body.app_rpm.unwrap_or(current_view.app_rpm),
            body.memory_mb.unwrap_or(current_view.memory_mb),
            body.sleep_after_s.unwrap_or(current_view.sleep_after_s),
            Some("admin"),
        )
        .await?;
    }
    audit_mutation(
        &state.pool,
        access,
        "settings.update",
        project,
        None,
        None,
        "ok",
    )
    .await;
    get_settings_inner(state, project).await
}

/// Settings read after the scope check already passed (shared by the GET
/// handler and the PATCH read-back).
async fn get_settings_inner(state: &AppState, project: &str) -> Result<ProjectSettings, ApiError> {
    let app = service::apps::get(state, project).await?;
    let domains = service::domains::list(state, project, Some("view")).await?;
    let limits = service::limits::get(state, project).await?;
    Ok(ProjectSettings {
        project: Project {
            id: app.id,
            slug: app.slug,
            name: app.name,
            status: app.status.as_str().to_string(),
            desired_state: app.desired_state.as_str().to_string(),
            serving_sha: app.last_deploy_sha,
            created_at: app.created_at,
            updated_at: app.updated_at,
        },
        domains: domains.iter().map(settings_domain).collect(),
        limits: settings_limits(&limits),
    })
}

/// MCP/HTTP shared read: the project's domain claims (no tokens).
pub async fn list_domains_v2(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    require_project_read(access, project)?;
    Ok(service::domains::list(state, project.trim(), Some("view"))
        .await?
        .iter()
        .map(settings_domain)
        .collect())
}

/// MCP/HTTP shared mutation: claim a hostname. Needs `project:deploy`.
pub async fn add_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    let domains = service::domains::add(state, project, hostname, Some("admin")).await?;
    audit_mutation(&state.pool, access, "domain.add", project, None, None, "ok").await;
    Ok(domains.iter().map(settings_domain).collect())
}

/// MCP/HTTP shared mutation: prove a pending claim. Needs `project:deploy`.
pub async fn verify_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    let domains = service::domains::verify(state, project, hostname, Some("admin")).await?;
    audit_mutation(
        &state.pool,
        access,
        "domain.verify",
        project,
        None,
        None,
        "ok",
    )
    .await;
    Ok(domains.iter().map(settings_domain).collect())
}

/// MCP/HTTP shared mutation: drop a hostname claim. Needs `project:deploy`.
pub async fn remove_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    let domains = service::domains::remove(state, project, hostname, Some("admin")).await?;
    audit_mutation(
        &state.pool,
        access,
        "domain.remove",
        project,
        None,
        None,
        "ok",
    )
    .await;
    Ok(domains.iter().map(settings_domain).collect())
}

/// MCP/HTTP shared read: the app's limit overrides.
pub async fn get_limits_v2(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<SettingsLimits, ApiError> {
    require_project_read(access, project)?;
    Ok(settings_limits(
        &service::limits::get(state, project.trim()).await?,
    ))
}

/// MCP/HTTP shared mutation: replace the app's limit overrides (`None`
/// clears back to the platform default). Needs `project:deploy`.
pub async fn put_limits_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PutLimitsBody,
) -> Result<SettingsLimits, ApiError> {
    require_project_deploy(access, project)?;
    let project = project.trim();
    let limits = service::limits::set(
        state,
        project,
        body.client_rpm,
        body.app_rpm,
        body.memory_mb,
        body.sleep_after_s,
        Some("admin"),
    )
    .await?;
    audit_mutation(
        &state.pool,
        access,
        "limits.update",
        project,
        None,
        None,
        "ok",
    )
    .await;
    Ok(settings_limits(&limits))
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/deployments",
    params(("project_id" = String, Path, description = "Project id"), DeploymentListQuery),
    responses((status = 200, description = "Deploy history, newest first", body = DeploymentPage)),
    security(("grant" = []))
)]
async fn list_deployments_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<DeploymentListQuery>,
) -> Result<Json<DeploymentPage>, ApiError> {
    list_deployments(&state, &access, &project_id, query)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/targets",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Production plus preview targets", body = Vec<TargetSummary>)),
    security(("grant" = []))
)]
async fn list_targets_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<TargetSummary>>, ApiError> {
    list_targets(&state, &access, &project_id).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/metrics",
    params(("project_id" = String, Path, description = "Project id"), ScopeQuery),
    responses((status = 200, description = "Hourly request/latency/CPU counters", body = Object)),
    security(("grant" = []))
)]
async fn metrics_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    project_metrics(&state, &access, &project_id, query.hours, environment)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/metrics/breakdown",
    params(("project_id" = String, Path, description = "Project id"), ScopeQuery),
    responses((status = 200, description = "Per-kind top values over one window", body = Object)),
    security(("grant" = []))
)]
async fn breakdown_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    project_breakdown(&state, &access, &project_id, query.hours, environment)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/metrics/version",
    params(("project_id" = String, Path, description = "Project id"), ScopeQuery),
    responses((status = 200, description = "Metrics version for window-query polling", body = Object)),
    security(("grant" = []))
)]
async fn metrics_version_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    project_metrics_version(&state, &access, &project_id, environment)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/logs",
    params(("project_id" = String, Path, description = "Project id"), ScopeQuery),
    responses((status = 200, description = "Recent app log history, oldest first", body = Vec<String>)),
    security(("grant" = []))
)]
async fn log_history_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<Vec<String>>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    app_log_history(&state, &access, &project_id, environment, query.limit)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/errors",
    params(("project_id" = String, Path, description = "Project id"), ErrorListQuery),
    responses((status = 200, description = "One status's error issues with counts", body = Object)),
    security(("grant" = []))
)]
async fn error_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ErrorListQuery>,
) -> Result<Json<service::errors::ErrorIssueList>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    error_list(
        &state,
        &access,
        &project_id,
        query.status.as_deref(),
        environment,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/errors/{fingerprint}",
    params(("project_id" = String, Path, description = "Project id"), ("fingerprint" = String, Path, description = "Error issue fingerprint"), ScopeQuery),
    responses((status = 200, description = "One error issue with occurrences", body = Object)),
    security(("grant" = []))
)]
async fn error_detail_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, fingerprint)): Path<(String, String)>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<service::errors::ErrorIssueDetail>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    error_detail(&state, &access, &project_id, &fingerprint, environment)
        .await
        .map(Json)
}

#[utoipa::path(
    patch,
    path = "/v2/projects/{project_id}/errors/{fingerprint}",
    params(("project_id" = String, Path, description = "Project id"), ("fingerprint" = String, Path, description = "Error issue fingerprint")),
    request_body = TriageErrorBody,
    responses((status = 200, description = "Triage applied", body = Object)),
    security(("grant" = []))
)]
async fn triage_error_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, fingerprint)): Path<(String, String)>,
    Json(body): Json<TriageErrorBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    triage_error(&state, &access, &project_id, &fingerprint, &body.status)
        .await
        .map(|()| Json(serde_json::json!({ "ok": true })))
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/env",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Env names with masked values", body = Vec<EnvVarView>)),
    security(("grant" = []))
)]
async fn list_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<EnvVarView>>, ApiError> {
    list_env_masked(&state, &access, &project_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/env",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = SetEnvBody,
    responses((status = 200, description = "The written variable, masked", body = EnvVarView)),
    security(("grant" = []))
)]
async fn set_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<SetEnvBody>,
) -> Result<Json<EnvVarView>, ApiError> {
    set_env_var(&state, &access, &project_id, &body.name, &body.value)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/v2/projects/{project_id}/env/{name}",
    params(("project_id" = String, Path, description = "Project id"), ("name" = String, Path, description = "Variable name")),
    responses((status = 200, description = "Variable deleted", body = Object)),
    security(("grant" = []))
)]
async fn delete_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, name)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    delete_env_var(&state, &access, &project_id, &name)
        .await
        .map(|()| Json(serde_json::json!({ "ok": true })))
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/settings",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Safe project settings with domains and limits", body = ProjectSettings)),
    security(("grant" = []))
)]
async fn get_settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectSettings>, ApiError> {
    get_settings(&state, &access, &project_id).await.map(Json)
}

#[utoipa::path(
    patch,
    path = "/v2/projects/{project_id}/settings",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PatchSettingsBody,
    responses((status = 200, description = "Updated project settings", body = ProjectSettings)),
    security(("grant" = []))
)]
async fn patch_settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PatchSettingsBody>,
) -> Result<Json<ProjectSettings>, ApiError> {
    patch_settings(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/domains",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Domain claims without tokens", body = Vec<SettingsDomain>)),
    security(("grant" = []))
)]
async fn list_domains_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<SettingsDomain>>, ApiError> {
    list_domains_v2(&state, &access, &project_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/domains",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = AddDomainBody,
    responses((status = 200, description = "Updated domain claims", body = Vec<SettingsDomain>)),
    security(("grant" = []))
)]
async fn add_domain_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<AddDomainBody>,
) -> Result<Json<Vec<SettingsDomain>>, ApiError> {
    add_domain_v2(&state, &access, &project_id, &body.hostname)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/domains/verify",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = VerifyDomainBody,
    responses((status = 200, description = "Updated domain claims", body = Vec<SettingsDomain>)),
    security(("grant" = []))
)]
async fn verify_domain_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<VerifyDomainBody>,
) -> Result<Json<Vec<SettingsDomain>>, ApiError> {
    verify_domain_v2(&state, &access, &project_id, &body.hostname)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/v2/projects/{project_id}/domains/{hostname}",
    params(("project_id" = String, Path, description = "Project id"), ("hostname" = String, Path, description = "Claimed hostname")),
    responses((status = 200, description = "Updated domain claims", body = Vec<SettingsDomain>)),
    security(("grant" = []))
)]
async fn remove_domain_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, hostname)): Path<(String, String)>,
) -> Result<Json<Vec<SettingsDomain>>, ApiError> {
    remove_domain_v2(&state, &access, &project_id, &hostname)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/limits",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "App limit overrides", body = SettingsLimits)),
    security(("grant" = []))
)]
async fn get_limits_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<SettingsLimits>, ApiError> {
    get_limits_v2(&state, &access, &project_id).await.map(Json)
}

#[utoipa::path(
    put,
    path = "/v2/projects/{project_id}/limits",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PutLimitsBody,
    responses((status = 200, description = "Updated limit overrides", body = SettingsLimits)),
    security(("grant" = []))
)]
async fn put_limits_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PutLimitsBody>,
) -> Result<Json<SettingsLimits>, ApiError> {
    put_limits_v2(
        &state,
        &access,
        &project_id,
        PutLimitsBody {
            client_rpm: body.client_rpm,
            app_rpm: body.app_rpm,
            memory_mb: body.memory_mb,
            sleep_after_s: body.sleep_after_s,
        },
    )
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::deployment_target::TargetDeployStatus;
    use crate::models::new_id;

    /// A real grant minted in runner SQLite, authenticated back to an
    /// [`Access`] exactly as the bearer middleware resolves it.
    async fn grant_access(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: crate::authority::Resource,
    ) -> Access {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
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
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    async fn seed_target_with_attempts(
        pool: &sqlx::SqlitePool,
        app_id: &str,
        source_ref: &str,
        kind: TargetKind,
        stamps: &[&str],
    ) -> String {
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("target schema");
        let target_id = new_id();
        sqlx::query(
            "INSERT INTO deployment_target (id, app_id, kind, source_ref, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&target_id)
        .bind(app_id)
        .bind(kind)
        .bind(source_ref)
        .bind("2026-12-01T00:00:00Z")
        .bind("2026-12-01T00:00:00Z")
        .execute(pool)
        .await
        .expect("seed target");
        for (i, stamp) in stamps.iter().enumerate() {
            let status = if i == stamps.len() - 1 {
                TargetDeployStatus::Serving
            } else {
                TargetDeployStatus::Superseded
            };
            sqlx::query(
                "INSERT INTO target_deployment (id, target_id, generation, sha, intent, status, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'deploy', ?, ?, ?)",
            )
            .bind(format!("dep-{source_ref}-{i}"))
            .bind(&target_id)
            .bind(i as i64)
            .bind(format!("{:040}", i + 1))
            .bind(status)
            .bind(*stamp)
            .bind(*stamp)
            .execute(pool)
            .await
            .expect("seed attempt");
        }
        target_id
    }

    #[tokio::test]
    async fn ops_reads_need_project_read_scope() {
        let harness = Harness::new().await;
        let app = harness.seed_app("scoped").await;
        let deploy_only = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A deploy-only grant (no read) cannot use the read surface.
        assert!(matches!(
            list_deployments(
                &harness.state,
                &deploy_only,
                &app.id,
                DeploymentListQuery::default()
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            list_targets(&harness.state, &deploy_only, &app.id).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            list_env_masked(&harness.state, &deploy_only, &app.id).await,
            Err(ApiError::Forbidden(_))
        ));
        // And a read grant cannot mutate.
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        assert!(matches!(
            set_env_var(&harness.state, &reader, &app.id, "A", "b").await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            triage_error(&harness.state, &reader, &app.id, "fp", "resolved").await,
            Err(ApiError::Forbidden(_))
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn ops_reads_never_reach_other_projects() {
        let harness = Harness::new().await;
        let allowed = harness.seed_app("allowed").await;
        let other = harness.seed_app("other").await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Project {
                project_id: allowed.id.clone(),
            },
        )
        .await;
        // Same shape as the farol_projects oracle guard: 403, never 404.
        for result in [
            list_deployments(
                &harness.state,
                &reader,
                &other.id,
                DeploymentListQuery::default(),
            )
            .await
            .map(|_| ()),
            list_targets(&harness.state, &reader, &other.id)
                .await
                .map(|_| ()),
            list_env_masked(&harness.state, &reader, &other.id)
                .await
                .map(|_| ()),
            get_settings(&harness.state, &reader, &other.id)
                .await
                .map(|_| ()),
        ] {
            assert!(matches!(result, Err(ApiError::Forbidden(_))));
        }
        // Target-scoped grants are project-external on these routes too.
        let target_grant = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Target {
                project_id: allowed.id.clone(),
                target_id: "t1".into(),
            },
        )
        .await;
        assert!(matches!(
            list_deployments(
                &harness.state,
                &target_grant,
                &allowed.id,
                DeploymentListQuery::default()
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn deployments_page_newest_first_with_cursor() {
        let harness = Harness::new().await;
        let app = harness.seed_app("history").await;
        seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "production",
            TargetKind::Production,
            &[
                "2026-12-01T00:00:00Z",
                "2026-12-02T00:00:00Z",
                "2026-12-03T00:00:00Z",
            ],
        )
        .await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let first = list_deployments(
            &harness.state,
            &reader,
            &app.id,
            DeploymentListQuery {
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("first page");
        assert_eq!(first.deployments.len(), 2);
        assert_eq!(first.deployments[0].sha, format!("{:040}", 3));
        assert_eq!(first.deployments[1].sha, format!("{:040}", 2));
        assert_eq!(first.deployments[0].status, "serving");
        let cursor = first.next_cursor.clone().expect("more remain");
        let second = list_deployments(
            &harness.state,
            &reader,
            &app.id,
            DeploymentListQuery {
                cursor: Some(cursor),
                ..Default::default()
            },
        )
        .await
        .expect("second page");
        assert_eq!(second.deployments.len(), 1);
        assert_eq!(second.deployments[0].sha, format!("{:040}", 1));
        assert_eq!(second.next_cursor, None);
        // Status filter narrows to the terminal serving row.
        let serving = list_deployments(
            &harness.state,
            &reader,
            &app.id,
            DeploymentListQuery {
                status: Some("serving".into()),
                ..Default::default()
            },
        )
        .await
        .expect("filtered");
        assert_eq!(serving.deployments.len(), 1);
        assert!(matches!(
            list_deployments(
                &harness.state,
                &reader,
                &app.id,
                DeploymentListQuery {
                    status: Some("bogus".into()),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::BadRequest(_))
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn targets_list_covers_production_and_previews() {
        let harness = Harness::new().await;
        let app = harness.seed_app("targets").await;
        seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "production",
            TargetKind::Production,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "refs/heads/feature",
            TargetKind::Preview,
            &["2026-12-02T00:00:00Z"],
        )
        .await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let targets = list_targets(&harness.state, &reader, &app.id)
            .await
            .expect("targets");
        assert_eq!(targets.len(), 2);
        let prod = targets
            .iter()
            .find(|t| t.kind == "production")
            .expect("production target");
        assert_eq!(prod.source_ref, "production");
        assert_eq!(prod.last_status.as_deref(), Some("serving"));
        let preview = targets
            .iter()
            .find(|t| t.kind == "preview")
            .expect("preview target");
        assert_eq!(preview.source_ref, "refs/heads/feature");
        assert_eq!(preview.last_status.as_deref(), Some("serving"));
        harness.finish().await;
    }

    #[tokio::test]
    async fn env_values_stay_masked_and_audited_without_values() {
        let harness = Harness::new().await;
        let app = harness.seed_app("envmask").await;
        let secret = format!("secret-value-{}", new_id());
        crate::db::set_env(&harness.state.pool, &app.id, "STRIPE_KEY", &secret)
            .await
            .expect("seed secret");
        crate::db::set_env(&harness.state.pool, &app.id, "FLAG_DARK_LAUNCH", "1")
            .await
            .expect("seed toggle");
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let vars = list_env_masked(&harness.state, &reader, &app.id)
            .await
            .expect("env list");
        assert_eq!(vars.len(), 2);
        let key = vars
            .iter()
            .find(|v| v.name == "STRIPE_KEY")
            .expect("key row");
        assert!(key.secret);
        assert!(key.value.is_empty());
        let flag = vars
            .iter()
            .find(|v| v.name == "FLAG_DARK_LAUNCH")
            .expect("flag row");
        assert!(!flag.secret);
        assert_eq!(flag.value, "1");
        // A deploy grant writes through the masked setter, and the audit
        // trail names the variable without ever carrying its value.
        let deployer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let written = set_env_var(&harness.state, &deployer, &app.id, "ROTATED", &secret)
            .await
            .expect("set env");
        assert!(written.secret);
        assert!(written.value.is_empty());
        let audits: Vec<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
            "SELECT action, project_id, sha, outcome FROM audit_log WHERE action LIKE 'env.%'",
        )
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert!(!audits.is_empty());
        // The secret appears nowhere in the audited columns.
        let raw: Vec<(String,)> = sqlx::query_as("SELECT action || '|' || IFNULL(project_id,'') || '|' || IFNULL(sha,'') || '|' || outcome FROM audit_log")
            .fetch_all(&harness.state.pool)
            .await
            .expect("audit text");
        for (line,) in raw {
            assert!(!line.contains(&secret), "audit leaks a value: {line}");
        }
        harness.finish().await;
    }
}
