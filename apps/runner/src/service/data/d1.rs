//! Tenant D1 storage: tables, schemas, rows, curated writes, row deletes.
//!
//! One implementation behind the D1 REST surface; the error mapping and
//! the preview guards live in [`super`], shared by every data backend.

use std::collections::BTreeMap;

use super::scope::resolve_scope;
use super::{error, live_env_guard, run_mutation, scrub_error, segment};
use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::data::storage::{
    self,
    d1::{D1Rows, D1RowsQuery, D1TableSchemaRaw, D1Tables, RawQueryResult},
};
use crate::models::Environment;
use crate::service::projects::app_or_404;
use crate::AppState;

pub async fn d1_tables(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
) -> Result<D1Tables, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::data::storage::TargetStore { app: &app, env };
    // Serialized per app: materializing the project runs `git checkout -f`
    // on the shared bare repo, and two concurrent checkouts race on its
    // index.lock (one fails with 32603). The same guard a purge holds, so a
    // wipe cannot empty the project out from under a running `cello d1`.
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_tables(&state.config, &state.pool, store, database_id)
        .await
        .map_err(error)
}

pub async fn d1_schema(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    table: &str,
) -> Result<D1TableSchemaRaw, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::data::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_schema(&state.config, &state.pool, store, database_id, table)
        .await
        .map_err(error)
}

pub async fn d1_rows(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    query: &D1RowsQuery,
) -> Result<D1Rows, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::data::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_rows(&state.config, &state.pool, store, database_id, query)
        .await
        .map_err(error)
}

#[allow(clippy::too_many_arguments)]
pub async fn d1_write(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    op: &str,
    table: &str,
    values: &BTreeMap<String, Option<String>>,
    key: &BTreeMap<String, Option<String>>,
) -> Result<(), ApiError> {
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::data::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    // Slug lock first, environment lock second (see `live_env_guard`).
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::d1_write(
        &state.config,
        &state.pool,
        store,
        database_id,
        op,
        table,
        values,
        key,
    )
    .await
    .map_err(error)
}

pub async fn d1_delete_rows(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    table: &str,
    keys: &[BTreeMap<String, Option<String>>],
) -> Result<u64, ApiError> {
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::data::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    // Slug lock first, environment lock second (see `live_env_guard`).
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::d1_delete_rows(&state.config, &state.pool, store, database_id, table, keys)
        .await
        .map_err(error)
}

/// Default raw-query page.
const RAW_QUERY_DEFAULT_ROWS: u64 = 50;
/// Largest raw SQL text the query endpoint accepts.
const MAX_SQL_CHARS: usize = 16_384;
/// Largest SQL text the unwrapped Void `d1/query` proxy accepts: the stock
/// CLI sends `--file` contents inline up to its 100 KiB import threshold,
/// and the proxy must run them as-is. The row/byte caps still bound the page.
pub const VOID_QUERY_MAX_SQL: usize = 100_000;
/// Largest SQL text the whole-file exec path accepts: migration files are
/// capped at 1 MiB at the route edge, and the SQL rides a file (never the
/// argv) so the whole file runs as-is.
pub const D1_EXEC_MAX_SQL: usize = 1024 * 1024;

