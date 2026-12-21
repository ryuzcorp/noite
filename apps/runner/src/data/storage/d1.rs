//! D1 table editor: table list, schema introspection, and server-side
//! paging/sort/filter via `cello d1 execute --json`, plus curated writes.
//!
//! Reads go through `cello d1 execute`, one subprocess per statement, except
//! where one action needs several independent statements: those share one
//! `cello d1 execute --batch --json` call (one subprocess, one transaction).
//! Only JSON output is ever parsed (the CLI's table output is not). Identifiers
//! only ever come from the `PRAGMA` allowlist; values go through the
//! escaped-literal helper. The editor contract lives in `local://d1-contract.md`.
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::TargetStore;
use crate::config::Config;
use crate::deploy::source;
use crate::{
    git::forge,
    host::{exec, s3},
};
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

/// `cello d1 execute` against one target's fleet. Holds the materialized project
/// so a multi-exec operation pays the checkout once.
struct D1<'a> {
    cfg: &'a Config,
    pool: &'a SqlitePool,
    store: TargetStore<'a>,
    database_id: String,
    proj: PathBuf,
}

/// A D1 database name bound for a `cello d1` positional: nonempty and never
/// leading with `-`. Cello's parser has no `--` terminator, so a dash-led
/// name either refuses as a missing database or parses as an option. The
/// name itself resolves against the deployed project's declared databases
/// downstream; this only keeps option-shaped input off the argv.
fn database_id_ok(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('-')
}

/// Spool names for [`D1::exec_file`]: one process-wide counter keeps
/// concurrent compound applies from sharing a file.
static EXEC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// One exclusive `0600` spool file under the per-pid `0700` dir, for the
/// `--file` exec paths: stale files from a previous process under a recycled
/// pid must not collide, so an exclusive-created name retries with the next
/// sequence number. Shared by the SQL-string and dump-file paths so both
/// keep the same permissions discipline.
async fn spool_new_file() -> anyhow::Result<(PathBuf, tokio::fs::File)> {
    let dir = std::env::temp_dir().join(format!("noite-void-exec-{}", std::process::id()));
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        anyhow::bail!("spool exec dir: {error:#}");
    }
    if let Err(error) =
        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await
    {
        anyhow::bail!("spool exec dir: {error:#}");
    }
    // Stale files from a previous process under a recycled pid must not
    // collide: retry with the next sequence number on an exclusive hit.
    for _ in 0..8 {
        let candidate = dir.join(format!(
            "exec-{}.sql",
            EXEC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
            .await
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => anyhow::bail!("spool exec SQL: {error:#}"),
        }
    }
    anyhow::bail!("spool exec SQL: spool file already exists");
}

