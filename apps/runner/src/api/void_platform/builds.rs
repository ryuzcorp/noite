//! Void build listing and logs: `void build logs [build] [--follow]`.
//!
//! Wire (stock `void` 1.17.1):
//! - `GET /projects/:id/builds?limit` → `{builds: [{id, status, executor,
//!   commit_sha, branch, exit_code, error, logs_url, created_at, started_at,
//!   completed_at}]}` (newest first, `limit` default 20, capped 100).
//! - `GET /projects/:id/builds/:buildId/logs?since` → `{lines: [{seq, line,
//!   stream, ts}], lastSeq, status, terminal, logsComplete, external}`.
//!
//! Backed by Noite's `project_build` rows (git-sourced draft build checks).
//! Upload-only Void projects have no managed builds: the list is `{builds:
//! []}` so `void build logs` prints "No builds found", and a build id reads
//! 404. Noite's status vocabulary maps to Void's: `queued`→`queued`,
//! `running`→`building`, `success`→`complete`, `failed`→`failed`,
//! `stale`→`cancelled`; terminal statuses are `complete`/`failed`/`cancelled`.
//! Log bytes are the row's bounded tail; lines are split on newlines and
//! numbered from 1, `since` excludes seqs at or below the cursor, and a
//! terminal row's final log is complete (`logsComplete: true`).

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Scope},
    models, AppState,
};

use super::{drive::is_void_project, err, projects::app_scoped};

#[derive(Deserialize)]
pub(crate) struct BuildsQuery {
    limit: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct BuildLogsQuery {
    since: Option<String>,
}

/// Lean project build row for the summary list (never selects `log`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct ProjectBuildRow {
    pub id: String,
    pub source_ref: String,
    pub sha: String,
    pub status: String,
    pub error: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

/// Void status word for a `project_build.status`.
pub(crate) fn void_build_status(status: &str) -> &'static str {
    match status {
        "queued" => "queued",
        "running" => "building",
        "success" => "complete",
        "failed" => "failed",
        "stale" => "cancelled",
        _ => "failed",
    }
}

/// Whether a Void build status is terminal.
pub(crate) fn void_build_terminal(status: &str) -> bool {
    matches!(status, "complete" | "failed" | "cancelled")
}

/// `limit` query parse matching upstream: absent/non-positive/non-finite
/// reads as 20, values above 100 cap at 100.
fn parse_build_limit(raw: Option<&str>) -> i64 {
    let parsed = raw.and_then(|v| v.trim().parse::<f64>().ok());
    match parsed {
        Some(n) if n.is_finite() && n > 0.0 => (n.trunc() as i64).clamp(1, 100),
        _ => 20,
    }
}

/// Shared read helper: recent builds for one project (newest first). Used by
/// both the Void project surface and operator build endpoints.
pub(crate) async fn project_builds(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    limit: i64,
) -> sqlx::Result<Vec<ProjectBuildRow>> {
    sqlx::query_as::<_, ProjectBuildRow>(
        "SELECT id, source_ref, sha, status, error, created_at, started_at, finished_at \
         FROM project_build WHERE project_id = ? \
         ORDER BY created_at DESC, id DESC LIMIT ?",
    )
    .bind(project_id)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await
}

/// One list row as the CLI's `BuildSummary` (snake_case wire keys).
pub(crate) fn build_summary(row: &ProjectBuildRow) -> Value {
    let status = void_build_status(&row.status);
    let exit_code = match row.status.as_str() {
        "success" => Some(0),
        "failed" => Some(1),
        _ => None,
    };
    json!({
        "id": row.id,
        "status": status,
        "executor": "container",
        "commit_sha": row.sha,
        "branch": row.source_ref,
        "exit_code": exit_code,
        "error": row.error,
        "logs_url": Value::Null,
        "created_at": row.created_at,
        "started_at": row.started_at,
        "completed_at": row.finished_at,
    })
}

