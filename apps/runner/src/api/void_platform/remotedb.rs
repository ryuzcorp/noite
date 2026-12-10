//! Void remote data plane (`--remote`): out-of-band D1 migrations and the
//! `d1/query` proxy, over the same Cello D1 apply path the deploy uses.
//!
//! Wire (stock `void` 1.13.1, `platform/packages/api` + `runtime/proxy`):
//!
//! - `GET /projects/:id/migrations?dialect=` → `{applied: [{name,
//!   applied_at}]}`. `dialect` must be `sqlite` (or absent); `postgresql`
//!   and `mysql` fail the deploy too, so status refuses them the same way
//!   instead of reading the wrong database. Anything else is a 400.
//! - `POST /projects/:id/migrations/apply {migrations: [{name, sql}],
//!   executionPlans?}` → `{ok, applied[], skipped[]}` (or `{ok: false,
//!   error, applied, skipped, failed?}`): pending files apply in order,
//!   each in one `cello d1 execute --batch` transaction with its tracking
//!   row — the same per-file atomicity the worker's `db.batch()` has.
//!   Compound bodies the splitter cannot divide (trigger bodies) run whole
//!   through one `cello d1 execute --file`, like the worker's `db.exec()`
//!   fallback, with the tracking insert following separately.
//! - `POST /projects/:id/migrations/rename {renames: [{from, to}]}` →
//!   `{ok: true}` (or `{ok: false, error, committed?}`): the tracking-table
//!   rename the CLI needs after renaming local files.
//! - `POST {proxyUrl}/d1/query {projectId, binding, sql, params?, method?}`
//!   → `{results, success, meta}` (`first`/`raw`/`run` shapes like the
//!   platform proxy). `proxyUrl` is the discovery `proxyUrl` — the same
//!   origin as `apiUrl`, never a per-request Host.
//!
//! Every route checks the grant against the addressed project before any
//! existence lookup, audits mutations, bounds bodies and result sizes, and
//! refuses loudly instead of silently ignoring input:
//!
//! - Status reads need `project:read`; apply/rename ride the deploy gate
//!   (`project:deploy`, the same gate that runs migrations at deploy
//!   time); `d1/query` and the migration writes it performs need
//!   `project:data:write` — Cello has no per-statement engine time limit,
//!   so there is no read-only raw path (the farol data plane's rule).
//! - The binding resolves through the deployed config's `d1_databases`
//!   (`binding` → `database_name`), like the deploy does; an unknown
//!   binding is a 404, never another database.
//! - Apply runs the platform's destructive-migration gate
//!   (`DROP`/`TRUNCATE`/`ALTER ... RENAME`/unbounded writes need the
//!   standalone `-- void:allow-destructive` pragma line) and snapshots the
//!   production D1 to `fleets/<slug>/snapshots/pre-<apply_id>/` before
//!   touching anything, like the deploy's pre-migration snapshot (pruned to
//!   the same retention bound afterwards). A snapshot failure fails the
//!   apply with nothing applied.
//! - The tracking tables are the worker's own: `_void_migrations` (with the
//!   legacy `_migrations` upgraded on apply/rename exactly like the
//!   worker's `upgradeTrackingTable`), so deploy-time and out-of-band
//!   applies share one applied set and never re-apply each other's files.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api::farol_data,
    authority::{Access, Scope},
    host::{
        deploy, s3,
        storage::{self as host_storage},
        void_migrate,
    },
    models, AppState,
};

use super::projects::app_scoped;

/// Largest apply batch the endpoint accepts: every entry is validated and
/// split before Cello ever sees it, and the router's body cap bounds the
/// total SQL anyway.
const MAX_MIGRATIONS_PER_APPLY: usize = 1000;
/// Largest single migration file the endpoint accepts (the `cello d1`
/// batch stdin cap is 32 MiB; this stays far below it and the 8 MiB body
/// cap).
const MAX_MIGRATION_SQL_BYTES: usize = 1024 * 1024;
/// Largest rename batch the endpoint accepts.
const MAX_RENAMES_PER_BATCH: usize = 1000;
/// One tracking-table page per read: the applied scan pages `ORDER BY name`
/// until the engine reports no cut, so any applied count reads whole
/// instead of silently dropping names past the page.
const TRACKING_PAGE_ROWS: u64 = 100;
/// Rows one unwrapped `d1/query` call returns at most: the CLI sends whole
/// `--file` contents and the engine has no per-statement deadline, so the
/// page cuts with `meta.truncated` set, like the farol plane.
const VOID_QUERY_MAX_ROWS: u64 = 100;

/// Per-app apply/rename serialization: one in-flight apply or rename per
/// app, so two racing applies cannot double-run legacy files and a rename
/// cannot move a name mid-apply. The mutex is taken for the whole handler
/// (never while the slug lock is held — that lock is taken per D1 call
/// inside, never outside), so there is no lock-order inversion.
static APPLY_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
async fn app_serial(app_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let mut locks = APPLY_LOCKS.lock().expect("apply locks");
    locks
        .entry(app_id.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}
/// `cello d1` positional: the database names it resolves are the deployed
/// config's, and a dash-led name would parse as a flag.
fn database_id_ok(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('-')
}

/// Escape a TEXT literal: single quotes double. Names come from the CLI
/// (validated non-empty) and `applied_at` is runner-generated, but neither
/// may reach SQL uninterpolated.
fn lit(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Parse a CLI range (`15m`, `2h`, `3d`) into milliseconds. Shared with the
/// logs and requests routes, which take the same `since`/`range` the
/// platform's `ian` parses. Pure, so the contract stays unit-testable
/// without a store.
pub(crate) fn parse_range_ms(range: &str) -> Option<i64> {
    let (num, unit) = range.split_at(range.len().checked_sub(1)?);
    let num: i64 = num.parse().ok()?;
    if num <= 0 {
        return None;
    }
    let factor = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    num.checked_mul(factor)
}
/// Parse the shared `limit` query param: absent reads as `default`, a
/// positive integer clamps into `1..=1000` like the other bounded reads
/// (the CLI always sends 200), anything else is a 400. Pure.
pub(crate) fn parse_limit(raw: Option<&str>, default: i64) -> Option<i64> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(default);
    };
    let limit: i64 = raw.parse().ok()?;
    if limit <= 0 {
        return None;
    }
    Some(limit.clamp(1, 1000))
}
/// `since` in milliseconds before now, defaulting to the platform's `"1h"`.
pub(crate) fn since_ms(since: Option<&str>) -> Option<i64> {
    parse_range_ms(since.unwrap_or("1h"))
}

#[derive(Deserialize)]
pub(crate) struct MigrationsQuery {
    dialect: Option<String>,
}

/// One CLI-supplied migration file. `sql` must stay a string (not a
/// pre-parsed value): the classifier hashes the exact text.
#[derive(Debug, Clone, Deserialize)]
struct MigrationInput {
    name: Option<String>,
    sql: Option<String>,
}

