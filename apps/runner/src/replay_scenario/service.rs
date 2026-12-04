//! Auth-checked Replay operations shared by REST and MCP (SPEC-V2 §7, §10).
//!
//! Every operation here enforces the same policy whether it arrives over
//! `POST /v2/replays` or the `replay_run` MCP tool: `project:replay` on
//! the project for run lifecycle and links, `project:data:read` for live
//! schema dumps, and `project:replay` *or* `project:read` for the
//! error→replay bridge. Scope is verified before existence details beyond
//! the run row itself; mutations audit `(actor, grant, action, project,
//! sha, outcome)` with no secrets.
//!
//! The worker half ([`drive_once`], [`replay_worker`]) claims queued runs
//! and executes them through [`run_claimed`](super::run::run_claimed). Main
//! wiring (delivery wave): spawn `replay_worker` next to the reconcile
//! loop with the runner's heavy-job semaphore and the Cello-backed
//! [`SideProvisioner`](super::run::SideProvisioner) once it lands. Until
//! then `start_run` queues validated, fingerprinted runs that `run_status`
//! reports and the worker picks up — no fleet work is faked in between.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::models;
use crate::AppState;

use super::diff::{StepDiff, TableDiff};
use super::fixtures::render_schema_dump;
use super::materialize::materialize;
use super::run::{
    is_pinned_sha, run_claimed, run_fingerprint_hex, ReplayStatus, SideProvisioner, StepSender,
};
use super::store::{ReplayReportRow, ReplayRunRow, ReplayStore};

/// Largest scenario document accepted, in bytes (SPEC-V2 §7.1).
pub const MAX_SCENARIO_BYTES: usize = 64 * 1024;

/// Largest schema text served in one dump/diff view, in chars. DDL past
/// this is a generated-schema pathology, not a fixture.
pub const MAX_SCHEMA_CHARS: usize = 256 * 1024;

/// How long a report link lives by default (12 h, matching the preview
/// cookie lifetime convention).
pub const DEFAULT_LINK_TTL_HOURS: u64 = 12;

/// One enqueued replay. `scenario` is the raw `noite.replay.yaml` text
/// (YAML is a superset of JSON, so the inline JSON twin parses too);
/// `fixtures` maps D1 binding names to seed SQL text.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartRunBody {
    pub project_id: String,
    pub base_sha: String,
    pub head_sha: String,
    pub scenario: String,
    #[serde(default)]
    pub fixtures: BTreeMap<String, String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// The immediate answer to an enqueue: the immutable id plus the queue
/// state. The verdict arrives later via `run_status` / `run_diff` (or the
/// sticky PR comment once Delivery lands).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartRunResult {
    pub replay_id: String,
    pub status: String,
}

/// Query shape of the live schema dump read.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct SchemaQuery {
    pub database: Option<String>,
}

/// Body of a report-link issue: optional TTL in hours (default 12, max 30 days).
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct IssueLinkBody {
    pub ttl_hours: Option<u64>,
}

/// One run as the API serves it: pins, lifecycle, and failure cause when
/// terminal-through-error. Never carries fixtures, bodies, or secrets.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    pub replay_id: String,
    pub project_id: String,
    pub base_sha: String,
    pub head_sha: String,
    pub status: String,
    pub input_fingerprint: String,
    pub scenario_digest: String,
    pub fence: String,
    pub base_artifact: Option<String>,
    pub head_artifact: Option<String>,
    pub side_error: Option<SideErrorView>,
    pub report_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// The recorded failure cause: side, stage, and fixed-word message.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SideErrorView {
    pub side: Option<String>,
    pub stage: String,
    pub message: String,
}

/// The immutable redacted comparison, as served to the grant that ran it
/// or to a valid report-link bearer.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DiffView {
    pub replay_id: String,
    pub verdict: String,
    pub matched: bool,
    pub step_diffs: Vec<StepDiff>,
    pub table_diffs: Vec<TableDiff>,
    pub truncated: bool,
    pub base_schema: String,
    pub head_schema: String,
    pub schemas_truncated: bool,
}

