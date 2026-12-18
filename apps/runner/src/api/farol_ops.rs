//! Ops reads and settings (Farol stack spec §4.3 dashboard parity).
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
//!   `.dev.vars` pull stays out of the API entirely. Every env route takes an
//!   optional `?target=`: absent (or the production target) addresses the
//!   project-level rows; naming a preview target addresses that preview's
//!   own overrides only (stack spec §4.2 — previews never inherit production
//!   values, so their rows start empty). A grant scoped to the named target
//!   may read/manage its own preview's overrides with the same scopes; a
//!   preview grant without read scope still sees nothing.
//! - settings (safe project fields + domains + limits) read/update, plus
//!   granular domain and limit routes: settings reads `project:read`;
//!   the domain list reads `project:read` or `instance:domains` (tokens
//!   only ever ride to domain managers). Quotas and ingress are narrow
//!   instance scopes per §4.2 (limit writes need `instance:limits`,
//!   domain add/verify/remove need `instance:domains`);
//!   `project:deploy`. Instance-only surfaces (telemetry toggles, update
//!   status, ingest keys, backups) stay out.
//!
//! Scope is verified before any existence lookup: a grant that cannot read
//! a project gets 403 whether or not the row exists. Every mutation
//! attempt appends an audit row with no secret or application values (the
//! audit entry has no value field at all), carrying the final outcome
//! (`ok`, `failed`, `denied`). A grant holding only `project:preview` —
//! without `project:read` — sees none of this API surface except its own
//! preview's env rows via `?target=`, so preview grants never reach
//! production secrets through the API; other target-scoped grants stay
//! project-external here and read as 403 on every other route.

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::db::log_journal::{LogEntry, LogQuery};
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

/// One routable target as the API serves it: the committed pointers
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

/// One env row as the API serves it: the name always travels, the value only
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

/// `POST .../env` body: which variable to write. `secret: true` seals the
/// value under the instance master key (stack spec §4.8): it is write-only
/// on read (masked, never in audit or logs) and only the deploy inject
/// path unseals it. Absent means plaintext, like before.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetEnvBody {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub secret: bool,
}

/// One custom domain as settings serve it: the claim state, the DNS
/// targets the operator must publish, plus the verification token on
/// `pending` claims for grants that can manage domains (the token proves
/// this app's own claim; rival claims get a different one). Verified rows
/// and readers never carry the token. `challengeName` is the exact TXT
/// name `verify` looks up (`dns::challenge_name`); it is not secret, so
/// every reader who can list the claim sees it. `cnameTarget` is the
/// configured `NOITE_CF_FALLBACK_HOST` and is absent when unset — never
/// derived from another setting.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDomain {
    pub hostname: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_token: Option<String>,
    pub challenge_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cname_target: Option<String>,
}

/// The app's own limit overrides (`None` = platform default).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsLimits {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    /// Fleet CPU quota as percent of one core (`None` = the install
    /// `RUNNER_FLEET_CPU_MAX`).
    pub cpu_max_percent: Option<i64>,
    /// Fleet `pids.max` (`None` = `FLEET_PIDS_MAX`).
    pub pids_max: Option<i64>,
    pub sleep_after_s: Option<i64>,
    pub monthly_cap: Option<i64>,
    pub index_policy: String,
    /// Log retention in days (`None` = platform default).
    pub log_retention_days: Option<i64>,
    /// D1 snapshots kept per database (`None` = 7).
    pub backups_keep: Option<i64>,
}

/// Project settings as the API serves them: safe identity fields plus the
/// domains and limits the settings panel edits. Buckets, prefixes, ports,
/// keys, configs, and import sources are never projected.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSettings {
    pub project: Project,
    pub domains: Vec<SettingsDomain>,
    pub limits: SettingsLimits,
    /// Browser-telemetry beacon intake switch: ON unless the project
    /// explicitly opted out (its own durable table, absent = ON).
    pub browser_telemetry: bool,
}

/// `PATCH .../settings` body: every field optional, only present fields
/// are applied. `desiredState` is `running`|`stopped`; limit fields use an
/// explicit JSON `null` to reset to the platform default and a missing
/// field to leave the override alone, mirroring the v1 limits contract.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchSettingsBody {
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub client_rpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub app_rpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub memory_mb: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub cpu_max_percent: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub pids_max: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub sleep_after_s: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub monthly_cap: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub log_retention_days: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub backups_keep: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt_string")]
    pub index_policy: Option<Option<String>>,
    /// Browser-telemetry switch: present sets it, absent leaves it. No
    /// null-reset — the default (absent row) is ON, so `false` is the
    /// opt-out and `true` re-enables.
    #[serde(default)]
    pub browser_telemetry: Option<bool>,
}

/// `Option<Option<String>>` for PATCH string fields: JSON `null` resets,
/// absent leaves.
fn opt_opt_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Option<String>>::deserialize(deserializer).map(|opt| Some(opt.flatten()))
}

/// `Option<Option<i64>>` that tells JSON `null` (reset) apart from absent
/// (leave): serde's derived `Option` maps both to `None`, so without this
/// PATCH could never reset a limit to its default.
fn opt_opt<'de, D>(deserializer: D) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Option<i64>>::deserialize(deserializer).map(|opt| Some(opt.flatten()))
}

/// `PATCH .../errors/{fingerprint}` body: triage one issue.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageErrorBody {
    pub status: String,
}

/// Update one selection within a single telemetry scope.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TriageSelection {
    #[schema(min_items = 1, max_items = 100)]
    fingerprints: Vec<String>,
    status: String,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
struct TriageResult {
    updated: u64,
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
    /// Fleet CPU quota as percent of one core (`None` = the install
    /// `RUNNER_FLEET_CPU_MAX`; 100 = one core).
    #[serde(default)]
    pub cpu_max_percent: Option<i64>,
    /// Fleet `pids.max` (`None` = `FLEET_PIDS_MAX`).
    #[serde(default)]
    pub pids_max: Option<i64>,
    #[serde(default)]
    pub sleep_after_s: Option<i64>,
    #[serde(default)]
    pub monthly_cap: Option<i64>,
    #[serde(default)]
    pub index_policy: Option<String>,
    /// Log retention in days (`None` = platform default).
    #[serde(default)]
    pub log_retention_days: Option<i64>,
    /// D1 snapshots kept per database (`None` = 7).
    #[serde(default)]
    pub backups_keep: Option<i64>,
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
    /// open (default), resolved, ignored, or all.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub environment_id: Option<String>,
    /// browser, server (all non-browser sources), or an exact ingest source.
    #[serde(default)]
    pub source: Option<String>,
}

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/deployments",
            get(list_deployments_handler),
        )
        .farol_route("/projects/{project_id}/targets", get(list_targets_handler))
        .farol_route("/projects/{project_id}/metrics", get(metrics_handler))
        .farol_route(
            "/projects/{project_id}/metrics/breakdown",
            get(breakdown_handler),
        )
        .farol_route(
            "/projects/{project_id}/metrics/summary",
            get(metrics_summary_handler),
        )
        .farol_route(
            "/projects/{project_id}/metrics/version",
            get(metrics_version_handler),
        )
        .farol_route("/projects/{project_id}/logs", get(log_history_handler))
        .farol_route(
            "/projects/{project_id}/logs/entries",
            get(log_entries_handler),
        )
        .farol_route(
            "/projects/{project_id}/errors",
            get(error_list_handler).patch(triage_selection_handler),
        )
        .farol_route(
            "/projects/{project_id}/errors/{fingerprint}",
            get(error_detail_handler).patch(triage_error_handler),
        )
        .farol_route(
            "/projects/{project_id}/env",
            get(list_env_handler).post(set_env_handler),
        )
        .farol_route(
            "/projects/{project_id}/env/{name}",
            delete(delete_env_handler),
        )
        .farol_route(
            "/projects/{project_id}/settings",
            get(get_settings_handler).patch(patch_settings_handler),
        )
        .farol_route(
            "/projects/{project_id}/domains",
            get(list_domains_handler).post(add_domain_handler),
        )
        .farol_route(
            "/projects/{project_id}/domains/verify",
            post(verify_domain_handler),
        )
        .farol_route(
            "/projects/{project_id}/domains/{hostname}",
            delete(remove_domain_handler),
        )
        .farol_route(
            "/projects/{project_id}/limits",
            get(get_limits_handler).put(put_limits_handler),
        )
        .farol_route(
            "/projects/{project_id}/state",
            get(get_state_handler).put(put_state_handler),
        )
        .farol_route(
            "/projects/{project_id}/look-tokens",
            post(mint_look_token_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined OpenAPI document and supplies the
/// shared security scheme and error responses. (Query shapes and raw-JSON
/// service payloads stay out of the schema components.)
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_deployments_handler,
        list_targets_handler,
        metrics_handler,
        breakdown_handler,
        metrics_summary_handler,
        metrics_version_handler,
        log_history_handler,
        log_entries_handler,
        error_list_handler,
        error_detail_handler,
        triage_error_handler,
        triage_selection_handler,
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
        put_limits_handler,
        get_state_handler,
        put_state_handler,
        mint_look_token_handler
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
        TriageSelection,
        TriageResult,
        AddDomainBody,
        PutLimitsBody,
        VerifyDomainBody,
        ProjectStateView,
        PutStateBody,
        LookTokenMintView,
        MintLookTokenBody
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

fn resource_owns_project(access: &Access, project: &str) -> bool {
    match &access.resource {
        crate::authority::Resource::Instance => true,
        crate::authority::Resource::Project { project_id } => project_id == project,
        crate::authority::Resource::Target { project_id, .. } => project_id == project,
    }
}

/// Scope gate for mutations that audits the denial: a refused attempt
/// leaves a `denied` row under the same action word as the grant of it,
/// so refused quota/ingress attempts are visible like granted ones.
/// Resolves the project by id or slug and returns its canonical id.
async fn require_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    scope: Scope,
    project: &str,
) -> Result<String, ApiError> {
    let mut denied_project: Option<String> = None;
    let result = super::farol_projects::resolve_scoped_project(
        pool,
        access,
        project,
        |access, canonical| {
            if access.allows(scope, Some(canonical), None) {
                Ok(())
            } else {
                denied_project = Some(canonical.to_string());
                Err(ApiError::forbidden("grant does not allow this operation"))
            }
        },
    )
    .await;
    match result {
        Ok(app) => Ok(app.id),
        Err(ApiError::Forbidden(message)) => {
            if let Some(project_id) = denied_project {
                // Denials audit only for the grant's own project with a
                // well-formed id — the data-route rule (`farol_data::auditable_id`
                // plus the resource check) — so a refused attempt cannot mint rows
                // against arbitrary project strings.
                if resource_owns_project(access, &project_id)
                    && super::farol_data::auditable_id(&project_id)
                {
                    audit_mutation(pool, access, action, &project_id, None, None, "denied").await;
                }
            }
            Err(ApiError::forbidden(message))
        }
        Err(error) => Err(error),
    }
}

/// Audit one mutation step's outcome, then hand back its result scrubbed:
/// failures leave a `failed` row (so partial application is visible) and
/// never carry runner internals.
async fn audit_result<T>(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project: &str,
    result: Result<T, ApiError>,
) -> Result<T, ApiError> {
    match result {
        Ok(value) => {
            audit_mutation(pool, access, action, project, None, None, "ok").await;
            Ok(value)
        }
        Err(error) => {
            audit_mutation(pool, access, action, project, None, None, "failed").await;
            Err(scrub(error))
        }
    }
}

/// Scrub runner internals at the ops boundary: a service `Internal` chain
/// (store paths, subprocess argv, bucket names, stderr) goes to the runner
/// log, and the client gets one generic word. Client-safe errors
/// (`BadRequest`, `NotFound`, `Conflict`) pass through with their message
/// so DNS and validation hints stay informative.
fn scrub(error: ApiError) -> ApiError {
    match error {
        ApiError::Internal(chain) => {
            tracing::warn!("ops service failure: {chain}");
            ApiError::internal("runner could not complete the request")
        }
        other => other,
    }
}

/// Typed JSON error for the DNS mutation handlers: `response_policy` lets
/// JSON bodies through untouched, so the TXT-record hint the verify path
/// returns survives the edge instead of collapsing to a generic code.
fn json_error(error: ApiError) -> Response {
    // Lane shedding renders exactly like the runner's own refusal: 503 with
    // the caller's code/message and a retry hint, never the generic word.
    if let ApiError::Busy { code, message } = error {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
            Json(serde_json::json!({ "code": code, "message": message })),
        )
            .into_response();
    }
    // A coded conflict carries its own machine word: render it like the
    // transport edge does, never the generic word.
    if let ApiError::ConflictCode { code, message } = error {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "code": code, "message": message })),
        )
            .into_response();
    }
    // A coded gone carries its own machine word too (an expired receipt).
    if let ApiError::GoneCode { code, message } = error {
        return (
            StatusCode::GONE,
            Json(serde_json::json!({ "code": code, "message": message })),
        )
            .into_response();
    }
    let status = match &error {
        ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
        ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
        ApiError::NotFound(_) => StatusCode::NOT_FOUND,
        ApiError::Conflict(_) => StatusCode::CONFLICT,
        ApiError::ConflictCode { .. } => StatusCode::CONFLICT,
        ApiError::GoneCode { .. } => StatusCode::GONE,
        ApiError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        ApiError::InternalFixed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        ApiError::Busy { .. } => StatusCode::SERVICE_UNAVAILABLE,
        ApiError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
    };
    let code = match status {
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::GONE => "gone",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        _ => "runner_error",
    };
    let message = match error {
        ApiError::Internal(_) => {
            tracing::warn!("ops service failure on a DNS mutation");
            "runner could not complete the request".to_string()
        }
        other => other.to_string(),
    };
    (
        status,
        Json(serde_json::json!({ "code": code, "message": message })),
    )
        .into_response()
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
            target_id: Some(self.target_id.clone()),
            source_ref: self.source_ref.clone(),
            generation: self.generation,
            sha: self.sha.clone(),
            intent: self.intent.clone(),
            status: self.status.clone(),
            error: self.error.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            commit_message: None,
            commit_author: None,
            actor: None,
            finished_at: None,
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
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    let project = app.id.as_str();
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
    let mut deployments: Vec<TargetAttempt> = rows
        .into_iter()
        .take(limit as usize)
        .map(|row| row.attempt(project))
        .collect();
    super::farol_projects::enrich_attempts(state, &app, access, &mut deployments).await?;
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
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    let project = app.id.as_str();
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
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    service::observe::metrics(state, &app.id, hours, environment)
        .await
        .map_err(scrub)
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
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    service::observe::breakdown(state, &app.id, hours, environment)
        .await
        .map_err(scrub)
}