/// The platform's `executionPlans` entry: the client's view of the plan the
/// server re-derives. The CLI never sends these today, but a sender that
/// does must agree with the server classification exactly.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionPlan {
    name: String,
    dialect: String,
    classifier_version: u32,
    sql_hash: String,
    kind: String,
    stability: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ApplyBody {
    migrations: Option<Vec<MigrationInput>>,
    #[serde(default, rename = "executionPlans")]
    execution_plans: Option<Vec<ExecutionPlan>>,
    /// Accepted and ignored: the CLI never sends it, and the platform only
    /// echoes legacy-protocol markers for it. Refusing an unknown field the
    /// CLI may one day send would break applies; silently accepting a field
    /// that changes semantics would be worse — this one changes nothing.
    #[serde(default, rename = "migrationProtocolVersion")]
    _migration_protocol_version: Option<Value>,
}

#[derive(Deserialize)]
struct RenameInput {
    from: Option<String>,
    to: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct RenameBody {
    renames: Option<Vec<RenameInput>>,
}

/// The platform's `Xsn` execution-plan gate, over Noite's own classifier
/// (same v1 preimage). Returns the refusal message, if any.
fn validate_execution_plans(
    migrations: &[(String, String)],
    plans: &[ExecutionPlan],
) -> Option<String> {
    if plans.len() != migrations.len() {
        return Some("executionPlans must match migrations length".to_string());
    }
    for (index, (plan, (name, sql))) in plans.iter().zip(migrations.iter()).enumerate() {
        if plan.name != *name {
            return Some(format!(
                "executionPlans[{index}].name must match migrations[{index}].name"
            ));
        }
        if plan.dialect != "sqlite" {
            return Some(format!("executionPlans[{index}].dialect must be sqlite"));
        }
        if plan.classifier_version != void_migrate::CLASSIFIER_VERSION {
            return Some(format!(
                "executionPlans[{index}].classifierVersion is unsupported"
            ));
        }
        let classified = match void_migrate::classify_migration(name, sql) {
            Ok(classified) => classified,
            Err(error) => return Some(error),
        };
        if plan.sql_hash != classified.sql_hash {
            return Some(format!(
                "executionPlans[{index}].sqlHash does not match migration SQL"
            ));
        }
        if plan.kind != "single-statement"
            && plan.kind != "breakpoint-framed"
            && plan.kind != "legacy-unsplit-multi-statement"
        {
            return Some(format!("executionPlans[{index}].kind is unsupported"));
        }
        if plan.kind != classified.kind {
            return Some(format!(
                "executionPlans[{index}].kind does not match server classification"
            ));
        }
        if plan.stability.as_deref() != Some(classified.stability) {
            return Some(format!(
                "executionPlans[{index}].stability does not match server classification"
            ));
        }
    }
    None
}

/// Validate one apply batch the way the platform does, returning the
/// `(name, sql)` pairs or the refusal body. Pure: no store touched, so the
/// 400s never audit and never consume a lane slot.
fn validate_migrations(body: ApplyBody) -> Result<Vec<(String, String)>, Value> {
    let Some(migrations) = body.migrations else {
        return Err(json!({"error": "migrations array required"}));
    };
    if migrations.len() > MAX_MIGRATIONS_PER_APPLY {
        return Err(json!({"error":
            format!("at most {MAX_MIGRATIONS_PER_APPLY} migrations per apply")}));
    }
    let mut out = Vec::with_capacity(migrations.len());
    let mut seen = std::collections::HashSet::new();
    for migration in &migrations {
        let (Some(name), Some(sql)) = (migration.name.as_deref(), migration.sql.as_deref()) else {
            return Err(
                json!({"error": "each migration must have a non-empty string \"name\" and string \"sql\""}),
            );
        };
        if name.is_empty() {
            return Err(
                json!({"error": "each migration must have a non-empty string \"name\" and string \"sql\""}),
            );
        }
        if sql.len() > MAX_MIGRATION_SQL_BYTES {
            return Err(json!({"error": format!("migration {name:?} exceeds the 1 MiB cap")}));
        }
        if !seen.insert(name) {
            return Err(json!({"error": format!("duplicate migration name: {name}")}));
        }
        out.push((name.to_string(), sql.to_string()));
    }
    if let Some(plans) = body.execution_plans {
        if let Some(error) = validate_execution_plans(&out, &plans) {
            return Err(json!({"error": error}));
        }
    }
    Ok(out)
}

/// Split a validated apply batch into pending vs already-recorded, the way
/// the platform filters before touching D1: recorded names report as skipped
/// (never re-run), so a retry the CLI sent whole — its status read raced an
/// in-flight apply, or returned empty — still applies nothing twice. Pure,
/// so the skip contract stays unit-testable without a store.
fn split_pending(
    applied: &[(String, String)],
    migrations: Vec<(String, String)>,
) -> (Vec<(String, String)>, Vec<String>) {
    let applied_set: std::collections::HashSet<&str> =
        applied.iter().map(|(name, _)| name.as_str()).collect();
    let mut pending = Vec::new();
    let mut skipped = Vec::new();
    for (name, sql) in migrations {
        if applied_set.contains(name.as_str()) {
            skipped.push(name);
        } else {
            pending.push((name, sql));
        }
    }
    (pending, skipped)
}

/// The D1 database the remote plane addresses: the deployed config's first
/// `d1_databases` entry, like the platform's `resources.find(type ===
/// "d1")`. The binding map carries declaration order, so the first pair
/// wins. `None` reads as "no D1 here" (empty status / loud apply refusal),
/// never as another database.
async fn first_d1_database(state: &AppState, app: &models::App) -> Option<String> {
    let map = host_storage::d1_binding_map(&state.config, app, None)
        .await
        .unwrap_or_default();
    let (_, database) = map.into_iter().next()?;
    if database_id_ok(&database) {
        Some(database)
    } else {
        None
    }
}
/// One D1 call's gate for this module: production target, caller-chosen
/// scope and audit action. Keeps the per-route contracts (read status,
/// deploy-gated writes, write-scoped proxy) next to the routes.
fn gate<'a>(project: &'a str, scope: Scope, action: &'static str) -> farol_data::D1Access<'a> {
    farol_data::D1Access {
        project,
        target: None,
        scope,
        action,
    }
}

/// Read one tracking table, tolerating a database that never migrated: the
/// table simply does not exist yet. Existence comes from `sqlite_master`
/// (which always exists), so a missing table reads as empty instead of
/// failing the whole status through the scrubbed store error.
async fn read_tracking_table(
    state: &AppState,
    access: &Access,
    app: &models::App,
    database: &str,
    table: &str,
) -> Result<Vec<(String, String)>, crate::api_error::ApiError> {
    let master = farol_data::d1_raw(
        state,
        access,
        gate(&app.id, Scope::ProjectRead, "data.d1.migrations"),
        database,
        &format!(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = {t}",
            t = lit(table)
        ),
        Some(2),
    )
    .await?;
    if master.rows.is_empty() {
        return Ok(Vec::new());
    }
    // Page `ORDER BY name` until the engine reports no cut: a single capped
    // read would silently drop applied names past the page, and the next
    // apply would re-run those migrations.
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = farol_data::d1_raw(
            state,
            access,
            gate(&app.id, Scope::ProjectRead, "data.d1.migrations"),
            database,
            &tracking_page_sql(table, after.as_deref()),
            Some(TRACKING_PAGE_ROWS),
        )
        .await?;
        let cut = page.truncated;
        match fold_tracking_page(&mut out, &page.columns, &page.rows, cut)
            .map_err(crate::api_error::ApiError::internal)?
        {
            Some(last) => after = Some(last),
            None => break,
        }
    }
    Ok(out)
}