/// A minted report link: the path (with bearer) plus its expiry. Only the
/// digest is stored; the token itself is shown exactly once, here.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReportLink {
    pub link_id: String,
    pub path: String,
    pub expires_at: Option<String>,
}

/// A live D1 schema dump: DDL plus applied migration names, zero user
/// rows — the text `noite fixture dump-schema` prints.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDump {
    pub project_id: String,
    pub database: String,
    pub tables: usize,
    pub migrations_applied: usize,
    pub schema: String,
}

/// The error→replay bridge: a symbolicated production error plus the D1
/// schema context an agent needs to draft a failing `noite.replay.yaml`,
/// with PII and auth material scrubbed out.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBundle {
    pub project_id: String,
    pub fingerprint: String,
    pub kind: String,
    pub handler: String,
    pub cell: String,
    pub route: ErrorRoute,
    pub serving_sha: String,
    pub events: Vec<ErrorEventView>,
    pub d1_schema: ErrorSchema,
    pub scenario_hint: String,
}

/// Failing route, method, and status.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorRoute {
    pub method: String,
    pub path: String,
    pub http_status: i64,
}

/// One scrubbed occurrence: symbolicated frames, capped logs, no PII.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEventView {
    pub ts: String,
    pub kind: String,
    pub message: String,
    pub frames: Vec<ErrorFrameView>,
    pub logs: Vec<String>,
    pub http_status: i64,
}

/// One symbolicated frame: original and mapped positions.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorFrameView {
    pub function: String,
    pub location: String,
    pub mapped_function: Option<String>,
    pub mapped_location: Option<String>,
}

/// The schema context attached to an error bundle, and where it came
/// from. `note` explains a best-effort gap (unknown binding, unfenced
/// live D1) instead of failing the whole bundle.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorSchema {
    pub source: String,
    pub schema: String,
    pub note: Option<String>,
}

/// Enqueue one replay: validate, fingerprint, and persist as Queued. The
/// worker executes; this call never touches a fleet, so enqueueing stays
/// fast and offline-capable.
pub async fn start_run(
    state: &AppState,
    access: &Access,
    body: StartRunBody,
) -> Result<StartRunResult, ApiError> {
    let project = body.project_id.trim().to_string();
    require_replay(access, &project)?;
    crate::service::apps::app_or_404(state, &project).await?;
    if body.scenario.len() > MAX_SCENARIO_BYTES {
        return Err(ApiError::bad(format!(
            "scenario document is {} bytes, max is {MAX_SCENARIO_BYTES}",
            body.scenario.len()
        )));
    }
    for sha in [&body.base_sha, &body.head_sha] {
        if !is_pinned_sha(sha.trim()) {
            return Err(ApiError::bad(
                "replay needs pinned 40 or 64 hex SHAs, never a branch",
            ));
        }
    }
    let scenario = super::scenario::Scenario::parse_yaml(&body.scenario)
        .map_err(|e| ApiError::bad(format!("scenario refused ({e})")))?;
    if body.fixtures.len() > super::scenario::MAX_FIXTURE_BINDINGS {
        return Err(ApiError::bad("too many fixture bindings"));
    }
    let mut fixture_bytes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (binding, text) in &body.fixtures {
        if text.len() > super::materialize::MAX_FIXTURE_BYTES {
            return Err(ApiError::bad(format!(
                "fixture for binding {binding:?} is too large"
            )));
        }
        fixture_bytes.insert(binding.clone(), text.as_bytes().to_vec());
    }
    let materialized = materialize(&scenario, &fixture_bytes)
        .map_err(|e| ApiError::bad(format!("inputs refused ({e})")))?;
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let replay_id = models::new_id();
    let scenario_text = String::from_utf8_lossy(&scenario.canonical_json()).into_owned();
    let fixtures_text = super::run::fixtures_json(&fixture_bytes);
    let env_text = serde_json::to_string(&body.env).unwrap_or_else(|_| "{}".to_string());
    // Cello pins resolve at execution time; the worker rewrites the final
    // fingerprint through `set_runtime_pins` once it knows them.
    let fingerprint = run_fingerprint_hex(
        &materialized,
        body.base_sha.trim(),
        body.head_sha.trim(),
        env!("CARGO_PKG_VERSION"),
        "",
    );
    store
        .create_run(
            &replay_id,
            &project,
            &body.base_sha.trim().to_lowercase(),
            &body.head_sha.trim().to_lowercase(),
            &materialized,
            &fingerprint,
            "",
            &scenario_text,
            &fixtures_text,
            &env_text,
        )
        .await
        .map_err(internal)?;
    audit(
        &state.pool,
        access,
        "replay.start",
        Some(project),
        None,
        Some(body.head_sha.trim().to_string()),
        "ok",
    )
    .await;
    Ok(StartRunResult {
        replay_id,
        status: ReplayStatus::Queued.as_str().to_string(),
    })
}

