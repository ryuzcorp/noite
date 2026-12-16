//! Typed v2 project observation routes (Farol SPEC-V2 §4.3 dashboard parity).
//!
//! - Analytics (`GET .../analytics`, `PUT .../analytics/settings`) reuse the
//!   Void-layer visit-analytics report (same bounded queries, host scope,
//!   cache and telemetry switch); the dashboard shape is a thin projection of
//!   that report. Reads need `project:read`, the recording toggle
//!   `project:deploy`.
//! - Requests (`GET .../requests`) reuse the Void-layer access-log parser and
//!   host attribution, reshaped into the dashboard's typed feed with range,
//!   status, path, limit and cursor filters. Needs `project:read`.
//! - Triggers (`GET .../triggers`) read the serving deployment's manifest
//!   (cron schedules and queue producers/consumers). The runner keeps no
//!   scheduler/queue state, so last-run/next-run/backlog fields are omitted
//!   rather than fabricated. Needs `project:read`.
//!
//! Scope is verified against the canonical project id before existence
//! lookup, so a project grant that cannot read an address reads 403 whether
//! or not the project exists; ids and slugs both resolve.

use axum::{
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::db;
use crate::models::App;
use crate::service;
use crate::AppState;

use super::void_platform::{analytics, requests as void_requests};

/// Normalize the dashboard `traffic` parameter onto the Void vocabulary.
fn traffic_param(raw: Option<&str>) -> Result<&'static str, ApiError> {
    match raw
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("human")
    {
        "all" => Ok("all"),
        "human" => Ok("human"),
        "bot" | "bots" => Ok("bot"),
        _ => Err(ApiError::bad("traffic must be all, human or bot")),
    }
}

/// One dashboard analytics report.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsReport {
    pub range: String,
    pub totals: AnalyticsTotals,
    pub series: Vec<AnalyticsPoint>,
    pub top: AnalyticsTop,
    /// Whether the project's browser telemetry switch is on.
    pub recording: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsTotals {
    pub views: i64,
    pub humans: i64,
    pub bots: i64,
}

/// One time bucket of the report series (`ts` is an ISO-8601 UTC bucket
/// start).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsPoint {
    pub ts: String,
    pub humans: i64,
    pub bots: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsTop {
    pub pages: Vec<AnalyticsTopItem>,
    pub referrers: Vec<AnalyticsTopItem>,
    pub countries: Vec<AnalyticsTopItem>,
    pub devices: Vec<AnalyticsTopItem>,
    pub browsers: Vec<AnalyticsTopItem>,
}

/// One top-list row: the dimension value and its view count.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsTopItem {
    pub value: String,
    pub views: i64,
}

#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsParams {
    /// `24h`, `7d` (default), `30d` or `90d`.
    #[serde(default)]
    pub range: Option<String>,
    /// `all`, `human` (default) or `bot`.
    #[serde(default)]
    pub traffic: Option<String>,
    /// One of the project's hosts (public host or verified custom domain).
    #[serde(default)]
    pub host: Option<String>,
}

/// `PUT .../analytics/settings` body.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsSettingsBody {
    pub recording: bool,
}

/// `PUT .../analytics/settings` answer.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsSettings {
    pub recording: bool,
}

/// One request feed entry.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestItem {
    /// ISO-8601 UTC instant with milliseconds.
    pub ts: String,
    pub method: String,
    pub host: String,
    pub path: String,
    pub status: i64,
    pub duration_ms: i64,
    /// `Cf-Ipcountry` when the peer was the loopback path or a trusted
    /// Cloudflare proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Cloudflare colo code from `Cf-Ray`, same trust rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colo: Option<String>,
    /// Serving deployment id when the runner can attribute the request to
    /// one; access logs carry no per-request deployment id, so absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    /// `worker`, `asset` or `edge`.
    pub kind: String,
}

/// One request feed page, newest first.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestsResponse {
    pub requests: Vec<RequestItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct RequestsParams {
    /// `1h` (default), `24h` or `7d`.
    #[serde(default)]
    pub range: Option<String>,
    /// Status class (`2xx`/`3xx`/`4xx`/`5xx`) or exact code.
    #[serde(default)]
    pub status: Option<String>,
    /// Exact query-less request path.
    #[serde(default)]
    pub path: Option<String>,
    /// Page size, clamped to 1–1000 (default 100).
    #[serde(default)]
    pub limit: Option<String>,
    /// Continuation cursor from `nextCursor`.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One cron trigger from the serving manifest. Scheduler state fields are
/// absent because the runner keeps none.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggerCron {
    /// Cron expression verbatim.
    pub expression: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
}

