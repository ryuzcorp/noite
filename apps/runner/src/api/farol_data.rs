//! Typed v2 project-data routes (Farol SPEC-V2 §§4.2–4.3, §10).
//!
//! The dashboard parity list needs D1 browsing/editing, read-only Durable
//! Object inspection, and R2 browsing/upload/delete directly against the
//! runner: `GET/POST /v2/projects/{project_id}/data/...`, plus the MCP tool
//! `d1_query`. The REST handlers below are thin adapters over the shared
//! callbacks, so HTTP and MCP cannot disagree.
//!
//! Authorization (SPEC-V2 §4.2):
//!
//! - Reads need `project:data:read`, writes (`d1/write`, `d1/delete-rows`,
//!   non-read-only `d1/query`, R2 put/delete) need `project:data:write`.
//! - Scope is verified before any existence lookup: a grant that cannot
//!   touch the address gets 403 whether or not the rows exist, so denials
//!   are never a project oracle. A missing row (or a row owned by another
//!   project) reads as 404.
//! - Every route takes an optional `?target=` naming a `deployment_target`
//!   row of the project (absent = the production default). Until per-target
//!   fleet storage exists, preview targets serve the same backing bytes as
//!   production — so data routes are production-only: any target-scoped
//!   grant is refused, and a `?target=` naming a preview row is refused
//!   too, both as 403 `preview_data_shared` instead of serving production
//!   data under a preview name. Only a project- or instance-scoped data
//!   grant addressing production (or its explicit target row) is served.
//!   Cross-project rows read as 404, never as data from another project.
//! - The backing store is the project's deployed storage (the same services
//!   the `/v1` storage routes use — never `/v1` itself).
//!
//! Caps: row pages clamp to `1..=100`, raw queries to 100 rows plus a
//! 256 KiB byte budget (`truncated` set when either cuts the tail), R2
//! listings to `1..=100`, DO instance lists to 200, R2 uploads stream to a
//! spool file under the configurable
//! `RUNNER_FAROL_R2_UPLOAD_CAP` (100 MiB default) and are refused with 413
//! past it. Raw-query statements run under Cello's own subprocess timeout.
//!
//! Every mutation writes the §4.2 audit row (who, what, where, outcome —
//! never secret values or application data) best-effort: a failed append
//! never fails the mutation itself, it only logs.

use axum::{
    body::Body,
    extract::{Extension, Path, Query, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::db;
use crate::deployment_target;
use crate::host::storage as host_storage;
use crate::host::{exec, storage::r2 as r2_host};
use crate::models::App;
use crate::service::storage as svc;
use crate::AppState;

/// `?target=` (alias `?target_id=`): the addressed `deployment_target` row.
/// Absent is the production default; a given id must belong to the project,
/// else 404. Never across projects.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct TargetQuery {
    #[serde(default, alias = "target_id")]
    pub target: Option<String>,
}

/// `GET .../data/r2/{bucket}` listing page.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct R2ListQuery {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl R2ListQuery {
    fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(R2_LIST_DEFAULT).clamp(1, R2_LIST_MAX) as usize
    }
}

/// `POST .../data/d1/{database}/query` body: one SQL statement. Read-only
/// statements (see [`classify_sql`]) run on `project:data:read`; anything
/// else needs `project:data:write`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1QueryBody {
    pub sql: String,
    #[serde(default)]
    pub max_rows: Option<u64>,
}

/// `POST .../data/r2/{bucket}/delete` body: up to 100 keys in one call.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2DeleteManyBody {
    pub keys: Vec<String>,
}

/// D1 database names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Databases {
    pub databases: Vec<String>,
}

/// R2 bucket names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Buckets {
    pub buckets: Vec<String>,
}

/// Durable Object class names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoClasses {
    pub classes: Vec<String>,
}

/// Read-only DO inspection for one class: instance ids plus each handler's
/// own `?read=1` preview. Capped — see [`DO_INSTANCE_CAP`].
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoInspect {
    pub class_name: String,
    pub instances: Vec<host_storage::durable::DoInstance>,
    pub truncated: bool,
}

/// One curated D1 write or R2 delete-many outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MutationResult {
    pub ok: bool,
    pub deleted: u64,
}

/// One R2 upload outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadResult {
    pub ok: bool,
    pub key: String,
    pub bytes: u64,
}

/// Default R2 listing page.
const R2_LIST_DEFAULT: u32 = 50;
/// Hard cap: one R2 listing page never carries more than this many objects.
const R2_LIST_MAX: u32 = 100;
/// Default raw-query page.
const RAW_QUERY_DEFAULT_ROWS: u64 = 50;
/// Hard cap: one DO inspection never carries more than this many instances.
const DO_INSTANCE_CAP: usize = 200;
/// Largest raw SQL text the query endpoint accepts.
const MAX_SQL_CHARS: usize = 16_384;