/// Read one run's lifecycle and pins. Scope-checked against the run's own
/// project; unknown ids read as not-found.
pub async fn run_status(
    state: &AppState,
    access: &Access,
    replay_id: &str,
) -> Result<RunSummary, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    require_replay(access, &row.project_id)?;
    Ok(summary_from_row(&row))
}

/// Read one run's immutable redacted diff. Runs without a verdict yet
/// (queued/preparing/running/diffing) read as conflict, never as empty.
pub async fn run_diff(
    state: &AppState,
    access: &Access,
    replay_id: &str,
) -> Result<DiffView, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    require_replay(access, &row.project_id)?;
    let report = store.get_report(&row.id).await.map_err(internal)?;
    diff_view(&row, report)
}

/// Resolve a report-link bearer to its redacted diff. No grant required:
/// the link is the credential. Revoked, expired, and unknown tokens share
/// one refusal so link probing reveals nothing.
pub async fn diff_by_token(state: &AppState, token: &str) -> Result<DiffView, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let digest = authority::bearer_digest(token.trim());
    let found = store
        .diff_by_link(&digest, &models::now_iso())
        .await
        .map_err(internal)?;
    let Some((row, report)) = found else {
        return Err(ApiError::not_found("report link invalid or expired"));
    };
    diff_view(&row, Some(report))
}

/// Mint a revocable link to a finished report, for sticky PR comments and
/// agent handoffs. Only finished runs link: a pending run has no verdict.
pub async fn issue_link(
    state: &AppState,
    access: &Access,
    replay_id: &str,
    ttl_hours: Option<u64>,
) -> Result<ReportLink, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    require_replay(access, &row.project_id)?;
    if store.get_report(&row.id).await.map_err(internal)?.is_none() {
        return Err(ApiError::conflict("replay has no verdict yet"));
    }
    let token = report_token();
    let digest = authority::bearer_digest(&token);
    let link_id = models::new_id();
    let expires_at = Some(expiry_iso(ttl_hours.unwrap_or(DEFAULT_LINK_TTL_HOURS)));
    store
        .issue_link(&link_id, &row.id, &digest, expires_at.as_deref())
        .await
        .map_err(internal)?;
    audit(
        &state.pool,
        access,
        "replay.link.issue",
        Some(row.project_id),
        None,
        None,
        "ok",
    )
    .await;
    Ok(ReportLink {
        link_id,
        path: format!("/v2/replay-links/{token}"),
        expires_at,
    })
}

/// Revoke a report link. Scoped to its run so a grant can only revoke
/// links on projects it may replay.
pub async fn revoke_link(
    state: &AppState,
    access: &Access,
    replay_id: &str,
    link_id: &str,
) -> Result<bool, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    require_replay(access, &row.project_id)?;
    let revoked = sqlx::query(
        "UPDATE replay_report_link SET revoked_at = ? WHERE id = ? AND replay_id = ? AND revoked_at IS NULL",
    )
    .bind(models::now_iso())
    .bind(link_id.trim())
    .bind(&row.id)
    .execute(&state.pool)
    .await
    .map_err(internal)?
    .rows_affected()
        == 1;
    audit(
        &state.pool,
        access,
        "replay.link.revoke",
        Some(row.project_id),
        None,
        None,
        if revoked { "ok" } else { "refused" },
    )
    .await;
    Ok(revoked)
}