/// Best available millisecond timestamp for a line in an un-timestamped
/// aggregate build log.
fn build_time_ms(row: &crate::deploy::builds::BuildRow) -> i64 {
    row.finished_at
        .as_deref()
        .and_then(models::parse_time)
        .or_else(|| row.started_at.as_deref().and_then(models::parse_time))
        .or_else(|| models::parse_time(&row.updated_at))
        .or_else(|| models::parse_time(&row.created_at))
        .map(|t| t.timestamp_millis())
        .unwrap_or(0)
}

/// Classify a build output line's stream. Noite's stored build log is one
/// text tail, so error-looking lines read as stderr and everything else as
/// stdout.
fn line_stream(line: &str) -> &'static str {
    let trimmed = line.trim_start();
    if trimmed.starts_with("ERROR")
        || trimmed.starts_with("Error")
        || trimmed.starts_with("error")
        || trimmed.starts_with("FATAL")
    {
        "stderr"
    } else {
        "stdout"
    }
}

/// Shared read helper: one build's log page for a project. Returns `None`
/// when the build is unknown or belongs to another project (404 to
/// callers). `since` is an exclusive seq cursor.
pub(crate) async fn build_logs_page(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    build_id: &str,
    since: i64,
) -> sqlx::Result<Option<Value>> {
    let Some(row) = crate::deploy::builds::get(pool, project_id, build_id).await? else {
        return Ok(None);
    };
    let status = void_build_status(&row.status);
    let terminal = void_build_terminal(status);
    let ts = build_time_ms(&row);
    let lines: Vec<&str> = row.log.lines().collect();
    let base = row.log_seq_base.max(0);
    let total = lines.len() as i64;
    let since = since.max(0);
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let seq = base + (idx as i64) + 1;
        if seq <= since {
            continue;
        }
        out.push(json!({
            "seq": seq,
            "line": line,
            "stream": line_stream(line),
            "ts": ts,
        }));
    }
    Ok(Some(json!({
        "lines": out,
        "lastSeq": since.max(base + total),
        "status": status,
        "terminal": terminal,
        // A truncated tail dropped head lines, so the final log cannot be
        // proven complete. `void build logs -f` treats `false` as "keep
        // draining" and polls until the CLI's 2-minute timeout on a truncated
        // terminal build; that tradeoff is deliberate — reporting `true`
        // would silently accept a log missing its dropped head lines, while
        // one-shot `void build logs` (no `-f`) still prints the retained tail
        // and the complete build status.
        "logsComplete": terminal && row.log_truncated == 0,
        "external": Value::Null,
    })))
}

pub async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<BuildsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let limit = parse_build_limit(query.limit.as_deref());
    // Upload-only Void projects have no managed (git) builds.
    match is_void_project(&state.pool, &app.id).await {
        Ok(true) => return (StatusCode::OK, Json(json!({"builds": []}))).into_response(),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(error = %e, "void build list project marker read failed");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "build store unavailable".into(),
            );
        }
    }
    let rows = match project_builds(&state.pool, &app.id, limit).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "void build list read failed");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "build store unavailable".into(),
            );
        }
    };
    let builds: Vec<Value> = rows.iter().map(build_summary).collect();
    (StatusCode::OK, Json(json!({"builds": builds}))).into_response()
}

