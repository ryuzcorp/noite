//! Disposable dual-fleet Replay runner (stack spec §7.2).
//!
//! The contract modules ([`super::scenario`], [`super::materialize`],
//! [`super::normalize`], [`super::diff`]) decide *what* a scenario means.
//! This module decides *how* it executes, and refuses to execute when the
//! preconditions are not met:
//!
//! 1. **Pinned inputs.** [`run_fingerprint_hex`] pins the scenario digest,
//!    every fixture digest, both pinned SHAs, and the runner/Cello versions
//!    into one immutable fingerprint. Artifact ids are recorded post-build
//!    on the run row (builds are not content-deterministic, so they audit
//!    rather than fingerprint). Re-running the same inputs always starts
//!    from clean state and must produce the same verdict.
//! 2. **Fresh isolated sides.** Each side provisions into its own fleet and
//!    bucket prefix (`replays/<replay_id>/{base,head}/`), seeds the same
//!    fixture SQL first, then applies that revision's `migrations_dir` in
//!    plan order with `d1_migrations` bookkeeping — the upgrade path, not
//!    just the final schema. Only the app under test writes to its
//!    disposable D1; assertions run on read-only connections.
//! 3. **Mandatory egress fence.** The host probe
//!    ([`super::egress::check_host_capability`]) runs before any fleet
//!    work, each side carries a [`FenceReceipt`][egress], and an outbound
//!    dial that succeeds aborts the run as an egress violation instead of
//!    merely logging.
//! 4. **Sequential steps.** Cookies flow through one jar per side, captures
//!    substitute into strictly later steps, declared volatility is masked
//!    identically on both sides, and tables compare as multisets while HTTP
//!    steps compare positionally ([`super::diff::compare_report`]).
//! 5. **Honest verdicts.** [`ReplayStatus`] is closed: `Errored` names the
//!    failing side and stage and is never reported as `Matched`/`DiffFound`.
//!    Reports are immutable once written; links to them are revocable.
//!
//! Fleet provisioning is the one seam: [`SideProvisioner`] is implemented
//! by the delivery wave against Cello fleets (build the pinned SHA, boot a
//! fenced fleet on the side's bucket prefix, hand back transports). The
//! transports in this module are real and complete — [`SqliteD1`] for
//! file-backed D1s (tests, local runs), [`CelloD1`] shelling the same
//! `cello d1 execute` contract `host::storage::d1` uses for fleet-backed
//! D1s, and [`ReqwestSender`] for step HTTP — so only the provisioner
//! itself is still to land.
//!
//! [egress]: super::egress::FenceReceipt

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use super::diff::{compare_report, DiffReport, StepResult, TableInput};
use super::egress::{check_host_capability, FenceReceipt};
use super::fixtures::{plan_migrations, render_schema_dump, split_seed_statements};
use super::hex_digest;
use super::materialize::{materialize, render_step, CookieJar, MaterializedInputs};
use super::normalize::{mask_captured_values, mask_json_paths, normalize_table, JsonPath};
use super::scenario::Scenario;
use super::store::ReplayStore;

/// Domain separator for [`run_fingerprint_hex`]: run fingerprints must
/// never collide with scenario or fixture digests.
pub const RUN_FINGERPRINT_DOMAIN: &str = "noite-replay-run/v1";

/// Largest step response body kept, in bytes. Bodies past this are
/// replaced by their redacted prefix: a chatty app under test must not
/// OOM the comparator.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Largest captured value kept, in bytes. Captures substitute into later
/// requests, so an unbounded capture is a request-smuggling budget.
pub const MAX_CAPTURE_BYTES: usize = 4096;

/// Most rows read per assertion. Past this the assertion is a dump, not a
/// check, and the run errors instead of comparing truncated data.
pub const MAX_ASSERTION_ROWS: usize = 10_000;

/// How long the executor waits to prove the fence: a successful outbound
/// dial aborts the run. Uses TEST-NET-1 (documentation space, never routed
/// meaningfully); on a fenced host the dial fails fast.
pub const EGRESS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Which side of the comparison. Sides never share fleets, jars, captures,
/// or D1s: one side's runtime values must never leak into the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Side {
    Base,
    Head,
}

impl Side {
    /// Stable name used in bucket prefixes, reports, and errors.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Head => "head",
        }
    }

    /// Both sides, base first: provisioning, seeding, and execution all
    /// follow this order so runs are deterministic.
    pub const ALL: [Side; 2] = [Side::Base, Side::Head];
}

/// The closed ReplayRun lifecycle (stack spec §3.3). Terminal states are
/// written once; [`ReplayStore`] refuses to overwrite them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayStatus {
    Queued,
    Preparing,
    Running,
    Diffing,
    Matched,
    DiffFound,
    Errored,
    Cancelled,
    Expired,
}

impl ReplayStatus {
    /// Stable wire value stored on the run row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Diffing => "diffing",
            Self::Matched => "matched",
            Self::DiffFound => "diff_found",
            Self::Errored => "errored",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    /// Parse a stored value. Unknown values are refused, never defaulted.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "preparing" => Some(Self::Preparing),
            "running" => Some(Self::Running),
            "diffing" => Some(Self::Diffing),
            "matched" => Some(Self::Matched),
            "diff_found" => Some(Self::DiffFound),
            "errored" => Some(Self::Errored),
            "cancelled" => Some(Self::Cancelled),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    /// Terminal states: the verdict or failure is recorded and immutable.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Matched | Self::DiffFound | Self::Errored | Self::Cancelled | Self::Expired
        )
    }
}

/// An operational failure: which side (when the failure belongs to one)
/// and which stage. Never a verdict — the store records it on the run row
/// and reports `Errored`, never `Matched`/`DiffFound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideError {
    pub side: Option<Side>,
    pub stage: String,
    pub message: String,
}

impl SideError {
    /// Build from fixed words plus names/statuses/counts only: bodies,
    /// fixtures, and secrets never enter an error message.
    pub fn new(side: Option<Side>, stage: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            side,
            stage: stage.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.side {
            Some(side) => write!(f, "{} {}: {}", side.as_str(), self.stage, self.message),
            None => write!(f, "{}: {}", self.stage, self.message),
        }
    }
}

