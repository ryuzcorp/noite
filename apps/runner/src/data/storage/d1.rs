//! D1 table editor: table list, schema introspection, and server-side
//! paging/sort/filter over the fleet's `/_cello/admin/v1` HTTP API, plus
//! curated writes.
//!
//! Reads go through `POST /d1/execute`, one call per statement, except where
//! one action needs several independent statements: those share one
//! `POST /d1/batch` call (one transaction). Whole SQL bodies run as-is
//! through `POST /d1/execute`, the snapshot export through `POST /d1/export`.
//! Only the operation answers are ever parsed — shaped
//! back into the row text the CLI used to print, so every consumer below
//! reads exactly what it read before. Identifiers only ever come from the
//! `PRAGMA` allowlist; values go through the escaped-literal helper. The
//! editor contract lives in `local://d1-contract.md`.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{bail, Context};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::admin::{self, Admin};
use super::TargetStore;
use crate::config::Config;
use crate::git::forge;
use sqlx::SqlitePool;

/// Filters are AND-ed and bounded so a query can't grow without limit.
pub const MAX_FILTERS: usize = 10;
/// One `delete_rows` call carries at most this many keys.
pub const MAX_DELETE_KEYS: usize = 100;
/// Page size when the caller omits it.
pub const DEFAULT_PAGE_SIZE: i64 = 25;
/// The server clamps every page size into this range (contract).
pub const MIN_PAGE_SIZE: i64 = 1;
pub const MAX_PAGE_SIZE: i64 = 100;