/// One queue binding declaration from the serving manifest.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggerQueue {
    pub name: String,
    /// Binding name when the manifest declares one (producers always do; a
    /// Wrangler consumer declaration may not).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    /// `producer` or `consumer`.
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backlog: Option<u64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggersResponse {
    pub crons: Vec<TriggerCron>,
    pub queues: Vec<TriggerQueue>,
}

/// Resolve the project by id or slug, gating on `scope` against the canonical
/// id first: an unauthorized caller reads 403 whether or not the address
/// exists, while an authorized caller gets 404 for an unknown project.
async fn resolve_project(
    state: &AppState,
    access: &Access,
    project: &str,
    scope: Scope,
) -> Result<App, ApiError> {
    if project.trim() != project || project.is_empty() {
        return Err(ApiError::bad("invalid project"));
    }
    let app = match db::get_app(&state.pool, project).await {
        Ok(Some(app)) => Some(app),
        Ok(None) => match db::get_app_by_slug(&state.pool, project).await {
            Ok(app) => app,
            Err(error) => {
                tracing::warn!(%error, "observe: project lookup failed");
                return Err(ApiError::internal("data store unavailable"));
            }
        },
        Err(error) => {
            tracing::warn!(%error, "observe: project lookup failed");
            return Err(ApiError::internal("data store unavailable"));
        }
    };
    let canonical = app.as_ref().map(|app| app.id.as_str()).unwrap_or(project);
    if !access.allows(scope, Some(canonical), None) {
        return Err(ApiError::forbidden("grant does not allow this project"));
    }
    app.ok_or_else(|| ApiError::not_found("project not found"))
}

fn analytics_report_body(report: &Value, traffic: &str) -> AnalyticsReport {
    let number = |value: &Value| value.as_i64().unwrap_or(0);
    let human_views = number(&report["totals"]["humanViews"]);
    let bot_views = number(&report["totals"]["botViews"]);
    let (views, humans, bots) = match traffic {
        "all" => (human_views + bot_views, human_views, bot_views),
        "bot" => (bot_views, 0, bot_views),
        _ => (human_views, human_views, 0),
    };
    let series = report["series"]
        .as_array()
        .map(|points| {
            points
                .iter()
                .map(|point| {
                    let total = number(&point["views"]);
                    let point_bots = number(&point["botViews"]);
                    let point_humans = (total - point_bots).max(0);
                    let (humans, bots) = match traffic {
                        "all" => (point_humans, point_bots),
                        "bot" => (0, point_bots),
                        _ => (point_humans, 0),
                    };
                    AnalyticsPoint {
                        ts: point["t"].as_str().unwrap_or("").to_string(),
                        humans,
                        bots,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let top = |key: &str, field: &str| -> Vec<AnalyticsTopItem> {
        report[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| AnalyticsTopItem {
                        value: item[field].as_str().unwrap_or("").to_string(),
                        views: number(&item["views"]),
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    AnalyticsReport {
        range: report["range"].as_str().unwrap_or("7d").to_string(),
        totals: AnalyticsTotals {
            views,
            humans,
            bots,
        },
        series,
        top: AnalyticsTop {
            pages: top("topPages", "path"),
            referrers: top("referrers", "host"),
            countries: top("countries", "code"),
            devices: top("devices", "device"),
            browsers: top("browsers", "browser"),
        },
        recording: report["enabled"].as_bool().unwrap_or(true),
    }
}

async fn audit_settings(state: &AppState, access: &Access, app_id: &str, outcome: &str) {
    if let Err(error) = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "analytics.settings".to_string(),
            project_id: Some(app_id.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(%error, "analytics settings audit write failed");
    }
}

/// Set the project's browser-telemetry recording switch.
pub async fn set_recording(
    state: &AppState,
    access: &Access,
    project: &str,
    recording: bool,
) -> Result<AnalyticsSettings, ApiError> {
    let app = resolve_project(state, access, project, Scope::ProjectDeploy).await?;
    match service::browser_telemetry::set(state, &app.id, recording, &access.principal_id).await {
        Ok(recording) => {
            audit_settings(state, access, &app.id, "ok").await;
            Ok(AnalyticsSettings { recording })
        }
        Err(error) => {
            audit_settings(state, access, &app.id, "failed").await;
            Err(error)
        }
    }
}

fn parse_requests_range(raw: Option<&str>) -> Result<i64, ApiError> {
    match raw.filter(|value| !value.trim().is_empty()).unwrap_or("1h") {
        "1h" => Ok(3_600_000),
        "24h" => Ok(86_400_000),
        "7d" => Ok(604_800_000),
        _ => Err(ApiError::bad("range must be 1h, 24h or 7d")),
    }
}

fn parse_requests_limit(raw: Option<&str>) -> Result<usize, ApiError> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(100);
    };
    if raw.len() > 4 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::bad("limit must be a whole number from 1 to 1000"));
    }
    let limit: usize = raw
        .parse()
        .map_err(|_| ApiError::bad("limit must be a whole number from 1 to 1000"))?;
    if (1..=1000).contains(&limit) {
        Ok(limit)
    } else {
        Err(ApiError::bad("limit must be a whole number from 1 to 1000"))
    }
}

fn parse_requests_cursor(raw: Option<&str>) -> Result<usize, ApiError> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(0);
    };
    let Some(offset) = raw.strip_prefix("v1:") else {
        return Err(ApiError::bad("invalid cursor"));
    };
    if offset.is_empty() || !offset.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::bad("invalid cursor"));
    }
    offset.parse().map_err(|_| ApiError::bad("invalid cursor"))
}