/// MCP/HTTP shared read: the metrics version the dashboard polls before
/// its window queries.
pub async fn project_metrics_version(
    state: &AppState,
    access: &Access,
    project: &str,
    environment: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    service::observe::metrics_version(state, &app.id, environment)
        .await
        .map_err(scrub)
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
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    let lines = service::observe::logs_lines(state, &app.id, environment)
        .await
        .map_err(scrub)?;
    let take = limit.unwrap_or(MAX_LOG_LINES).clamp(1, MAX_LOG_LINES);
    Ok(if lines.len() > take {
        lines[lines.len() - take..].to_vec()
    } else {
        lines
    })
}

/// MCP/HTTP shared read: filtered issues with counts. `status`
/// defaults to `open`, like the v1 read.
pub async fn error_list(
    state: &AppState,
    access: &Access,
    project: &str,
    status: Option<&str>,
    environment: Option<&str>,
    source: Option<&str>,
) -> Result<service::errors::ErrorOverview, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    service::errors::overview(
        state,
        &app.id,
        status.unwrap_or("open"),
        environment,
        source,
    )
    .await
    .map_err(scrub)
}

/// MCP/HTTP shared read: one issue with its occurrences, frames and logs.
pub async fn error_detail(
    state: &AppState,
    access: &Access,
    project: &str,
    fingerprint: &str,
    environment: Option<&str>,
) -> Result<service::errors::ErrorIssueDetail, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    service::errors::get(state, &app.id, fingerprint.trim(), environment)
        .await
        .map_err(scrub)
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
    let project = require_mutation(
        &state.pool,
        access,
        "error.triage",
        Scope::ProjectDeploy,
        project,
    )
    .await?;
    let outcome =
        service::errors::set_status(state, &project, fingerprint.trim(), status.trim(), None)
            .await
            .map_err(scrub);
    audit_result(&state.pool, access, "error.triage", &project, outcome).await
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

/// `?target=` (alias `?target_id=`) on the env routes: absent addresses the
/// project-level rows; a value names the `deployment_target` row whose
/// overrides are addressed (the production target behaves like absent).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvTargetQuery {
    #[serde(default, alias = "targetId", alias = "target_id")]
    target: Option<String>,
}

/// Which rows one env-route call addresses: the project-level `app_env`
/// rows, or one preview environment's own `environment_env` overrides
/// (stack spec §4.2 — previews never inherit production values).
enum EnvAddress {
    Project { target_id: Option<String> },
    Preview { target_id: String, env_id: String },
}

/// Resolve the env rows addressed by one call: scope gate (403) before any
/// existence lookup (404), so a grant that cannot touch the address learns
/// nothing about which rows exist. A preview target without a deployed
/// environment row has no overrides yet and reads as 404.
async fn resolve_env_address(
    state: &AppState,
    access: &Access,
    action: &'static str,
    scope: Scope,
    project: &str,
    target: Option<&str>,
) -> Result<(String, EnvAddress), ApiError> {
    let project = project.trim();
    let target = match target {
        None => None,
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(t),
    };
    let resolved = match super::farol_projects::resolve_project(&state.pool, project).await {
        Ok(app) => Some(app),
        Err(ApiError::NotFound(_)) => None,
        Err(error) => return Err(scrub(error)),
    };
    let canonical = resolved
        .as_ref()
        .map(|app| app.id.as_str())
        .unwrap_or(project);
    if !access.allows(scope, Some(canonical), target) {
        // Denials audit only for well-formed ids on the grant's own
        // project (the data-route rule): a refused attempt cannot mint
        // rows against arbitrary project or target strings.
        if resource_owns_project(access, canonical)
            && super::farol_data::auditable_id(canonical)
            && !target.is_some_and(|t| !super::farol_data::auditable_id(t))
        {
            audit_mutation(
                &state.pool,
                access,
                action,
                canonical,
                target,
                None,
                "denied",
            )
            .await;
        }
        return Err(ApiError::forbidden("grant does not allow this operation"));
    }
    let Some(app) = resolved else {
        return Err(ApiError::not_found("project not found"));
    };
    let Some(tid) = target else {
        return Ok((app.id, EnvAddress::Project { target_id: None }));
    };
    let row = match crate::deployment_target::get_target(&state.pool, tid).await {
        Ok(Some(row)) if row.app_id == app.id => row,
        Ok(_) => return Err(ApiError::not_found("target not found")),
        Err(e) => {
            return Err(scrub(ApiError::internal(format!(
                "target lookup failed: {e:#}"
            ))));
        }
    };
    if row.kind != TargetKind::Preview {
        return Ok((
            app.id,
            EnvAddress::Project {
                target_id: Some(row.id),
            },
        ));
    }
    let env = crate::db::get_environment_by_ref(&state.pool, &app.id, &row.source_ref)
        .await
        .map_err(|e| {
            scrub(ApiError::internal(format!(
                "environment lookup failed: {e:#}"
            )))
        })?;
    match env {
        Some(env) => Ok((
            app.id,
            EnvAddress::Preview {
                target_id: row.id,
                env_id: env.id,
            },
        )),
        None => Err(ApiError::not_found("preview environment not deployed")),
    }
}

/// Overlay sealed names onto masked plaintext rows: sealed wins (a name is
/// either secret or plaintext, never both — the writers keep it that way,
/// this does not trust it). Sealed rows always render `value: ""` with
/// `secret: true`, even for `FLAG_*` names: the sealed value never travels.
fn overlay_sealed_views(
    views: Vec<EnvVarView>,
    sealed: &[crate::db::SealedEnv],
) -> Vec<EnvVarView> {
    if sealed.is_empty() {
        return views;
    }
    let mut by_name: std::collections::BTreeMap<String, EnvVarView> =
        views.into_iter().map(|v| (v.name.clone(), v)).collect();
    for row in sealed {
        by_name.insert(
            row.name.clone(),
            EnvVarView {
                name: row.name.clone(),
                value: String::new(),
                secret: true,
                updated_at: row.updated_at.clone(),
            },
        );
    }
    by_name.into_values().collect()
}

/// MCP/HTTP shared read: the addressed env names with masked values.
/// Needs `project:read` on the project, or on the named target for a
/// target-scoped grant; a preview-only grant (no read scope) reads as 403,
/// so preview grants never reach production secrets through this API.
/// Sealed names (stack spec §4.8) render `value: ""` with `secret: true`;
/// secret values never appear in any response, log, audit or error body.
pub async fn list_env_masked(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<Vec<EnvVarView>, ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.list",
        Scope::ProjectRead,
        project,
        target,
    )
    .await?;
    let (views, sealed) = match address {
        EnvAddress::Project { .. } => {
            let rows = service::env::list(state, &project_id)
                .await
                .map_err(scrub)?;
            let sealed =
                crate::db::list_sealed_env(&state.pool, crate::db::SecretOwner::App, &project_id)
                    .await
                    .map_err(|e| {
                        scrub(ApiError::internal(format!("sealed env list failed: {e}")))
                    })?;
            (rows.iter().map(mask_row).collect(), sealed)
        }
        EnvAddress::Preview { env_id, .. } => {
            let rows = crate::db::list_env_override(&state.pool, &env_id)
                .await
                .map_err(|e| scrub(ApiError::internal(format!("override list failed: {e:#}"))))?;
            let sealed = crate::db::list_sealed_env(
                &state.pool,
                crate::db::SecretOwner::Environment,
                &env_id,
            )
            .await
            .map_err(|e| scrub(ApiError::internal(format!("sealed env list failed: {e}"))))?;
            (rows.iter().map(mask_row).collect(), sealed)
        }
    };
    Ok(overlay_sealed_views(views, &sealed))
}

