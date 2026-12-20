//! Strict typed Replay scenario v1 (stack spec §7.1).
//!
//! Accepts the YAML document from `noite.replay.yaml` and the inline JSON
//! twin from MCP/API through one typed model (`deny_unknown_fields`,
//! version gate, bounded everything). Validation rules encode the contract:
//! - [`Egress`] is `block` only (v2.0 has no stub proxy; anything else is a
//!   parse error, not a fallback).
//! - Fixture inputs are safe relative paths (no absolute, no `..`, no
//!   drive/`scheme:` shapes, no backslash, no control characters).
//! - Request paths are local (`/…`, no scheme/host override, no
//!   scheme-relative `//`, no literal `.`/`..` segments). The executor owns
//!   percent-decoding/normalization quirks on top; the loader refuses the
//!   unambiguous shapes.
//! - `Cookie`, `Host` and `Content-Length` request headers are refused: the
//!   executor owns the cookie jar ([`super::materialize::CookieJar`]),
//!   routing owns the host, the HTTP client owns framing.
//! - `capture` expressions must be in the strict [`JsonPath`] subset so any
//!   executor can evaluate them; `{{name}}` references in a step must be
//!   defined by a strictly earlier step.
//! - Env vars are non-secret synthetic values only: secret-like names and
//!   runner-reserved prefixes are refused at parse.
//! - Assertion SQL gets a single-statement *shape* check only. Read-only
//!   authorization is delegated to the real storage connection (see
//!   [`requires_readonly_enforcement`]); a keyword prefilter is not an
//!   authorization oracle and none is offered.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::materialize::{is_capture_name, template_refs};
use super::normalize::JsonPath;

/// Current (and only) scenario version. Any other `version` is refused.
pub const SCENARIO_VERSION: u32 = 1;
/// Timeout used when the document omits `timeout_seconds`.
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 120;
/// Largest scenario document accepted (YAML or JSON), in bytes.
pub const MAX_SCENARIO_BYTES: usize = 64 * 1024;
/// Timeout bounds, in seconds.
pub const MIN_TIMEOUT_SECONDS: u32 = 1;
/// Timeout bounds, in seconds.
pub const MAX_TIMEOUT_SECONDS: u32 = 600;
/// Hard cap on steps per scenario.
pub const MAX_STEPS: usize = 32;
/// Hard cap on D1 assertions per scenario.
pub const MAX_ASSERTIONS: usize = 32;
/// Hard cap on fixture bindings (`d1` map entries).
pub const MAX_FIXTURE_BINDINGS: usize = 8;
/// Hard cap on declared fixture file paths, in bytes.
pub const MAX_REL_PATH_LEN: usize = 512;
/// Hard cap on request paths, in bytes.
pub const MAX_LOCAL_PATH_LEN: usize = 2048;
/// Hard cap on step names, in chars.
pub const MAX_STEP_NAME_LEN: usize = 128;
/// Hard cap on request headers per step.
pub const MAX_HEADERS: usize = 24;
/// Hard cap on header names / values, in bytes.
pub const MAX_HEADER_NAME_LEN: usize = 128;
/// Hard cap on header names / values, in bytes.
pub const MAX_HEADER_VAL_LEN: usize = 4096;
/// Hard cap on a serialized step body, in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Hard cap on captures per step.
pub const MAX_CAPTURES_PER_STEP: usize = 16;
/// Hard cap on `json_fields` entries.
pub const MAX_JSON_PATHS: usize = 64;
/// Hard cap on tables in `sql_columns`.
pub const MAX_NORMALIZE_TABLES: usize = 64;
/// Hard cap on columns per table in `sql_columns`.
pub const MAX_NORMALIZE_COLUMNS: usize = 128;
/// Hard cap on env vars.
pub const MAX_ENV_VARS: usize = 32;
/// Hard cap on env var names, in bytes.
pub const MAX_ENV_KEY_LEN: usize = 128;
/// Hard cap on env var values, in bytes.
pub const MAX_ENV_VAL_LEN: usize = 4096;
/// Hard cap on one assertion's SQL, in bytes.
pub const MAX_SQL_LEN: usize = 8192;
/// Hard cap on assertion names, in chars.
pub const MAX_ASSERTION_NAME_LEN: usize = 128;
/// Hard cap on binding identifiers, in bytes.
pub const MAX_BINDING_LEN: usize = 64;
/// Hard cap on SQL column names in `sql_columns`, in bytes.
pub const MAX_COLUMN_LEN: usize = 128;
/// Hard cap on declared outbound stubs (v2.1 display; the stub proxy lands
/// with execution and reads these verbatim).
pub const MAX_STUBS: usize = 16;
/// Hard cap on a stub match URL, in bytes.
pub const MAX_STUB_URL_LEN: usize = 2048;
/// Hard cap on a stub name, in chars.
pub const MAX_STUB_NAME_LEN: usize = 128;

/// v2.0 egress mode. `block` is the default and the only accepted value:
/// Replay fleets run with all non-loopback outbound traffic blocked. v2.1
/// outbound stubs arrive as an explicit `stubs:` schema, never by
/// softening this field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Egress {
    Block,
}

fn default_egress() -> Egress {
    Egress::Block
}

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_SECONDS
}

/// One parsed and validated Replay scenario. Construct only via
/// [`Scenario::parse_json`] / [`Scenario::parse_yaml`]; the fields are
/// public so the executor can read them without accessors.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub version: u32,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u32,
    #[serde(default)]
    pub fixture: Fixture,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_egress")]
    pub egress: Egress,
    /// Declared outbound mocks (v2.1 display): method + absolute match URL
    /// per external call the runner-local stub proxy answers deterministically.
    /// Parsed and displayed only — the executor ignores these until the stub
    /// proxy lands, and unmatched outbound traffic stays hard-blocked.
    #[serde(default)]
    pub stubs: Vec<StubRule>,
    #[serde(default)]
    pub normalize: Normalize,
    pub steps: Vec<Step>,
    #[serde(default, deserialize_with = "assertions_from_seq_or_d1_map")]
    pub assertions: Vec<Assertion>,
}

/// D1 seed fixtures, applied *before* the revision's migrations (upgrade
/// paths are exercised, not just final schemas).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    /// D1 binding name → safe relative seed-SQL file.
    #[serde(default)]
    pub d1: BTreeMap<String, String>,
}