fn parse_path_filter(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(path) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    if !path.starts_with('/') || path.len() > 2048 {
        return Err(ApiError::bad(
            "path must start with / and be at most 2048 bytes",
        ));
    }
    if path.chars().any(|c| c.is_control()) {
        return Err(ApiError::bad("path contains control characters"));
    }
    Ok(Some(path.to_string()))
}

fn status_matches(status: i64, filter: &void_requests::StatusFilter) -> bool {
    let text = status.to_string();
    if let Some(exact) = &filter.exact {
        if exact != &text {
            return false;
        }
    }
    if let Some(class) = filter.class {
        if !text.starts_with(class) {
            return false;
        }
    }
    true
}

/// An asset-looking path: the common static prefixes or a hashed asset
/// extension at the leaf.
fn is_asset_path(path: &str) -> bool {
    if path.starts_with("/_astro/") || path.starts_with("/assets/") || path.starts_with("/static/")
    {
        return true;
    }
    let leaf = path.rsplit('/').next().unwrap_or("");
    let Some((_, extension)) = leaf.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "js" | "mjs"
            | "css"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "svg"
            | "ico"
            | "webp"
            | "avif"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "map"
            | "wasm"
    )
}

fn request_kind(record: &void_requests::AccessRecord, minimal: bool) -> &'static str {
    if !record.served {
        return "edge";
    }
    // Minimal runtime logs hide paths; classifying an asset from the hidden
    // path would leak it, so every served request reads as a worker.
    if minimal {
        return "worker";
    }
    let path = record.path.as_deref().unwrap_or("/");
    if is_asset_path(path) {
        "asset"
    } else {
        "worker"
    }
}

fn request_item(record: void_requests::AccessRecord, minimal: bool) -> RequestItem {
    let ts = DateTime::from_timestamp_millis(record.ts_ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default();
    let kind = request_kind(&record, minimal).to_string();
    RequestItem {
        ts,
        method: record.method,
        host: record.host,
        path: if minimal {
            String::new()
        } else {
            record.path.unwrap_or_default()
        },
        status: record.status,
        duration_ms: record.duration_ms.unwrap_or(0),
        country: record.country,
        colo: record.colo,
        deployment_id: None,
        kind,
    }
}

/// Fetch the serving deployment's manifest as JSON: the Void manifest recorded
/// for the production serving deployment when present, else the recorded or
/// source Wrangler config (which both git-built and Void deployments write).
async fn serving_manifest(state: &AppState, app: &App) -> Option<Value> {
    let void_manifest: Option<String> = sqlx::query_scalar(
        "SELECT manifest_json FROM void_deployment_meta WHERE deployment_id = ( \
            SELECT serving_deployment_id FROM deployment_target \
             WHERE app_id = ? AND source_ref = 'production' \
        ) LIMIT 1",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    if let Some(text) = void_manifest {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            if value.is_object() {
                return Some(value);
            }
        }
    }
    if let Some(text) = app.deployed_config.as_deref() {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            if value.is_object() {
                return Some(value);
            }
        }
    }
    crate::host::storage::deployed_wrangler(&state.config, app)
        .await
        .ok()
        .flatten()
        .filter(Value::is_object)
}