/// Fold one applied-names page into the accumulator, returning the name to
/// page after — or `None` when the scan is done. Cells resolve by column
/// *name*, never position: the wrapped query shapes rows from JSON objects,
/// whose keys sort alphabetically, so `SELECT name, applied_at` arrives as
/// `[applied_at, name]` — positional reads swapped the pair and the CLI saw
/// every migration pending forever. A cut continues only when the page
/// actually advanced, so an empty (or fully filtered) cut page still
/// terminates. Pure so the column contract stays unit-testable without
/// a store.
fn fold_tracking_page(
    out: &mut Vec<(String, String)>,
    columns: &[String],
    rows: &[Vec<Option<String>>],
    cut: bool,
) -> Result<Option<String>, String> {
    // An empty tracking table reads back with no columns at all (Cello
    // builds them from the rows it returns), and nothing to page past:
    // the scan is done before any column resolves, so a migration whose
    // SQL just failed — leaving the table empty — still reaches status
    // and re-apply instead of 500ing on a missing `name` column.
    if rows.is_empty() {
        return Ok(None);
    }
    let Some(name_idx) = columns.iter().position(|c| c == "name") else {
        return Err("tracking page has no name column".to_string());
    };
    let Some(applied_at_idx) = columns.iter().position(|c| c == "applied_at") else {
        return Err("tracking page has no applied_at column".to_string());
    };
    let mut last: Option<String> = None;
    for row in rows {
        let name = row
            .get(name_idx)
            .and_then(|cell| cell.as_deref())
            .unwrap_or("");
        let applied_at = row
            .get(applied_at_idx)
            .and_then(|cell| cell.as_deref())
            .unwrap_or("");
        if !name.is_empty() {
            last = Some(name.to_string());
            out.push((name.to_string(), applied_at.to_string()));
        }
    }
    Ok(match (cut, last) {
        (true, Some(last)) => Some(last),
        _ => None,
    })
}

/// One applied-names page: `WHERE name >` the last seen name keeps the scan
/// strictly advancing, `ORDER BY name` keeps it deterministic. Pure so the
/// paging contract stays unit-testable without a store.
fn tracking_page_sql(table: &str, after: Option<&str>) -> String {
    let mut sql = format!("SELECT name, applied_at FROM {table}");
    if let Some(last) = after {
        sql.push_str(&format!(" WHERE name > {}", lit(last)));
    }
    sql.push_str(" ORDER BY name");
    sql
}

/// The applied set the CLI's `db status` renders: `_void_migrations` over
/// the legacy `_migrations` on name collisions (the worker's read order),
/// sorted by name.
async fn applied_migrations(
    state: &AppState,
    access: &Access,
    app: &models::App,
    database: &str,
) -> Result<Vec<(String, String)>, crate::api_error::ApiError> {
    let mut merged = std::collections::BTreeMap::new();
    for table in ["_migrations", "_void_migrations"] {
        for (name, applied_at) in read_tracking_table(state, access, app, database, table).await? {
            merged.insert(name, applied_at);
        }
    }
    Ok(merged.into_iter().collect())
}

/// `GET /projects/:id/migrations?dialect=`: the applied set for `db status
/// --remote`.
pub async fn status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<MigrationsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(dialect) = query.dialect.as_deref() {
        if dialect != "sqlite" {
            if dialect == "postgresql" || dialect == "mysql" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "this project runs D1; remote migrations for Hyperdrive databases are not supported (move the app to D1)"})),
                )
                    .into_response();
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid dialect, must be sqlite, postgresql, or mysql"})),
            )
                .into_response();
        }
    }
    let Some(database) = first_d1_database(&state, &app).await else {
        return (StatusCode::OK, Json(json!({"applied": []}))).into_response();
    };
    match applied_migrations(&state, &access, &app, &database).await {
        Ok(applied) => (
            StatusCode::OK,
            Json(json!({"applied": applied
                .into_iter()
                .map(|(name, applied_at)| json!({"name": name, "applied_at": applied_at}))
                .collect::<Vec<_>>() })),
        )
            .into_response(),
        // A never-opened database cell (or an app with no deployed source
        // yet) has nothing applied: the empty set, not an error. Every
        // other failure still surfaces through the mapped error below.
        Err(crate::api_error::ApiError::NotFound(_)) => {
            (StatusCode::OK, Json(json!({"applied": []}))).into_response()
        }
        Err(error) => error.into_response(),
    }
}

/// Ensure `_void_migrations` exists and fold the legacy `_migrations`
/// table into it (then drop it): the worker's `upgradeTrackingTable`,
/// which every worker migrate run performs. Runs inside the caller's lane
/// slot, before any apply or rename.
async fn ensure_tracking_table(
    state: &AppState,
    access: &Access,
    app: &models::App,
    database: &str,
) -> Result<(), crate::api_error::ApiError> {
    let mut stmts = vec![
        "CREATE TABLE IF NOT EXISTS _void_migrations (name TEXT PRIMARY KEY, applied_at TEXT NOT NULL)".to_string(),
    ];
    let master = farol_data::d1_raw(
        state,
        access,
        gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
        database,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_migrations'",
        Some(2),
    )
    .await?;
    if !master.rows.is_empty() {
        stmts.push(
            "INSERT OR IGNORE INTO _void_migrations (name, applied_at) SELECT name, applied_at FROM _migrations".to_string(),
        );
        stmts.push("DROP TABLE _migrations".to_string());
    }
    farol_data::d1_batch(
        state,
        access,
        gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
        database,
        stmts,
    )
    .await
    // The statements here are runner-authored (tracking DDL), so any
    // failure is infra: the scrubbed store error, never a quoted line.
    .map_err(farol_data::D1WriteError::into_api)
}