/// MCP/HTTP shared mutation: write one variable on the addressed rows
/// (project-level, or one preview's overrides via `?target=`). Needs
/// `project:deploy` on the project, or on the named target for a
/// target-scoped grant. The audit row names the variable, never its value.
/// `secret: true` seals under the instance master key (stack spec §4.8)
/// and the response carries the masked row, never the value.
pub async fn set_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    name: &str,
    value: &str,
    secret: bool,
) -> Result<EnvVarView, ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.set",
        Scope::ProjectDeploy,
        project,
        target,
    )
    .await?;
    let outcome_target = match &address {
        EnvAddress::Project { target_id } => target_id.clone(),
        EnvAddress::Preview { target_id, .. } => Some(target_id.clone()),
    };
    let outcome_target = outcome_target.as_deref();
    // Validation runs after the scope gate so a failed write audits like
    // any other failed mutation, under the addressed target.
    let name = name.trim().to_string();
    if !crate::service::env::name_valid(&name) {
        let error = ApiError::bad("name must match [A-Za-z_][A-Za-z0-9_]* (≤64)");
        audit_mutation(
            &state.pool,
            access,
            "env.set",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    if value.len() > 32 * 1024 {
        let error = ApiError::bad("value exceeds 32 KiB");
        audit_mutation(
            &state.pool,
            access,
            "env.set",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    // Every writer keeps the exclusivity invariant (a name is either secret
    // or plaintext, never both): the service setters clear the other row.
    let write = match address {
        EnvAddress::Project { .. } if secret => service::env::set_secret(
            state,
            crate::db::SecretOwner::App,
            &project_id,
            &name,
            value,
        )
        .await
        .map_err(scrub),
        EnvAddress::Project { .. } => service::env::set(state, &project_id, &name, value)
            .await
            .map_err(scrub),
        EnvAddress::Preview { env_id, .. } if secret => service::env::set_secret(
            state,
            crate::db::SecretOwner::Environment,
            &env_id,
            &name,
            value,
        )
        .await
        .map_err(scrub),
        EnvAddress::Preview { env_id, .. } => {
            // The db writer takes the owning project's fence barrier and
            // clears the sealed twin in one transaction.
            crate::db::set_env_override(&state.pool, &env_id, &name, value)
                .await
                .map_err(crate::service::fence::write_refusal)
                .map_err(scrub)?;
            Ok(name.clone())
        }
    };
    match write {
        Ok(name) => {
            audit_mutation(
                &state.pool,
                access,
                "env.set",
                &project_id,
                outcome_target,
                None,
                "ok",
            )
            .await;
            let updated_at = crate::models::now_iso();
            if secret {
                Ok(EnvVarView {
                    name,
                    value: String::new(),
                    secret: true,
                    updated_at,
                })
            } else {
                let (value, is_secret) = mask_value(&name, value);
                Ok(EnvVarView {
                    name,
                    value,
                    secret: is_secret,
                    updated_at,
                })
            }
        }
        Err(error) => {
            audit_mutation(
                &state.pool,
                access,
                "env.set",
                &project_id,
                outcome_target,
                None,
                "failed",
            )
            .await;
            Err(error)
        }
    }
}

/// HTTP shared mutation: delete one variable on the addressed rows. Needs
/// `project:deploy` on the project, or on the named target for a
/// target-scoped grant.
pub async fn delete_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    name: &str,
) -> Result<(), ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.delete",
        Scope::ProjectDeploy,
        project,
        target,
    )
    .await?;
    let outcome_target = match &address {
        EnvAddress::Project { target_id } => target_id.clone(),
        EnvAddress::Preview { target_id, .. } => Some(target_id.clone()),
    };
    let outcome_target = outcome_target.as_deref();
    let name = name.trim();
    if !crate::service::env::name_valid(name) {
        let error = ApiError::bad("invalid name");
        audit_mutation(
            &state.pool,
            access,
            "env.delete",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    // Delete clears both rows (a name is either secret or plaintext: a
    // stale sealed value must never resurface under a re-set name).
    let write = match address {
        EnvAddress::Project { .. } => service::env::delete(state, &project_id, name)
            .await
            .map_err(scrub),
        EnvAddress::Preview { env_id, .. } => {
            crate::db::delete_env_override(&state.pool, &env_id, name)
                .await
                .map_err(crate::service::fence::write_refusal)
                .map_err(scrub)
        }
    };
    match write {
        Ok(()) => {
            audit_mutation(
                &state.pool,
                access,
                "env.delete",
                &project_id,
                outcome_target,
                None,
                "ok",
            )
            .await;
            Ok(())
        }
        Err(error) => {
            audit_mutation(
                &state.pool,
                access,
                "env.delete",
                &project_id,
                outcome_target,
                None,
                "failed",
            )
            .await;
            Err(error)
        }
    }
}

/// Project one domain row, revealing the verification token only on
/// `pending` claims to callers that can manage domains. The challenge
/// name is the exact name `verify` looks up; the CNAME target rides only
/// when the instance configured `NOITE_CF_FALLBACK_HOST`.
fn settings_domain(
    row: &crate::models::AppDomain,
    can_manage: bool,
    cname_target: Option<&str>,
) -> SettingsDomain {
    SettingsDomain {
        hostname: row.hostname.clone(),
        status: if row.is_verified() {
            "verified".to_string()
        } else {
            "pending".to_string()
        },
        verified_at: row.verified_at.clone(),
        verification_token: if !row.is_verified() && can_manage {
            Some(row.token.clone())
        } else {
            None
        },
        challenge_name: crate::dns::challenge_name(&row.hostname),
        cname_target: cname_target.map(str::to_string),
    }
}

fn settings_limits(view: &service::limits::LimitsView) -> SettingsLimits {
    SettingsLimits {
        client_rpm: view.client_rpm,
        app_rpm: view.app_rpm,
        memory_mb: view.memory_mb,
        cpu_max_percent: view.cpu_max_percent,
        pids_max: view.pids_max,
        sleep_after_s: view.sleep_after_s,
        monthly_cap: view.monthly_cap,
        index_policy: view.index_policy.clone(),
        log_retention_days: view.log_retention_days,
        backups_keep: view.backups_keep,
    }
}

/// MCP/HTTP shared read: safe project fields plus domains and limits.
/// Reads `project:read`; every other credential stays out of the
/// projection (pending-claim tokens only reach grants that can manage
/// domains).
pub async fn get_settings(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSettings, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    get_settings_inner(state, access, &app.id)
        .await
        .map_err(scrub)
}

/// Whether the caller may see pending-claim verification tokens: only
/// grants that can manage domains (add/verify/remove).
fn can_manage_domains(access: &Access, project: &str) -> bool {
    access.allows(Scope::InstanceDomains, Some(project), None)
}

/// MCP/HTTP shared mutation: apply the present settings fields, gated
/// per field class — the desired-state flip needs `project:deploy`;
/// limit overrides (quotas, §4.2), the index policy and the
/// browser-telemetry switch need `instance:limits`. A patch spanning
/// both classes needs both scopes, and every scope check runs before
/// any write, so a denied second check applies nothing. An empty patch
/// keeps the `project:deploy` gate. Each applied step audits under its
/// own action word, so a limits failure after a desired-state flip
/// still leaves both rows. An explicit JSON `null` resets a limit to
/// the platform default; an absent field leaves it alone.
pub async fn patch_settings(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PatchSettingsBody,
) -> Result<ProjectSettings, ApiError> {
    let limits_touched = body.client_rpm.is_some()
        || body.app_rpm.is_some()
        || body.memory_mb.is_some()
        || body.cpu_max_percent.is_some()
        || body.pids_max.is_some()
        || body.sleep_after_s.is_some()
        || body.monthly_cap.is_some()
        || body.index_policy.is_some()
        || body.log_retention_days.is_some()
        || body.backups_keep.is_some();
    // The browser-telemetry switch rides the same instance-limits scope
    // bucket as the quotas (an instance policy knob, like `indexPolicy`).
    let telemetry_touched = body.browser_telemetry.is_some();
    let instance_touched = limits_touched || telemetry_touched;
    // Field-scoped baseline: `desired_state` alone (and, unchanged, an
    // empty patch) needs only `project:deploy`; limits/telemetry alone
    // need only `instance:limits`, so a service bearer holding
    // `instance:limits` but not `project:deploy` can reach them. A patch
    // spanning both classes requires both scopes. All checks run before
    // any write, under the one `settings.update` denial word.
    let mut project = if body.desired_state.is_some() || !instance_touched {
        require_mutation(
            &state.pool,
            access,
            "settings.update",
            Scope::ProjectDeploy,
            project,
        )
        .await?
    } else {
        project.trim().to_string()
    };
    if instance_touched {
        project = require_mutation(
            &state.pool,
            access,
            "settings.update",
            Scope::InstanceLimits,
            &project,
        )
        .await?;
    }
    if let Some(desired) = body.desired_state.as_deref() {
        audit_result(
            &state.pool,
            access,
            "settings.desired_state",
            &project,
            service::apps::patch(state, &project, Some(desired))
                .await
                .map_err(scrub),
        )
        .await?;
    }
    if limits_touched {
        let outcome = apply_limits_patch(state, &project, &body).await;
        audit_result(&state.pool, access, "settings.limits", &project, outcome).await?;
    }
    if let Some(enabled) = body.browser_telemetry {
        let outcome = service::browser_telemetry::set(state, &project, enabled, "admin")
            .await
            .map_err(scrub);
        audit_result(
            &state.pool,
            access,
            "settings.browser_telemetry",
            &project,
            outcome,
        )
        .await?;
    }
    get_settings_inner(state, access, &project)
        .await
        .map_err(scrub)
}

/// Apply the present limit overrides, keeping untouched fields. `None`
/// clears back to the platform default. Returns the raw service outcome;
/// the caller audits it, so a partial patch stays visible.
async fn apply_limits_patch(
    state: &AppState,
    project: &str,
    body: &PatchSettingsBody,
) -> Result<(), ApiError> {
    let current = settings_limits(&service::limits::get(state, project).await?);
    service::limits::set(
        state,
        project,
        body.client_rpm.unwrap_or(current.client_rpm),
        body.app_rpm.unwrap_or(current.app_rpm),
        body.memory_mb.unwrap_or(current.memory_mb),
        body.cpu_max_percent.unwrap_or(current.cpu_max_percent),
        body.pids_max.unwrap_or(current.pids_max),
        body.sleep_after_s.unwrap_or(current.sleep_after_s),
        body.monthly_cap.unwrap_or(current.monthly_cap),
        body.index_policy
            .clone()
            .unwrap_or(Some(current.index_policy.clone())),
        body.log_retention_days
            .unwrap_or(current.log_retention_days),
        body.backups_keep.unwrap_or(current.backups_keep),
        Some("admin"),
    )
    .await?;
    Ok(())
}

/// Settings read after the scope check already passed (shared by the GET
/// handler and the PATCH read-back). Tokens ride only to domain managers.
async fn get_settings_inner(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSettings, ApiError> {
    let resolved = super::farol_projects::resolve_project(&state.pool, project)
        .await
        .map_err(scrub)?;
    let project = resolved.id.as_str();
    let can_manage = can_manage_domains(access, project);
    let app = service::apps::get(state, project).await.map_err(scrub)?;
    let labels = crate::db::labels::list_labels(&state.pool, &app.id)
        .await
        .map_err(|e| scrub(ApiError::internal(format!("labels read failed: {e}"))))?;
    let domains = service::domains::list(state, project, Some("view"))
        .await
        .map_err(scrub)?;
    let limits = service::limits::get(state, project).await.map_err(scrub)?;
    let last_request_at = crate::db::last_edge_minute(&state.pool, &app.id)
        .await
        .map_err(|e| scrub(ApiError::internal(format!("activity read failed: {e}"))))?;
    let browser_telemetry = service::browser_telemetry::get(state, &app.id)
        .await
        .map_err(scrub)?;
    let mut projects = [Project {
        id: app.id,
        slug: app.slug,
        name: app.name,
        status: app.status.as_str().to_string(),
        desired_state: app.desired_state.as_str().to_string(),
        serving_sha: app.last_deploy_sha,
        url: String::new(),
        domains: Vec::new(),
        git_url: None,
        source_mode: "unlinked".into(),
        last_deployment: None,
        created_at: app.created_at,
        updated_at: app.updated_at,
        last_request_at,
        labels,
    }];
    super::farol_projects::attach_project_extras(state, &mut projects).await?;
    Ok(ProjectSettings {
        project: projects.into_iter().next().expect("single project"),
        domains: domains
            .iter()
            .map(|row| settings_domain(row, can_manage, state.config.cf_fallback_host.as_deref()))
            .collect(),
        limits: settings_limits(&limits),
        browser_telemetry,
    })
}

/// MCP/HTTP shared read: the project's domain claims. Either
/// `project:read` or `instance:domains` may list — the service plane
/// reads its claims back with the same scope it manages them under —
/// but pending-claim tokens only reach grants that can manage domains.
/// The gate runs before any lookup, so a caller with neither scope gets
/// 403 whether or not the project exists.
pub async fn list_domains_v2(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if access.allows(Scope::ProjectRead, Some(canonical), None)
                || access.allows(Scope::InstanceDomains, Some(canonical), None)
            {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this operation"))
            }
        },
    )
    .await?;
    let project = app.id.as_str();
    let can_manage = can_manage_domains(access, project);
    Ok(service::domains::list(state, project, Some("view"))
        .await
        .map_err(scrub)?
        .iter()
        .map(|row| settings_domain(row, can_manage, state.config.cf_fallback_host.as_deref()))
        .collect())
}

/// MCP/HTTP shared mutation: claim a hostname. Ingress (§4.2) needs
/// `instance:domains`. The caller just proved it, so the projection carries
/// the pending claim's verification token.
pub async fn add_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "domain.add",
        Scope::InstanceDomains,
        project,
    )
    .await?;
    let outcome = service::domains::add(state, &project, hostname, Some("admin")).await;
    audit_result(&state.pool, access, "domain.add", &project, outcome)
        .await
        .map(|domains| {
            domains
                .iter()
                .map(|row| settings_domain(row, true, state.config.cf_fallback_host.as_deref()))
                .collect()
        })
}

/// MCP/HTTP shared mutation: prove a pending claim. Ingress (§4.2) needs
/// `instance:domains`. Failures keep the service's hint (which TXT record to
/// create); the handler wraps them as typed JSON so the hint survives the
/// edge instead of collapsing to a generic code.
pub async fn verify_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "domain.verify",
        Scope::InstanceDomains,
        project,
    )
    .await?;
    let outcome = service::domains::verify(state, &project, hostname, Some("admin")).await;
    audit_result(&state.pool, access, "domain.verify", &project, outcome)
        .await
        .map(|domains| {
            domains
                .iter()
                .map(|row| settings_domain(row, true, state.config.cf_fallback_host.as_deref()))
                .collect()
        })
}

/// MCP/HTTP shared mutation: drop a hostname claim. Ingress (§4.2) needs
/// `instance:domains`.
pub async fn remove_domain_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    hostname: &str,
) -> Result<Vec<SettingsDomain>, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "domain.remove",
        Scope::InstanceDomains,
        project,
    )
    .await?;
    let outcome = service::domains::remove(state, &project, hostname, Some("admin")).await;
    audit_result(&state.pool, access, "domain.remove", &project, outcome)
        .await
        .map(|domains| {
            domains
                .iter()
                .map(|row| settings_domain(row, true, state.config.cf_fallback_host.as_deref()))
                .collect()
        })
}

/// MCP/HTTP shared read: the app's limit overrides.
pub async fn get_limits_v2(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<SettingsLimits, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    Ok(settings_limits(
        &service::limits::get(state, &app.id).await.map_err(scrub)?,
    ))
}

