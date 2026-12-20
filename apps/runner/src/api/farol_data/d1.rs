//! Farol data plane: D1 (SQLite cells).
//!
//! Typed D1 reads (databases, tables, schemas, rows) plus the curated-write
//! paths. Every call resolves the addressed target through the service gate
//! first, then runs against the target's own storage; writes run inside the
//! audited `attempted`/`ok`/`failed` mutation lifecycle. The raw-SQL engine
//! lives in [`crate::service::data::d1`], shared with the Void compat plane
//! and MCP.

use axum::{
    extract::{Extension, Path, Query, State},
    Json,
};
use serde::Deserialize;

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::data::storage as host_storage;
use crate::service::data as svc;
use crate::AppState;

use super::{D1Databases, DataError, MutationResult, TargetQuery};

/// `POST .../data/d1/{database}/query` body: one SQL statement. Raw queries
/// always need `project:data:write` (there is no per-statement engine time
/// limit, so no read-only path) and are audited.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1QueryBody {
    pub sql: String,
    #[serde(default)]
    pub max_rows: Option<u64>,
}

/// Re-check the addressed environment inside a mutation task, after any
/// spool and right before the backend runs: a teardown that landed after
/// `resolve_scope` must refuse instead of writing into a wiped prefix (or a
/// recreated cell) that the next environment to reuse the label inherits.
/// Fails closed on row absence, app mismatch, or the in-memory teardown
/// mark. Production (no environment) always passes.
/// D1 database names bound in the project's deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn list_databases(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<D1Databases, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let mut databases = svc::list(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(svc::scrub_error)?
        .into_iter()
        .filter(|item| item.kind == "d1")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    databases.sort();
    Ok(D1Databases { databases })
}

/// One D1 table listing. Needs `project:data:read` on the addressed target.
pub async fn d1_tables(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
) -> Result<host_storage::d1::D1Tables, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = svc::segment(database, "database")?;
    svc::d1::d1_tables(state, &resolved.app.id, resolved.env.as_ref(), database)
        .await
        .map_err(svc::scrub_error)
}

/// One D1 table schema. Needs `project:data:read` on the addressed target.
pub async fn d1_schema(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    table: &str,
) -> Result<host_storage::d1::D1TableSchemaRaw, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = svc::segment(database, "database")?;
    let table = svc::segment(table, "table")?;
    svc::d1::d1_schema(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        database,
        table,
    )
    .await
    .map_err(svc::scrub_error)
}

/// One page of D1 rows (clamped to `1..=100` rows). Needs `project:data:read`.
pub async fn d1_rows(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    table: &str,
    body: host_storage::d1::D1RowsBody,
) -> Result<host_storage::d1::D1Rows, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = svc::segment(database, "database")?;
    let table = svc::segment(table, "table")?;
    let query = host_storage::d1::D1RowsQuery {
        table: table.to_string(),
        page: body.page,
        page_size: body.page_size.clamp(1, 100),
        sort: body.sort,
        filters: body.filters,
        search: body.search,
    };
    svc::d1::d1_rows(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        database,
        &query,
    )
    .await
    .map_err(svc::scrub_error)
}

/// One curated D1 write (insert/update/delete). Needs `project:data:write`;
/// the `attempted`/`ok`/`failed` audit lifecycle always completes, even if
/// the handler is dropped mid-flight.
pub async fn d1_write_op(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1WriteBody,
) -> Result<MutationResult, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.d1.write",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = svc::segment(database, "database")?.to_string();
    let table = svc::segment(&body.table, "table")?.to_string();
    let op = body.op.as_str().to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    svc::run_mutation(
        state,
        access,
        "data.d1.write",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            svc::d1::d1_write(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &database,
                &op,
                &table,
                &body.values,
                &body.key,
            )
            .await
            .map_err(svc::scrub_error)?;
            Ok(MutationResult {
                ok: true,
                deleted: 0,
            })
        },
    )
    .await
}