/// Why a run refused to execute or failed mid-flight. Messages carry
/// names, counts, and statuses only — never bodies, fixtures, or secrets.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(
        "invalid revision SHA {sha:?}: replay needs a pinned 40 or 64 hex SHA, never a branch"
    )]
    BadSha { sha: String },
    #[error("fixture problem: {0}")]
    Fixture(#[from] crate::replay_scenario::fixtures::FixtureError),
    #[error("input problem: {0}")]
    Materialize(#[from] crate::replay_scenario::materialize::MaterializeError),
    #[error("egress fence refused: {0}")]
    Egress(#[from] crate::replay_scenario::egress::EgressError),
    #[error("store failure: {0}")]
    Store(#[from] sqlx::Error),
    #[error("{0}")]
    Side(SideError),
    #[error("cancelled")]
    Cancelled,
}

/// Read-only SQL against one side's disposable D1. Implementations MUST
/// refuse anything but read-only statements (the SQLite file handle opens
/// `mode=ro`; the Cello transport checks [`is_readonly_query`] before it
/// ever reaches the subprocess) and return rows as column-name maps.
#[async_trait::async_trait]
pub trait D1Read: Send + Sync {
    async fn query(&self, sql: &str) -> Result<Vec<BTreeMap<String, serde_json::Value>>, RunError>;
}

/// Write access to one side's disposable D1. Only the executor holds this,
/// only during the Preparing stage (fixture seed, then that revision's
/// migrations with `d1_migrations` bookkeeping). Steps and assertions never
/// see it.
#[async_trait::async_trait]
pub trait D1Write: Send + Sync {
    async fn exec_batch(&self, statements: &[String]) -> Result<(), RunError>;
}

/// One provisioned side: fenced fleet, transports, and the pins the report
/// records. Dropped only through [`SideProvisioner::teardown`], which the
/// executor calls on every exit path.
pub struct ProvisionedSide {
    pub base_url: String,
    pub fence: FenceReceipt,
    pub read: Arc<dyn D1Read>,
    pub write: Arc<dyn D1Write>,
    pub artifact_id: String,
    pub migrations: Vec<(String, String)>,
}

/// Builds and boots one disposable side fleet per revision. Implemented by
/// the delivery wave against Cello fleets; the executor only relies on the
/// contract here: same fixture bytes in, fenced fleet out, teardown always.
#[async_trait::async_trait]
pub trait SideProvisioner: Send + Sync {
    /// The Cello version sides will boot. Needed pre-provision so the
    /// input fingerprint pins the runtime before any fleet work.
    async fn cello_version(&self) -> String;
    /// Build `sha`, boot a fenced fleet on `bucket_prefix`
    /// (`replays/<replay_id>/{base,head}/`), apply `env`, and hand back
    /// transports. The fleet serves the exact pinned SHA with egress
    /// blocked; anything else is [`RunError::Side`].
    async fn provision(
        &self,
        side: Side,
        sha: &str,
        env: &BTreeMap<String, String>,
        bucket_prefix: &str,
    ) -> Result<ProvisionedSide, RunError>;
    /// Destroy the side's fleet and release its bucket prefix. Best-effort
    /// by contract; the executor calls it on every exit path and logs —
    /// never surfaces — failures.
    async fn teardown(&self, side: Side, provisioned: ProvisionedSide);
}

/// One executed step's raw outcome, before comparison normalization.
pub struct SentStep {
    pub status: u16,
    pub set_cookies: Vec<String>,
    pub body: serde_json::Value,
}

/// Sends one rendered step to a side's fleet. [`ReqwestSender`] is the
/// production implementation; tests inject fakes or local servers.
#[async_trait::async_trait]
pub trait StepSender: Send + Sync {
    async fn send(
        &self,
        origin: &str,
        rendered: &super::materialize::RenderedStep,
        cookie: Option<String>,
        timeout: Duration,
    ) -> Result<SentStep, RunError>;
}

/// [`StepSender`] over HTTPS with redirects disabled: the executor records
/// the actual status (a 3xx is data, not a navigation), one jar-supplied
/// `Cookie` header at most, and a bounded body.
pub struct ReqwestSender {
    client: reqwest::Client,
}

impl ReqwestSender {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client with no redirects always builds"),
        }
    }
}

impl Default for ReqwestSender {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl StepSender for ReqwestSender {
    async fn send(
        &self,
        origin: &str,
        rendered: &super::materialize::RenderedStep,
        cookie: Option<String>,
        timeout: Duration,
    ) -> Result<SentStep, RunError> {
        let url = format!("{}{}", origin.trim_end_matches('/'), rendered.path);
        let method = reqwest::Method::from_bytes(rendered.method.as_bytes()).map_err(|_| {
            RunError::Side(SideError::new(
                None,
                "send",
                format!("step {:?} names an invalid HTTP method", rendered.name),
            ))
        })?;
        let mut request = self.client.request(method, &url).timeout(timeout);
        for (name, value) in &rendered.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(cookie) = cookie {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        if let Some(body) = &rendered.body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "send",
                format!(
                    "step {:?}: request failed ({})",
                    rendered.name,
                    send_failure_class(&e)
                ),
            ))
        })?;
        let status = response.status().as_u16();
        let mut set_cookies = Vec::new();
        for value in response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
        {
            if let Ok(text) = value.to_str() {
                if text.len() <= super::materialize::MAX_COOKIE_VAL_LEN + 128 {
                    set_cookies.push(text.to_string());
                }
            }
        }
        let bytes = response.bytes().await.map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "send",
                format!(
                    "step {:?}: unreadable response ({})",
                    rendered.name,
                    send_failure_class(&e)
                ),
            ))
        })?;
        let body = parse_response_body(&bytes);
        Ok(SentStep {
            status,
            set_cookies,
            body,
        })
    }
}

/// Fixed failure classes for send errors: timeouts, connects, and bodies
/// stay counts, never URLs or transports, in run rows.
fn send_failure_class(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() {
        "body"
    } else if error.is_decode() {
        "decode"
    } else {
        "request"
    }
}

/// Parse a step body: JSON when it parses, else the (capped) text as a
/// string leaf so comparison still sees it. Bodies are app data over
/// synthetic fixtures; the report redacts them on record.
fn parse_response_body(bytes: &[u8]) -> serde_json::Value {
    let capped = if bytes.len() > MAX_RESPONSE_BYTES {
        &bytes[..MAX_RESPONSE_BYTES]
    } else {
        bytes
    };
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(capped) {
        return value;
    }
    serde_json::Value::String(String::from_utf8_lossy(capped).into_owned())
}

/// File-backed D1 transport: one read-only pool for assertions, one
/// read-write pool the executor holds only during Preparing. Used by tests
/// and local runs; fleet-backed sides use [`CelloD1`].
pub struct SqliteD1 {
    pool: sqlx::SqlitePool,
    read_only: bool,
}

impl SqliteD1 {
    /// Open a read-write handle (seeding + migrations, Preparing only).
    pub async fn open_write(path: &Path) -> Result<Self, RunError> {
        let url = format!("sqlite:{}?mode=rwc", path.to_string_lossy());
        let pool = sqlx::SqlitePool::connect(&url).await?;
        Ok(Self {
            pool,
            read_only: false,
        })
    }

    /// Open a read-only handle (assertions, Running/Diffing). SQLite
    /// enforces read-only at the connection: a write assertion fails here
    /// no matter what the loader thought of its shape.
    pub async fn open_read_only(path: &Path) -> Result<Self, RunError> {
        let url = format!("sqlite:{}?mode=ro", path.to_string_lossy());
        let pool = sqlx::SqlitePool::connect(&url).await?;
        Ok(Self {
            pool,
            read_only: true,
        })
    }
}