/// Cancel a live run. Only non-terminal runs move; terminal runs report
/// back untouched.
pub async fn cancel_run(
    state: &AppState,
    access: &Access,
    replay_id: &str,
) -> Result<bool, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    require_replay(access, &row.project_id)?;
    let cancelled = store.cancel_run(&row.id).await.map_err(internal)?;
    audit(
        &state.pool,
        access,
        "replay.cancel",
        Some(row.project_id),
        None,
        None,
        if cancelled { "ok" } else { "refused" },
    )
    .await;
    Ok(cancelled)
}

/// Export a project's live D1 schema: per-table DDL plus applied
/// migration names, zero user rows. Needs `project:data:read` — schema is
/// data-shape, not metadata.
pub async fn dump_schema(
    state: &AppState,
    access: &Access,
    project_id: &str,
    database: &str,
) -> Result<SchemaDump, ApiError> {
    require_data_read(access, project_id)?;
    live_schema_dump(state, project_id, database).await
}

/// The error→replay bridge: a production error's symbolicated stack,
/// failing route/method/status, serving SHA, and D1 schema context — with
/// PII and auth material scrubbed. Either `project:replay` (the agent loop)
/// or `project:read` (a human triaging) may call it.
pub async fn inspect_error(
    state: &AppState,
    access: &Access,
    project_id: &str,
    fingerprint: &str,
    environment: Option<String>,
    replay_id: Option<String>,
    database: Option<String>,
) -> Result<ErrorBundle, ApiError> {
    let project = project_id.trim().to_string();
    if !(access.allows(Scope::ProjectReplay, Some(project.as_str()), None)
        || access.allows(Scope::ProjectRead, Some(project.as_str()), None))
    {
        return Err(ApiError::forbidden(
            "Grant does not allow error inspection on this project",
        ));
    }
    let detail = crate::service::errors::get(state, &project, fingerprint, environment.as_deref())
        .await
        .map_err(|e| match e {
            ApiError::NotFound(_) => ApiError::not_found("error not found"),
            other => other,
        })?;
    let mut serving_sha = String::new();
    let mut events = Vec::new();
    for event in detail.events.iter().take(20) {
        if serving_sha.is_empty() && !event.sha.is_empty() {
            serving_sha = event.sha.clone();
        }
        events.push(ErrorEventView {
            ts: event.ts_us.to_string(),
            kind: truncate_chars(&event.kind, 200),
            message: truncate_chars(&scrub_text(&event.message, &[serving_sha.clone()]), 500),
            frames: event
                .frames
                .iter()
                .take(50)
                .map(|frame| ErrorFrameView {
                    function: truncate_chars(&frame.function, 300),
                    location: truncate_chars(&frame.location, 300),
                    mapped_function: frame
                        .mapped_function
                        .as_deref()
                        .map(|s| truncate_chars(s, 300)),
                    mapped_location: frame
                        .mapped_location
                        .as_deref()
                        .map(|s| truncate_chars(s, 300)),
                })
                .collect(),
            logs: event
                .logs
                .iter()
                .take(20)
                .map(|log| truncate_chars(&scrub_text(log, &[serving_sha.clone()]), 300))
                .collect(),
            http_status: event.http_status,
        });
    }
    let first = detail.events.first();
    let route = ErrorRoute {
        method: first.map_or("", |e| e.method.as_str()).to_string(),
        path: first.map_or("", |e| e.path.as_str()).to_string(),
        http_status: first.map_or(0, |e| e.http_status),
    };
    let d1_schema = match replay_id {
        Some(id) => report_schema(state, access, &project, id.trim()).await?,
        None => {
            let database = database.unwrap_or_else(|| "DB".to_string());
            match live_schema_dump(state, &project, database.trim()).await {
                Ok(dump) => ErrorSchema {
                    source: format!("live:{}", dump.database),
                    schema: dump.schema,
                    note: None,
                },
                Err(_) => ErrorSchema {
                    source: "live".to_string(),
                    schema: String::new(),
                    note: Some(format!(
                        "no readable D1 database {database:?} on this project; pass its binding as database"
                    )),
                },
            }
        }
    };
    Ok(ErrorBundle {
        project_id: project,
        fingerprint: fingerprint.to_string(),
        kind: detail.issue.issue.kind.clone(),
        handler: detail.issue.issue.handler.clone(),
        cell: detail.events.first().map_or("", |e| e.cell.as_str()).to_string(),
        route,
        serving_sha,
        events,
        d1_schema,
        scenario_hint: "Draft steps that reproduce route above against the schema, run replay_run on the fix SHA, and require DiffFound before opening a PR.".to_string(),
    })
}

