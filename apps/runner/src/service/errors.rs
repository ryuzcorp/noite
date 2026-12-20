//! Grouped errors: the unary reads and the ingest path, plus the
//! hourly/series shaping the errors SSE stream also consumes.

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::db;
use crate::models::{ErrorIssue, IssueStatus};
use crate::telemetry::errors::{ingest_sdk, Frame, SdkEvent};
use crate::AppState;

use super::environments::role_ok;

/// Per-status issue counts.
#[derive(Debug, Serialize)]
pub struct ErrorCounts {
    pub open: i64,
    pub resolved: i64,
    pub ignored: i64,
}

/// One issue plus its 24-hour series (the `hourly` field the routes inline).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorIssueView {
    #[serde(flatten)]
    pub issue: ErrorIssue,
    pub hourly: Vec<i64>,
}

/// The `errors.list` result and the errors stream frame.
#[derive(Debug, Serialize)]
pub struct ErrorIssueList {
    pub issues: Vec<ErrorIssueView>,
    pub counts: ErrorCounts,
}

/// Project reads also expose unfiltered tab totals and the fleet failure
/// count. Keep the stream's two-second poll free of these extra queries.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorOverview {
    #[serde(flatten)]
    pub list: ErrorIssueList,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_counts: Option<ErrorCounts>,
    pub s5xx_last_hour: i64,
}

/// One stored occurrence with its frames/logs parsed from their JSON text.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEventView {
    pub ts_us: i64,
    pub trace_id: String,
    pub source: String,
    pub handler: String,
    pub cell: String,
    pub kind: String,
    pub message: String,
    pub context: String,
    pub frames: Vec<Frame>,
    pub logs: Vec<String>,
    pub method: String,
    pub path: String,
    pub http_status: i64,
    pub browser: String,
    pub os: String,
    pub sha: String,
    /// SDK extras (phase 2): the page URL with its query stripped, and the
    /// release/environment the SDK reported. Empty on telemetry occurrences.
    pub url: String,
    pub release: String,
    pub environment: String,
}

/// The `errors.get` result: the issue plus its recent events.
#[derive(Debug, Serialize)]
pub struct ErrorIssueDetail {
    pub issue: ErrorIssueView,
    pub events: Vec<ErrorEventView>,
    #[serde(rename = "hourlyStartMs")]
    pub hourly_start_ms: i64,
}

/// The last 24 UTC hour buckets, oldest first (`app_error_hour` keys).
fn error_hour_keys(now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    (0..24)
        .rev()
        .map(|h| {
            (now - chrono::Duration::hours(h))
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string()
        })
        .collect()
}

/// Hour rows → a 24-slot series per fingerprint, aligned to `error_hour_keys`.
fn error_series(
    keys: &[String],
    rows: &[(String, String, i64)],
) -> std::collections::HashMap<String, Vec<i64>> {
    let mut out: std::collections::HashMap<String, Vec<i64>> = std::collections::HashMap::new();
    for (fp, hour, n) in rows {
        if let Some(i) = keys.iter().position(|k| k == hour) {
            out.entry(fp.clone()).or_insert_with(|| vec![0; 24])[i] += n;
        }
    }
    out
}

fn with_hourly(issue: ErrorIssue, hourly: Vec<i64>) -> ErrorIssueView {
    ErrorIssueView { issue, hourly }
}

/// Selected issues (newest first, each with its 24 h series) plus the
/// per-status counts: the `errors.list` result and the errors stream frame.
/// Takes the pool so the SSE poller can call it without an `AppState`.
pub async fn list(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    environment_id: &str,
    status: Option<IssueStatus>,
    source: Option<&str>,
) -> sqlx::Result<ErrorIssueList> {
    let source = source.filter(|s| !s.trim().is_empty());
    let keys = error_hour_keys(chrono::Utc::now());
    let (issues, counts, hours) = tokio::try_join!(
        db::list_error_issues(pool, app_id, environment_id, status, source, 200),
        db::count_error_issues(pool, app_id, environment_id, source),
        db::list_error_hours(pool, app_id, environment_id, &keys[0]),
    )?;
    let mut series = error_series(&keys, &hours);
    let issues: Vec<ErrorIssueView> = issues
        .into_iter()
        .map(|issue| {
            let hourly = series
                .remove(&issue.fingerprint)
                .unwrap_or_else(|| vec![0; 24]);
            with_hourly(issue, hourly)
        })
        .collect();
    Ok(ErrorIssueList {
        issues,
        counts: error_counts(&counts),
    })
}