/// v2 route table for this module. The parent merges it into the combined
/// `/v2` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/projects/{project_id}/data/d1",
            get(list_databases_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/tables",
            get(list_tables_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
            get(table_schema_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
            post(table_rows_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/write",
            post(d1_write_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/delete-rows",
            post(d1_delete_rows_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/d1/{database}/query",
            post(d1_query_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/do",
            get(list_classes_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/do/{class}",
            get(inspect_class_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/r2",
            get(list_buckets_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/r2/{bucket}",
            get(list_objects_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/r2/{bucket}/object",
            get(get_object_handler)
                .put(upload_handler)
                .delete(delete_object_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/r2/{bucket}/object/raw",
            get(download_handler),
        )
        .route(
            "/v2/projects/{project_id}/data/r2/{bucket}/delete",
            post(delete_many_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_databases_handler,
        list_tables_handler,
        table_schema_handler,
        table_rows_handler,
        d1_write_handler,
        d1_delete_rows_handler,
        d1_query_handler,
        list_classes_handler,
        inspect_class_handler,
        list_buckets_handler,
        list_objects_handler,
        get_object_handler,
        download_handler,
        upload_handler,
        delete_object_handler,
        delete_many_handler
    ),
    components(schemas(
        D1Databases,
        R2Buckets,
        DoClasses,
        DoInspect,
        MutationResult,
        UploadResult,
        D1QueryBody,
        R2DeleteManyBody,
        host_storage::d1::D1Tables,
        host_storage::d1::D1TableInfo,
        host_storage::d1::D1TableSchemaRaw,
        host_storage::d1::D1Column,
        host_storage::d1::D1ForeignKey,
        host_storage::d1::D1Index,
        host_storage::d1::D1Rows,
        host_storage::d1::D1RowsBody,
        host_storage::d1::D1Filter,
        host_storage::d1::D1FilterOp,
        host_storage::d1::D1Sort,
        host_storage::d1::D1WriteBody,
        host_storage::d1::D1WriteOp,
        host_storage::d1::D1DeleteRowsBody,
        host_storage::d1::RawQueryResult,
        host_storage::durable::DoInstance,
        host_storage::r2::R2Preview,
        host_storage::r2::R2Folder,
        host_storage::r2::R2Object,
        host_storage::r2::R2File
    ))
)]
pub(super) struct DataApi;

/// The addressed data scope: the project row plus the pinned target (None =
/// the production default). Every handler resolves this first — scope (403)
/// before existence (404) — then reuses the `/v1` storage services.
struct ResolvedScope {
    app: App,
    target_id: Option<String>,
}

/// Whether a raw SQL statement may run on `data:read`: one leading
/// `SELECT`, `VALUES`, or `EXPLAIN` with no statement separator. Everything
/// else — including `WITH` (SQLite lets a CTE prefix a write), any
/// `PRAGMA`, and anything the classifier does not recognize — needs
/// `data:write`. Fail-closed: an empty or unreadable statement is rejected,
/// never defaulted to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlClass {
    Read,
    Write,
}

/// Classify one SQL text for the scope gate. Pure, so the read-only
/// enforcement stays unit-testable without a store.
fn classify_sql(sql: &str) -> Result<SqlClass, ApiError> {
    if sql.len() > MAX_SQL_CHARS {
        return Err(ApiError::bad("sql exceeds the 16 KiB cap"));
    }
    let mut rest = sql.trim_start();
    if rest.is_empty() {
        return Err(ApiError::bad("empty sql"));
    }
    // Strip leading `--` line and `/* */` block comments before reading the
    // first keyword. Safe to do here: `;` is rejected below, so no comment
    // can hide a second statement from the gate.
    loop {
        if let Some(tail) = rest.strip_prefix("--") {
            let end = tail.find('\n').map(|i| i + 1).unwrap_or(tail.len());
            rest = tail[end..].trim_start();
        } else if let Some(tail) = rest.strip_prefix("/*") {
            let Some(end) = tail.find("*/") else {
                return Err(ApiError::bad("unterminated comment"));
            };
            rest = tail[end + 2..].trim_start();
        } else {
            break;
        }
        if rest.is_empty() {
            return Err(ApiError::bad("empty sql"));
        }
    }
    if rest.contains(';') {
        return Err(ApiError::bad("single statement only"));
    }
    let word_len = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    if word_len == 0 {
        return Err(ApiError::bad(
            "sql must start with SELECT, VALUES, or EXPLAIN",
        ));
    }
    // `EXPLAIN <anything>` never executes, whatever follows it.
    match rest[..word_len].to_ascii_uppercase().as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => Ok(SqlClass::Read),
        _ => Ok(SqlClass::Write),
    }
}

/// Resolve the project row and pin the addressed target, gating on `scope`
/// first: 403 before any existence lookup, so a grant that cannot touch the
/// address learns nothing about which rows exist. A target id that is
/// missing or owned by another project reads as 404.
async fn resolve_scope(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    scope: Scope,
) -> Result<ResolvedScope, ApiError> {
    let project = project.trim();
    let target = target.map(str::trim).filter(|t| !t.is_empty());
    if !access.allows(scope, Some(project), target) {
        return Err(ApiError::forbidden("grant does not allow this data scope"));
    }
    let app = match db::get_app(&state.pool, project).await {
        Ok(Some(app)) => app,
        Ok(None) => return Err(ApiError::not_found("project not found")),
        Err(e) => return Err(datastore(e)),
    };
    // Production-only while storage is shared: a target-scoped grant cannot
    // be proven production-only, and a preview target row serves the same
    // backing bytes as production — so both are refused outright
    // (`preview_data_shared`) instead of serving production data under a
    // preview name. The target check runs after the scope gate and the
    // project lookup, so denials stay ordered 403 before 404.
    if matches!(access.resource, authority::Resource::Target { .. }) {
        return Err(ApiError::preview_data_shared());
    }
    let target_id = match target {
        None => None,
        Some(id) => match deployment_target::get_target(&state.pool, id).await {
            Ok(Some(row)) if row.app_id == app.id => {
                if row.kind != deployment_target::TargetKind::Production {
                    return Err(ApiError::preview_data_shared());
                }
                Some(row.id)
            }
            Ok(_) => return Err(ApiError::not_found("target not found")),
            Err(e) => return Err(datastore(e)),
        },
    };
    Ok(ResolvedScope { app, target_id })
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log, the body stays a generic 500.
fn datastore(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %e, "v2 data: datastore read failed");
    ApiError::internal("data store unavailable")
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself (the store already committed), it only logs. Carries who, what,
/// where, and a fixed-word outcome — never secret values or app data.
async fn audit_data(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &'static str,
    project_id: &str,
    target_id: Option<&str>,
    outcome: &'static str,
) {
    let entry = authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: None,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::audit::write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "v2 data audit write failed");
    }
}

/// D1 database names bound in the project's deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn list_databases(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<D1Databases, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let mut databases = svc::list(state, &resolved.app.id)
        .await?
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
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    svc::d1_tables(state, &resolved.app.id, database.trim()).await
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
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    svc::d1_schema(state, &resolved.app.id, database.trim(), table.trim()).await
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
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let query = host_storage::d1::D1RowsQuery {
        table: table.trim().to_string(),
        page: body.page,
        page_size: body.page_size.clamp(1, 100),
        sort: body.sort,
        filters: body.filters,
        search: body.search,
    };
    svc::d1_rows(state, &resolved.app.id, database.trim(), &query).await
}

/// One curated D1 write (insert/update/delete). Needs `project:data:write`,
/// and writes the §4.2 audit row.
pub async fn d1_write_op(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1WriteBody,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataWrite).await?;
    svc::d1_write(
        state,
        &resolved.app.id,
        database.trim(),
        body.op.as_str(),
        body.table.trim(),
        &body.values,
        &body.key,
    )
    .await?;
    audit_data(
        &state.pool,
        access,
        "data.d1.write",
        project.trim(),
        resolved.target_id.as_deref(),
        "ok",
    )
    .await;
    Ok(MutationResult {
        ok: true,
        deleted: 0,
    })
}

/// Delete 1..=100 D1 rows by key. Needs `project:data:write`, and writes
/// the §4.2 audit row.
pub async fn d1_delete_rows(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1DeleteRowsBody,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataWrite).await?;
    let deleted = svc::d1_delete_rows(
        state,
        &resolved.app.id,
        database.trim(),
        body.table.trim(),
        &body.keys,
    )
    .await?;
    audit_data(
        &state.pool,
        access,
        "data.d1.delete_rows",
        project.trim(),
        resolved.target_id.as_deref(),
        "ok",
    )
    .await;
    Ok(MutationResult { ok: true, deleted })
}

/// Run one SQL statement: read-only statements need `project:data:read`,
/// anything else needs `project:data:write` (and writes the §4.2 audit
/// row). Single statement, row- and byte-capped. Shared by REST and MCP.
pub async fn d1_query(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<host_storage::d1::RawQueryResult, ApiError> {
    let class = classify_sql(sql)?;
    let scope = match class {
        SqlClass::Read => Scope::ProjectDataRead,
        SqlClass::Write => Scope::ProjectDataWrite,
    };
    let resolved = resolve_scope(state, access, project, target, scope).await?;
    let limit = max_rows
        .unwrap_or(RAW_QUERY_DEFAULT_ROWS)
        .clamp(1, host_storage::RAW_QUERY_MAX_ROWS as u64) as usize;
    let result =
        host_storage::d1_query_raw(&state.config, &resolved.app, database.trim(), sql, limit)
            .await
            .map_err(svc::error)?;
    if class == SqlClass::Write {
        audit_data(
            &state.pool,
            access,
            "data.d1.query",
            project.trim(),
            resolved.target_id.as_deref(),
            "ok",
        )
        .await;
    }
    Ok(result)
}

/// Durable Object class names bound in the deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn do_classes(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<DoClasses, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let mut classes = svc::list(state, &resolved.app.id)
        .await?
        .into_iter()
        .filter(|item| item.kind == "do")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    classes.sort();
    Ok(DoClasses { classes })
}

/// Read-only Durable Object inspection: instance ids plus each handler's own
/// preview, capped at [`DO_INSTANCE_CAP`] with `truncated` set past it.
/// Needs `project:data:read`. There is no mutation surface.
pub async fn do_inspect(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    class: &str,
) -> Result<DoInspect, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let class = class.trim();
    if class.is_empty() || class.starts_with('-') {
        return Err(ApiError::bad("invalid class"));
    }
    let mut preview = svc::do_instances(state, &resolved.app.id, class).await?;
    let truncated = preview.instances.len() > DO_INSTANCE_CAP;
    preview.instances.truncate(DO_INSTANCE_CAP);
    Ok(DoInspect {
        class_name: class.to_string(),
        instances: preview.instances,
        truncated,
    })
}

/// R2 bucket names bound in the deployed config. Needs `project:data:read`.
pub async fn r2_buckets(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<R2Buckets, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let mut buckets = svc::list(state, &resolved.app.id)
        .await?
        .into_iter()
        .filter(|item| item.kind == "r2")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    buckets.sort();
    Ok(R2Buckets { buckets })
}

/// One R2 folder page. Needs `project:data:read` on the addressed target.
#[allow(clippy::too_many_arguments)]
pub async fn r2_objects(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    limit: Option<u32>,
) -> Result<host_storage::r2::R2Preview, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let bucket = bucket.trim();
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    let prefix = prefix.unwrap_or("").trim().to_string();
    if !r2_host::r2_prefix_ok(&prefix) {
        return Err(ApiError::bad("invalid prefix"));
    }
    let page = R2ListQuery {
        prefix: None,
        cursor: cursor.map(str::to_string),
        limit,
    };
    svc::r2_list(
        state,
        &resolved.app.id,
        bucket,
        &prefix,
        page.cursor.as_deref(),
        page.effective_limit(),
    )
    .await
}

/// One R2 object's bounded text preview. Needs `project:data:read`.
pub async fn r2_object(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Result<host_storage::r2::R2File, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataRead).await?;
    let bucket = bucket.trim();
    let key = key.trim();
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !r2_host::r2_key_ok(key) {
        return Err(ApiError::bad("invalid key"));
    }
    svc::r2_get(state, &resolved.app.id, bucket, key).await
}

/// A filename safe for `Content-Disposition`: the last path segment with
/// quotes and control characters stripped, never empty.
fn safe_filename(key: &str) -> String {
    let base = key.rsplit('/').next().unwrap_or(key);
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('"', "_");
    if clean.is_empty() {
        "object".to_string()
    } else {
        clean
    }
}

/// Download one R2 object. Always `attachment` plus `nosniff`, so a hostile
/// object opened from the dashboard origin downloads instead of executing
/// in the dashboard's origin. Needs `project:data:read`.
pub async fn r2_download(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Response {
    let resolved = match resolve_scope(state, access, project, target, Scope::ProjectDataRead).await
    {
        Ok(resolved) => resolved,
        Err(e) => return e.into_response(),
    };
    let bucket = bucket.trim().to_string();
    let key = key.trim().to_string();
    if !r2_host::r2_bucket_ok(&bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !r2_host::r2_key_ok(&key) {
        return ApiError::bad("invalid key").into_response();
    }
    let raw = match svc::r2_raw(state, &resolved.app.id, &bucket, &key).await {
        Ok(raw) => raw,
        Err(e) => return e.into_response(),
    };
    let content_type = raw
        .content_type
        .filter(|v| header::HeaderValue::from_str(v).is_ok())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let filename = safe_filename(&key);
    let disposition = format!("attachment; filename=\"{filename}\"");
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header("x-content-type-options", "nosniff")
        .header(header::CONTENT_LENGTH, raw.bytes.len());
    // `Response::builder` only fails on invalid header values, all of which
    // are sanitized above; the fallback keeps a failed build fail-closed.
    match builder.body(Body::from(raw.bytes)) {
        Ok(res) => res,
        Err(_) => ApiError::internal("download failed").into_response(),
    }
}

/// Why a body could not be spooled.
#[derive(Debug)]
enum SpoolError {
    TooLarge { cap: usize },
    Failed(String),
}

impl SpoolError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge { cap } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("upload exceeds the {cap} byte cap"),
            )
                .into_response(),
            Self::Failed(message) => ApiError::internal(message).into_response(),
        }
    }
}