/// Claim the oldest queued run and execute it. Errors are already recorded
/// on the row by the shared finalizer; the worker just moves on.
pub async fn drive_once<P, S>(
    store: &ReplayStore,
    provisioner: &P,
    sender: &S,
    admission: &Arc<tokio::sync::Semaphore>,
) -> Option<String>
where
    P: SideProvisioner,
    S: StepSender,
{
    let claim = match store.claim_queued().await {
        Ok(claim) => claim?,
        Err(e) => {
            tracing::warn!(error = %e, "replay queue claim failed");
            return None;
        }
    };
    let replay_id = claim.replay_id.clone();
    if let Err(e) = run_claimed(store, provisioner, sender, admission.clone(), &claim).await {
        tracing::warn!(replay = %replay_id, error = %e, "replay execution failed");
    }
    Some(replay_id)
}

/// The queue worker. Main wiring (delivery wave): spawn beside the
/// reconcile loop with the runner's heavy-job semaphore and the
/// Cello-backed provisioner. Exits when `shutdown` flips.
pub async fn replay_worker<P, S>(
    pool: sqlx::SqlitePool,
    provisioner: P,
    sender: S,
    admission: Arc<tokio::sync::Semaphore>,
    shutdown: Arc<AtomicBool>,
) where
    P: SideProvisioner,
    S: StepSender,
{
    let store = ReplayStore::new(pool);
    if let Err(e) = store.ensure_schema().await {
        tracing::warn!(error = %e, "replay schema ensure failed; worker idle");
        return;
    }
    // Untouched queued rows from a previous process stay queued: the claim
    // is atomic, so a crash between claim and finish leaves Preparing rows
    // behind. Requeue them once at boot — Preparing with no worker is dead.
    if let Err(e) = sqlx::query(
        "UPDATE replay_run SET status = 'queued', updated_at = ? WHERE status = 'preparing'",
    )
    .bind(models::now_iso())
    .execute(store.pool())
    .await
    {
        tracing::warn!(error = %e, "replay requeue failed");
    }
    while !shutdown.load(Ordering::Relaxed) {
        drive_once(&store, &provisioner, &sender, &admission).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn summary_from_row(row: &ReplayRunRow) -> RunSummary {
    RunSummary {
        replay_id: row.id.clone(),
        project_id: row.project_id.clone(),
        base_sha: row.base_sha.clone(),
        head_sha: row.head_sha.clone(),
        status: row.status.clone(),
        input_fingerprint: row.input_fingerprint.clone(),
        scenario_digest: row.scenario_digest.clone(),
        fence: row.fence.clone(),
        base_artifact: row.base_artifact.clone(),
        head_artifact: row.head_artifact.clone(),
        side_error: row.side_error.as_deref().and_then(parse_side_error),
        report_id: row.report_id.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

fn parse_side_error(raw: &str) -> Option<SideErrorView> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    Some(SideErrorView {
        side: value
            .get("side")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        stage: value
            .get("stage")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        message: value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn diff_view(row: &ReplayRunRow, report: Option<ReplayReportRow>) -> Result<DiffView, ApiError> {
    let Some(report) = report else {
        return Err(ApiError::conflict("replay has no verdict yet"));
    };
    let step_diffs: Vec<StepDiff> = serde_json::from_str(&report.step_diffs)
        .map_err(|_| ApiError::internal("stored step diffs unreadable"))?;
    let table_diffs: Vec<TableDiff> = serde_json::from_str(&report.table_diffs)
        .map_err(|_| ApiError::internal("stored table diffs unreadable"))?;
    let (base_schema, base_cut) = cap_chars(&report.base_schema, MAX_SCHEMA_CHARS);
    let (head_schema, head_cut) = cap_chars(&report.head_schema, MAX_SCHEMA_CHARS);
    Ok(DiffView {
        replay_id: row.id.clone(),
        verdict: report.verdict.clone(),
        matched: report.verdict == ReplayStatus::Matched.as_str(),
        step_diffs,
        table_diffs,
        truncated: report.truncated != 0,
        base_schema,
        head_schema,
        schemas_truncated: base_cut || head_cut,
    })
}

async fn report_schema(
    state: &AppState,
    access: &Access,
    project: &str,
    replay_id: &str,
) -> Result<ErrorSchema, ApiError> {
    let store = ReplayStore::new(state.pool.clone());
    store.ensure_schema().await.map_err(internal)?;
    let row = store
        .get_run(replay_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    if row.project_id != project {
        return Err(ApiError::not_found("replay not found"));
    }
    require_replay(access, &row.project_id)?;
    let report = store.get_report(&row.id).await.map_err(internal)?;
    let Some(report) = report else {
        return Err(ApiError::conflict("replay has no verdict yet"));
    };
    Ok(ErrorSchema {
        source: format!("replay:{replay_id}"),
        schema: truncate_chars(&report.head_schema, MAX_SCHEMA_CHARS),
        note: None,
    })
}

async fn live_schema_dump(
    state: &AppState,
    project_id: &str,
    database: &str,
) -> Result<SchemaDump, ApiError> {
    let app = crate::service::apps::app_or_404(state, project_id).await?;
    let database = database.trim();
    if database.is_empty() || database.starts_with('-') {
        return Err(ApiError::bad("unknown D1 database"));
    }
    let tables = crate::service::storage::d1_tables(state, &app.id, database).await?;
    let mut creates = Vec::new();
    for table in &tables.tables {
        let schema =
            crate::service::storage::d1_schema(state, &app.id, database, &table.name).await?;
        if let Some(sql) = schema.sql {
            creates.push((table.name.clone(), sql));
        }
    }
    let applied = crate::host::storage::d1::d1_migration_names(&state.config, &app, database)
        .await
        .map_err(crate::service::storage::error)?;
    let schema = render_schema_dump(&creates, &applied);
    if schema.len() > MAX_SCHEMA_CHARS {
        return Err(ApiError::bad(
            "D1 schema exceeds the dump cap; narrow the database",
        ));
    }
    Ok(SchemaDump {
        project_id: project_id.to_string(),
        database: database.to_string(),
        tables: creates.len(),
        migrations_applied: applied.len(),
        schema,
    })
}

fn require_replay(access: &Access, project: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectReplay, Some(project), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Grant does not allow replay on this project",
        ))
    }
}

fn require_data_read(access: &Access, project: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDataRead, Some(project), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Grant does not allow data reads on this project",
        ))
    }
}

fn internal(error: sqlx::Error) -> ApiError {
    tracing::warn!(%error, "replay store failure");
    ApiError::internal("Runner could not complete the replay request")
}

async fn audit(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<String>,
    target_id: Option<String>,
    sha: Option<String>,
    outcome: &str,
) {
    let entry = crate::authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id,
        target_id,
        sha,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = crate::authority::audit::write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "replay audit write failed");
    }
}