#[async_trait::async_trait]
impl D1Read for SqliteD1 {
    async fn query(&self, sql: &str) -> Result<Vec<BTreeMap<String, serde_json::Value>>, RunError> {
        if !is_readonly_query(sql) {
            return Err(RunError::Side(SideError::new(
                None,
                "assert",
                "assertion is not read-only; replay assertions are SELECT-only",
            )));
        }
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if out.len() >= MAX_ASSERTION_ROWS {
                return Err(RunError::Side(SideError::new(
                    None,
                    "assert",
                    format!("assertion reads past {MAX_ASSERTION_ROWS} rows; narrow it"),
                )));
            }
            out.push(decode_row(&row));
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl D1Write for SqliteD1 {
    async fn exec_batch(&self, statements: &[String]) -> Result<(), RunError> {
        if self.read_only {
            return Err(RunError::Side(SideError::new(
                None,
                "prepare",
                "seed/migration write on a read-only handle",
            )));
        }
        let mut tx = self.pool.begin().await?;
        for statement in statements {
            sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// Decode one SQLite row deterministically, in storage-affinity order:
/// integer, then float, then text, then blob-as-lowercase-hex, else null.
/// SQLite's dynamic typing means the same logical value can arrive in a
/// different class on each side (a `TEXT` id that parses as a number, a
/// whole-number `REAL`); both sides decode identically, so the verdict
/// never depends on the class — and number-aware capture masking (see
/// [`execute_side`]) keeps volatile ids masked whatever class they land
/// in. Large integers keep full precision because integers try first.
fn decode_row(row: &sqlx::sqlite::SqliteRow) -> BTreeMap<String, serde_json::Value> {
    use sqlx::{Column as _, Row as _};
    let mut map = BTreeMap::new();
    for index in 0..row.len() {
        let name = row.column(index).name().to_string();
        let value = row
            .try_get::<Option<i64>, _>(index)
            .ok()
            .flatten()
            .map(serde_json::Value::from)
            .or_else(|| {
                row.try_get::<Option<f64>, _>(index)
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::Number::from_f64(v).map(serde_json::Value::Number))
            })
            .or_else(|| {
                row.try_get::<Option<String>, _>(index)
                    .ok()
                    .flatten()
                    .map(serde_json::Value::String)
            })
            .or_else(|| {
                row.try_get::<Option<Vec<u8>>, _>(index)
                    .ok()
                    .flatten()
                    .map(|bytes| serde_json::Value::String(hex_digest(&bytes)))
            })
            .unwrap_or(serde_json::Value::Null);
        map.insert(name, value);
    }
    map
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Fleet-backed D1 transport shelling the same `cello d1 execute` contract
/// `host::storage::d1` uses: `--command` for single statements, `--batch
/// --json` with `[{"sql": …}]` stdin and a `{results:[…]}` array reply per
/// statement. Read-only is enforced *before* the subprocess: Cello would
/// happily run a write, so [`is_readonly_query`] refusal here is the
/// authorization boundary for fleet sides.
pub struct CelloD1 {
    cello_bin: PathBuf,
    database: String,
    bucket: String,
    env: BTreeMap<String, String>,
    read_only: bool,
}

impl CelloD1 {
    pub fn new(
        cello_bin: PathBuf,
        database: impl Into<String>,
        bucket: impl Into<String>,
        env: BTreeMap<String, String>,
        read_only: bool,
    ) -> Self {
        Self {
            cello_bin,
            database: database.into(),
            bucket: bucket.into(),
            env: env.into_iter().collect(),
            read_only,
        }
    }

    async fn cello(&self, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>, RunError> {
        let mut command = tokio::process::Command::new(&self.cello_bin);
        command.args(args);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        if stdin.is_some() {
            command.stdin(std::process::Stdio::piped());
        }
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        let mut child = command.spawn().map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "d1",
                format!("cello subprocess failed to start ({e})"),
            ))
        })?;
        if let Some(input) = stdin {
            use tokio::io::AsyncWriteExt as _;
            if let Some(mut piped) = child.stdin.take() {
                piped.write_all(&input).await.map_err(|e| {
                    RunError::Side(SideError::new(
                        None,
                        "d1",
                        format!("cello stdin failed ({e})"),
                    ))
                })?;
            }
        }
        let output = child.wait_with_output().await.map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "d1",
                format!("cello wait failed ({e})"),
            ))
        })?;
        if !output.status.success() {
            // Stderr can carry bucket paths: it goes to the runner log only.
            tracing::warn!(
                status = ?output.status,
                stderr = %String::from_utf8_lossy(&output.stderr).chars().take(300).collect::<String>(),
                "cello d1 execute refused",
            );
            return Err(RunError::Side(SideError::new(
                None,
                "d1",
                format!(
                    "cello d1 execute exited {}",
                    output.status.code().unwrap_or(-1)
                ),
            )));
        }
        Ok(output.stdout)
    }
}

#[async_trait::async_trait]
impl D1Read for CelloD1 {
    async fn query(&self, sql: &str) -> Result<Vec<BTreeMap<String, serde_json::Value>>, RunError> {
        if !is_readonly_query(sql) {
            return Err(RunError::Side(SideError::new(
                None,
                "assert",
                "assertion is not read-only; replay assertions are SELECT-only",
            )));
        }
        let input = serde_json::json!([{ "sql": sql }]).to_string().into_bytes();
        let out = self
            .cello(
                &[
                    "d1",
                    "execute",
                    &self.database,
                    "--batch",
                    "--json",
                    "--bucket",
                    &self.bucket,
                ],
                Some(input),
            )
            .await?;
        let reply: serde_json::Value = serde_json::from_slice(&out).map_err(|_| {
            RunError::Side(SideError::new(None, "d1", "cello batch reply is not JSON"))
        })?;
        let items = reply.as_array().ok_or_else(|| {
            RunError::Side(SideError::new(
                None,
                "d1",
                "cello batch reply is not an array",
            ))
        })?;
        if items.len() != 1 {
            return Err(RunError::Side(SideError::new(
                None,
                "d1",
                "cello batch reply carries no result for the assertion",
            )));
        }
        let rows = items[0]
            .get("results")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                RunError::Side(SideError::new(
                    None,
                    "d1",
                    "cello batch result carries no rows",
                ))
            })?;
        if rows.len() > MAX_ASSERTION_ROWS {
            return Err(RunError::Side(SideError::new(
                None,
                "assert",
                format!("assertion reads past {MAX_ASSERTION_ROWS} rows; narrow it"),
            )));
        }
        let mut mapped = Vec::with_capacity(rows.len());
        for row in rows {
            let mut map = BTreeMap::new();
            if let Some(obj) = row.as_object() {
                for (key, value) in obj {
                    map.insert(key.clone(), value.clone());
                }
            }
            mapped.push(map);
        }
        Ok(mapped)
    }
}

#[async_trait::async_trait]
impl D1Write for CelloD1 {
    async fn exec_batch(&self, statements: &[String]) -> Result<(), RunError> {
        if self.read_only {
            return Err(RunError::Side(SideError::new(
                None,
                "prepare",
                "seed/migration write on a read-only handle",
            )));
        }
        // Chunked so one statement's failure names its chunk, and one
        // subprocess never carries an unbounded batch.
        for chunk in statements.chunks(50) {
            let items: Vec<serde_json::Value> = chunk
                .iter()
                .map(|sql| serde_json::json!({ "sql": sql }))
                .collect();
            let out = self
                .cello(
                    &[
                        "d1",
                        "execute",
                        &self.database,
                        "--batch",
                        "--json",
                        "--bucket",
                        &self.bucket,
                    ],
                    Some(serde_json::Value::Array(items).to_string().into_bytes()),
                )
                .await?;
            let reply: serde_json::Value = serde_json::from_slice(&out).map_err(|_| {
                RunError::Side(SideError::new(None, "d1", "cello batch reply is not JSON"))
            })?;
            let count = reply.as_array().map_or(0, Vec::len);
            if count != chunk.len() {
                return Err(RunError::Side(SideError::new(
                    None,
                    "prepare",
                    "cello batch reply drops statements",
                )));
            }
        }
        Ok(())
    }
}