/// MCP/HTTP shared mutation: replace the app's limit overrides (`None`
/// clears back to the platform default). Quotas (§4.2) need
/// `instance:limits`.
pub async fn put_limits_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PutLimitsBody,
) -> Result<SettingsLimits, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "limits.update",
        Scope::InstanceLimits,
        project,
    )
    .await?;
    let outcome = service::limits::set(
        state,
        &project,
        body.client_rpm,
        body.app_rpm,
        body.memory_mb,
        body.cpu_max_percent,
        body.pids_max,
        body.sleep_after_s,
        body.monthly_cap,
        body.index_policy,
        body.log_retention_days,
        body.backups_keep,
        Some("admin"),
    )
    .await;
    audit_result(&state.pool, access, "limits.update", &project, outcome)
        .await
        .map(|limits| settings_limits(&limits))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/deployments",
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
    path = "/api/v1/projects/{project_id}/targets",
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
    path = "/api/v1/projects/{project_id}/metrics",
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
    path = "/api/v1/projects/{project_id}/metrics/breakdown",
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
    path = "/api/v1/projects/{project_id}/metrics/summary",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("environmentId" = Option<String>, Query, description = "Preview environment id; defaults to production"),
        ("hours" = Option<i64>, Query, description = "24 (default), 168 or 720")
    ),
    responses((status = 200, description = "Window totals, latency percentiles, hourly status counts, top paths and traffic", body = Object)),
    security(("grant" = []))
)]
async fn metrics_summary_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<crate::db::traffic::Summary>, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        require_project_read,
    )
    .await?;
    service::observe::metrics_summary(
        &state,
        &app.id,
        query.hours.unwrap_or(24),
        query.environment_id.as_deref(),
    )
    .await
    .map(Json)
    .map_err(scrub)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/metrics/version",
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
    path = "/api/v1/projects/{project_id}/logs",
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
    path = "/api/v1/projects/{project_id}/logs/entries",
    params(("project_id" = String, Path, description = "Project id"), LogQuery),
    responses((status = 200, description = "Fleet stdout and stderr, oldest first; exclusive cursors", body = Vec<LogEntry>)),
    security(("grant" = []))
)]
async fn log_entries_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Vec<LogEntry>>, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        require_project_read,
    )
    .await?;
    service::observe::log_entries(&state, &app.id, &query)
        .await
        .map(Json)
        .map_err(scrub)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/errors",
    params(("project_id" = String, Path, description = "Project id"), ErrorListQuery),
    responses((status = 200, description = "Error issues, status counts and trailing-hour fleet 5xx", body = Object)),
    security(("grant" = []))
)]
async fn error_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<ErrorListQuery>,
) -> Result<Json<service::errors::ErrorOverview>, ApiError> {
    let environment = query.environment_id.as_deref().filter(|s| !s.is_empty());
    error_list(
        &state,
        &access,
        &project_id,
        query.status.as_deref(),
        environment,
        query.source.as_deref(),
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/errors/{fingerprint}",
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
    path = "/api/v1/projects/{project_id}/errors/{fingerprint}",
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
    patch,
    path = "/api/v1/projects/{project_id}/errors",
    params(("project_id" = String, Path, description = "Project id"), ("environmentId" = Option<String>, Query, description = "Preview environment id; omit for production")),
    request_body = TriageSelection,
    responses((status = 200, description = "Distinct matched issues", body = TriageResult)),
    security(("grant" = []))
)]
async fn triage_selection_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project): Path<String>,
    Query(query): Query<ScopeQuery>,
    Json(body): Json<TriageSelection>,
) -> Result<Json<TriageResult>, ApiError> {
    let action = "error.triage";
    let project =
        require_mutation(&state.pool, &access, action, Scope::ProjectDeploy, &project).await?;
    let outcome = if !(1..=100).contains(&body.fingerprints.len())
        || body
            .fingerprints
            .iter()
            .any(|fp| fp.is_empty() || fp.len() > 64)
    {
        Err(ApiError::bad(
            "expected 1–100 fingerprints of 1–64 bytes each",
        ))
    } else {
        let ids = body
            .fingerprints
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        service::errors::triage(
            &state,
            &project,
            &ids,
            body.status.trim(),
            query.environment_id.as_deref(),
        )
        .await
    };
    let updated = audit_result(&state.pool, &access, action, &project, outcome).await?;
    Ok(Json(TriageResult { updated }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/env",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Env names with masked values", body = Vec<EnvVarView>)),
    security(("grant" = []))
)]
async fn list_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<EnvTargetQuery>,
) -> Result<Json<Vec<EnvVarView>>, ApiError> {
    list_env_masked(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/env",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = SetEnvBody,
    responses((status = 200, description = "The written variable, masked", body = EnvVarView)),
    security(("grant" = []))
)]
async fn set_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<EnvTargetQuery>,
    Json(body): Json<SetEnvBody>,
) -> Result<Json<EnvVarView>, ApiError> {
    set_env_var(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &body.name,
        &body.value,
        body.secret,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/env/{name}",
    params(("project_id" = String, Path, description = "Project id"), ("name" = String, Path, description = "Variable name")),
    responses((status = 200, description = "Variable deleted", body = Object)),
    security(("grant" = []))
)]
async fn delete_env_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, name)): Path<(String, String)>,
    Query(query): Query<EnvTargetQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    delete_env_var(&state, &access, &project_id, query.target.as_deref(), &name)
        .await
        .map(|()| Json(serde_json::json!({ "ok": true })))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/settings",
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
    path = "/api/v1/projects/{project_id}/settings",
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
    path = "/api/v1/projects/{project_id}/domains",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Domain claims with DNS targets (pending tokens only for domain managers; reads need project:read or instance:domains)", body = Vec<SettingsDomain>)),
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
    path = "/api/v1/projects/{project_id}/domains",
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
) -> Response {
    match add_domain_v2(&state, &access, &project_id, &body.hostname).await {
        Ok(domains) => (StatusCode::OK, Json(domains)).into_response(),
        Err(error) => json_error(error),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/domains/verify",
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
) -> Response {
    match verify_domain_v2(&state, &access, &project_id, &body.hostname).await {
        Ok(domains) => (StatusCode::OK, Json(domains)).into_response(),
        Err(error) => json_error(error),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/domains/{hostname}",
    params(("project_id" = String, Path, description = "Project id"), ("hostname" = String, Path, description = "Claimed hostname")),
    responses((status = 200, description = "Updated domain claims", body = Vec<SettingsDomain>)),
    security(("grant" = []))
)]
async fn remove_domain_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, hostname)): Path<(String, String)>,
) -> Response {
    match remove_domain_v2(&state, &access, &project_id, &hostname).await {
        Ok(domains) => (StatusCode::OK, Json(domains)).into_response(),
        Err(error) => json_error(error),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/limits",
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
    path = "/api/v1/projects/{project_id}/limits",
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
            cpu_max_percent: body.cpu_max_percent,
            pids_max: body.pids_max,
            sleep_after_s: body.sleep_after_s,
            monthly_cap: body.monthly_cap,
            index_policy: body.index_policy,
            log_retention_days: body.log_retention_days,
            backups_keep: body.backups_keep,
        },
    )
    .await
    .map(Json)
}

/// A project's edge state as `/api/v1` serves it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStateView {
    /// Project id.
    pub project_id: String,
    /// `active | sleeping | held | suspended | expired`.
    pub state: String,
    /// Last state write (ISO-8601 UTC).
    pub updated_at: String,
    /// Grant label that wrote the state; empty on read.
    pub updated_by: String,
}

/// `PUT .../state` body: the state to enforce from the next edge push.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PutStateBody {
    pub state: String,
}

/// MCP/HTTP shared read: the project's edge state (`active` by default).
pub async fn get_state_v2(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectStateView, ApiError> {
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_read,
    )
    .await?;
    let view = service::edge_state::get(state, &app.id).await?;
    Ok(ProjectStateView {
        project_id: view.project_id,
        state: view.state,
        updated_at: view.updated_at,
        updated_by: view.updated_by,
    })
}

/// MCP/HTTP shared mutation: set the project's edge state. The table push
/// rebuilds immediately, so enforcement lags one push, never one tick.
/// Gate: `instance:state` on the instance (`instance:admin` still implies
/// it through the allows wildcard); a project grant — even one smuggling
/// an instance scope — sets nothing.
pub async fn put_state_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PutStateBody,
) -> Result<ProjectStateView, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "state.update",
        Scope::InstanceState,
        project,
    )
    .await?;
    let outcome = service::edge_state::set(
        state,
        &project,
        body.state.trim(),
        Some("admin"),
        &access.principal_id,
    )
    .await;
    audit_result(&state.pool, access, "state.update", &project, outcome)
        .await
        .map(|view| ProjectStateView {
            project_id: view.project_id,
            state: view.state,
            updated_at: view.updated_at,
            updated_by: view.updated_by,
        })
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/state",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Project edge state", body = ProjectStateView)),
    security(("grant" = []))
)]
async fn get_state_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectStateView>, ApiError> {
    get_state_v2(&state, &access, &project_id).await.map(Json)
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/state",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PutStateBody,
    responses((status = 200, description = "Updated edge state", body = ProjectStateView)),
    security(("grant" = []))
)]
async fn put_state_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PutStateBody>,
) -> Result<Json<ProjectStateView>, ApiError> {
    put_state_v2(&state, &access, &project_id, body)
        .await
        .map(Json)
}

/// A minted one-time look token as `/api/v1` serves it. `token` is the raw
/// bearer: it appears here once and is never stored — the database holds
/// only its SHA-256 hash.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LookTokenMintView {
    /// Project id.
    pub project_id: String,
    /// The raw bearer (shown once). Present as `?noite_look=<token>`.
    pub token: String,
    /// Expiry (ISO-8601 UTC, at most 60 s out).
    pub expires_at: String,
}

/// `POST .../look-tokens` body: every field optional. `ttlSecs` defaults
/// to 60 and is refused past it.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MintLookTokenBody {
    /// Seconds until expiry (1..=60, default 60).
    pub ttl_secs: Option<i64>,
}