/// Export the production D1 to the pre-apply snapshot dir and prune past
/// retention, exactly like the deploy's pre-migration snapshot: the export
/// reads the tenant's own database only, and a snapshot failure fails the
/// apply with nothing applied.
///
/// The export runs inside the mutation lane with the slug lock held, like
/// every other D1 call: its checkout cannot race a concurrent data-plane
/// call's, parallel applies share the per-owner lane, and a teardown that
/// lands mid-apply refuses instead of snapshotting a wiped prefix. The
/// client gets a generic failure (the chain — argv, buckets, S3 status —
/// stays in the runner log), like the apply-failure path.
async fn snapshot_before_apply(
    state: &AppState,
    access: &Access,
    app: &models::App,
    database: &str,
    apply_id: &str,
) -> Result<(), String> {
    const FAILED: &str = "pre-apply D1 snapshot failed; see the runner log for details";
    let tmp = std::env::temp_dir().join(format!("noite-void-apply-{apply_id}"));
    let out = tmp.join(format!("{}.sql", deploy::sanitize_snapshot_name(database)));
    let snapshot = async {
        tokio::fs::create_dir_all(&tmp)
            .await
            .map_err(|e| format!("snapshot spool: {e:#}"))?;
        farol_data::d1_export_snapshot(
            state,
            access,
            gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
            database,
            &out,
        )
        .await
        .map_err(|error| {
            tracing::warn!(project = %app.id, database = %database, error = %error, "remote apply snapshot export failed");
            FAILED.to_string()
        })?;
        let key = deploy::snapshot_object_key(&app.slug, apply_id, database);
        s3::s3_cp_upload(&state.config, &out, &key)
            .await
            .map_err(|error| {
                tracing::warn!(project = %app.id, database = %database, error = %error, "remote apply snapshot upload failed");
                FAILED.to_string()
            })?;
        Ok::<(), String>(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    snapshot?;
    deploy::prune_old_pre_migration_snapshots(&state.config, &app.slug).await;
    Ok(())
}

/// One pending migration file as Cello will run it, mirroring the worker's
/// `executeMigrationPlan` kinds.
enum MigrationBatch {
    /// Atomic batch: the split statements plus their tracking insert in one
    /// `cello d1 execute --batch` transaction, so a failed file applies
    /// nothing. The tracking insert is plain for single-statement and
    /// breakpoint-framed files (already-applied names are filtered before
    /// this point, so a conflict is a real error) and `OR IGNORE` for
    /// legacy files — both the split top-level statements below and the
    /// whole unsplit file (the worker's choice for the unsplit fallback
    /// path, extended to the split replay of the same legacy bodies).
    Atomic(Vec<String>),
    /// Whole-file body the splitter cannot divide (a trigger body hides
    /// inner semicolons, so the batch path's single-statement prepare
    /// refuses it) plus its separate tracking insert: runs through one
    /// `cello d1 execute --file`, like the worker's `db.exec()` fallback,
    /// which also records with `OR IGNORE`.
    WholeFile { sql: String, record: String },
}

/// Split one pending migration file into its [`MigrationBatch`], mirroring
/// the worker's `executeMigrationPlan` kinds: single statements and
/// breakpoint-framed files batch their split statements; legacy
/// multi-statement files batch the top-level split, and compound bodies the
/// splitter cannot divide run whole through `--file` (the worker's
/// `db.exec()` fallback for trigger bodies).
fn migration_statements(name: &str, sql: &str, applied_at: &str) -> Result<MigrationBatch, String> {
    let classified = void_migrate::classify_migration(name, sql)?;
    let record = |or_ignore: bool| {
        format!(
            "INSERT {ignore}INTO _void_migrations (name, applied_at) VALUES ({n}, {t})",
            ignore = if or_ignore { "OR IGNORE " } else { "" },
            n = lit(name),
            t = lit(applied_at)
        )
    };
    match classified.kind {
        "single-statement" => Ok(MigrationBatch::Atomic(vec![sql.to_string(), record(false)])),
        "breakpoint-framed" => {
            let mut stmts = classified.statements.unwrap_or_default();
            stmts.retain(|s| !s.trim().is_empty());
            if stmts.is_empty() {
                return Err(format!("migration {name} has no SQL statements"));
            }
            stmts.push(record(false));
            Ok(MigrationBatch::Atomic(stmts))
        }
        _ => match void_migrate::split_sql_statements(sql) {
            Some(mut stmts) => {
                stmts.retain(|s| !s.trim().is_empty());
                if stmts.is_empty() {
                    return Err(format!("migration {name} has no SQL statements"));
                }
                stmts.push(record(true));
                Ok(MigrationBatch::Atomic(stmts))
            }
            // Compound body (triggers): whole through `--file`, like the
            // worker's `db.exec()` fallback. The tracking insert follows
            // separately.
            None => Ok(MigrationBatch::WholeFile {
                sql: sql.to_string(),
                record: record(true),
            }),
        },
    }
}

/// `POST /projects/:id/migrations/apply`: `db migrate --remote`.
pub async fn apply_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<ApplyBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(e) = crate::service::fence::require_writable(&state.pool, &app.id).await {
        return e.into_response();
    }
    let migrations = match validate_migrations(body) {
        Ok(migrations) => migrations,
        Err(error) => return (StatusCode::BAD_REQUEST, Json(error)).into_response(),
    };
    let Some(database) = first_d1_database(&state, &app).await else {
        // The platform's no-D1 refusal is a bare `{error}` 400, like every
        // other validation refusal on these routes (the CLI throws on the
        // status before ever reading `ok`).
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "no D1 database found for this project"})),
        )
            .into_response();
    };
    // One apply or rename per app at a time: two racing applies would
    // double-run legacy files, and a rename must not move a name mid-apply.
    let serial = app_serial(&app.id).await;
    let _held = serial.lock().await;
    let applied = match applied_migrations(&state, &access, &app, &database).await {
        Ok(applied) => applied,
        Err(error) => return error.into_response(),
    };
    let (pending, skipped) = split_pending(&applied, migrations);
    if pending.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({"ok": true, "applied": [], "skipped": skipped})),
        )
            .into_response();
    }
    // The platform's destructive gate: structural writes without the
    // standalone pragma fail the whole batch before anything runs. The CLI
    // surfaces the message with the offending names, like the platform.
    let pairs: Vec<(&str, &str)> = pending
        .iter()
        .map(|(name, sql)| (name.as_str(), sql.as_str()))
        .collect();
    let destructive = void_migrate::unauthorized_destructive(&pairs);
    if !destructive.is_empty() {
        // The platform's destructive refusal is `{ok: false, error}` with no
        // `applied`/`skipped` (nothing ran, so there is no progress to
        // report); the CLI prints the message with the offending names.
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!(
                    "Destructive migrations without pragma: {}. Add \"{}\" to allow.",
                    destructive.join(", "),
                    void_migrate::DESTRUCTIVE_PRAGMA
                ),
            })),
        )
            .into_response();
    }
    let apply_id = models::new_id();
    if let Err(error) = snapshot_before_apply(&state, &access, &app, &database, &apply_id).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error, "applied": [], "skipped": skipped})),
        )
            .into_response();
    }
    // The tracking-table upgrade (including its `DROP TABLE _migrations`)
    // runs only after the destructive gate and the snapshot: a refused or
    // unsnapshotted apply leaves the database untouched.
    if let Err(error) = ensure_tracking_table(&state, &access, &app, &database).await {
        return error.into_response();
    }
    let mut applied_now = Vec::new();
    let mut warnings = Vec::new();
    for (name, sql) in &pending {
        // Classification already succeeded in plan validation when plans
        // ride along; re-derive here so a bare apply gets the same kinds
        // (and the same warnings) the worker would compute.
        let classified = match void_migrate::classify_migration(name, sql) {
            Ok(classified) => classified,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "error": &error,
                        "applied": applied_now,
                        "skipped": skipped,
                        "failed": {"name": name, "error": &error},
                    })),
                )
                    .into_response();
            }
        };
        warnings.extend(classified.warnings.iter().cloned());
        let now = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        // The atomic batch or, for compound bodies the splitter cannot
        // divide, the whole file through `--file` plus its separate tracking
        // insert (the worker's `db.exec()` fallback for trigger bodies).
        // Everything else carries its tracking row in the batch, so a
        // failed file applies nothing.
        let batch = match migration_statements(name, sql, &now) {
            Ok(statements) => statements,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "error": &error,
                        "applied": applied_now,
                        "skipped": skipped,
                        "failed": {"name": name, "error": &error},
                    })),
                )
                    .into_response();
            }
        };
        let outcome = match batch {
            MigrationBatch::Atomic(batch) => {
                farol_data::d1_batch(
                    &state,
                    &access,
                    gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
                    &database,
                    batch,
                )
                .await
            }
            MigrationBatch::WholeFile { sql, record } => {
                let outcome = farol_data::d1_exec(
                    &state,
                    &access,
                    gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
                    &database,
                    &sql,
                )
                .await;
                match outcome {
                    // The tracking insert is runner-authored, so it takes the
                    // write mapping: any failure there is infra (the scrubbed
                    // store error), never a quoted engine line.
                    Ok(()) => {
                        farol_data::d1_batch(
                            &state,
                            &access,
                            gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
                            &database,
                            vec![record],
                        )
                        .await
                    }
                    Err(error) => Err(error),
                }
            }
        };
        if let Err(error) = outcome {
            // Tenant-SQL failures quote the engine line (the constraint or
            // syntax error the tenant's own migration hit); infra failures
            // keep the scrubbed store error. Either way the chain — argv,
            // buckets, S3 status — stays in the runner log.
            let message = match &error {
                farol_data::D1WriteError::Sql(line) => line.clone(),
                farol_data::D1WriteError::Api(api) => error_message(api),
            };
            tracing::warn!(project = %app.id, migration = %name, error = %message, "remote apply failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "ok": false,
                    "error": format!("migration {name} failed: {message}"),
                    "applied": applied_now,
                    "skipped": skipped,
                    "failed": {"name": name, "error": message},
                })),
            )
                .into_response();
        }
        applied_now.push(name.clone());
    }
    let mut body = json!({"ok": true, "applied": applied_now, "skipped": skipped});
    if !warnings.is_empty() {
        body["warnings"] = json!(warnings);
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// The tenant-safe half of an [`crate::api_error::ApiError`]: the status
/// text the CLI prints, without the runner-log chain.
fn error_message(error: &crate::api_error::ApiError) -> String {
    error.to_string()
}
/// Validate one rename batch the way the platform does: non-empty renames,
/// non-empty `from`/`to`, no duplicate ends, no chains (a `to` that is
/// another entry's `from`). Pure, like the apply validation.
fn validate_renames(body: RenameBody) -> Result<Vec<(String, String)>, Value> {
    let Some(renames) = body.renames else {
        return Err(json!({"error": "renames array required"}));
    };
    if renames.is_empty() {
        return Err(json!({"error": "renames array required"}));
    }
    if renames.len() > MAX_RENAMES_PER_BATCH {
        return Err(json!({"error": format!("at most {MAX_RENAMES_PER_BATCH} renames per batch")}));
    }
    let mut out = Vec::with_capacity(renames.len());
    let mut froms = std::collections::HashSet::new();
    let mut tos = std::collections::HashSet::new();
    for rename in &renames {
        let (Some(from), Some(to)) = (rename.from.as_deref(), rename.to.as_deref()) else {
            return Err(
                json!({"error": "each rename must have non-empty string \"from\" and \"to\""}),
            );
        };
        if from.is_empty() || to.is_empty() {
            return Err(
                json!({"error": "each rename must have non-empty string \"from\" and \"to\""}),
            );
        }
        if !froms.insert(from) {
            return Err(json!({"error": "duplicate \"from\" in rename batch"}));
        }
        if !tos.insert(to) {
            return Err(json!({"error": "duplicate \"to\" in rename batch"}));
        }
        out.push((from.to_string(), to.to_string()));
    }
    let to_set: std::collections::HashSet<&str> = out.iter().map(|(_, to)| to.as_str()).collect();
    for (from, _) in &out {
        if to_set.contains(from.as_str()) {
            return Err(
                json!({"error": "rename \"to\" conflicts with another rename \"from\" in batch — chains not supported"}),
            );
        }
    }
    Ok(out)
}

/// `POST /projects/:id/migrations/rename`: `db rename-migrations --remote`.
///
/// Mirrors the platform's partition: renames whose `from` is entirely
/// unknown fail the batch, renames whose `to` already exists fail the
/// batch, and a `from` missing while its `to` is applied is ambiguous (the
/// platform consults deployment metadata we do not keep out-of-band, so
/// this refuses instead of guessing). The deploy log is immutable history
/// and is never rewritten — only the live tracking row moves.
pub async fn rename_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let renames = match validate_renames(body) {
        Ok(renames) => renames,
        Err(error) => return (StatusCode::BAD_REQUEST, Json(error)).into_response(),
    };
    let Some(database) = first_d1_database(&state, &app).await else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "no D1 database found for this project"})),
        )
            .into_response();
    };
    // Serialized with applies (see `app_serial`): a rename must not move a
    // name mid-apply.
    let serial = app_serial(&app.id).await;
    let _held = serial.lock().await;
    if let Err(error) = ensure_tracking_table(&state, &access, &app, &database).await {
        return error.into_response();
    }
    let applied = match applied_migrations(&state, &access, &app, &database).await {
        Ok(applied) => applied,
        Err(error) => return error.into_response(),
    };
    let applied_set: std::collections::HashSet<&str> =
        applied.iter().map(|(name, _)| name.as_str()).collect();
    let mut unknown = Vec::new();
    let mut existing = Vec::new();
    let mut ambiguous = Vec::new();
    let mut work = Vec::new();
    for (from, to) in &renames {
        let has_from = applied_set.contains(from.as_str());
        let has_to = applied_set.contains(to.as_str());
        if !has_from && !has_to {
            unknown.push(from.clone());
        } else if has_from && has_to {
            existing.push(to.clone());
        } else if !has_from {
            ambiguous.push((from.clone(), to.clone()));
        } else {
            work.push((from.clone(), to.clone()));
        }
    }
    if !unknown.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": format!("unknown \"from\" migration(s): {}", unknown.join(", "))}),
            ),
        )
            .into_response();
    }
    if !existing.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("\"to\" migration(s) already exist: {}", existing.join(", "))})),
        )
            .into_response();
    }
    if !ambiguous.is_empty() {
        let (from, to) = &ambiguous[0];
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("rename \"{from}\" → \"{to}\" is ambiguous: D1 already has \"{to}\" and no deployment metadata references \"{from}\". Refusing to rewrite metadata without corroboration.")})),
        )
            .into_response();
    }
    let mut committed = Vec::new();
    for (from, to) in &work {
        let updated = farol_data::d1_raw(
            &state,
            &access,
            gate(&app.id, Scope::ProjectDeploy, "data.d1.migrate"),
            &database,
            &format!(
                "UPDATE _void_migrations SET name = {to} WHERE name = {from}",
                to = lit(to),
                from = lit(from)
            ),
            Some(1),
        )
        .await;
        match updated {
            Ok(_) => committed.push(json!({"from": from, "to": to})),
            Err(error) => {
                let message = error_message(&error);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"ok": false, "error": format!("rename \"{from}\" → \"{to}\" failed: {message}"), "committed": committed})),
                )
                    .into_response();
            }
        }
    }
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}