/// Read-only shape for assertion SQL: after leading whitespace and SQL
/// comments, the statement opens with `SELECT`, `WITH`, `VALUES`, or
/// `EXPLAIN`. Anything else (INSERT/UPDATE/DELETE/DDL/PRAGMA/…) is
/// refused before it reaches any connection. This is a second lock on top
/// of the read-only connections, not the authorization itself.
pub fn is_readonly_query(sql: &str) -> bool {
    let mut rest = sql.trim_start().to_string();
    loop {
        let trimmed = rest.trim_start().to_string();
        rest = trimmed;
        if let Some(after) = rest.strip_prefix("--").map(str::to_string) {
            rest = after.split('\n').skip(1).collect::<Vec<_>>().join("\n");
        } else if rest.starts_with("/*") {
            let Some(end) = rest.find("*/") else {
                return false;
            };
            rest = rest[end + 2..].to_string();
        } else {
            break;
        }
    }
    // A parenthesized SELECT (`(SELECT …)`) or a leading CTE is still a
    // read; anything else must name its keyword outright.
    let trimmed = rest.trim_start();
    let rest = trimmed
        .strip_prefix('(')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    const ALLOWED: &[&str] = &["select", "with", "values", "explain"];
    let prefix_ok = ALLOWED.iter().any(|keyword| {
        rest.len() >= keyword.len()
            && rest[..keyword.len()].eq_ignore_ascii_case(keyword)
            && rest[keyword.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
    });
    prefix_ok && !has_trailing_statement(sql)
}

/// True when a second top-level statement follows the first `;` (outside
/// string literals and comments). A read-shaped prefix must not smuggle a
/// write behind one semicolon; a single trailing `;` with only
/// whitespace/comments after it is still one statement.
fn has_trailing_statement(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line = false;
    let mut in_block = false;
    let mut seen_semi = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line {
            if b == b'\n' {
                in_line = false;
            }
            i += 1;
            continue;
        }
        if in_block {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                if seen_semi {
                    return true;
                }
                in_single = true;
            }
            b'"' => {
                if seen_semi {
                    return true;
                }
                in_double = true;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                in_line = true;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block = true;
                i += 1;
            }
            b';' => {
                if seen_semi {
                    return true;
                }
                seen_semi = true;
            }
            b if seen_semi && !b.is_ascii_whitespace() => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// A pinned revision: 40 (SHA-1) or 64 (SHA-256) lowercase hex. Branch
/// names, tags, `HEAD`, and short SHAs are refused — replay compares
/// immutable revisions, never moving refs.
pub fn is_pinned_sha(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Deterministic fingerprint over everything the run depends on: the
/// scenario pin, every fixture digest, both pinned SHAs, and the
/// runner/Cello versions. Artifact ids are recorded post-build on the run
/// row (builds are not content-addressed); equality of this fingerprint
/// means equality of inputs, so reruns reproduce by construction.
pub fn run_fingerprint_hex(
    materialized: &MaterializedInputs,
    base_sha: &str,
    head_sha: &str,
    runner_version: &str,
    cello_version: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(RUN_FINGERPRINT_DOMAIN.as_bytes());
    hasher.update(b"\nscenario:");
    hasher.update(materialized.scenario_digest.as_bytes());
    hasher.update(b"\n");
    for (binding, digest) in &materialized.fixture_digests {
        hasher.update(b"fixture:");
        hasher.update(binding.as_bytes());
        hasher.update(b":");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    for (label, sha) in [("base", base_sha), ("head", head_sha)] {
        hasher.update(label.as_bytes());
        hasher.update(b":");
        hasher.update(sha.to_lowercase().as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"runner:");
    hasher.update(runner_version.as_bytes());
    hasher.update(b"\ncello:");
    hasher.update(cello_version.as_bytes());
    hasher.update(b"\n");
    hex_digest(hasher.finalize().as_slice())
}

/// One full run's inputs, validated and pinned before any fleet work.
pub struct RunRequest {
    pub replay_id: String,
    pub project_id: String,
    pub scenario: Scenario,
    pub fixtures: BTreeMap<String, Vec<u8>>,
    pub base_sha: String,
    pub head_sha: String,
    pub env: BTreeMap<String, String>,
}

/// The completed comparison plus the pins the report records.
pub struct CompletedRun {
    pub report: DiffReport,
    pub base_artifact: String,
    pub head_artifact: String,
    pub base_schema: String,
    pub head_schema: String,
    pub fence: String,
}

/// Execute one replay end to end: fingerprint → fence probe → provision
/// both sides → seed → migrate → steps → assertions → compare. Status
/// transitions go through [`ReplayStore`] (terminal states immutable,
/// cancellation honored between phases); both sides tear down on every
/// exit path. `admission` is the runner's heavy-job semaphore, shared
/// with builds: one dual-fleet run holds one permit.
pub async fn run_replay(
    store: &ReplayStore,
    provisioner: &dyn SideProvisioner,
    sender: &dyn StepSender,
    admission: Arc<tokio::sync::Semaphore>,
    request: RunRequest,
) -> Result<CompletedRun, RunError> {
    for sha in [&request.base_sha, &request.head_sha] {
        if !is_pinned_sha(sha) {
            return Err(RunError::BadSha { sha: sha.clone() });
        }
    }
    let materialized = materialize(&request.scenario, &request.fixtures)?;
    let cello_version = provisioner.cello_version().await;
    let fingerprint = run_fingerprint_hex(
        &materialized,
        &request.base_sha,
        &request.head_sha,
        env!("CARGO_PKG_VERSION"),
        &cello_version,
    );
    let scenario_text = String::from_utf8_lossy(&request.scenario.canonical_json()).into_owned();
    let fixtures_text = fixtures_json(&request.fixtures);
    let env_text = serde_json::to_string(&request.env).unwrap_or_else(|_| "{}".to_string());
    store
        .create_run(
            &request.replay_id,
            &request.project_id,
            &request.base_sha.to_lowercase(),
            &request.head_sha.to_lowercase(),
            &materialized,
            &fingerprint,
            &cello_version,
            &scenario_text,
            &fixtures_text,
            &env_text,
        )
        .await?;
    let outcome = run_guarded(store, provisioner, sender, admission, &request).await;
    finalize_run(store, &request.replay_id, outcome).await
}

/// Finalize one execution: verdict rows for completed comparisons,
/// terminal states for failures. Shared by the direct path and the queue
/// worker so both report identically.
async fn finalize_run(
    store: &ReplayStore,
    replay_id: &str,
    outcome: Result<CompletedRun, RunError>,
) -> Result<CompletedRun, RunError> {
    match outcome {
        Ok(completed) => {
            let verdict = if completed.report.matched {
                ReplayStatus::Matched
            } else {
                ReplayStatus::DiffFound
            };
            store.finish_report(replay_id, verdict, &completed).await?;
            Ok(completed)
        }
        Err(RunError::Cancelled) => {
            // The row may already be terminal (an operator cancel won the
            // race): either way the run ends cancelled, never half-written.
            let _ = store.set_status(replay_id, ReplayStatus::Cancelled).await;
            Err(RunError::Cancelled)
        }
        Err(RunError::Side(error)) => {
            store.fail_run(replay_id, &error).await?;
            Err(RunError::Side(error))
        }
        Err(other) => {
            let error = SideError::new(None, "prepare", other.to_string());
            store.fail_run(replay_id, &error).await?;
            Err(RunError::Side(error))
        }
    }
}

/// Execute one worker-claimed run: rehydrate its queued inputs, resolve
/// the runtime pins, then run the shared guarded execution. A claim whose
/// stored inputs no longer parse fails the run instead of executing
/// something the operator did not enqueue.
pub async fn run_claimed(
    store: &ReplayStore,
    provisioner: &dyn SideProvisioner,
    sender: &dyn StepSender,
    admission: Arc<tokio::sync::Semaphore>,
    claim: &super::store::ReplayClaim,
) -> Result<CompletedRun, RunError> {
    let scenario = Scenario::parse_yaml(&claim.scenario_text).map_err(|e| {
        RunError::Side(SideError::new(
            None,
            "prepare",
            format!("queued scenario refused ({e})"),
        ))
    })?;
    let fixture_texts: BTreeMap<String, String> = serde_json::from_str(&claim.fixtures_text)
        .map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "prepare",
                format!("queued fixtures refused ({e})"),
            ))
        })?;
    let fixtures: BTreeMap<String, Vec<u8>> = fixture_texts
        .into_iter()
        .map(|(binding, text)| (binding, text.into_bytes()))
        .collect();
    let materialized = materialize(&scenario, &fixtures)?;
    let env: BTreeMap<String, String> = serde_json::from_str(&claim.env_text).map_err(|e| {
        RunError::Side(SideError::new(
            None,
            "prepare",
            format!("queued env refused ({e})"),
        ))
    })?;
    let cello_version = provisioner.cello_version().await;
    let fingerprint = run_fingerprint_hex(
        &materialized,
        &claim.base_sha,
        &claim.head_sha,
        env!("CARGO_PKG_VERSION"),
        &cello_version,
    );
    store
        .set_runtime_pins(&claim.replay_id, &cello_version, &fingerprint)
        .await?;
    let request = RunRequest {
        replay_id: claim.replay_id.clone(),
        project_id: claim.project_id.clone(),
        scenario,
        fixtures,
        base_sha: claim.base_sha.clone(),
        head_sha: claim.head_sha.clone(),
        env,
    };
    let outcome = run_guarded(store, provisioner, sender, admission, &request).await;
    finalize_run(store, &request.replay_id, outcome).await
}

/// Serialize fixture bytes for the queue row. [`materialize`] validated
/// them as UTF-8 seed text, so the conversion back is lossless.
pub fn fixtures_json(fixtures: &BTreeMap<String, Vec<u8>>) -> String {
    let texts: BTreeMap<&str, &str> = fixtures
        .iter()
        .map(|(binding, bytes)| (binding.as_str(), std::str::from_utf8(bytes).unwrap_or("")))
        .collect();
    serde_json::to_string(&texts).unwrap_or_else(|_| "{}".to_string())
}

/// The provisioned pair with guaranteed teardown: every exit path below
/// releases both sides before the run row is finalized.
struct ActiveSides<'p> {
    provisioner: &'p dyn SideProvisioner,
    sides: Vec<(Side, ProvisionedSide)>,
}