impl<'a> D1<'a> {
    async fn connect(
        cfg: &'a Config,
        pool: &'a SqlitePool,
        store: TargetStore<'a>,
        database_id: &str,
    ) -> anyhow::Result<D1<'a>> {
        if !database_id_ok(database_id) {
            anyhow::bail!("invalid database");
        }
        let proj = ensure_project(cfg, pool, store).await?;
        Ok(D1 {
            cfg,
            pool,
            store,
            database_id: database_id.to_string(),
            proj,
        })
    }

    /// One `cello d1 execute` statement (or several) against the target's fleet.
    /// Single place where tenant-DB SQL meets the shell: callers pass
    /// validated SQL only — never raw browser input.
    async fn exec(&self, sql: &str, json: bool) -> anyhow::Result<String> {
        let bucket = self.store.bucket();
        let mut args = vec!["d1", "execute", self.database_id.as_str(), "--command", sql];
        if json {
            args.push("--json");
        }
        args.extend(["--bucket", bucket]);
        let out = self.cello(&args, None).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Several statements from a file in one `cello d1 execute --file` call:
    /// the worker's `db.exec()` fallback for compound bodies the splitter
    /// cannot divide (a trigger body hides inner semicolons, so the batch
    /// path's single-statement prepare refuses it). The SQL rides a file,
    /// never the argv (one argv string caps at 128 KiB); the file is
    /// removed afterwards, best-effort. The spool directory is `0700` and
    /// each file is created exclusively (`0600`), so a tenant's migration
    /// SQL is never readable by other local users between write and run.
    async fn exec_file(&self, sql: &str) -> anyhow::Result<()> {
        let (path, mut spool) = spool_new_file().await?;
        if let Err(error) = spool.write_all(sql.as_bytes()).await {
            let _ = tokio::fs::remove_file(&path).await;
            anyhow::bail!("spool exec SQL: {error:#}");
        }
        drop(spool);
        self.run_spooled_file(&path, Duration::from_secs(30)).await
    }

    /// One `cello d1 execute --file` call for a dump already on disk (a
    /// snapshot restore): the dump streams spool-to-spool through the kernel
    /// (never buffered whole in memory) and Cello reads the spool, like the
    /// string path but without the 1 MiB statement cap — a restorable dump
    /// is routinely bigger than one statement. The 300 s deadline matches
    /// the export side: a 32 MiB replay can run past the 30 s query budget.
    async fn exec_dump_file(&self, src: &std::path::Path) -> anyhow::Result<()> {
        let (path, mut spool) = spool_new_file().await?;
        let outcome = async {
            let mut input = tokio::fs::File::open(src)
                .await
                .with_context(|| "spool restore dump: open")?;
            tokio::io::copy(&mut input, &mut spool)
                .await
                .with_context(|| "spool restore dump: copy")?;
            drop(spool);
            self.run_spooled_file(&path, Duration::from_secs(300)).await
        }
        .await;
        // The copy above may have failed mid-spool: the run helper removes
        // its file on every path, but a copy failure never reaches it.
        if outcome.is_err() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        outcome
    }

    /// Run `cello d1 execute --file` on one spool file, then remove the file
    /// on every path: the SQL is never readable past its own call.
    async fn run_spooled_file(
        &self,
        path: &std::path::Path,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let outcome = async {
            let bucket = self.store.bucket();
            let Some(path) = path.to_str() else {
                anyhow::bail!("spool path is not valid UTF-8");
            };
            let args = [
                "d1",
                "execute",
                self.database_id.as_str(),
                "--file",
                path,
                "--bucket",
                bucket,
            ];
            self.cello_timeout(&args, None, timeout).await.map(|_| ())
        }
        .await;
        let _ = tokio::fs::remove_file(path).await;
        outcome
    }

    /// Several independent statements in one `cello d1 execute --batch --json`
    /// call: one subprocess and one transaction instead of one subprocess per
    /// statement. Returns one row-set per statement, in order. Every element
    /// must be a single statement (the batch path prepares each one).
    async fn exec_batch(
        &self,
        stmts: &[String],
    ) -> anyhow::Result<Vec<Vec<serde_json::Map<String, Value>>>> {
        let bucket = self.store.bucket();
        let args = [
            "d1",
            "execute",
            self.database_id.as_str(),
            "--batch",
            "--json",
            "--bucket",
            bucket,
        ];
        let out = self
            .cello(&args, Some(build_batch_input(stmts).as_bytes()))
            .await?;
        parse_batch_output(&String::from_utf8_lossy(&out), stmts.len())
    }

    /// Run one `cello d1` subprocess, turning a refused exit into Cello's own
    /// message. The argv names the bucket and the generated SQL, and stderr
    /// can carry paths: both go to the runner log only, never to the client.
    async fn cello(&self, args: &[&str], stdin: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
        self.cello_timeout(args, stdin, Duration::from_secs(30))
            .await
    }

    /// [`Self::cello`] with an explicit deadline: the export dump can scan a
    /// large database, so it carries the deploy's 300 s timeout.
    async fn cello_timeout(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let env_owned = s3::cello_cli_env_scoped(self.pool, self.cfg, self.store).await?;
        let env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let output = match stdin {
            Some(input) => {
                exec::run_cmd_output_stdin(
                    &self.cfg.cello_bin,
                    args,
                    Some(input),
                    Some(&self.proj),
                    &env,
                    timeout,
                )
                .await
            }
            None => {
                exec::run_cmd_output(&self.cfg.cello_bin, args, Some(&self.proj), &env, timeout)
                    .await
            }
        }
        .with_context(|| format!("spawn cello for {}", self.database_id))?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(
            database = %self.database_id,
            argv = ?args,
            exit = ?output.status.code(),
            stderr = %stderr.trim(),
            stdout = %String::from_utf8_lossy(&output.stdout).trim(),
            "cello d1 failed"
        );
        let line = scrub_bucket(cello_failure(&stderr), self.store.bucket());
        if is_engine_error_line(&line) {
            return Err(TenantSqlError::new(line).into());
        }
        // Runner/fleet internals, never the tenant's SQL: config-reader
        // paths, the spool file, node addresses, S3 and lease errors. The
        // full line is already in the runner log above, and stays in this
        // chain for internal matchers (`unopened_database`) — but the data
        // plane boundary scrubs it to the generic store error.
        Err(anyhow::anyhow!("cello d1 failed: {line}"))
    }
}
/// Whether a Cello stderr line is the engine's own refusal about the
/// tenant's SQL — safe to quote back — rather than runner/fleet internals.
/// Engine failures carry the `D1_*` family prefix (`D1_ERROR`,
/// `D1_EXEC_ERROR`, `D1_TYPE_ERROR`); everything else (absolute paths,
/// node addresses, S3 and lease errors) is only in the runner log.
fn is_engine_error_line(line: &str) -> bool {
    line.starts_with("D1_ERROR:")
        || line.starts_with("D1_EXEC_ERROR:")
        || line.starts_with("D1_TYPE_ERROR:")
}
/// A failed Cello run carrying its engine refusal: the tenant's own engine
/// error about the tenant's own SQL carries no runner internals (the argv,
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