fn error_counts(counts: &[(IssueStatus, i64)]) -> ErrorCounts {
    let count = |wanted: IssueStatus| {
        counts
            .iter()
            .find(|(status, _)| *status == wanted)
            .map_or(0, |(_, n)| *n)
    };
    ErrorCounts {
        open: count(IssueStatus::Open),
        resolved: count(IssueStatus::Resolved),
        ignored: count(IssueStatus::Ignored),
    }
}

pub async fn overview(
    state: &AppState,
    id: &str,
    status: &str,
    environment: Option<&str>,
    source: Option<&str>,
) -> Result<ErrorOverview, ApiError> {
    let status = match status {
        "all" => None,
        other => Some(parse_status(other)?),
    };
    let scope = super::observe::telemetry_scope(&state.pool, id, environment).await?;
    let app = &scope.app_id;
    let env = &scope.environment_id;
    let source = source.filter(|s| !s.trim().is_empty());
    let (list, total_counts, s5xx_last_hour) = tokio::try_join!(
        list(&state.pool, app, env, status, source),
        async {
            if source.is_none() {
                return Ok(None);
            }
            let rows = db::count_error_issues(&state.pool, app, env, None).await?;
            Ok(Some(error_counts(&rows)))
        },
        db::fleet_failures_last_hour(&state.pool, app, env, chrono::Utc::now().timestamp_micros()),
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(ErrorOverview {
        list,
        total_counts,
        s5xx_last_hour,
    })
}

/// The caller's string status → the closed set, with the message the API has
/// always returned.
fn parse_status(status: &str) -> Result<IssueStatus, ApiError> {
    IssueStatus::parse(status)
        .ok_or_else(|| ApiError::bad("status must be open, resolved or ignored"))
}

/// `errors.list`: validate, resolve the telemetry scope, then shape.
pub async fn list_for(
    state: &AppState,
    id: &str,
    status: &str,
    environment: Option<&str>,
    source: Option<&str>,
) -> Result<ErrorIssueList, ApiError> {
    let status = parse_status(status)?;
    let scope = super::observe::telemetry_scope(&state.pool, id, environment).await?;
    list(
        &state.pool,
        &scope.app_id,
        &scope.environment_id,
        Some(status),
        source,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))
}