/// Spool one request body to `dest`, refusing more than `cap` bytes. The
/// body streams chunk by chunk, so neither the dashboard nor the runner
/// holds a whole upload in memory; the partial spool is deleted by the
/// caller on refusal.
async fn spool_capped(body: Body, dest: &std::path::Path, cap: usize) -> Result<u64, SpoolError> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    let mut stream = body.into_data_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| SpoolError::Failed(format!("upload read: {e:#}")))?;
        written += chunk.len() as u64;
        if written > cap as u64 {
            return Err(SpoolError::TooLarge { cap });
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    }
    file.flush()
        .await
        .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    Ok(written)
}

/// Write one R2 object (or a folder marker: a key ending in `/` with an
/// empty body). The body streams to a spool file under the route's own
/// streaming limit — the v2 router's 64 KiB default never sees it, because
/// the handler consumes the [`Body`] directly — then through `cello r2 put`
/// exactly as a Worker's `env.BUCKET.put()` writes it. Needs
/// `project:data:write`, and writes the §4.2 audit row.
#[allow(clippy::too_many_arguments)]
pub async fn r2_upload(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    body: Body,
) -> Response {
    let resolved =
        match resolve_scope(state, access, project, target, Scope::ProjectDataWrite).await {
            Ok(resolved) => resolved,
            Err(e) => return e.into_response(),
        };
    let bucket = bucket.trim().to_string();
    let key = key.trim().to_string();
    if !r2_host::r2_bucket_ok(&bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !r2_host::r2_key_ok(&key) {
        return ApiError::bad("invalid key").into_response();
    }
    if let Some(value) = content_type {
        if !r2_host::r2_header_ok(value) {
            return ApiError::bad("invalid content type").into_response();
        }
    }
    let cap = state.config.farol_r2_upload_cap;
    let dir = exec::work_root(&state.config).join("r2-upload");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return ApiError::internal(format!("{e:#}")).into_response();
    }
    let dest = dir.join(format!("{}-{}", resolved.app.slug, uuid::Uuid::new_v4()));
    let bytes = match spool_capped(body, &dest, cap).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = tokio::fs::remove_file(&dest).await;
            return error.into_response();
        }
    };
    let stored = host_storage::r2_put(
        &state.config,
        &resolved.app,
        &bucket,
        &key,
        content_type,
        &dest,
    )
    .await;
    let _ = tokio::fs::remove_file(&dest).await;
    match stored {
        Ok(()) => {}
        Err(e) => return svc::error(e).into_response(),
    }
    audit_data(
        &state.pool,
        access,
        "data.r2.put",
        project.trim(),
        resolved.target_id.as_deref(),
        "ok",
    )
    .await;
    (
        StatusCode::OK,
        Json(UploadResult {
            ok: true,
            key,
            bytes,
        }),
    )
        .into_response()
}