impl<'p> ActiveSides<'p> {
    async fn release(self) {
        for (side, provisioned) in self.sides {
            self.provisioner.teardown(side, provisioned).await;
        }
    }
}

async fn run_guarded(
    store: &ReplayStore,
    provisioner: &dyn SideProvisioner,
    sender: &dyn StepSender,
    admission: Arc<tokio::sync::Semaphore>,
    request: &RunRequest,
) -> Result<CompletedRun, RunError> {
    store.check_cancelled(&request.replay_id).await?;
    // One heavy-job permit for the whole dual-fleet run: builds and replays
    // share this semaphore so a replay burst cannot OOM production.
    let _permit = admission.acquire_owned().await.map_err(|_| {
        RunError::Side(SideError::new(
            None,
            "prepare",
            "heavy-job semaphore closed",
        ))
    })?;
    store.check_cancelled(&request.replay_id).await?;
    // The fence probe runs before any fleet work: no primitive, no replay.
    let receipt = check_host_capability()?;
    tracing::debug!(
        fence = receipt.kind.as_str(),
        "replay egress pre-flight passed"
    );
    prove_fence_blocked().await?;
    // Enter Preparing from Queued (direct path) or continue from Preparing
    // (worker-claimed path — the claim already flipped it atomically).
    // Anything else means the row moved under us; refuse, never overwrite.
    let current = store
        .get_run(&request.replay_id)
        .await?
        .and_then(|row| ReplayStatus::parse(&row.status));
    match current {
        Some(ReplayStatus::Queued) => {
            store
                .set_status(&request.replay_id, ReplayStatus::Preparing)
                .await
                .map_err(|e| {
                    RunError::Side(SideError::new(
                        None,
                        "prepare",
                        format!("state transition refused ({e})"),
                    ))
                })?;
        }
        Some(ReplayStatus::Preparing) => {}
        _ => {
            return Err(RunError::Side(SideError::new(
                None,
                "prepare",
                "run left the queued/preparing states before provisioning",
            )));
        }
    }
    let mut active = ActiveSides {
        provisioner,
        sides: Vec::new(),
    };
    for side in Side::ALL {
        store.check_cancelled(&request.replay_id).await?;
        let sha = match side {
            Side::Base => &request.base_sha,
            Side::Head => &request.head_sha,
        };
        let bucket_prefix = format!("replays/{}/{}/", request.replay_id, side.as_str());
        match provisioner
            .provision(side, sha, &request.env, &bucket_prefix)
            .await
        {
            Ok(provisioned) => active.sides.push((side, provisioned)),
            Err(error) => {
                active.release().await;
                return Err(error);
            }
        }
    }
    let outcome = run_provisioned(store, sender, request, &active).await;
    active.release().await;
    outcome
}

async fn run_provisioned(
    store: &ReplayStore,
    sender: &dyn StepSender,
    request: &RunRequest,
    active: &ActiveSides<'_>,
) -> Result<CompletedRun, RunError> {
    let timeout = Duration::from_secs(request.scenario.timeout_seconds.clamp(1, 600).into());
    let mut prepared = Vec::new();
    for (side, provisioned) in &active.sides {
        store.check_cancelled(&request.replay_id).await?;
        // Same fixture seed on both sides, before either side migrates:
        // the upgrade path runs over populated data on purpose.
        for (binding, bytes) in &request.fixtures {
            let text = String::from_utf8_lossy(bytes);
            let statements = split_seed_statements(&text).map_err(|e| {
                RunError::Side(SideError::new(
                    Some(*side),
                    "prepare",
                    format!("fixture for binding {binding:?} refused ({e})"),
                ))
            })?;
            provisioned
                .write
                .exec_batch(&statements)
                .await
                .map_err(|e| {
                    into_side(
                        *side,
                        "seed",
                        e,
                        &format!("fixture seed for binding {binding:?} failed"),
                    )
                })?;
        }
        // That revision's migrations, in plan order, with d1_migrations
        // bookkeeping so reruns and retries stay forward-only per side.
        let names: Vec<String> = provisioned
            .migrations
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let ordered = plan_migrations(&names).map_err(|e| {
            RunError::Side(SideError::new(
                Some(*side),
                "migrate",
                format!("migration plan refused ({e})"),
            ))
        })?;
        let by_name: BTreeMap<&str, &str> = provisioned
            .migrations
            .iter()
            .map(|(name, sql)| (name.as_str(), sql.as_str()))
            .collect();
        let mut applied = Vec::new();
        for name in ordered {
            let sql = by_name.get(name.as_str()).copied().unwrap_or("");
            let statements = split_seed_statements(sql).map_err(|e| {
                RunError::Side(SideError::new(
                    Some(*side),
                    "migrate",
                    format!("migration {name:?} refused ({e})"),
                ))
            })?;
            provisioned
                .write
                .exec_batch(&statements)
                .await
                .map_err(|e| {
                    into_side(*side, "migrate", e, &format!("migration {name:?} failed"))
                })?;
            applied.push(name.clone());
        }
        record_migrations(provisioned, &applied)
            .await
            .map_err(|e| into_side(*side, "migrate", e, "migration bookkeeping failed"))?;
        let schema = capture_schema(provisioned)
            .await
            .map_err(|e| into_side(*side, "migrate", e, "post-migration schema capture failed"))?;
        prepared.push((*side, schema));
    }
    store
        .set_status(&request.replay_id, ReplayStatus::Running)
        .await
        .map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "store",
                format!("run state refused ({e})"),
            ))
        })?;
    let mut outcomes: BTreeMap<Side, SideOutcome> = BTreeMap::new();
    for (side, provisioned) in &active.sides {
        store.check_cancelled(&request.replay_id).await?;
        let deadline = step_deadline(&request.scenario, timeout);
        let outcome = tokio::time::timeout(
            deadline,
            execute_side(*side, &request.scenario, provisioned, sender, timeout),
        )
        .await
        .map_err(|_| {
            RunError::Side(SideError::new(
                Some(*side),
                "timeout",
                "side exceeded its step deadline",
            ))
        })??;
        outcomes.insert(*side, outcome);
    }
    store.check_cancelled(&request.replay_id).await?;
    store
        .set_status(&request.replay_id, ReplayStatus::Diffing)
        .await
        .map_err(|e| {
            RunError::Side(SideError::new(
                None,
                "store",
                format!("run state refused ({e})"),
            ))
        })?;
    let base = outcomes.get(&Side::Base).expect("base side executed");
    let head = outcomes.get(&Side::Head).expect("head side executed");
    let tables = assertion_tables(&request.scenario, base, head).map_err(|e| {
        RunError::Side(SideError::new(
            None,
            "diff",
            format!("assertion compare refused ({e})"),
        ))
    })?;
    let inputs: Vec<TableInput<'_>> = tables.iter().map(|table| table.as_input()).collect();
    let report = compare_report(&base.steps, &head.steps, &inputs);
    let schemas: BTreeMap<Side, String> = prepared.into_iter().collect();
    let fence = active
        .sides
        .first()
        .map(|(_, provisioned)| provisioned.fence.kind.as_str().to_string())
        .unwrap_or_default();
    Ok(CompletedRun {
        report,
        base_artifact: active
            .sides
            .iter()
            .find(|(side, _)| *side == Side::Base)
            .map(|(_, provisioned)| provisioned.artifact_id.clone())
            .unwrap_or_default(),
        head_artifact: active
            .sides
            .iter()
            .find(|(side, _)| *side == Side::Head)
            .map(|(_, provisioned)| provisioned.artifact_id.clone())
            .unwrap_or_default(),
        base_schema: schemas.get(&Side::Base).cloned().unwrap_or_default(),
        head_schema: schemas.get(&Side::Head).cloned().unwrap_or_default(),
        fence,
    })
}