/// `errors.get`: the issue plus its recent events (frames/logs parsed from
/// their stored JSON).
pub async fn get(
    state: &AppState,
    id: &str,
    fingerprint: &str,
    environment: Option<&str>,
) -> Result<ErrorIssueDetail, ApiError> {
    let scope = super::observe::telemetry_scope(&state.pool, id, environment).await?;
    let issue = match db::get_error_issue(
        &state.pool,
        &scope.app_id,
        &scope.environment_id,
        fingerprint,
    )
    .await
    {
        Ok(Some(issue)) => issue,
        Ok(None) => return Err(ApiError::not_found("error not found")),
        Err(e) => return Err(ApiError::internal(e.to_string())),
    };
    let now = chrono::Utc::now();
    let keys = error_hour_keys(now);
    let (events, hours) = tokio::try_join!(
        db::list_error_events(
            &state.pool,
            &scope.app_id,
            &scope.environment_id,
            fingerprint
        ),
        db::list_error_hours(&state.pool, &scope.app_id, &scope.environment_id, &keys[0]),
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let hourly = error_series(&keys, &hours)
        .remove(&issue.fingerprint)
        .unwrap_or_else(|| vec![0; 24]);
    let mut events: Vec<ErrorEventView> = events
        .into_iter()
        .map(|e| ErrorEventView {
            ts_us: e.ts_us,
            trace_id: e.trace_id,
            source: e.source,
            handler: e.handler,
            cell: e.cell,
            kind: e.kind,
            message: e.message,
            context: e.context,
            frames: serde_json::from_str(&e.frames).unwrap_or_default(),
            logs: serde_json::from_str(&e.logs).unwrap_or_default(),
            method: e.method,
            path: e.path,
            http_status: e.http_status,
            browser: e.browser,
            os: e.os,
            sha: e.sha,
            url: e.url,
            release: e.release,
            environment: e.environment,
        })
        .collect();
    // Original positions for display: each occurrence resolves its own
    // deploy's maps — the environment's `envs/<slug>/<label>/maps/<sha>/`
    // for environment errors, `fleets/<slug>/maps/<sha>/` for production.
    // Stored frames stay raw, so grouping is untouched; a missing map just
    // leaves raw positions. One budget across all events: a hostile issue
    // cannot fan out S3 or burn the executor, and the rest renders raw.
    let bucket = state.config.s3_bucket.clone();
    let prefix =
        crate::telemetry::sourcemaps::error_maps_prefix(&scope.slug, scope.env_label.as_deref());
    let mut budget = crate::telemetry::sourcemaps::SymbolicateBudget::for_read();
    for event in events.iter_mut() {
        crate::telemetry::sourcemaps::symbolicate_frames(
            &state.source_maps,
            &state.config,
            &bucket,
            &prefix,
            &event.sha,
            &mut event.frames,
            &mut budget,
        )
        .await;
    }
    Ok(ErrorIssueDetail {
        issue: with_hourly(issue, hourly),
        events,
        hourly_start_ms: (now.timestamp().div_euclid(3600) - 23) * 3_600_000,
    })
}

/// `errors.set_status`: 404 when the fingerprint is unknown for the scope.
pub async fn set_status(
    state: &AppState,
    id: &str,
    fingerprint: &str,
    status: &str,
    environment: Option<&str>,
) -> Result<(), ApiError> {
    match triage(state, id, &[fingerprint], status, environment).await? {
        0 => Err(ApiError::not_found("error not found")),
        _ => Ok(()),
    }
}

/// Count distinct matched fingerprints. Unknown issues are not an error
/// for a bulk request; a single-issue caller translates zero to 404.
pub(crate) async fn triage(
    state: &AppState,
    id: &str,
    fingerprints: &[&str],
    status: &str,
    environment: Option<&str>,
) -> Result<u64, ApiError> {
    let status = parse_status(status)?;
    let scope = super::observe::telemetry_scope(&state.pool, id, environment).await?;
    let now = crate::telemetry::metrics::now_us();
    db::set_error_status(
        &state.pool,
        &scope.app_id,
        &scope.environment_id,
        fingerprints,
        status,
        now,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))
}

/// An app's public error-ingest identity: the stable numeric project id in
/// its DSN and envelope path, plus the key that authenticates envelope posts.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestKeyView {
    pub project_id: i64,
    pub key: String,
}