/// Delete one R2 object. Needs `project:data:write`, and writes the §4.2
/// audit row.
pub async fn r2_delete(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataWrite).await?;
    let bucket = bucket.trim();
    let key = key.trim();
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !r2_host::r2_key_ok(key) {
        return Err(ApiError::bad("invalid key"));
    }
    let deleted = svc::r2_delete_many(
        state,
        &resolved.app.id,
        bucket,
        std::slice::from_ref(&key.to_string()),
    )
    .await?;
    audit_data(
        &state.pool,
        access,
        "data.r2.delete",
        project.trim(),
        resolved.target_id.as_deref(),
        "ok",
    )
    .await;
    Ok(MutationResult {
        ok: true,
        deleted: deleted as u64,
    })
}

/// Delete up to 100 R2 objects in one call. Needs `project:data:write`, and
/// writes the §4.2 audit row.
pub async fn r2_delete_many(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    keys: Vec<String>,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(state, access, project, target, Scope::ProjectDataWrite).await?;
    let bucket = bucket.trim();
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if keys.is_empty() || keys.len() > host_storage::r2::R2_DELETE_LIMIT {
        return Err(ApiError::bad("1 to 100 keys per call"));
    }
    for key in &keys {
        if !r2_host::r2_key_ok(key.trim()) {
            return Err(ApiError::bad("invalid key"));
        }
    }
    let keys: Vec<String> = keys.into_iter().map(|k| k.trim().to_string()).collect();
    let deleted = svc::r2_delete_many(state, &resolved.app.id, bucket, &keys).await?;
    audit_data(
        &state.pool,
        access,
        "data.r2.delete",
        project.trim(),
        resolved.target_id.as_deref(),
        "ok",
    )
    .await;
    Ok(MutationResult {
        ok: true,
        deleted: deleted as u64,
    })
}

