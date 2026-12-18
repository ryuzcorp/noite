//! Safe deterministic materialization (stack spec §7.1/§7.2).
//!
//! Turns a validated [`Scenario`] into pinned inputs and per-step rendered
//! requests:
//! - [`materialize`] checks fixture bytes (UTF-8 seed text, bounded) and
//!   pins [`MaterializedInputs`] (`scenario_digest`, per-binding
//!   `fixture_digest`, [`input_fingerprint_hex`]).
//! - [`render_step`] substitutes `{{name}}` from strictly earlier captures
//!   into path, headers and body strings. Unknown names and unclosed braces
//!   are errors; `{{`/`}}` are reserved in every rendered field.
//! - [`CookieJar`] is the cookie contract: the executor feeds each step's
//!   `Set-Cookie` values in order and the jar emits one deterministic
//!   `Cookie` header. Empty values delete. Malformed pairs are ignored (a
//!   misbehaving app under test must not break the harness), capacity is
//!   bounded by dropping the overflow, never by evicting live cookies.

use std::collections::BTreeMap;

use sha2::{Digest as _, Sha256};

use super::scenario::{Scenario, Step};
use super::{fixture_digest_hex, scenario_digest_hex, INPUT_FINGERPRINT_DOMAIN};

/// Largest single fixture accepted, in bytes (seed SQL is DDL + rows).
pub const MAX_FIXTURE_BYTES: usize = 1024 * 1024;
/// Largest total fixture bytes per scenario.
pub const MAX_FIXTURES_TOTAL_BYTES: usize = 4 * 1024 * 1024;
/// Largest cookie jar (attacker/app-controlled growth bound).
pub const MAX_JAR_COOKIES: usize = 64;
/// Largest cookie name, in bytes.
pub const MAX_COOKIE_NAME_LEN: usize = 128;
/// Largest cookie value, in bytes.
pub const MAX_COOKIE_VAL_LEN: usize = 4096;
/// Largest rendered template output, in bytes.
pub const MAX_RENDER_BYTES: usize = 256 * 1024;

/// Pinned, deterministic Replay inputs. Equal scenarios and equal fixture
/// bytes always yield equal fingerprints, regardless of field order,
/// whitespace, or YAML-vs-JSON spelling (canonicalization lives in
/// [`Scenario::canonical_json`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedInputs {
    pub scenario_digest: String,
    pub fixture_digests: BTreeMap<String, String>,
    pub fixture_bytes: BTreeMap<String, u64>,
    pub input_fingerprint: String,
}

/// One step with captures substituted, ready for the executor to send. The
/// executor adds the jar's [`CookieJar::header_value`] (if any) on top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedStep {
    pub name: String,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<serde_json::Value>,
}

/// Why materialization refused the run (fail-closed before any fleet work).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MaterializeError {
    #[error("fixture for binding {binding:?} missing: declared {declared:?} but no content was provided")]
    FixtureMissing { binding: String, declared: String },
    #[error("fixture for binding {binding:?} is {bytes} bytes, max is {MAX_FIXTURE_BYTES}")]
    FixtureTooLarge { binding: String, bytes: usize },
    #[error("all fixtures together are {bytes} bytes, max is {MAX_FIXTURES_TOTAL_BYTES}")]
    FixturesTotalTooLarge { bytes: usize },
    #[error("fixture for binding {binding:?} is not valid UTF-8 seed SQL")]
    FixtureNotUtf8 { binding: String },
    #[error("fixture for binding {binding:?} contains NUL bytes and is not seed text")]
    FixtureNotText { binding: String },
    #[error("step {step:?}: template error: {message}")]
    Template { step: String, message: String },
}