/// Delete 1..=100 D1 rows by key. Needs `project:data:write`; the
/// `attempted`/`ok`/`failed` audit lifecycle always completes, even if the
/// handler is dropped mid-flight.
pub async fn d1_delete_rows(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1DeleteRowsBody,
) -> Result<MutationResult, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.d1.delete_rows",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = svc::segment(database, "database")?.to_string();
    let table = svc::segment(&body.table, "table")?.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    svc::run_mutation(
        state,
        access,
        "data.d1.delete_rows",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let deleted = svc::d1::d1_delete_rows(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &database,
                &table,
                &body.keys,
            )
            .await
            .map_err(svc::scrub_error)?;
            Ok(MutationResult { ok: true, deleted })
        },
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "D1 databases bound in the deployed config", body = D1Databases), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn list_databases_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<D1Databases>, ApiError> {
    list_databases(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    responses((status = 200, description = "D1 tables with row counts", body = host_storage::d1::D1Tables), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn list_tables_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<host_storage::d1::D1Tables>, ApiError> {
    d1_tables(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    responses((status = 200, description = "One D1 table's schema", body = host_storage::d1::D1TableSchemaRaw), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn table_schema_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, table)): Path<(String, String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<host_storage::d1::D1TableSchemaRaw>, ApiError> {
    d1_schema(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &table,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1RowsBody,
    responses((status = 200, description = "One page of D1 rows", body = host_storage::d1::D1Rows), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn table_rows_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, table)): Path<(String, String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1RowsBody>,
) -> Result<Json<host_storage::d1::D1Rows>, ApiError> {
    d1_rows(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &table,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/write",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1WriteBody,
    responses((status = 200, description = "Curated D1 write outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn d1_write_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1WriteBody>,
) -> Result<Json<MutationResult>, ApiError> {
    d1_write_op(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/delete-rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1DeleteRowsBody,
    responses((status = 200, description = "D1 delete-rows outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn d1_delete_rows_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1DeleteRowsBody>,
) -> Result<Json<MutationResult>, ApiError> {
    d1_delete_rows(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/query",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = D1QueryBody,
    responses((status = 200, description = "One raw statement's capped rows", body = host_storage::d1::RawQueryResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn d1_query_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<D1QueryBody>,
) -> Result<Json<host_storage::d1::RawQueryResult>, ApiError> {
    svc::d1::d1_query(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &body.sql,
        body.max_rows,
    )
    .await
    .map(Json)
}

pub(crate) mod mcp {
    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct D1QueryArgs {
        pub project_id: String,
        pub database: String,
        pub sql: String,
        #[serde(default)]
        pub target: Option<String>,
        #[serde(default)]
        pub max_rows: Option<u64>,
    }

    pub async fn d1_query(
        state: &AppState,
        access: &Access,
        args: D1QueryArgs,
    ) -> Result<host_storage::d1::RawQueryResult, ApiError> {
        svc::d1::d1_query(
            state,
            access,
            &args.project_id,
            args.target.as_deref(),
            &args.database,
            &args.sql,
            args.max_rows,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::{durable, r2};
    use super::*;
    use crate::authority;
    use crate::authority::Scope;
    use crate::service::data as svc;
    use crate::service::data::d1::{
        check_dump_size, d1_query, read_error, validate_sql, validate_sql_capped, write_error,
        D1WriteError, D1_EXEC_MAX_SQL,
    };
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    #[test]
    fn single_statements_validate() {
        // Any single statement validates: the gate is the data:write scope,
        // not the text shape.
        for sql in [
            "SELECT * FROM orders",
            "  select id from t where x = 1",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "PRAGMA table_info(t)",
            "EXPLAIN DELETE FROM t",
            "(SELECT 1)",
            "-- a leading comment\nSELECT 1",
        ] {
            assert!(validate_sql(sql).is_ok(), "{sql}");
        }
        // Stacked statements, empty input, and over-long text are rejected
        // outright.
        for sql in ["SELECT 1; SELECT 2", "SELECT 'a;b'", "", "   "] {
            assert!(validate_sql(sql).is_err(), "{sql:?}");
        }
        assert!(validate_sql(&"SELECT 1 ".repeat(4096)).is_err());
    }

    #[test]
    fn write_failures_scrub_runner_internals() {
        // Non-engine chains (paths, node addresses, S3 errors) become the
        // generic store error — never quoted text — while an engine line
        // in the chain quotes back.
        for message in [
            "cello d1 failed: d1 database \"db\" `migrations_dir` escapes the project directory: /data/runner/projects/slug/…",
            "cello d1 failed: read /tmp/noite-void-exec-123-0.sql: no such file",
            "cello d1 failed: reach the database at http://10.0.0.4:8032/runtime/scope: refused",
            "cello d1 failed: s3: NoSuchBucket: my-bucket (bucket not found)",
        ] {
            let outcome = write_error(anyhow::anyhow!("{message}"));
            let D1WriteError::Api(error) = outcome else {
                panic!("runner-internal failure must scrub, got SQL passthrough: {message}");
            };
            assert_eq!(error.to_string(), "data store unavailable", "{message}");
        }
        // An engine line anywhere in the chain quotes back as the SQL failure.
        let tenant =
            host_storage::d1::TenantSqlError::new("D1_ERROR: no such table: t".to_string());
        let outcome = write_error(
            anyhow::Error::new(tenant).context("cello d1 failed: D1_ERROR: no such table: t"),
        );
        let D1WriteError::Sql(line) = outcome else {
            panic!("engine failure must quote back, got scrubbed store error");
        };
        assert_eq!(line, "D1_ERROR: no such table: t");
    }

    /// The real response boundary: status plus the client-visible body text
    /// (what `db execute --remote` prints for the query path).
    fn read_error_body(error: ApiError) -> (StatusCode, String) {
        let response = error.into_response();
        let status = response.status();
        let bytes =
            tokio_test_block_on(axum::body::to_bytes(response.into_body(), 1024)).expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn read_errors_quote_engine_lines_as_400() {
        // The engine's own refusal about the tenant's SQL quotes back as a
        // 400 — the line `db execute --remote` prints — through the same
        // shape both the farol raw query and the Void `/d1/query` proxy
        // return (both map through `read_error` into `into_response`).
        let tenant =
            host_storage::d1::TenantSqlError::new("D1_ERROR: SELEC 1: syntax error".to_string());
        let error =
            anyhow::Error::new(tenant).context("cello d1 failed: D1_ERROR: SELEC 1: syntax error");
        let (status, body) = read_error_body(read_error(error));
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("D1_ERROR: SELEC 1"), "{body}");
        assert!(!body.contains("cello d1 failed"), "{body}");
    }

    #[test]
    fn read_errors_scrub_internals_and_stay_honest_on_missing_tables() {
        // Runner/fleet internals scrub to the generic store error —
        // including S3's own "not found" text, which must not become a 404
        // leak of the bucket or the chain around it.
        for message in [
            "cello d1 failed: d1 database \"db\" `migrations_dir` escapes the project directory: /data/runner/projects/slug/…",
            "cello d1 failed: read /tmp/noite-void-exec-123-0.sql: no such file",
            "cello d1 failed: reach the database at http://10.0.0.4:8032/runtime/scope: refused",
            "cello d1 failed: s3: NoSuchBucket: my-bucket (bucket not found)",
        ] {
            let (status, body) = read_error_body(read_error(anyhow::anyhow!("{message}")));
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{message}");
            assert_eq!(body, "data store unavailable", "{message}");
        }
        // Runner-authored refusals stay honest 404s without paths.
        let (status, body) = read_error_body(read_error(anyhow::anyhow!("unknown table t")));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "unknown table t");
        let (status, body) = read_error_body(read_error(anyhow::anyhow!(
            "no deployed source — push to main first"
        )));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no deployed source — push to main first");
        // A missing-table line that missed the typed carrier still reads as
        // its bare fragment, never the chain around it.
        let (status, body) = read_error_body(read_error(anyhow::anyhow!(
            "cello d1 failed: D1_ERROR: no such table: foo"
        )));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no such table: foo");
    }

    #[test]
    fn query_row_cap_fits_the_byte_budget() {
        let columns = vec!["id".to_string(), "blob".to_string()];
        let rows = vec![
            vec![Some("1".to_string()), Some("x".repeat(100))],
            vec![Some("2".to_string()), Some("y".repeat(100))],
        ];
        let (kept, truncated) = host_storage::d1::fit_query_rows(&columns, rows.clone(), 150);
        assert_eq!(kept.len(), 1);
        assert!(truncated);
        let (kept, truncated) = host_storage::d1::fit_query_rows(&columns, rows, 1_000_000);
        assert_eq!(kept.len(), 2);
        assert!(!truncated);
    }

    #[tokio::test]
    async fn raw_queries_need_data_write() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Every raw statement — even a plain SELECT — needs data:write:
        // Cello has no per-statement engine time limit, so a read-only
        // grant must never reach the executor. Refused before any backend
        // is touched (no cello in tests — the gate must fire first).
        for sql in ["SELECT * FROM orders", "DELETE FROM orders"] {
            let denied = d1_query(&harness.state, &reader, &app.id, None, "DB", sql, None).await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{sql}");
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn mcp_query_shares_the_scope_gate() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // The MCP tool runs the same shared callback: a mutating statement
        // on a read-only grant is refused before any backend is touched.
        let denied = mcp::d1_query(
            &harness.state,
            &reader,
            mcp::D1QueryArgs {
                project_id: app.id.clone(),
                database: "DB".into(),
                sql: "DELETE FROM orders".into(),
                target: None,
                max_rows: None,
            },
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn mcp_query_still_gates_foreign_targets() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        // A target grant naming any other target is 403 before any backend
        // runs — no cello subprocess, no oracle.
        for target in [None, Some(production.clone())] {
            let denied = mcp::d1_query(
                &harness.state,
                &access,
                mcp::D1QueryArgs {
                    project_id: app.id.clone(),
                    database: "DB".into(),
                    sql: "SELECT * FROM orders".into(),
                    target,
                    max_rows: None,
                },
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn preview_inventory_prefers_its_recorded_env_config() {
        // A preview's inventory resolves its own `environment.deployed_config`
        // (written by its last deploy), never production's.
        let (harness, app, _production, preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let prod = serde_json::json!({
            "d1_databases": [{"database_name": "PRODDB"}],
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(prod.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        crate::db::set_environment_deployed_config(
            &harness.state.pool,
            &env.id,
            Some(
                &serde_json::json!({
                    "d1_databases": [{"database_name": "PREVIEWDB"}],
                })
                .to_string(),
            ),
        )
        .await
        .expect("record preview config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview inventory reads its own config");
        assert_eq!(dbs.databases, vec!["PREVIEWDB".to_string()]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn preview_without_a_record_falls_back_to_app_bindings() {
        // A preview deployed before config recording (F3) has no
        // `environment.deployed_config` yet: inventory falls back to the
        // app's deployed config instead of reading empty, until its next
        // deploy records the row.
        let (harness, app, _production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let wrangler = serde_json::json!({
            "d1_databases": [{"database_name": "PRODDB"}],
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(wrangler.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let env =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env read")
                .expect("env row");
        assert!(
            env.deployed_config.is_none(),
            "no record without a preview deploy"
        );
        let dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview inventory falls back");
        assert_eq!(dbs.databases, vec!["PRODDB".to_string()]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn teardown_and_mutation_take_slug_then_env_in_the_same_order() {
        // B1: `Wal::lock` and `Wal::sync().lock` are the same per-slug mutex,
        // so slug-first everywhere is what keeps teardown and mutations from
        // deadlocking. The mutation side below follows the exact `svc::d1_*`
        // sequence (slug, then the env guard); the teardown side follows the
        // exact `guarded_teardown_row`-into-`teardown` sequence (slug guard,
        // then the env lock exclusive). A regression to env-first on either
        // side would hang here, and the timeouts turn that hang into a
        // failure — no wall-clock sleeps, only barriers.
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let slug = app.slug.clone();
        // The two spellings contend at all: holding one blocks the other.
        let held = harness.state.wal.lock(&slug).await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                harness.state.wal.sync().lock(&slug)
            )
            .await
            .is_err(),
            "wal and sync locks must be the same mutex"
        );
        drop(held);
        // Teardown mid-wipe: the env lock held exclusive (the slug guard it
        // also holds is irrelevant here — nothing else runs yet).
        let write = crate::fleet::supervisor::env_mut_lock(&harness.state.procs, &env.id).await;
        let _held_write = write.write_owned().await;
        // The mutation side must pend on the env lock, never sail through:
        // that pending is what serializes it behind the wipe.
        let progress = std::sync::Arc::new(tokio::sync::Notify::new());
        let mutation = tokio::spawn({
            let state = harness.state.clone();
            let (app_id, slug, env_id) = (app.id.clone(), slug.clone(), env.id.clone());
            let progress = progress.clone();
            async move {
                let _sync = state.wal.sync().lock(&slug).await;
                let row = crate::db::get_environment(&state.pool, &env_id)
                    .await
                    .expect("row")
                    .expect("present");
                let _live = svc::live_env_guard(&state.procs, &state.pool, &app_id, Some(&row))
                    .await
                    .expect("guard");
                progress.notify_one();
            }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), progress.notified())
                .await
                .is_err(),
            "mutation must wait for the teardown-held env lock"
        );
        // The wipe ends: the mutation side proceeds.
        drop(_held_write);
        tokio::time::timeout(std::time::Duration::from_secs(10), progress.notified())
            .await
            .expect("mutation side proceeds after the wipe");
        tokio::time::timeout(std::time::Duration::from_secs(10), mutation)
            .await
            .expect("mutation side joins")
            .expect("join");
        harness.finish().await;
    }

    #[tokio::test]
    async fn raw_query_refuses_a_preview_in_teardown() {
        // The guard refuses before any backend runs: a marked environment
        // never reaches `cello d1`.
        let (harness, app, _production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let env =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env read")
                .expect("env row");
        crate::fleet::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let err = d1_query(
            &harness.state,
            &access,
            &app.id,
            Some(preview.as_str()),
            "maindb",
            "SELECT 1",
            None,
        )
        .await
        .expect_err("marked preview refuses");
        assert!(
            matches!(err, ApiError::NotFound(_)),
            "teardown refusal is a 404, got {err:?}"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn inventory_lists_bindings_per_kind() {
        let (harness, app, production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let wrangler = serde_json::json!({
            "d1_databases": [{"database_name": "DB"}],
            "r2_buckets": [{"bucket_name": "files"}],
            "durable_objects": {"bindings": [{"class_name": "Counter", "name": "COUNTER"}]},
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(wrangler.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A project grant lists the production bindings …
        let dbs = list_databases(&harness.state, &access, &app.id, None)
            .await
            .expect("databases");
        assert_eq!(dbs.databases, vec!["DB".to_string()]);
        let buckets = r2::r2_buckets(&harness.state, &access, &app.id, Some(production.as_str()))
            .await
            .expect("buckets");
        assert_eq!(buckets.buckets, vec!["files".to_string()]);
        let classes =
            durable::do_classes(&harness.state, &access, &app.id, Some(production.as_str()))
                .await
                .expect("classes");
        assert_eq!(classes.classes, vec!["Counter".to_string()]);
        // … and naming a preview row lists the same binding names: the
        // inventory is config-level, while rows and objects resolve against
        // the preview's own storage.
        let preview_dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview bindings");
        assert_eq!(preview_dbs.databases, vec!["DB".to_string()]);
        harness.finish().await;
    }

    /// The restore replay gate is the snapshot cap, not the 1 MiB statement
    /// cap: a 2 MiB dump passes a 32 MiB gate (the old `d1_exec` path
    /// refused it) while an over-cap dump still refuses — checked from
    /// metadata, never by buffering the file.
    #[test]
    fn restore_dump_gate_uses_the_snapshot_cap() {
        let dir = std::env::temp_dir();
        let small = dir.join(format!("noite-gate-small-{}.sql", crate::models::new_id()));
        let big = dir.join(format!("noite-gate-big-{}.sql", crate::models::new_id()));
        std::fs::write(&small, "SELECT 1;").expect("small dump");
        std::fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).expect("big dump");
        // The old statement path refused anything past 1 MiB: this is the
        // wall the restore used to hit (BLOCKING 1).
        assert!(validate_sql_capped(&"x".repeat(2 * 1024 * 1024), D1_EXEC_MAX_SQL).is_err());
        // The file gate passes the same bytes under the snapshot cap …
        assert!(check_dump_size(&big, 32 * 1024 * 1024).is_ok());
        assert!(check_dump_size(&small, 32 * 1024 * 1024).is_ok());
        // … refuses past it, refuses empties, and refuses missing files.
        assert!(check_dump_size(&big, 1024 * 1024).is_err());
        std::fs::write(&small, "").expect("empty dump");
        assert!(check_dump_size(&small, 32 * 1024 * 1024).is_err());
        assert!(check_dump_size(&dir.join("noite-gate-missing.sql"), 32 * 1024 * 1024).is_err());
        let _ = std::fs::remove_file(&small);
        let _ = std::fs::remove_file(&big);
    }
}