/// MCP surface: the same [`d1_query`] the REST route serves, so HTTP and
/// MCP cannot disagree on scope, caps, or read-only enforcement.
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
        super::d1_query(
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

// ---------------------------------------------------------------------------
// Handlers (thin adapters over the shared callbacks above)
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/d1",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "D1 databases bound in the deployed config", body = D1Databases)),
    security(("grant" = []))
)]
async fn list_databases_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/tables",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    responses((status = 200, description = "D1 tables with row counts", body = host_storage::d1::D1Tables)),
    security(("grant" = []))
)]
async fn list_tables_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    responses((status = 200, description = "One D1 table's schema", body = host_storage::d1::D1TableSchemaRaw)),
    security(("grant" = []))
)]
async fn table_schema_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1RowsBody,
    responses((status = 200, description = "One page of D1 rows", body = host_storage::d1::D1Rows)),
    security(("grant" = []))
)]
async fn table_rows_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/write",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1WriteBody,
    responses((status = 200, description = "Curated D1 write outcome", body = MutationResult)),
    security(("grant" = []))
)]
async fn d1_write_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/delete-rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1DeleteRowsBody,
    responses((status = 200, description = "D1 delete-rows outcome", body = MutationResult)),
    security(("grant" = []))
)]
async fn d1_delete_rows_handler(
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
    path = "/v2/projects/{project_id}/data/d1/{database}/query",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = D1QueryBody,
    responses((status = 200, description = "One raw statement's capped rows", body = host_storage::d1::RawQueryResult)),
    security(("grant" = []))
)]
async fn d1_query_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<D1QueryBody>,
) -> Result<Json<host_storage::d1::RawQueryResult>, ApiError> {
    d1_query(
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

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/do",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "Durable Object classes bound in the deployed config", body = DoClasses)),
    security(("grant" = []))
)]
async fn list_classes_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoClasses>, ApiError> {
    do_classes(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/do/{class}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("class" = String, Path, description = "Durable Object class name"),
        TargetQuery
    ),
    responses((status = 200, description = "Read-only Durable Object inspection", body = DoInspect)),
    security(("grant" = []))
)]
async fn inspect_class_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, class)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoInspect>, ApiError> {
    do_inspect(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &class,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/r2",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "R2 buckets bound in the deployed config", body = R2Buckets)),
    security(("grant" = []))
)]
async fn list_buckets_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<R2Buckets>, ApiError> {
    r2_buckets(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/r2/{bucket}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        R2ListQuery,
        TargetQuery
    ),
    responses((status = 200, description = "One R2 folder page", body = host_storage::r2::R2Preview)),
    security(("grant" = []))
)]
async fn list_objects_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(list): Query<R2ListQuery>,
) -> Result<Json<host_storage::r2::R2Preview>, ApiError> {
    // Axum fills both `Query` extractors from the same query string: `target`
    // pins the grant boundary, the rest pages the folder.
    r2_objects(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        list.prefix.as_deref(),
        list.cursor.as_deref(),
        list.limit,
    )
    .await
    .map(Json)
}