/// Parse cron triggers and queue producers/consumers out of a serving
/// manifest: Wrangler's `triggers.crons` / `queues.{producers,consumers}` or
/// Void's `schedules[].cron` / `queues[].{name,bindingName}`.
pub fn triggers_from_manifest(manifest: &Value) -> TriggersResponse {
    let mut crons = Vec::new();
    if let Some(entries) = manifest
        .get("triggers")
        .and_then(|triggers| triggers.get("crons"))
        .and_then(Value::as_array)
    {
        for entry in entries {
            if let Some(expression) = entry
                .as_str()
                .map(str::trim)
                .filter(|expression| !expression.is_empty())
            {
                crons.push(TriggerCron {
                    expression: expression.to_string(),
                    last_run_at: None,
                    last_status: None,
                    next_run_at: None,
                });
            }
        }
    } else if let Some(entries) = manifest.get("schedules").and_then(Value::as_array) {
        for entry in entries {
            let expression = entry
                .get("cron")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())
                .map(str::trim)
                .filter(|expression| !expression.is_empty());
            if let Some(expression) = expression {
                crons.push(TriggerCron {
                    expression: expression.to_string(),
                    last_run_at: None,
                    last_status: None,
                    next_run_at: None,
                });
            }
        }
    }
    let mut queues = Vec::new();
    match manifest.get("queues") {
        Some(Value::Array(entries)) => {
            // Void manifest: one declaration per queue with a producer binding.
            for entry in entries {
                let Some(name) = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };
                let binding = entry
                    .get("bindingName")
                    .or_else(|| entry.get("binding"))
                    .and_then(Value::as_str)
                    .filter(|binding| !binding.is_empty())
                    .map(str::to_string);
                queues.push(TriggerQueue {
                    name: name.to_string(),
                    binding: binding.clone(),
                    role: "producer".to_string(),
                    backlog: None,
                });
                queues.push(TriggerQueue {
                    name: name.to_string(),
                    binding,
                    role: "consumer".to_string(),
                    backlog: None,
                });
            }
        }
        Some(Value::Object(sections)) => {
            if let Some(entries) = sections.get("producers").and_then(Value::as_array) {
                for entry in entries {
                    let Some(name) = entry
                        .get("queue")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    else {
                        continue;
                    };
                    let binding = entry
                        .get("binding")
                        .and_then(Value::as_str)
                        .filter(|binding| !binding.is_empty())
                        .map(str::to_string);
                    queues.push(TriggerQueue {
                        name: name.to_string(),
                        binding,
                        role: "producer".to_string(),
                        backlog: None,
                    });
                }
            }
            if let Some(entries) = sections.get("consumers").and_then(Value::as_array) {
                for entry in entries {
                    let name = entry
                        .as_str()
                        .or_else(|| entry.get("queue").and_then(Value::as_str))
                        .filter(|name| !name.is_empty());
                    let Some(name) = name else {
                        continue;
                    };
                    let binding = entry
                        .get("binding")
                        .and_then(Value::as_str)
                        .filter(|binding| !binding.is_empty())
                        .map(str::to_string);
                    queues.push(TriggerQueue {
                        name: name.to_string(),
                        binding,
                        role: "consumer".to_string(),
                        backlog: None,
                    });
                }
            }
        }
        _ => {}
    }
    TriggersResponse { crons, queues }
}