/// Declared volatility: JSON fields and per-table SQL columns the
/// comparator ignores (request IDs, timestamps, synthetic counters).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Normalize {
    #[serde(default)]
    pub json_fields: Vec<String>,
    #[serde(default)]
    pub sql_columns: BTreeMap<String, Vec<String>>,
}

/// One declared outbound mock (v2.1 display): an external call the stub
/// proxy answers deterministically instead of blocking. `method` uses the
/// same vocabulary as step requests; `url` is an absolute `http(s)` match
/// URL (prefix match on the request URL, no userinfo, no credentials).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StubRule {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub name: Option<String>,
}

/// One sequenced HTTP step. Cookies flow automatically through the
/// executor's jar; `capture` values become `{{name}}` for later steps.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub request: Request,
    #[serde(default)]
    pub capture: BTreeMap<String, String>,
    pub expect_status: Vec<u16>,
}

/// One local HTTP request. `path` is always origin-local; there is no host,
/// scheme, or absolute-URL form.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

/// Accept the two v1 assertion spellings and normalize both to the flat
/// list the comparator uses: a bare sequence (`assertions: [...]`, the
/// inline JSON twin's shape) or the grouped file shape from §7.1
/// (`assertions: {d1: [...]}`). `d1` is the only store with assertions in
/// v1; any other group key is refused. Each item keeps its own `binding`
/// in both spellings — the group key never rewrites bindings.
fn assertions_from_seq_or_d1_map<'de, D>(deserializer: D) -> Result<Vec<Assertion>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct SeqOrD1Map;

    impl<'de> Visitor<'de> for SeqOrD1Map {
        type Value = Vec<Assertion>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sequence of assertions or a {d1: [...]} map")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Assertion>, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element()? {
                out.push(item);
            }
            Ok(out)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<Assertion>, A::Error> {
            let mut out = Vec::new();
            while let Some(group) = map.next_key::<String>()? {
                if group != "d1" {
                    return Err(serde::de::Error::unknown_variant(&group, &["d1"]));
                }
                let mut items: Vec<Assertion> = map.next_value()?;
                out.append(&mut items);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(SeqOrD1Map)
}

/// One read-only D1 assertion, run against each side's disposable database.
/// The SQL text is shape-checked only; enforcement is the read-only storage
/// connection (see [`requires_readonly_enforcement`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub binding: String,
    pub name: String,
    pub sql: String,
}

/// Why a scenario document was refused. Every variant is a fail-closed
/// loader error: the executor never sees the scenario when these fire.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScenarioError {
    #[error("scenario document is {bytes} bytes, max is {MAX_SCENARIO_BYTES}")]
    TooLarge { bytes: usize },
    #[error("scenario syntax error: {0}")]
    Syntax(String),
    #[error("unsupported scenario version {got}, only version {SCENARIO_VERSION} is accepted")]
    UnsupportedVersion { got: u32 },
    #[error("bad timeout_seconds {got}, must be {MIN_TIMEOUT_SECONDS}..={MAX_TIMEOUT_SECONDS}")]
    BadTimeout { got: u32 },
    #[error("scenario declares no steps")]
    NoSteps,
    #[error("scenario declares {got} steps, max is {MAX_STEPS}")]
    TooManySteps { got: usize },
    #[error("step {index}: bad name: {reason}")]
    BadStepName { index: usize, reason: String },
    #[error("duplicate step name {name:?}")]
    DuplicateStepName { name: String },
    #[error("step {step:?}: bad method {got:?}, expected one of GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS")]
    BadMethod { step: String, got: String },
    #[error("step {step:?}: bad path: {reason}")]
    BadPath { step: String, reason: String },
    #[error(
        "step {step:?}: header {name:?} is executor-owned and must not be set by the scenario"
    )]
    ForbiddenHeader { step: String, name: String },
    #[error("step {step:?}: declares {got} headers, max is {MAX_HEADERS}")]
    TooManyHeaders { step: String, got: usize },
    #[error("step {step:?}: header {name:?} is too large")]
    HeaderTooLarge { step: String, name: String },
    #[error("step {step:?}: bad header name {name:?}, expected an RFC 9110 token")]
    BadHeaderName { step: String, name: String },
    #[error("step {step:?}: body is {bytes} bytes, max is {MAX_BODY_BYTES}")]
    BodyTooLarge { step: String, bytes: usize },
    #[error("step {step:?}: bad expect_status: {reason}")]
    BadExpectStatus { step: String, reason: String },
    #[error("step {step:?}: declares {got} captures, max is {MAX_CAPTURES_PER_STEP}")]
    TooManyCaptures { step: String, got: usize },
    #[error("step {step:?}: bad capture name {name:?}, expected [A-Za-z_][A-Za-z0-9_]*")]
    BadCaptureName { step: String, name: String },
    #[error("step {step:?}: bad capture expression for {name:?}: {reason}")]
    BadCaptureExpr {
        step: String,
        name: String,
        reason: String,
    },
    #[error("duplicate capture name {name:?} (also defined by an earlier step)")]
    DuplicateCapture { name: String },
    #[error("step {step:?}: interpolates undefined capture {name:?}; captures must be defined by a strictly earlier step")]
    UndefinedCapture { step: String, name: String },
    #[error("step {step:?}: bad interpolation: {reason}")]
    BadInterpolation { step: String, reason: String },
    #[error("scenario declares {got} fixture bindings, max is {MAX_FIXTURE_BINDINGS}")]
    TooManyFixtures { got: usize },
    #[error("bad fixture binding {binding:?}: {reason}")]
    BadFixtureBinding { binding: String, reason: String },
    #[error("bad fixture path for binding {binding:?} ({path:?}): {reason}")]
    BadFixturePath {
        binding: String,
        path: String,
        reason: String,
    },
    #[error("scenario declares {got} env vars, max is {MAX_ENV_VARS}")]
    TooManyEnvVars { got: usize },
    #[error("bad env var {key:?}: {reason}")]
    BadEnvVar { key: String, reason: String },
    #[error("env var {key:?} value is {bytes} bytes, max is {MAX_ENV_VAL_LEN}")]
    EnvValueTooLarge { key: String, bytes: usize },
    #[error("bad normalize.json_fields entry {path:?}: {reason}")]
    BadNormalizePath { path: String, reason: String },
    #[error("scenario declares {got} json_fields, max is {MAX_JSON_PATHS}")]
    TooManyNormalizePaths { got: usize },
    #[error("bad normalize.sql_columns entry for table {table:?}, column {column:?}: {reason}")]
    BadNormalizeColumn {
        table: String,
        column: String,
        reason: String,
    },
    #[error("scenario declares {got} stubs, max is {MAX_STUBS}")]
    TooManyStubs { got: usize },
    #[error("stub {index}: bad stub: {reason}")]
    BadStub { index: usize, reason: String },
    #[error("scenario declares {got} assertions, max is {MAX_ASSERTIONS}")]
    TooManyAssertions { got: usize },
    #[error("assertion {index}: bad binding {binding:?}: {reason}")]
    BadAssertionBinding {
        index: usize,
        binding: String,
        reason: String,
    },
    #[error("assertion {index}: bad name: {reason}")]
    BadAssertionName { index: usize, reason: String },
    #[error("duplicate assertion name {name:?}")]
    DuplicateAssertionName { name: String },
    #[error("assertion {name:?}: bad SQL: {reason}")]
    BadAssertionSql { name: String, reason: String },
}