fn report_token() -> String {
    use base64::Engine as _;
    let mut bytes = [0u8; 24];
    rand::fill(&mut bytes);
    format!(
        "rl_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn expiry_iso(ttl_hours: u64) -> String {
    let expiry = chrono::Utc::now() + chrono::Duration::hours(ttl_hours.clamp(1, 24 * 30) as i64);
    expiry.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}…[truncated]")
}

fn cap_chars(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        (text.to_string(), false)
    } else {
        (truncate_chars(text, max), true)
    }
}

std::thread_local! {
    static SCRUB_RES: Vec<regex::Regex> = build_scrub_res();
}

/// Build the PII/auth scrub patterns: bearer tokens, key/secret/password
/// assignments, emails, JWT-shaped strings, and long hex runs (candidate
/// tokens — never the known SHAs, which the caller passes to keep).
fn build_scrub_res() -> Vec<regex::Regex> {
    const PATTERNS: &[&str] = &[
        r"(?i)bearer\s+[A-Za-z0-9\-._~+/=]+",
        r"(?i)(api[_-]?key|token|secret|password|passwd|pwd)\s*[:=]\s*\S+",
        r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
        r"eyJ[A-Za-z0-9\-_]+",
        r"(?:sk|nt|xox|ghp|gho|ghu|github_pat)_[A-Za-z0-9\-_]+",
        r"\b[0-9a-fA-F]{32,}\b",
    ];
    PATTERNS
        .iter()
        .filter_map(|pattern| regex::Regex::new(pattern).ok())
        .collect()
}