// ---------------------------------------------------------------------------
// Outputs (camelCase JSON, as documented in `apps/runner/openapi/v1.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1TableInfo {
    pub name: String,
    pub row_count: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Tables {
    pub database_id: String,
    pub tables: Vec<D1TableInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Column {
    pub name: String,
    /// Declared type; "" when the DDL has none.
    #[serde(rename = "type")]
    pub col_type: String,
    pub not_null: bool,
    /// DDL default expression text; null when none.
    pub default_value: Option<String>,
    /// 0 = not part of the PK, else 1-based position.
    pub pk: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1ForeignKey {
    pub from: String,
    pub table: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Index {
    pub name: String,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1TableSchemaRaw {
    pub table: String,
    pub columns: Vec<D1Column>,
    pub foreign_keys: Vec<D1ForeignKey>,
    pub indexes: Vec<D1Index>,
    pub sql: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Rows {
    pub table: String,
    /// Column order of `rows`.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// COUNT(*) under the same filters/search.
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum D1FilterOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Like,
    IsNull,
    NotNull,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct D1Filter {
    pub column: String,
    pub op: D1FilterOp,
    /// Ignored for is_null/not_null; `like` takes the user's pattern with `%`
    /// wildcards as typed.
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct D1Sort {
    pub column: String,
    #[serde(default)]
    pub desc: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct D1RowsQuery {
    pub table: String,
    /// 0-based.
    #[serde(default)]
    pub page: i64,
    #[serde(default = "default_page_size")]
    pub page_size: i64,
    /// null = primary key order (rowid when the table has no PK).
    #[serde(default)]
    pub sort: Option<D1Sort>,
    #[serde(default)]
    pub filters: Vec<D1Filter>,
    /// "" = none; case-insensitive substring over every non-redacted column.
    #[serde(default)]
    pub search: String,
}

fn default_page_size() -> i64 {
    DEFAULT_PAGE_SIZE
}

/// REST `POST .../tables/{table}/rows` body: the query minus `table`, which
/// travels in the path.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1RowsBody {
    #[serde(default)]
    pub page: i64,
    #[serde(default = "default_page_size")]
    pub page_size: i64,
    #[serde(default)]
    pub sort: Option<D1Sort>,
    #[serde(default)]
    pub filters: Vec<D1Filter>,
    #[serde(default)]
    pub search: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum D1WriteOp {
    Insert,
    Update,
    Delete,
}

impl D1WriteOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct D1WriteBody {
    pub op: D1WriteOp,
    pub table: String,
    /// update/delete row identity.
    #[serde(default)]
    pub key: BTreeMap<String, Option<String>>,
    /// insert/update; null = SQL NULL, "" = empty string.
    #[serde(default)]
    pub values: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct D1DeleteRowsBody {
    pub table: String,
    pub keys: Vec<BTreeMap<String, Option<String>>>,
}

// ---------------------------------------------------------------------------
// SQL building (pure — unit-tested)
// ---------------------------------------------------------------------------

/// One table's schema as the builders see it.
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<D1Column>,
}

impl TableSchema {
    fn column(&self, name: &str) -> Option<&D1Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// PK column names ordered by their 1-based `pk` position.
    fn pk_columns(&self) -> Vec<&str> {
        let mut pk: Vec<(&str, i64)> = self
            .columns
            .iter()
            .filter(|c| c.pk > 0)
            .map(|c| (c.name.as_str(), c.pk))
            .collect();
        pk.sort_by_key(|(_, pos)| *pos);
        pk.into_iter().map(|(name, _)| name).collect()
    }
}

/// True for the real, user-facing tables (internals and the migration
/// bookkeeping table are hidden, matching the control D1 browser).
pub fn visible_table(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('_')
        && !name.starts_with("sqlite_")
        && name != "d1_migrations"
}

/// Quote an SQLite identifier — the only identifier splicing in the D1 path.
/// Callers pass allowlisted table/column names only.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A single-quoted SQL string literal.
fn string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Escape the LIKE metacharacters (`\`, `%`, `_`) so a search needle matches
/// literally under `ESCAPE '\'`.
fn escape_like(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len());
    for ch in needle.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Render a UI value for a column: JSON null → NULL, "" → the empty string;
/// numbers for INTEGER/REAL-affinity columns stay bare so REAL precision is
/// preserved, everything else is quote-escaped. A numeric text must parse to
/// a finite number: `inf`/`nan` (and overflows like `1e999`) would otherwise
/// emit bare and SQLite would read them as column names. Plain integers keep
/// their text (an INTEGER column, strict or not, must never see `5.0` for
/// an input of `5`); other finite numbers are re-formatted canonically.
fn literal(decltype: &str, value: Option<&str>) -> String {
    let Some(v) = value else {
        return "NULL".to_string();
    };
    let upper = decltype.to_uppercase();
    let numeric = upper.contains("INT")
        || upper.contains("REAL")
        || upper.contains("FLOA")
        || upper.contains("DOUB");
    if numeric {
        if let Ok(int) = v.parse::<i64>() {
            return int.to_string();
        }
        if let Ok(float) = v.parse::<f64>() {
            if float.is_finite() {
                return format!("{float:?}");
            }
        }
    }
    if v.is_empty() {
        return "''".to_string();
    }
    string_literal(v)
}

/// A column reference validated against the schema's allowlist.
fn check_column<'a>(schema: &'a TableSchema, name: &str) -> anyhow::Result<&'a D1Column> {
    schema.column(name).with_context(|| "unknown column")
}

/// `WHERE` conditions for the filters and search (AND-ed).
fn where_clause(
    schema: &TableSchema,
    filters: &[D1Filter],
    search: &str,
    redacted: &BTreeSet<String>,
) -> anyhow::Result<Option<String>> {
    if filters.len() > MAX_FILTERS {
        bail!("at most {MAX_FILTERS} filters");
    }
    let mut parts: Vec<String> = Vec::new();
    for filter in filters {
        if redacted.contains(&filter.column) {
            bail!("column cannot be filtered");
        }
        let col = check_column(schema, &filter.column)?;
        let id = quote_ident(&col.name);
        let part = match filter.op {
            D1FilterOp::Eq => format!("{id} = {}", literal(&col.col_type, Some(&filter.value))),
            D1FilterOp::Neq => {
                format!("{id} <> {}", literal(&col.col_type, Some(&filter.value)))
            }
            D1FilterOp::Lt => format!("{id} < {}", literal(&col.col_type, Some(&filter.value))),
            D1FilterOp::Lte => format!("{id} <= {}", literal(&col.col_type, Some(&filter.value))),
            D1FilterOp::Gt => format!("{id} > {}", literal(&col.col_type, Some(&filter.value))),
            D1FilterOp::Gte => format!("{id} >= {}", literal(&col.col_type, Some(&filter.value))),
            // The user's pattern as typed (its own `%`/`_` wildcards stay live).
            D1FilterOp::Like => {
                format!("{id} LIKE {}", string_literal(&filter.value))
            }
            D1FilterOp::IsNull => format!("{id} IS NULL"),
            D1FilterOp::NotNull => format!("{id} IS NOT NULL"),
        };
        parts.push(part);
    }
    if !search.is_empty() {
        let pattern = format!("%{}%", escape_like(search));
        let needle = string_literal(&pattern);
        let mut ors: Vec<String> = Vec::new();
        for col in &schema.columns {
            if redacted.contains(&col.name) {
                continue;
            }
            ors.push(format!(
                "CAST({} AS TEXT) LIKE {needle} ESCAPE '\\'",
                quote_ident(&col.name)
            ));
        }
        if !ors.is_empty() {
            parts.push(format!("({})", ors.join(" OR ")));
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join(" AND ")))
    }
}

/// `ORDER BY`: the requested column, else the primary key, else `rowid`.
fn order_clause(schema: &TableSchema, sort: Option<&D1Sort>) -> anyhow::Result<String> {
    if let Some(sort) = sort {
        let col = check_column(schema, &sort.column)?;
        let dir = if sort.desc { "DESC" } else { "ASC" };
        return Ok(format!("ORDER BY {} {dir}", quote_ident(&col.name)));
    }
    let pk = schema.pk_columns();
    if pk.is_empty() {
        // A WITHOUT ROWID table always has a PK, so no PK means rowid is valid.
        Ok("ORDER BY rowid ASC".to_string())
    } else {
        let parts: Vec<String> = pk
            .iter()
            .map(|name| format!("{} ASC", quote_ident(name)))
            .collect();
        Ok(format!("ORDER BY {}", parts.join(", ")))
    }
}

/// The page query: every column, filters/search, order and pagination.
pub fn build_select(
    schema: &TableSchema,
    filters: &[D1Filter],
    search: &str,
    sort: Option<&D1Sort>,
    page: i64,
    page_size: i64,
    redacted: &BTreeSet<String>,
) -> anyhow::Result<String> {
    let columns: Vec<String> = schema
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect();
    let mut sql = format!(
        "SELECT {} FROM {}",
        columns.join(", "),
        quote_ident(&schema.name)
    );
    if let Some(where_) = where_clause(schema, filters, search, redacted)? {
        sql.push_str(&format!(" WHERE {where_}"));
    }
    sql.push_str(&format!(" {}", order_clause(schema, sort)?));
    let offset = page.max(0) * page_size;
    sql.push_str(&format!(" LIMIT {page_size} OFFSET {offset}"));
    Ok(sql)
}

/// COUNT(*) under the same filters/search as the page query.
pub fn build_count(
    schema: &TableSchema,
    filters: &[D1Filter],
    search: &str,
    redacted: &BTreeSet<String>,
) -> anyhow::Result<String> {
    let mut sql = format!("SELECT COUNT(*) AS n FROM {}", quote_ident(&schema.name));
    if let Some(where_) = where_clause(schema, filters, search, redacted)? {
        sql.push_str(&format!(" WHERE {where_}"));
    }
    Ok(sql)
}

/// Validate a write/delete key: every column exists, and the key names exactly
/// the PK (or every column when the table has no PK).
fn check_key(schema: &TableSchema, key: &BTreeMap<String, Option<String>>) -> anyhow::Result<()> {
    if key.is_empty() {
        bail!("needs a key");
    }
    for name in key.keys() {
        check_column(schema, name)?;
    }
    let given: BTreeSet<&str> = key.keys().map(String::as_str).collect();
    let pk = schema.pk_columns();
    if pk.is_empty() {
        let all: BTreeSet<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        if given != all {
            bail!("table has no primary key: the key must name every column");
        }
    } else {
        let expected: BTreeSet<&str> = pk.into_iter().collect();
        if given != expected {
            bail!("key must match the primary key");
        }
    }
    Ok(())
}

/// `col = value` / `col IS NULL` conjunctions for a key.
fn key_conditions(
    schema: &TableSchema,
    key: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<String> {
    check_key(schema, key)?;
    let mut out: Vec<String> = Vec::new();
    for (name, value) in key {
        let col = check_column(schema, name)?;
        out.push(match value {
            None => format!("{} IS NULL", quote_ident(name)),
            Some(v) => format!(
                "{} = {}",
                quote_ident(name),
                literal(&col.col_type, Some(v))
            ),
        });
    }
    Ok(out.join(" AND "))
}

pub fn build_insert(
    schema: &TableSchema,
    values: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<String> {
    if values.is_empty() {
        bail!("no values");
    }
    let mut names: Vec<String> = Vec::new();
    let mut vals: Vec<String> = Vec::new();
    for (name, value) in values {
        let col = check_column(schema, name)?;
        names.push(quote_ident(name));
        vals.push(literal(&col.col_type, value.as_deref()));
    }
    Ok(format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_ident(&schema.name),
        names.join(", "),
        vals.join(", ")
    ))
}

pub fn build_update(
    schema: &TableSchema,
    values: &BTreeMap<String, Option<String>>,
    key: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<String> {
    if values.is_empty() {
        bail!("no values");
    }
    let mut sets: Vec<String> = Vec::new();
    for (name, value) in values {
        let col = check_column(schema, name)?;
        sets.push(format!(
            "{} = {}",
            quote_ident(name),
            literal(&col.col_type, value.as_deref())
        ));
    }
    Ok(format!(
        "UPDATE {} SET {} WHERE {}",
        quote_ident(&schema.name),
        sets.join(", "),
        key_conditions(schema, key)?
    ))
}

pub fn build_delete(
    schema: &TableSchema,
    key: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<String> {
    Ok(format!(
        "DELETE FROM {} WHERE {}",
        quote_ident(&schema.name),
        key_conditions(schema, key)?
    ))
}

/// One atomic batch of DELETEs, each followed by `changes()` so the caller can
/// total the rows actually removed. `cello d1 execute` brackets several
/// statements in one transaction, so a failure rolls the whole batch back.
pub fn build_delete_keys(
    schema: &TableSchema,
    keys: &[BTreeMap<String, Option<String>>],
) -> anyhow::Result<String> {
    if keys.is_empty() {
        bail!("no keys");
    }
    if keys.len() > MAX_DELETE_KEYS {
        bail!("at most {MAX_DELETE_KEYS} rows per delete");
    }
    let mut sql = String::new();
    for key in keys {
        sql.push_str(&format!(
            "DELETE FROM {} WHERE {}; SELECT changes() AS n; ",
            quote_ident(&schema.name),
            key_conditions(schema, key)?
        ));
    }
    Ok(sql
        .trim_end_matches(|c: char| c == ';' || c.is_whitespace())
        .to_string())
}

/// One count statement per table, run as one `--batch` exec.
///
/// Never `SELECT … UNION ALL …`: Cello applies workerd's SQLite budgets to
/// every cell, and `SQLITE_LIMIT_COMPOUND_SELECT` is 5 there, so a database
/// with a sixth table failed the whole listing ("too many terms in compound
/// SELECT", which the unterminated SQL then reported as "incomplete").
pub fn build_table_counts(tables: &[String]) -> Vec<String> {
    tables
        .iter()
        .map(|name| format!("SELECT COUNT(*) AS n FROM {}", quote_ident(name)))
        .collect()
}

// ---------------------------------------------------------------------------
// Cello plumbing
// ---------------------------------------------------------------------------

/// `POST /d1/*` against one target's fleet, over its internal admin
/// listener. Holds the resolved admin surface so a multi-exec operation
/// pays the token mint once.
struct D1 {
    admin: Admin,
    database_id: String,
    snapshot_cap: u64,
}

/// A D1 database name bound for a `cello d1` positional: nonempty and never
/// leading with `-`. Cello's parser has no `--` terminator, so a dash-led
/// name either refuses as a missing database or parses as an option. The
/// name itself resolves against the deployed project's declared databases
/// downstream; this only keeps option-shaped input off the argv.
fn database_id_ok(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('-')
}

impl D1 {
    async fn connect(
        cfg: &Config,
        pool: &SqlitePool,
        store: TargetStore<'_>,
        database_id: &str,
    ) -> anyhow::Result<D1> {
        if !database_id_ok(database_id) {
            anyhow::bail!("invalid database");
        }
        ensure_deployed_source(cfg, store.app).await?;
        let admin = Admin::resolve(cfg, pool, store).await?;
        Ok(D1 {
            admin,
            database_id: database_id.to_string(),
            snapshot_cap: cfg.snapshot_max_bytes,
        })
    }

    /// One `POST /d1/execute` statement (or several) against the target's
    /// fleet. Single place where tenant-DB SQL meets the fleet: callers pass
    /// validated SQL only — never raw browser input.
    async fn exec(&self, sql: &str, json: bool) -> anyhow::Result<String> {
        let sets = self.exec_sets(sql, admin::D1_TIMEOUT).await?;
        if !json {
            return Ok(String::new());
        }
        // The CLI's one-object-per-line printing, in SELECT order: every
        // consumer below parses exactly this.
        let mut out = String::new();
        for answer in &sets {
            for row in answer_ordered_pairs(answer) {
                out.push_str(&row_to_json_line(&row));
                out.push('\n');
            }
        }
        Ok(out)
    }

    /// Several whole statements in one `POST /d1/execute` call: the worker's
    /// `db.exec()` fallback for compound bodies the splitter cannot divide
    /// (a trigger body hides inner semicolons, so the batch path's
    /// single-statement prepare refuses it). The SQL rides the JSON body,
    /// never the argv.
    async fn exec_file(&self, sql: &str) -> anyhow::Result<()> {
        self.exec_sets(sql, admin::D1_TIMEOUT).await?;
        Ok(())
    }

    /// One `POST /d1/execute` call replaying a dump already on disk (a
    /// snapshot restore): the file is bounded by the service's snapshot
    /// gate before this call, and `POST /d1/execute` runs it as-is — like
    /// the string path but without the 1 MiB statement cap. The 300 s
    /// deadline matches the export side: a 32 MiB replay can run past the
    /// 30 s query budget.
    async fn exec_dump_file(&self, src: &std::path::Path) -> anyhow::Result<()> {
        let sql = tokio::fs::read_to_string(src)
            .await
            .with_context(|| "read restore dump")?;
        self.exec_sets(&sql, admin::D1_EXPORT_TIMEOUT).await?;
        Ok(())
    }

    /// `POST /d1/execute` with an explicit deadline: the envelope's result
    /// sets in order (as the CLI's one-object-per-line printing was
    /// ordered).
    async fn exec_sets(&self, sql: &str, timeout: Duration) -> anyhow::Result<Vec<Value>> {
        let body = serde_json::json!({
            "database_id": self.database_id,
            "sql": sql,
        });
        let (status, bytes) = self.admin.post_json("/d1/execute", &body, timeout).await?;
        let value = ok_json("execute", status, &bytes)?;
        Ok(value
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Several independent statements in one `POST /d1/batch` call: one
    /// transaction instead of one call per statement. Returns one row-set
    /// per statement, in order. Every element must be a single statement
    /// (the batch path prepares each one).
    async fn exec_batch(
        &self,
        stmts: &[String],
    ) -> anyhow::Result<Vec<Vec<serde_json::Map<String, Value>>>> {
        let statements: Vec<Value> = stmts
            .iter()
            .map(|sql| serde_json::json!({ "sql": sql, "params": [] }))
            .collect();
        let body = serde_json::json!({
            "database_id": self.database_id,
            "statements": statements,
        });
        let (status, bytes) = self
            .admin
            .post_json("/d1/batch", &body, admin::D1_TIMEOUT)
            .await?;
        let value = ok_json("batch", status, &bytes)?;
        batch_answer_sets(&value, stmts.len())
    }
}

/// Classify an answered admin call: 200 parses as the operation answer; a
/// 400 naming the engine's own refusal becomes [`TenantSqlError`] (quoted
/// back downstream, exactly like the CLI's engine line); anything else is
/// an anyhow chain the data-plane boundary scrubs — while the internal
/// matchers (`unopened_database`, `missing_table`) still scan it.
fn ok_json(action: &str, status: reqwest::StatusCode, body: &[u8]) -> anyhow::Result<Value> {
    if status == reqwest::StatusCode::OK {
        return serde_json::from_slice(body)
            .with_context(|| format!("the fleet admin answered {action} with an unreadable body"));
    }
    Err(refused("d1", action, status, body))
}

/// The error for an answered-but-failed admin call: a 400 naming the
/// engine's own refusal becomes [`TenantSqlError`] (quoted back downstream,
/// exactly like the CLI's engine line); anything else is an anyhow chain
/// the data-plane boundary scrubs — while the internal matchers
/// (`unopened_database`, `missing_table`) still scan it.
pub(crate) fn refused(
    backend: &str,
    action: &str,
    status: reqwest::StatusCode,
    body: &[u8],
) -> anyhow::Error {
    tracing::warn!(
        backend,
        action,
        %status,
        body = %String::from_utf8_lossy(body).trim(),
        "fleet admin call failed"
    );
    let raw = cell_error_text(body);
    if status == reqwest::StatusCode::BAD_REQUEST && is_engine_error_line(&raw) {
        // The line rides the context as well as the typed carrier, so the
        // chain matchers (`missing_table` on the outer message) keep working
        // exactly like the CLI failure text did.
        return anyhow::Error::new(TenantSqlError::new(raw.clone()))
            .context(format!("fleet {backend} {action} failed: {raw}"));
    }
    anyhow::anyhow!("fleet {backend} {action} failed: {raw}")
}

/// The refusal text of an answered-but-failed admin call: the cell's own
/// `{"error":...}` when it names one, else the raw body truncated.
fn cell_error_text(body: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            return capped_error(error.to_string());
        }
    }
    capped_error(String::from_utf8_lossy(body).into_owned())
}

/// Cap an admin error line the way the CLI failure lines were capped: the
/// first line, bounded, never the whole body.
fn capped_error(mut text: String) -> String {
    if let Some(line) = text.lines().next() {
        text = line.to_string();
    }
    if text.len() > 1024 {
        text.truncate(1024);
    }
    if text.is_empty() {
        text = "the fleet admin refused without a message".to_string();
    }
    text
}

/// One exec answer's rows as SELECT-ordered pairs: columns zipped with each
/// row's cells. A repeated name keeps its first position and its last
/// value, as the CLI's row printer did.
fn answer_ordered_pairs(answer: &Value) -> Vec<Vec<(String, Value)>> {
    let columns: Vec<&str> = answer
        .get("columns")
        .and_then(Value::as_array)
        .map(|columns| columns.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let rows = answer
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    rows.iter()
        .filter_map(Value::as_array)
        .map(|cells| {
            let mut pairs: Vec<(String, Value)> = Vec::with_capacity(columns.len());
            for (name, cell) in columns.iter().zip(cells.iter()) {
                if let Some(slot) = pairs.iter_mut().find(|(seen, _)| seen == name) {
                    slot.1 = cell.clone();
                } else {
                    pairs.push((name.to_string(), cell.clone()));
                }
            }
            pairs
        })
        .collect()
}

/// One exec answer's rows keyed by column name (the crate `Map`'s sort),
/// like the Worker's `batch()` result rows the batch path used to parse.
fn answer_maps(answer: &Value) -> Vec<serde_json::Map<String, Value>> {
    answer_ordered_pairs(answer)
        .into_iter()
        .map(|pairs| pairs.into_iter().collect())
        .collect()
}

/// One CLI-equivalent JSON row line, keys in SELECT order.
fn row_to_json_line(pairs: &[(String, Value)]) -> String {
    let mut out = String::from("{");
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"?\"".to_string()));
        out.push(':');
        out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()));
    }
    out.push('}');
    out
}

/// `POST /d1/batch` answers: one JSON array shaped like the Worker's
/// `batch()` result, one element per statement in order. Returns one row-set
/// per statement. A length mismatch is a contract break, not an empty page.
fn batch_answer_sets(
    value: &Value,
    expected: usize,
) -> anyhow::Result<Vec<Vec<serde_json::Map<String, Value>>>> {
    let items = value
        .as_array()
        .with_context(|| "the batch reply must be a JSON array")?;
    if items.len() != expected {
        bail!(
            "the batch reply carries {} result(s) for {expected} statement(s)",
            items.len()
        );
    }
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            bail!("batch result {index} carries a non-object answer");
        }
    }
    Ok(items.iter().map(answer_maps).collect())
}
/// Whether an admin refusal line is the engine's own refusal about the
/// tenant's SQL — safe to quote back — rather than runner/fleet internals.
/// Engine failures carry the `D1_*` family prefix (`D1_ERROR`,
/// `D1_EXEC_ERROR`, `D1_TYPE_ERROR`); everything else (node addresses,
/// store errors) is only in the runner log.
fn is_engine_error_line(line: &str) -> bool {
    line.starts_with("D1_ERROR:")
        || line.starts_with("D1_EXEC_ERROR:")
        || line.starts_with("D1_TYPE_ERROR:")
}
/// A failed admin call carrying its engine refusal: the tenant's own engine
/// error about the tenant's own SQL carries no runner internals (the request,
/// bucket and generated SQL stay in the runner log), so the data plane may
/// quote it back — a migration failure then reads as the constraint or
/// syntax error it is, instead of the scrubbed store outage. Only
/// [`is_engine_error_line`] lines become this type; everything else stays a
/// plain (scrubbed-at-the-boundary) error. Carried as a typed anyhow error
/// so callers can extract it from the chain without fingerprinting message
/// text; [`Display`] stays the bare line so existing string checks
/// ([`missing_table`]) keep working.
#[derive(Debug)]
pub struct TenantSqlError(String);

impl TenantSqlError {
    pub(crate) fn new(message: String) -> Self {
        Self(message)
    }

    /// The pre-scrubbed line, safe to show the tenant.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TenantSqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TenantSqlError {}

/// The tenant-safe engine line carried anywhere in the chain, if the failure
/// is the engine's own refusal about the tenant's SQL (see
/// [`is_engine_error_line`]). Read and write data-plane boundaries quote
/// this back; everything else scrubs to the generic store error.
pub fn tenant_sql_message(error: &anyhow::Error) -> Option<String> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<TenantSqlError>())
        .map(|tenant| tenant.message().to_string())
}

/// Whether the fleet refused because the D1 cell has never been opened. The
/// cell is created empty on first use, so this is "no tables yet", not a failure.
pub(crate) fn unopened_database(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("no db for ")
}

/// Whether the app has any deployed source to resolve databases against: a
/// project that was never pushed reads as "no deployed source", exactly as
/// the checkout gate read before the HTTP cutover (the fleet resolves the
/// live wrangler config itself now, so nothing is materialized here).
async fn ensure_deployed_source(cfg: &Config, app: &crate::models::App) -> anyhow::Result<()> {
    let bare = forge::read_mirror_cfg(cfg, &app.slug).await?;
    if forge::read_rev(&bare, app, None).await?.is_none() {
        bail!("no deployed source — push to main first");
    }
    Ok(())
}

/// Parse `--json` output: one JSON object per line (informational lines are
/// skipped; the CLI writes them to stderr, but be tolerant).
fn parse_json_rows(out: &str) -> Vec<serde_json::Map<String, Value>> {
    out.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .collect()
}

/// Parse `--json` output like [`parse_json_rows`], but keep each row's keys
/// in emission order instead of the crate `Map`'s alphabetical sort
/// (`preserve_order` stays off: plan hashes depend on sorted keys). Only
/// the raw-query path uses this, so positional `raw()` rows match whatever
/// order the columns arrive in. Duplicate names merge into the first
/// column — Cello emits an object, so a second same-named key has no
/// positional row to keep it in.
///
/// Live, columns still arrive alphabetically: Cello builds its `--json`
/// row objects by collecting into a `Map` too (`d1_cli.rs`, no
/// `preserve_order` there either), so the emission order this preserves is
/// already sorted. SELECT order needs Cello to print the result's
/// `columns` with positional rows; until then this keeps the runner from
/// re-sorting a producer that does preserve order.
fn parse_json_rows_ordered(out: &str) -> Vec<Vec<(String, Value)>> {
    out.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<OrderedRow>(line).ok())
        .map(|row| row.0)
        .collect()
}

/// One JSON object row with its keys in emission order. Deserializing
/// through [`MapAccess`] streams keys in document order regardless of the
/// crate `Map`'s sort, so nesting, escapes and unicode come free from the
/// [`Value`] deserializer instead of a hand-rolled scanner.
struct OrderedRow(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for OrderedRow {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(OrderedRowVisitor)
    }
}

struct OrderedRowVisitor;

impl<'de> Visitor<'de> for OrderedRowVisitor {
    type Value = OrderedRow;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON object row")
    }

    fn visit_map<A>(self, mut map: A) -> Result<OrderedRow, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut pairs = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<Value>()?;
            // First wins, like [`shape_ordered_rows`]: a duplicate name has
            // no positional row to keep it in.
            if !pairs.iter().any(|(seen, _)| seen == &key) {
                pairs.push((key, value));
            }
        }
        Ok(OrderedRow(pairs))
    }
}