/// MCP/HTTP shared mint: a one-time bearer admitting a single request past
/// a non-active state page. Needs `project:read` on the project — the scope
/// gate runs before the existence lookup, so a grant scoped to another
/// project reads as 403 here and can never mint for it. The mint joins the
/// pushed table within one push; denials audit as `denied` under
/// `look_token.mint` like every other mutation attempt.
pub async fn mint_look_token_v2(
    state: &AppState,
    access: &Access,
    project: &str,
    body: MintLookTokenBody,
) -> Result<LookTokenMintView, ApiError> {
    let project = require_mutation(
        &state.pool,
        access,
        "look_token.mint",
        Scope::ProjectRead,
        project,
    )
    .await?;
    let outcome = service::look_tokens::mint(state, &project, body.ttl_secs).await;
    audit_result(&state.pool, access, "look_token.mint", &project, outcome)
        .await
        .map(|mint| LookTokenMintView {
            project_id: mint.project_id,
            token: mint.token,
            expires_at: mint.expires_at,
        })
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/look-tokens",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = MintLookTokenBody,
    responses((status = 200, description = "Minted one-time look token (shown once)", body = LookTokenMintView)),
    security(("grant" = []))
)]
async fn mint_look_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<MintLookTokenBody>,
) -> Result<Json<LookTokenMintView>, ApiError> {
    mint_look_token_v2(&state, &access, &project_id, body)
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

    /// A real grant minted in runner SQLite: the bearer for handler-level
    /// tests plus the [`Access`] the bearer middleware resolves it to.
    async fn grant_token(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: crate::authority::Resource,
    ) -> (String, Access) {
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
        let access = authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates");
        (bearer, access)
    }

    /// The [`Access`] half of [`grant_token`], for tests that call the
    /// shared functions directly.
    async fn grant_access(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: crate::authority::Resource,
    ) -> Access {
        grant_token(pool, scopes, resource).await.1
    }

    async fn seed_pending_claim(
        pool: &sqlx::SqlitePool,
        app_id: &str,
        hostname: &str,
        token: &str,
    ) {
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, status, token, verified_at, created_at) \
             VALUES (?, ?, 'pending', ?, NULL, ?)",
        )
        .bind(hostname)
        .bind(app_id)
        .bind(token)
        .bind(crate::models::now_iso())
        .execute(pool)
        .await
        .expect("seed pending claim");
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
    async fn journal_pages_are_authorized_and_scoped_before_filtering() {
        use crate::authority::Resource;
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;

        let h = Harness::new().await;
        let app = h.seed_app("journal").await;
        let other = h.seed_app("foreign").await;
        let pool = &h.state.pool;
        let project = Resource::Project {
            project_id: app.id.clone(),
        };
        let (reader, _) = grant_token(pool, &[Scope::ProjectRead], project.clone()).await;
        let (writer, _) = grant_token(pool, &[Scope::ProjectDeploy], project).await;
        for (id, env, body) in [
            (&app.id, "", "WARN event=\"http_connection_failures\""),
            (&app.id, "", "visible"),
            (&app.id, "preview", "private preview"),
            (&other.id, "", "private project"),
        ] {
            sqlx::query("INSERT INTO metrics.app_log_journal (app_id, environment_id, ts_us, stream, body) VALUES (?, ?, 1234567, 'stderr', ?)")
                .bind(id).bind(env).bind(body).execute(pool).await.unwrap();
        }
        let get = |token: &str, id: &str, path: &str| {
            let req = Request::get(format!("/api/v1/projects/{id}/{path}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            h.router.clone().oneshot(req)
        };
        for path in ["logs/entries", "metrics/summary"] {
            for (token, id) in [(&writer, &app.id), (&reader, &other.id)] {
                assert_eq!(
                    get(token, id, path).await.unwrap().status(),
                    StatusCode::FORBIDDEN
                );
            }
            assert_eq!(
                get(&reader, &app.id, &format!("{path}?environmentId=missing"))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            get(&reader, &app.id, "metrics/summary?hours=25")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&reader, &app.id, "metrics/summary?hours=24")
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let page = get(
            &reader,
            &app.id,
            "logs/entries?sinceSeq=0&fromMs=1234&toMs=1234&stream=stderr&limit=1",
        )
        .await
        .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 4096).await.unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["body"], "visible");
        assert_eq!(rows[0]["tsUs"], 1234567);
        assert_eq!(rows[0]["stream"], "stderr");
        assert!(rows[0]["seq"].as_i64().unwrap() > 0);
        assert_eq!(
            get(&reader, &app.id, "logs/entries?sinceSeq=1&beforeSeq=3")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        h.finish().await;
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
            list_env_masked(&harness.state, &deploy_only, &app.id, None).await,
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
            set_env_var(&harness.state, &reader, &app.id, None, "A", "b", false).await,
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
            list_env_masked(&harness.state, &reader, &other.id, None)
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
        let vars = list_env_masked(&harness.state, &reader, &app.id, None)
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
        let written = set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "ROTATED",
            &secret,
            false,
        )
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
    /// Stack spec §4.8: `secret: true` seals under the instance master key.
    /// The value is write-only on read (masked), never in `app_env`, never
    /// in audit or error bodies; only the resolved deploy path unseals it,
    /// and unsealing without the master key fails instead of shipping empty.
    #[tokio::test]
    async fn secret_env_sealed_masked_and_resolved() {
        let harness = Harness::new().await;
        let app = harness.seed_app("sealed").await;
        let value = format!("live-secret-{}", new_id());
        let deployer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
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
        // A validation failure names the rule, never the value.
        let err = set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "BAD NAME",
            &value,
            true,
        )
        .await
        .expect_err("bad name fails");
        assert!(!err.to_string().contains(&value), "error leaks a value");
        // Write the secret: the response carries the masked row only.
        let written = set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "API_TOKEN",
            &value,
            true,
        )
        .await
        .expect("set secret");
        assert_eq!(written.name, "API_TOKEN");
        assert!(written.secret);
        assert!(written.value.is_empty());
        // No plaintext row exists; one sealed row does.
        assert!(
            crate::db::get_env(&harness.state.pool, &app.id, "API_TOKEN")
                .await
                .expect("read")
                .is_none(),
            "a secret never lands in app_env"
        );
        let sealed =
            crate::db::list_sealed_env(&harness.state.pool, crate::db::SecretOwner::App, &app.id)
                .await
                .expect("sealed");
        assert_eq!(sealed.len(), 1);
        // Even a FLAG_* name reads masked once sealed: the sealed value
        // never travels, whatever the toggle rule would do.
        set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "FLAG_DARK",
            "1",
            true,
        )
        .await
        .expect("set sealed flag");
        let vars = list_env_masked(&harness.state, &reader, &app.id, None)
            .await
            .expect("list");
        assert_eq!(vars.len(), 2);
        for row in &vars {
            assert!(row.secret, "{} reads secret", row.name);
            assert!(row.value.is_empty(), "{} reads empty", row.name);
        }
        let blob = serde_json::to_string(&vars).expect("json");
        assert!(!blob.contains(&value), "list response leaks a value");
        // The audit trail names the variable without ever carrying values.
        let raw: Vec<(String,)> = sqlx::query_as("SELECT action || '|' || IFNULL(project_id,'') || '|' || IFNULL(sha,'') || '|' || outcome FROM audit_log")
            .fetch_all(&harness.state.pool)
            .await
            .expect("audit text");
        assert!(!raw.is_empty());
        for (line,) in raw {
            assert!(!line.contains(&value), "audit leaks a value: {line}");
        }
        // The resolved deploy paths unseal; without the master key they
        // fail instead of shipping a missing or empty secret.
        let master = harness.state.config.master_key.as_ref();
        assert!(master.is_some(), "tests run with a master key");
        for resolved in [
            service::env::tenant_env_resolved_parts(&harness.state.pool, master, &app.id).await,
            service::env::worker_settings_resolved_parts(&harness.state.pool, master, &app.id)
                .await,
        ] {
            let pairs = resolved.expect("resolved inject");
            assert!(
                pairs.contains(&("API_TOKEN".to_string(), value.clone())),
                "resolved pairs unseal: {pairs:?}"
            );
        }
        let err = service::env::tenant_env_resolved_parts(&harness.state.pool, None, &app.id)
            .await
            .expect_err("unseal without the master key fails");
        assert!(
            !err.to_string().contains(&value),
            "unseal error leaks a value"
        );
        // Toggling back to plaintext clears the sealed row: a name is
        // either secret or plaintext, never both.
        set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "API_TOKEN",
            "plain",
            false,
        )
        .await
        .expect("set plaintext");
        assert!(
            crate::db::list_sealed_env(&harness.state.pool, crate::db::SecretOwner::App, &app.id)
                .await
                .expect("sealed")
                .iter()
                .all(|row| row.name != "API_TOKEN"),
            "plaintext write clears the sealed twin"
        );
        assert!(
            crate::db::get_env(&harness.state.pool, &app.id, "API_TOKEN")
                .await
                .expect("read")
                .is_some(),
            "plaintext write lands in app_env"
        );
        harness.finish().await;
    }

    /// stack spec §4.2: `?target=` addresses one preview's own overrides —
    /// production values never flow down, preview values never flow up, and
    /// a target-scoped grant reaches only its own target.
    #[tokio::test]
    async fn preview_env_overrides_are_target_scoped() {
        use crate::authority::Resource;
        use crate::models::EnvironmentKind;
        let harness = Harness::new().await;
        let app = harness.seed_app("previewed").await;
        let prod_target = seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "production",
            TargetKind::Production,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        let preview_target = seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "refs/heads/feature",
            TargetKind::Preview,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        let other_target = seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "refs/heads/other",
            TargetKind::Preview,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        // The preview's fleet row: without it the target has no overrides
        // yet (404); the other preview target stays rowless on purpose.
        crate::db::create_environment(
            &harness.state.pool,
            &harness.state.config,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feature",
                kind: EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "test",
                listen: 30020,
                internal: 30021,
            },
        )
        .await
        .expect("preview environment");
        let deployer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Production secret at project level.
        set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "SECRET_TOKEN",
            "prod-secret",
            false,
        )
        .await
        .expect("project var");
        // A preview override via the preview target.
        let written = set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            Some(&preview_target),
            "PREVIEW_ONLY",
            "1",
            false,
        )
        .await
        .expect("preview override");
        assert_eq!(written.name, "PREVIEW_ONLY");
        // The preview address serves only its own overrides: the production
        // secret never flows down.
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let preview_vars = list_env_masked(&harness.state, &reader, &app.id, Some(&preview_target))
            .await
            .expect("preview list");
        assert_eq!(
            preview_vars
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["PREVIEW_ONLY"]
        );
        // And the project address is unchanged: no preview value flows up.
        let project_vars = list_env_masked(&harness.state, &reader, &app.id, None)
            .await
            .expect("project list");
        assert!(project_vars.iter().any(|v| v.name == "SECRET_TOKEN"));
        assert!(!project_vars.iter().any(|v| v.name == "PREVIEW_ONLY"));
        // F7: a grant scoped to the production target manages project-level
        // rows through it, exactly like an untargeted project grant.
        let scoped_prod = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            Resource::Target {
                project_id: app.id.clone(),
                target_id: prod_target.clone(),
            },
        )
        .await;
        set_env_var(
            &harness.state,
            &scoped_prod,
            &app.id,
            Some(&prod_target),
            "VIA_PROD_TARGET",
            "1",
            false,
        )
        .await
        .expect("production-target grant writes project rows");
        let project_vars = list_env_masked(&harness.state, &reader, &app.id, None)
            .await
            .expect("project list");
        assert!(project_vars.iter().any(|v| v.name == "VIA_PROD_TARGET"));
        // Naming the production target behaves like absent.
        let via_prod = list_env_masked(&harness.state, &reader, &app.id, Some(&prod_target))
            .await
            .expect("production target list");
        assert_eq!(via_prod.len(), project_vars.len());
        // A preview target with no environment row has no overrides (404,
        // not an empty echo of production).
        assert!(matches!(
            list_env_masked(&harness.state, &reader, &app.id, Some(&other_target)).await,
            Err(ApiError::NotFound(_))
        ));
        // A target-scoped grant reads and manages its own preview only.
        let scoped_read = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            Resource::Target {
                project_id: app.id.clone(),
                target_id: preview_target.clone(),
            },
        )
        .await;
        assert_eq!(
            list_env_masked(&harness.state, &scoped_read, &app.id, Some(&preview_target))
                .await
                .expect("scoped preview list")
                .len(),
            1
        );
        assert!(matches!(
            list_env_masked(&harness.state, &scoped_read, &app.id, None).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            list_env_masked(&harness.state, &scoped_read, &app.id, Some(&other_target)).await,
            Err(ApiError::Forbidden(_))
        ));
        let scoped_deploy = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            Resource::Target {
                project_id: app.id.clone(),
                target_id: preview_target.clone(),
            },
        )
        .await;
        set_env_var(
            &harness.state,
            &scoped_deploy,
            &app.id,
            Some(&preview_target),
            "SCOPED_WRITE",
            "yes",
            false,
        )
        .await
        .expect("scoped preview write");
        assert!(matches!(
            set_env_var(
                &harness.state,
                &scoped_deploy,
                &app.id,
                None,
                "ESCAPE",
                "x",
                false
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            delete_env_var(
                &harness.state,
                &scoped_deploy,
                &app.id,
                Some(&other_target),
                "X"
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        // A malformed target id is refused without minting an audit row
        // against it (a target-scoped grant never matches it, so it lands
        // in the denial path with the raw string).
        assert!(matches!(
            list_env_masked(&harness.state, &scoped_read, &app.id, Some("!!!")).await,
            Err(ApiError::Forbidden(_))
        ));
        let wild: Vec<(String,)> =
            sqlx::query_as("SELECT action FROM audit_log WHERE target_id = '!!!'")
                .fetch_all(&harness.state.pool)
                .await
                .expect("audit rows");
        assert!(wild.is_empty(), "no audit row against a malformed target");
        // A target id from another project is a 404, never a leak.
        let alien = harness.seed_app("alien").await;
        let alien_target = seed_target_with_attempts(
            &harness.state.pool,
            &alien.id,
            "refs/heads/alien-feature",
            TargetKind::Preview,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        assert!(matches!(
            list_env_masked(&harness.state, &reader, &app.id, Some(&alien_target)).await,
            Err(ApiError::NotFound(_))
        ));
        harness.finish().await;
    }
    /// Stack spec §4.8 on previews: a preview's own override seals under
    /// its environment id, never inherits production, and both rows clear
    /// on delete; the environment delete reaps the sealed rows too.
    #[tokio::test]
    async fn secret_preview_override_resolved_and_delete_clears_both() {
        use crate::authority::Resource;
        use crate::models::EnvironmentKind;
        let harness = Harness::new().await;
        let app = harness.seed_app("sealedpreview").await;
        let preview_target = seed_target_with_attempts(
            &harness.state.pool,
            &app.id,
            "refs/heads/feature",
            TargetKind::Preview,
            &["2026-12-01T00:00:00Z"],
        )
        .await;
        let env = crate::db::create_environment(
            &harness.state.pool,
            &harness.state.config,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feature",
                kind: EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "test",
                listen: 30030,
                internal: 30031,
            },
        )
        .await
        .expect("preview environment");
        let deployer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let value = format!("preview-secret-{}", new_id());
        // A production secret the preview must never inherit.
        set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            None,
            "API_TOKEN",
            "prod-value",
            true,
        )
        .await
        .expect("production secret");
        // The preview's own sealed override.
        let written = set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            Some(&preview_target),
            "PREVIEW_KEY",
            &value,
            true,
        )
        .await
        .expect("preview secret");
        assert!(written.secret);
        assert!(written.value.is_empty());
        assert!(
            crate::db::get_env_override(&harness.state.pool, &env.id, "PREVIEW_KEY")
                .await
                .expect("read override")
                .is_none(),
            "a sealed override never lands in environment_env"
        );
        // The project address serves only its own secret; the preview
        // address serves only its own override, masked.
        let project_vars = list_env_masked(&harness.state, &reader, &app.id, None)
            .await
            .expect("project list");
        assert!(project_vars.iter().any(|v| v.name == "API_TOKEN"));
        assert!(!project_vars.iter().any(|v| v.name == "PREVIEW_KEY"));
        let preview_vars = list_env_masked(&harness.state, &reader, &app.id, Some(&preview_target))
            .await
            .expect("preview list");
        assert_eq!(
            preview_vars
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec!["PREVIEW_KEY"]
        );
        assert!(preview_vars[0].secret);
        assert!(preview_vars[0].value.is_empty());
        // Resolved inject: the preview unseals only its own override, the
        // project only its own secret — no heredity either way.
        let master = harness.state.config.master_key.as_ref();
        let env_pairs =
            service::env::environment_tenant_env_resolved(&harness.state.pool, master, &env.id)
                .await
                .expect("preview resolved");
        assert!(env_pairs.contains(&("PREVIEW_KEY".to_string(), value.clone())));
        assert!(!env_pairs.iter().any(|(k, _)| k == "API_TOKEN"));
        let app_pairs =
            service::env::tenant_env_resolved_parts(&harness.state.pool, master, &app.id)
                .await
                .expect("project resolved");
        assert!(!app_pairs.iter().any(|(k, _)| k == "PREVIEW_KEY"));
        let env_vars = service::env::environment_worker_settings_resolved(
            &harness.state.pool,
            master,
            &env.id,
        )
        .await
        .expect("preview vars resolved");
        assert!(env_vars.contains(&("PREVIEW_KEY".to_string(), value.clone())));
        // Delete clears both rows: override and sealed twin.
        delete_env_var(
            &harness.state,
            &deployer,
            &app.id,
            Some(&preview_target),
            "PREVIEW_KEY",
        )
        .await
        .expect("delete override");
        assert!(
            crate::db::list_sealed_env(
                &harness.state.pool,
                crate::db::SecretOwner::Environment,
                &env.id
            )
            .await
            .expect("sealed")
            .is_empty(),
            "delete clears the sealed twin"
        );
        let preview_vars = list_env_masked(&harness.state, &reader, &app.id, Some(&preview_target))
            .await
            .expect("preview list");
        assert!(preview_vars.is_empty());
        // The environment delete reaps the sealed rows of its overrides.
        set_env_var(
            &harness.state,
            &deployer,
            &app.id,
            Some(&preview_target),
            "DOOMED",
            &value,
            true,
        )
        .await
        .expect("preview secret again");
        service::environments::delete(&harness.state, &app.id, &env.id, Some("admin"))
            .await
            .expect("environment delete");
        assert!(
            crate::db::list_sealed_env(
                &harness.state.pool,
                crate::db::SecretOwner::Environment,
                &env.id
            )
            .await
            .expect("sealed")
            .is_empty(),
            "environment delete reaps sealed overrides"
        );
        harness.finish().await;
    }

    async fn outcomes(pool: &sqlx::SqlitePool, action: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT outcome, IFNULL(project_id, '') FROM audit_log WHERE action = ? ORDER BY rowid",
        )
        .bind(action)
        .fetch_all(pool)
        .await
        .expect("audit rows")
    }

    #[tokio::test]
    async fn an_embargo_refuses_edge_state_and_desired_state_bypasses() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("embargo-state").await;
        crate::db::set_project_state(pool, &app.id, "held", "test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, 'transfer_destination', 'gen-1', 'import-1', 'quarantine', 't', 't')",
        )
        .bind(&app.id)
        .execute(pool)
        .await
        .unwrap();
        let before = crate::db::get_app(pool, &app.id).await.unwrap().unwrap();

        let instance = grant_access(pool, &[Scope::InstanceState], Resource::Instance).await;
        let err = put_state_v2(
            &harness.state,
            &instance,
            &app.id,
            PutStateBody {
                state: "active".into(),
            },
        )
        .await
        .expect_err("an embargoed project must not accept an edge-state flip");
        assert!(matches!(
            err,
            ApiError::ConflictCode { ref code, .. } if code == "project_write_embargoed"
        ));
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "held",
            "the refused state write left the held state in place"
        );

        let deployer = grant_access(
            pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let err = patch_settings(
            &harness.state,
            &deployer,
            &app.id,
            PatchSettingsBody {
                desired_state: Some("running".into()),
                ..Default::default()
            },
        )
        .await
        .expect_err("an embargoed project must not move its desired state");
        assert!(matches!(
            err,
            ApiError::ConflictCode { ref code, .. } if code == "project_write_embargoed"
        ));
        assert_eq!(
            crate::db::get_app(pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired_state,
            before.desired_state,
            "the refused patch left the desired state in place"
        );
    }

    #[tokio::test]
    async fn quotas_and_ingress_need_instance_admin() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("quota").await;
        let other = harness.seed_app("quota-other").await;
        // A deploy grant (no admin scope) is refused on every quota and
        // ingress mutation, and each refusal leaves a denied row.
        let deployer = grant_access(
            pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        assert!(matches!(
            put_limits_v2(&harness.state, &deployer, &app.id, PutLimitsBody::default()).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            add_domain_v2(&harness.state, &deployer, &app.id, "ops.example.com").await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            verify_domain_v2(&harness.state, &deployer, &app.id, "ops.example.com").await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            remove_domain_v2(&harness.state, &deployer, &app.id, "ops.example.com").await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(
            outcomes(pool, "limits.update")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "denied"),
            "denied quota write audits"
        );
        assert!(
            outcomes(pool, "domain.add")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "denied"),
            "denied ingress write audits"
        );
        // The desired-state flip is not a quota: deploy scope still flips it.
        let patched = patch_settings(
            &harness.state,
            &deployer,
            &app.id,
            PatchSettingsBody {
                desired_state: Some("stopped".into()),
                ..Default::default()
            },
        )
        .await
        .expect("deploy flips desired state");
        assert_eq!(patched.project.desired_state, "stopped");
        // But the same deploy grant may not smuggle limit overrides through
        // the settings patch.
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    client_rpm: Some(Some(10)),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        // A project grant carrying instance:admin manages nothing — not even
        // its own project. Such rows are unmintable, so the `Access` is
        // hand-built: the policy refuses the pairing however it arose.
        let scoped_admin = Access {
            grant_id: "scoped-admin".to_string(),
            principal_id: "scoped-admin".to_string(),
            scopes: vec![Scope::InstanceAdmin],
            resource: Resource::Project {
                project_id: app.id.clone(),
            },
            expires_at: None,
        };
        assert!(matches!(
            put_limits_v2(
                &harness.state,
                &scoped_admin,
                &app.id,
                PutLimitsBody {
                    client_rpm: Some(100),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            put_limits_v2(
                &harness.state,
                &scoped_admin,
                &other.id,
                PutLimitsBody::default()
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        // An instance grant manages every project.
        let admin = grant_access(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        let limits = put_limits_v2(
            &harness.state,
            &admin,
            &other.id,
            PutLimitsBody {
                client_rpm: Some(50),
                ..Default::default()
            },
        )
        .await
        .expect("instance admin sets limits");
        assert_eq!(limits.client_rpm, Some(50));
        let domains = add_domain_v2(&harness.state, &admin, &other.id, "ops.example.com")
            .await
            .expect("instance admin claims hostnames");
        assert!(
            domains
                .iter()
                .any(|domain| domain.hostname == "ops.example.com"
                    && domain.status == "verified"
                    && domain.verification_token.is_none()),
            "single-tenancy claims are born verified with no token"
        );
        harness.finish().await;
    }
    /// The browser-telemetry switch defaults ON (no row), persists an
    /// explicit opt-out across reads, re-enables, and rides the
    /// `instance:limits` scope bucket with its own audit action — a
    /// deploy-only grant cannot flip it.
    #[tokio::test]
    async fn browser_telemetry_setting_defaults_on_persists_and_needs_instance_limits() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = harness.state.pool.clone();
        let app = harness.seed_app("btelemetry").await;
        let admin = grant_access(
            &pool,
            &[Scope::InstanceAdmin, Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let settings = get_settings(&harness.state, &admin, &app.id)
            .await
            .expect("settings read");
        assert!(settings.browser_telemetry, "absent row means ON");
        let patched = patch_settings(
            &harness.state,
            &admin,
            &app.id,
            PatchSettingsBody {
                browser_telemetry: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("opt out");
        assert!(!patched.browser_telemetry);
        assert!(!crate::db::get_browser_telemetry(&pool, &app.id)
            .await
            .unwrap());
        let patched = patch_settings(
            &harness.state,
            &admin,
            &app.id,
            PatchSettingsBody {
                desired_state: Some("running".into()),
                ..Default::default()
            },
        )
        .await
        .expect("unrelated patch");
        assert!(!patched.browser_telemetry, "absent leaves the switch");
        let patched = patch_settings(
            &harness.state,
            &admin,
            &app.id,
            PatchSettingsBody {
                browser_telemetry: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("re-enable");
        assert!(patched.browser_telemetry);
        assert!(crate::db::get_browser_telemetry(&pool, &app.id)
            .await
            .unwrap());
        assert!(
            outcomes(&pool, "settings.browser_telemetry")
                .await
                .iter()
                .filter(|(outcome, _)| outcome == "ok")
                .count()
                >= 2,
            "each flip audits ok"
        );
        let deployer = grant_access(
            &pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    browser_telemetry: Some(false),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(
            outcomes(&pool, "settings.update")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "denied"),
            "the refused flip audits denied"
        );
        assert!(crate::db::get_browser_telemetry(&pool, &app.id)
            .await
            .unwrap());
        harness.finish().await;
    }
    /// Field-scoped settings gates: `instance:limits` alone reaches
    /// telemetry/limits patches, `project:deploy` alone reaches only
    /// the desired-state flip, a mixed patch needs both scopes and a
    /// denied check writes nothing, and an empty patch keeps the
    /// `project:deploy` gate.
    #[tokio::test]
    async fn settings_patch_gates_are_field_scoped() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("fieldgate").await;
        let service = grant_access(pool, &[Scope::InstanceLimits], Resource::Instance).await;
        let deployer = grant_access(
            pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let before = crate::db::get_app(pool, &app.id).await.unwrap().unwrap();
        // Telemetry-only and limits-only patches ride `instance:limits`
        // alone: a service bearer without `project:deploy` reaches them.
        let patched = patch_settings(
            &harness.state,
            &service,
            &app.id,
            PatchSettingsBody {
                browser_telemetry: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("service telemetry-only patch");
        assert!(!patched.browser_telemetry);
        assert!(!crate::db::get_browser_telemetry(pool, &app.id)
            .await
            .unwrap());
        let patched = patch_settings(
            &harness.state,
            &service,
            &app.id,
            PatchSettingsBody {
                client_rpm: Some(Some(33)),
                ..Default::default()
            },
        )
        .await
        .expect("service limits-only patch");
        assert_eq!(patched.limits.client_rpm, Some(33));
        // The project grant is refused before any write on the same
        // fields, and the refusal audits denied as `settings.update`.
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    browser_telemetry: Some(true),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(!crate::db::get_browser_telemetry(pool, &app.id)
            .await
            .unwrap());
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    client_rpm: Some(Some(99)),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert_eq!(
            service::limits::get(&harness.state, &app.id)
                .await
                .unwrap()
                .client_rpm,
            Some(33)
        );
        assert!(
            outcomes(pool, "settings.update")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "denied"),
            "refused field patches audit denied"
        );
        // A mixed patch missing either scope writes nothing: the deploy
        // grant fails the `instance:limits` check after passing the
        // desired-state check, and the service grant fails the deploy
        // check first. Neither flips desired state or telemetry.
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    desired_state: Some("stopped".into()),
                    browser_telemetry: Some(true),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            patch_settings(
                &harness.state,
                &service,
                &app.id,
                PatchSettingsBody {
                    desired_state: Some("stopped".into()),
                    client_rpm: Some(Some(99)),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        let after = crate::db::get_app(pool, &app.id).await.unwrap().unwrap();
        assert_eq!(after.desired_state, before.desired_state);
        assert!(!crate::db::get_browser_telemetry(pool, &app.id)
            .await
            .unwrap());
        assert_eq!(
            service::limits::get(&harness.state, &app.id)
                .await
                .unwrap()
                .client_rpm,
            Some(33)
        );
        // Desired-state-only is unchanged for the deploy grant.
        let patched = patch_settings(
            &harness.state,
            &deployer,
            &app.id,
            PatchSettingsBody {
                desired_state: Some("stopped".into()),
                ..Default::default()
            },
        )
        .await
        .expect("deploy desired-state-only patch");
        assert_eq!(patched.project.desired_state, "stopped");
        assert!(!patched.browser_telemetry, "absent leaves the switch");
        // An empty patch keeps the `project:deploy` gate: the service
        // bearer is refused, the deploy grant reads back unchanged.
        assert!(matches!(
            patch_settings(
                &harness.state,
                &service,
                &app.id,
                PatchSettingsBody::default()
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        let patched = patch_settings(
            &harness.state,
            &deployer,
            &app.id,
            PatchSettingsBody::default(),
        )
        .await
        .expect("deploy empty patch");
        assert_eq!(patched.project.desired_state, "stopped");
        // Holding both scopes, the mixed patch applies in full.
        let both = grant_access(
            pool,
            &[Scope::InstanceLimits, Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let patched = patch_settings(
            &harness.state,
            &both,
            &app.id,
            PatchSettingsBody {
                desired_state: Some("running".into()),
                browser_telemetry: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("both-scopes mixed patch");
        assert_eq!(patched.project.desired_state, "running");
        assert!(patched.browser_telemetry);
        harness.finish().await;
    }

    /// `?source=browser` narrows the error list (and its counts) to
    /// browser-ingested issues; unset means every source.
    #[tokio::test]
    async fn error_list_source_filter_is_additive() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = harness.state.pool.clone();
        let app = harness.seed_app("errsource").await;
        for (fp, source) in [("fp-browser", "browser"), ("fp-server", "uncaught")] {
            crate::db::upsert_error_issue(
                &pool, &app.id, "", fp, "Error", "boom", "", "", source, 1, 100, 100, None,
            )
            .await
            .expect("seed issue");
        }
        let reader = grant_access(
            &pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let all = error_list(&harness.state, &reader, &app.id, None, None, None)
            .await
            .expect("list all");
        assert_eq!(all.list.issues.len(), 2);
        assert_eq!(all.list.counts.open, 2);
        let browser = error_list(
            &harness.state,
            &reader,
            &app.id,
            None,
            None,
            Some("browser"),
        )
        .await
        .expect("list browser");
        assert_eq!(browser.list.issues.len(), 1);
        assert_eq!(browser.list.issues[0].issue.fingerprint, "fp-browser");
        assert_eq!(browser.list.counts.open, 1, "counts follow the filter");
        assert_eq!(browser.total_counts.unwrap().open, 2);
        crate::db::set_error_status(
            &pool,
            &app.id,
            "",
            &["fp-server"],
            crate::models::IssueStatus::Resolved,
            120,
        )
        .await
        .unwrap();
        for (fp, source) in [("fp-logged", "logged"), ("fp-sdk", "sdk")] {
            crate::db::upsert_error_issue(
                &pool, &app.id, "", fp, "Error", "boom", "", "", source, 1, 100, 100, None,
            )
            .await
            .unwrap();
        }
        let server = error_list(
            &harness.state,
            &reader,
            &app.id,
            Some("all"),
            None,
            Some("server"),
        )
        .await
        .unwrap();
        let fps: Vec<_> = server
            .list
            .issues
            .iter()
            .map(|view| view.issue.fingerprint.as_str())
            .collect();
        assert_eq!(fps, ["fp-logged", "fp-sdk", "fp-server"]);
        assert_eq!(server.list.counts.open, 2);
        assert_eq!(server.list.counts.resolved, 1);
        assert_eq!(server.total_counts.unwrap().open, 3);
        let default = error_list(&harness.state, &reader, &app.id, None, None, None)
            .await
            .unwrap();
        assert!(default
            .list
            .issues
            .iter()
            .all(|view| view.issue.fingerprint != "fp-server"));
        assert_eq!(default.list.issues.len(), 3);
        harness.finish().await;
    }

    #[tokio::test]
    async fn pending_tokens_reach_only_domain_managers() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("dnstoken").await;
        seed_pending_claim(pool, &app.id, "pending.example.com", "tok-pending-1").await;
        let reader = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        // Readers see the pending claim but never its token.
        let listed = list_domains_v2(&harness.state, &reader, &app.id)
            .await
            .expect("reader lists claims");
        let row = listed
            .iter()
            .find(|domain| domain.hostname == "pending.example.com")
            .expect("pending claim");
        assert_eq!(row.status, "pending");
        assert_eq!(row.verification_token, None);
        // Grants that can manage domains see the token they must publish.
        let listed = list_domains_v2(&harness.state, &admin, &app.id)
            .await
            .expect("admin lists claims");
        let row = listed
            .iter()
            .find(|domain| domain.hostname == "pending.example.com")
            .expect("pending claim");
        assert_eq!(row.verification_token.as_deref(), Some("tok-pending-1"));
        harness.finish().await;
    }

    #[tokio::test]
    async fn instance_domains_scope_lists_claims_and_sees_tokens() {
        use crate::authority::Resource;
        let mut harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("domainread").await;
        seed_pending_claim(pool, &app.id, "read.example.com", "tok-read-1").await;
        let domains = grant_access(pool, &[Scope::InstanceDomains], Resource::Instance).await;
        let limits = grant_access(pool, &[Scope::InstanceLimits], Resource::Instance).await;
        let reader = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // The domains manager lists with its own scope (no project:read)
        // and sees the token plus the exact TXT name verify looks up. No
        // fallback host is configured, so no CNAME target is invented.
        let listed = list_domains_v2(&harness.state, &domains, &app.id)
            .await
            .expect("instance:domains lists claims");
        let row = listed
            .iter()
            .find(|domain| domain.hostname == "read.example.com")
            .expect("pending claim");
        assert_eq!(row.verification_token.as_deref(), Some("tok-read-1"));
        assert_eq!(row.challenge_name, "_noite-challenge.read.example.com");
        assert_eq!(row.cname_target, None);
        // A project reader still lists, sees the challenge name, never
        // the token.
        let listed = list_domains_v2(&harness.state, &reader, &app.id)
            .await
            .expect("project:read lists claims");
        let row = listed
            .iter()
            .find(|domain| domain.hostname == "read.example.com")
            .expect("pending claim");
        assert_eq!(row.verification_token, None);
        assert_eq!(row.challenge_name, "_noite-challenge.read.example.com");
        // Neither scope: 403.
        assert!(matches!(
            list_domains_v2(&harness.state, &limits, &app.id).await,
            Err(ApiError::Forbidden(_))
        ));
        // A project grant smuggling `instance:domains` (unmintable hand-built
        // Access) still lists nothing.
        let smuggled = Access {
            grant_id: "smuggled".to_string(),
            principal_id: "smuggled".to_string(),
            scopes: vec![Scope::InstanceDomains],
            resource: Resource::Project {
                project_id: app.id.clone(),
            },
            expires_at: None,
        };
        assert!(matches!(
            list_domains_v2(&harness.state, &smuggled, &app.id).await,
            Err(ApiError::Forbidden(_))
        ));
        // With a fallback host configured, every row carries it as the
        // CNAME target.
        let mut cfg = crate::config::config_for_tests();
        cfg.cf_fallback_host = Some("fallback.example.com".to_string());
        harness.state.config = std::sync::Arc::new(cfg);
        let listed = list_domains_v2(&harness.state, &domains, &app.id)
            .await
            .expect("instance:domains lists claims");
        let row = listed
            .iter()
            .find(|domain| domain.hostname == "read.example.com")
            .expect("pending claim");
        assert_eq!(row.cname_target.as_deref(), Some("fallback.example.com"));
        harness.finish().await;
    }

    #[tokio::test]
    async fn verify_hint_survives_the_edge_as_typed_json() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("dnshint").await;
        seed_pending_claim(pool, &app.id, "hint.example.com", "tok-hint-1").await;
        let (bearer, _) = grant_token(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        // The fake resolver holds no TXT records, so verification fails —
        // but the hint must arrive as JSON, not the edge's generic code.
        let request = Request::post(format!("/api/v1/projects/{}/domains/verify", app.id))
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"hostname": "hint.example.com"}).to_string(),
            ))
            .unwrap();
        let response = harness.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["code"], "invalid_request");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| message.contains("TXT record")),
            "verify hint names the TXT record to create: {value}"
        );
        // The failed verify left a failed row, not silence.
        assert!(
            outcomes(pool, "domain.verify")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "failed"),
            "failed verify audits"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn failed_mutations_audit_without_values() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("auditfail").await;
        let deployer = grant_access(
            pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // An invalid variable name fails validation and audits failed.
        assert!(matches!(
            set_env_var(
                &harness.state,
                &deployer,
                &app.id,
                None,
                "BAD NAME",
                "v",
                false
            )
            .await,
            Err(ApiError::BadRequest(_))
        ));
        assert!(
            outcomes(pool, "env.set")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "failed"),
            "failed env write audits"
        );
        // A bad desired state fails after the scope check and audits the
        // step as failed, with no success row beside it.
        assert!(matches!(
            patch_settings(
                &harness.state,
                &deployer,
                &app.id,
                PatchSettingsBody {
                    desired_state: Some("bogus".into()),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::BadRequest(_))
        ));
        let desired = outcomes(pool, "settings.desired_state").await;
        assert!(desired.iter().any(|(outcome, _)| outcome == "failed"));
        assert!(!desired.iter().any(|(outcome, _)| outcome == "ok"));
        harness.finish().await;
    }

    #[tokio::test]
    async fn patch_null_resets_limit_absent_leaves_it() {
        use crate::authority::Resource;
        use serde_json::json;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("nullpatch").await;
        let admin = grant_access(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        // Serde shape first: null resets, absent leaves, value sets.
        let absent: PatchSettingsBody = serde_json::from_value(json!({})).unwrap();
        assert!(absent.client_rpm.is_none());
        let nulled: PatchSettingsBody = serde_json::from_value(json!({"clientRpm": null})).unwrap();
        assert_eq!(nulled.client_rpm, Some(None));
        let valued: PatchSettingsBody = serde_json::from_value(json!({"clientRpm": 5})).unwrap();
        assert_eq!(valued.client_rpm, Some(Some(5)));
        // Behavior: an explicit null clears the override to the default.
        put_limits_v2(
            &harness.state,
            &admin,
            &app.id,
            PutLimitsBody {
                client_rpm: Some(100),
                ..Default::default()
            },
        )
        .await
        .expect("seed override");
        let cleared = patch_settings(&harness.state, &admin, &app.id, nulled)
            .await
            .expect("null resets");
        assert_eq!(cleared.limits.client_rpm, None);
        // And an absent field keeps whatever the override holds.
        put_limits_v2(
            &harness.state,
            &admin,
            &app.id,
            PutLimitsBody {
                client_rpm: Some(100),
                ..Default::default()
            },
        )
        .await
        .expect("seed override again");
        let kept = patch_settings(&harness.state, &admin, &app.id, absent)
            .await
            .expect("absent leaves");
        assert_eq!(kept.limits.client_rpm, Some(100));
        harness.finish().await;
    }

    #[test]
    fn scrub_hides_internal_chains() {
        let scrubbed = scrub(ApiError::internal(
            "bucket s3://secret --endpoint https://x boom",
        ));
        assert!(matches!(&scrubbed, ApiError::Internal(_)));
        assert_eq!(
            scrubbed.to_string(),
            "runner could not complete the request"
        );
        let passthrough = scrub(ApiError::bad("name must match [A-Za-z_][A-Za-z0-9]*"));
        assert_eq!(
            passthrough.to_string(),
            "name must match [A-Za-z_][A-Za-z0-9]*"
        );
    }

    #[tokio::test]
    async fn error_selection_is_atomic_and_scoped() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use serde_json::json;
        use tower::ServiceExt;
        let h = Harness::new().await;
        let pool = &h.state.pool;
        let app = h.seed_app("triage").await;
        let other = h.seed_app("neighbour").await;
        for (id, env, fp) in [
            (&app.id, "", "a"),
            (&app.id, "", "b"),
            (&other.id, "", "a"),
            (&app.id, "preview", "a"),
        ] {
            sqlx::query("INSERT INTO metrics.app_error_issue (app_id, environment_id, fingerprint, kind, message, first_seen_us, last_seen_us, regressed) VALUES (?, ?, ?, 'Error', 'example', 1, 2, 1)")
                .bind(id).bind(env).bind(fp).execute(pool).await.unwrap();
        }
        let project = Resource::Project {
            project_id: app.id.clone(),
        };
        let (reader, _) = grant_token(pool, &[Scope::ProjectRead], project.clone()).await;
        let (writer, _) = grant_token(pool, &[Scope::ProjectDeploy], project).await;
        let patch = |token: &str, id: &str, query: &str, fps: serde_json::Value| {
            let req = Request::patch(format!("/api/v1/projects/{id}/errors{query}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"status":"resolved","fingerprints":fps}).to_string(),
                ))
                .unwrap();
            h.router.clone().oneshot(req)
        };
        for (token, id) in [(&reader, &app.id), (&writer, &other.id)] {
            assert_eq!(
                patch(token, id, "", json!(["a"])).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            patch(&writer, &app.id, "?environmentId=missing", json!(["a"]))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        for bad in [
            json!([]),
            json!(["a", ""]),
            json!(["a", "x".repeat(65)]),
            json!(vec!["a"; 101]),
        ] {
            assert_eq!(
                patch(&writer, &app.id, "", bad).await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
        let changed = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM metrics.app_error_issue WHERE status != 'open'",
            )
            .fetch_one(pool)
        };
        assert_eq!(changed().await.unwrap(), 0);
        let mut ids = vec!["a"; 98];
        ids.extend(["b", "missing"]);
        let res = patch(&writer, &app.id, "", json!(ids)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            json!({"updated":2})
        );
        assert_eq!(changed().await.unwrap(), 2);
        let rows: (i64, i64) = sqlx::query_as("SELECT count(*), count(DISTINCT status_at_us) FROM metrics.app_error_issue WHERE app_id = ? AND environment_id = '' AND status = 'resolved' AND regressed = 0")
            .bind(&app.id).fetch_one(pool).await.unwrap();
        assert_eq!(rows, (2, 1));
        h.finish().await;
    }

    /// The settings route is field-scoped over HTTP: an
    /// `instance:limits` service bearer patches telemetry alone (200),
    /// a project deploy bearer is refused the same patch (403, no
    /// write), a mixed patch missing a scope writes nothing, and a
    /// desired-state-only patch still rides `project:deploy`.
    #[tokio::test]
    async fn settings_patch_router_is_field_scoped() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("routergate").await;
        let (service_bearer, _) =
            grant_token(pool, &[Scope::InstanceLimits], Resource::Instance).await;
        let (deployer_bearer, _) = grant_token(
            pool,
            &[Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let patch = |bearer: &str, body: serde_json::Value| {
            Request::patch(format!("/api/v1/projects/{}/settings", app.id))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let before = crate::db::get_app(pool, &app.id).await.unwrap().unwrap();
        // Service telemetry-only: 200, switch persisted off.
        let response = harness
            .router
            .clone()
            .oneshot(patch(
                &service_bearer,
                serde_json::json!({"browserTelemetry": false}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["browserTelemetry"], false);
        assert!(!crate::db::get_browser_telemetry(pool, &app.id)
            .await
            .unwrap());
        // Project grant telemetry-only: 403 before the write, switch
        // stays off and a denied `settings.update` row is left.
        let response = harness
            .router
            .clone()
            .oneshot(patch(
                &deployer_bearer,
                serde_json::json!({"browserTelemetry": true}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!crate::db::get_browser_telemetry(pool, &app.id)
            .await
            .unwrap());
        assert!(
            outcomes(pool, "settings.update")
                .await
                .iter()
                .any(|(outcome, _)| outcome == "denied"),
            "refused router patch audits denied"
        );
        // Mixed patch from the service bearer (no `project:deploy`):
        // 403 and nothing written — desired state and limits unchanged.
        let response = harness
            .router
            .clone()
            .oneshot(patch(
                &service_bearer,
                serde_json::json!({"desiredState": "stopped", "clientRpm": 9}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let after = crate::db::get_app(pool, &app.id).await.unwrap().unwrap();
        assert_eq!(after.desired_state, before.desired_state);
        assert_eq!(
            service::limits::get(&harness.state, &app.id)
                .await
                .unwrap()
                .client_rpm,
            None
        );
        // Desired-state-only rides the deploy grant unchanged: 200.
        let response = harness
            .router
            .clone()
            .oneshot(patch(
                &deployer_bearer,
                serde_json::json!({"desiredState": "stopped"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["project"]["desiredState"], "stopped");
        assert_eq!(value["browserTelemetry"], false);
        harness.finish().await;
    }

    #[tokio::test]
    async fn project_state_round_trips_through_the_router() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("edgestate").await;
        let (reader_bearer, _) = grant_token(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let (admin_bearer, _) =
            grant_token(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        let put = |bearer: &str, state: &str| {
            Request::put(format!("/api/v1/projects/{}/state", app.id))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::json!({"state": state}).to_string()))
                .unwrap()
        };
        // A project reader cannot set state: fail-before proof that the
        // route is gated (403, and the row stays absent).
        let response = harness
            .router
            .clone()
            .oneshot(put(&reader_bearer, "held"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "active"
        );
        // An unknown state is refused before any write (400, no row).
        let response = harness
            .router
            .clone()
            .oneshot(put(&admin_bearer, "quarantined"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "active"
        );
        // An instance admin holds the project; the readback names it.
        let response = harness
            .router
            .clone()
            .oneshot(put(&admin_bearer, "held"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["state"], "held");
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "held"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn instance_state_scope_gates_the_state_route() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("statewide").await;
        let (state_bearer, state_access) =
            grant_token(pool, &[Scope::InstanceState], Resource::Instance).await;
        let (project_bearer, _) = grant_token(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let (limits_bearer, _) =
            grant_token(pool, &[Scope::InstanceLimits], Resource::Instance).await;
        let put = |bearer: &str, state: &str| {
            Request::put(format!("/api/v1/projects/{}/state", app.id))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::json!({"state": state}).to_string()))
                .unwrap()
        };
        // A service grant holding `instance:state` sets state (200).
        let response = harness
            .router
            .clone()
            .oneshot(put(&state_bearer, "held"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "held"
        );
        // A project grant is refused even on its own project (403, and the
        // row keeps the previous state).
        let response = harness
            .router
            .clone()
            .oneshot(put(&project_bearer, "active"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        // An instance grant without the scope is refused too: narrow
        // scopes never imply each other.
        let response = harness
            .router
            .clone()
            .oneshot(put(&limits_bearer, "active"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            crate::db::get_project_state(pool, &app.id).await.unwrap(),
            "held"
        );
        // The direct gate agrees with the router: the state access holds
        // on its own project id, the foreign narrow grant does not.
        assert!(state_access.allows(Scope::InstanceState, Some(&app.id), None));
        harness.finish().await;
    }

    #[tokio::test]
    async fn narrow_instance_scopes_gate_limits_and_domains() {
        use crate::authority::Resource;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("narrowgate").await;
        let limits = grant_access(pool, &[Scope::InstanceLimits], Resource::Instance).await;
        let domains = grant_access(pool, &[Scope::InstanceDomains], Resource::Instance).await;
        let admin = grant_access(pool, &[Scope::InstanceAdmin], Resource::Instance).await;
        // `instance:limits` replaces limits but claims no hostname.
        put_limits_v2(
            &harness.state,
            &limits,
            &app.id,
            PutLimitsBody {
                client_rpm: Some(42),
                ..Default::default()
            },
        )
        .await
        .expect("instance:limits sets limits");
        assert!(matches!(
            add_domain_v2(&harness.state, &limits, &app.id, "narrow.example.com").await,
            Err(ApiError::Forbidden(_))
        ));
        // `instance:domains` claims hostnames (pending on a bare install)
        // but sets no limit.
        let claimed = add_domain_v2(&harness.state, &domains, &app.id, "narrow.example.com")
            .await
            .expect("instance:domains claims hostnames");
        assert!(
            claimed
                .iter()
                .any(|domain| domain.hostname == "narrow.example.com"),
            "claim lists"
        );
        assert!(matches!(
            put_limits_v2(
                &harness.state,
                &domains,
                &app.id,
                PutLimitsBody {
                    client_rpm: Some(7),
                    ..Default::default()
                },
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        // `instance:admin` still implies both (the allows wildcard).
        put_limits_v2(
            &harness.state,
            &admin,
            &app.id,
            PutLimitsBody {
                client_rpm: Some(7),
                ..Default::default()
            },
        )
        .await
        .expect("instance:admin still sets limits");
        seed_pending_claim(pool, &app.id, "pending-narrow.example.com", "tok-narrow-1").await;
        let listed = list_domains_v2(&harness.state, &admin, &app.id)
            .await
            .expect("instance:admin still lists");
        let pending = listed
            .iter()
            .find(|domain| domain.hostname == "pending-narrow.example.com")
            .expect("pending claim lists");
        assert_eq!(
            pending.verification_token.as_deref(),
            Some("tok-narrow-1"),
            "admin still sees the pending token"
        );
        // A grant without domain scope lists the claim but never its
        // token: a project reader sees rows, not the secret to publish.
        let reader = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let listed = list_domains_v2(&harness.state, &reader, &app.id)
            .await
            .expect("reader lists claims");
        let pending = listed
            .iter()
            .find(|domain| domain.hostname == "pending-narrow.example.com")
            .expect("pending claim lists");
        assert_eq!(
            pending.verification_token, None,
            "no domain scope means no token"
        );
        // A project grant smuggling an instance scope manages nothing:
        // such rows are unmintable, so the `Access` is hand-built.
        let smuggled = Access {
            grant_id: "smuggled".to_string(),
            principal_id: "smuggled".to_string(),
            scopes: vec![Scope::InstanceLimits, Scope::InstanceDomains],
            resource: Resource::Project {
                project_id: app.id.clone(),
            },
            expires_at: None,
        };
        assert!(matches!(
            put_limits_v2(&harness.state, &smuggled, &app.id, PutLimitsBody::default()).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            add_domain_v2(&harness.state, &smuggled, &app.id, "smuggled.example.com").await,
            Err(ApiError::Forbidden(_))
        ));
        harness.finish().await;
    }

    /// Port of Outer hostile test 12 (error bodies never echo secrets):
    /// the three Internal producers — Cloudflare API refusal text
    /// (purge/mint), an R2 temp-credential mint failure, and a deploy
    /// failure carrying build output — all render as the generic 500
    /// word, never the chain. The canaries stand in for a CF token, an
    /// R2 parent key id, a minted secret, and a deploy-time value.
    #[tokio::test]
    async fn hostile_error_bodies_never_echo_secrets() {
        use axum::response::IntoResponse;
        const CF_TOKEN: &str = "hostile-cf-token-12-abcd";
        const R2_PARENT: &str = "hostile-r2-parent-12";
        const R2_SECRET: &str = "hostile-r2-secret-12";
        const DEPLOY_VALUE: &str = "hostile-deploy-value-12";
        const CANARIES: [&str; 4] = [CF_TOKEN, R2_PARENT, R2_SECRET, DEPLOY_VALUE];
        let cases = [
            ApiError::internal(format!(
                "Cloudflare temp-access-credentials failed (HTTP 400): [1003] \
                 invalid prefix; token {CF_TOKEN} parent {R2_PARENT}"
            )),
            ApiError::from_anyhow(anyhow::anyhow!(
                "mint scoped bucket key for fleets/shop/: reading Cloudflare \
                 temp-access-credentials response: {R2_SECRET} parent {R2_PARENT}"
            )),
            ApiError::internal(format!(
                "deploy step bundle failed: build stderr leaked {DEPLOY_VALUE}"
            )),
        ];
        for error in cases {
            let response = error.into_response();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            );
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body reads");
            let text = String::from_utf8_lossy(&body);
            assert_eq!(
                text, "runner could not complete the request",
                "500 bodies are the generic word: {text}"
            );
            for canary in CANARIES {
                assert!(!text.contains(canary), "500 body echoes a secret: {text}");
            }
        }
    }

    #[tokio::test]
    async fn look_token_mint_round_trips_through_the_router() {
        use crate::authority::Resource;
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("lookmint").await;
        let other = harness.seed_app("lookother").await;
        let (reader_bearer, _) = grant_token(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let mint = |project: &str, bearer: &str, body: serde_json::Value| {
            Request::post(format!("/api/v1/projects/{project}/look-tokens"))
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        // A grant scoped to another project is refused before any mint
        // (403, no row): cross-project mints never happen.
        let response = harness
            .router
            .clone()
            .oneshot(mint(&other.id, &reader_bearer, serde_json::json!({})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        // A TTL past 60 s is refused before any write (400, no row).
        let response = harness
            .router
            .clone()
            .oneshot(mint(
                &app.id,
                &reader_bearer,
                serde_json::json!({"ttlSecs": 61}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // The mint returns the raw token once; the table stores its hash.
        let response = harness
            .router
            .clone()
            .oneshot(mint(
                &app.id,
                &reader_bearer,
                serde_json::json!({"ttlSecs": 30}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let raw = value["token"].as_str().expect("mint carries the token");
        assert!(!raw.is_empty());
        assert_eq!(value["projectId"], app.id);
        let rows = crate::db::list_active_look_tokens(pool, &app.id, "2000-01-01T00:00:00Z")
            .await
            .expect("minted row");
        assert_eq!(rows.len(), 1, "exactly one live mint");
        assert_eq!(rows[0].0, service::look_tokens::hex_hash(raw));
        assert!(
            !rows[0].0.contains(raw),
            "the stored hash never embeds the raw bearer"
        );
        harness.finish().await;
    }
}