/// Whether one raw SQL text is a single runnable statement: nonempty,
/// within the char cap, with no statement separator. There is no read-only
/// path — Cello has no per-statement engine time limit, so every raw query
/// needs `project:data:write`. Pure, so the validation stays unit-testable
/// without a store.
pub(crate) fn validate_sql(sql: &str) -> Result<(), ApiError> {
    if sql.len() > MAX_SQL_CHARS {
        return Err(ApiError::bad("sql exceeds the 16 KiB cap"));
    }
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad("empty sql"));
    }
    if trimmed.contains(';') {
        return Err(ApiError::bad("single statement only"));
    }
    Ok(())
}
/// [`validate_sql`] without the single-statement rule and with a
/// caller-chosen SQL cap: the unwrapped Void proxy accepts the CLI's
/// `--file` import threshold, the whole-file exec path the migration file
/// cap. Pure, like the strict version.
pub(crate) fn validate_sql_capped(sql: &str, max_sql: usize) -> Result<(), ApiError> {
    if sql.len() > max_sql {
        return Err(ApiError::bad(format!(
            "sql exceeds the {} cap",
            humansize(max_sql)
        )));
    }
    if sql.trim().is_empty() {
        return Err(ApiError::bad("empty sql"));
    }
    Ok(())
}
/// Short byte-cap label for SQL refusals (`16384` reads as `16 KiB`).
fn humansize(bytes: usize) -> String {
    if bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

/// Run one SQL statement. Always needs `project:data:write`: Cello has no
/// per-statement engine time limit, so there is no read-only path (a
/// recursive CTE behind `SELECT` would run unbounded on a read grant).
/// Single statement, row- and byte-capped, with the `attempted`/`ok`/`failed`
/// audit lifecycle. Shared by REST and MCP.
pub async fn d1_query(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<RawQueryResult, ApiError> {
    validate_sql(sql)?;
    d1_raw(
        state,
        access,
        D1Access {
            project,
            target,
            scope: Scope::ProjectDataWrite,
            action: "data.d1.query",
        },
        database,
        sql,
        max_rows,
    )
    .await
}

/// One D1 call's gate: the project (and optional preview target) it
/// addresses, the scope it needs, and the audit action it logs under.
/// Callers with different contracts (the farol data plane, the Void remote
/// plane) share the engine below but never each other's gate. One struct
/// instead of four parameters, so the engine stays under the argument
/// lint without an exception.
pub struct D1Access<'a> {
    pub project: &'a str,
    pub target: Option<&'a str>,
    pub scope: Scope,
    pub action: &'static str,
}
/// The [`d1_query`] engine with a caller-chosen gate and without the
/// single-statement rule: the migration status reads run on a read scope,
/// and the Void `d1/query` proxy runs whatever the CLI sends
/// (multi-statement included, like the platform, which forwards to D1 REST
/// batching) through [`d1_raw_unwrapped`], which never rewrites the SQL.
/// The write-scope warning above still applies — callers pick the narrowest
/// scope their contract allows, and Cello still has no per-statement
/// deadline, so only the lane and the row/byte caps bound a runaway query.
pub async fn d1_raw(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<RawQueryResult, ApiError> {
    d1_raw_inner(
        state,
        access,
        gate,
        database,
        sql,
        max_rows,
        MAX_SQL_CHARS,
        true,
    )
    .await
}
/// The [`d1_raw`] engine without the `SELECT`-wrapping rewrite: the Void
/// `d1/query` proxy runs the CLI's SQL exactly as sent (trailing
/// semicolons, multi-statement input and trailing comments all execute
/// as-is). The SQL cap is the CLI's own `--file` import threshold, and the
/// row/byte caps still bound the page with `truncated` set on any cut.
pub async fn d1_raw_unwrapped(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<RawQueryResult, ApiError> {
    d1_raw_inner(
        state,
        access,
        gate,
        database,
        sql,
        max_rows,
        VOID_QUERY_MAX_SQL,
        false,
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn d1_raw_inner(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
    max_sql: usize,
    wrap: bool,
) -> Result<RawQueryResult, ApiError> {
    validate_sql_capped(sql, max_sql)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    // A write-scope raw query is a source writer; the migration status reads
    // that share this engine run on a read scope and stay available.
    if gate.scope == Scope::ProjectDataWrite {
        crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    }
    let database = segment(database, "database")?.to_string();
    let sql = sql.to_string();
    let limit = max_rows
        .unwrap_or(RAW_QUERY_DEFAULT_ROWS)
        .clamp(1, storage::RAW_QUERY_MAX_ROWS as u64) as usize;
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            // Slug lock first, environment lock second (see
            // `live_env_guard`): the same order teardown uses. The sync
            // guard also serializes the per-target project materialization
            // against the backend `d1_*` calls (two concurrent checkouts race on
            // the mirror's index.lock).
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            let store = storage::TargetStore {
                app: &task_app,
                env: task_env.as_ref(),
            };
            if wrap {
                storage::d1_query_raw(
                    &task_state.config,
                    &task_state.pool,
                    store,
                    &database,
                    &sql,
                    limit,
                )
                .await
                .map_err(read_error)
            } else {
                storage::d1_query_raw_unwrapped(
                    &task_state.config,
                    &task_state.pool,
                    store,
                    &database,
                    &sql,
                    limit,
                )
                .await
                .map_err(read_error)
            }
        },
    )
    .await
}
/// A D1 write outcome for paths that must report tenant-SQL failures
/// honestly (the migration apply): infra failures stay scrubbed [`ApiError`]s,
/// while a tenant-SQL failure carries Cello's pre-scrubbed first stderr line
/// (bucket redacted at the source, see [`storage::d1::TenantSqlError`]).
/// The message is the tenant's own engine error about the tenant's own SQL —
/// the same line the platform echoes — never runner internals.
pub enum D1WriteError {
    Api(ApiError),
    Sql(String),
}

impl From<ApiError> for D1WriteError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl D1WriteError {
    /// Conservative mapping for callers that cannot quote SQL failures (their
    /// statements are runner-authored, so any failure is infra): the scrubbed
    /// store error, like every other backend failure.
    pub fn into_api(self) -> ApiError {
        match self {
            Self::Api(error) => error,
            Self::Sql(_) => ApiError::internal("data store unavailable"),
        }
    }
}

/// Read-path error mapping: the engine's own refusal about the tenant's SQL
/// quotes back as a 400 (bad SQL stays the tenant's to fix — `db execute
/// --remote` prints the line). Runner-authored short refusals (`unknown
/// table`, the missing source) stay honest 404s, and a missing-table engine
/// line that missed the typed carrier still reads as its bare fragment,
/// never the chain. Everything else (config paths, the spool file, node
/// addresses, S3 and lease errors — including S3's own "not found" text)
/// scrubs to the generic store error instead of leaking the whole chain
/// through a `not_found` match. The full chain stays in the runner log.
pub(crate) fn read_error(error: anyhow::Error) -> ApiError {
    if let Some(line) = storage::tenant_sql_message(&error) {
        return ApiError::bad(line);
    }
    // A declared database whose cell was never opened is "no tables yet",
    // not a failed read: an honest 404 the status path renders as an empty
    // applied set (and the query proxy passes through as-is).
    if storage::d1::unopened_database(&error) {
        return ApiError::not_found("database has not been opened yet");
    }
    let msg = format!("{error:#}");
    // The table name here is the tenant's own input (or the engine's own
    // fragment below it), never a path — but cap both before echoing.
    if msg.starts_with("unknown table") {
        let mut honest = msg;
        honest.truncate(200);
        return ApiError::not_found(honest);
    }
    if let Some(index) = msg.find("no such table") {
        let mut fragment = msg[index..].to_string();
        fragment.truncate(200);
        return ApiError::not_found(fragment);
    }
    if msg.contains("no deployed source") {
        return ApiError::not_found("no deployed source — push to main first");
    }
    scrub_error(ApiError::internal(msg))
}

/// The tenant-safe half of a raw Cello failure: the pre-scrubbed engine line
/// when the chain carries one, so migration failures read as the constraint
/// or syntax error they are. Anything else is a runner/fleet internal
/// (config paths, spool file, node addresses, S3 and lease errors) and
/// becomes the generic store error, so a bucket or address in the chain
/// cannot reach the tenant. The full chain stays in the runner log.
pub(crate) fn write_error(error: anyhow::Error) -> D1WriteError {
    if let Some(line) = storage::tenant_sql_message(&error) {
        return D1WriteError::Sql(line);
    }
    D1WriteError::Api(scrub_error(ApiError::internal(format!("{error:#}"))))
}

/// Run several independent statements in one `cello d1 execute --batch`
/// call: one subprocess and one transaction. The Void migration apply runs
/// one migration file per call, so a failed file applies nothing (the
/// worker's `db.batch()` has the same per-file atomicity). Lane, locks and
/// audit are the same as [`d1_raw`]; the scope and action are the caller's.
pub async fn d1_batch(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    stmts: Vec<String>,
) -> Result<(), D1WriteError> {
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            storage::d1_exec_batch_raw(
                &task_state.config,
                &task_state.pool,
                storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &stmts,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}

/// Run whole SQL as-is in one `cello d1 execute --file` call: the worker's
/// `db.exec()` fallback for compound bodies the splitter cannot divide
/// (trigger bodies hide inner semicolons, so the batch path's
/// single-statement prepare refuses them). The SQL rides a file, never the
/// argv. Lane, locks and audit are the same as [`d1_batch`]; the scope and
/// action are the caller's.
pub async fn d1_exec(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
) -> Result<(), D1WriteError> {
    validate_sql_capped(sql, D1_EXEC_MAX_SQL)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let sql = sql.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            storage::d1_exec_sql_raw(
                &task_state.config,
                &task_state.pool,
                storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &sql,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}
/// Replay one dump file as-is in one `cello d1 execute --file` call: the
/// snapshot-restore lane. Unlike [`d1_exec`] this is bounded by the
/// snapshot byte cap, not the 1 MiB statement cap — a restorable dump is
/// routinely bigger than one statement. The cap is checked from the file
/// size before any backend runs, and the dump streams spool-to-spool
/// without ever buffering whole in memory. The existing tables are dropped
/// first (inside the same slug lock and mutation lane), so the dump's own
/// `CREATE TABLE` statements land on an empty database. Lane, locks and
/// audit are the same as [`d1_exec`]; the scope and action are the caller's.
pub async fn d1_exec_dump_file(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    dump: &std::path::Path,
    max_bytes: u64,
) -> Result<(), D1WriteError> {
    check_dump_size(dump, max_bytes)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let dump = dump.to_path_buf();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            storage::d1_restore_dump_file(
                &task_state.config,
                &task_state.pool,
                storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &dump,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}

/// Pure size gate for dump files: metadata only, never a read, so a dump
/// past the snapshot cap refuses before any backend (or buffer) runs.
/// Empty dumps refuse too — there is nothing to replay.
pub(crate) fn check_dump_size(dump: &std::path::Path, max_bytes: u64) -> Result<(), D1WriteError> {
    let len = std::fs::metadata(dump).map(|m| m.len()).map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "restore dump unreadable");
        D1WriteError::Api(ApiError::internal("internal error"))
    })?;
    if len == 0 {
        return Err(ApiError::bad("snapshot dump is empty").into());
    }
    if len > max_bytes {
        return Err(ApiError::bad("snapshot too large to restore; slim the database first").into());
    }
    Ok(())
}

/// Export one D1 to a dump file inside the mutation lane with the slug lock
/// held: the pre-apply snapshot reads the tenant's own database through the
/// same checkout serialization and per-owner lane as every other D1 call,
/// so it cannot race a concurrent data-plane checkout or run unbounded
/// beside other applies.
pub async fn d1_export_snapshot(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    out: &std::path::Path,
) -> Result<(), ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    let database = segment(database, "database")?.to_string();
    let out = out.to_path_buf();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            storage::d1_export_dump(
                &task_state.config,
                &task_state.pool,
                storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &out,
            )
            .await
            .map_err(error)
            .map_err(scrub_error)
        },
    )
    .await
}