/// The tenant-facing text of a failed Cello run: its first error line without
/// the `Error:` prefix. The rest of the chain (the argv, the bucket and the
/// generated SQL) stays in the runner log.
fn cello_failure(stderr: &str) -> String {
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let message = line.strip_prefix("Error: ").unwrap_or(line).trim();
    if message.is_empty() {
        "cello exited without a message".to_string()
    } else {
        message.to_string()
    }
}

/// A Cello error line with the app's bucket path removed: a store refusal can
/// name it, and the install's object layout is not the tenant's to read.
fn scrub_bucket(message: String, fleet_bucket: &str) -> String {
    if fleet_bucket.is_empty() {
        return message;
    }
    message.replace(fleet_bucket, "<app bucket>")
}

/// Whether Cello refused because the D1 cell has never been opened. The cell
/// is created empty on first use, so this is "no tables yet", not a failure.
pub(crate) fn unopened_database(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("no db for ")
}

/// Per-target project dir for `cello d1`: production materializes into
/// `projects/<slug>`, a preview into its own `projects/<slug>.env-<label>`
/// sibling (the dot is outside the slug grammar, so no app slug can collide
/// with a preview dir, and no preview dir nests inside another target's).
/// The split is load-bearing: `checkout_into` (`read-tree -u --reset` on a
/// fresh index) never removes untracked files, so sharing one dir let a
/// preview's recorded config linger next to a later production call, and
/// production's `wrangler.jsonc` linger next to a preview call — each
/// resolving the other's bindings (F3).
async fn project_dir(cfg: &Config, store: super::TargetStore<'_>) -> PathBuf {
    let root = exec::work_root(cfg).join("projects");
    match store.env {
        Some(env) => root.join(format!("{}.env-{}", store.app.slug, env.label)),
        None => root.join(&store.app.slug),
    }
}

/// Whether these config bytes are a project config Cello can act on: they
/// parse (JSONC-tolerant, like Cello's own reader) and carry a top-level
/// `name` plus at least one `d1_databases` entry. Upload-staged trees check
/// in a root stub (`{"build": …}`) that is only a prebuilt marker — the
/// real config lives under `dist/ssr/` and in the recorded deployed config
/// — so a stub-like file must never shadow the record.
fn is_d1_project_config(text: &str) -> bool {
    let value = match super::parse_wrangler(text) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    let named = object
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    let declares_d1 = object
        .get("d1_databases")
        .and_then(Value::as_array)
        .is_some_and(|dbs| !dbs.is_empty());
    named && declares_d1
}

/// Stamp the app's slug as the top-level `name` when the config lacks one.
/// Configs recorded before naming was enforced predate the requirement, and
/// Cello refuses a nameless project outright — a present name is never
/// overwritten, and bytes that do not parse pass through untouched for
/// Cello to reject as before.
fn with_project_name(text: &str, slug: &str) -> String {
    let mut value = match super::parse_wrangler(text) {
        Ok(value) => value,
        Err(_) => return text.to_string(),
    };
    let missing = !value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    if !missing {
        return text.to_string();
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("name".to_string(), Value::String(slug.to_string()));
        if let Ok(stamped) = serde_json::to_string(&value) {
            return stamped;
        }
    }
    text.to_string()
}