impl Scenario {
    /// Parse the inline JSON twin (MCP/API).
    #[cfg(test)]
    pub fn parse_json(text: &str) -> Result<Self, ScenarioError> {
        if text.len() > MAX_SCENARIO_BYTES {
            return Err(ScenarioError::TooLarge { bytes: text.len() });
        }
        let mut doc: Self =
            serde_json::from_str(text).map_err(|e| ScenarioError::Syntax(e.to_string()))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Parse a `noite.replay.yaml` document. YAML is a strict superset
    /// input: the same typed model, unknown fields refused.
    pub fn parse_yaml(text: &str) -> Result<Self, ScenarioError> {
        if text.len() > MAX_SCENARIO_BYTES {
            return Err(ScenarioError::TooLarge { bytes: text.len() });
        }
        let mut doc: Self =
            serde_yaml_ng::from_str(text).map_err(|e| ScenarioError::Syntax(e.to_string()))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Canonical bytes for [`super::scenario_digest_hex`]: one JSON object
    /// with sorted keys and compact separators, so key order, whitespace
    /// and YAML-vs-JSON spelling never change the digest.
    pub fn canonical_json(&self) -> Vec<u8> {
        let steps: Vec<serde_json::Value> = self
            .steps
            .iter()
            .map(|s| {
                serde_json::json!({
                    "body": s.request.body.clone().unwrap_or(serde_json::Value::Null),
                    "capture": s.capture,
                    "expect_status": s.expect_status,
                    "headers": s.request.headers,
                    "method": s.request.method,
                    "name": s.name,
                    "path": s.request.path,
                })
            })
            .collect();
        let assertions: Vec<serde_json::Value> = self
            .assertions
            .iter()
            .map(|a| {
                serde_json::json!({
                    "binding": a.binding,
                    "name": a.name,
                    "sql": a.sql,
                })
            })
            .collect();
        let mut value = serde_json::json!({
            "assertions": assertions,
            "egress": "block",
            "env": self.env,
            "fixture": serde_json::json!({ "d1": self.fixture.d1 }),
            "normalize": serde_json::json!({
                "json_fields": self.normalize.json_fields,
                "sql_columns": self.normalize.sql_columns,
            }),
            "steps": steps,
            "timeout_seconds": self.timeout_seconds,
            "version": self.version,
        });
        // Stubs shape execution once the proxy lands, so they join the digest
        // — but only when declared. Omitting the empty list keeps every
        // pre-stub scenario digest (and its stored pins) byte-stable.
        if !self.stubs.is_empty() {
            value.as_object_mut().expect("canonical object").insert(
                "stubs".to_string(),
                serde_json::Value::Array(
                    self.stubs
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "method": s.method,
                                "url": s.url,
                                "name": s.name,
                            })
                        })
                        .collect(),
                ),
            );
        }
        serde_json::to_vec(&value).expect("scenario canonical JSON serializes")
    }

    fn validate(&mut self) -> Result<(), ScenarioError> {
        if self.version != SCENARIO_VERSION {
            return Err(ScenarioError::UnsupportedVersion { got: self.version });
        }
        if self.timeout_seconds < MIN_TIMEOUT_SECONDS || self.timeout_seconds > MAX_TIMEOUT_SECONDS
        {
            return Err(ScenarioError::BadTimeout {
                got: self.timeout_seconds,
            });
        }
        self.validate_fixture()?;
        self.validate_env()?;
        self.validate_stubs()?;
        self.validate_normalize()?;
        self.validate_steps()?;
        self.validate_assertions()?;
        Ok(())
    }

    fn validate_fixture(&self) -> Result<(), ScenarioError> {
        if self.fixture.d1.len() > MAX_FIXTURE_BINDINGS {
            return Err(ScenarioError::TooManyFixtures {
                got: self.fixture.d1.len(),
            });
        }
        for (binding, path) in &self.fixture.d1 {
            check_ident(binding, MAX_BINDING_LEN).map_err(|reason| {
                ScenarioError::BadFixtureBinding {
                    binding: binding.clone(),
                    reason: reason.to_string(),
                }
            })?;
            check_rel_path(path).map_err(|reason| ScenarioError::BadFixturePath {
                binding: binding.clone(),
                path: path.clone(),
                reason: reason.to_string(),
            })?;
        }
        Ok(())
    }

    fn validate_env(&self) -> Result<(), ScenarioError> {
        if self.env.len() > MAX_ENV_VARS {
            return Err(ScenarioError::TooManyEnvVars {
                got: self.env.len(),
            });
        }
        for (key, value) in &self.env {
            check_ident(key, MAX_ENV_KEY_LEN).map_err(|reason| ScenarioError::BadEnvVar {
                key: key.clone(),
                reason: reason.to_string(),
            })?;
            if is_secret_like_env(key) {
                return Err(ScenarioError::BadEnvVar {
                    key: key.clone(),
                    reason: "secret-like names are forbidden; replay env is non-secret synthetic vars only".to_string(),
                });
            }
            if value.len() > MAX_ENV_VAL_LEN {
                return Err(ScenarioError::EnvValueTooLarge {
                    key: key.clone(),
                    bytes: value.len(),
                });
            }
            if value.bytes().any(|b| b == 0) {
                return Err(ScenarioError::BadEnvVar {
                    key: key.clone(),
                    reason: "value contains NUL".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Declared outbound mocks (v2.1 display): bounded count, request-method
    /// vocabulary, absolute `http(s)` match URLs. Parsed and displayed only —
    /// the executor ignores these until the stub proxy lands.
    fn validate_stubs(&mut self) -> Result<(), ScenarioError> {
        const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
        if self.stubs.len() > MAX_STUBS {
            return Err(ScenarioError::TooManyStubs {
                got: self.stubs.len(),
            });
        }
        for (index, stub) in self.stubs.iter_mut().enumerate() {
            let upper = stub.method.to_ascii_uppercase();
            if !METHODS.contains(&upper.as_str()) {
                return Err(ScenarioError::BadStub {
                    index,
                    reason: format!(
                        "bad method {:?}, expected one of GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS",
                        stub.method
                    ),
                });
            }
            stub.method = upper;
            check_stub_url(&stub.url).map_err(|reason| ScenarioError::BadStub {
                index,
                reason: reason.to_string(),
            })?;
            if let Some(name) = stub.name.as_deref() {
                let trimmed = name.trim();
                if trimmed.is_empty() || name.chars().count() > MAX_STUB_NAME_LEN {
                    return Err(ScenarioError::BadStub {
                        index,
                        reason: format!("bad name: must be 1..={MAX_STUB_NAME_LEN} chars"),
                    });
                }
                if name.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err(ScenarioError::BadStub {
                        index,
                        reason: "bad name: must not contain control characters".to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_normalize(&self) -> Result<(), ScenarioError> {
        if self.normalize.json_fields.len() > MAX_JSON_PATHS {
            return Err(ScenarioError::TooManyNormalizePaths {
                got: self.normalize.json_fields.len(),
            });
        }
        for path in &self.normalize.json_fields {
            JsonPath::parse(path).map_err(|e| ScenarioError::BadNormalizePath {
                path: path.clone(),
                reason: e.to_string(),
            })?;
        }
        if self.normalize.sql_columns.len() > MAX_NORMALIZE_TABLES {
            return Err(ScenarioError::BadNormalizeColumn {
                table: String::new(),
                column: String::new(),
                reason: format!("too many tables, max is {MAX_NORMALIZE_TABLES}"),
            });
        }
        for (table, columns) in &self.normalize.sql_columns {
            check_ident(table, MAX_BINDING_LEN).map_err(|reason| {
                ScenarioError::BadNormalizeColumn {
                    table: table.clone(),
                    column: String::new(),
                    reason: reason.to_string(),
                }
            })?;
            if columns.len() > MAX_NORMALIZE_COLUMNS {
                return Err(ScenarioError::BadNormalizeColumn {
                    table: table.clone(),
                    column: String::new(),
                    reason: format!("too many columns, max is {MAX_NORMALIZE_COLUMNS}"),
                });
            }
            for column in columns {
                check_column(column).map_err(|reason| ScenarioError::BadNormalizeColumn {
                    table: table.clone(),
                    column: column.clone(),
                    reason: reason.to_string(),
                })?;
            }
        }
        Ok(())
    }

    fn validate_steps(&mut self) -> Result<(), ScenarioError> {
        if self.steps.is_empty() {
            return Err(ScenarioError::NoSteps);
        }
        if self.steps.len() > MAX_STEPS {
            return Err(ScenarioError::TooManySteps {
                got: self.steps.len(),
            });
        }
        let mut names = BTreeSet::new();
        for (index, step) in self.steps.iter().enumerate() {
            let trimmed = step.name.trim();
            if trimmed.is_empty() || step.name.chars().count() > MAX_STEP_NAME_LEN {
                return Err(ScenarioError::BadStepName {
                    index,
                    reason: format!("must be 1..={MAX_STEP_NAME_LEN} chars"),
                });
            }
            if step.name.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(ScenarioError::BadStepName {
                    index,
                    reason: "must not contain control characters".to_string(),
                });
            }
            if !names.insert(step.name.clone()) {
                return Err(ScenarioError::DuplicateStepName {
                    name: step.name.clone(),
                });
            }
        }
        for step in &mut self.steps {
            validate_request(step)?;
        }
        // Captures: names valid and unique scenario-wide, expressions in the
        // strict subset, references defined by a strictly earlier step.
        let mut defined: BTreeSet<String> = BTreeSet::new();
        for step in &self.steps {
            if step.capture.len() > MAX_CAPTURES_PER_STEP {
                return Err(ScenarioError::TooManyCaptures {
                    step: step.name.clone(),
                    got: step.capture.len(),
                });
            }
            for (name, expr) in &step.capture {
                if !is_capture_name(name) {
                    return Err(ScenarioError::BadCaptureName {
                        step: step.name.clone(),
                        name: name.clone(),
                    });
                }
                if !defined.insert(name.clone()) {
                    return Err(ScenarioError::DuplicateCapture { name: name.clone() });
                }
                JsonPath::parse(expr).map_err(|e| ScenarioError::BadCaptureExpr {
                    step: step.name.clone(),
                    name: name.clone(),
                    reason: e.to_string(),
                })?;
            }
        }
        let mut defined: BTreeSet<String> = BTreeSet::new();
        for step in &self.steps {
            let mut refs =
                template_refs(&step.request.path).map_err(|e| ScenarioError::BadInterpolation {
                    step: step.name.clone(),
                    reason: e.to_string(),
                })?;
            for (name, value) in &step.request.headers {
                refs.extend(
                    template_refs(name).map_err(|e| ScenarioError::BadInterpolation {
                        step: step.name.clone(),
                        reason: e.to_string(),
                    })?,
                );
                refs.extend(
                    template_refs(value).map_err(|e| ScenarioError::BadInterpolation {
                        step: step.name.clone(),
                        reason: e.to_string(),
                    })?,
                );
            }
            if let Some(body) = &step.request.body {
                collect_body_refs(body, &mut refs, &step.name)?;
            }
            for name in refs {
                if !defined.contains(&name) {
                    return Err(ScenarioError::UndefinedCapture {
                        step: step.name.clone(),
                        name,
                    });
                }
            }
            for name in step.capture.keys() {
                defined.insert(name.clone());
            }
        }
        Ok(())
    }

    fn validate_assertions(&self) -> Result<(), ScenarioError> {
        if self.assertions.len() > MAX_ASSERTIONS {
            return Err(ScenarioError::TooManyAssertions {
                got: self.assertions.len(),
            });
        }
        let mut names = BTreeSet::new();
        for (index, assertion) in self.assertions.iter().enumerate() {
            check_ident(&assertion.binding, MAX_BINDING_LEN).map_err(|reason| {
                ScenarioError::BadAssertionBinding {
                    index,
                    binding: assertion.binding.clone(),
                    reason: reason.to_string(),
                }
            })?;
            let trimmed = assertion.name.trim();
            if trimmed.is_empty() || assertion.name.chars().count() > MAX_ASSERTION_NAME_LEN {
                return Err(ScenarioError::BadAssertionName {
                    index,
                    reason: format!("must be 1..={MAX_ASSERTION_NAME_LEN} chars"),
                });
            }
            if !names.insert(assertion.name.clone()) {
                return Err(ScenarioError::DuplicateAssertionName {
                    name: assertion.name.clone(),
                });
            }
            if assertion.sql.len() > MAX_SQL_LEN {
                return Err(ScenarioError::BadAssertionSql {
                    name: assertion.name.clone(),
                    reason: format!("SQL is {} bytes, max is {MAX_SQL_LEN}", assertion.sql.len()),
                });
            }
            check_single_statement(&assertion.sql).map_err(|reason| {
                ScenarioError::BadAssertionSql {
                    name: assertion.name.clone(),
                    reason: reason.to_string(),
                }
            })?;
        }
        Ok(())
    }
}

/// Read-only authorization for assertion SQL is delegated to the real
/// storage connection: the executor MUST run every [`Assertion::sql`] on a
/// read-only D1 connection (or read-only transaction) and treat its refusal
/// as authoritative. This function exists so call sites cannot forget the
/// obligation: it always returns `true`.
///
/// A SQL keyword prefilter is NOT an authorization oracle (comments, quoted
/// literals, CTEs and dialect quirks all defeat string matching), so this
/// module offers no `is_read_only()` predicate on purpose. The only SQL
/// shape enforced here is [`check_single_statement`]: one statement per
/// assertion, which is a determinism/UX rule, not a security boundary.
#[cfg(test)]
pub fn requires_readonly_enforcement(_sql: &str) -> bool {
    true
}

fn validate_request(step: &mut Step) -> Result<(), ScenarioError> {
    const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    let upper = step.request.method.to_ascii_uppercase();
    if !METHODS.contains(&upper.as_str()) {
        return Err(ScenarioError::BadMethod {
            step: step.name.clone(),
            got: step.request.method.clone(),
        });
    }
    step.request.method = upper;
    check_local_path(&step.request.path).map_err(|reason| ScenarioError::BadPath {
        step: step.name.clone(),
        reason: reason.to_string(),
    })?;
    if step.request.headers.len() > MAX_HEADERS {
        return Err(ScenarioError::TooManyHeaders {
            step: step.name.clone(),
            got: step.request.headers.len(),
        });
    }
    for (name, value) in &step.request.headers {
        if !is_header_token(name) {
            return Err(ScenarioError::BadHeaderName {
                step: step.name.clone(),
                name: name.clone(),
            });
        }
        if name.len() > MAX_HEADER_NAME_LEN || value.len() > MAX_HEADER_VAL_LEN {
            return Err(ScenarioError::HeaderTooLarge {
                step: step.name.clone(),
                name: name.clone(),
            });
        }
        if is_forbidden_header(name) {
            return Err(ScenarioError::ForbiddenHeader {
                step: step.name.clone(),
                name: name.clone(),
            });
        }
        if value.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7f) {
            return Err(ScenarioError::HeaderTooLarge {
                step: step.name.clone(),
                name: name.clone(),
            });
        }
    }
    if step.expect_status.is_empty() || step.expect_status.len() > 8 {
        return Err(ScenarioError::BadExpectStatus {
            step: step.name.clone(),
            reason: "expected 1..=8 entries".to_string(),
        });
    }
    for status in &step.expect_status {
        if !(100..=599).contains(status) {
            return Err(ScenarioError::BadExpectStatus {
                step: step.name.clone(),
                reason: format!("status {status} is outside 100..=599"),
            });
        }
    }
    if let Some(body) = &step.request.body {
        let bytes = serde_json::to_vec(body)
            .expect("request body serializes")
            .len();
        if bytes > MAX_BODY_BYTES {
            return Err(ScenarioError::BodyTooLarge {
                step: step.name.clone(),
                bytes,
            });
        }
    }
    Ok(())
}

fn collect_body_refs(
    value: &serde_json::Value,
    out: &mut Vec<String>,
    step: &str,
) -> Result<(), ScenarioError> {
    match value {
        serde_json::Value::String(s) => {
            out.extend(
                template_refs(s).map_err(|e| ScenarioError::BadInterpolation {
                    step: step.to_string(),
                    reason: e.to_string(),
                })?,
            );
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_body_refs(item, out, step)?;
            }
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                collect_body_refs(value, out, step)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Headers the scenario must never set: `Cookie` (the executor's jar owns
/// it — manual cookies would fork jar semantics), `Host` (no host
/// override; paths are origin-local), `Content-Length` (the HTTP client
/// frames the body).
fn is_forbidden_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cookie" | "host" | "content-length"
    )
}

fn is_header_token(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_HEADER_NAME_LEN
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Binding / env / table identifier: `[A-Za-z_][A-Za-z0-9_]*`, bounded.
fn check_ident(raw: &str, max_len: usize) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("must not be empty");
    }
    if raw.len() > max_len {
        return Err("too long");
    }
    let mut chars = raw.bytes();
    let first = chars.next().expect("non-empty checked above");
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err("must start with [A-Za-z_]");
    }
    if !chars.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("must match [A-Za-z_][A-Za-z0-9_]*");
    }
    Ok(())
}

/// SQL column contract is identifier-shaped (quoted or spaced names are
/// refused rather than quoted back by the loader — the executor binds no
/// identifiers from this list into SQL text).
fn check_column(raw: &str) -> Result<(), &'static str> {
    check_ident(raw, MAX_COLUMN_LEN)
}

/// Safe relative fixture path: no absolute, no `..`/`.`, no backslash, no
/// `:` (drive/`scheme:` shapes), no control characters, no empty segments.
fn check_rel_path(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("must not be empty");
    }
    if raw.len() > MAX_REL_PATH_LEN {
        return Err("too long");
    }
    if raw.starts_with('/') {
        return Err("must be relative, not absolute");
    }
    if raw.contains('\\') {
        return Err("must not contain backslashes");
    }
    if raw.contains(':') {
        return Err("must not contain ':'");
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("must not contain control characters");
    }
    for segment in raw.split('/') {
        if segment.is_empty() {
            return Err("must not contain empty segments");
        }
        if segment == "." || segment == ".." {
            return Err("must not contain '.' or '..' segments");
        }
    }
    Ok(())
}

/// Local request path: origin-local `/…`, no scheme/host override, no
/// scheme-relative `//`, no literal `.`/`..` segments, no backslash or
/// control/whitespace characters. Percent-encoded traversal is the
/// executor router's normalization concern, documented here as its own.
fn check_local_path(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("must not be empty");
    }
    if raw.len() > MAX_LOCAL_PATH_LEN {
        return Err("too long");
    }
    if !raw.starts_with('/') {
        return Err("must start with '/' (local path only, no scheme or host)");
    }
    if raw.starts_with("//") {
        return Err("must not be scheme-relative ('//host…')");
    }
    if raw.contains('\\') {
        return Err("must not contain backslashes");
    }
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("must not contain whitespace or control characters");
    }
    for segment in raw.split('/').skip(1) {
        if segment == "." || segment == ".." {
            return Err("must not contain '.' or '..' segments");
        }
    }
    Ok(())
}

/// Absolute stub match URL: `http` or `https`, a host, no userinfo, no
/// whitespace/control characters, bounded length. Prefix match happens at
/// the proxy; the loader only refuses ambiguous shapes.
fn check_stub_url(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("must not be empty");
    }
    if raw.len() > MAX_STUB_URL_LEN {
        return Err("too long");
    }
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .ok_or("must be an absolute http(s) URL")?;
    if rest.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("must have a host and no whitespace or control characters");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains("..") {
        return Err("must have a valid host (no userinfo)");
    }
    Ok(())
}