/// Shape ordered rows into the raw-query page: columns in first-seen order,
/// every row's cells in that order (`None` = SQL NULL or a missing key).
/// Pure so the emission-order contract stays unit-testable without a store.
fn shape_ordered_rows(
    parsed: Vec<Vec<(String, Value)>>,
) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let mut columns: Vec<String> = Vec::new();
    for row in &parsed {
        for (key, _) in row {
            if !columns.iter().any(|c| c == key) {
                columns.push(key.clone());
            }
        }
    }
    let rows = parsed
        .into_iter()
        .map(|row| {
            columns
                .iter()
                .map(|col| {
                    row.iter()
                        .find(|(key, _)| key == col)
                        .map(|(_, value)| cell_value(value))
                        .unwrap_or(None)
                })
                .collect()
        })
        .collect();
    (columns, rows)
}

/// One `POST /d1/batch` call against the target's fleet: one transaction
/// for the whole statement list. The row-sets are discarded — this is the
/// write path (migration apply, tracking-table writes). Every element must
/// be a single statement (the batch path prepares each one); callers split
/// first.
pub async fn d1_exec_batch_raw(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    stmts: &[String],
) -> anyhow::Result<()> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    d1.exec_batch(stmts).await?;
    Ok(())
}

/// One `POST /d1/execute` call against the target's fleet: the whole SQL
/// runs as-is (multi-statement included), like the worker's `db.exec()`
/// fallback for compound bodies the splitter cannot divide. Row-sets are
/// discarded — this is the write path for whole-file migration bodies.
pub async fn d1_exec_sql_raw(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    sql: &str,
) -> anyhow::Result<()> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    d1.exec_file(sql).await
}

/// Wipe every user table and view, then replay one dump file against the
/// target's fleet: a snapshot restore. The wipe runs first so the dump's
/// own `CREATE TABLE` statements (including the engine's `d1_migrations`
/// bookkeeping) land on an empty database instead of failing with
/// "already exists" — replaying a full export onto live tables 500s. A
/// database whose cell was never opened has nothing to wipe: the replay
/// alone still restores it.
pub async fn d1_restore_dump_file(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    dump: &std::path::Path,
) -> anyhow::Result<()> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    reset_database(&d1).await?;
    d1.exec_dump_file(dump).await
}