/// Materialize the deployed source into the target's project dir so Cello's
/// `d1` can find wrangler.json(c) (resolve_config reads it from the cwd).
///
/// Config priority: a preview's own recorded `environment.deployed_config`
/// (JSON that parses, written by its last deploy) wins outright — stamped
/// with the slug when it predates naming — so a preview never resolves
/// production's bindings; a preview with no parseable record yet (deployed
/// before config recording) falls back to the checked-out files, then the
/// app's deployed config — the pre-F3 chain its next deploy repairs.
/// Production keeps its old chain: checked-out files, then
/// `app.deployed_config`. A checked-in file only counts when it is a
/// project config Cello can act on (top-level `name` plus a
/// `d1_databases` entry): an upload stub or a legacy fragment falls
/// through instead of shadowing the record. Both wrangler names are
/// removed before the chosen bytes are
/// written back under their own name(s), so a config left by an earlier
/// call for the other target (or the other name) can never shadow the
/// chosen one; production with both names checked in keeps both,
/// byte-identical.
async fn ensure_project(
    cfg: &Config,
    pool: &SqlitePool,
    store: super::TargetStore<'_>,
) -> anyhow::Result<PathBuf> {
    let app = store.app;
    let bare = forge::read_mirror_cfg(cfg, &app.slug).await?;
    let Some(rev) = forge::read_rev(&bare, app, None).await? else {
        bail!("no deployed source — push to main first");
    };
    let proj = project_dir(cfg, store).await;
    // Remove both names before checkout: `checkout_into` never removes
    // untracked files, so a config an earlier call wrote here would otherwise
    // survive the checkout and be misread below as a checked-in source file
    // (e.g. a stale app-config `wrangler.json` shadowing a freshly added
    // source `wrangler.jsonc`).
    let _ = tokio::fs::remove_file(proj.join("wrangler.jsonc")).await;
    let _ = tokio::fs::remove_file(proj.join("wrangler.json")).await;
    source::checkout_worktree(pool, cfg, &app.slug, &rev, &proj).await?;
    // Configs generated at deploy time (cloudflare.config.ts, a built
    // dist/wrangler.json) are not in the source tree; write what the last
    // deploy uploaded so Cello can resolve the database bindings.
    let src_jsonc = tokio::fs::read(proj.join("wrangler.jsonc")).await.ok();
    let src_json = tokio::fs::read(proj.join("wrangler.json")).await.ok();
    // Remove both names again before writing the chosen bytes back (the
    // names present now are exactly the tracked ones — the pre-checkout
    // removal took any leftovers), so a config for the other name cannot
    // shadow the chosen one.
    let _ = tokio::fs::remove_file(proj.join("wrangler.jsonc")).await;
    let _ = tokio::fs::remove_file(proj.join("wrangler.json")).await;
    // A checked-in file only wins when Cello can act on it; eligible files
    // keep their exact bytes.
    let usable = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|text| is_d1_project_config(text))
            .is_some()
    };
    if let Some(env) = store.env {
        // A parseable preview record wins outright: it is this target's own
        // last deploy, so it never falls through to the checked-out files
        // or (worse) production's config. The slug is stamped in as `name`
        // when the record predates naming; a present name is never
        // overwritten. An unreadable record reads as absent (like the old
        // bucket object): fall back rather than materializing bytes Cello
        // would choke on.
        let recorded = env
            .deployed_config
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .filter(|text| serde_json::from_str::<serde_json::Value>(text).is_ok());
        if let Some(json) = recorded {
            let stamped = with_project_name(json, &app.slug);
            tokio::fs::write(proj.join("wrangler.json"), stamped).await?;
            return Ok(proj);
        }
    }
    if let Some(bytes) = src_jsonc.as_deref().filter(|bytes| usable(bytes)) {
        tokio::fs::write(proj.join("wrangler.jsonc"), bytes).await?;
        return Ok(proj);
    }
    if let Some(bytes) = src_json.as_deref().filter(|bytes| usable(bytes)) {
        tokio::fs::write(proj.join("wrangler.json"), bytes).await?;
        return Ok(proj);
    }
    if let Some(json) = app
        .deployed_config
        .as_deref()
        .filter(|text| is_d1_project_config(text))
    {
        tokio::fs::write(proj.join("wrangler.json"), json).await?;
        return Ok(proj);
    }
    // Legacy tolerance: nothing Cello can act on (a stub-only tree with a
    // nameless record, or a config from before naming was enforced).
    // Materialize the first available bytes in the old priority order with
    // the slug stamped in as `name`, rather than bytes Cello refuses
    // outright; a present name is never overwritten.
    let legacy = store
        .env
        .and_then(|env| env.deployed_config.as_deref())
        .filter(|text| !text.trim().is_empty())
        .map(|text| ("wrangler.json", text.to_string()))
        .or_else(|| {
            src_jsonc
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(|text| ("wrangler.jsonc", text.to_string()))
        })
        .or_else(|| {
            src_json
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(|text| ("wrangler.json", text.to_string()))
        })
        .or_else(|| {
            app.deployed_config
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .map(|text| ("wrangler.json", text.to_string()))
        });
    if let Some((name, text)) = legacy {
        tokio::fs::write(proj.join(name), with_project_name(&text, &app.slug)).await?;
    }
    Ok(proj)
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

/// Stdin document for `cello d1 execute --batch --json`: a JSON array of
/// `{"sql"}` objects (`params` defaults to `[]`, and the editor never binds).
fn build_batch_input(stmts: &[String]) -> String {
    let items: Vec<Value> = stmts
        .iter()
        .map(|sql| serde_json::json!({ "sql": sql }))
        .collect();
    Value::Array(items).to_string()
}
/// One `cello d1 execute --batch --json` call against the target's fleet:
/// one subprocess and one transaction for the whole statement list. The
/// row-sets are discarded — this is the write path (migration apply,
/// tracking-table writes). Every element must be a single statement (the
/// batch path prepares each one); callers split first.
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