/// Env is non-secret synthetic vars only. The loader refuses secret-like
/// names (`*_SECRET`, `*_TOKEN`, `*_PASSWORD`, private keys) and the
/// runner-reserved `NOITE_`/`RUNNER_` prefixes; production credentials never
/// reach Replay through any other channel either (credential separation is
/// the executor's policy, this is the fail-fast shape).
fn is_secret_like_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("PRIVATE")
        || upper.starts_with("NOITE_")
        || upper.starts_with("RUNNER_")
}

/// One statement per assertion (literal/comment-aware scan). Determinism
/// and early UX only — NOT authorization (see
/// [`requires_readonly_enforcement`]).
fn check_single_statement(sql: &str) -> Result<(), &'static str> {
    if sql.trim().is_empty() {
        return Err("must not be empty");
    }
    let bytes = sql.as_bytes();
    let mut statements = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut has_text = false;
    let mut seen_semi = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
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
                    return Err("must be a single statement (nothing may follow the trailing ';')");
                }
                in_single = true;
            }
            b'"' => {
                if seen_semi {
                    return Err("must be a single statement (nothing may follow the trailing ';')");
                }
                in_double = true;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => in_line_comment = true,
            b'/' if bytes.get(i + 1) == Some(&b'*') => in_block_comment = true,
            b';' => {
                statements += 1;
                if statements > 1 {
                    return Err("must be a single statement (one ';' at most, trailing)");
                }
                seen_semi = true;
            }
            b if !b.is_ascii_whitespace() => {
                if seen_semi {
                    return Err("must be a single statement (nothing may follow the trailing ';')");
                }
                has_text = true;
            }
            _ => {}
        }
        i += 1;
    }
    if !has_text {
        return Err("must not be empty");
    }
    let _ = statements;
    Ok(())
}
/// The stack spec §7.1 example as JSON, shared with sibling modules' tests.
/// `#[cfg(test)]` only: never compiled into the runner image.
#[cfg(test)]
pub(crate) fn example_json() -> String {
    tests::section_7_1_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn section_7_1_json() -> String {
        serde_json::json!({
            "version": 1,
            "timeout_seconds": 120,
            "fixture": { "d1": { "DB": "fixtures/seed-v1.sql" } },
            "env": { "APP_MODE": "replay" },
            "egress": "block",
            "normalize": {
                "json_fields": ["$.requestId", "$.createdAt"],
                "sql_columns": { "audit_events": ["created_at", "id"] }
            },
            "steps": [
                {
                    "name": "create-order",
                    "request": {
                        "method": "POST",
                        "path": "/api/orders",
                        "headers": { "content-type": "application/json" },
                        "body": { "sku": "pro-seat", "qty": 2 }
                    },
                    "capture": { "order_id": "$.id" },
                    "expect_status": [200, 201]
                },
                {
                    "name": "idempotent-retry",
                    "request": {
                        "method": "post",
                        "path": "/api/orders",
                        "headers": { "idempotency-key": "retry-1", "content-type": "application/json" },
                        "body": { "sku": "pro-seat", "qty": 2 }
                    },
                    "expect_status": [200, 201]
                }
            ],
            "assertions": [
                {
                    "binding": "DB",
                    "name": "orders-state",
                    "sql": "SELECT sku, qty, status FROM orders ORDER BY sku, qty, status"
                }
            ]
        })
        .to_string()
    }

    const SECTION_7_1_YAML: &str = r#"
version: 1
timeout_seconds: 120
fixture:
  d1:
    DB: fixtures/seed-v1.sql        # loaded BEFORE candidate migrations (tests upgrade paths)
env:
  APP_MODE: replay                  # non-secret synthetic vars only; prod secrets forbidden
egress: block                       # default & required in v2.0: blocks all non-loopback outbound traffic
normalize:
  json_fields: ["$.requestId", "$.createdAt"]
  sql_columns:
    audit_events: ["created_at", "id"]
steps:
  - name: create-order
    request:
      method: POST
      path: /api/orders
      headers: { "content-type": "application/json" }
      body: { "sku": "pro-seat", "qty": 2 }
    capture:
      order_id: "$.id"              # substituted as {{order_id}} in later steps
    expect_status: [200, 201]
  - name: idempotent-retry
    request:
      method: POST
      path: /api/orders
      headers: { "idempotency-key": "retry-1", "content-type": "application/json" }
      body: { "sku": "pro-seat", "qty": 2 }
    expect_status: [200, 201]
assertions:
  d1:
    - binding: DB
      name: orders-state
      sql: "SELECT sku, qty, status FROM orders ORDER BY sku, qty, status"
"#;

    #[test]
    fn parses_section_7_1_example_as_json() {
        let scenario = Scenario::parse_json(&section_7_1_json()).expect("example parses");
        assert_eq!(scenario.version, SCENARIO_VERSION);
        assert_eq!(scenario.timeout_seconds, 120);
        assert_eq!(scenario.egress, Egress::Block);
        assert_eq!(scenario.steps.len(), 2);
        assert_eq!(scenario.steps[1].request.method, "POST");
        assert_eq!(scenario.assertions.len(), 1);
        assert_eq!(
            scenario.fixture.d1.get("DB").map(String::as_str),
            Some("fixtures/seed-v1.sql")
        );
    }

    #[test]
    fn parses_section_7_1_example_as_yaml() {
        let scenario = Scenario::parse_yaml(SECTION_7_1_YAML).expect("YAML example parses");
        assert_eq!(scenario.version, SCENARIO_VERSION);
        assert_eq!(scenario.steps.len(), 2);
        assert_eq!(
            scenario.steps[0]
                .capture
                .get("order_id")
                .map(String::as_str),
            Some("$.id")
        );
        assert_eq!(scenario.assertions.len(), 1);
    }

    #[test]
    fn yaml_and_json_example_agree_on_canonical_bytes() {
        let from_json = Scenario::parse_json(&section_7_1_json()).expect("json parses");
        let from_yaml = Scenario::parse_yaml(SECTION_7_1_YAML).expect("yaml parses");
        assert_eq!(from_json.canonical_json(), from_yaml.canonical_json());
    }

    #[test]
    fn rejects_unknown_version() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["version"] = serde_json::json!(2);
        let err = Scenario::parse_json(&doc.to_string()).expect_err("v2 refused");
        assert_eq!(err, ScenarioError::UnsupportedVersion { got: 2 });
    }

    #[test]
    fn rejects_unknown_fields() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["bogus"] = serde_json::Value::from(true);
        let err = Scenario::parse_json(&doc.to_string()).expect_err("unknown fields refused");
        assert!(matches!(err, ScenarioError::Syntax(_)), "{err}");
    }

    #[test]
    fn accepts_declared_stubs_for_display() {
        // v2.1 display: stubs parse (and validate) so the display layer can
        // render them; the executor ignores them until the stub proxy lands.
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["stubs"] = serde_json::json!([
            { "method": "post", "url": "https://api.stripe.com/v1/charges", "name": "stripe" },
            { "method": "GET", "url": "https://api.resend.com/emails" },
        ]);
        let scenario = Scenario::parse_json(&doc.to_string()).expect("stubs parse");
        assert_eq!(scenario.stubs.len(), 2);
        assert_eq!(
            scenario.stubs[0].method, "POST",
            "methods normalize to uppercase"
        );
        assert_eq!(scenario.stubs[0].name.as_deref(), Some("stripe"));
        // Stubs participate in the digest: the same execution inputs pin the
        // same scenario, stubs included.
        let redigested = Scenario::parse_json(
            &serde_json::to_string(&serde_json::json!({
                "version": 1,
                "steps": doc["steps"],
                "stubs": doc["stubs"],
            }))
            .expect("re-encode"),
        )
        .expect("minimal stub scenario parses");
        assert_eq!(redigested.stubs, scenario.stubs);
    }

    #[test]
    fn refuses_bad_stubs() {
        let mut bad_method: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        bad_method["stubs"] =
            serde_json::json!([{ "method": "QUERY", "url": "https://x.example/" }]);
        assert!(
            matches!(
                Scenario::parse_json(&bad_method.to_string()),
                Err(ScenarioError::BadStub { .. })
            ),
            "bad stub methods refuse"
        );
        let mut relative: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        relative["stubs"] = serde_json::json!([{ "method": "GET", "url": "/relative/path" }]);
        assert!(
            matches!(
                Scenario::parse_json(&relative.to_string()),
                Err(ScenarioError::BadStub { .. })
            ),
            "relative stub URLs refuse"
        );
        let mut userinfo: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        userinfo["stubs"] =
            serde_json::json!([{ "method": "GET", "url": "https://user:pass@x.example/" }]);
        assert!(
            matches!(
                Scenario::parse_json(&userinfo.to_string()),
                Err(ScenarioError::BadStub { .. })
            ),
            "stub URLs with userinfo refuse"
        );
        let mut many: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        many["stubs"] = serde_json::Value::Array(
            (0..MAX_STUBS + 1)
                .map(|i| serde_json::json!({ "method": "GET", "url": format!("https://x.example/{i}") }))
                .collect(),
        );
        assert!(
            matches!(
                Scenario::parse_json(&many.to_string()),
                Err(ScenarioError::TooManyStubs { .. })
            ),
            "too many stubs refuse"
        );
        let mut unknown: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        unknown["stubs"] =
            serde_json::json!([{ "method": "GET", "url": "https://x.example/", "handler": "x" }]);
        assert!(
            matches!(
                Scenario::parse_json(&unknown.to_string()),
                Err(ScenarioError::Syntax(_))
            ),
            "unknown stub fields refuse"
        );
    }

    #[test]
    fn rejects_non_d1_assertion_groups() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["assertions"] = serde_json::json!({ "r2": [] });
        let err = Scenario::parse_json(&doc.to_string()).expect_err("non-d1 group refused");
        assert!(matches!(err, ScenarioError::Syntax(_)), "{err}");
    }

    #[test]
    fn rejects_absolute_and_parent_fixture_paths() {
        for bad in [
            "/etc/seed.sql",
            "../escape.sql",
            "a/../../escape.sql",
            "a/./b.sql",
            "C:\\seed.sql",
            "s3://bucket/seed.sql",
            "",
            "a//b.sql",
            "fixtures/ok.sql\u{0}",
        ] {
            let mut doc: serde_json::Value =
                serde_json::from_str(&section_7_1_json()).expect("example is JSON");
            doc["fixture"]["d1"]["DB"] = serde_json::json!(bad);
            let err = Scenario::parse_json(&doc.to_string()).expect_err("bad fixture refused");
            assert!(
                matches!(err, ScenarioError::BadFixturePath { .. }),
                "{bad:?} -> {err}"
            );
        }
    }

    #[test]
    fn rejects_url_and_scheme_relative_request_paths() {
        for bad in [
            "https://app.example/api",
            "http://x",
            "//evil.example/api",
            "api/orders",
            "/api/../admin",
            "/api/./x",
            "/api/x y",
            "/api\\x",
        ] {
            let mut doc: serde_json::Value =
                serde_json::from_str(&section_7_1_json()).expect("example is JSON");
            doc["steps"][0]["request"]["path"] = serde_json::json!(bad);
            let err = Scenario::parse_json(&doc.to_string()).expect_err("bad path refused");
            assert!(
                matches!(err, ScenarioError::BadPath { .. }),
                "{bad:?} -> {err}"
            );
        }
    }

    #[test]
    fn defaults_missing_egress_to_block_and_rejects_anything_else() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc.as_object_mut().expect("object").remove("egress");
        let scenario = Scenario::parse_json(&doc.to_string()).expect("missing egress defaults");
        assert_eq!(scenario.egress, Egress::Block);

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["egress"] = serde_json::json!("open");
        let err = Scenario::parse_json(&doc.to_string()).expect_err("open egress refused");
        assert!(matches!(err, ScenarioError::Syntax(_)), "{err}");
    }

    #[test]
    fn rejects_undefined_and_accepts_forward_defined_interpolation() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][1]["request"]["path"] = serde_json::json!("/api/orders/{{order_id}}");
        Scenario::parse_json(&doc.to_string()).expect("later step may use earlier capture");

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][0]["request"]["path"] = serde_json::json!("/api/orders/{{order_id}}");
        let err = Scenario::parse_json(&doc.to_string()).expect_err("use-before-define refused");
        assert_eq!(
            err,
            ScenarioError::UndefinedCapture {
                step: "create-order".to_string(),
                name: "order_id".to_string(),
            }
        );

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][1]["request"]["path"] = serde_json::json!("/api/orders/{{nope}}");
        let err = Scenario::parse_json(&doc.to_string()).expect_err("unknown capture refused");
        assert!(
            matches!(err, ScenarioError::UndefinedCapture { .. }),
            "{err}"
        );

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][1]["request"]["path"] = serde_json::json!("/api/orders/{{unclosed");
        let err = Scenario::parse_json(&doc.to_string()).expect_err("unclosed refused");
        assert!(
            matches!(err, ScenarioError::BadInterpolation { .. }),
            "{err}"
        );
    }

    #[test]
    fn rejects_forged_cookie_and_host_headers() {
        for forged in ["Cookie", "cookie", "HOST", "Content-Length"] {
            let mut doc: serde_json::Value =
                serde_json::from_str(&section_7_1_json()).expect("example is JSON");
            doc["steps"][0]["request"]["headers"][forged] = serde_json::json!("x");
            let err = Scenario::parse_json(&doc.to_string()).expect_err("forged header refused");
            assert!(
                matches!(err, ScenarioError::ForbiddenHeader { .. }),
                "{forged} -> {err}"
            );
        }
    }

    #[test]
    fn rejects_secret_like_and_reserved_env() {
        for bad in [
            "API_SECRET",
            "stripe_token",
            "DB_PASSWORD",
            "TLS_PRIVATE_KEY",
            "NOITE_MODE",
            "runner_key",
        ] {
            let mut doc: serde_json::Value =
                serde_json::from_str(&section_7_1_json()).expect("example is JSON");
            doc["env"] = serde_json::json!({ bad: "x" });
            let err = Scenario::parse_json(&doc.to_string()).expect_err("secret env refused");
            assert!(
                matches!(err, ScenarioError::BadEnvVar { .. }),
                "{bad} -> {err}"
            );
        }
    }

    #[test]
    fn rejects_multi_statement_assertion_but_select_shape_passes_hint() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["assertions"][0]["sql"] = serde_json::json!("SELECT 1; DELETE FROM orders");
        let err = Scenario::parse_json(&doc.to_string()).expect_err("multi-statement refused");
        assert!(
            matches!(err, ScenarioError::BadAssertionSql { .. }),
            "{err}"
        );

        // A semicolon inside a string literal is not a second statement.
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["assertions"][0]["sql"] =
            serde_json::json!("SELECT * FROM orders WHERE status = ';' ORDER BY sku");
        Scenario::parse_json(&doc.to_string()).expect("quoted semicolon is one statement");

        // The shape hint never grants authority: even a plain SELECT still
        // requires the read-only storage connection.
        assert!(requires_readonly_enforcement(
            "SELECT sku, qty, status FROM orders ORDER BY sku, qty, status"
        ));
        assert!(requires_readonly_enforcement("anything at all"));
    }

    #[test]
    fn rejects_out_of_range_status_method_and_shape_violations() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][0]["expect_status"] = serde_json::json!([99]);
        assert!(matches!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::BadExpectStatus { .. })
        ));

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][0]["request"]["method"] = serde_json::json!("BREW");
        assert!(matches!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::BadMethod { .. })
        ));

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][0]["capture"] = serde_json::json!({ "order_id": "$.id", "order_id2": "id" });
        assert!(matches!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::BadCaptureExpr { .. })
        ));

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][1]["capture"] = serde_json::json!({ "order_id": "$.id" });
        assert!(matches!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::DuplicateCapture { .. })
        ));
    }

    #[test]
    fn rejects_empty_steps_and_duplicate_names() {
        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"] = serde_json::json!([]);
        assert_eq!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::NoSteps)
        );

        let mut doc: serde_json::Value =
            serde_json::from_str(&section_7_1_json()).expect("example is JSON");
        doc["steps"][1]["name"] = serde_json::json!("create-order");
        assert!(matches!(
            Scenario::parse_json(&doc.to_string()),
            Err(ScenarioError::DuplicateStepName { .. })
        ));
    }

    #[test]
    fn rejects_oversize_document() {
        let big = format!(
            r#"{{"version":1,"timeout_seconds":1,"steps":[{{"name":"s","request":{{"method":"GET","path":"/"}},"expect_status":[200],"capture":{{}}}}],"assertions":[],"env":{{"PAD":"{}"}}}}"#,
            "x".repeat(MAX_SCENARIO_BYTES)
        );
        assert!(big.len() > MAX_SCENARIO_BYTES);
        assert_eq!(
            Scenario::parse_json(&big),
            Err(ScenarioError::TooLarge { bytes: big.len() })
        );
    }
}