/// v2 route table for the observation endpoints.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/projects/{project_id}/analytics", get(analytics_handler))
        .farol_route(
            "/projects/{project_id}/analytics/settings",
            put(analytics_settings_handler),
        )
        .farol_route("/projects/{project_id}/requests", get(requests_handler))
        .farol_route("/projects/{project_id}/triggers", get(triggers_handler))
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        analytics_handler,
        analytics_settings_handler,
        requests_handler,
        triggers_handler
    ),
    components(schemas(
        AnalyticsReport,
        AnalyticsTotals,
        AnalyticsPoint,
        AnalyticsTop,
        AnalyticsTopItem,
        AnalyticsSettingsBody,
        AnalyticsSettings,
        RequestItem,
        RequestsResponse,
        TriggerCron,
        TriggerQueue,
        TriggersResponse
    ))
)]
pub(super) struct ObserveApi;

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/analytics",
    params(("project_id" = String, Path, description = "Project id or slug"), AnalyticsParams),
    responses((status = 200, description = "Project visit analytics report", body = AnalyticsReport), (status = 403, description = "Denied: missing project:read"), (status = 404, description = "Project not found")),
    security(("grant" = []))
)]
async fn analytics_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(params): Query<AnalyticsParams>,
) -> Response {
    let traffic = match traffic_param(params.traffic.as_deref()) {
        Ok(traffic) => traffic,
        Err(error) => return error.into_response(),
    };
    let query = analytics::AnalyticsQuery {
        range: params.range,
        traffic: Some(traffic.to_string()),
        host: params.host,
        path: None,
    };
    match analytics::report(&state, &access, &project_id, query).await {
        Ok(report) => Json(analytics_report_body(&report, traffic)).into_response(),
        Err(response) => response,
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/analytics/settings",
    params(("project_id" = String, Path, description = "Project id or slug")),
    request_body = AnalyticsSettingsBody,
    responses((status = 200, description = "Recording switch persisted", body = AnalyticsSettings), (status = 403, description = "Denied: missing project:deploy"), (status = 404, description = "Project not found")),
    security(("grant" = []))
)]
async fn analytics_settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    // Scope before body validation: an unauthorized caller reads 403 whether
    // or not the body parses.
    if let Err(error) = resolve_project(&state, &access, &project_id, Scope::ProjectDeploy).await {
        return error.into_response();
    }
    let body: AnalyticsSettingsBody = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(_) => {
            return ApiError::bad("a JSON body such as {\"recording\":true} is required")
                .into_response()
        }
    };
    match set_recording(&state, &access, &project_id, body.recording).await {
        Ok(settings) => Json(settings).into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/requests",
    params(("project_id" = String, Path, description = "Project id or slug"), RequestsParams),
    responses((status = 200, description = "Recent attributed edge requests, newest first", body = RequestsResponse), (status = 403, description = "Denied: missing project:read"), (status = 404, description = "Project not found")),
    security(("grant" = []))
)]
async fn requests_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(params): Query<RequestsParams>,
) -> Result<Json<RequestsResponse>, ApiError> {
    let app = resolve_project(&state, &access, &project_id, Scope::ProjectRead).await?;
    let range_ms = parse_requests_range(params.range.as_deref())?;
    let limit = parse_requests_limit(params.limit.as_deref())?;
    let offset = parse_requests_cursor(params.cursor.as_deref())?;
    let filter =
        void_requests::parse_status_filter(params.status.as_deref()).map_err(ApiError::bad)?;
    let minimal = void_requests::runtime_logs_minimal(&state.pool).await;
    if minimal
        && params
            .path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
    {
        return Err(ApiError::bad(
            "path filter is unavailable while runtime logs are minimal",
        ));
    }
    let path_filter = parse_path_filter(params.path.as_deref())?;
    let ownership = void_requests::owned_hosts(&state, &app).await;
    let bytes = void_requests::read_access_log(&state.config).await;
    let cutoff_ms = Utc::now().timestamp_millis() - range_ms;
    let mut items = Vec::new();
    if !bytes.is_empty() {
        for line in void_requests::tail_lines(&bytes) {
            let Some(record) =
                void_requests::parse_access_record_with_cfg(line, Some(&state.config))
            else {
                continue;
            };
            if !ownership.owns(&record.host) {
                continue;
            }
            if record.ts_ms < cutoff_ms {
                continue;
            }
            if !status_matches(record.status, &filter) {
                continue;
            }
            if let Some(wanted) = &path_filter {
                let path = record.path.as_deref().unwrap_or("/");
                if path != wanted {
                    continue;
                }
            }
            items.push(request_item(record, minimal));
        }
    }
    // The log is chronological; the dashboard reads newest first.
    items.reverse();
    let total = items.len();
    let page: Vec<RequestItem> = items.into_iter().skip(offset).take(limit).collect();
    let next_cursor = if offset + page.len() < total {
        Some(format!("v1:{}", offset + page.len()))
    } else {
        None
    };
    Ok(Json(RequestsResponse {
        requests: page,
        next_cursor,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/triggers",
    params(("project_id" = String, Path, description = "Project id or slug")),
    responses((status = 200, description = "Cron triggers and queue bindings from the serving manifest", body = TriggersResponse), (status = 403, description = "Denied: missing project:read"), (status = 404, description = "Project not found")),
    security(("grant" = []))
)]
async fn triggers_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<TriggersResponse>, ApiError> {
    let app = resolve_project(&state, &access, &project_id, Scope::ProjectRead).await?;
    let response = match serving_manifest(&state, &app).await {
        Some(manifest) => triggers_from_manifest(&manifest),
        None => TriggersResponse {
            crons: Vec::new(),
            queues: Vec::new(),
        },
    };
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::Resource;
    use crate::db::traffic::day_of_us;
    use crate::db::traffic_visit::{self, classify_visit, record_visit, VisitRequest};
    use crate::models::App;
    use axum::body::Body;
    use axum::http::{Request as AxumRequest, StatusCode};
    use serde_json::json;
    use tower::ServiceExt;

    const CHROME: &str =
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36";
    const SAFARI: &str =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Version/18.0 Safari/605.1.15";
    const GPTBOT: &str = "Mozilla/5.0 (compatible; GPTBot/1.2; +https://openai.com/gptbot)";

    async fn grant_bearer(pool: &sqlx::SqlitePool, scopes: &[Scope], resource: Resource) -> String {
        let principal = crate::models::new_id();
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
        bearer
    }

    fn project_resource(app: &App) -> Resource {
        Resource::Project {
            project_id: app.id.clone(),
        }
    }

    async fn send(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = AxumRequest::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                builder = builder.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn record(
        h: &Harness,
        app: &App,
        host: &str,
        path: &str,
        ua: &str,
        referrer: Option<&str>,
        country: Option<&str>,
    ) {
        let request = VisitRequest {
            method: "GET",
            path,
            host,
            status: 200,
            sec_fetch_dest: Some("document"),
            sec_fetch_mode: Some("navigate"),
            purpose: None,
            sec_purpose: None,
            x_moz: None,
            x_purpose: None,
            accept: Some("text/html"),
            referer: referrer,
            user_agent: Some(ua),
            content_type: Some("text/html; charset=utf-8"),
            country,
            sec_ch_ua_mobile: None,
            sec_ch_ua: None,
        };
        let view = classify_visit(&request).expect("view");
        let now_us = Utc::now().timestamp_micros();
        let secs = now_us / 1_000_000;
        let bucket = traffic_visit::hour_stamp(secs.div_euclid(3600) * 3600);
        let mut conn = h.state.pool.acquire().await.expect("conn");
        record_visit(&mut conn, &app.id, "", &bucket, day_of_us(now_us), &view)
            .await
            .expect("record visit");
    }

    async fn analytics_fixture() -> (Harness, App, String) {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let host = "shop.localhost";
        let token =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], project_resource(&app)).await;
        record(
            &h,
            &app,
            host,
            "/a",
            CHROME,
            Some("https://www.google.com/search?q=secret"),
            Some("US"),
        )
        .await;
        record(&h, &app, host, "/a", SAFARI, None, Some("DE")).await;
        record(&h, &app, host, "/b", CHROME, None, Some("US")).await;
        record(
            &h,
            &app,
            host,
            "/a",
            GPTBOT,
            Some("https://www.google.com/"),
            Some("US"),
        )
        .await;
        (h, app, token)
    }

    #[tokio::test]
    async fn analytics_report_has_the_dashboard_shape() {
        let (h, app, token) = analytics_fixture().await;
        let path = format!(
            "/api/v1/projects/{}/analytics?range=24h&traffic=all",
            app.id
        );
        let (status, body) = send(&h, "GET", &path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["range"], "24h");
        assert_eq!(body["totals"], json!({"views": 4, "humans": 3, "bots": 1}));
        let series = body["series"].as_array().expect("series");
        assert_eq!(series.len(), 24);
        let last = series.last().expect("last bucket");
        assert!(last["ts"].as_str().is_some_and(|ts| ts.ends_with('Z')));
        assert_eq!(last["humans"], 3);
        assert_eq!(last["bots"], 1);
        let top = body["top"].as_object().expect("top");
        for key in ["pages", "referrers", "countries", "devices", "browsers"] {
            assert!(top[key].is_array(), "top.{key} must be an array");
        }
        assert_eq!(body["top"]["pages"][0], json!({"value": "/a", "views": 3}));
        assert_eq!(
            body["top"]["countries"][0],
            json!({"value": "US", "views": 3})
        );
        assert!(body["top"]["browsers"]
            .as_array()
            .expect("browsers")
            .iter()
            .any(|row| row["value"] == "Chrome" && row["views"] == 2));
        assert_eq!(body["recording"], true);

        // Default traffic is human: top lists exclude bots and totals show
        // humans only.
        let path = format!(
            "/api/v1/projects/{}/analytics?range=24h&host=shop.localhost",
            app.id
        );
        let (status, body) = send(&h, "GET", &path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totals"], json!({"views": 3, "humans": 3, "bots": 0}));
        assert_eq!(body["top"]["pages"][0], json!({"value": "/a", "views": 2}));

        // `traffic=bot` (singular, dashboard vocabulary) filters to bots.
        let path = format!(
            "/api/v1/projects/{}/analytics?range=24h&traffic=bot",
            app.id
        );
        let (status, body) = send(&h, "GET", &path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totals"], json!({"views": 1, "humans": 0, "bots": 1}));
        assert_eq!(body["top"]["pages"][0], json!({"value": "/a", "views": 1}));

        // Scope refusal: a grant on another project cannot read this one.
        let other = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: "other-project".into(),
            },
        )
        .await;
        let path = format!("/api/v1/projects/{}/analytics?range=24h", app.id);
        let (status, _) = send(&h, "GET", &path, Some(&other), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }

    #[tokio::test]
    async fn analytics_empty_project_and_recording_toggle() {
        let h = Harness::new().await;
        let app = h.seed_app("empty-analytics").await;
        let reader =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], project_resource(&app)).await;
        let deployer = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            project_resource(&app),
        )
        .await;
        let path = format!("/api/v1/projects/{}/analytics?range=7d&traffic=all", app.id);
        let (status, body) = send(&h, "GET", &path, Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["range"], "7d");
        assert_eq!(body["totals"], json!({"views": 0, "humans": 0, "bots": 0}));
        assert_eq!(body["series"].as_array().expect("series").len(), 28);
        assert_eq!(
            body["top"],
            json!({"pages": [], "referrers": [], "countries": [], "devices": [], "browsers": []})
        );
        assert_eq!(body["recording"], true);

        let settings = format!("/api/v1/projects/{}/analytics/settings", app.id);
        // Read-only grants cannot toggle recording.
        let (status, _) = send(
            &h,
            "PUT",
            &settings,
            Some(&reader),
            Some(r#"{"recording":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Invalid body is a 400.
        let (status, _) = send(
            &h,
            "PUT",
            &settings,
            Some(&deployer),
            Some(r#"{"enabled":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Happy path persists and the report reflects it.
        let (status, body) = send(
            &h,
            "PUT",
            &settings,
            Some(&deployer),
            Some(r#"{"recording":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"recording": false}));
        let (status, body) = send(&h, "GET", &path, Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recording"], false);
        h.finish().await;
    }

    fn access_line(
        ts: i64,
        host: &str,
        method: &str,
        uri: &str,
        status: i64,
        served: bool,
    ) -> String {
        let mut value = json!({
            "ts": ts,
            "status": status,
            "duration": 0.012,
            "size": 512,
            "request": {
                "host": host,
                "method": method,
                "uri": uri,
                "remote_ip": "203.0.113.9",
                "headers": {"User-Agent": ["Mozilla/5.0 Chrome/131.0"]},
            },
        });
        if served {
            value["noite_upstream"] = json!("127.0.0.1:9001");
            value["noite_edge_upstream"] = json!("127.0.0.1:9001");
        }
        value.to_string()
    }

    #[tokio::test]
    async fn requests_feed_filters_kinds_and_paginates() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let token =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], project_resource(&app)).await;
        let now = Utc::now().timestamp();
        let lines = [
            access_line(now - 60, "shop.localhost", "GET", "/a?secret=1", 200, true),
            access_line(now - 50, "shop.localhost", "POST", "/b", 500, true),
            access_line(
                now - 40,
                "shop.localhost",
                "GET",
                "/assets/app.js",
                200,
                true,
            ),
            access_line(now - 30, "shop.localhost", "GET", "/gate", 429, false),
            access_line(now - 20, "other.localhost", "GET", "/nope", 200, true),
            access_line(now - 7200, "shop.localhost", "GET", "/old", 200, true),
        ];
        std::fs::write(&h.state.config.caddy_access_log, lines.join("\n") + "\n")
            .expect("write access log");

        let base = format!("/api/v1/projects/{}/requests", app.id);
        let (status, body) = send(&h, "GET", &format!("{base}?range=1h"), Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = body["requests"].as_array().expect("requests");
        assert_eq!(requests.len(), 4, "{body}");
        // Newest first: edge 429, asset 200, worker 500, worker 200.
        assert_eq!(requests[0]["status"], 429);
        assert_eq!(requests[0]["kind"], "edge");
        assert_eq!(requests[0]["path"], "/gate");
        assert_eq!(requests[1]["kind"], "asset");
        assert_eq!(requests[1]["path"], "/assets/app.js");
        assert_eq!(requests[2]["status"], 500);
        assert_eq!(requests[2]["kind"], "worker");
        assert_eq!(requests[2]["method"], "POST");
        assert_eq!(requests[3]["path"], "/a");
        assert!(requests[3]["ts"]
            .as_str()
            .is_some_and(|ts| ts.contains('T') && ts.ends_with('Z')));
        assert_eq!(requests[3]["durationMs"], 12);
        assert!(body.get("nextCursor").is_none());

        // Status class, exact path filter and cursor paging.
        let (status, body) = send(
            &h,
            "GET",
            &format!("{base}?range=1h&status=5xx"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = body["requests"].as_array().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["status"], 500);

        let (status, body) = send(
            &h,
            "GET",
            &format!("{base}?range=1h&path=/assets/app.js"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"].as_array().expect("requests").len(), 1);

        let (status, first) = send(
            &h,
            "GET",
            &format!("{base}?range=1h&limit=1"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["requests"].as_array().expect("requests").len(), 1);
        let cursor = first["nextCursor"]
            .as_str()
            .expect("nextCursor")
            .to_string();
        let (status, second) = send(
            &h,
            "GET",
            &format!("{base}?range=1h&limit=1&cursor={cursor}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["requests"][0]["kind"], "asset");

        // Range widening includes the older line.
        let (status, body) =
            send(&h, "GET", &format!("{base}?range=24h"), Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"].as_array().expect("requests").len(), 5);

        // Minimal runtime logs: the path filter is refused and kinds never
        // inspect the hidden path.
        crate::db::set_setting(&h.state.pool, "runtime_logs", "minimal")
            .await
            .expect("minimal setting");
        let (status, _) = send(
            &h,
            "GET",
            &format!("{base}?range=1h&path=/a"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = send(&h, "GET", &format!("{base}?range=1h"), Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = body["requests"].as_array().expect("requests");
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0]["kind"], "edge");
        assert_eq!(requests[1]["kind"], "worker");
        assert!(requests
            .iter()
            .all(|item| item["path"] == "" && item["host"] == "shop.localhost"));

        // Scope refusal and empty attribution.
        let other = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: "nope".into(),
            },
        )
        .await;
        let (status, _) = send(&h, "GET", &base, Some(&other), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let empty = h.seed_app("empty-requests").await;
        let empty_token = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead],
            project_resource(&empty),
        )
        .await;
        let path = format!("/api/v1/projects/{}/requests?range=7d", empty.id);
        let (status, body) = send(&h, "GET", &path, Some(&empty_token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"requests": []}));
        h.finish().await;
    }

    #[tokio::test]
    async fn triggers_come_from_the_serving_manifest() {
        let h = Harness::new().await;
        let app = h.seed_app("triggers").await;
        let token =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], project_resource(&app)).await;
        // Empty before any deploy config is recorded.
        let path = format!("/api/v1/projects/{}/triggers", app.id);
        let (status, body) = send(&h, "GET", &path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"crons": [], "queues": []}));

        let config = json!({
            "name": "triggers",
            "triggers": {"crons": ["*/5 * * * *", "0 0 * * *"]},
            "queues": {
                "producers": [{"binding": "JOBS", "queue": "jobs"}],
                "consumers": [{"queue": "jobs"}],
            },
        });
        let config_text = config.to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(config_text.as_str()))
            .await
            .expect("deployed config");
        let (status, body) = send(&h, "GET", &path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "crons": [
                    {"expression": "*/5 * * * *"},
                    {"expression": "0 0 * * *"}
                ],
                "queues": [
                    {"name": "jobs", "binding": "JOBS", "role": "producer"},
                    {"name": "jobs", "role": "consumer"}
                ]
            })
        );

        // Scope refusal.
        let other = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: "nope".into(),
            },
        )
        .await;
        let (status, _) = send(&h, "GET", &path, Some(&other), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }

    #[test]
    fn void_manifest_triggers_keep_bindings_for_both_roles() {
        let manifest = json!({
            "version": 3,
            "schedules": [{"name": "nightly", "cron": "0 0 * * *"}],
            "queues": [{"name": "jobs", "bindingName": "JOBS"}],
        });
        let parsed = triggers_from_manifest(&manifest);
        assert_eq!(parsed.crons.len(), 1);
        assert_eq!(parsed.crons[0].expression, "0 0 * * *");
        assert!(parsed.crons[0].last_run_at.is_none());
        assert_eq!(parsed.queues.len(), 2);
        assert_eq!(parsed.queues[0].name, "jobs");
        assert_eq!(parsed.queues[0].binding.as_deref(), Some("JOBS"));
        assert_eq!(parsed.queues[0].role, "producer");
        assert_eq!(parsed.queues[1].role, "consumer");
        assert_eq!(parsed.queues[1].binding.as_deref(), Some("JOBS"));
        assert!(parsed.queues[0].backlog.is_none());
    }
}