/// Scrub PII and auth material from error text. `keep` holds hex strings
/// that must survive (serving SHAs): a long-hex match equal to a kept
/// value is left alone so the bundle keeps pointing at its deploy.
pub fn scrub_text(text: &str, keep: &[String]) -> String {
    SCRUB_RES.with(|res| {
        let mut out = text.to_string();
        for pattern in res {
            // The long-hex pattern is index 5; only it honors `keep`.
            let is_hex = pattern.as_str().starts_with(r"\b[0-9a-fA-F]");
            if is_hex && !keep.is_empty() {
                out = pattern
                    .replace_all(&out, |caps: &regex::Captures| {
                        if keep.iter().any(|sha| sha == &caps[0]) {
                            caps[0].to_string()
                        } else {
                            "[redacted]".to_string()
                        }
                    })
                    .into_owned();
            } else {
                out = pattern.replace_all(&out, "[redacted]").into_owned();
            }
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_secrets_but_keeps_serving_sha() {
        let sha = "a".repeat(40);
        let text = format!("Error: boom token=abc123 user@host.example key {sha} bearer XYZ789");
        let scrubbed = scrub_text(&text, std::slice::from_ref(&sha));
        assert!(scrubbed.contains(&sha), "serving SHA survives: {scrubbed}");
        assert!(
            !scrubbed.contains("user@host.example"),
            "emails scrubbed: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("token=abc123"),
            "assignments scrubbed: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("bearer XYZ789"),
            "bearers scrubbed: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("XYZ789"),
            "no bearer residue: {scrubbed}"
        );
    }

    #[test]
    fn scrubs_unknown_long_hex() {
        let scrubbed = scrub_text("session deadbeefdeadbeefdeadbeefdeadbeef ended", &[]);
        assert!(
            !scrubbed.contains("deadbeef"),
            "long hex is a candidate token: {scrubbed}"
        );
    }

    #[test]
    fn expiry_is_bounded() {
        let huge = expiry_iso(u64::MAX);
        let parsed = chrono::DateTime::parse_from_rfc3339(&huge).expect("expiry parses");
        let days = (parsed.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_days();
        assert!(days <= 30, "TTL caps at 30 days, got {days}");
    }

    #[test]
    fn truncates_on_char_boundaries() {
        let (text, cut) = cap_chars("héllo wörld", 5);
        assert!(cut);
        assert_eq!(text.chars().count(), 5 + "…[truncated]".chars().count());
    }
}