/// Drop every user table and view (views first, so a view never outlives
/// the table it selects from). Names come from `sqlite_master`, never from
/// tenant input, and are quoted — the only identifier splicing in this
/// path. Pure statement building lives in [`reset_statements`] so the order
/// and quoting stay unit-testable without a fleet.
async fn reset_database(d1: &D1) -> anyhow::Result<()> {
    let out = match d1
        .exec(
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
            true,
        )
        .await
    {
        Ok(out) => out,
        Err(error) if unopened_database(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let found: Vec<(String, String)> = parse_json_rows(&out)
        .iter()
        .filter_map(|row| {
            let name = json_str(row, "name")?.to_string();
            // Cello's D1 authorizer denies every touch of its reserved
            // names from tenant SQL (SQLITE_AUTH, the CI e2e restore 500):
            // they stay with the live database, and the engine's own
            // export leaves them out of the dump, so there is nothing to
            // recreate on replay.
            if reserved_sql_name(&name) {
                return None;
            }
            Some((name, json_str(row, "type")?.to_string()))
        })
        .collect();
    let stmts = reset_statements(&found);
    if stmts.is_empty() {
        return Ok(());
    }
    d1.exec_batch(&stmts).await.map(|_| ())
}

/// Names Cello's D1 authorizer refuses from tenant SQL: its `_cf_` engine
/// tables and the ltx replicator's control tables (mirrors
/// `cello::storage::is_reserved_sql_name`). Pure, so the skip is
/// unit-testable without a fleet.
fn reserved_sql_name(name: &str) -> bool {
    name.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("_cf_"))
        || name.eq_ignore_ascii_case("_litestream_seq")
        || name.eq_ignore_ascii_case("_litestream_lock")
}

/// `DROP` statements for one wipe: views before tables, empty names skipped,
/// everything quoted. Pure, so the restore order is pinned without a fleet.
pub(crate) fn reset_statements(found: &[(String, String)]) -> Vec<String> {
    let mut views = Vec::new();
    let mut tables = Vec::new();
    for (name, kind) in found {
        if name.is_empty() {
            continue;
        }
        if kind == "view" {
            views.push(format!("DROP VIEW {}", quote_ident(name)));
        } else {
            tables.push(format!("DROP TABLE {}", quote_ident(name)));
        }
    }
    views.extend(tables);
    views
}

/// One `POST /d1/export` against the target's fleet: the pre-migration
/// snapshot dump, written to `out`. The reply streams with the snapshot cap
/// enforced across chunks (like the restore gate bounds the replay), so a
/// large database cannot swell the runner past what the restore would
/// accept; the cap is checked on the content length first, failing fast
/// before a byte is read. A dump can scan a large database, so this carries
/// the deploy's 300 s timeout rather than the 30 s query one.
pub async fn d1_export_dump(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    out: &std::path::Path,
) -> anyhow::Result<()> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let cap = d1.snapshot_cap;
    let body = serde_json::json!({ "database_id": d1.database_id });
    let response = d1
        .admin
        .post_stream("/d1/export", &body, admin::D1_EXPORT_TIMEOUT)
        .await?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        let bytes = response
            .bytes()
            .await
            .with_context(|| "read the fleet export refusal")?;
        return Err(refused("d1", "export", status, &bytes));
    }
    if let Some(len) = response.content_length() {
        if len > cap {
            anyhow::bail!("d1 export exceeded the snapshot cap of {cap} bytes");
        }
    }
    use futures::StreamExt as _;
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| "read the fleet export stream")?;
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > cap {
            anyhow::bail!("d1 export exceeded the snapshot cap of {cap} bytes");
        }
    }
    let value: Value =
        serde_json::from_slice(&bytes).with_context(|| "parse the export reply as JSON")?;
    let sql = value
        .get("sql")
        .and_then(Value::as_str)
        .with_context(|| "the export reply carries no SQL dump")?;
    tokio::fs::write(out, sql)
        .await
        .with_context(|| "write the snapshot dump")?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// One cell as the UI sees it: NULL → null, numbers stringified exactly,
/// blobs as `x'hex'`.
fn cell_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.to_string()),
        Value::Array(items) => {
            let bytes: Vec<u8> = items
                .iter()
                .filter_map(|item| item.as_u64().map(|n| n as u8))
                .collect();
            Some(format!("x'{}'", hex(&bytes)))
        }
        other => Some(other.to_string()),
    }
}

fn json_i64(row: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    row.get(key).and_then(|v| v.as_i64())
}

fn json_str<'a>(row: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    row.get(key).and_then(|v| v.as_str())
}

/// Real, user-facing table names, alphabetically.
async fn table_names(d1: &D1) -> anyhow::Result<Vec<String>> {
    let out = d1.exec("PRAGMA table_list", true).await?;
    let mut names: Vec<String> = Vec::new();
    for row in parse_json_rows(&out) {
        if json_str(&row, "type") != Some("table") {
            continue;
        }
        let Some(name) = json_str(&row, "name") else {
            continue;
        };
        if !visible_table(name) {
            continue;
        }
        names.push(name.to_string());
    }
    names.sort();
    Ok(names)
}

/// Columns from `PRAGMA table_info` rows (empty = unknown table).
fn parse_columns(rows: &[serde_json::Map<String, Value>]) -> Vec<D1Column> {
    let mut columns = Vec::new();
    for row in rows {
        let Some(name) = json_str(row, "name") else {
            continue;
        };
        columns.push(D1Column {
            name: name.to_string(),
            col_type: json_str(row, "type").unwrap_or("").to_string(),
            not_null: json_i64(row, "notnull").unwrap_or(0) != 0,
            default_value: row.get("dflt_value").and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }),
            pk: json_i64(row, "pk").unwrap_or(0),
        });
    }
    columns
}

/// Columns from `PRAGMA table_info` (empty = unknown table).
async fn load_columns(d1: &D1, table: &str) -> anyhow::Result<Vec<D1Column>> {
    let out = d1
        .exec(&format!("PRAGMA table_info({})", quote_ident(table)), true)
        .await?;
    Ok(parse_columns(&parse_json_rows(&out)))
}

/// `table_info` only — enough to validate and build a read/write.
async fn load_table(d1: &D1, table: &str) -> anyhow::Result<TableSchema> {
    let columns = load_columns(d1, table).await?;
    if columns.is_empty() {
        bail!("unknown table {table}");
    }
    Ok(TableSchema {
        name: table.to_string(),
        columns,
    })
}

/// Full schema for the Definition view: columns, foreign keys, indexes, DDL.
/// Two subprocesses at most: one batch for the four table-level statements,
/// then one batch for every index's columns (the index names come from the
/// first batch, so the two cannot merge).
async fn load_schema(d1: &D1, table: &str) -> anyhow::Result<D1TableSchemaRaw> {
    let quoted = quote_ident(table);
    let sets = d1
        .exec_batch(&[
            format!("PRAGMA table_info({quoted})"),
            format!("PRAGMA foreign_key_list({quoted})"),
            format!("PRAGMA index_list({quoted})"),
            format!(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = {}",
                string_literal(table)
            ),
        ])
        .await?;
    let columns = parse_columns(&sets[0]);
    if columns.is_empty() {
        bail!("unknown table {table}");
    }

    let mut foreign_keys = Vec::new();
    for row in &sets[1] {
        let (Some(from), Some(ftable), Some(to)) = (
            json_str(row, "from"),
            json_str(row, "table"),
            json_str(row, "to"),
        ) else {
            continue;
        };
        foreign_keys.push(D1ForeignKey {
            from: from.to_string(),
            table: ftable.to_string(),
            to: to.to_string(),
        });
    }

    let mut metas: Vec<(String, bool)> = Vec::new();
    for row in &sets[2] {
        let Some(name) = json_str(row, "name") else {
            continue;
        };
        metas.push((name.to_string(), json_i64(row, "unique").unwrap_or(0) != 0));
    }
    let mut infos: Vec<Vec<serde_json::Map<String, Value>>> = Vec::new();
    if !metas.is_empty() {
        let stmts: Vec<String> = metas
            .iter()
            .map(|(name, _)| format!("PRAGMA index_info({})", quote_ident(name)))
            .collect();
        infos = d1.exec_batch(&stmts).await?;
    }
    let mut indexes = Vec::new();
    for ((name, unique), rows) in metas.into_iter().zip(infos.iter()) {
        let mut cols: Vec<(i64, String)> = Vec::new();
        for info in rows {
            let Some(col) = json_str(info, "name") else {
                continue;
            };
            cols.push((json_i64(info, "seqno").unwrap_or(0), col.to_string()));
        }
        cols.sort_by_key(|(seqno, _)| *seqno);
        indexes.push(D1Index {
            name,
            unique,
            columns: cols.into_iter().map(|(_, col)| col).collect(),
        });
    }

    let sql = sets[3]
        .iter()
        .find_map(|row| json_str(row, "sql").map(str::to_string));

    Ok(D1TableSchemaRaw {
        table: table.to_string(),
        columns,
        foreign_keys,
        indexes,
        sql,
    })
}

// ---------------------------------------------------------------------------
// Public operations
// ---------------------------------------------------------------------------

/// Tables plus row counts, one count statement per table in one batch.
pub async fn d1_tables(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
) -> anyhow::Result<D1Tables> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    // A declared database whose cell has never been opened has no tables
    // yet, and Cello says so as `no db for <scope>`. That is the same empty
    // view as a created-but-empty database, not a failed listing.
    let names = match table_names(&d1).await {
        Ok(names) => names,
        Err(error) if unopened_database(&error) => Vec::new(),
        Err(error) => return Err(error),
    };
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    if !names.is_empty() {
        let sets = d1.exec_batch(&build_table_counts(&names)).await?;
        for (name, rows) in names.iter().zip(&sets) {
            let count = rows.first().and_then(|row| json_i64(row, "n")).unwrap_or(0);
            counts.insert(name.clone(), count);
        }
    }
    let tables = names
        .into_iter()
        .map(|name| D1TableInfo {
            row_count: counts.get(&name).copied().unwrap_or(0),
            name,
        })
        .collect();
    Ok(D1Tables {
        database_id: database_id.to_string(),
        tables,
    })
}

/// One table's schema (the caller adds caps/locked/redacted/rowAction).
pub async fn d1_schema(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    table: &str,
) -> anyhow::Result<D1TableSchemaRaw> {
    if !visible_table(table) {
        bail!("unknown table");
    }
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    load_schema(&d1, table).await
}