/// One `cello d1 execute --file` call against the target's fleet: the whole
/// SQL runs as-is (multi-statement included), like the worker's `db.exec()`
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
async fn reset_database(d1: &D1<'_>) -> anyhow::Result<()> {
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

/// One `cello d1 export DATABASE --output PATH` against the target's fleet:
/// the pre-migration snapshot dump. A dump can scan a large database, so
/// this carries the deploy's 300 s timeout rather than the 30 s query one.
pub async fn d1_export_dump(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    database_id: &str,
    out: &std::path::Path,
) -> anyhow::Result<()> {
    let d1 = D1::connect(cfg, pool, store, database_id).await?;
    let bucket = d1.store.bucket();
    let out = out
        .to_str()
        .with_context(|| "snapshot path is not valid UTF-8")?;
    let args = [
        "d1",
        "export",
        d1.database_id.as_str(),
        "--output",
        out,
        "--bucket",
        bucket,
    ];
    d1.cello_timeout(&args, None, Duration::from_secs(300))
        .await?;
    Ok(())
}

/// Parse `--batch --json` stdout: one JSON array shaped like the Worker's
/// `batch()` result, one element per statement in order. Returns one row-set
/// per statement. A length mismatch is a contract break, not an empty page.
fn parse_batch_output(
    out: &str,
    expected: usize,
) -> anyhow::Result<Vec<Vec<serde_json::Map<String, Value>>>> {
    let value: Value =
        serde_json::from_str(out).with_context(|| "parse the batch reply as JSON")?;
    let items = value
        .as_array()
        .with_context(|| "the batch reply must be a JSON array")?;
    if items.len() != expected {
        bail!(
            "the batch reply carries {} result(s) for {expected} statement(s)",
            items.len()
        );
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            item.get("results")
                .and_then(Value::as_array)
                .with_context(|| format!("batch result {index} carries no rows"))?
                .iter()
                .map(|row| {
                    row.as_object()
                        .cloned()
                        .with_context(|| format!("batch result {index} carries a non-object row"))
                })
                .collect()
        })
        .collect()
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
async fn table_names(d1: &D1<'_>) -> anyhow::Result<Vec<String>> {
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
async fn load_columns(d1: &D1<'_>, table: &str) -> anyhow::Result<Vec<D1Column>> {
    let out = d1
        .exec(&format!("PRAGMA table_info({})", quote_ident(table)), true)
        .await?;
    Ok(parse_columns(&parse_json_rows(&out)))
}

/// `table_info` only — enough to validate and build a read/write.
async fn load_table(d1: &D1<'_>, table: &str) -> anyhow::Result<TableSchema> {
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
async fn load_schema(d1: &D1<'_>, table: &str) -> anyhow::Result<D1TableSchemaRaw> {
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
    fn cello_failures_hide_the_bucket_path() {
        let message = "read s3://noite/fleets/x/data.sqlite: access denied".to_string();
        assert_eq!(
            scrub_bucket(message, "s3://noite/fleets/x"),
            "read <app bucket>/data.sqlite: access denied"
        );
        assert_eq!(
            scrub_bucket("plain".to_string(), ""),
            "plain",
            "an empty bucket leaves the message alone"
        );
    }

    #[test]
    fn cello_failure_keeps_only_the_first_error_line() {
        let stderr = "Error: D1_EXEC_ERROR: too many terms in compound SELECT\nsecond line\n";
        assert_eq!(
            cello_failure(stderr),
            "D1_EXEC_ERROR: too many terms in compound SELECT"
        );
        assert_eq!(cello_failure("\n\n"), "cello exited without a message");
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
        // boundary instead (paths, node addresses, S3 and lease errors).
        assert!(!is_engine_error_line(
            "d1 database \"db\" `migrations_dir` escapes the project directory: /data/runner/projects/slug/…"
        ));
        assert!(!is_engine_error_line(
            "read /tmp/noite-void-exec-123-0.sql: no such file"
        ));
        assert!(!is_engine_error_line(
            "reach the database at http://10.0.0.4:8032/runtime/scope: refused"
        ));
        assert!(!is_engine_error_line(
            "the database refused the request (500): <html>…</html>"
        ));
        assert!(!is_engine_error_line(
            "s3: NoSuchBucket: my-bucket/data.sqlite"
        ));
        assert!(!is_engine_error_line("no db for scope-abc"));
        assert!(!is_engine_error_line("cello exited without a message"));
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
    fn batch_input_is_a_sql_array() {
        let input = build_batch_input(&[
            "SELECT 1".to_string(),
            "PRAGMA table_info(\"t\")".to_string(),
        ]);
        assert_eq!(
            input,
            r#"[{"sql":"SELECT 1"},{"sql":"PRAGMA table_info(\"t\")"}]"#
        );
    }

    #[test]
    fn batch_output_parses_one_row_set_per_statement() {
        // Shaped like the Worker's `batch()` result, as Cello prints it.
        let out = r#"[{"success":true,"meta":{"duration":1.5},"results":[{"id":7,"name":"ada","note":null}]},{"success":true,"meta":{"duration":0.5},"results":[{"n":42}]},{"success":true,"meta":{},"results":[]}]"#;
        let sets = parse_batch_output(out, 3).unwrap();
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
    fn batch_output_rejects_shape_breaks() {
        let one = r#"[{"success":true,"meta":{},"results":[{"n":1}]}]"#;
        // Fewer or more results than statements: a contract break, not a page.
        assert!(parse_batch_output(one, 2).is_err());
        assert!(parse_batch_output(one, 0).is_err());
        // Not an array, or results missing / not rows.
        assert!(parse_batch_output(r#"{"results":[]}"#, 1).is_err());
        assert!(parse_batch_output("not json", 1).is_err());
        assert!(parse_batch_output(r#"[{"success":true}]"#, 1).is_err());
        assert!(parse_batch_output(r#"[{"results":[7]}]"#, 1).is_err());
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

    /// Per-target project materialization (F3): a scratch mirror with real
    /// commits, so `ensure_project` checks out exactly like production.
    struct ProjectHarness {
        dir: std::path::PathBuf,
        cfg: Config,
        pool: sqlx::SqlitePool,
        app: crate::models::App,
    }

    impl ProjectHarness {
        async fn new(slug: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "noite-proj-{}-{}",
                slug,
                crate::models::new_id()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let mut cfg = crate::config::config_for_tests();
            cfg.work_dir = dir.to_string_lossy().into_owned();
            let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
            let app = crate::db::create_app(
                &pool,
                &cfg,
                crate::db::NewApp {
                    name: slug,
                    slug,
                    user_id: "local",
                    subdomain: &format!("{slug}.localhost"),
                    listen: 32000,
                    internal: 32001,
                },
            )
            .await
            .expect("seed app");
            Self {
                dir,
                cfg,
                pool,
                app,
            }
        }

        async fn git(&self, dir: &std::path::Path, args: &[&str]) -> String {
            crate::host::exec::run_cmd(
                "git",
                args,
                Some(dir),
                &[
                    ("GIT_AUTHOR_NAME", "t"),
                    ("GIT_AUTHOR_EMAIL", "t@t"),
                    ("GIT_COMMITTER_NAME", "t"),
                    ("GIT_COMMITTER_EMAIL", "t@t"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("HOME", "/nonexistent"),
                ],
                std::time::Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|e| panic!("git {args:?} in {}: {e:#}", dir.display()))
            .trim()
            .to_string()
        }

        /// Commit `files` on main and publish the tip into both mirrors
        /// the D1 path reads: the push mirror (`git-http/git/<slug>.git`,
        /// where `read_rev` resolves the deployed SHA) and the deploy
        /// mirror (`repos/<slug>.git`, where `checkout_worktree` materializes
        /// it — Ready state, so no hydration runs).
        async fn push_main(&mut self, files: &[(&str, &str)]) {
            let work = self.dir.join("work");
            std::fs::create_dir_all(&work).expect("work");
            self.git(&work, &["init", "-q", "--initial-branch=main", "."])
                .await;
            for (path, content) in files {
                let full = work.join(path);
                if let Some(parent) = full.parent() {
                    std::fs::create_dir_all(parent).expect("parent");
                }
                std::fs::write(&full, content).expect("write");
            }
            self.git(&work, &["add", "-A"]).await;
            self.git(&work, &["commit", "-qm", "seed"]).await;
            let sha = self.git(&work, &["rev-parse", "HEAD"]).await;
            for bare in [
                crate::git::git_store::build_wal(&self.cfg).mirror_path(&self.app.slug),
                crate::deploy::source::bare_repo(&self.cfg, &self.app.slug),
            ] {
                std::fs::create_dir_all(bare.parent().expect("mirror parent"))
                    .expect("mirror parent");
                self.git(
                    &self.dir,
                    &["init", "-q", "--bare", bare.to_str().expect("utf8")],
                )
                .await;
                self.git(
                    &bare,
                    &[
                        "fetch",
                        "-q",
                        work.to_str().expect("utf8"),
                        "+refs/heads/main:refs/heads/main",
                    ],
                )
                .await;
            }
            // Pin the deployed SHA on the row, like a finished deploy would.
            sqlx::query("UPDATE app SET last_deploy_sha = ? WHERE id = ?")
                .bind(&sha)
                .bind(&self.app.id)
                .execute(&self.pool)
                .await
                .expect("pin sha");
            self.app = crate::db::get_app(&self.pool, &self.app.id)
                .await
                .expect("reread")
                .expect("app row");
        }

        async fn seed_env(
            &self,
            label: &str,
            deployed_config: Option<&str>,
        ) -> crate::models::Environment {
            let env = crate::db::create_environment(
                &self.pool,
                &self.cfg,
                crate::db::NewEnvironment {
                    app_id: &self.app.id,
                    slug: &self.app.slug,
                    label,
                    kind: crate::models::EnvironmentKind::Branch,
                    git_ref: &format!("refs/heads/{label}"),
                    created_by: "test",
                    listen: 32010,
                    internal: 32011,
                },
            )
            .await
            .expect("seed env");
            crate::db::set_environment_deployed_config(&self.pool, &env.id, deployed_config)
                .await
                .expect("record config");
            crate::db::get_environment(&self.pool, &env.id)
                .await
                .expect("reread")
                .expect("env row")
        }

        fn store<'a>(
            &'a self,
            env: Option<&'a crate::models::Environment>,
        ) -> super::super::TargetStore<'a> {
            super::super::TargetStore {
                app: &self.app,
                env,
            }
        }

        fn finish(self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn prod_config(slug: &str, db: &str) -> String {
        serde_json::json!({
            "name": slug,
            "d1_databases": [{"binding": "DB", "database_name": db, "database_id": "prod-id"}],
        })
        .to_string()
    }

    /// A config from before naming was enforced: a `d1_databases` entry but
    /// no top-level `name`, the shape the legacy tolerance stamps.
    fn legacy_config(db: &str) -> String {
        serde_json::json!({
            "d1_databases": [{"binding": "DB", "database_name": db, "database_id": "prod-id"}],
        })
        .to_string()
    }

    /// A preview beside a `wrangler.jsonc` source: the preview resolves its
    /// own recorded config in its own dir, production keeps the checked-in
    /// `.jsonc` in its — neither leaks into the other's folder.
    #[tokio::test]
    async fn preview_and_production_materialize_into_separate_dirs() {
        let mut h = ProjectHarness::new("shop").await;
        let prod_wrangler = prod_config("shop", "PRODDB");
        let preview_wrangler = prod_config("shop", "PREVIEWDB");
        h.push_main(&[("wrangler.jsonc", prod_wrangler.as_str())])
            .await;
        let env = h.seed_env("feat", Some(preview_wrangler.as_str())).await;

        let preview_proj = ensure_project(&h.cfg, &h.pool, h.store(Some(&env)))
            .await
            .expect("preview materializes");
        assert_eq!(
            preview_proj.file_name().and_then(|n| n.to_str()),
            Some("shop.env-feat"),
            "previews get their own sibling dir"
        );
        assert_eq!(
            std::fs::read_to_string(preview_proj.join("wrangler.json")).expect("preview config"),
            prod_config("shop", "PREVIEWDB"),
        );
        assert!(
            !preview_proj.join("wrangler.jsonc").exists(),
            "production's .jsonc must not linger in the preview dir"
        );

        let prod_proj = ensure_project(&h.cfg, &h.pool, h.store(None))
            .await
            .expect("production materializes");
        assert_eq!(prod_proj.file_name().and_then(|n| n.to_str()), Some("shop"),);
        assert_eq!(
            std::fs::read_to_string(prod_proj.join("wrangler.jsonc")).expect("prod config"),
            prod_config("shop", "PRODDB"),
        );
        assert!(
            !prod_proj.join("wrangler.json").exists(),
            "the preview's wrangler.json must not linger in the production dir"
        );

        // Idempotent and non-interfering in both orders.
        let again = ensure_project(&h.cfg, &h.pool, h.store(Some(&env)))
            .await
            .expect("preview re-materializes");
        assert_eq!(
            std::fs::read_to_string(again.join("wrangler.json")).expect("preview config"),
            prod_config("shop", "PREVIEWDB"),
        );
        assert_eq!(
            std::fs::read_to_string(prod_proj.join("wrangler.jsonc")).expect("prod config"),
            prod_config("shop", "PRODDB"),
            "a preview call must not touch production's folder"
        );
        h.finish();
    }

    /// Delta F3(a): a generated-config app has no wrangler file in source, so
    /// the old code wrote production's recorded config for the preview. The
    /// preview must resolve its own recorded config instead.
    #[tokio::test]
    async fn preview_without_a_source_file_uses_its_record_not_productions() {
        let mut h = ProjectHarness::new("genapp").await;
        h.push_main(&[("src/index.ts", "export default {};")]).await;
        crate::db::set_deployed_config(&h.pool, &h.app.id, Some(&prod_config("genapp", "PRODDB")))
            .await
            .expect("production config");
        h.app = crate::db::get_app(&h.pool, &h.app.id)
            .await
            .expect("reread")
            .expect("app row");
        let env = h
            .seed_env("feat", Some(&prod_config("genapp", "PREVIEWDB")))
            .await;

        let preview_proj = ensure_project(&h.cfg, &h.pool, h.store(Some(&env)))
            .await
            .expect("preview materializes");
        assert_eq!(
            std::fs::read_to_string(preview_proj.join("wrangler.json")).expect("preview config"),
            prod_config("genapp", "PREVIEWDB"),
            "generated-config previews resolve their own record"
        );
        h.finish();
    }

    /// A preview deployed before config recording keeps the old chain
    /// (checked-in files, then the app's config) until its next deploy
    /// records the row.
    #[tokio::test]
    async fn legacy_preview_without_a_record_keeps_the_old_chain() {
        let mut h = ProjectHarness::new("legacy").await;
        h.push_main(&[("src/index.ts", "export default {};")]).await;
        crate::db::set_deployed_config(&h.pool, &h.app.id, Some(&prod_config("legacy", "PRODDB")))
            .await
            .expect("production config");
        h.app = crate::db::get_app(&h.pool, &h.app.id)
            .await
            .expect("reread")
            .expect("app row");
        let env = h.seed_env("feat", None).await;

        let preview_proj = ensure_project(&h.cfg, &h.pool, h.store(Some(&env)))
            .await
            .expect("preview materializes");
        assert_eq!(
            std::fs::read_to_string(preview_proj.join("wrangler.json")).expect("preview config"),
            prod_config("legacy", "PRODDB"),
        );
        h.finish();
    }

    /// A parseable preview record wins outright even without `name`: the
    /// slug is stamped in, and the preview never falls through to
    /// production's bindings (the F3 class). Before the fix a nameless
    /// preview record fell through to the checked-out files and then the
    /// app's production config.
    #[tokio::test]
    async fn nameless_preview_record_wins_with_the_slug_stamped() {
        let mut h = ProjectHarness::new("prev").await;
        h.push_main(&[("src/index.ts", "export default {};")]).await;
        crate::db::set_deployed_config(&h.pool, &h.app.id, Some(&prod_config("prev", "PRODDB")))
            .await
            .expect("production config");
        h.app = crate::db::get_app(&h.pool, &h.app.id)
            .await
            .expect("reread")
            .expect("app row");
        let env = h.seed_env("feat", Some(&legacy_config("PREVIEWDB"))).await;

        let preview_proj = ensure_project(&h.cfg, &h.pool, h.store(Some(&env)))
            .await
            .expect("preview materializes");
        let text =
            std::fs::read_to_string(preview_proj.join("wrangler.json")).expect("preview config");
        let value: serde_json::Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(value["name"], "prev", "{text}");
        assert_eq!(
            value["d1_databases"][0]["database_name"], "PREVIEWDB",
            "{text}"
        );
        h.finish();
    }

    /// The Void regression: an upload-staged tree checks in a nameless root
    /// stub, while the recorded config carries the project. The D1 plane
    /// must materialize the record — Cello refuses the stub outright
    /// (`…/wrangler.json has no 'name'`).
    #[tokio::test]
    async fn upload_stub_never_shadows_the_recorded_config() {
        let mut h = ProjectHarness::new("vcb").await;
        h.push_main(&[
            ("wrangler.json", r#"{"build":{"command":"true"}}"#),
            ("dist/ssr/wrangler.json", &prod_config("vcb", "db")),
        ])
        .await;
        let recorded = prod_config("vcb", "db");
        crate::db::set_deployed_config(&h.pool, &h.app.id, Some(&recorded))
            .await
            .expect("production config");
        h.app = crate::db::get_app(&h.pool, &h.app.id)
            .await
            .expect("reread")
            .expect("app row");

        let proj = ensure_project(&h.cfg, &h.pool, h.store(None))
            .await
            .expect("production materializes");
        assert_eq!(
            std::fs::read_to_string(proj.join("wrangler.json")).expect("prod config"),
            recorded,
            "the upload stub must not shadow the recorded config"
        );
        h.finish();
    }

    /// Legacy tolerance: a tree with no usable config and a nameless record
    /// (recorded before naming was enforced) still materializes with the
    /// slug stamped in as `name`.
    #[tokio::test]
    async fn legacy_nameless_record_gets_the_slug_stamped() {
        let mut h = ProjectHarness::new("oldapp").await;
        h.push_main(&[("src/index.ts", "export default {};")]).await;
        crate::db::set_deployed_config(&h.pool, &h.app.id, Some(&legacy_config("db")))
            .await
            .expect("production config");
        h.app = crate::db::get_app(&h.pool, &h.app.id)
            .await
            .expect("reread")
            .expect("app row");

        let proj = ensure_project(&h.cfg, &h.pool, h.store(None))
            .await
            .expect("production materializes");
        let text = std::fs::read_to_string(proj.join("wrangler.json")).expect("prod config");
        let value: serde_json::Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(value["name"], "oldapp", "{text}");
        assert_eq!(value["d1_databases"][0]["database_name"], "db", "{text}");
        h.finish();
    }

    #[test]
    fn project_name_stamping_keeps_healthy_configs_byte_identical() {
        let healthy = prod_config("shop", "PRODDB");
        assert_eq!(with_project_name(&healthy, "shop"), healthy);
        // JSONC survives untouched when the name is present.
        let jsonc = "{\n  // the worker\n  \"name\": \"shop\",\n  \"d1_databases\": [],\n}";
        assert_eq!(with_project_name(jsonc, "shop"), jsonc);
    }

    #[test]
    fn project_name_stamping_fills_a_missing_name() {
        let stamped = with_project_name(&legacy_config("db"), "oldapp");
        let value: serde_json::Value = serde_json::from_str(&stamped).expect("parse");
        assert_eq!(value["name"], "oldapp", "{stamped}");
        assert_eq!(value["d1_databases"][0]["database_name"], "db", "{stamped}");
        // Unparseable bytes pass through for Cello to reject as before.
        assert_eq!(with_project_name("{nope", "oldapp"), "{nope");
    }

    /// The database name rides as `cello d1`'s positional, and Cello has
    /// no `--` terminator: a dash-led name must never reach the argv.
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
}