pub async fn logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, build_id)): Path<(String, String)>,
    Query(query): Query<BuildLogsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    match is_void_project(&state.pool, &app.id).await {
        Ok(true) => {
            return err(StatusCode::NOT_FOUND, "not_found", "build not found".into());
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(error = %e, "void build logs project marker read failed");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "build log store unavailable".into(),
            );
        }
    }
    let since = query
        .since
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    match build_logs_page(&state.pool, &app.id, build_id.trim(), since).await {
        Ok(Some(page)) => (StatusCode::OK, Json(page)).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "not_found", "build not found".into()),
        Err(e) => {
            tracing::warn!(error = %e, "void build logs read failed");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "build log store unavailable".into(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping_and_terminals() {
        assert_eq!(void_build_status("queued"), "queued");
        assert_eq!(void_build_status("running"), "building");
        assert_eq!(void_build_status("success"), "complete");
        assert_eq!(void_build_status("failed"), "failed");
        assert_eq!(void_build_status("stale"), "cancelled");
        assert!(!void_build_terminal("queued"));
        assert!(!void_build_terminal("building"));
        assert!(void_build_terminal("complete"));
        assert!(void_build_terminal("failed"));
        assert!(void_build_terminal("cancelled"));
    }

    #[test]
    fn limit_parsing_matches_upstream() {
        assert_eq!(parse_build_limit(None), 20);
        assert_eq!(parse_build_limit(Some("oops")), 20);
        assert_eq!(parse_build_limit(Some("0")), 20);
        assert_eq!(parse_build_limit(Some("5")), 5);
        assert_eq!(parse_build_limit(Some("999")), 100);
    }

    #[tokio::test]
    async fn build_page_cursors_and_line_streams() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("schema");
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_1', 'demo', 'demo', 'demo.localhost', 'g', 'b', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .expect("app");
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, error, log, log_truncated, \
              created_at, updated_at, started_at, finished_at) \
             VALUES ('bld_1', 'app_1', 'refs/drafts/d1', 'abc123', '', 'success', NULL, \
                     'line one\nERROR boom\nline three\n', 0, ?, ?, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .expect("build");
        let summary = build_summary(
            &project_builds(&pool, "app_1", 20)
                .await
                .expect("list")
                .into_iter()
                .next()
                .expect("row"),
        );
        assert_eq!(summary["status"], "complete");
        assert_eq!(summary["executor"], "container");
        assert_eq!(summary["commit_sha"], "abc123");
        assert_eq!(summary["exit_code"], 0);
        let page = build_logs_page(&pool, "app_1", "bld_1", 0)
            .await
            .expect("logs")
            .expect("present");
        assert_eq!(page["status"], "complete");
        assert_eq!(page["terminal"], true);
        assert_eq!(page["logsComplete"], true);
        assert_eq!(page["external"], Value::Null);
        assert_eq!(page["lines"].as_array().unwrap().len(), 3);
        assert_eq!(page["lines"][1]["seq"], 2);
        assert_eq!(page["lines"][1]["stream"], "stderr");
        assert_eq!(page["lastSeq"], 3);
        let page2 = build_logs_page(&pool, "app_1", "bld_1", 2)
            .await
            .expect("logs")
            .expect("present");
        assert_eq!(page2["lines"].as_array().unwrap().len(), 1);
        assert_eq!(page2["lines"][0]["seq"], 3);
        assert_eq!(page2["lastSeq"], 3);
        // A truncated tail keeps stable seq numbering from its stored base
        // and never claims complete logs.
        sqlx::query(
            "UPDATE project_build SET log_truncated = 1, log_seq_base = 5, log = ? \
             WHERE id = 'bld_1'",
        )
        .bind("four\nfive\n")
        .execute(&pool)
        .await
        .expect("truncate");
        let page3 = build_logs_page(&pool, "app_1", "bld_1", 5)
            .await
            .expect("logs")
            .expect("present");
        assert_eq!(page3["logsComplete"], false);
        let lines3 = page3["lines"].as_array().unwrap();
        assert_eq!(lines3.len(), 2);
        assert_eq!(lines3[0]["seq"], 6);
        assert_eq!(lines3[0]["line"], "four");
        assert_eq!(lines3[1]["seq"], 7);
        assert_eq!(page3["lastSeq"], 7);
        assert!(build_logs_page(&pool, "other", "bld_1", 0)
            .await
            .expect("logs")
            .is_none());
        let _ = now;
    }

    struct TestState {
        state: AppState,
    }

    async fn test_state() -> TestState {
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
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-builds-test-{}", models::new_id()))
            .to_string_lossy()
            .into_owned();
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: std::sync::Arc::new(cfg),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&crate::config::config_for_tests()),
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
        };
        let now = chrono::Utc::now().to_rfc3339();
        for (id, slug) in [("app_1", "demo"), ("app_2", "other")] {
            sqlx::query(
                "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'g', 'b', ?, ?)",
            )
            .bind(id)
            .bind(slug)
            .bind(slug)
            .bind(format!("{slug}.localhost"))
            .bind(&now)
            .bind(&now)
            .execute(&state.pool)
            .await
            .expect("app");
        }
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, error, log, log_truncated, \
              created_at, updated_at, started_at, finished_at) \
             VALUES ('bld_1', 'app_1', 'refs/drafts/d1', 'abc123', '', 'running', NULL, \
                     'one\n', 0, ?, ?, ?, NULL)",
        )
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("build");
        TestState { state }
    }

    async fn mint(state: &AppState, project: &str) -> String {
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES ('p1', ?)")
            .bind(&now)
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &crate::authority::NewGrant {
                principal_id: "p1".to_string(),
                label: "test".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: crate::authority::Resource::Project {
                    project_id: project.to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        bearer
    }

    fn router(state: &AppState) -> axum::Router {
        super::super::router(state).with_state(state.clone())
    }

    async fn get_json(app: axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let mut builder = axum::http::Request::builder().method("GET").uri(uri);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = app
            .oneshot(builder.body(axum::body::Body::empty()).expect("request"))
            .await
            .expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn builds_routes_shape_and_authz() {
        let TestState { state } = test_state().await;
        let bearer = mint(&state, "app_1").await;
        let (status, body) =
            get_json(router(&state), "/projects/app_1/builds", Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["builds"][0]["id"], "bld_1");
        assert_eq!(body["builds"][0]["status"], "building");
        assert_eq!(body["builds"][0]["branch"], "refs/drafts/d1");
        let (status, body) = get_json(
            router(&state),
            "/projects/app_1/builds/bld_1/logs?since=0",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["terminal"], false);
        assert_eq!(body["lines"][0]["line"], "one");
        assert_eq!(body["lastSeq"], 1);
        // Unknown build id is a 404 envelope; foreign project is a 403 scope
        // refusal before existence.
        let (status, _) = get_json(
            router(&state),
            "/projects/app_1/builds/no-such/logs",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = get_json(router(&state), "/projects/app_2/builds", Some(&bearer)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = get_json(
            router(&state),
            "/projects/app_2/builds/bld_1/logs",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = get_json(router(&state), "/projects/app_1/builds", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Upload-only Void project reads no managed builds.
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES ('app_1', ?)")
            .bind(&now)
            .execute(&state.pool)
            .await
            .expect("void project");
        let (status, body) =
            get_json(router(&state), "/projects/app_1/builds", Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["builds"], json!([]));
        let (status, _) = get_json(
            router(&state),
            "/projects/app_1/builds/bld_1/logs",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn logs_merge_dedupes_sources_and_suppresses_covered_edge_errors() {
        let TestState { mut state } = test_state().await;
        sqlx::raw_sql("ATTACH DATABASE ':memory:' AS metrics")
            .execute(&state.pool)
            .await
            .expect("attach metrics");
        sqlx::raw_sql(include_str!("../../../schema.metrics.sql"))
            .execute(&state.pool)
            .await
            .expect("metrics schema");
        let now_us = chrono::Utc::now().timestamp_micros();
        let now_ms = now_us / 1000;
        // Journal has the fleet startup line + a stored-info debug line + a
        // plain line; OTel duplicates the startup at the same (ts, body) and
        // adds its own line; the live tail duplicates the startup and adds a
        // fresh line.
        for (ts_us, level, body) in [
            (now_us, "info", "cello listening"),
            (now_us + 1, "info", "INFO cell_console: DEBUG dbgline"),
            (now_us + 2, "info", "hello"),
        ] {
            sqlx::query(
                "INSERT INTO metrics.app_log_journal \
                 (app_id, environment_id, ts_us, stream, level, body) \
                 VALUES ('app_1', '', ?, 'stdout', ?, ?)",
            )
            .bind(ts_us)
            .bind(level)
            .bind(body)
            .execute(&state.pool)
            .await
            .expect("journal row");
        }
        for (ts_us, body) in [(now_us, "cello listening"), (now_us + 10, "otel only")] {
            sqlx::query(
                "INSERT INTO metrics.app_log \
                 (app_id, environment_id, ts_us, body) VALUES ('app_1', '', ?, ?)",
            )
            .bind(ts_us)
            .bind(body)
            .execute(&state.pool)
            .await
            .expect("otel row");
        }
        crate::telemetry::logs::append(&state.logs, "demo", "cello listening".into()).await;
        crate::telemetry::logs::append(&state.logs, "demo", "fresh tail".into()).await;
        // One throw produces two app_error_event rows sharing the trace id
        // (framework + logged throw), covering the edge 500 on /boom.
        for (fingerprint, kind) in [("f1", "Error"), ("f2", "Error")] {
            sqlx::query(
                "INSERT INTO metrics.app_error_event \
                 (app_id, environment_id, fingerprint, ts_us, trace_id, kind, message, \
                  method, path, http_status) \
                 VALUES ('app_1', '', ?, ?, 't1', ?, 'boom', 'GET', '/boom', 500)",
            )
            .bind(fingerprint)
            .bind(now_us + 20)
            .bind(kind)
            .execute(&state.pool)
            .await
            .expect("error event");
        }
        let log = std::env::temp_dir().join(format!("void-logs-test-{}.log", models::new_id()));
        let now_sec = now_ms as f64 / 1000.0;
        let line = |path: &str| {
            serde_json::json!({
                "ts": now_sec, "status": 500, "duration": 0.01, "size": 10,
                "request": {"host": "demo.localhost", "method": "GET", "uri": path},
            })
            .to_string()
                + "\n"
        };
        std::fs::write(&log, [line("/boom"), line("/other")].concat()).expect("access log");
        let mut cfg = (*state.config).clone();
        cfg.caddy_access_log = log.display().to_string();
        state.config = std::sync::Arc::new(cfg);
        let bearer = mint(&state, "app_1").await;

        let (status, body) = get_json(router(&state), "/projects/app_1/logs", Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["data"].as_array().expect("data");
        let texts: Vec<String> = entries
            .iter()
            .flat_map(|e| {
                e["logs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l["message"][0].as_str().map(str::to_string))
            })
            .collect();
        assert_eq!(
            texts.iter().filter(|t| *t == "cello listening").count(),
            1,
            "journal/OTel/tail overlap renders once: {entries:?}"
        );
        assert!(texts.iter().any(|t| t == "otel only"), "{entries:?}");
        assert!(texts.iter().any(|t| t == "fresh tail"), "{entries:?}");
        assert!(texts.iter().any(|t| t == "hello"), "{entries:?}");

        let (status, body) = get_json(
            router(&state),
            "/projects/app_1/logs?level=debug",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let debug_texts: Vec<String> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|e| {
                e["logs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l["message"][0].as_str().map(str::to_string))
            })
            .collect();
        assert_eq!(debug_texts, vec!["INFO cell_console: DEBUG dbgline"]);

        let (status, body) = get_json(
            router(&state),
            "/projects/app_1/logs?level=error",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let errors = body["data"].as_array().expect("error data");
        let exceptions: Vec<&Value> = errors
            .iter()
            .filter(|e| !e["exceptions"].as_array().unwrap().is_empty())
            .collect();
        assert_eq!(exceptions.len(), 1, "same-trace rows collapse: {errors:?}");
        let edge_urls: Vec<&str> = errors
            .iter()
            .filter(|e| e["exceptions"].as_array().unwrap().is_empty())
            .filter_map(|e| e["url"].as_str())
            .collect();
        assert_eq!(
            edge_urls,
            vec!["/other"],
            "covered /boom edge suppressed: {errors:?}"
        );

        // Multiset suppression: three same-tuple hits + one kept exception
        // suppresses only the nearest one, leaving two bare edge entries.
        std::fs::write(&log, [line("/boom"), line("/boom"), line("/boom")].concat())
            .expect("three-hit access log");
        let (status, body) = get_json(
            router(&state),
            "/projects/app_1/logs?level=error",
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let errors = body["data"].as_array().expect("error data");
        let exceptions = errors
            .iter()
            .filter(|e| !e["exceptions"].as_array().unwrap().is_empty())
            .count();
        let edge_boom = errors
            .iter()
            .filter(|e| e["exceptions"].as_array().unwrap().is_empty())
            .filter(|e| e["url"].as_str() == Some("/boom"))
            .count();
        assert_eq!(exceptions, 1, "one kept exception: {errors:?}");
        assert_eq!(edge_boom, 2, "three hits minus one covered: {errors:?}");
        let _ = std::fs::remove_file(&log);
    }
}