/// Verify fixture bytes and pin the deterministic inputs. `fixtures` maps
/// D1 binding name → raw seed file bytes (loaded by the executor from its
/// safe checkout join); every declared binding must be present.
pub fn materialize(
    scenario: &Scenario,
    fixtures: &BTreeMap<String, Vec<u8>>,
) -> Result<MaterializedInputs, MaterializeError> {
    let scenario_digest = scenario_digest_hex(&scenario.canonical_json());
    let mut fixture_digests = BTreeMap::new();
    let mut fixture_sizes = BTreeMap::new();
    let mut total: usize = 0;
    for (binding, declared) in &scenario.fixture.d1 {
        let bytes = fixtures
            .get(binding)
            .ok_or(MaterializeError::FixtureMissing {
                binding: binding.clone(),
                declared: declared.clone(),
            })?;
        if bytes.len() > MAX_FIXTURE_BYTES {
            return Err(MaterializeError::FixtureTooLarge {
                binding: binding.clone(),
                bytes: bytes.len(),
            });
        }
        total = total.saturating_add(bytes.len());
        if total > MAX_FIXTURES_TOTAL_BYTES {
            return Err(MaterializeError::FixturesTotalTooLarge { bytes: total });
        }
        std::str::from_utf8(bytes).map_err(|_| MaterializeError::FixtureNotUtf8 {
            binding: binding.clone(),
        })?;
        if bytes.contains(&0) {
            return Err(MaterializeError::FixtureNotText {
                binding: binding.clone(),
            });
        }
        fixture_digests.insert(binding.clone(), fixture_digest_hex(bytes));
        fixture_sizes.insert(binding.clone(), bytes.len() as u64);
    }
    let input_fingerprint = input_fingerprint_hex(&scenario_digest, &fixture_digests);
    Ok(MaterializedInputs {
        scenario_digest,
        fixture_digests,
        fixture_bytes: fixture_sizes,
        input_fingerprint,
    })
}

/// Deterministic fingerprint over the scenario pin plus sorted
/// `fixture:{binding}:{digest}` lines, under [`INPUT_FINGERPRINT_DOMAIN`].
/// Re-running the same inputs replays from clean state; evicted artifacts
/// are detected because the executor re-resolves digests, never names.
pub fn input_fingerprint_hex(
    scenario_digest: &str,
    fixture_digests: &BTreeMap<String, String>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(INPUT_FINGERPRINT_DOMAIN.as_bytes());
    hasher.update(b"\nscenario:");
    hasher.update(scenario_digest.as_bytes());
    hasher.update(b"\n");
    for (binding, digest) in fixture_digests {
        hasher.update(b"fixture:");
        hasher.update(binding.as_bytes());
        hasher.update(b":");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    super::hex_digest(hasher.finalize().as_slice())
}

/// Capture names are `[A-Za-z_][A-Za-z0-9_]*`, bounded. Shared by the
/// loader (declaration sites) and the template engine (use sites).
pub fn is_capture_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut bytes = name.bytes();
    let first = bytes.next().expect("non-empty checked above");
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Why a template failed to render or scan.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TemplateError {
    #[error("unclosed '{{' at byte {position}")]
    UnclosedBrace { position: usize },
    #[error("empty '{{}}' expression")]
    EmptyExpression,
    #[error("bad capture name {name:?}")]
    InvalidName { name: String },
    #[error("unknown capture {name:?}; only captures from strictly earlier steps are visible")]
    UnknownCapture { name: String },
    #[error("rendered output is {bytes} bytes, max is {MAX_RENDER_BYTES}")]
    TooLarge { bytes: usize },
}

/// Names referenced by `text`, in order. Used by the loader to prove every
/// reference is defined by a strictly earlier step.
pub fn template_refs(text: &str) -> Result<Vec<String>, TemplateError> {
    let mut out = Vec::new();
    scan_template(text, &mut |chunk| {
        if let Chunk::Var(name) = chunk {
            out.push(name.to_string());
        }
        Ok(())
    })?;
    Ok(out)
}

/// Substitute `{{name}}` from `captures` into `text`. `captures` holds only
/// values from strictly earlier steps (the executor enforces the order).
/// Literal text passes through untouched.
pub fn render_template(
    text: &str,
    captures: &BTreeMap<String, String>,
) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(text.len());
    scan_template(text, &mut |chunk| {
        match chunk {
            Chunk::Lit(literal) => out.push_str(literal),
            Chunk::Var(name) => {
                let Some(value) = captures.get(name) else {
                    return Err(TemplateError::UnknownCapture {
                        name: name.to_string(),
                    });
                };
                out.push_str(value);
            }
        }
        Ok(())
    })?;
    if out.len() > MAX_RENDER_BYTES {
        return Err(TemplateError::TooLarge { bytes: out.len() });
    }
    Ok(out)
}