/// Map a transport error onto its side and stage without leaking the
/// transport's internals (paths, URLs, subprocess stderr stay in the log).
fn into_side(side: Side, stage: &str, error: RunError, context: &str) -> RunError {
    match error {
        RunError::Side(mut inner) => {
            inner.side = Some(side);
            if inner.stage.is_empty() {
                inner.stage = stage.to_string();
            }
            RunError::Side(inner)
        }
        RunError::Cancelled => RunError::Cancelled,
        other => RunError::Side(SideError::new(
            Some(side),
            stage,
            format!("{context} ({other})"),
        )),
    }
}

/// Record applied migration names into the side's `d1_migrations` table:
/// reruns and retries skip applied files instead of re-applying them.
async fn record_migrations(
    provisioned: &ProvisionedSide,
    applied: &[String],
) -> Result<(), RunError> {
    let mut statements =
        vec!["CREATE TABLE IF NOT EXISTS d1_migrations (name TEXT PRIMARY KEY)".to_string()];
    for name in applied {
        statements.push(format!(
            "INSERT OR IGNORE INTO d1_migrations (name) VALUES ({})",
            quote_literal(name)
        ));
    }
    provisioned.write.exec_batch(&statements).await
}

fn quote_literal(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

/// Capture the side's post-migration schema: table DDL plus applied
/// migration names, zero user rows. Stored on the report and served to
/// `error_inspect_for_replay` as the schema context.
async fn capture_schema(provisioned: &ProvisionedSide) -> Result<String, RunError> {
    let rows = provisioned
        .read
        .query("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL ORDER BY name")
        .await?;
    let mut tables = Vec::new();
    for row in rows {
        let name = row
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let sql = row
            .get("sql")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if !name.is_empty() && !sql.is_empty() {
            tables.push((name, sql));
        }
    }
    let applied = provisioned
        .read
        .query("SELECT name FROM d1_migrations ORDER BY name")
        .await
        .unwrap_or_default();
    let mut migrations = Vec::new();
    for row in applied {
        if let Some(name) = row.get("name").and_then(serde_json::Value::as_str) {
            migrations.push(name.to_string());
        }
    }
    Ok(render_schema_dump(&tables, &migrations))
}

/// Prove the fence drops outbound traffic: a successful dial to
/// documentation space aborts the run as an egress violation. A failed
/// dial is consistent with fencing (and the per-side receipts plus the
/// host probe are the positive evidence); only success condemns.
async fn prove_fence_blocked() -> Result<(), RunError> {
    let probe = tokio::net::TcpStream::connect("192.0.2.1:81");
    match tokio::time::timeout(EGRESS_PROBE_TIMEOUT, probe).await {
        Ok(Ok(_)) => Err(RunError::Side(SideError::new(
            None,
            "egress-fence",
            "outbound dial succeeded: the fence is not blocking egress, refusing the run",
        ))),
        Ok(Err(_)) | Err(_) => Ok(()),
    }
}

/// Whole-side deadline: per-step timeout times steps plus a fixed margin
/// for seeding and assertions. Bounded so a hung fleet cannot hold the
/// heavy-job permit forever.
fn step_deadline(scenario: &Scenario, per_step: Duration) -> Duration {
    let steps = scenario.steps.len().max(1) as u32;
    per_step
        .checked_mul(steps.saturating_add(2))
        .unwrap_or(Duration::from_secs(600))
        .saturating_add(Duration::from_secs(60))
        .min(Duration::from_secs(1800))
}

/// One side's recorded outcome: normalized step results plus normalized
/// assertion rows, keyed for the comparator.
#[derive(Debug, Default)]
struct SideOutcome {
    steps: Vec<StepResult>,
    tables: BTreeMap<(String, String), Vec<String>>,
}

/// Execute every step sequentially against one side: render captures,
/// send with the jar's cookies, record cookies and captures, normalize
/// the body. A missing capture path substitutes empty and continues —
/// the structural diff at the originating step still drives the verdict,
/// so a changed shape reports `DiffFound`, never a crash.
async fn execute_side(
    side: Side,
    scenario: &Scenario,
    provisioned: &ProvisionedSide,
    sender: &dyn StepSender,
    timeout: Duration,
) -> Result<SideOutcome, RunError> {
    let json_paths: BTreeMap<String, JsonPath> = scenario
        .normalize
        .json_fields
        .iter()
        .map(|raw| JsonPath::parse(raw).map(|path| (raw.clone(), path)))
        .collect::<Result<BTreeMap<_, _>, _>>()
        .map_err(|e| {
            RunError::Side(SideError::new(
                Some(side),
                "normalize",
                format!("volatile path refused ({e})"),
            ))
        })?;
    let capture_paths: BTreeMap<String, BTreeMap<String, JsonPath>> = scenario
        .steps
        .iter()
        .map(|step| {
            step.capture
                .iter()
                .map(|(name, raw)| JsonPath::parse(raw).map(|path| (name.clone(), path)))
                .collect::<Result<BTreeMap<_, _>, _>>()
                .map(|paths| (step.name.clone(), paths))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()
        .map_err(|e| {
            RunError::Side(SideError::new(
                Some(side),
                "capture",
                format!("capture path refused ({e})"),
            ))
        })?;
    let mut jar = CookieJar::new();
    let mut captures: BTreeMap<String, String> = BTreeMap::new();
    let mut steps = Vec::with_capacity(scenario.steps.len());
    for step in &scenario.steps {
        let rendered = render_step(step, &captures).map_err(|e| {
            RunError::Side(SideError::new(
                Some(side),
                step.name.clone(),
                format!("template refused ({e})"),
            ))
        })?;
        let sent = sender
            .send(
                &provisioned.base_url,
                &rendered,
                jar.header_value(),
                timeout,
            )
            .await
            .map_err(|e| into_side(side, &step.name, e, "request failed"))?;
        jar.store(&sent.set_cookies);
        if let Some(paths) = capture_paths.get(&step.name) {
            for (name, path) in paths {
                let value = path
                    .select(&sent.body)
                    .first()
                    .map(|value| capture_string(value))
                    .unwrap_or_default();
                captures.insert(name.clone(), value);
            }
        }
        let mut normalized = sent.body.clone();
        let ordered: Vec<JsonPath> = scenario
            .normalize
            .json_fields
            .iter()
            .filter_map(|raw| json_paths.get(raw).cloned())
            .collect();
        mask_json_paths(&mut normalized, &ordered);
        mask_captured_values(&mut normalized, &captures);
        steps.push(StepResult {
            name: step.name.clone(),
            status: sent.status,
            body: normalized,
        });
    }
    let mut tables = BTreeMap::new();
    for assertion in &scenario.assertions {
        let rows = provisioned.read.query(&assertion.sql).await.map_err(|e| {
            into_side(
                side,
                &assertion.name,
                e,
                &format!("assertion {:?} failed", assertion.name),
            )
        })?;
        let ignored: BTreeSet<String> = scenario
            .normalize
            .sql_columns
            .get(&assertion.name)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let normalized = normalize_table(rows, &ignored, &captures);
        tables.insert(
            (assertion.binding.clone(), assertion.name.clone()),
            normalized,
        );
    }
    Ok(SideOutcome { steps, tables })
}

/// A captured value as template text: strings pass through, scalars
/// render canonically, structures ride as compact JSON — all capped so a
/// runaway response cannot smuggle megabytes into later requests.
fn capture_string(value: &serde_json::Value) -> String {
    let text = match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    if text.len() > MAX_CAPTURE_BYTES {
        text[..MAX_CAPTURE_BYTES].to_string()
    } else {
        text
    }
}

/// One assertion's normalized rows on both sides, paired for the
/// comparator. A binding asserted on one side only is itself a diff, not
/// a skip: the missing side compares as empty.
struct ComparedTable {
    binding: String,
    name: String,
    base: Vec<String>,
    head: Vec<String>,
}

impl ComparedTable {
    fn as_input(&self) -> TableInput<'_> {
        TableInput {
            binding: &self.binding,
            name: &self.name,
            base: self.base.clone(),
            head: self.head.clone(),
        }
    }
}

fn assertion_tables(
    _scenario: &Scenario,
    base: &SideOutcome,
    head: &SideOutcome,
) -> Result<Vec<ComparedTable>, String> {
    let mut keys = BTreeSet::new();
    keys.extend(base.tables.keys().cloned());
    keys.extend(head.tables.keys().cloned());
    if keys.len() > super::scenario::MAX_ASSERTIONS {
        return Err("too many assertion tables".to_string());
    }
    Ok(keys
        .into_iter()
        .map(|(binding, name)| ComparedTable {
            binding: binding.clone(),
            name: name.clone(),
            base: base
                .tables
                .get(&(binding.clone(), name.clone()))
                .cloned()
                .unwrap_or_default(),
            head: head
                .tables
                .get(&(binding, name))
                .cloned()
                .unwrap_or_default(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSide {
        responses: BTreeMap<String, (u16, Vec<String>, serde_json::Value)>,
        calls: std::sync::Mutex<Vec<String>>,
        cookies_seen: std::sync::Mutex<Vec<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl StepSender for FakeSide {
        async fn send(
            &self,
            _origin: &str,
            rendered: &super::super::materialize::RenderedStep,
            cookie: Option<String>,
            _timeout: Duration,
        ) -> Result<SentStep, RunError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(rendered.path.clone());
            self.cookies_seen.lock().expect("cookies lock").push(cookie);
            let (status, set_cookies, body) = self
                .responses
                .get(&rendered.path)
                .cloned()
                .unwrap_or((404, Vec::new(), serde_json::json!({"error": "not found"})));
            Ok(SentStep {
                status,
                set_cookies,
                body,
            })
        }
    }

    struct MemoryD1 {
        pool: sqlx::SqlitePool,
        fail_on: Option<String>,
    }

    #[async_trait::async_trait]
    impl D1Read for MemoryD1 {
        async fn query(
            &self,
            sql: &str,
        ) -> Result<Vec<BTreeMap<String, serde_json::Value>>, RunError> {
            if !is_readonly_query(sql) {
                return Err(RunError::Side(SideError::new(
                    None,
                    "assert",
                    "not read-only",
                )));
            }
            if self
                .fail_on
                .as_deref()
                .is_some_and(|needle| sql.contains(needle))
            {
                return Err(RunError::Side(SideError::new(
                    None,
                    "assert",
                    "injected failure",
                )));
            }
            let sqlite = SqliteD1 {
                pool: self.pool.clone(),
                read_only: true,
            };
            sqlite.query(sql).await
        }
    }

    #[async_trait::async_trait]
    impl D1Write for MemoryD1 {
        async fn exec_batch(&self, statements: &[String]) -> Result<(), RunError> {
            let sqlite = SqliteD1 {
                pool: self.pool.clone(),
                read_only: false,
            };
            sqlite.exec_batch(statements).await
        }
    }

    fn provisioned_side(pool: sqlx::SqlitePool) -> ProvisionedSide {
        ProvisionedSide {
            base_url: "http://side:1".to_string(),
            fence: FenceReceipt {
                kind: super::super::egress::FenceKind::Netns,
                detail: "test".to_string(),
            },
            read: Arc::new(MemoryD1 {
                pool: pool.clone(),
                fail_on: None,
            }),
            write: Arc::new(MemoryD1 {
                pool,
                fail_on: None,
            }),
            artifact_id: "artifact-test".to_string(),
            migrations: Vec::new(),
        }
    }

    fn scenario_v1() -> Scenario {
        Scenario::parse_yaml(
            "version: 1\ntimeout_seconds: 30\nfixture:\n  d1:\n    DB: fixtures/seed-v1.sql\nenv:\n  APP_MODE: replay\negress: block\nsteps:\n  - name: create-order\n    request:\n      method: POST\n      path: /api/orders\n      headers: {content-type: application/json}\n      body: {sku: pro-seat, qty: 2}\n    capture:\n      order_id: \"$.id\"\n    expect_status: [200, 201]\nassertions:\n  d1:\n    - binding: DB\n      name: orders-state\n      sql: \"SELECT sku, qty, status FROM orders ORDER BY sku, qty, status\"\n",
        )
        .expect("gate scenario parses")
    }

    #[test]
    fn pinned_shas_only() {
        assert!(is_pinned_sha(&"a".repeat(40)));
        assert!(is_pinned_sha(&"B".repeat(64)));
        for bad in [
            "main",
            "HEAD",
            "abc",
            &"a".repeat(39),
            "zz".repeat(20).as_str(),
            "a b".repeat(20).as_str(),
        ] {
            assert!(!is_pinned_sha(bad), "{bad:?} is not a pinned SHA");
        }
    }

    #[test]
    fn readonly_gate_keeps_writes_out() {
        for good in [
            "SELECT 1",
            "  -- lead comment\nSELECT sku FROM orders",
            "/* block */ WITH x AS (SELECT 1) SELECT * FROM x",
            "(SELECT 1)",
            "VALUES (1, 2)",
            "EXPLAIN SELECT 1",
        ] {
            assert!(is_readonly_query(good), "{good:?} must read");
        }
        for bad in [
            "INSERT INTO orders VALUES (1)",
            "UPDATE orders SET qty = 1",
            "DELETE FROM orders",
            "DROP TABLE orders",
            "PRAGMA journal_mode = WAL",
            "SELECT 1; DELETE FROM orders",
            "",
        ] {
            assert!(!is_readonly_query(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn fingerprints_pin_everything() {
        let first = run_fingerprint_hex(
            &MaterializedInputs {
                scenario_digest: "s".to_string(),
                fixture_digests: BTreeMap::from([("DB".to_string(), "f".to_string())]),
                fixture_bytes: BTreeMap::new(),
                input_fingerprint: "m".to_string(),
            },
            &"a".repeat(40),
            &"b".repeat(40),
            "0.3.0",
            "cello-0.3.3",
        );
        let swapped = run_fingerprint_hex(
            &MaterializedInputs {
                scenario_digest: "s".to_string(),
                fixture_digests: BTreeMap::from([("DB".to_string(), "f".to_string())]),
                fixture_bytes: BTreeMap::new(),
                input_fingerprint: "m".to_string(),
            },
            &"b".repeat(40),
            &"a".repeat(40),
            "0.3.0",
            "cello-0.3.3",
        );
        assert_ne!(first, swapped, "base/head order is pinned, not cosmetic");
    }

    #[test]
    fn capture_renders_scalars_and_caps_structures() {
        assert_eq!(capture_string(&serde_json::json!("abc")), "abc");
        assert_eq!(capture_string(&serde_json::json!(7)), "7");
        assert_eq!(capture_string(&serde_json::Value::Null), "");
        assert!(capture_string(&serde_json::json!({"a": [1, 2]})).contains("\"a\""));
    }

    #[tokio::test]
    async fn sqlite_transport_round_trips_typed_rows() {
        let dir = tempfile_path("replay-sqlite");
        let write = SqliteD1::open_write(&dir).await.expect("write handle");
        write
            .exec_batch(&[
                "CREATE TABLE orders (sku TEXT, qty INTEGER, status TEXT)".to_string(),
                "INSERT INTO orders VALUES ('pro-seat', 2, 'open')".to_string(),
            ])
            .await
            .expect("seed applies");
        let read = SqliteD1::open_read_only(&dir).await.expect("read handle");
        let rows = read
            .query("SELECT sku, qty, status FROM orders")
            .await
            .expect("reads");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("qty"),
            Some(&serde_json::json!(2)),
            "integers stay numbers for capture masking"
        );
        let refused = read
            .query("DELETE FROM orders")
            .await
            .expect_err("writes refused");
        assert!(matches!(refused, RunError::Side(_)), "got {refused:?}");
        write.pool.close().await;
        read.pool.close().await;
        let _ = std::fs::remove_file(&dir);
    }

    #[tokio::test]
    async fn read_only_handle_rejects_seeds() {
        let dir = tempfile_path("replay-ro");
        let write = SqliteD1::open_write(&dir).await.expect("write handle");
        write
            .exec_batch(&["CREATE TABLE t (a TEXT)".to_string()])
            .await
            .expect("ddl");
        let read = SqliteD1::open_read_only(&dir).await.expect("read handle");
        let err = read
            .exec_batch(&["INSERT INTO t VALUES ('x')".to_string()])
            .await
            .expect_err("ro write");
        assert!(matches!(err, RunError::Side(_)), "got {err:?}");
        write.pool.close().await;
        read.pool.close().await;
        let _ = std::fs::remove_file(&dir);
    }

    /// The gate-3 shape at orchestration level: HTTP matches on both sides
    /// while `head` corrupts a D1 row during its upgrade. Steps compare
    /// equal, the assertion table diffs, and the verdict is `DiffFound` —
    /// never `Matched`, and no live target is involved (both sides are
    /// disposable pools behind fake senders).
    #[tokio::test]
    async fn http_match_plus_d1_corruption_is_diff_found() {
        let scenario = Scenario::parse_yaml(
            "version: 1\ntimeout_seconds: 30\nsteps:\n  - name: create-order\n    request:\n      method: POST\n      path: /api/orders\n      headers: {content-type: application/json}\n      body: {sku: pro-seat, qty: 2}\n    capture:\n      order_id: \"$.id\"\n    expect_status: [200]\n  - name: fetch-order\n    request:\n      method: GET\n      path: /api/orders/{{order_id}}\n    expect_status: [200]\nassertions:\n  d1:\n    - binding: DB\n      name: orders-state\n      sql: \"SELECT sku, qty, status FROM orders\"\n",
        )
        .expect("gate scenario parses");
        let sender = FakeSide {
            responses: BTreeMap::from([
                (
                    "/api/orders".to_string(),
                    (
                        200,
                        vec!["sid=abc; Path=/".to_string()],
                        serde_json::json!({"id": "ord_9"}),
                    ),
                ),
                (
                    "/api/orders/ord_9".to_string(),
                    (
                        200,
                        Vec::new(),
                        serde_json::json!({"id": "ord_9", "sku": "pro-seat"}),
                    ),
                ),
            ]),
            calls: std::sync::Mutex::new(Vec::new()),
            cookies_seen: std::sync::Mutex::new(Vec::new()),
        };
        let seed = ["CREATE TABLE orders (sku TEXT, qty INTEGER, status TEXT)".to_string()];
        let base_pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("base pool");
        let head_pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("head pool");
        for pool in [&base_pool, &head_pool] {
            let write = SqliteD1 {
                pool: pool.clone(),
                read_only: false,
            };
            write.exec_batch(&seed).await.expect("fixture table");
        }
        // Same fixture seed on both sides; then head's upgrade corrupts a row.
        for (pool, status) in [(&base_pool, "open"), (&head_pool, "open")] {
            let write = SqliteD1 {
                pool: pool.clone(),
                read_only: false,
            };
            write
                .exec_batch(&[format!(
                    "INSERT INTO orders VALUES ('pro-seat', 2, '{status}')"
                )])
                .await
                .expect("seed row");
        }
        let head_write = SqliteD1 {
            pool: head_pool.clone(),
            read_only: false,
        };
        head_write
            .exec_batch(&[
                "UPDATE orders SET status = 'duplicated', qty = 99 WHERE sku = 'pro-seat'"
                    .to_string(),
            ])
            .await
            .expect("head upgrade corrupts the row");
        let timeout = Duration::from_secs(30);
        let base_side = provisioned_side(base_pool.clone());
        let head_side = provisioned_side(head_pool.clone());
        let base = execute_side(Side::Base, &scenario, &base_side, &sender, timeout)
            .await
            .expect("base side executes");
        let head = execute_side(Side::Head, &scenario, &head_side, &sender, timeout)
            .await
            .expect("head side executes");
        // Captures substituted into the later step on both sides.
        assert_eq!(
            sender.calls.lock().expect("calls lock").as_slice(),
            &[
                "/api/orders".to_string(),
                "/api/orders/ord_9".to_string(),
                "/api/orders".to_string(),
                "/api/orders/ord_9".to_string()
            ],
            "both sides render {{order_id}} into the second step"
        );
        // The jar carried the cookie to the second step; the loader never saw it.
        assert_eq!(
            sender.cookies_seen.lock().expect("cookies lock").as_slice(),
            &[
                None,
                Some("sid=abc".to_string()),
                None,
                Some("sid=abc".to_string())
            ],
            "jar cookie flows to later steps on both sides"
        );
        let tables = assertion_tables(&scenario, &base, &head).expect("tables pair");
        let inputs: Vec<TableInput<'_>> = tables.iter().map(ComparedTable::as_input).collect();
        let report = compare_report(&base.steps, &head.steps, &inputs);
        assert!(
            report.step_diffs.is_empty(),
            "HTTP matches: {:?}",
            report.step_diffs
        );
        assert!(!report.matched, "the corrupted D1 row must be caught");
        assert_eq!(
            report.table_diffs.len(),
            1,
            "one assertion table diffs: {:?}",
            report.table_diffs
        );
        assert_eq!(report.table_diffs[0].binding, "DB");
        assert_eq!(report.table_diffs[0].name, "orders-state");
        base_pool.close().await;
        head_pool.close().await;
    }

    fn tempfile_path(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!("noite-{}-{}.sqlite", tag, std::process::id()));
        let _ = std::fs::remove_file(&dir);
        dir
    }

    #[test]
    fn step_deadline_bounds_hung_fleets() {
        let scenario = scenario_v1();
        let deadline = step_deadline(&scenario, Duration::from_secs(30));
        assert!(
            deadline <= Duration::from_secs(1800),
            "capped: {deadline:?}"
        );
        assert!(
            deadline >= Duration::from_secs(60),
            "covers seed+assert: {deadline:?}"
        );
    }

    #[test]
    fn jar_flows_but_never_reaches_the_loader() {
        // The scenario cannot set Cookie itself; the jar is the only source.
        let scenario = scenario_v1();
        assert!(
            scenario.steps.iter().all(|step| !step
                .request
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("cookie"))),
            "fixture scenario sets no Cookie header"
        );
        let mut jar = CookieJar::new();
        jar.store(&["sid=abc; Path=/".to_string()]);
        assert_eq!(jar.header_value().as_deref(), Some("sid=abc"));
    }
}