#[derive(Debug, Deserialize)]
struct ObjectQuery {
    key: String,
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "One R2 object's bounded text preview", body = host_storage::r2::R2File)),
    security(("grant" = []))
)]
async fn get_object_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Result<Json<host_storage::r2::R2File>, ApiError> {
    r2_object(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/data/r2/{bucket}/object/raw",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "Object bytes as an attachment download")),
    security(("grant" = []))
)]
async fn download_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Response {
    r2_download(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
}

#[utoipa::path(
    put,
    path = "/v2/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "R2 upload outcome", body = UploadResult)),
    security(("grant" = []))
)]
async fn upload_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
    request: Request,
) -> Response {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = request.into_body();
    r2_upload(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
        content_type.as_deref(),
        body,
    )
    .await
}

#[utoipa::path(
    delete,
    path = "/v2/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "R2 delete outcome", body = MutationResult)),
    security(("grant" = []))
)]
async fn delete_object_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Result<Json<MutationResult>, ApiError> {
    r2_delete(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/data/r2/{bucket}/delete",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        TargetQuery
    ),
    request_body = R2DeleteManyBody,
    responses((status = 200, description = "R2 multi-delete outcome", body = MutationResult)),
    security(("grant" = []))
)]
async fn delete_many_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<R2DeleteManyBody>,
) -> Result<Json<MutationResult>, ApiError> {
    r2_delete_many(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        body.keys,
    )
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use std::future::Future;

    /// A real grant minted in runner SQLite, authenticated back to an
    /// [`Access`] exactly as the bearer middleware resolves it.
    async fn grant_access(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: authority::Resource,
    ) -> Access {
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
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    async fn seed_app(pool: &sqlx::SqlitePool, slug: &str, port: i64) -> App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: port,
                internal: port + 1,
            },
        )
        .await
        .expect("seed app")
    }

    async fn harness_with_targets() -> (Harness, App, String, String) {
        let harness = Harness::new().await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let app = seed_app(&harness.state.pool, "shop", 31000).await;
        let production = deployment_target::ensure_production_target(&harness.state.pool, &app.id)
            .await
            .expect("production target");
        let preview = deployment_target::ensure_preview_target(
            &harness.state.pool,
            &app.id,
            "refs/heads/feat",
        )
        .await
        .expect("preview target");
        (harness, app, production.id, preview.id)
    }

    fn data_scopes() -> Vec<Scope> {
        vec![Scope::ProjectDataRead, Scope::ProjectDataWrite]
    }

    #[test]
    fn readonly_classifier_allows_plain_selects() {
        for sql in [
            "SELECT * FROM orders",
            "  select id from t where x = 1",
            "VALUES (1, 'a'), (2, 'b')",
            "EXPLAIN QUERY PLAN SELECT * FROM t",
            "EXPLAIN DELETE FROM t",
            "-- a leading comment\nSELECT 1",
            "/* block */ SELECT 1",
        ] {
            assert_eq!(classify_sql(sql).unwrap(), SqlClass::Read, "{sql}");
        }
    }

    #[test]
    fn readonly_classifier_is_fail_closed() {
        // Writes, pragmas, and anything unrecognized need data:write.
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "PRAGMA table_info(t)",
            "CREATE TABLE t (a)",
            "DROP TABLE t",
            "VACUUM",
            "ATTACH 'f.db' AS aux",
            "TABLE t",
        ] {
            assert_eq!(classify_sql(sql).unwrap(), SqlClass::Write, "{sql}");
        }
        // Stacked statements, empty input, and unterminated comments are
        // rejected outright — never defaulted to either class.
        for sql in [
            "(SELECT 1)",
            "SELECT 1; SELECT 2",
            "SELECT 'a;b'",
            "",
            "   ",
            "-- only a comment",
            "/* unterminated",
        ] {
            assert!(classify_sql(sql).is_err(), "{sql:?}");
        }
        assert!(classify_sql(&"SELECT 1 ".repeat(4096)).is_err());
    }

    #[test]
    fn upload_spool_streams_under_a_cap() {
        let dir =
            std::env::temp_dir().join(format!("noite-farol-data-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("spool");
        let body = Body::from("0123456789");
        let bytes = tokio_test_block_on(spool_capped(body, &dest, 10)).expect("fits");
        assert_eq!(bytes, 10);
        assert_eq!(std::fs::read(&dest).expect("spool"), b"0123456789");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn upload_spool_refuses_past_the_cap() {
        let dir =
            std::env::temp_dir().join(format!("noite-farol-data-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("spool");
        let body = Body::from("0123456789abcdef");
        let err = tokio_test_block_on(spool_capped(body, &dest, 10)).expect_err("over cap");
        assert!(matches!(err, SpoolError::TooLarge { cap: 10 }));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn tokio_test_block_on<F>(future: F) -> F::Output
    where
        F: Future,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    #[test]
    fn download_filename_is_header_safe() {
        assert_eq!(safe_filename("a/b/c.png"), "c.png");
        assert_eq!(safe_filename("evil\".txt"), "evil_.txt");
        assert_eq!(safe_filename(""), "object");
        assert_eq!(safe_filename("/"), "object");
        assert_eq!(safe_filename("a\x00b"), "ab");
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
    async fn project_grant_reaches_production_only_but_no_sibling() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let other = seed_app(&harness.state.pool, "other", 31010).await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // The production default resolves without a target pin; the explicit
        // production row resolves pinned to it.
        let resolved = resolve_scope(state, &access, &app.id, None, Scope::ProjectDataRead)
            .await
            .expect("project grant resolves production");
        assert_eq!(resolved.app.id, app.id);
        assert_eq!(resolved.target_id, None);
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            Some(production.as_str()),
            Scope::ProjectDataRead,
        )
        .await
        .expect("explicit production row resolves");
        assert_eq!(resolved.target_id.as_deref(), Some(production.as_str()));
        // A preview row is refused even for a production-capable grant: it
        // would serve production bytes under a preview name.
        let denied = resolve_scope(
            state,
            &access,
            &app.id,
            Some(preview.as_str()),
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::PreviewDataShared)));
        // A sibling project is outside this grant's resource: 403, never a
        // scope oracle and never the sibling's data.
        let missing = resolve_scope(state, &access, &other.id, None, Scope::ProjectDataRead).await;
        assert!(matches!(missing, Err(ApiError::Forbidden(_))));
        // A target id owned by the sibling project reads as 404 too.
        let other_target =
            deployment_target::ensure_production_target(&harness.state.pool, &other.id)
                .await
                .expect("sibling target");
        let cross = resolve_scope(
            state,
            &access,
            &app.id,
            Some(other_target.id.as_str()),
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn target_grants_are_refused_while_storage_is_shared() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // Even its own preview target is refused: the bytes it would serve
        // are production's until per-target storage exists.
        let denied = resolve_scope(
            state,
            &access,
            &app.id,
            Some(preview.as_str()),
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::PreviewDataShared)));
        // Writes are refused the same way.
        let denied = resolve_scope(
            state,
            &access,
            &app.id,
            Some(preview.as_str()),
            Scope::ProjectDataWrite,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::PreviewDataShared)));
        // The production default and the production row never reach the
        // sharing check: a target grant names neither, so the scope gate
        // fires first with a plain 403.
        for target in [None, Some(production.as_str())] {
            let denied =
                resolve_scope(state, &access, &app.id, target, Scope::ProjectDataRead).await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        }
        // … and naming another project is 403, not a scope oracle.
        let denied = resolve_scope(
            state,
            &access,
            "someone-else",
            Some(preview.as_str()),
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn scope_is_verified_before_existence() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Instance,
        )
        .await;
        // project:read is not project:data:read: 403 even for a real row.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &app.id,
            None,
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … and 403 for a project that does not exist, never a 404 oracle.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            "missing-project",
            None,
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … while an instance grant carrying the scope reads a missing
        // project as 404: the gate passed, the row is simply absent.
        let instance = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Instance,
        )
        .await;
        let missing = resolve_scope(
            &harness.state,
            &instance,
            "missing-project",
            None,
            Scope::ProjectDataRead,
        )
        .await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn write_statements_need_data_write() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A mutating statement with only data:read is refused before any
        // backend is touched (no cello in tests — the gate must fire first).
        let denied = d1_query(
            &harness.state,
            &reader,
            &app.id,
            None,
            "DB",
            "DELETE FROM orders",
            None,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn denied_upload_and_download_stop_before_any_backend_work() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        // project:read is not a data scope: both handlers refuse before the
        // spool directory, cello, or the store is touched.
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let spool = exec::work_root(&harness.state.config).join("r2-upload");
        let before = std::fs::read_dir(&spool).map(|d| d.count()).unwrap_or(0);
        let res = r2_upload(
            &harness.state,
            &reader,
            &app.id,
            None,
            "files",
            "a.txt",
            Some("text/plain"),
            Body::from("hello"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let after = std::fs::read_dir(&spool).map(|d| d.count()).unwrap_or(0);
        assert_eq!(before, after);
        let res = r2_download(&harness.state, &reader, &app.id, None, "files", "a.txt").await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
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
    async fn mcp_query_refuses_target_grants_while_storage_is_shared() {
        let (harness, app, _production, preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        // A read-only statement on a target grant is still refused: the
        // bytes it would read are production's.
        let denied = mcp::d1_query(
            &harness.state,
            &access,
            mcp::D1QueryArgs {
                project_id: app.id.clone(),
                database: "DB".into(),
                sql: "SELECT * FROM orders".into(),
                target: Some(preview.clone()),
                max_rows: None,
            },
        )
        .await;
        assert!(matches!(denied, Err(ApiError::PreviewDataShared)));
        harness.finish().await;
    }

    #[test]
    fn shared_storage_refusal_renders_its_own_code() {
        let res = ApiError::preview_data_shared().into_response();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(res.into_body(), 1024);
        let body = tokio_test_block_on(body).expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(json["code"], "preview_data_shared");
        assert_eq!(
            json["message"],
            "preview targets share production storage; a production-scoped data grant is required"
        );
    }

    #[tokio::test]
    async fn every_data_mutation_writes_its_audit_row() {
        let (harness, app, production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &data_scopes(),
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Exercise the audit helper the mutation paths share (the store calls
        // below would shell out to cello, so the helper is covered directly).
        for action in [
            "data.d1.write",
            "data.d1.delete_rows",
            "data.d1.query",
            "data.r2.put",
            "data.r2.delete",
        ] {
            audit_data(
                &harness.state.pool,
                &access,
                action,
                &app.id,
                Some(production.as_str()),
                "ok",
            )
            .await;
        }
        type AuditCheckRow = (String, Option<String>, Option<String>, String, String);
        let rows: Vec<AuditCheckRow> = sqlx::query_as(
            "SELECT action, project_id, target_id, scopes, outcome FROM audit_log WHERE grant_id = ? ORDER BY rowid",
        )
        .bind(&access.grant_id)
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(rows.len(), 5);
        for (action, project_id, target_id, scopes, outcome) in &rows {
            assert_eq!(project_id.as_deref(), Some(app.id.as_str()));
            assert_eq!(target_id.as_deref(), Some(production.as_str()));
            assert_eq!(outcome, "ok");
            assert!(scopes.contains("project:data:read"));
            assert!(scopes.contains("project:data:write"));
            assert!(action.starts_with("data."));
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn inventory_lists_bindings_per_kind() {
        let (harness, app, production, preview) = harness_with_targets().await;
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
        let buckets = r2_buckets(&harness.state, &access, &app.id, Some(production.as_str()))
            .await
            .expect("buckets");
        assert_eq!(buckets.buckets, vec!["files".to_string()]);
        let classes = do_classes(&harness.state, &access, &app.id, Some(production.as_str()))
            .await
            .expect("classes");
        assert_eq!(classes.classes, vec!["Counter".to_string()]);
        // … but naming a preview row is refused: it would serve production
        // bytes under a preview name.
        let denied = list_databases(&harness.state, &access, &app.id, Some(preview.as_str())).await;
        assert!(matches!(denied, Err(ApiError::PreviewDataShared)));
        harness.finish().await;
    }
}