/// One scanned piece: literal text or a `{{name}}` reference.
enum Chunk<'a> {
    Lit(&'a str),
    Var(&'a str),
}

/// Render one step's path, headers and body through `captures`.
pub fn render_step(
    step: &Step,
    captures: &BTreeMap<String, String>,
) -> Result<RenderedStep, TemplateError> {
    let path = render_template(&step.request.path, captures)?;
    let mut headers = BTreeMap::new();
    for (name, value) in &step.request.headers {
        headers.insert(
            render_template(name, captures)?,
            render_template(value, captures)?,
        );
    }
    let body = match &step.request.body {
        None => None,
        Some(value) => Some(render_value(value, captures)?),
    };
    Ok(RenderedStep {
        name: step.name.clone(),
        method: step.request.method.clone(),
        path,
        headers,
        body,
    })
}

fn render_value(
    value: &serde_json::Value,
    captures: &BTreeMap<String, String>,
) -> Result<serde_json::Value, TemplateError> {
    match value {
        serde_json::Value::String(s) => {
            Ok(serde_json::Value::String(render_template(s, captures)?))
        }
        serde_json::Value::Array(items) => items
            .iter()
            .map(|i| render_value(i, captures))
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| Ok((k.clone(), render_value(v, captures)?)))
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(serde_json::Value::Object),
        other => Ok(other.clone()),
    }
}

fn scan_template(
    text: &str,
    emit: &mut dyn FnMut(Chunk<'_>) -> Result<(), TemplateError>,
) -> Result<(), TemplateError> {
    let mut rest = text;
    let mut base = 0;
    while let Some(start) = rest.find("{{") {
        emit(Chunk::Lit(&rest[..start]))?;
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(TemplateError::UnclosedBrace {
                position: base + start,
            });
        };
        let name = after[..end].trim();
        if name.is_empty() {
            return Err(TemplateError::EmptyExpression);
        }
        if !is_capture_name(name) {
            return Err(TemplateError::InvalidName {
                name: name.to_string(),
            });
        }
        emit(Chunk::Var(name))?;
        rest = &after[end + 2..];
        base = text.len() - rest.len();
    }
    emit(Chunk::Lit(rest))?;
    Ok(())
}