/// Applied migration names for `noite fixture dump-schema` and the
/// error→replay bridge: the `d1_migrations` bookkeeping the dashboard path
/// deliberately hides behind [`visible_table`]. Returns an empty list when
/// the database was never migrated or its cell was never opened, so schema
/// dumps work on fresh databases too. Tenant SQL never reaches this
/// statement: both the table and the column are fixed.
pub async fn d1_migration_names(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
) -> anyhow::Result<Vec<String>> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let out = match d1
        .exec("SELECT name FROM d1_migrations ORDER BY name", true)
        .await
    {
        Ok(out) => out,
        Err(error) if unopened_database(&error) => return Ok(Vec::new()),
        Err(error) if missing_table(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for row in parse_json_rows(&out) {
        if let Some(name) = json_str(&row, "name") {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// A `d1_migrations` read against a database that was never migrated:
/// Cello reports the missing table instead of an empty set.
fn missing_table(error: &anyhow::Error) -> bool {
    error.to_string().contains("no such table")
}

/// One server-side page of rows plus the total under the same filters/search.
pub async fn d1_rows(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    query: &D1RowsQuery,
) -> anyhow::Result<D1Rows> {
    if !visible_table(&query.table) {
        bail!("unknown table");
    }
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let schema = load_table(&d1, &query.table).await?;
    let redacted: BTreeSet<String> = BTreeSet::new();
    let page_size = query.page_size.clamp(MIN_PAGE_SIZE, MAX_PAGE_SIZE);
    let page = query.page.max(0);
    let select = build_select(
        &schema,
        &query.filters,
        &query.search,
        query.sort.as_ref(),
        page,
        page_size,
        &redacted,
    )?;
    let count = build_count(&schema, &query.filters, &query.search, &redacted)?;
    // One batch: one subprocess, and the page and its total share a snapshot.
    let sets = d1.exec_batch(&[select, count]).await?;

    let columns: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    for row in &sets[0] {
        rows.push(
            columns
                .iter()
                .map(|col| cell_value(row.get(col).unwrap_or(&Value::Null)))
                .collect(),
        );
    }
    let total = sets[1]
        .iter()
        .find_map(|row| json_i64(row, "n"))
        .unwrap_or(0);
    Ok(D1Rows {
        table: query.table.clone(),
        columns,
        rows,
        total,
        page,
        page_size,
    })
}

/// Curated single-statement write (insert/update/delete).
#[allow(clippy::too_many_arguments)]
pub async fn d1_write(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    op: &str,
    table: &str,
    values: &BTreeMap<String, Option<String>>,
    key: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<()> {
    if !visible_table(table) {
        bail!("unknown table");
    }
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let schema = load_table(&d1, table).await?;
    let sql = match op {
        "insert" => build_insert(&schema, values)?,
        "update" => build_update(&schema, values, key)?,
        "delete" => build_delete(&schema, key)?,
        other => bail!("unknown op {other}"),
    };
    d1.exec(&sql, false).await?;
    Ok(())
}

/// Delete 1..100 rows by key. One exec = one transaction: all-or-nothing.
pub async fn d1_delete_rows(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    table: &str,
    keys: &[BTreeMap<String, Option<String>>],
) -> anyhow::Result<u64> {
    if !visible_table(table) {
        bail!("unknown table");
    }
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let schema = load_table(&d1, table).await?;
    let sql = build_delete_keys(&schema, keys)?;
    let out = d1.exec(&sql, true).await?;
    let deleted: i64 = parse_json_rows(&out)
        .iter()
        .filter_map(|row| json_i64(row, "n"))
        .sum();
    Ok(deleted.max(0) as u64)
}

/// One raw read statement's rows: the union of the row objects' keys in
/// first-seen order, then every row's cells in that order (`None` = SQL
/// NULL). `truncated` is true when the row or byte cap cut the tail, so a
/// capped page never passes as complete.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RawQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

/// Largest raw-query page the runner serves: callers clamp into
/// `1..=RAW_QUERY_MAX_ROWS` first, and the byte cap below bounds wide rows.
pub const RAW_QUERY_MAX_ROWS: usize = 100;
/// Byte budget for one raw-query page (column names plus cell text): the
/// tail is cut and `truncated` set rather than serving megabytes of JSON.
pub const RAW_QUERY_MAX_BYTES: usize = 262_144;

/// Keep the column header plus the longest row prefix that fits `max_bytes`.
/// Byte cost is the column names once plus every kept cell's text length; a
/// row that would overflow is cut whole (never half a row). Pure so the caps
/// stay unit-testable without a store.
pub fn fit_query_rows(
    columns: &[String],
    rows: Vec<Vec<Option<String>>>,
    max_bytes: usize,
) -> (Vec<Vec<Option<String>>>, bool) {
    let mut budget = columns.iter().map(|c| c.len()).sum::<usize>();
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        let cost = row
            .iter()
            .flatten()
            .map(|cell| cell.len() + 1)
            .sum::<usize>();
        if budget + cost > max_bytes && !kept.is_empty() {
            return (kept, true);
        }
        budget += cost;
        kept.push(row);
    }
    (kept, false)
}

/// Wrap a leading `SELECT`/`VALUES` statement so the engine stops after
/// `limit + 1` rows: Cello can otherwise return up to 100,000 rows (32 MiB)
/// that the runner parses only to cut down to the page. The extra row is
/// the truncation signal, never served. Anything else (`EXPLAIN`, a leading
/// `WITH`, …) runs as-is behind the post-hoc caps. Pure so the wrapping
/// stays unit-testable without a store.
pub fn wrap_limited(sql: &str, limit: usize) -> Option<String> {
    let mut rest = sql.trim_start();
    loop {
        if let Some(tail) = rest.strip_prefix("--") {
            let end = tail.find('\n').map(|i| i + 1).unwrap_or(tail.len());
            rest = tail[end..].trim_start();
        } else if let Some(tail) = rest.strip_prefix("/*") {
            let end = tail.find("*/")?;
            rest = tail[end + 2..].trim_start();
        } else {
            break;
        }
    }
    let word_len = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    match rest[..word_len].to_ascii_uppercase().as_str() {
        "SELECT" | "VALUES" => Some(format!("SELECT * FROM ({sql}) LIMIT {}", limit + 1)),
        _ => None,
    }
}

/// Run one caller-validated SQL statement (`cello d1 execute --json`) and
/// shape its rows like [`D1Rows`]. The statement is single-statement
/// validated by the caller and gated on `project:data:write`: this runs
/// exactly what it is given, once, under Cello's own subprocess timeout.
/// Leading `SELECT`/`VALUES` statements are wrapped so the engine stops
/// after `max_rows + 1` rows; anything else runs as-is. Rows past `max_rows`
/// (clamped above) are cut with `truncated` set, as is any tail past
/// [`RAW_QUERY_MAX_BYTES`].
pub async fn d1_query_raw(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    sql: &str,
    max_rows: usize,
) -> anyhow::Result<RawQueryResult> {
    d1_query_raw_inner(cfg, pool, store, database_id, sql, max_rows, true).await
}

/// Run caller-validated SQL exactly as given (`cello d1 execute --json`,
/// multi-statement included): the Void `d1/query` proxy path, which must
/// not rewrite the CLI's SQL. Trailing semicolons, multi-statement input
/// and trailing comments all run as-is; the row/byte caps below still bound
/// the page, with `truncated` set when any cap cuts the tail.
pub async fn d1_query_raw_unwrapped(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    sql: &str,
    max_rows: usize,
) -> anyhow::Result<RawQueryResult> {
    d1_query_raw_inner(cfg, pool, store, database_id, sql, max_rows, false).await
}

async fn d1_query_raw_inner(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    sql: &str,
    max_rows: usize,
    wrap: bool,
) -> anyhow::Result<RawQueryResult> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let limit = max_rows.clamp(1, RAW_QUERY_MAX_ROWS);
    let exec_sql;
    let sql = match wrap.then(|| wrap_limited(sql, limit)).flatten() {
        Some(wrapped) => {
            exec_sql = wrapped;
            exec_sql.as_str()
        }
        None => sql,
    };
    let out = d1.exec(sql, true).await?;
    // Ordered rows: columns follow Cello's emission order, never re-sorted
    // through the crate `Map`, so positional `raw()` rows always match the
    // columns. Every other caller reads by name and keeps the sorted parse.
    let parsed = parse_json_rows_ordered(&out);
    let truncated_rows = parsed.len() > limit;
    let (columns, rows) = shape_ordered_rows(parsed.into_iter().take(limit).collect());
    let (rows, truncated_bytes) = fit_query_rows(&columns, rows, RAW_QUERY_MAX_BYTES);
    Ok(RawQueryResult {
        columns,
        rows,
        truncated: truncated_rows || truncated_bytes,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, decltype: &str, pk: i64) -> D1Column {
        D1Column {
            name: name.to_string(),
            col_type: decltype.to_string(),
            not_null: false,
            default_value: None,
            pk,
        }
    }

    fn table(columns: Vec<D1Column>) -> TableSchema {
        TableSchema {
            name: "t".to_string(),
            columns,
        }
    }

    fn users() -> TableSchema {
        table(vec![
            col("id", "INTEGER", 1),
            col("name", "TEXT", 0),
            col("age", "REAL", 0),
            col("note", "TEXT", 0),
        ])
    }

    fn no_redactions() -> BTreeSet<String> {
        BTreeSet::new()
    }

    fn filter(column: &str, op: D1FilterOp, value: &str) -> D1Filter {
        D1Filter {
            column: column.to_string(),
            op,
            value: value.to_string(),
        }
    }

    /// Plain selects run wrapped so the engine stops early; the extra row
    /// is the truncation signal, never served.
    #[test]
    fn selects_wrap_with_limit_plus_one() {
        assert_eq!(
            wrap_limited("SELECT * FROM t", 10).as_deref(),
            Some("SELECT * FROM (SELECT * FROM t) LIMIT 11")
        );
        assert_eq!(
            wrap_limited("  -- comment\nVALUES (1), (2)", 100).as_deref(),
            Some("SELECT * FROM (  -- comment\nVALUES (1), (2)) LIMIT 101")
        );
        // Anything else runs as-is behind the post-hoc caps.
        assert_eq!(wrap_limited("EXPLAIN SELECT 1", 10), None);
        assert_eq!(
            wrap_limited("WITH x AS (SELECT 1) SELECT * FROM x", 10),
            None
        );
        assert_eq!(wrap_limited("DELETE FROM t", 10), None);
        assert_eq!(wrap_limited("", 10), None);
    }

    /// Only finite numbers stay bare: infinities and NaN would read as
    /// column names. Plain integers keep their text; other finite numbers
    /// are re-formatted canonically.
    #[test]
    fn non_finite_numbers_are_quoted() {
        assert_eq!(literal("INTEGER", Some("5")), "5");
        assert_eq!(literal("INTEGER", Some("-007")), "-7");
        assert_eq!(literal("REAL", Some("1.50")), "1.5");
        assert_eq!(literal("REAL", Some(".5")), "0.5");
        assert_eq!(literal("DOUBLE", Some("1e3")), "1000.0");
        assert_eq!(literal("INTEGER", Some("inf")), "'inf'");
        assert_eq!(literal("REAL", Some("-Infinity")), "'-Infinity'");
        assert_eq!(literal("REAL", Some("NaN")), "'NaN'");
        assert_eq!(literal("REAL", Some("1e999")), "'1e999'");
        assert_eq!(literal("TEXT", Some("inf")), "'inf'");
        assert_eq!(literal("INTEGER", None), "NULL");
    }

    #[test]
    fn filter_ops_render() {
        let t = users();
        let cases = [
            (D1FilterOp::Eq, "\"id\" = 7"),
            (D1FilterOp::Neq, "\"name\" <> 'bob'"),
            (D1FilterOp::Lt, "\"id\" < 7"),
            (D1FilterOp::Lte, "\"id\" <= 7"),
            (D1FilterOp::Gt, "\"id\" > 7"),
            (D1FilterOp::Gte, "\"id\" >= 7"),
            (D1FilterOp::Like, "\"name\" LIKE '%o%'"),
            (D1FilterOp::IsNull, "\"note\" IS NULL"),
            (D1FilterOp::NotNull, "\"note\" IS NOT NULL"),
        ];
        for (op, expected) in cases {
            let column = if matches!(op, D1FilterOp::IsNull | D1FilterOp::NotNull) {
                "note"
            } else if matches!(op, D1FilterOp::Like | D1FilterOp::Neq) {
                "name"
            } else {
                "id"
            };
            let value = if matches!(op, D1FilterOp::Like) {
                "%o%".to_string()
            } else if column == "name" {
                "bob".to_string()
            } else {
                "7".to_string()
            };
            let f = filter(column, op, &value);
            let sql = build_count(&t, &[f], "", &no_redactions()).unwrap();
            assert!(sql.ends_with(&format!("WHERE {expected}")), "{sql}");
        }
    }

    #[test]
    fn like_searches_escape_metacharacters() {
        let t = users();
        let f = filter("name", D1FilterOp::Like, "50%_\\x");
        let sql = build_select(&t, &[f], "", None, 0, 25, &no_redactions()).unwrap();
        // The user's LIKE pattern is taken as typed (its wildcards live).
        assert!(sql.contains("WHERE \"name\" LIKE '50%_\\x'"), "{sql}");
    }

    #[test]
    fn search_escapes_needle_and_quotes() {
        let t = users();
        let sql = build_select(&t, &[], "50%_\\'x", None, 0, 25, &no_redactions()).unwrap();
        // `%`, `_`, `\` become escaped; the quote doubles inside the literal.
        assert!(
            sql.contains("LIKE '%50\\%\\_\\\\''x%' ESCAPE '\\'"),
            "{sql}"
        );
        // Every column participates in the OR.
        for column in ["id", "name", "age", "note"] {
            assert!(
                sql.contains(&format!("CAST(\"{column}\" AS TEXT) LIKE")),
                "{sql}"
            );
        }
    }

    #[test]
    fn search_skips_redacted_columns() {
        let t = users();
        let redacted: BTreeSet<String> = ["name".to_string()].into_iter().collect();
        let sql = build_select(&t, &[], "ada", None, 0, 25, &redacted).unwrap();
        assert!(!sql.contains("CAST(\"name\" AS TEXT)"), "{sql}");
        assert!(sql.contains("CAST(\"id\" AS TEXT)"), "{sql}");
    }

    #[test]
    fn unknown_column_and_table_refused() {
        let t = users();
        let f = filter("nope", D1FilterOp::Eq, "1");
        assert!(build_count(&t, &[f], "", &no_redactions()).is_err());
        let sort = D1Sort {
            column: "nope".to_string(),
            desc: false,
        };
        assert!(build_select(&t, &[], "", Some(&sort), 0, 25, &no_redactions()).is_err());
        // A filter on a redacted column is refused (would leak by bisection).
        let redacted: BTreeSet<String> = ["name".to_string()].into_iter().collect();
        let f = filter("name", D1FilterOp::Eq, "x");
        assert!(build_count(&t, &[f], "", &redacted).is_err());
    }

    #[test]
    fn default_order_is_primary_key() {
        let t = table(vec![
            col("b", "TEXT", 2),
            col("a", "TEXT", 1),
            col("v", "TEXT", 0),
        ]);
        let sql = build_select(&t, &[], "", None, 0, 25, &no_redactions()).unwrap();
        assert!(sql.contains("ORDER BY \"a\" ASC, \"b\" ASC"), "{sql}");
    }

    #[test]
    fn default_order_is_rowid_without_pk() {
        let t = table(vec![col("a", "TEXT", 0), col("b", "TEXT", 0)]);
        let sql = build_select(&t, &[], "", None, 0, 25, &no_redactions()).unwrap();
        assert!(sql.contains("ORDER BY rowid ASC"), "{sql}");
    }

    #[test]
    fn explicit_sort_and_pagination() {
        let t = users();
        let sort = D1Sort {
            column: "age".to_string(),
            desc: true,
        };
        let sql = build_select(&t, &[], "", Some(&sort), 3, 50, &no_redactions()).unwrap();
        assert!(sql.contains("ORDER BY \"age\" DESC"), "{sql}");
        assert!(sql.ends_with("LIMIT 50 OFFSET 150"), "{sql}");
        // Pages before zero clamp.
        let sql = build_select(&t, &[], "", None, -4, 25, &no_redactions()).unwrap();
        assert!(sql.ends_with("LIMIT 25 OFFSET 0"), "{sql}");
    }

    #[test]
    fn too_many_filters_refused() {
        let t = users();
        let filters: Vec<D1Filter> = (0..=MAX_FILTERS)
            .map(|_| filter("id", D1FilterOp::Eq, "1"))
            .collect();
        assert!(build_count(&t, &filters, "", &no_redactions()).is_err());
    }

    #[test]
    fn null_and_empty_string_are_distinct() {
        let t = users();
        let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
        values.insert("name".to_string(), None);
        values.insert("note".to_string(), Some(String::new()));
        let sql = build_insert(&t, &values).unwrap();
        assert_eq!(
            sql,
            "INSERT INTO \"t\" (\"name\", \"note\") VALUES (NULL, '')"
        );
    }

    #[test]
    fn insert_omits_absent_columns() {
        let t = users();
        let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
        values.insert("name".to_string(), Some("ada".to_string()));
        let sql = build_insert(&t, &values).unwrap();
        assert_eq!(
            sql,
            "INSERT INTO \"t\" (\"name\") VALUES ('ada')".to_string()
        );
    }

    #[test]
    fn numeric_columns_stay_bare() {
        let t = users();
        let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
        values.insert("id".to_string(), Some("42".to_string()));
        values.insert("age".to_string(), Some("1e+300".to_string()));
        let sql = build_update(&t, &values, &pk_key("42")).unwrap();
        assert!(sql.contains("SET \"age\" = 1e300, \"id\" = 42"), "{sql}");
    }

    #[test]
    fn update_refuses_empty_values() {
        let t = users();
        let empty: BTreeMap<String, Option<String>> = BTreeMap::new();
        assert!(build_update(&t, &empty, &pk_key("1")).is_err());
    }

    fn pk_key(id: &str) -> BTreeMap<String, Option<String>> {
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("id".to_string(), Some(id.to_string()));
        key
    }

    #[test]
    fn key_must_match_primary_key() {
        let t = users();
        // Wrong column.
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("name".to_string(), Some("ada".to_string()));
        assert!(build_delete(&t, &key).is_err());
        // Missing PK column on a composite PK.
        let composite = table(vec![
            col("a", "TEXT", 1),
            col("b", "TEXT", 2),
            col("v", "TEXT", 0),
        ]);
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("a".to_string(), Some("x".to_string()));
        assert!(build_delete(&composite, &key).is_err());
        // Exact match is accepted.
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("a".to_string(), Some("x".to_string()));
        key.insert("b".to_string(), Some("y".to_string()));
        assert!(build_delete(&composite, &key).is_ok());
    }

    #[test]
    fn no_pk_key_must_name_every_column() {
        let t = table(vec![col("a", "TEXT", 0), col("b", "TEXT", 0)]);
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("a".to_string(), Some("x".to_string()));
        assert!(build_delete(&t, &key).is_err());
        key.insert("b".to_string(), Some("y".to_string()));
        assert!(build_delete(&t, &key).is_ok());
    }

    #[test]
    fn null_key_uses_is_null() {
        let t = users();
        let mut key: BTreeMap<String, Option<String>> = BTreeMap::new();
        key.insert("id".to_string(), None);
        let sql = build_delete(&t, &key).unwrap();
        assert_eq!(sql, "DELETE FROM \"t\" WHERE \"id\" IS NULL");
    }

    #[test]
    fn delete_keys_batch_is_atomic_and_counted() {
        let t = users();
        let keys = vec![pk_key("1"), pk_key("2")];
        let sql = build_delete_keys(&t, &keys).unwrap();
        assert_eq!(
            sql,
            "DELETE FROM \"t\" WHERE \"id\" = 1; SELECT changes() AS n; \
             DELETE FROM \"t\" WHERE \"id\" = 2; SELECT changes() AS n"
        );
    }

    #[test]
    fn delete_keys_bounds() {
        let t = users();
        assert!(build_delete_keys(&t, &[]).is_err());
        let too_many: Vec<BTreeMap<String, Option<String>>> = (0..=MAX_DELETE_KEYS)
            .map(|i| pk_key(&i.to_string()))
            .collect();
        assert!(build_delete_keys(&t, &too_many).is_err());
    }

    #[test]
    fn table_counts_are_one_statement_per_table() {
        let counts = build_table_counts(&[
            "account".to_string(),
            "verification".to_string(),
            "session".to_string(),
            "user".to_string(),
            "jwks".to_string(),
            "b'b".to_string(),
        ]);
        // One statement per table: Cello's workerd SQLite budget allows only
        // five `UNION ALL` terms, so a compound count broke every database
        // with more than five tables.
        assert_eq!(counts.len(), 6);
        assert_eq!(counts[0], "SELECT COUNT(*) AS n FROM \"account\"");
        assert_eq!(counts[5], "SELECT COUNT(*) AS n FROM \"b'b\"");
        for sql in &counts {
            assert!(!sql.contains("UNION"), "{sql}");
            // The `--batch` path prepares each element as exactly one statement.
            assert!(!sql.contains(';'), "{sql}");
        }
    }

    #[test]
    fn only_engine_lines_become_tenant_sql_errors() {
        // The engine's own refusals about the tenant's SQL quote back.
        assert!(is_engine_error_line("D1_ERROR: no such table: t"));
        assert!(is_engine_error_line(
            "D1_EXEC_ERROR: too many terms in compound SELECT"
        ));
        assert!(is_engine_error_line(
            "D1_TYPE_ERROR: cannot bind TEXT to INTEGER"
        ));
        // Runner/fleet internals never do: they go through the scrub
        // boundary instead (node addresses, store errors, refusals).
        assert!(!is_engine_error_line(
            "fleet d1 execute failed: reach the fleet admin at 127.0.0.1:22001: refused"
        ));
        assert!(!is_engine_error_line(
            "fleet d1 execute failed: the fleet has no internal listener"
        ));
        assert!(!is_engine_error_line(
            "the database refused the request (500): <html>…</html>"
        ));
        assert!(!is_engine_error_line(
            "fleet d1 batch failed: the store has no deployment bucket"
        ));
        assert!(!is_engine_error_line("no db for scope-abc"));
        assert!(!is_engine_error_line(
            "the fleet admin refused without a message"
        ));
    }

    #[test]
    fn ordered_rows_keep_select_order() {
        // The parser contract: keys stay in emission order, so an emitting
        // producer's `SELECT b, a` comes back as columns `[b, a]` with
        // matching positional cells. (Live, Cello itself emits sorted keys —
        // see `parse_json_rows_ordered` — so this pins the runner half.)
        let out = "{\"b\": 1, \"a\": \"x\"}\n{\"b\": 2, \"a\": null}\n";
        let (columns, rows) = shape_ordered_rows(parse_json_rows_ordered(out));
        assert_eq!(columns, vec!["b".to_string(), "a".to_string()]);
        assert_eq!(
            rows,
            vec![
                vec![Some("1".to_string()), Some("x".to_string())],
                vec![Some("2".to_string()), None],
            ]
        );
        // Informational lines and non-objects are skipped, like the
        // sorted parse.
        let out = "not json\n[1, 2]\n{\"z\": true}\n";
        let (columns, rows) = shape_ordered_rows(parse_json_rows_ordered(out));
        assert_eq!(columns, vec!["z".to_string()]);
        assert_eq!(rows, vec![vec![Some("1".to_string())]]);
    }

    #[test]
    fn ordered_rows_survive_quoting_and_nesting() {
        let out = "{\"note\": \"a, } { b \\\"c\\\"\", \"n\": {\"k\": [1, 2]}, \"a\": 1}";
        let parsed = parse_json_rows_ordered(out);
        assert_eq!(parsed.len(), 1);
        let keys: Vec<&str> = parsed[0].iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, vec!["note", "n", "a"]);
        assert_eq!(
            cell_value(&parsed[0][0].1),
            Some("a, } { b \"c\"".to_string())
        );
        // A truncated line is not a row.
        assert!(parse_json_rows_ordered("{\"a\": 1").is_empty());
        assert!(parse_json_rows_ordered("{\"a\": }").is_empty());
    }

    #[test]
    fn ordered_rows_merge_duplicate_names() {
        // Cello emits objects, so a duplicate name has no positional row
        // to keep it in: it merges into the first column (documented in
        // `parse_json_rows_ordered`).
        let out = "{\"id\": 1, \"id\": 2}";
        let (columns, rows) = shape_ordered_rows(parse_json_rows_ordered(out));
        assert_eq!(columns, vec!["id".to_string()]);
        assert_eq!(rows, vec![vec![Some("1".to_string())]]);
    }

    #[test]
    fn quote_ident_doubles_quotes() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn batch_answers_shape_one_row_set_per_statement() {
        // Raw admin answers: each statement's columns beside its positional
        // rows, in order.
        let value = serde_json::json!([
            {"columns": ["id", "name", "note"], "rows": [[7, "ada", null]], "meta": {"duration": 1.5}},
            {"columns": ["n"], "rows": [[42]], "meta": {"duration": 0.5}},
            {"columns": [], "rows": [], "meta": {}},
        ]);
        let sets = batch_answer_sets(&value, 3).unwrap();
        assert_eq!(sets.len(), 3);
        assert_eq!(sets[0].len(), 1);
        assert_eq!(
            cell_value(sets[0][0].get("name").unwrap()),
            Some("ada".to_string())
        );
        assert_eq!(sets[0][0].get("note"), Some(&Value::Null));
        assert_eq!(json_i64(&sets[1][0], "n"), Some(42));
        assert!(sets[2].is_empty());
    }

    #[test]
    fn batch_answers_reject_shape_breaks() {
        let one = serde_json::json!([
            {"columns": ["n"], "rows": [[1]]},
        ]);
        // Fewer or more results than statements: a contract break, not a page.
        assert!(batch_answer_sets(&one, 2).is_err());
        assert!(batch_answer_sets(&one, 0).is_err());
        // Not an array, or a set that is not an object.
        assert!(batch_answer_sets(&serde_json::json!({"results": []}), 1).is_err());
        assert!(batch_answer_sets(&serde_json::json!([7]), 1).is_err());
    }

    #[test]
    fn exec_rows_keep_select_order_in_cli_text() {
        // The admin answers positional rows; the CLI-equivalent text keeps
        // SELECT order (not the crate Map's alphabetical sort), so the raw
        // path's positional columns survive the reshape.
        let answer = serde_json::json!({
            "columns": ["b", "a"],
            "rows": [[1, 2]],
        });
        let mut out = String::new();
        for row in answer_ordered_pairs(&answer) {
            out.push_str(&row_to_json_line(&row));
            out.push('\n');
        }
        assert_eq!(out, "{\"b\":1,\"a\":2}\n");
        let parsed = parse_json_rows_ordered(&out);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0][0].0, "b");
        assert_eq!(parsed[0][1].0, "a");
    }

    #[test]
    fn cell_values_render_exactly() {
        assert_eq!(cell_value(&Value::Null), None);
        assert_eq!(cell_value(&Value::String("x".into())), Some("x".into()));
        assert_eq!(
            cell_value(&serde_json::json!(200000)),
            Some("200000".into())
        );
        assert_eq!(cell_value(&serde_json::json!(1e300)), Some("1e+300".into()));
        assert_eq!(
            cell_value(&serde_json::json!([1, 2, 255])),
            Some("x'0102ff'".into())
        );
    }

    #[test]
    fn visibility_hides_internal_tables() {
        assert!(visible_table("users"));
        assert!(!visible_table("_cf_KV"));
        assert!(!visible_table("sqlite_master"));
        assert!(!visible_table("d1_migrations"));
        assert!(!visible_table(""));
    }

    #[test]
    fn outputs_are_camel_case() {
        let tables = D1Tables {
            database_id: "db".to_string(),
            tables: vec![D1TableInfo {
                name: "t".to_string(),
                row_count: 3,
            }],
        };
        assert_eq!(
            serde_json::to_string(&tables).unwrap(),
            r#"{"databaseId":"db","tables":[{"name":"t","rowCount":3}]}"#
        );
        let column = col("id", "INTEGER", 1);
        assert_eq!(
            serde_json::to_string(&column).unwrap(),
            r#"{"name":"id","type":"INTEGER","notNull":false,"defaultValue":null,"pk":1}"#
        );
        let rows = D1Rows {
            table: "t".to_string(),
            columns: vec!["id".to_string()],
            rows: vec![vec![None], vec![Some("1".to_string())]],
            total: 2,
            page: 0,
            page_size: 25,
        };
        assert_eq!(
            serde_json::to_string(&rows).unwrap(),
            r#"{"table":"t","columns":["id"],"rows":[[null],["1"]],"total":2,"page":0,"pageSize":25}"#
        );
    }

    #[test]
    fn filter_ops_deserialize_from_contract_names() {
        let op = |json: &str| -> D1FilterOp { serde_json::from_str::<D1Filter>(json).unwrap().op };
        assert_eq!(
            op(r#"{"column":"a","op":"is_null","value":""}"#),
            D1FilterOp::IsNull
        );
        assert_eq!(
            op(r#"{"column":"a","op":"not_null","value":""}"#),
            D1FilterOp::NotNull
        );
        assert_eq!(
            op(r#"{"column":"a","op":"gte","value":"1"}"#),
            D1FilterOp::Gte
        );
        // An unknown op is refused at the boundary.
        assert!(
            serde_json::from_str::<D1Filter>(r#"{"column":"a","op":"nope","value":""}"#).is_err()
        );
    }

    /// The database name resolves against the fleet's deployed databases
    /// downstream; a dash-led name is refused up front so option-shaped
    /// input never travels further.
    #[test]
    fn database_names_reject_option_spelling() {
        assert!(database_id_ok("db"));
        assert!(database_id_ok("my-db_1"));
        assert!(!database_id_ok(""));
        assert!(!database_id_ok("--bucket"));
        assert!(!database_id_ok("--command"));
        assert!(!database_id_ok("-db"));
    }

    /// The restore wipe drops views before tables (a view never outlives
    /// its table), skips empty names, and quotes everything: replaying the
    /// dump's own `CREATE TABLE`s onto wiped tables is what keeps the
    /// restore from 500ing with "already exists" (the CI e2e root cause).
    #[test]
    fn restore_wipe_drops_views_before_tables_quoted() {
        let found = vec![
            ("users".to_string(), "table".to_string()),
            ("d1_migrations".to_string(), "table".to_string()),
            ("active_users".to_string(), "view".to_string()),
            ("we\"ird".to_string(), "table".to_string()),
            (String::new(), "table".to_string()),
        ];
        assert_eq!(
            reset_statements(&found),
            vec![
                "DROP VIEW \"active_users\"".to_string(),
                "DROP TABLE \"users\"".to_string(),
                "DROP TABLE \"d1_migrations\"".to_string(),
                "DROP TABLE \"we\"\"ird\"".to_string(),
            ]
        );
        assert!(reset_statements(&[]).is_empty());
    }

    /// Cello's authorizer denies every tenant touch of its reserved names
    /// (SQLITE_AUTH): the wipe must skip them, or the DROP batch 500s the
    /// restore (the second CI e2e failure after the wipe landed).
    #[test]
    fn restore_wipe_leaves_cello_reserved_tables() {
        assert!(reserved_sql_name("_cf_KV"));
        assert!(reserved_sql_name("_CF_anything"));
        assert!(reserved_sql_name("_litestream_seq"));
        assert!(reserved_sql_name("_litestream_lock"));
        assert!(!reserved_sql_name("d1_migrations"));
        assert!(!reserved_sql_name("migration_probe"));
        assert!(!reserved_sql_name("sqlite_sequence"));
    }

    /// One pointed test app: the memory pool carries the app row with a
    /// deployed SHA (so the deployed-source gate passes), the mirror stub
    /// exists, and the fake's port and token are wired in.
    async fn test_setup() -> (
        Config,
        sqlx::SqlitePool,
        crate::data::storage::fake_admin::FakeAdmin,
        crate::models::App,
    ) {
        let dir = std::env::temp_dir().join(format!("noite-d1-http-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.to_string_lossy().into_owned();
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, last_deploy_sha, created_at, updated_at) \
             VALUES ('app-d1', 'd1app', 'd1app', 'd1app.localhost', 'git/d1app', 's3://noite/fleets/d1app', 'abc123', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("app row");
        stub_mirror(&cfg, "d1app");
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let port = fake.addr.port() as i64;
        crate::credentials::cache_operator_token_for_test("app:app-d1", &fake.token());
        let app = crate::models::App {
            id: "app-d1".into(),
            slug: "d1app".into(),
            name: "d1app".into(),
            user_id: "local".into(),
            status: crate::models::AppStatus::Running,
            subdomain: "d1app.localhost".into(),
            git_prefix: "git/d1app".into(),
            fleet_bucket: "s3://noite/fleets/d1app".into(),
            listen_port: None,
            internal_port: Some(port),
            last_deploy_sha: Some("abc123".into()),
            last_error: None,
            desired_state: crate::models::DesiredState::Running,
            created_at: "t".into(),
            updated_at: "t".into(),
            asleep_since: None,
            woke_at: None,
            deployed_config: None,
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        };
        (cfg, pool, fake, app)
    }

    fn test_store(app: &crate::models::App) -> super::TargetStore<'_> {
        super::TargetStore { app, env: None }
    }

    /// Mirror stub so the deployed-source gate serves local: the rev comes
    /// from the app row, and the hot mirror path short-circuits hydration.
    fn stub_mirror(cfg: &Config, slug: &str) {
        let bare = crate::git::git_store::build_wal(cfg).mirror_path(slug);
        std::fs::create_dir_all(&bare).expect("mirror dir");
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("mirror HEAD");
    }

    /// Table listing reads `PRAGMA table_list`, then counts every table in
    /// one batch: one statement per table, in order, with the database id
    /// beside them.
    #[tokio::test]
    async fn tables_list_counts_through_one_batch() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "PRAGMA table_list",
            200,
            serde_json::json!({"results": [{
                "columns": ["type", "name"],
                "rows": [["table", "users"], ["table", "orders"], ["table", "d1_migrations"]],
            }]}),
        );
        fake.d1_script_batch(
            200,
            serde_json::json!([
                {"columns": ["n"], "rows": [[3]]},
                {"columns": ["n"], "rows": [[5]]},
            ]),
        );
        let tables = d1_tables(&cfg, &pool, test_store(&app), "db")
            .await
            .expect("tables");
        assert_eq!(tables.database_id, "db");
        let names: Vec<(&str, i64)> = tables
            .tables
            .iter()
            .map(|t| (t.name.as_str(), t.row_count))
            .collect();
        // The migration bookkeeping table stays hidden, like the dashboard.
        // Names sort alphabetically; each count zips with its own table.
        assert_eq!(names, vec![("orders", 3), ("users", 5)]);
        let batches = fake.bodies("/_cello/admin/v1/d1/batch");
        assert_eq!(batches.len(), 1, "{batches:?}");
        let batch: serde_json::Value = serde_json::from_str(&batches[0]).expect("batch body");
        assert_eq!(batch["database_id"], "db");
        let stmts = batch["statements"].as_array().expect("statements");
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0]["sql"].as_str().unwrap().contains("COUNT(*)"));
        assert_eq!(stmts[1]["params"], serde_json::json!([]));
    }

    /// One page plus its total share one batch: the page and the count run
    /// under the same snapshot, one statement each.
    #[tokio::test]
    async fn rows_page_and_total_share_one_batch() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "table_info",
            200,
            serde_json::json!({"results": [{
                "columns": ["cid", "name", "type", "notnull", "dflt_value", "pk"],
                "rows": [[0, "id", "INTEGER", 1, null, 1], [1, "note", "TEXT", 0, null, 0]],
            }]}),
        );
        fake.d1_script_batch(
            200,
            serde_json::json!([
                {"columns": ["id", "note"], "rows": [[1, "one"], [2, "two"]]},
                {"columns": ["n"], "rows": [[2]]},
            ]),
        );
        let query = D1RowsQuery {
            table: "users".to_string(),
            filters: Vec::new(),
            search: String::new(),
            sort: None,
            page: 0,
            page_size: 25,
        };
        let page = d1_rows(&cfg, &pool, test_store(&app), "db", &query)
            .await
            .expect("rows");
        assert_eq!(page.columns, vec!["id".to_string(), "note".to_string()]);
        assert_eq!(page.total, 2);
        assert_eq!(page.rows.len(), 2);
        let batches = fake.bodies("/_cello/admin/v1/d1/batch");
        assert_eq!(batches.len(), 1, "{batches:?}");
    }

    /// Curated writes run their exact SQL through execute; deletes count
    /// through the trailing `changes()` read.
    #[tokio::test]
    async fn writes_run_exact_sql_through_execute() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "table_info",
            200,
            serde_json::json!({"results": [{
                "columns": ["cid", "name", "type", "notnull", "dflt_value", "pk"],
                "rows": [[0, "id", "INTEGER", 1, null, 1], [1, "note", "TEXT", 0, null, 0]],
            }]}),
        );
        fake.d1_script_exec(
            "INSERT INTO",
            200,
            serde_json::json!({"results": [], "count": 1}),
        );
        let mut values = std::collections::BTreeMap::new();
        values.insert("id".to_string(), Some("1".to_string()));
        values.insert("note".to_string(), Some("one".to_string()));
        d1_write(
            &cfg,
            &pool,
            test_store(&app),
            "db",
            "insert",
            "users",
            &values,
            &values,
        )
        .await
        .expect("insert");
        let execs = fake.bodies("/_cello/admin/v1/d1/execute");
        assert!(execs.iter().any(|b| b.contains("INSERT INTO")), "{execs:?}");

        fake.d1_script_exec(
            "changes()",
            200,
            serde_json::json!({"results": [{"columns": ["n"], "rows": [[2]]}]}),
        );
        let mut key = std::collections::BTreeMap::new();
        key.insert("id".to_string(), Some("1".to_string()));
        let deleted = d1_delete_rows(&cfg, &pool, test_store(&app), "db", "users", &[key])
            .await
            .expect("delete");
        assert_eq!(deleted, 2);
    }

    /// A 400 naming the engine's own refusal carries the tenant-safe line;
    /// anything else stays an anyhow chain the boundary scrubs.
    #[tokio::test]
    async fn engine_errors_quote_and_infra_scrubs() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "PRAGMA table_list",
            400,
            serde_json::json!({ "error": "D1_ERROR: no such table: t" }),
        );
        let error = d1_tables(&cfg, &pool, test_store(&app), "db")
            .await
            .expect_err("engine refusal");
        assert_eq!(
            tenant_sql_message(&error).as_deref(),
            Some("D1_ERROR: no such table: t")
        );
        assert!(!unopened_database(&error));

        fake.d1_script_exec(
            "PRAGMA table_list",
            503,
            serde_json::json!({ "error": "no deployment bucket" }),
        );
        let error = d1_tables(&cfg, &pool, test_store(&app), "db")
            .await
            .expect_err("infra refusal");
        assert_eq!(tenant_sql_message(&error), None);
        // The chain carries the cell's own words for the log, but no
        // address and no token: the service boundary scrubs the rest.
        let chain = format!("{error:#}");
        assert!(!chain.contains("127.0.0.1"));
        assert!(!chain.contains("fake-operator-token"));
    }

    #[test]
    fn refusals_cap_the_cell_body() {
        let big = "x".repeat(3000);
        let chain = format!(
            "{:?}",
            refused(
                "d1",
                "tables",
                reqwest::StatusCode::BAD_GATEWAY,
                big.as_bytes()
            )
        );
        assert!(chain.len() < 1500, "{chain}");
        let empty = format!(
            "{:?}",
            refused("d1", "tables", reqwest::StatusCode::BAD_GATEWAY, b"")
        );
        assert!(empty.contains("without a message"), "{empty}");
    }

    /// A declared database whose cell was never opened reads as the empty
    /// view, not a failure — for the table listing and the ledger read.
    #[tokio::test]
    async fn unopened_database_reads_empty() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "PRAGMA table_list",
            400,
            serde_json::json!({ "error": "D1_ERROR: no db for scope-x" }),
        );
        let tables = d1_tables(&cfg, &pool, test_store(&app), "db")
            .await
            .expect("unopened reads empty");
        assert!(tables.tables.is_empty());

        fake.d1_script_exec(
            "d1_migrations",
            400,
            serde_json::json!({ "error": "D1_ERROR: no such table: d1_migrations" }),
        );
        let names = d1_migration_names(&cfg, &pool, test_store(&app), "db")
            .await
            .expect("missing ledger reads empty");
        assert!(names.is_empty());
    }

    /// The export streams the dump into the snapshot file; a declared
    /// length past the snapshot cap refuses before a byte is read.
    #[tokio::test]
    async fn export_streams_dump_with_cap() {
        let (cfg, pool, fake, app) = test_setup().await;
        let dump = "CREATE TABLE t (x TEXT);\nINSERT INTO t VALUES ('one');\n";
        fake.d1_script_export(200, serde_json::json!({ "sql": dump, "tables": ["t"] }));
        let dir = std::env::temp_dir().join(format!("noite-d1-exp-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("dump.sql");
        d1_export_dump(&cfg, &pool, test_store(&app), "db", &out)
            .await
            .expect("export");
        assert_eq!(std::fs::read_to_string(&out).expect("dump"), dump);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A declared dump length past the snapshot cap refuses before a byte
    /// is read: the node names a length the restore could never replay.
    #[tokio::test]
    async fn export_declared_length_past_cap_refuses_upfront() {
        let (cfg, pool, _fake, mut app) = test_setup().await;
        // A raw socket stub: headers declare a dump past the cap, then the
        // connection ends. The client must bail on the length alone.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let declared = cfg.snapshot_max_bytes + 1;
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            let (mut stream, _) = listener.accept().await.expect("accept");
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            // Headers end at the first blank line; the POST body after it
            // is never consumed, so the marker is searched anywhere.
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.expect("read head");
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {declared}\r\nconnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).await.expect("write head");
        });
        app.internal_port = Some(port as i64);
        let dir = std::env::temp_dir().join(format!("noite-d1-cap-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("dump.sql");
        let error = d1_export_dump(&cfg, &pool, test_store(&app), "db", &out)
            .await
            .expect_err("oversize export");
        assert!(format!("{error:#}").contains("snapshot cap"), "{error:#}");
        assert!(!out.exists(), "nothing is written past the gate");
        server.abort();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The restore replays the dump file as-is: the wipe reads the empty
    /// catalog, then the whole file posts in one execute.
    #[tokio::test]
    async fn restore_replays_dump_as_is() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.d1_script_exec(
            "sqlite_master",
            200,
            serde_json::json!({"results": [{"columns": ["name", "type"], "rows": []}]}),
        );
        let dump =
            "CREATE TABLE t (x TEXT);\nCREATE TRIGGER trg AFTER INSERT ON t BEGIN SELECT 1; END;\n";
        fake.d1_script_exec("CREATE TABLE", 200, serde_json::json!({"results": []}));
        let dir = std::env::temp_dir().join(format!("noite-d1-rst-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("restore.sql");
        std::fs::write(&path, dump).unwrap();
        d1_restore_dump_file(&cfg, &pool, test_store(&app), "db", &path)
            .await
            .expect("restore");
        let execs = fake.bodies("/_cello/admin/v1/d1/execute");
        let replay = execs.last().expect("replay posted");
        let replay: serde_json::Value = serde_json::from_str(replay).expect("replay body");
        assert_eq!(replay["sql"].as_str(), Some(dump));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A parked fleet has no internal listener to dial: the call fails
    /// before any HTTP.
    #[tokio::test]
    async fn parked_fleet_bails_before_http() {
        let dir = std::env::temp_dir().join(format!("noite-d1-parked-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.to_string_lossy().into_owned();
        stub_mirror(&cfg, "parked");
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        let error = d1_tables(
            &cfg,
            &pool,
            test_store(&crate::models::App {
                id: "app-parked".into(),
                slug: "parked".into(),
                name: "parked".into(),
                user_id: "local".into(),
                status: crate::models::AppStatus::Running,
                subdomain: "parked.localhost".into(),
                git_prefix: "git/parked".into(),
                fleet_bucket: "s3://noite/fleets/parked".into(),
                listen_port: None,
                internal_port: None,
                last_deploy_sha: Some("abc123".into()),
                last_error: None,
                desired_state: crate::models::DesiredState::Running,
                created_at: "t".into(),
                updated_at: "t".into(),
                asleep_since: None,
                woke_at: None,
                deployed_config: None,
                import_source: None,
                last_sync_sha: None,
                imported: false,
                fleet_hold: None,
                auto_deploy: crate::models::AutoDeploy::Eligible,
            }),
            "db",
        )
        .await
        .expect_err("parked fleet");
        assert!(
            format!("{error:#}").contains("no internal listener"),
            "{error:#}"
        );
    }
}