#[derive(Deserialize)]
pub(crate) struct D1QueryBody {
    #[serde(rename = "projectId")]
    project_id: Option<String>,
    binding: Option<String>,
    sql: Option<String>,
    #[serde(default)]
    params: Vec<Value>,
    #[serde(default)]
    method: Option<String>,
}

/// Turn one raw-query page into the platform proxy's row objects: each row
/// zipped with its columns (`None` reads as JSON null, like the platform's
/// `results`).
fn result_objects(columns: &[String], rows: &[Vec<Option<String>>]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let mut map = serde_json::Map::with_capacity(columns.len());
            for (index, column) in columns.iter().enumerate() {
                let value = row
                    .get(index)
                    .and_then(|cell| cell.as_deref())
                    .map(|s| Value::String(s.to_owned()))
                    .unwrap_or(Value::Null);
                map.insert(column.clone(), value);
            }
            Value::Object(map)
        })
        .collect()
}

/// `POST /d1/query` on the discovery `proxyUrl` (same origin as `apiUrl`):
/// `db execute --remote` and the runtime remote bindings. The bearer is
/// checked by the granted router; the body `projectId` scopes the grant
/// (scope first, then existence), the `binding` resolves through the
/// deployed config, and the SQL runs unwrapped through the farol D1 lane
/// with the proxy's own row/byte caps and audit lifecycle.
///
/// The SQL runs exactly as sent — never wrapped in a subselect — so the
/// CLI's trailing semicolons, multi-statement input and trailing comments
/// all execute as-is, like the platform (which forwards to D1 batching).
/// `params` must be empty — `cello d1 execute` takes no bind parameters,
/// and interpolating caller values into SQL would be a second query path.
/// The CLI always sends `[]`.
pub async fn d1_query_proxy_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<D1QueryBody>,
) -> impl IntoResponse {
    let (Some(project_id), Some(binding), Some(sql)) = (
        body.project_id.clone(),
        body.binding.clone(),
        body.sql.clone(),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "binding and sql required"})),
        )
            .into_response();
    };
    if project_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "projectId required"})),
        )
            .into_response();
    }
    if !body.params.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "query params are not supported; inline the values into sql"})),
        )
            .into_response();
    }
    let method = body.method.as_deref().unwrap_or("all");
    if !matches!(method, "all" | "first" | "raw" | "run") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid method, must be one of: all, first, raw, run"})),
        )
            .into_response();
    }
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDataWrite, &project_id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let map = host_storage::d1_binding_map(&state.config, &app, None)
        .await
        .unwrap_or_default();
    let Some((_, database)) = map.into_iter().find(|(name, _)| *name == binding) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown binding \"{binding}\"")})),
        )
            .into_response();
    };
    if !database_id_ok(&database) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown binding \"{binding}\"")})),
        )
            .into_response();
    }
    let page = match farol_data::d1_raw_unwrapped(
        &state,
        &access,
        gate(&app.id, Scope::ProjectDataWrite, "data.d1.query"),
        &database,
        &sql,
        Some(VOID_QUERY_MAX_ROWS),
    )
    .await
    {
        Ok(page) => page,
        Err(error) => return error.into_response(),
    };
    let meta = json!({"truncated": page.truncated});
    match method {
        "first" => {
            let first = page
                .rows
                .first()
                .map(|row| {
                    let mut map = serde_json::Map::with_capacity(page.columns.len());
                    for (index, column) in page.columns.iter().enumerate() {
                        let value = row
                            .get(index)
                            .and_then(|cell| cell.as_deref())
                            .map(|s| Value::String(s.to_owned()))
                            .unwrap_or(Value::Null);
                        map.insert(column.clone(), value);
                    }
                    Value::Object(map)
                })
                .unwrap_or(Value::Null);
            (StatusCode::OK, Json(first)).into_response()
        }
        "raw" => (
            StatusCode::OK,
            Json(json!({
                "columns": page.columns,
                "results": page.rows.into_iter().map(|row| {
                    row.into_iter().map(|cell| {
                        cell.map(Value::String).unwrap_or(Value::Null)
                    }).collect::<Vec<_>>()
                }).collect::<Vec<_>>(),
                "meta": meta,
            })),
        )
            .into_response(),
        "run" => (StatusCode::OK, Json(json!({"success": true, "meta": meta}))).into_response(),
        _ => (
            StatusCode::OK,
            Json(json!({
                "results": result_objects(&page.columns, &page.rows),
                "success": true,
                "meta": meta,
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_body(value: Value) -> ApplyBody {
        serde_json::from_value(value).expect("test apply body parses")
    }

    #[test]
    fn range_parses_cli_windows() {
        assert_eq!(parse_range_ms("15m"), Some(15 * 60_000));
        assert_eq!(parse_range_ms("2h"), Some(2 * 3_600_000));
        assert_eq!(parse_range_ms("3d"), Some(3 * 86_400_000));
        assert_eq!(parse_range_ms("1x"), None);
        assert_eq!(parse_range_ms("0h"), None);
        assert_eq!(parse_range_ms("-5m"), None);
        assert_eq!(parse_range_ms("h"), None);
        assert_eq!(parse_range_ms(""), None);
    }

    #[test]
    fn limit_parses_and_clamps() {
        assert_eq!(parse_limit(None, 200), Some(200));
        assert_eq!(parse_limit(Some("200"), 200), Some(200));
        assert_eq!(parse_limit(Some("0"), 200), None);
        assert_eq!(parse_limit(Some("-3"), 200), None);
        assert_eq!(parse_limit(Some("abc"), 200), None);
        assert_eq!(parse_limit(Some("5000"), 200), Some(1000));
    }

    #[test]
    fn migrations_validation_mirrors_platform_messages() {
        // Missing array.
        let err = validate_migrations(apply_body(json!({}))).unwrap_err();
        assert_eq!(err["error"], "migrations array required");
        // Empty name / missing sql.
        let err = validate_migrations(apply_body(
            json!({"migrations": [{"name": "", "sql": "SELECT 1"}]}),
        ))
        .unwrap_err();
        assert!(err["error"].as_str().unwrap().contains("non-empty string"));
        let err = validate_migrations(apply_body(json!({"migrations": [{"name": "a.sql"}]})))
            .unwrap_err();
        assert!(err["error"].as_str().unwrap().contains("non-empty string"));
        // Duplicate names.
        let err = validate_migrations(apply_body(
            json!({"migrations": [{"name": "a.sql", "sql": "SELECT 1"}, {"name": "a.sql", "sql": "SELECT 2"}]}),
        ))
        .unwrap_err();
        assert_eq!(err["error"], "duplicate migration name: a.sql");
        // Happy path keeps order.
        let ok = validate_migrations(apply_body(
            json!({"migrations": [{"name": "a.sql", "sql": "SELECT 1"}]}),
        ))
        .unwrap();
        assert_eq!(ok, vec![("a.sql".to_string(), "SELECT 1".to_string())]);
    }

    #[test]
    fn execution_plans_must_agree_with_server_classification() {
        let migrations = vec![(
            "a.sql".to_string(),
            "CREATE TABLE t (id INTEGER);".to_string(),
        )];
        // Length mismatch.
        let err = validate_execution_plans(&migrations, &[]).unwrap();
        assert!(err.contains("must match migrations length"));
        // Wrong dialect.
        let plan = ExecutionPlan {
            name: "a.sql".into(),
            dialect: "postgresql".into(),
            classifier_version: 1,
            sql_hash: "x".into(),
            kind: "single-statement".into(),
            stability: Some("stable".into()),
        };
        let err = validate_execution_plans(&migrations, std::slice::from_ref(&plan)).unwrap();
        assert!(err.contains("must be sqlite"));
    }

    #[test]
    fn renames_validation_rejects_chains_and_dupes() {
        fn body(value: Value) -> RenameBody {
            serde_json::from_value(value).expect("test rename body parses")
        }
        assert!(validate_renames(body(json!({}))).is_err());
        assert!(validate_renames(body(json!({"renames": []}))).is_err());
        let err = validate_renames(body(
            json!({"renames": [{"from": "a.sql", "to": "b.sql"}, {"from": "a.sql", "to": "c.sql"}]}),
        ))
        .unwrap_err();
        assert!(err["error"]
            .as_str()
            .unwrap()
            .contains("duplicate \"from\""));
        let err = validate_renames(body(
            json!({"renames": [{"from": "a.sql", "to": "b.sql"}, {"from": "c.sql", "to": "b.sql"}]}),
        ))
        .unwrap_err();
        assert!(err["error"].as_str().unwrap().contains("duplicate \"to\""));
        // A `to` that is another entry's `from` is a chain.
        let err = validate_renames(body(
            json!({"renames": [{"from": "a.sql", "to": "b.sql"}, {"from": "b.sql", "to": "c.sql"}]}),
        ))
        .unwrap_err();
        assert!(err["error"]
            .as_str()
            .unwrap()
            .contains("chains not supported"));
        let ok =
            validate_renames(body(json!({"renames": [{"from": "a.sql", "to": "b.sql"}]}))).unwrap();
        assert_eq!(ok, vec![("a.sql".to_string(), "b.sql".to_string())]);
    }

    #[test]
    fn split_pending_skips_recorded_names_like_the_platform() {
        // The CLI sends the whole local set when its status read raced or
        // emptied; the server must still apply only the missing files.
        let recorded = vec![("0001_conformance.sql".to_string(), "t".to_string())];
        let batch = vec![
            (
                "0001_conformance.sql".to_string(),
                "CREATE TABLE a (id INTEGER);".to_string(),
            ),
            (
                "0002_bulk.sql".to_string(),
                "CREATE TABLE b (id INTEGER);".to_string(),
            ),
        ];
        let (pending, skipped) = split_pending(&recorded, batch);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, "0002_bulk.sql");
        assert_eq!(skipped, vec!["0001_conformance.sql".to_string()]);
        // A re-run over a fully recorded set applies nothing.
        let recorded_all = vec![
            ("0001_conformance.sql".to_string(), "t".to_string()),
            ("0002_bulk.sql".to_string(), "t".to_string()),
        ];
        let batch_all = vec![
            (
                "0001_conformance.sql".to_string(),
                "CREATE TABLE a (id INTEGER);".to_string(),
            ),
            (
                "0002_bulk.sql".to_string(),
                "CREATE TABLE b (id INTEGER);".to_string(),
            ),
        ];
        let (pending, skipped) = split_pending(&recorded_all, batch_all);
        assert!(pending.is_empty());
        assert_eq!(skipped.len(), 2);
    }

    #[test]
    fn status_names_match_the_cli_comparison() {
        // The stock CLI compares with `new Set(status.applied.map(m =>
        // m.name))` against `collectMigrations` names, which keep the `.sql`
        // suffix. A stripped name would never match and the CLI would report
        // every file pending forever, so the GET shape and the tracking
        // insert must both carry full filenames.
        let local = ["0001_conformance.sql", "0002_bulk.sql"];
        let body = json!({"applied": [
            {"name": "0001_conformance.sql", "applied_at": "2026-12-07T00:00:00.000Z"},
            {"name": "0002_bulk.sql", "applied_at": "2026-12-07T00:00:00.000Z"},
        ]});
        let remote: std::collections::HashSet<&str> = body["applied"]
            .as_array()
            .expect("applied is an array")
            .iter()
            .map(|m| m["name"].as_str().expect("applied entries carry names"))
            .collect();
        let pending: Vec<&&str> = local
            .iter()
            .filter(|name| !remote.contains(**name))
            .collect();
        assert!(pending.is_empty(), "recorded files read back as applied");
        // The tracking insert carries the full filename, not the tag.
        let MigrationBatch::Atomic(batch) = migration_statements(
            "0002_bulk.sql",
            "CREATE TABLE b (id INTEGER);",
            "2026-12-07T00:00:00.000Z",
        )
        .unwrap() else {
            panic!("single statements batch atomically");
        };
        assert!(
            batch[1].contains("'0002_bulk.sql'"),
            "tracking row records the full name: {}",
            batch[1]
        );
    }

    #[test]
    fn single_statement_batches_with_its_tracking_row() {
        let batch = migration_statements(
            "0001.sql",
            "CREATE TABLE t (id INTEGER);",
            "2026-12-07T00:00:00.000Z",
        )
        .unwrap();
        let MigrationBatch::Atomic(batch) = batch else {
            panic!("single statements batch atomically");
        };
        assert_eq!(batch.len(), 2);
        assert!(batch[1].starts_with("INSERT INTO _void_migrations"));
    }

    #[test]
    fn breakpoint_framed_files_split_first() {
        let sql =
            "CREATE TABLE t (id INTEGER);\n--> statement-breakpoint\nCREATE TABLE u (id INTEGER);";
        let batch = migration_statements("0001.sql", sql, "2026-12-07T00:00:00.000Z").unwrap();
        let MigrationBatch::Atomic(batch) = batch else {
            panic!("breakpoint-framed files batch atomically");
        };
        assert_eq!(batch.len(), 3);
    }

    #[test]
    fn compound_bodies_run_whole_with_a_separate_tracking_insert() {
        // A table plus a trigger: the splitter cannot divide it (the
        // trigger body hides inner semicolons), so it must not go through
        // the batch path's single-statement prepare.
        let sql = "CREATE TABLE t (id INTEGER);\nCREATE TRIGGER trg AFTER INSERT ON t BEGIN UPDATE t SET id = id; END;";
        let batch =
            migration_statements("0003_trigger.sql", sql, "2026-12-07T00:00:00.000Z").unwrap();
        let MigrationBatch::WholeFile { sql: whole, record } = batch else {
            panic!("compound bodies run whole, got atomic");
        };
        assert!(whole.contains("CREATE TRIGGER"), "{whole}");
        assert!(whole.contains("CREATE TABLE"), "{whole}");
        assert!(
            record.starts_with("INSERT OR IGNORE INTO _void_migrations"),
            "{record}"
        );
        assert!(record.contains("0003_trigger.sql"), "{record}");
    }

    #[test]
    fn tracking_pages_advance_past_the_last_seen_name() {
        assert_eq!(
            tracking_page_sql("_void_migrations", None),
            "SELECT name, applied_at FROM _void_migrations ORDER BY name"
        );
        assert_eq!(
            tracking_page_sql("_void_migrations", Some("0042.sql")),
            "SELECT name, applied_at FROM _void_migrations WHERE name > '0042.sql' ORDER BY name"
        );
        // Quotes in names escape; the scan still advances.
        assert_eq!(
            tracking_page_sql("_migrations", Some("o'clock.sql")),
            "SELECT name, applied_at FROM _migrations WHERE name > 'o''clock.sql' ORDER BY name"
        );
    }

    #[test]
    fn tracking_fold_pages_a_150_migration_applied_set() {
        // The regression B1 fixes: drive the real fold helper the paged
        // read uses, with 100-row cut pages, over 150 synthetic rows.
        // Columns arrive SELECT-ordered here; the alphabetical case below
        // pins the engine's real shape.
        let columns = vec!["name".to_string(), "applied_at".to_string()];
        let rows: Vec<Vec<Option<String>>> = (1..=150)
            .map(|n| {
                vec![
                    Some(format!("{n:04}.sql")),
                    Some("2026-12-07T00:00:00.000Z".to_string()),
                ]
            })
            .collect();
        let mut out: Vec<(String, String)> = Vec::new();
        let mut pages = rows.chunks(TRACKING_PAGE_ROWS as usize);
        let mut page_count = 0;
        while let Some(page) = pages.next() {
            page_count += 1;
            // Every page but the last reports its cut, like the engine.
            let cut = pages.len() > 0;
            if fold_tracking_page(&mut out, &columns, page, cut)
                .expect("SELECT-ordered columns fold")
                .is_none()
            {
                break;
            }
        }
        assert_eq!(page_count, 2, "150 rows page as 100 + 50");
        assert_eq!(out.len(), 150);
        assert_eq!(out.first().unwrap().0, "0001.sql");
        assert_eq!(out.last().unwrap().0, "0150.sql");
        assert!(out.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn tracking_fold_reads_columns_by_name_not_position() {
        // The live status defect: the wrapped query shapes rows from JSON
        // objects, whose keys sort alphabetically, so `SELECT name,
        // applied_at` arrives as columns `[applied_at, name]`. Positional
        // reads swapped the pair — GET /migrations named every entry by its
        // timestamp and the CLI saw all migrations pending forever.
        let columns = vec!["applied_at".to_string(), "name".to_string()];
        let rows = vec![vec![
            Some("2026-12-07T23:53:34.511Z".to_string()),
            Some("0001_conformance.sql".to_string()),
        ]];
        let mut out = Vec::new();
        assert_eq!(
            fold_tracking_page(&mut out, &columns, &rows, false),
            Ok(None),
            "single uncut page ends the scan"
        );
        assert_eq!(
            out,
            vec![(
                "0001_conformance.sql".to_string(),
                "2026-12-07T23:53:34.511Z".to_string(),
            )],
            "name stays the filename even when it arrives second"
        );
        // A page without the tracking columns fails loudly instead of
        // folding garbage — unless it carries no rows at all: an empty
        // tracking table reads back column-less, and the scan is done.
        let mut out = Vec::new();
        assert_eq!(fold_tracking_page(&mut out, &[], &[], false), Ok(None));
        assert!(out.is_empty());
        assert_eq!(fold_tracking_page(&mut out, &[], &[], true), Ok(None));

        let mut out = Vec::new();
        assert!(fold_tracking_page(&mut out, &["applied_at".to_string()], &rows, false).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn tracking_fold_stops_without_progress() {
        // A cut page that advances nothing still terminates the scan.
        let columns = vec!["name".to_string(), "applied_at".to_string()];
        let mut out = Vec::new();
        assert_eq!(fold_tracking_page(&mut out, &columns, &[], true), Ok(None));
        assert!(out.is_empty());
        // The last partial page ends the scan even though it advanced.
        let page = vec![vec![Some("0001.sql".to_string()), Some("t".to_string())]];
        assert_eq!(
            fold_tracking_page(&mut out, &columns, &page, false),
            Ok(None)
        );
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn destructive_migrations_need_the_pragma_line() {
        // Structural writes without the opt-out fail.
        let flagged = void_migrate::unauthorized_destructive(&[("d.sql", "DROP TABLE t;")]);
        assert_eq!(flagged, vec!["d.sql".to_string()]);
        // The standalone pragma line authorizes.
        let clean = void_migrate::unauthorized_destructive(&[(
            "d.sql",
            "-- void:allow-destructive\nDROP TABLE t;",
        )]);
        assert!(clean.is_empty());
        // An indented (non-standalone) pragma does not authorize.
        let flagged = void_migrate::unauthorized_destructive(&[(
            "d.sql",
            "SELECT 1; -- void:allow-destructive\nDROP TABLE t;",
        )]);
        assert_eq!(flagged, vec!["d.sql".to_string()]);
        // WHERE-less writes are destructive; guarded ones are not.
        let flagged = void_migrate::unauthorized_destructive(&[("d.sql", "DELETE FROM t;")]);
        assert_eq!(flagged, vec!["d.sql".to_string()]);
        let clean =
            void_migrate::unauthorized_destructive(&[("s.sql", "DELETE FROM t WHERE id = 1;")]);
        assert!(clean.is_empty());
        // Keywords inside strings and comments do not count.
        let clean = void_migrate::unauthorized_destructive(&[(
            "s.sql",
            "CREATE TABLE t (note TEXT DEFAULT 'DROP TABLE x'); -- DROP TABLE y",
        )]);
        assert!(clean.is_empty());
    }

    #[test]
    fn proxy_results_zip_columns_with_rows() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let rows = vec![
            vec![Some("1".to_string()), Some("a".to_string())],
            vec![Some("2".to_string()), None],
        ];
        let results = result_objects(&columns, &rows);
        assert_eq!(results[0]["id"], "1");
        assert_eq!(results[1]["name"], Value::Null);
    }
}