/// Deterministic per-side cookie jar. `Set-Cookie` values fold in order;
/// the jar emits one `Cookie` header with pairs sorted by name. Contract
/// notes for the executor:
/// - one jar per side (`base`/`head`), seeded empty, never shared;
/// - `{{…}}` never reaches the jar (captures substitute before send);
/// - the scenario cannot set `Cookie` itself (loader refuses it), so the
///   jar is the only cookie source and both sides run identical logic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieJar {
    cookies: BTreeMap<String, String>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// Fold `Set-Cookie` header values into the jar, in response order.
    /// Malformed pairs are ignored; an empty value deletes the cookie
    /// (server-side clearing); overflow past [`MAX_JAR_COOKIES`] keeps the
    /// established cookies and ignores new names.
    pub fn store(&mut self, set_cookies: &[String]) {
        for raw in set_cookies {
            let Some((name, value)) = parse_set_cookie(raw) else {
                continue;
            };
            if value.is_empty() {
                self.cookies.remove(&name);
                continue;
            }
            if self.cookies.len() >= MAX_JAR_COOKIES && !self.cookies.contains_key(&name) {
                continue;
            }
            self.cookies.insert(name, value);
        }
    }

    /// The `Cookie` header value for the next request, or `None` when the
    /// jar is empty. Pair order is by name, so it is deterministic.
    pub fn header_value(&self) -> Option<String> {
        if self.cookies.is_empty() {
            return None;
        }
        Some(
            self.cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn parse_set_cookie(raw: &str) -> Option<(String, String)> {
    let pair = raw.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    let name = name.trim().to_string();
    let mut value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value = &value[1..value.len() - 1];
    }
    if name.is_empty() || name.len() > MAX_COOKIE_NAME_LEN {
        return None;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b' ' | b'='))
    {
        return None;
    }
    if value.len() > MAX_COOKIE_VAL_LEN || value.bytes().any(|b| b < 0x20 || b == 0x7f || b == b';')
    {
        return None;
    }
    Some((name, value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Scenario {
        Scenario::parse_json(&super::super::scenario::example_json()).expect("example parses")
    }

    #[test]
    fn renders_templates_from_earlier_captures_only() {
        let mut captures = BTreeMap::new();
        captures.insert("order_id".to_string(), "ord_7".to_string());
        assert_eq!(
            render_template("/api/orders/{{order_id}}", &captures).expect("renders"),
            "/api/orders/ord_7"
        );
        assert_eq!(
            render_template("/a/{{ order_id }}/x", &captures).expect("trims"),
            "/a/ord_7/x"
        );
        assert_eq!(
            render_template("/static", &captures).expect("literal"),
            "/static"
        );
        assert_eq!(
            template_refs("/a/{{x}}/{{y}}").expect("scans"),
            vec!["x".to_string(), "y".to_string()]
        );
        assert_eq!(
            render_template("/a/{{missing}}", &captures),
            Err(TemplateError::UnknownCapture {
                name: "missing".to_string()
            })
        );
        assert!(matches!(
            render_template("/a/{{open", &captures),
            Err(TemplateError::UnclosedBrace { .. })
        ));
        assert_eq!(
            render_template("/a/{{}}", &captures),
            Err(TemplateError::EmptyExpression)
        );
        assert_eq!(
            render_template("/a/{{9bad}}", &captures),
            Err(TemplateError::InvalidName {
                name: "9bad".to_string()
            })
        );
    }

    #[test]
    fn render_step_substitutes_path_headers_and_body() {
        let scenario = example();
        let step = &scenario.steps[1];
        let mut captures = BTreeMap::new();
        captures.insert("order_id".to_string(), "ord_7".to_string());
        let rendered = render_step(step, &captures).expect("renders");
        assert_eq!(rendered.method, "POST");
        assert_eq!(rendered.path, "/api/orders");
        assert_eq!(
            rendered.headers.get("idempotency-key").map(String::as_str),
            Some("retry-1")
        );
    }

    #[test]
    fn render_step_rejects_unknown_capture_at_execution_time() {
        let scenario = example();
        let mut step = scenario.steps[1].clone();
        step.request.path = "/api/orders/{{ghost}}".to_string();
        let err = render_step(&step, &BTreeMap::new()).expect_err("unknown refused");
        assert_eq!(
            err,
            TemplateError::UnknownCapture {
                name: "ghost".to_string()
            }
        );
    }

    #[test]
    fn cookie_jar_contract_is_deterministic() {
        let mut jar = CookieJar::new();
        assert_eq!(jar.header_value(), None);
        jar.store(&[
            "sid=abc; Path=/; HttpOnly".to_string(),
            "theme=dark".to_string(),
        ]);
        assert_eq!(jar.header_value().as_deref(), Some("sid=abc; theme=dark"));
        // Update wins, order stays by name.
        jar.store(&["sid=def".to_string()]);
        assert_eq!(jar.header_value().as_deref(), Some("sid=def; theme=dark"));
        // Empty value deletes.
        jar.store(&["sid=".to_string()]);
        assert_eq!(jar.header_value().as_deref(), Some("theme=dark"));
        // Malformed pairs never break the jar.
        jar.store(&[
            ";;".to_string(),
            "no-equals".to_string(),
            "=noname".to_string(),
        ]);
        assert_eq!(jar.header_value().as_deref(), Some("theme=dark"));
        assert_eq!(jar.len(), 1);
    }

    #[test]
    fn cookie_jar_caps_growth() {
        let mut jar = CookieJar::new();
        for i in 0..MAX_JAR_COOKIES + 10 {
            jar.store(&[format!("c{i}=v")]);
        }
        assert_eq!(jar.len(), MAX_JAR_COOKIES);
        // Established cookies still update past the cap.
        jar.store(&["c0=vv".to_string()]);
        assert!(jar.header_value().expect("non-empty").contains("c0=vv"));
    }

    #[test]
    fn fixture_digest_pins_are_stable() {
        assert_eq!(
            fixture_digest_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            fixture_digest_hex(b"CREATE TABLE orders (sku TEXT NOT NULL, qty INTEGER NOT NULL, status TEXT NOT NULL);\nINSERT INTO orders (sku, qty, status) VALUES ('pro-seat', 2, 'pending');\n"),
            "3f4687b21d542c29f7e224e27eca505c91758e98cc9810dbadf56ddbaebe2fec"
        );
    }

    #[test]
    fn input_fingerprint_pin_is_stable() {
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string();
        let mut fixtures = BTreeMap::new();
        fixtures.insert("DB".to_string(), empty);
        assert_eq!(
            input_fingerprint_hex(
                "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
                &fixtures
            ),
            "22c047d39bf35d7e2d8fea319c98ec5028ec2c5cbb4165953be9b71ff49880cd"
        );
    }

    #[test]
    fn scenario_digest_pin_matches_section_7_1_example() {
        let scenario = example();
        assert_eq!(
            scenario_digest_hex(&scenario.canonical_json()),
            "fa9a7be110c09d7d989702af1b34a098dc624e6c8e1c20a39d24c869761dd08d"
        );
    }

    #[test]
    fn key_order_and_spelling_do_not_move_digests() {
        let scenario = example();
        let canonical = scenario.canonical_json();
        let reparsed: serde_json::Value =
            serde_json::from_slice(&canonical).expect("canonical is JSON");
        let reserialized = serde_json::to_vec(&reparsed).expect("reserializes");
        assert_eq!(
            scenario_digest_hex(&canonical),
            scenario_digest_hex(&reserialized)
        );
    }

    #[test]
    fn materialize_pins_inputs_and_rejects_missing_or_oversize_fixtures() {
        let scenario = example();
        let mut fixtures = BTreeMap::new();
        fixtures.insert(
            "DB".to_string(),
            b"CREATE TABLE orders (sku TEXT);".to_vec(),
        );
        let inputs = materialize(&scenario, &fixtures).expect("materializes");
        assert_eq!(inputs.fixture_digests.len(), 1);
        assert_eq!(inputs.fixture_bytes.get("DB"), Some(&31));
        assert_eq!(inputs.scenario_digest.len(), 64);
        assert_eq!(inputs.input_fingerprint.len(), 64);

        let err = materialize(&scenario, &BTreeMap::new()).expect_err("missing refused");
        assert_eq!(
            err,
            MaterializeError::FixtureMissing {
                binding: "DB".to_string(),
                declared: "fixtures/seed-v1.sql".to_string(),
            }
        );

        let mut big = BTreeMap::new();
        big.insert("DB".to_string(), vec![b'x'; MAX_FIXTURE_BYTES + 1]);
        assert!(matches!(
            materialize(&scenario, &big),
            Err(MaterializeError::FixtureTooLarge { .. })
        ));

        let mut not_utf8 = BTreeMap::new();
        not_utf8.insert("DB".to_string(), vec![0xff, 0xfe]);
        assert_eq!(
            materialize(&scenario, &not_utf8),
            Err(MaterializeError::FixtureNotUtf8 {
                binding: "DB".to_string()
            })
        );
    }
}