/// `errors.ingest_key`: read the app's ingest identity, creating the row
/// (key + number together) on first view. The key is public by design — it
/// ships in the app's client bundle — so viewing needs only the app role.
/// The row is created lazily: installs that predate phase 2 gain it without
/// a backfill, and `apps.create` stays untouched.
pub async fn ingest_key(
    state: &AppState,
    id: &str,
    role: Option<&str>,
) -> Result<IngestKeyView, ApiError> {
    let Some(role) = role else {
        return Err(ApiError::forbidden(
            "the view role is required for this operation",
        ));
    };
    if !role_ok(role, "view") {
        return Err(ApiError::forbidden(format!(
            "role {role:?} may not view this app's error reporting"
        )));
    }
    let app = db::get_app(&state.pool, id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(app) = app else {
        return Err(ApiError::not_found("app not found"));
    };
    let key = db::get_or_create_ingest_key(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(IngestKeyView {
        project_id: key.project_id,
        key: key.key,
    })
}

/// `errors.rotate_ingest_key`: mint a replacement key, keeping the project
/// number (deployed SDKs keep their DSN path; only the key changes). Admin
/// only; the old key stops working immediately.
pub async fn rotate_ingest_key(
    state: &AppState,
    id: &str,
    role: Option<&str>,
) -> Result<IngestKeyView, ApiError> {
    let Some(role) = role else {
        return Err(ApiError::forbidden(
            "the admin role is required for this operation",
        ));
    };
    if !role_ok(role, "admin") {
        return Err(ApiError::forbidden(format!(
            "role {role:?} may not rotate this app's ingest key"
        )));
    }
    let app = db::get_app(&state.pool, id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(app) = app else {
        return Err(ApiError::not_found("app not found"));
    };
    let key = db::rotate_ingest_key(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(IngestKeyView {
        project_id: key.project_id,
        key: key.key,
    })
}

/// One envelope's worth of Sentry events, as the UI parsed and mapped them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SdkIngestBatch {
    pub project_id: i64,
    pub key: String,
    #[serde(default)]
    pub events: Vec<SdkEvent>,
}

/// Resolve a per-project ingress key to its app: an unknown number and a
/// wrong key share one refusal, so the response never reveals which apps
/// exist. Shared by the v1 envelope route and the Farol public ingest.
pub async fn resolve_ingest_app(
    pool: &sqlx::SqlitePool,
    project_id: i64,
    key: &str,
) -> Result<String, ApiError> {
    let row = db::app_for_project(pool, project_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some((app_id, live)) = row else {
        return Err(ApiError::not_found("unknown project or key"));
    };
    // Constant time: the key is the only secret this route compares, and a
    // timing oracle on it would be the one way to learn a prefix. An unknown
    // project and a wrong key stay the same answer either way.
    if !constant_time_eq::constant_time_eq(key.as_bytes(), live.as_bytes()) {
        return Err(ApiError::not_found("unknown project or key"));
    }
    Ok(app_id)
}

/// `errors.ingest`: record one envelope's events under the app the project
/// number resolves to. An unknown number and a wrong key share one refusal,
/// so the response never reveals which apps exist. Returns the fingerprints
/// that gained occurrences (empty when the envelope held no events). The
/// protocol allows at most one event per envelope; more is an invalid-params
/// refusal before any database work, so a direct caller cannot multiply
/// writes with one fat batch.
pub async fn ingest(state: &AppState, batch: SdkIngestBatch) -> Result<Vec<String>, ApiError> {
    if batch.events.len() > 1 {
        return Err(ApiError::bad("at most one event per envelope"));
    }
    let app_id = resolve_ingest_app(&state.pool, batch.project_id, &batch.key).await?;
    if batch.events.is_empty() {
        return Ok(Vec::new());
    }
    let sha = db::get_app(&state.pool, &app_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .and_then(|app| app.last_deploy_sha);
    let (fingerprints, inserted) = ingest_sdk(&state.pool, &app_id, sha.as_deref(), &batch.events)
        .await
        .map_err(ApiError::from_anyhow)?;
    if inserted > 0 {
        let now = crate::telemetry::error_alerts::now_ms();
        let first = batch
            .events
            .first()
            .map(|event| event.timestamp_us)
            .filter(|timestamp| *timestamp > 0)
            .map(|timestamp| timestamp.div_euclid(1000))
            .unwrap_or(now);
        if let Err(err) = crate::telemetry::error_alerts::record_occurrences(
            &state.pool,
            &app_id,
            inserted,
            first,
            first,
            now,
        )
        .await
        {
            tracing::warn!(error = %err, app = %app_id, "error alert record failed");
        }
    }
    Ok(fingerprints)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    async fn test_state() -> (AppState, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-ingest-cap");
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        cfg.work_dir = guard.path().join("work").to_string_lossy().into_owned();
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: config.clone(),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&config),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        (state, guard)
    }

    fn event(message: &str) -> SdkEvent {
        SdkEvent {
            kind: "Error".into(),
            message: message.into(),
            frames: Vec::new(),
            url: String::new(),
            release: String::new(),
            environment: String::new(),
            user_agent: String::new(),
            trace_id: String::new(),
            timestamp_us: 0,
            source: "browser".into(),
        }
    }

    #[tokio::test]
    async fn ingest_rejects_more_than_one_event() {
        let (state, _guard) = test_state().await;
        let batch = SdkIngestBatch {
            project_id: 1,
            key: "k".into(),
            events: vec![event("one"), event("two")],
        };
        let err = ingest(&state, batch)
            .await
            .expect_err("two events must be refused");
        assert!(
            matches!(err, ApiError::BadRequest(_)),
            "unexpected: {err:?}"
        );
    }
}
