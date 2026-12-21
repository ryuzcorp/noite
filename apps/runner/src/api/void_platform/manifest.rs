//! Deploy-manifest gate: version negotiation, capability refusal, and the
//! translation to the `dist/ssr/wrangler.json` shape the stock pipeline
//! activates on Cello.
//!
//! Version rule mirrors `@void/deploy-core`: a client ahead of this
//! platform is told to upgrade the platform; anything else is told to
//! update `void`. A manifest that *requires* an off capability (or a field
//! this platform cannot honour) fails the deploy instead of shipping the
//! app without it.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Manifest versions this platform honours. Every field the spike
/// translates exists by v5; v6+ browser/run/images fields are capability-
/// refused, never silently dropped. v7 adds workflows, v8 flags (refused),
/// v9 Cloudflare Images (refused), v10 worker settings: `bindings.workersAi`
/// (`cloudflare.ai.binding`) is served by Cello's native `ai` binding backed
/// by the cohosted proxy when the operator enables AI; `versionMetadata`
/// becomes Cello's `version_metadata` binding, `limits.subRequests` becomes
/// Cello's `limits.subrequests`, and `placement` is accepted as a no-op on
/// this single-host platform.
const SUPPORTED: &[u64] = &[3, 4, 5, 6, 7, 8, 9, 10];

/// Deployment identity supplied to Cello's `version_metadata` binding: the
/// deployment id reported by the API, the deploy's optional tag/message
/// (empty when there is none), and the deployment creation time in RFC 3339.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionMetadata<'a> {
    pub id: &'a str,
    pub tag: &'a str,
    pub timestamp: &'a str,
}

/// The Workers AI binding name from a validated manifest:
/// `bindings.workersAi` (`cloudflare.ai.binding`, v10 manifest) or a
/// string-valued `bindings.ai` legacy spelling.
pub fn workers_ai_binding(manifest: &Value) -> Option<&str> {
    let bindings = manifest.get("bindings")?.as_object()?;
    bindings
        .get("workersAi")
        .and_then(Value::as_str)
        .or_else(|| bindings.get("ai").and_then(Value::as_str))
}

/// Cello `compatibility_date` default: the deploy day (UTC), used only when
/// the manifest omits `compatibilityDate`. The manifest carries the app's
/// pinned date (`void.config.ts` / wrangler `compatibility_date`) so a
/// redeploy keeps the author's runtime semantics.
fn default_compat_date() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Parse a strict `YYYY-MM-DD` calendar date (no time, no non-ASCII digits,
/// no impossible month/day). Returns `None` for malformed strings.
fn parse_compat_date(value: &str) -> Option<chrono::NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (date.format("%Y-%m-%d").to_string() == value).then_some(date)
}

/// Validate a manifest `compatibilityDate`: a strict `YYYY-MM-DD` calendar
/// date no later than today in UTC. Workerd refuses dates after today's UTC
/// date (`Can't set compatibility date in the future`). No upper ceiling is
/// imposed: Cello enables every known date-gated flag for dates past its
/// latest threshold.
fn validate_compat_date(value: &str, today: chrono::NaiveDate) -> Result<(), String> {
    let Some(date) = parse_compat_date(value) else {
        return Err(format!(
            "compatibilityDate must be a valid YYYY-MM-DD date (got {value:?})"
        ));
    };
    if date > today {
        return Err(format!(
            "compatibilityDate {value} is in the future (today is {} UTC)",
            today.format("%Y-%m-%d")
        ));
    }
    Ok(())
}

/// How a manifest was refused. Renders to the CLI-facing error shape.
#[derive(Debug)]
pub enum Refusal {
    /// Unknown version: 400. Newer-than-us names the platform upgrade.
    Version(String),
    /// Off capability: 501 with the standard capability body.
    Capability {
        capability: &'static str,
        message: String,
    },
    /// Malformed or unhonorable field: 400.
    Malformed(String),
}

impl Refusal {
    pub fn status(&self) -> axum::http::StatusCode {
        match self {
            Self::Version(_) | Self::Malformed(_) => axum::http::StatusCode::BAD_REQUEST,
            Self::Capability { .. } => axum::http::StatusCode::NOT_IMPLEMENTED,
        }
    }

    pub fn body(&self) -> Value {
        match self {
            Self::Version(message) => {
                serde_json::json!({ "error": "unsupported_manifest_version", "message": message })
            }
            Self::Capability {
                capability,
                message,
            } => serde_json::json!({
                "error": "platform capability unavailable",
                "capability": capability,
                "message": message,
            }),
            Self::Malformed(message) => {
                serde_json::json!({ "error": "invalid_manifest", "message": message })
            }
        }
    }
}

/// A validated `manifest.sandbox` (stack spec §14 slice 2): the stock CLI's
/// managed-sandbox declaration, normalized for the stock pipeline. `image`
/// is either a digest-pinned registry ref (the existing
/// `check_registry_pin` vetting applies at staging) or the runner default
/// (built from [`SANDBOX_DEFAULT_DOCKERFILE`] through the existing
/// Dockerfile prepare path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSandbox {
    pub binding: String,
    pub class: String,
    pub container: String,
    pub protocol: u64,
    pub image: SandboxImage,
}

/// Where the staged controller's image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxImage {
    /// A digest-pinned registry ref, used verbatim.
    Registry(String),
    /// The runner's pinned default recipe ([`SANDBOX_DEFAULT_DOCKERFILE`]).
    RunnerDefault,
}

/// Sandbox controller protocols this platform speaks. 2 is the only
/// protocol any current `void` emits (the CLI stamps
/// `manifest.sandbox.controllerProtocol: 2`, and the runner-owned
/// controller bundle speaks 2 — see `apps/void-sandbox/src/meta.ts`).
pub const SUPPORTED_SANDBOX_PROTOCOL: u64 = 2;

/// The CLI's default `platformImage` (`resolveSandboxConfig`): Cloudflare's
/// managed Node.js image shorthand, unresolvable outside Cloudflare. A
/// stock-CLI manifest carrying it gets the runner default instead; any
/// other unpinned image is refused.
pub const SANDBOX_DEFAULT_PLATFORM_IMAGE: &str = "cloudflare/debian-trixie";

/// File name of the runner's default sandbox image recipe inside a staged
/// upload tree (`dist/ssr/`): the CLI-stripped `containers[]` entry never
/// reaches the runner, so the default image builds from this vendored
/// recipe instead of the CLI package's Dockerfile path (which names a file
/// on the developer's machine, not the runner).
pub const SANDBOX_DEFAULT_DOCKERFILE_NAME: &str = ".noite-sandbox-default.Dockerfile";

/// The runner's default sandbox image recipe: void's own
/// `sandbox.Dockerfile` composition (Node 26 on Debian Trixie plus the
/// `@cloudflare/sandbox` 1.0.3 shim), both layers digest-pinned. It goes
/// through the existing Dockerfile vetting and build (`prepare` pins and
/// checks every base; `ONBUILD` is refused) rather than bypassing it like
/// a bare registry ref would.
pub const SANDBOX_DEFAULT_DOCKERFILE: &str = "# Written by Noite: the default sandbox image (void's own\n# sandbox.Dockerfile composition, both layers digest-pinned).\nFROM docker.io/library/node:26.12.1-trixie-slim@sha256:94816674c62774da0d099a947bf4613b9e1972a2733abd0d0cd80e795f8411d0\nCOPY --from=docker.io/cloudflare/sandbox:1.0.3@sha256:fc1740c3cba26461f0ab1771287c84018ab2cca43a70ebb823087c85d780aaec /usr/local/bin/sandbox-shim /usr/local/bin/sandbox-shim\nWORKDIR /workspace\nCMD [\"sleep\", \"infinity\"]\n";

/// The validated manifest plus its canonical digest (the deployment's
/// `manifest` pointer in listings).
#[derive(Debug)]
pub struct Validated {
    pub manifest: Value,
    pub artifact_digest: String,
    /// The validated sandbox declaration, if the manifest carries one.
    /// `cello_config` synthesizes the `containers[]` entry and the app's
    /// sandbox binding from it (the same result as the git-built path's
    /// `take_sandbox_entry`), and the driver stages the default recipe
    /// when `image` is [`SandboxImage::RunnerDefault`].
    pub sandbox: Option<ValidatedSandbox>,
    /// Edge sections the deploy carries (for the deploy log): redirect,
    /// header and fallback rules ride in the uploaded worker bundle, timed
    /// ISR rides in the app worker against its ISR KV namespace, and
    /// `assetConfig` is translated into the Cello assets block (marked
    /// `(translated)`). Nothing here is silently dropped: anything Cello
    /// cannot express is refused in `validate_edge`.
    pub deferred_edge: Vec<String>,
}

/// The deploy's shape: a Void Worker (`void`, or the field absent, like
/// older manifests and the CLI's own default) or a workerless static
/// target (`static`/`spa`, from `void deploy --dir`/`--spa`).
pub fn manifest_type(manifest: &Value) -> &str {
    manifest
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("void")
}

/// Whether `audience` is shaped like Cello's OIDC audience: 1–2048 bytes
/// of printable ASCII without whitespace (`oidc::config::validate_audience`
/// in Cello enforces the same rule at deploy; refusing here fails the
/// deploy before anything stages).
fn valid_oidc_audience(audience: &str) -> bool {
    !audience.is_empty()
        && audience.len() <= 2048
        && audience.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// Every binding-ish name the manifest already declares: vars keys, every
/// string or string-array value under `bindings`, the `send_email` / AI /
/// `versionMetadata` binding names, queue producers, websocket/live/
/// durable class bindings, and workflow bindings. OIDC binding names must
/// be fresh against this universe (like the workflow validator's `names`
/// set), so a passthrough entry can never alias another declaration.
fn declared_binding_names(
    obj: &serde_json::Map<String, Value>,
    bindings: Option<&serde_json::Map<String, Value>>,
) -> std::collections::HashSet<String> {
    let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(vars) = obj.get("vars").and_then(Value::as_object) {
        names.extend(vars.keys().cloned());
    }
    if let Some(map) = bindings {
        for value in map.values() {
            if let Some(name) = value.as_str() {
                names.insert(name.to_string());
            } else if let Some(items) = value.as_array() {
                for item in items.iter().filter_map(Value::as_str) {
                    names.insert(item.to_string());
                }
            }
        }
    }
    if let Some(entries) = obj.get("send_email").and_then(Value::as_array) {
        for entry in entries {
            if let Some(name) = entry.get("name").and_then(Value::as_str) {
                names.insert(name.to_string());
            }
        }
    }
    if let Some(queues) = obj.get("queues").and_then(Value::as_array) {
        for queue in queues {
            if let Some(name) = queue.get("bindingName").and_then(Value::as_str) {
                names.insert(name.to_string());
            }
        }
    }
    for routes in [
        obj.get("websocket").and_then(|w| w.get("routes")),
        obj.get("live").map(|live| live as &Value),
    ]
    .into_iter()
    .flatten()
    {
        let routes = if routes.is_array() {
            routes.as_array().cloned().unwrap_or_default()
        } else {
            vec![routes.clone()]
        };
        for route in routes {
            if let Some(name) = route
                .get("bindingName")
                .and_then(Value::as_str)
                .or_else(|| route.get("className").and_then(Value::as_str))
            {
                names.insert(name.to_string());
            }
        }
    }
    if let Some(declared) = obj
        .get("durableObjects")
        .and_then(|d| d.get("bindings"))
        .and_then(Value::as_array)
    {
        for entry in declared {
            if let Some(name) = entry.get("bindingName").and_then(Value::as_str) {
                names.insert(name.to_string());
            }
        }
    }
    if let Some(entries) = obj.get("workflows").and_then(Value::as_array) {
        for entry in entries {
            if let Some(name) = entry.get("bindingName").and_then(Value::as_str) {
                names.insert(name.to_string());
            }
        }
    }
    names
}

/// Shape-check one OIDC binding entry's `binding` name: a valid
/// application binding name, fresh against every other declaration.
fn validate_oidc_binding_name(
    entry: &serde_json::Map<String, Value>,
    context: &str,
    used: &mut std::collections::HashSet<String>,
    malformed: &impl Fn(&str) -> Refusal,
) -> Result<String, Refusal> {
    let Some(name) = entry
        .get("binding")
        .and_then(Value::as_str)
        .filter(|name| is_application_binding_name(name))
    else {
        return Err(malformed(&format!(
            "invalid manifest shape: {context}.binding must be a valid binding name"
        )));
    };
    if !used.insert(name.to_string()) {
        return Err(malformed(&format!(
            "invalid manifest shape: {context}.binding name {name:?} conflicts with another declaration"
        )));
    }
    Ok(name.to_string())
}

/// Shape-check a present-optional string field: absent passes, a
/// non-empty string passes, anything else (empty, non-string) refuses.
fn validate_optional_oidc_string(
    entry: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
    malformed: &impl Fn(&str) -> Refusal,
) -> Result<(), Refusal> {
    if let Some(value) = entry.get(field) {
        if !value.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err(malformed(&format!(
                "invalid manifest shape: {context}.{field} must be a non-empty string"
            )));
        }
    }
    Ok(())
}

/// Shape-check a present-optional audience field: absent passes, a
/// well-formed audience passes, anything else refuses.
fn validate_optional_oidc_audience(
    entry: &serde_json::Map<String, Value>,
    context: &str,
    malformed: &impl Fn(&str) -> Refusal,
) -> Result<(), Refusal> {
    if let Some(value) = entry.get("audience") {
        if !value.as_str().is_some_and(valid_oidc_audience) {
            return Err(malformed(&format!(
                "invalid manifest shape: {context}.audience must be 1-2048 printable ASCII characters without whitespace"
            )));
        }
    }
    Ok(())
}

/// Validate the top-level `oidc_tokens` / `federated_credentials` arrays.
/// Entries are shape-checked (required fields, known providers, no unknown
/// keys — mirroring Cello's `reject_unknown_keys`, so nothing vanishes
/// silently) and binding names must be fresh; Cello 0.7+ enforces the
/// provider semantics at deploy.
fn validate_oidc_bindings(
    obj: &serde_json::Map<String, Value>,
    bindings: Option<&serde_json::Map<String, Value>>,
    version: u64,
) -> Result<(), Refusal> {
    let malformed = |detail: &str| Refusal::Malformed(detail.to_string());
    if let Some(map) = bindings {
        for key in ["oidc_tokens", "federated_credentials"] {
            if map.contains_key(key) {
                return Err(malformed(&format!(
                    "invalid manifest shape: bindings.{key} does nothing; declare top-level `{key}` instead"
                )));
            }
        }
    }
    let mut used = declared_binding_names(obj, bindings);
    if let Some(tokens) = obj.get("oidc_tokens") {
        let Some(entries) = tokens.as_array() else {
            return Err(malformed(
                "invalid manifest shape: oidc_tokens must be an array",
            ));
        };
        if version < 10 {
            return Err(malformed(
                "invalid manifest shape: oidc_tokens requires manifest version 10 or later",
            ));
        }
        for (index, entry) in entries.iter().enumerate() {
            let context = format!("oidc_tokens[{index}]");
            let Some(entry) = entry.as_object() else {
                return Err(malformed(&format!(
                    "invalid manifest shape: {context} must be an object"
                )));
            };
            if let Some(key) = entry
                .keys()
                .find(|key| !matches!(key.as_str(), "binding" | "audience" | "alg"))
            {
                return Err(malformed(&format!(
                    "invalid manifest shape: {context} declares `{key}`, which this platform does not support"
                )));
            }
            validate_oidc_binding_name(entry, &context, &mut used, &malformed)?;
            if !entry
                .get("audience")
                .and_then(Value::as_str)
                .is_some_and(valid_oidc_audience)
            {
                return Err(malformed(&format!(
                    "invalid manifest shape: {context}.audience must be 1-2048 printable ASCII characters without whitespace"
                )));
            }
            if let Some(alg) = entry.get("alg") {
                if !matches!(alg.as_str(), Some("ES256") | Some("RS256")) {
                    return Err(malformed(&format!(
                        "invalid manifest shape: {context}.alg must be \"ES256\" or \"RS256\""
                    )));
                }
            }
        }
    }
    if let Some(credentials) = obj.get("federated_credentials") {
        let Some(entries) = credentials.as_array() else {
            return Err(malformed(
                "invalid manifest shape: federated_credentials must be an array",
            ));
        };
        if version < 10 {
            return Err(malformed(
                "invalid manifest shape: federated_credentials requires manifest version 10 or later",
            ));
        }
        for (index, entry) in entries.iter().enumerate() {
            let context = format!("federated_credentials[{index}]");
            let Some(entry) = entry.as_object() else {
                return Err(malformed(&format!(
                    "invalid manifest shape: {context} must be an object"
                )));
            };
            let provider = entry.get("provider").and_then(Value::as_str);
            let allowed: &[&str] = match provider {
                Some("aws") => &["binding", "provider", "role_arn", "region", "audience"],
                Some("gcp") => &[
                    "binding",
                    "provider",
                    "workload_identity_provider",
                    "service_account",
                    "scopes",
                    "subject",
                    "target_url",
                    "audience",
                ],
                Some("anthropic") => &[
                    "binding",
                    "provider",
                    "organization_id",
                    "federation_rule_id",
                    "workspace_id",
                    "service_account_id",
                    "audience",
                ],
                Some("openai") => &[
                    "binding",
                    "provider",
                    "identity_provider_id",
                    "service_account_id",
                    "audience",
                ],
                _ => {
                    return Err(malformed(&format!(
                        "invalid manifest shape: {context}.provider must be one of aws, gcp, anthropic, openai"
                    )));
                }
            };
            if let Some(key) = entry.keys().find(|key| !allowed.contains(&key.as_str())) {
                return Err(malformed(&format!(
                    "invalid manifest shape: {context} declares `{key}`, which this platform does not support"
                )));
            }
            validate_oidc_binding_name(entry, &context, &mut used, &malformed)?;
            let required: &[&str] = match provider {
                Some("aws") => &["role_arn", "region"],
                Some("gcp") => &["workload_identity_provider"],
                Some("anthropic") => &["organization_id", "federation_rule_id"],
                _ => &["identity_provider_id", "service_account_id"],
            };
            for field in required {
                if !entry
                    .get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Err(malformed(&format!(
                        "invalid manifest shape: {context}.{field} must be a non-empty string"
                    )));
                }
            }
            for field in entry.keys().filter(|k| {
                !matches!(
                    k.as_str(),
                    "binding"
                        | "provider"
                        | "role_arn"
                        | "region"
                        | "workload_identity_provider"
                        | "organization_id"
                        | "federation_rule_id"
                        | "identity_provider_id"
                        | "service_account_id"
                        | "audience"
                        | "scopes"
                )
            }) {
                validate_optional_oidc_string(entry, field, &context, &malformed)?;
            }
            if let Some(scopes) = entry.get("scopes") {
                let valid = scopes.as_array().is_some_and(|items| {
                    items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
                });
                if !valid {
                    return Err(malformed(&format!(
                        "invalid manifest shape: {context}.scopes must be an array of non-empty strings"
                    )));
                }
            }
            validate_optional_oidc_audience(entry, &context, &malformed)?;
        }
    }
    Ok(())
}

/// Upstream `isApplicationBindingName`: a valid Worker binding name that
/// does not collide with runner-owned bindings.
pub(crate) fn is_application_binding_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        && name.len() <= 128
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
        && !name.starts_with("__")
        && !matches!(name, "ASSETS" | "SEND_EMAIL" | "USAGE_EVENTS_QUEUE")
}

/// Whether `name` is a valid `send_email` binding name. Keeps the standard
/// Wrangler name `SEND_EMAIL` available for an explicit `send_email`
/// binding while still refusing the assets binding, runner-owned `__` names
/// and the usage queue.
pub(crate) fn is_send_email_binding_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        && name.len() <= 128
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
        && !name.starts_with("__")
        && !matches!(name, "ASSETS" | "USAGE_EVENTS_QUEUE")
}

/// Upstream binding shape: `WORKFLOW_` plus 1–120 `[A-Z0-9_]`.
fn is_workflow_binding(name: &str) -> bool {
    let rest = name.strip_prefix("WORKFLOW_").unwrap_or("");
    !rest.is_empty()
        && rest.len() <= 120
        && rest
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Upstream class shape: leading letter, 1–127 alphanumerics.
fn is_workflow_class(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic())
        && name.len() <= 127
        && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Upstream `isWorkflowSettings`: only provider settings cross the deploy
/// boundary. Any other key fails the entry.
fn is_workflow_settings(value: &Value) -> bool {
    let Some(settings) = value.as_object() else {
        return false;
    };
    settings.iter().all(|(key, setting)| match key.as_str() {
        "limits" => is_single_limit(setting, "steps", 25_000),
        "concurrency" => is_single_limit(setting, "limit", 50_000),
        "jurisdiction" => matches!(setting.as_str(), Some("eu" | "us" | "fedramp")),
        "default_retention" => setting.as_object().is_some_and(|retention| {
            retention.iter().all(|(name, duration)| {
                (name == "error_retention" || name == "success_retention") && is_duration(duration)
            })
        }),
        "schedules" => setting.as_array().is_some_and(|schedules| {
            schedules.len() <= 100
                && schedules.iter().all(|schedule| {
                    schedule.as_object().is_some_and(|entry| {
                        entry.len() == 1
                            && entry
                                .get("cron")
                                .and_then(Value::as_str)
                                .is_some_and(|cron| !cron.trim().is_empty() && cron.len() <= 256)
                    })
                })
        }),
        _ => false,
    })
}

/// One `{ key: limit }` object with an integer limit in `1..=max`.
fn is_single_limit(value: &Value, key: &str, max: u64) -> bool {
    value.as_object().is_some_and(|limits| {
        limits.len() == 1
            && limits
                .get(key)
                .and_then(Value::as_u64)
                .is_some_and(|limit| (1..=max).contains(&limit))
    })
}

/// Upstream `isDuration`: a positive safe integer, or `<n> <unit>[s]`.
fn is_duration(value: &Value) -> bool {
    match value {
        Value::Number(number) => number
            .as_u64()
            .is_some_and(|n| n > 0 && n <= 9_007_199_254_740_991),
        Value::String(text) => {
            if text.len() > 64 {
                return false;
            }
            let mut parts = text.split_whitespace();
            let (Some(number), Some(unit), None) = (parts.next(), parts.next(), parts.next())
            else {
                return false;
            };
            if !is_duration_number(number) {
                return false;
            }
            let unit = unit.to_ascii_lowercase();
            let singular = unit.strip_suffix('s').unwrap_or(&unit);
            matches!(
                singular,
                "second" | "minute" | "hour" | "day" | "week" | "month" | "year"
            )
        }
        _ => false,
    }
}

/// The `<int>[.<frac>]` head of a duration string: digits, one dot at most.
fn is_duration_number(number: &str) -> bool {
    let (head, tail) = match number.split_once('.') {
        Some((head, tail)) => (head, Some(tail)),
        None => (number, None),
    };
    !head.is_empty()
        && head.bytes().all(|b| b.is_ascii_digit())
        && tail.is_none_or(|frac| !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()))
}

/// Cello's per-fleet workflow name for a manifest binding. Injective on the
/// validated `WORKFLOW_*` shape, so unique bindings stay unique names; the
/// 64-character limit is enforced in validation, keeping this infallible.
fn workflow_config_name(binding: &str) -> String {
    binding.to_lowercase().replace('_', "-")
}

fn canonical(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn digest(canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    super::hex(hasher.finalize().as_slice())
}

fn str_array(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    })
}

/// Test helper: validation with only the AI capability flag.
#[cfg(test)]
pub fn validate_manifest_with_ai(
    manifest: &Value,
    edge_enforces_https: bool,
    sandbox_enabled: bool,
    ai_enabled: bool,
) -> Result<Validated, Refusal> {
    validate_manifest_with_capabilities(
        manifest,
        edge_enforces_https,
        sandbox_enabled,
        false,
        ai_enabled,
    )
}

/// Manifest validation with both the email and AI capabilities: email
/// accepts `emailProtocolVersion: 1` for sending when SMTP is configured;
/// AI accepts the `ai`/`workersAi` binding markers when `NOITE_AI_BASE_URL`
/// is configured. Inbound email receiving stays out of scope.
///
/// `edge_enforces_https` names a public edge that upgrades HTTP itself
/// (Caddy automatic HTTPS / tunnel in front of an https origin): with it,
/// `alwaysUseHttps: true` is accepted and the edge does the upgrade (the
/// worker's own upgrade never fires on edge-terminated traffic); without it
/// the manifest is refused instead of shipping a redirect loop.
pub fn validate_manifest_with_capabilities(
    manifest: &Value,
    edge_enforces_https: bool,
    sandbox_enabled: bool,
    email_enabled: bool,
    ai_enabled: bool,
) -> Result<Validated, Refusal> {
    let obj = manifest
        .as_object()
        .ok_or_else(|| Refusal::Malformed("manifest is required and must be an object".into()))?;
    let version = obj.get("version").and_then(Value::as_u64).ok_or_else(|| {
        Refusal::Malformed("invalid manifest shape: version must be a number".into())
    })?;
    if !SUPPORTED.contains(&version) {
        let message = if version > *SUPPORTED.last().unwrap_or(&0) {
            format!(
                "This Void platform does not support deploy manifest version {version}. \
                 Ask its administrator to upgrade the platform."
            )
        } else {
            "Unsupported deploy manifest version. Please update void.".to_string()
        };
        return Err(Refusal::Version(message));
    }
    let malformed = |detail: &str| Refusal::Malformed(format!("invalid manifest shape: {detail}"));

    if obj.contains_key("type")
        && !matches!(
            obj.get("type").and_then(Value::as_str),
            Some("void" | "spa" | "static" | "framework")
        )
    {
        return Err(malformed(
            "type must be one of void, spa, static, framework",
        ));
    }

    if obj.contains_key("storage") {
        return Err(Refusal::Malformed(
            "manifest storage (R2 creation preferences / location hints) is not supported on this platform".into(),
        ));
    }
    // The stock CLI emits `emailProtocolVersion: 1` for apps that declare
    // email support; sending works when the operator configured SMTP. With
    // email off the capability refusal is the honest answer. Inbound
    // receiving itself remains unsupported (the deployment carries no inbound
    // routing or handler runtime).
    if obj.contains_key("emailProtocolVersion") {
        if !email_enabled {
            return Err(Refusal::Capability {
                capability: "email",
                message: "This Void platform does not enable email.".into(),
            });
        }
        if obj.get("emailProtocolVersion").and_then(Value::as_u64) != Some(1) {
            return Err(malformed("emailProtocolVersion must be the number 1"));
        }
    }
    // `auth: true` only means the app imports `void/auth` (or uses a
    // provider); Void's no-config platform sign-in is served by the edge's
    // Noite ID dispatch headers (`__VOID_ACCESS_IDENTITY`), not email.
    let bindings = obj.get("bindings").and_then(Value::as_object);
    let binding_names = |key: &str| -> Vec<String> {
        bindings
            .and_then(|b| b.get(key))
            .and_then(str_array)
            .unwrap_or_default()
    };
    // AI: `bindings.ai: true` is the stock CLI's "this app uses void/ai"
    // marker; `bindings.workersAi` (manifest v10, from cloudflare.ai.binding)
    // names the synthetic env binding the wrapper injects. Both require the
    // operator's NOITE_AI_BASE_URL.
    let ai_binding_value = bindings.and_then(|b| b.get("ai"));
    let workers_ai_value = bindings.and_then(|b| b.get("workersAi"));
    match ai_binding_value {
        None | Some(Value::Bool(_)) => {}
        Some(Value::String(name)) if is_application_binding_name(name) => {}
        Some(Value::String(_)) => {
            return Err(malformed(
                "bindings.ai must be a boolean or a valid binding name string",
            ));
        }
        Some(_) => {
            return Err(malformed(
                "bindings.ai must be a boolean or a binding name string",
            ));
        }
    }
    if let Some(value) = workers_ai_value {
        if version < 10 {
            return Err(malformed(
                "invalid manifest shape: bindings.workersAi requires manifest version 10 or later",
            ));
        }
        let valid = value.as_str().is_some_and(is_application_binding_name);
        if !valid {
            return Err(malformed(
                "bindings.workersAi must be a binding name string",
            ));
        }
    }
    let ai_binding_name = workers_ai_value
        .and_then(Value::as_str)
        .or_else(|| ai_binding_value.and_then(Value::as_str));
    if (ai_binding_value == Some(&Value::Bool(true)) || ai_binding_name.is_some()) && !ai_enabled {
        let capability =
            if workers_ai_value.is_some() || ai_binding_value.is_some_and(Value::is_string) {
                "workersAi"
            } else {
                "ai"
            };
        return Err(Refusal::Capability {
            capability,
            message: "This Void platform does not enable Workers AI.".into(),
        });
    }
    if let Some(binding) = bindings.and_then(|b| b.get("versionMetadata")) {
        if version < 10 {
            return Err(malformed(
                "invalid manifest shape: bindings.versionMetadata requires manifest version 10 or later",
            ));
        }
        let Some(name) = binding
            .as_str()
            .filter(|name| is_application_binding_name(name))
        else {
            return Err(malformed(
                "invalid manifest shape: bindings.versionMetadata must be a valid binding name",
            ));
        };
        if obj
            .get("vars")
            .and_then(Value::as_object)
            .is_some_and(|vars| vars.contains_key(name))
        {
            return Err(malformed(&format!(
                "bindings.versionMetadata name {name:?} conflicts with vars.{name}"
            )));
        }
        if let Some(bindings_map) = bindings {
            for (key, value) in bindings_map {
                if key == "versionMetadata" {
                    continue;
                }
                let clashes = value.as_str() == Some(name)
                    || str_array(value).is_some_and(|names| names.iter().any(|n| n == name));
                if clashes {
                    return Err(malformed(&format!(
                        "bindings.versionMetadata name {name:?} conflicts with bindings.{key}"
                    )));
                }
            }
        }
    }
    if let Some(name) = ai_binding_name {
        if obj
            .get("vars")
            .and_then(Value::as_object)
            .is_some_and(|vars| vars.contains_key(name))
        {
            return Err(malformed(&format!(
                "bindings.workersAi name {name:?} conflicts with vars.{name}"
            )));
        }
        if let Some(bindings_map) = bindings {
            for (key, value) in bindings_map {
                if matches!(key.as_str(), "ai" | "workersAi" | "flagship") {
                    continue;
                }
                let clashes = value.as_str() == Some(name)
                    || str_array(value).is_some_and(|names| names.iter().any(|n| n == name));
                if clashes {
                    return Err(malformed(&format!(
                        "bindings.workersAi name {name:?} conflicts with bindings.{key}"
                    )));
                }
            }
        }
    }
    // Native Wrangler-shaped `send_email` bindings map onto Cello's
    // `send_email` binding with the cohosted proxy as delivery service. The
    // shape is validated here; binding names must be unique across the
    // manifest's other bindings and vars.
    if let Some(send_email) = obj.get("send_email") {
        let Some(entries) = send_email.as_array() else {
            return Err(malformed(
                "invalid manifest shape: send_email must be an array",
            ));
        };
        let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                return Err(malformed(&format!(
                    "invalid manifest shape: send_email[{index}] must be an object"
                )));
            };
            if let Some(key) = entry.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "name"
                        | "destination_address"
                        | "allowed_destination_addresses"
                        | "allowed_sender_addresses"
                        | "service"
                )
            }) {
                return Err(malformed(&format!(
                    "invalid manifest shape: send_email[{index}] declares `{key}`, which this platform does not support"
                )));
            }
            let Some(name) = entry
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| is_send_email_binding_name(name))
            else {
                return Err(malformed(&format!(
                    "invalid manifest shape: send_email[{index}].name must be a valid binding name"
                )));
            };
            if !names.insert(name.to_string()) {
                return Err(malformed(&format!(
                    "invalid manifest shape: duplicate send_email binding name {name:?}"
                )));
            }
            if obj
                .get("vars")
                .and_then(Value::as_object)
                .is_some_and(|vars| vars.contains_key(name))
            {
                return Err(malformed(&format!(
                    "send_email binding name {name:?} conflicts with vars.{name}"
                )));
            }
            if let Some(bindings_map) = bindings {
                for (key, value) in bindings_map {
                    if key == "flagship" {
                        continue;
                    }
                    let clashes = value.as_str() == Some(name)
                        || str_array(value).is_some_and(|names| names.iter().any(|n| n == name));
                    if clashes {
                        return Err(malformed(&format!(
                            "send_email binding name {name:?} conflicts with bindings.{key}"
                        )));
                    }
                }
            }
            if let Some(value) = entry.get("destination_address") {
                if !value
                    .as_str()
                    .is_some_and(|address| !address.trim().is_empty())
                {
                    return Err(malformed(&format!(
                        "invalid manifest shape: send_email[{index}].destination_address must be a non-empty string"
                    )));
                }
            }
            for field in ["allowed_destination_addresses", "allowed_sender_addresses"] {
                if let Some(value) = entry.get(field) {
                    let valid = value.as_array().is_some_and(|items| {
                        items
                            .iter()
                            .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
                    });
                    if !valid {
                        return Err(malformed(&format!(
                            "invalid manifest shape: send_email[{index}].{field} must be an array of non-empty strings"
                        )));
                    }
                }
            }
            if let Some(service) = entry.get("service") {
                if service.as_str() != Some(crate::void::void_deploy::PROXY_SCRIPT_NAME) {
                    return Err(malformed(&format!(
                        "invalid manifest shape: send_email[{index}].service is platform-owned"
                    )));
                }
            }
        }
    }
    // Cello OIDC token and federated credential bindings (top-level
    // `oidc_tokens` / `federated_credentials` arrays, Wrangler shape):
    // shape-checked here, passed through verbatim in `cello_config`
    // below — Cello 0.7+ is the enforcer and anything it cannot model
    // is refused here, never silently dropped. A `bindings.oidc_tokens`
    // or `bindings.federated_credentials` entry would vanish (the
    // translator only reads the top level), so those refuse too.
    validate_oidc_bindings(obj, bindings, version)?;
    if !binding_names("hyperdrive").is_empty() {
        return Err(Refusal::Malformed(
            "this Void app's migrations target Postgres/MySQL (the manifest has a `hyperdrive` binding and no D1), which Noite does not run; move the app to D1".into(),
        ));
    }
    if bindings.and_then(|b| b.get("browser")).is_some() {
        return Err(Refusal::Malformed(
            "Browser Run bindings are not supported on this platform".into(),
        ));
    }
    if bindings.and_then(|b| b.get("images")).is_some() {
        return Err(Refusal::Capability {
            capability: "images",
            message: "This Void platform does not enable Cloudflare Images.".into(),
        });
    }
    if bindings.and_then(|b| b.get("flagship")).is_some() {
        return Err(Refusal::Capability {
            capability: "flagship",
            message: "This Void platform does not enable feature flags.".into(),
        });
    }
    // Managed sandboxes (stack spec §14 slice 2): the stock CLI sends
    // `manifest.sandbox` (`controllerProtocol`, `bindingName`, `className`,
    // `containerName`, `image`). Accepted exactly when this install runs
    // the sandbox plane; otherwise the deploy fails instead of shipping
    // the app without its sandbox.
    let sandbox = validate_sandbox(obj, sandbox_enabled)?;
    // Workflows (v7+): validated exactly like upstream (`@void/deploy-core`
    // `validateDeployManifest`) — unique `WORKFLOW_*` bindings and classes
    // across every other binding — then checked against what Cello models.
    // Anything Cello cannot carry (settings) is refused here, never
    // silently dropped from the translated config.
    if let Some(workflows) = obj.get("workflows") {
        let entries_ok = workflows.as_array().is_some_and(|e| !e.is_empty());
        if version < 7 || !entries_ok || manifest_type(manifest) != "void" {
            return Err(Refusal::Malformed(
                "invalid manifest shape: workflows requires a Void Worker and at least one local definition on manifest version 7 or later".into(),
            ));
        }
        let entries = workflows.as_array().cloned().unwrap_or_default();
        // Every other binding or class name this deploy declares: a
        // workflow binding/class must be unique across all of them
        // (upstream `otherBindingNames`, plus durable classes).
        let mut names: std::collections::HashSet<String> = bindings
            .iter()
            .flat_map(|b| b.values())
            .filter_map(|v| v.as_array())
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if let Some(browser) = bindings
            .and_then(|b| b.get("browser"))
            .and_then(Value::as_str)
        {
            names.insert(browser.to_string());
        }
        if let Some(vars) = obj.get("vars").and_then(Value::as_object) {
            names.extend(vars.keys().cloned());
        }
        if let Some(queues) = obj.get("queues").and_then(Value::as_array) {
            for queue in queues {
                if let Some(name) = queue.get("bindingName").and_then(Value::as_str) {
                    names.insert(name.to_string());
                }
            }
        }
        if let Some(routes) = obj
            .get("websocket")
            .and_then(|w| w.get("routes"))
            .and_then(Value::as_array)
        {
            for route in routes {
                if let Some(name) = route
                    .get("bindingName")
                    .and_then(Value::as_str)
                    .or_else(|| route.get("className").and_then(Value::as_str))
                {
                    names.insert(name.to_string());
                }
            }
        }
        if let Some(name) = obj
            .get("live")
            .and_then(|l| l.get("bindingName"))
            .and_then(Value::as_str)
        {
            names.insert(name.to_string());
        }
        let mut classes: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(declared) = obj
            .get("durableObjects")
            .and_then(|d| d.get("bindings"))
            .and_then(Value::as_array)
        {
            for entry in declared {
                if let Some(name) = entry.get("bindingName").and_then(Value::as_str) {
                    names.insert(name.to_string());
                }
                if let Some(class) = entry.get("className").and_then(Value::as_str) {
                    classes.insert(class.to_string());
                }
            }
        }
        let mut declared_bindings = Vec::new();
        for entry in &entries {
            let keys_ok = entry.as_object().is_some_and(|o| {
                o.keys()
                    .all(|k| k == "bindingName" || k == "className" || k == "settings")
            });
            let binding = entry
                .get("bindingName")
                .and_then(Value::as_str)
                .filter(|b| is_workflow_binding(b));
            let settings_ok = entry
                .get("settings")
                .map(is_workflow_settings)
                .unwrap_or(true);
            let class = entry
                .get("className")
                .and_then(Value::as_str)
                .filter(|c| is_workflow_class(c));
            let fresh = binding.is_some_and(|b| !names.contains(b))
                && class.is_some_and(|c| !classes.contains(c));
            if !(keys_ok && binding.is_some() && settings_ok && class.is_some() && fresh) {
                return Err(Refusal::Malformed(
                    "invalid manifest shape: workflows must declare unique local Workflow bindings and classes".into(),
                ));
            }
            let binding = binding.unwrap_or_default().to_string();
            names.insert(binding.clone());
            classes.insert(class.unwrap_or_default().to_string());
            declared_bindings.push(binding);
        }
        for (entry, binding) in entries.iter().zip(declared_bindings.iter()) {
            if entry
                .get("settings")
                .and_then(Value::as_object)
                .is_some_and(|s| !s.is_empty())
            {
                return Err(Refusal::Malformed(
                    "workflow settings (schedules, limits, retention, jurisdiction) are not supported on this platform; declare the workflow without settings".into(),
                ));
            }
            if workflow_config_name(binding).len() > 64 {
                return Err(Refusal::Malformed(format!(
                    "workflow binding {binding:?} derives a config name longer than 64 characters; shorten the binding"
                )));
            }
        }
    }
    // Workerless deploys (`void deploy --dir`, `--spa`, `type: static/spa`):
    // the asset manifest alone finalizes into a static target. Anything
    // that needs a Worker is refused instead of deploying a site without
    // it (silent drops are what both contracts forbid).
    if matches!(manifest_type(manifest), "static" | "spa") {
        for key in [
            "durableObjects",
            "websocket",
            "live",
            "migrations",
            "sandbox",
            "send_email",
            "oidc_tokens",
            "federated_credentials",
        ] {
            if obj.contains_key(key) {
                return Err(Refusal::Malformed(format!(
                    "manifest declares `{key}`, which needs a Worker; static/spa deployments carry none"
                )));
            }
        }
        for key in ["queues", "schedules"] {
            if obj
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                return Err(Refusal::Malformed(format!(
                    "manifest declares `{key}`, which needs a Worker; static/spa deployments carry none"
                )));
            }
        }
        if obj
            .get("vars")
            .and_then(Value::as_object)
            .is_some_and(|v| !v.is_empty())
        {
            return Err(Refusal::Malformed(
                "manifest declares `vars`, which need a Worker; static/spa deployments carry none"
                    .into(),
            ));
        }
        for key in ["d1", "kv", "r2", "hyperdrive"] {
            if !binding_names(key).is_empty() {
                return Err(Refusal::Malformed(format!(
                    "manifest declares a `{key}` binding, which needs a Worker; static/spa deployments carry none"
                )));
            }
        }
        for key in ["redirectRules", "headerRules", "fallbackRules"] {
            if obj
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                return Err(Refusal::Malformed(format!(
                    "manifest declares `{key}`, which needs a Worker; static/spa deployments carry none"
                )));
            }
        }
        // `assetConfig.not_found_handling` and `html_handling` translate
        // key-for-key into the workerless assets block below; anything that
        // needs a Worker (`run_worker_first`) is refused instead of
        // deploying a site without it.
        if let Some(edge) = obj.get("assetConfig").and_then(Value::as_object) {
            if edge.contains_key("run_worker_first") {
                return Err(Refusal::Malformed(
                    "manifest declares `assetConfig.run_worker_first`, which needs a Worker; static/spa deployments carry none"
                        .into(),
                ));
            }
        }
    }
    if obj.get("migrationMode").and_then(Value::as_str) == Some("skip") {
        return Err(Refusal::Malformed(
            "--skip-migrations is not supported on this platform".into(),
        ));
    }
    if obj.get("database").and_then(|d| d.get("readReplication")) == Some(&Value::Bool(true)) {
        return Err(Refusal::Malformed(
            "D1 read replication is not supported on this platform".into(),
        ));
    }
    if obj
        .get("durableObjects")
        .and_then(|d| d.get("runtime"))
        .is_some()
    {
        return Err(malformed(
            "durableObjects.runtime is reserved for the platform",
        ));
    }
    if let Some(dialect) = obj
        .get("migrations")
        .and_then(|m| m.get("dialect"))
        .and_then(Value::as_str)
    {
        if dialect != "sqlite" {
            return Err(Refusal::Malformed(format!(
                "this Void app targets {dialect} (the manifest has a non-sqlite migrations dialect), which Noite does not run; move the app to D1"
            )));
        }
    }

    validate_edge(obj, edge_enforces_https)?;

    let mut deferred_edge = Vec::new();
    for key in [
        "revalidate",
        "revalidateQueryAllowlist",
        "pathRevalidate",
        "pages",
        "prerender",
        "headerRules",
        "redirectRules",
        "fallbackRules",
        "hashedAssetsPrefix",
        "alwaysUseHttps",
    ] {
        if obj.contains_key(key) {
            deferred_edge.push(key.to_string());
        }
    }
    // `assetConfig` is not deferred: its two known keys translate into the
    // Cello assets block in `cello_config` below (same vocabulary, same
    // meaning). Anything else in it is refused above, so the block below
    // copies only validated keys.
    if obj.contains_key("assetConfig") {
        deferred_edge.push("assetConfig(translated)".to_string());
    }

    // `limits.cpuMs` becomes Cello `limits.cpu_ms` (whole milliseconds,
    // 1..=300000 — the workerd 5-minute ceiling) and `limits.subRequests`
    // becomes Cello `limits.subrequests` (positive integer up to
    // 4294967295). Both are shape-checked here; anything else in `limits`
    // would die at activation, so refuse it loudly.
    if let Some(limits) = obj.get("limits") {
        let limits_obj = limits.as_object().ok_or_else(|| {
            Refusal::Malformed("invalid manifest shape: limits must be an object".into())
        })?;
        for key in limits_obj.keys() {
            match key.as_str() {
                "cpuMs" => {}
                "subRequests" => {
                    if version < 10 {
                        return Err(Refusal::Malformed(
                            "invalid manifest shape: limits.subRequests requires manifest version 10 or later"
                                .into(),
                        ));
                    }
                    let valid = limits_obj
                        .get("subRequests")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| (1..=u64::from(u32::MAX)).contains(&n));
                    if !valid {
                        return Err(Refusal::Malformed(
                            "invalid manifest shape: limits.subRequests must be a positive integer up to 4294967295"
                                .into(),
                        ));
                    }
                }
                other => {
                    return Err(Refusal::Malformed(format!(
                        "manifest limits.{other} is not supported on this platform"
                    )));
                }
            }
        }
        if let Some(cpu_ms) = limits_obj.get("cpuMs") {
            let valid = cpu_ms.as_u64().is_some_and(|n| (1..=300_000).contains(&n));
            if !valid {
                return Err(Refusal::Malformed(
                    "invalid manifest shape: limits.cpuMs must be whole milliseconds from 1 to 300000".into(),
                ));
            }
        }
    }
    // Manifest v10 Worker settings: `placement` is validated against the
    // stock shape and accepted as a no-op. This platform runs each app in
    // one fleet on one host, so Smart Placement has no placement decision
    // to make; the binding and execution semantics are identical to `off`.
    if let Some(placement) = obj.get("placement") {
        if version < 10 {
            return Err(malformed(
                "invalid manifest shape: placement requires manifest version 10 or later",
            ));
        }
        let shape_ok = placement.as_object().is_some_and(|p| {
            p.get("mode")
                .and_then(Value::as_str)
                .is_some_and(|mode| matches!(mode, "smart" | "off"))
                && p.keys().all(|key| key == "mode" || key == "hint")
                && p.get("hint").is_none_or(Value::is_string)
        });
        if !shape_ok {
            return Err(malformed(
                "invalid manifest shape: placement must be { mode: \"smart\" | \"off\", hint?: string }",
            ));
        }
    }

    let canonical_json = canonical(manifest);
    Ok(Validated {
        manifest: manifest.clone(),
        artifact_digest: digest(&canonical_json),
        sandbox,
        deferred_edge,
    })
}

/// Validate `manifest.sandbox` (stack spec §14 slice 2). `None` when the
/// manifest declares no sandbox. A present declaration is accepted exactly
/// when the sandbox plane is enabled; otherwise the deploy fails with the
/// platform-capability 501 instead of shipping the app without its
/// sandbox. The returned declaration is normalized: the CLI default image
/// becomes [`SandboxImage::RunnerDefault`], a digest-pinned registry ref
/// passes through for the existing staging vetting, and anything else is
/// refused.
///
/// Fail-closed notes: an unknown `controllerProtocol` refuses (newer than
/// us names the platform upgrade, anything else names the CLI upgrade);
/// the binding must not be the runner-owned `__VOID_SANDBOX` and must not
/// collide with any other binding, var, or workflow the manifest declares;
/// an unknown key refuses (it could be a capability this platform cannot
/// honour); `instanceType` is dropped when it names a known size (the
/// controller runs the install default, exactly like the git-built path's
/// `map_entry`) and refused otherwise.
fn validate_sandbox(
    obj: &serde_json::Map<String, Value>,
    sandbox_enabled: bool,
) -> Result<Option<ValidatedSandbox>, Refusal> {
    let Some(declared) = obj.get("sandbox") else {
        return Ok(None);
    };
    if !sandbox_enabled {
        return Err(Refusal::Capability {
            capability: "sandbox",
            message: "This Void platform does not enable sandboxes.".into(),
        });
    }
    let malformed = |detail: String| Refusal::Malformed(detail);
    let shape = declared
        .as_object()
        .ok_or_else(|| malformed("invalid manifest shape: sandbox must be an object".into()))?;
    // Unknown protocol refuses, mirroring the manifest-version negotiation
    // above: a newer controllerProtocol names the platform upgrade,
    // anything else (older, missing, mistyped) names the CLI upgrade.
    match shape.get("controllerProtocol").and_then(Value::as_u64) {
        Some(SUPPORTED_SANDBOX_PROTOCOL) => {}
        Some(other) if other > SUPPORTED_SANDBOX_PROTOCOL => {
            return Err(malformed(format!(
                "unsupported sandbox controllerProtocol {other} (this platform speaks {SUPPORTED_SANDBOX_PROTOCOL}); ask its administrator to upgrade the platform"
            )));
        }
        _ => {
            return Err(malformed(format!(
                "invalid manifest shape: sandbox.controllerProtocol must be the number {SUPPORTED_SANDBOX_PROTOCOL}; update void and deploy again"
            )));
        }
    }
    for key in shape.keys() {
        if !matches!(
            key.as_str(),
            "controllerProtocol"
                | "bindingName"
                | "className"
                | "containerName"
                | "image"
                | "instanceType"
        ) {
            return Err(malformed(format!(
                "manifest sandbox.{key} is not supported on this platform"
            )));
        }
    }
    let name = |key: &str| -> Result<&str, Refusal> {
        shape
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                malformed(format!(
                    "invalid manifest shape: sandbox.{key} must be a non-empty string"
                ))
            })
    };
    let binding = name("bindingName")?;
    let class = name("className")?;
    let container = name("containerName")?;
    // Worker binding and class names (letters, digits, `_`, leading
    // letter/`_`) and lowercase container names: anything else never
    // survives the deploy, so refuse it here with the rule attached.
    let is_binding_name = |s: &str, limit: usize| {
        s.len() <= limit
            && s.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if !is_binding_name(binding, 64) {
        return Err(malformed(
            "invalid manifest shape: sandbox.bindingName must start with a letter or `_` and hold only letters, digits and `_` (at most 64)".into(),
        ));
    }
    if !is_binding_name(class, 127) {
        return Err(malformed(
            "invalid manifest shape: sandbox.className must start with a letter or `_` and hold only letters, digits and `_` (at most 127)".into(),
        ));
    }
    if container.len() > 63
        || !container
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(malformed(
            "invalid manifest shape: sandbox.containerName must hold only lowercase letters, digits and `-` (at most 63)".into(),
        ));
    }
    // The runner-owned injection: a tenant binding under that name would
    // alias the controller's pointer, so it fails the deploy like the
    // script-name reservation in `void_sandbox`.
    if binding == crate::sandbox::void_sandbox::SANDBOX_BINDING {
        return Err(malformed(format!(
            "manifest sandbox.bindingName {binding:?} is reserved for the platform"
        )));
    }
    // Every other name this deploy binds into the worker's env: the
    // sandbox binding must not alias one, and its class must not alias a
    // declared Durable Object class (their migrations would collide).
    let bindings = obj.get("bindings").and_then(Value::as_object);
    let str_list = |key: &str| -> Vec<String> {
        bindings
            .and_then(|b| b.get(key))
            .and_then(str_array)
            .unwrap_or_default()
    };
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    for key in ["d1", "kv", "r2", "hyperdrive"] {
        taken.extend(str_list(key));
    }
    if let Some(browser) = bindings
        .and_then(|b| b.get("browser"))
        .and_then(Value::as_str)
    {
        taken.insert(browser.to_string());
    }
    if let Some(vars) = obj.get("vars").and_then(Value::as_object) {
        taken.extend(vars.keys().cloned());
    }
    let mut classes: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(declared_do) = obj
        .get("durableObjects")
        .and_then(|d| d.get("bindings"))
        .and_then(Value::as_array)
    {
        for entry in declared_do {
            if let Some(name) = entry.get("bindingName").and_then(Value::as_str) {
                taken.insert(name.to_string());
            }
            if let Some(class) = entry.get("className").and_then(Value::as_str) {
                classes.insert(class.to_string());
            }
        }
    }
    if let Some(ws) = obj.get("websocket") {
        for route in ws
            .get("routes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            // The CLI omits `bindingName` on websocket routes (see
            // `cello_config`): the class doubles as the binding name.
            if let Some(class) = route.get("className").and_then(Value::as_str) {
                taken.insert(
                    route
                        .get("bindingName")
                        .and_then(Value::as_str)
                        .unwrap_or(class)
                        .to_string(),
                );
                classes.insert(class.to_string());
            }
        }
        if let Some(list) = ws.get("classes").and_then(str_array) {
            classes.extend(list);
        }
    }
    if let Some(live) = obj.get("live") {
        if let Some(name) = live.get("bindingName").and_then(Value::as_str) {
            taken.insert(name.to_string());
        }
        if let Some(class) = live.get("className").and_then(Value::as_str) {
            classes.insert(class.to_string());
        }
        if let Some(list) = live.get("classes").and_then(str_array) {
            classes.extend(list);
        }
    }
    if taken.contains(binding) {
        return Err(malformed(format!(
            "manifest sandbox.bindingName {binding:?} collides with another binding or var this deploy declares"
        )));
    }
    if classes.contains(class) {
        return Err(malformed(format!(
            "manifest sandbox.className {class:?} collides with another Durable Object class this deploy declares"
        )));
    }
    if let Some(instance_type) = shape.get("instanceType") {
        let known = instance_type.as_str().is_some_and(|t| {
            matches!(
                t,
                "lite" | "basic" | "standard-1" | "standard-2" | "standard-3" | "standard-4"
            )
        });
        if !known {
            return Err(malformed(
                "invalid manifest shape: sandbox.instanceType must be one of lite, basic, standard-1, standard-2, standard-3, standard-4".into(),
            ));
        }
        // Dropped: the controller runs the install default, exactly like
        // the git-built path's `map_entry`.
    }
    let image = name("image")?;
    let image = if image == SANDBOX_DEFAULT_PLATFORM_IMAGE {
        // The CLI default: Cloudflare's managed-image shorthand, which no
        // engine outside Cloudflare can pull. The runner builds its pinned
        // default recipe instead (never the CLI package's Dockerfile path,
        // which names a file on the developer's machine).
        SandboxImage::RunnerDefault
    } else if let Some(reference) = as_pinned_registry_ref(image) {
        SandboxImage::Registry(reference.to_string())
    } else if looks_like_registry_ref(image) {
        // A registry ref that is not digest-pinned (a tag, a bare name, a
        // bad digest): the staging vetting would refuse it, so refuse it
        // here with the rule attached.
        return Err(malformed(format!(
            "manifest sandbox.image {image:?} is not a digest-pinned registry image (name@sha256:<64 hex>); set sandbox.platformImage to one, or leave the platform default"
        )));
    } else if is_local_sandbox_image(image) {
        // A local Dockerfile path can never be honoured from an upload
        // (the bytes are not in the bundle); only the CLI default above
        // substitutes, everything else is refused.
        return Err(malformed(
            "manifest sandbox.image names a local Dockerfile, which `void deploy` cannot ship; set sandbox.platformImage to a digest-pinned registry image instead".into(),
        ));
    } else {
        return Err(malformed(format!(
            "manifest sandbox.image {image:?} is not a digest-pinned registry image (name@sha256:<64 hex>); set sandbox.platformImage to one, or leave the platform default"
        )));
    };
    Ok(Some(ValidatedSandbox {
        binding: binding.to_string(),
        class: class.to_string(),
        container: container.to_string(),
        protocol: SUPPORTED_SANDBOX_PROTOCOL,
        image,
    }))
}

/// The CLI's local-image shapes (`resolveSandboxConfig`): an absolute
/// path, an explicitly relative one, or anything naming a Dockerfile. Only
/// consulted for non-registry shapes (see [`looks_like_registry_ref`]): a
/// digest-pinned registry repo may itself contain "dockerfile".
fn is_local_sandbox_image(image: &str) -> bool {
    image.starts_with('/')
        || image.starts_with("./")
        || image.starts_with("../")
        || image.to_lowercase().contains("dockerfile")
}

/// Docker's registry test: the first path component holds `.`/`:` (or is
/// `localhost`), or the ref carries `@`. Such an image names a registry
/// and must arrive digest-pinned; anything else shaped is a local path.
fn looks_like_registry_ref(image: &str) -> bool {
    if image.contains('@') {
        return true;
    }
    let first = image.split('/').next().unwrap_or("");
    first.contains('.') || first.contains(':') || first == "localhost"
}

/// A digest-pinned registry ref (`name@sha256:` plus 64 lowercase hex)
/// with a tight registry-name shape: Void's own pin shape, and the only
/// registry shape the staging vetting accepts. The name carries no tag (a
/// tag beside a digest defeats the pin), no uppercase, no whitespace, and
/// no empty, dot-dot, or separator-framed segments.
fn as_pinned_registry_ref(image: &str) -> Option<&str> {
    let (name, digest) = image.rsplit_once("@sha256:")?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    if name.is_empty() || name.len() > 255 || name.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if name.bytes().any(|b| {
        !(b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    }) {
        return None;
    }
    if name.split('/').any(|s| {
        let framed = |c: char| matches!(c, '.' | '-' | '_');
        s.is_empty() || s == "." || s == ".." || s.starts_with(framed) || s.ends_with(framed)
    }) {
        return None;
    }
    Some(image)
}

/// Header rules ride the same per-request dispatch as the routing lists,
/// so they share the 2000-entry per-list bound.
const MAX_HEADER_RULES: usize = 2000;
/// Header pairs inside one rule: each is set on every matching response.
const MAX_HEADERS_PER_RULE: usize = 100;

/// Token check mirroring RFC 9110 §5.1: the wrapper's `headers.set` throws
/// on anything else and would 500 every matching response.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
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

/// Visible ASCII plus obs-text, no CTLs: `headers.set` throws on `\r`, `\n`
/// and `\0` (and browsers reject the rest), so refuse at deploy instead of
/// 500ing the response.
fn is_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

/// Literal-hostname check mirroring `@void/deploy-core`'s
/// `LITERAL_HOSTNAME_REGEX` (`^([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+[a-z]{2,}$`):
/// a scheme, port, path or wildcard never reaches the edge matcher.
fn is_literal_hostname(host: &str) -> bool {
    let mut labels = host.split('.');
    let mut count = 0;
    let mut last = "";
    for label in labels.by_ref() {
        if label.is_empty()
            || label.len() > 63
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || label.starts_with('-')
            || label.ends_with('-')
        {
            return false;
        }
        last = label;
        count += 1;
    }
    count >= 2 && last.len() >= 2 && last.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Shape validation for one routing-rules list, with the stock CLI's own
/// sentences (`@void/deploy-core` `validateRoutingRules`). `host` rules are
/// accepted: the uploaded worker bundle evaluates them itself (the stock
/// build compiles edge rules into the worker and this platform routes every
/// request worker-first), so a host-scoped rule is served, not dropped.
fn validate_routing_rules(list: &Value, kind: &str) -> Result<(), Refusal> {
    let malformed = |detail: String| Refusal::Malformed(detail);
    let Some(rules) = list.as_array() else {
        return Err(malformed(format!(
            "invalid manifest shape: {kind} must be an array"
        )));
    };
    if rules.len() > 2000 {
        return Err(malformed(format!(
            "invalid manifest shape: {kind} has {} entries, exceeds the 2000 per-list limit",
            rules.len()
        )));
    }
    let rewrites_only = kind == "fallbackRules";
    for rule in rules {
        let Some(rule) = rule.as_object() else {
            return Err(malformed(format!(
                "invalid manifest shape: {kind} entries must be objects"
            )));
        };
        let (Some(source), Some(destination), Some(status)) = (
            rule.get("source").and_then(Value::as_str),
            rule.get("destination").and_then(Value::as_str),
            rule.get("status").and_then(Value::as_u64),
        ) else {
            return Err(malformed(format!(
                "invalid manifest shape: {kind} entries must have string source, string destination, and numeric status"
            )));
        };
        let source_ref = serde_json::to_string(&source).unwrap_or_default();
        if rewrites_only && status != 200 {
            return Err(malformed(format!(
                "invalid manifest shape: {kind} entry {source_ref} status must be 200 (fallbacks are rewrites only)"
            )));
        }
        if !rewrites_only && ![200, 301, 302, 303, 307, 308].contains(&status) {
            return Err(malformed(format!(
                "invalid manifest shape: {kind} entry {source_ref} status must be one of 200, 301, 302, 303, 307, 308 (200 = rewrite, 3xx = redirect)"
            )));
        }
        if status == 200 {
            let condition = if rewrites_only {
                ""
            } else {
                " when status is 200"
            };
            if destination.contains('?') {
                return Err(malformed(format!(
                    "invalid manifest shape: {kind} entry {source_ref} destination must not contain a query string{condition}"
                )));
            }
            if !destination.starts_with('/') {
                return Err(malformed(format!(
                    "invalid manifest shape: {kind} entry {source_ref} destination must be path-absolute (start with \"/\"){condition}"
                )));
            }
            if destination.starts_with("//") {
                return Err(malformed(format!(
                    "invalid manifest shape: {kind} entry {source_ref} destination must not start with \"//\" (protocol-relative URLs parse cross-origin; use a single-slash path-absolute destination)"
                )));
            }
        }
        if let Some(host) = rule.get("host") {
            let Some(host) = host.as_str() else {
                return Err(malformed(format!(
                    "invalid manifest shape: {kind} entry {source_ref} host must be a string"
                )));
            };
            if !is_literal_hostname(&host.to_lowercase()) {
                return Err(malformed(format!(
                    "invalid manifest shape: {kind} entry {source_ref} host must be a literal hostname (e.g. \"www.example.com\"; no scheme, port, path, or wildcards): {}",
                    serde_json::to_string(&host).unwrap_or_default()
                )));
            }
        }
    }
    Ok(())
}

/// Edge-field shapes, with the stock CLI's own sentences. Redirect, header
/// and fallback rules ride in the uploaded worker bundle (the stock build
/// compiles them into the worker; every request reaches the worker first),
/// `assetConfig` translates into the Cello assets block, and timed ISR
/// (`revalidate`, `pathRevalidate`, `pages[].revalidate`) is enforced by
/// the app worker against its ISR KV namespace. `alwaysUseHttps: true`
/// cannot be honoured — Cello terminates no TLS, and the worker's own
/// upgrade would loop on plain-HTTP serving — so it fails the deploy
/// instead of shipping an app that redirects to an https the fleet never
/// serves.
fn validate_edge(
    obj: &serde_json::Map<String, Value>,
    edge_enforces_https: bool,
) -> Result<(), Refusal> {
    let malformed = |detail: &str| Refusal::Malformed(format!("invalid manifest shape: {detail}"));
    for key in [
        "workerMain",
        "compatibilityDate",
        "hashedAssetsPrefix",
        "framework",
    ] {
        if obj.get(key).is_some_and(|v| !v.is_string()) {
            return Err(malformed(&format!("{key} must be a string")));
        }
    }
    if let Some(value) = obj.get("compatibilityDate").and_then(Value::as_str) {
        let today = chrono::Utc::now().date_naive();
        validate_compat_date(value, today).map_err(|detail| malformed(&detail))?;
    }
    for (key, kind) in [
        ("redirectRules", "redirectRules"),
        ("fallbackRules", "fallbackRules"),
    ] {
        if let Some(list) = obj.get(key) {
            validate_routing_rules(list, kind)?;
        }
    }
    if let Some(rules) = obj.get("headerRules") {
        let Some(rules) = rules.as_array() else {
            return Err(malformed("headerRules must be an array"));
        };
        // The wrapper checks every header rule on every request, so the
        // list and the pairs per rule are bounded like the routing lists
        // (upstream leaves them unbounded; the dispatch pays per rule).
        if rules.len() > MAX_HEADER_RULES {
            return Err(malformed(&format!(
                "headerRules has {} entries, exceeds the {MAX_HEADER_RULES} per-list limit",
                rules.len()
            )));
        }
        for rule in rules {
            let Some(rule) = rule.as_object() else {
                return Err(malformed("headerRules entries must be objects"));
            };
            if rule.get("pattern").and_then(Value::as_str).is_none() {
                return Err(malformed("headerRules entries must have a string pattern"));
            }
            let Some(headers) = rule.get("headers").and_then(Value::as_array) else {
                return Err(malformed("headerRules entries must have a headers array"));
            };
            if headers.len() > MAX_HEADERS_PER_RULE {
                return Err(malformed(&format!(
                    "headerRules entry has {} headers, exceeds the {MAX_HEADERS_PER_RULE} per-rule limit",
                    headers.len()
                )));
            }
            for pair in headers {
                let mut parts = pair.as_array().map(|pair| pair.iter());
                let pair_ok = parts.as_mut().is_some_and(|parts| {
                    matches!(
                        (parts.next(), parts.next(), parts.next()),
                        (Some(Value::String(_)), Some(Value::String(_)), None)
                    )
                });
                if !pair_ok {
                    return Err(malformed(
                        "headerRules headers entries must be [name, value] string pairs",
                    ));
                }
                let pair = pair.as_array().expect("checked above");
                let (name, value) = (
                    pair[0].as_str().expect("checked above"),
                    pair[1].as_str().expect("checked above"),
                );
                // A malformed name or value would throw in `headers.set`
                // and 500 every matching response, so refuse it at deploy.
                if !is_header_name(name) {
                    return Err(malformed(&format!(
                        "headerRules headers entry {} is not a valid header name",
                        serde_json::to_string(&name).unwrap_or_default()
                    )));
                }
                if !is_header_value(value) {
                    return Err(malformed(&format!(
                        "headerRules headers entry {} has an invalid header value",
                        serde_json::to_string(&name).unwrap_or_default()
                    )));
                }
            }
        }
    }
    if let Some(asset_config) = obj.get("assetConfig") {
        let Some(asset_config) = asset_config.as_object() else {
            return Err(malformed("assetConfig must be an object"));
        };
        for (key, value) in asset_config {
            match key.as_str() {
                "not_found_handling" => {
                    let ok = value.as_str().is_some_and(|v| {
                        ["none", "single-page-application", "404-page"].contains(&v)
                    });
                    if !ok {
                        return Err(malformed("assetConfig.not_found_handling must be one of none, single-page-application, 404-page"));
                    }
                }
                "html_handling" => {
                    let ok = value.as_str().is_some_and(|v| {
                        [
                            "auto-trailing-slash",
                            "force-trailing-slash",
                            "drop-trailing-slash",
                            "none",
                        ]
                        .contains(&v)
                    });
                    if !ok {
                        return Err(malformed("assetConfig.html_handling must be one of auto-trailing-slash, force-trailing-slash, drop-trailing-slash, none"));
                    }
                }
                "run_worker_first" => {
                    // The stock CLI computes this from the app (worker-first
                    // `["/**"]` for SSR/page apps, narrower API/internal
                    // lists otherwise, `true` for worker-only static
                    // deploys). Cello takes the same shapes, so it passes
                    // through in `cello_config` when no wrapper is staged;
                    // under the wrapper `run_worker_first` is forced `["/**"]`.
                    let ok = value.as_bool().is_some()
                        || value.as_array().is_some_and(|items| {
                            items.len() <= 100
                                && items
                                    .iter()
                                    .all(|item| item.as_str().is_some_and(|s| !s.is_empty()))
                        });
                    if !ok {
                        return Err(malformed(
                            "assetConfig.run_worker_first must be a boolean or an array of up to 100 non-empty route patterns",
                        ));
                    }
                }
                // Cello's assets block takes only directory, binding,
                // html_handling, not_found_handling and run_worker_first:
                // any other key stops the deployment, so it fails here
                // with the field named instead of vanishing below.
                _ => {
                    return Err(Refusal::Malformed(format!(
                        "assetConfig.{key} is not supported on this platform (supported: not_found_handling, html_handling, run_worker_first)"
                    )));
                }
            }
        }
    }
    if let Some(https) = obj.get("alwaysUseHttps") {
        if !https.is_boolean() {
            return Err(malformed("alwaysUseHttps must be a boolean"));
        }
        if https == &Value::Bool(true) && !edge_enforces_https {
            return Err(Refusal::Malformed(
                "alwaysUseHttps is not supported on this platform (Cello terminates no TLS and this install serves plain HTTP; the worker's own upgrade would loop). Terminate TLS in front of the runner or leave it off."
                    .into(),
            ));
        }
    }
    if let Some(revalidate) = obj.get("revalidate") {
        let ok = revalidate.as_u64().is_some()
            || revalidate
                .as_object()
                .is_some_and(|map| map.values().all(|v| v.as_u64().is_some()));
        if !ok {
            if revalidate.is_object() {
                return Err(malformed("revalidate values must be numbers"));
            }
            return Err(malformed("revalidate must be a number or object"));
        }
    }
    if let Some(path_revalidate) = obj.get("pathRevalidate") {
        let Some(map) = path_revalidate.as_object() else {
            return Err(malformed("pathRevalidate must be an object"));
        };
        for (pathname, value) in map {
            if value.as_u64().is_none() {
                return Err(malformed(&format!(
                    "pathRevalidate.{pathname} must be a number"
                )));
            }
        }
    }
    if let Some(pages) = obj.get("pages") {
        let Some(pages) = pages.as_array() else {
            return Err(malformed("pages must be an array"));
        };
        if pages.len() > 5000 {
            return Err(malformed(&format!(
                "pages has {} entries, exceeds the 5000 entry limit",
                pages.len()
            )));
        }
        for entry in pages {
            let Some(entry) = entry.as_object() else {
                return Err(malformed("each pages entry must be an object"));
            };
            if entry
                .get("pattern")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(malformed("pages entry pattern must be a string"));
            }
            if entry
                .get("revalidate")
                .is_some_and(|v| v.as_u64().is_none())
            {
                return Err(malformed("pages entry revalidate must be a number"));
            }
        }
    }
    if let Some(prerender) = obj.get("prerender") {
        if prerender
            .as_array()
            .is_none_or(|items| items.iter().any(|item| !item.is_string()))
        {
            return Err(malformed("prerender must be an array of strings"));
        }
    }
    Ok(())
}

/// Build the `dist/ssr/wrangler.json` the stock pipeline consumes, from a
/// validated manifest. Binding *names* come from the manifest; resource
/// identity is bucket-scoped by Cello per app fleet, except R2 bucket names
/// which are slug-prefixed (globally addressed). `entry` is the boot
/// module the deploy handler resolved (`workerMain` or the Void default):
/// the config and the entry check agree on it.
///
/// `version` supplies the deployment identity for a manifest
/// `bindings.versionMetadata` binding. Production always passes it; the
/// test-only [`cello_config`] wrapper covers manifests without one.
pub fn cello_config_with_version(
    slug: &str,
    validated: &Validated,
    entry: &str,
    version: Option<&VersionMetadata<'_>>,
) -> Value {
    let manifest = &validated.manifest;
    let bindings = manifest.get("bindings").and_then(Value::as_object);
    let names = |key: &str| -> Vec<String> {
        bindings
            .and_then(|b| b.get(key))
            .and_then(|v| {
                v.as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|i| i.as_str().map(str::to_string))
                        .collect()
                })
            })
            .unwrap_or_default()
    };
    let slug_scope = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();

    let d1: Vec<Value> = names("d1")
        .iter()
        .map(|b| serde_json::json!({ "binding": b, "database_name": b.to_lowercase() }))
        .collect();
    let kv: Vec<Value> = names("kv")
        .iter()
        .map(|b| serde_json::json!({ "binding": b, "id": b }))
        .collect();
    let r2: Vec<Value> = names("r2")
        .iter()
        .map(|b| {
            serde_json::json!({ "binding": b, "bucket_name": format!("{slug_scope}-{name}", name = b.to_lowercase()) })
        })
        .collect();

    // Durable Objects: websocket + live + declared classes, one v1 tag.
    let mut do_bindings: Vec<Value> = Vec::new();
    let mut do_classes: Vec<String> = Vec::new();
    if let Some(ws) = manifest.get("websocket") {
        for route in ws
            .get("routes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            // The CLI omits `bindingName` on websocket routes (it sends
            // {pattern, filePath, className, mode, hasAuthGate}); upstream
            // treats the className as the binding name then
            // (deploy-core `bindingName ?? className`), so do we.
            let Some(class) = route.get("className").and_then(Value::as_str) else {
                continue;
            };
            let binding = route
                .get("bindingName")
                .and_then(Value::as_str)
                .unwrap_or(class);
            do_bindings.push(serde_json::json!({ "name": binding, "class_name": class }));
        }
        for class in ws.get("classes").and_then(str_array).unwrap_or_default() {
            if !do_classes.contains(&class) {
                do_classes.push(class);
            }
        }
    }
    if let Some(live) = manifest.get("live") {
        let entry = (
            live.get("className").and_then(Value::as_str),
            live.get("bindingName").and_then(Value::as_str),
        );
        if let (Some(class), Some(binding)) = entry {
            do_bindings.push(serde_json::json!({ "name": binding, "class_name": class }));
            for class in live.get("classes").and_then(str_array).unwrap_or_default() {
                if !do_classes.contains(&class) {
                    do_classes.push(class);
                }
            }
        }
    }
    if let Some(declared) = manifest
        .get("durableObjects")
        .and_then(|d| d.get("bindings"))
        .and_then(Value::as_array)
    {
        for entry in declared {
            let (Some(binding), Some(class)) = (
                entry.get("bindingName").and_then(Value::as_str),
                entry.get("className").and_then(Value::as_str),
            ) else {
                continue;
            };
            do_bindings.push(serde_json::json!({ "name": binding, "class_name": class }));
            if !do_classes.contains(&class.to_string()) {
                do_classes.push(class.to_string());
            }
        }
    }

    // A validated sandbox declaration synthesizes the app side of the
    // managed sandbox (stack spec §14 slice 2): the app's own Durable Object
    // binding plus its class in the migration set — the same entries a
    // git-built config carries, so `take_sandbox_entry` and the controller
    // staging below see one shape from both paths. Collisions were refused
    // in validation, so these pushes cannot alias another declaration.
    if let Some(sb) = validated.sandbox.as_ref() {
        do_bindings.push(serde_json::json!({ "name": sb.binding, "class_name": sb.class }));
        do_classes.push(sb.class.clone());
    }

    // Queues and cron.
    let mut producers = Vec::new();
    let mut consumers = Vec::new();
    if let Some(queues) = manifest.get("queues").and_then(Value::as_array) {
        for queue in queues {
            let (Some(name), Some(binding)) = (
                queue.get("name").and_then(Value::as_str),
                queue.get("bindingName").and_then(Value::as_str),
            ) else {
                continue;
            };
            producers.push(serde_json::json!({ "binding": binding, "queue": name }));
            consumers.push(serde_json::json!({ "queue": name }));
        }
    }
    let crons: Vec<Value> = manifest
        .get("schedules")
        .and_then(Value::as_array)
        .map(|schedules| {
            schedules
                .iter()
                .filter_map(|s| s.get("cron").and_then(Value::as_str))
                .map(|cron| Value::String(cron.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut flags = vec![
        "enable_request_signal".to_string(),
        "nodejs_als".to_string(),
    ];
    for flag in manifest
        .get("compatibilityFlags")
        .and_then(str_array)
        .unwrap_or_default()
    {
        if !flags.contains(&flag) {
            flags.push(flag);
        }
    }
    let mut vars = serde_json::Map::new();
    if let Some(map) = manifest.get("vars").and_then(Value::as_object) {
        for (key, value) in map {
            if value.is_string() {
                vars.insert(key.clone(), value.clone());
            }
        }
    }

    let mut config = serde_json::Map::new();
    config.insert("name".into(), Value::String(slug.to_string()));
    // Workerless deploys carry no Worker module: Cello serves the asset
    // target alone (`no_bundle` without `main` is refused, and
    // `run_worker_first` has no worker to run). SPA targets fall back to
    // the index for unknown paths.
    let workerless = matches!(manifest_type(manifest), "static" | "spa");
    if !workerless {
        config.insert("main".into(), Value::from(entry));
    }
    let compatibility_date = manifest
        .get("compatibilityDate")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(default_compat_date);
    config.insert(
        "compatibility_date".into(),
        Value::String(compatibility_date),
    );
    config.insert(
        "compatibility_flags".into(),
        Value::Array(flags.into_iter().map(Value::String).collect()),
    );
    if !workerless {
        config.insert("no_bundle".into(), Value::Bool(true));
        config.insert(
            "rules".into(),
            serde_json::json!([{ "type": "ESModule", "globs": ["**/*.js", "**/*.mjs"] }]),
        );
        // Edge rules that name files: `assetConfig` translates key-for-key into
        // the Cello assets block (same vocabulary, same meaning; anything else
        // was refused in `validate_edge`). `run_worker_first` passes through
        // verbatim — the stock CLI computes it from the app (`["/**"]` for
        // worker-first apps, narrower API/internal lists otherwise, `true` for
        // worker-only static deploys) and Cello takes the same shapes — except
        // under the edge wrapper (rules present): the wrapper is Cello `main`
        // and must see every request, so `run_worker_first` is forced `["/**"]`.
        // `html_handling` is only set when the manifest names it; otherwise
        // Cello's default (`auto-trailing-slash`) applies, as on Cloudflare.
        // `entry` names the wrapper when one is staged (see `drive_upload`);
        // otherwise it is the boot module the deploy resolved.
        let mut assets = serde_json::json!({
            "binding": "ASSETS",
            "not_found_handling": "none",
            "run_worker_first": ["/**"],
            "directory": "../client",
        });
        if let Some(edge) = manifest.get("assetConfig").and_then(Value::as_object) {
            if let Some(not_found) = edge.get("not_found_handling") {
                assets["not_found_handling"] = not_found.clone();
            }
            if let Some(html) = edge.get("html_handling") {
                assets["html_handling"] = html.clone();
            }
            if let Some(worker_first) = edge.get("run_worker_first") {
                assets["run_worker_first"] = worker_first.clone();
            }
        }
        if super::edge_wrap::needs_wrapper(manifest) {
            assets["run_worker_first"] = serde_json::json!(["/**"]);
        }
        config.insert("assets".into(), assets);
    } else {
        // Workerless targets have no Worker to run first (any
        // `run_worker_first` was refused above), but `not_found_handling`
        // and `html_handling` name the same asset behaviour with or without
        // one, so they translate key-for-key; the spa/static default fills
        // what the manifest leaves out. Anything else in `assetConfig` was
        // refused by `validate_edge` shape checks.
        let mut assets = serde_json::json!({
            "binding": "ASSETS",
            "not_found_handling": if manifest_type(manifest) == "spa" {
                "single-page-application"
            } else {
                "none"
            },
            "directory": "../client",
        });
        if let Some(edge) = manifest.get("assetConfig").and_then(Value::as_object) {
            if let Some(not_found) = edge.get("not_found_handling") {
                assets["not_found_handling"] = not_found.clone();
            }
            if let Some(html) = edge.get("html_handling") {
                assets["html_handling"] = html.clone();
            }
        }
        config.insert("assets".into(), assets);
    }
    if !d1.is_empty() {
        config.insert("d1_databases".into(), Value::Array(d1));
    }
    if !kv.is_empty() {
        config.insert("kv_namespaces".into(), Value::Array(kv));
    }
    if !r2.is_empty() {
        config.insert("r2_buckets".into(), Value::Array(r2));
    }
    if !producers.is_empty() || !consumers.is_empty() {
        config.insert(
            "queues".into(),
            serde_json::json!({ "producers": producers, "consumers": consumers }),
        );
    }
    if !crons.is_empty() {
        config.insert("triggers".into(), serde_json::json!({ "crons": crons }));
    }
    if !do_bindings.is_empty() {
        config.insert(
            "durable_objects".into(),
            serde_json::json!({ "bindings": do_bindings }),
        );
        // Cello reads wrangler-style migrations: an array of
        // {tag, new_sqlite_classes} (a bare object is refused with
        // "config `migrations` must be an array", and `new_classes` is
        // legacy-KV storage, rejected as an unsupported key).
        config.insert(
            "migrations".into(),
            serde_json::json!([{ "tag": "v1", "new_sqlite_classes": do_classes }]),
        );
    }
    // The controller side of a validated sandbox declaration: the managed
    // entry in Void's own shape (`scheduling_policy: "durable_object"`,
    // `images.default`), exactly what the git-built path's CLI emits, so
    // the existing `take_sandbox_entry` finds it and the controller stages
    // through the same plan, vet, and pin steps. A digest-pinned registry
    // ref rides verbatim; the CLI default builds from the runner's pinned
    // recipe (staged beside the config by the driver).
    if let Some(sb) = validated.sandbox.as_ref() {
        let default_image = match &sb.image {
            SandboxImage::Registry(reference) => serde_json::json!({ "image": reference }),
            SandboxImage::RunnerDefault => {
                serde_json::json!({ "dockerfile": SANDBOX_DEFAULT_DOCKERFILE_NAME })
            }
        };
        config.insert(
            "containers".into(),
            serde_json::json!([{
                "name": sb.container,
                "class_name": sb.class,
                "scheduling_policy": "durable_object",
                "images": { "default": default_image },
            }]),
        );
    }
    // Cello OIDC token and federated credential bindings (validated
    // above): passed through verbatim — the translator never reshapes,
    // renames or drops entries, so the config Cello enforces is exactly
    // what the manifest declared. Unknown keys were refused in
    // validation; nothing here vanishes silently.
    for key in ["oidc_tokens", "federated_credentials"] {
        if let Some(entries) = manifest.get(key) {
            config.insert(key.into(), entries.clone());
        }
    }
    // Workflows are validated above (unique `WORKFLOW_*` bindings and
    // classes, no settings Cello cannot model): the name is derived from
    // the binding, scoped to this fleet like every other resource here.
    if let Some(entries) = manifest.get("workflows").and_then(Value::as_array) {
        let workflows: Vec<Value> = entries
            .iter()
            .filter_map(|entry| {
                let binding = entry.get("bindingName").and_then(Value::as_str)?;
                let class = entry.get("className").and_then(Value::as_str)?;
                Some(serde_json::json!({
                    "binding": binding,
                    "name": workflow_config_name(binding),
                    "class_name": class,
                }))
            })
            .collect();
        if !workflows.is_empty() {
            config.insert("workflows".into(), Value::Array(workflows));
        }
    }

    // Workers AI through Cello's native `ai` binding, backed by the
    // cohosted void-proxy over the platform wire (`/ai/<action>`). The
    // legacy `bindings.ai: true` marker only declares `void/ai` usage and
    // needs no binding; a named `workersAi` (or string `ai`) binding gets it.
    if let Some(binding) = workers_ai_binding(manifest) {
        config.insert(
            "ai".into(),
            serde_json::json!({
                "binding": binding,
                "service": crate::void::void_deploy::PROXY_SCRIPT_NAME,
            }),
        );
    }
    if let Some(entries) = manifest.get("send_email").and_then(Value::as_array) {
        let send_email: Vec<Value> = entries
            .iter()
            .filter_map(|entry| {
                let entry = entry.as_object()?;
                let mut out = serde_json::Map::new();
                out.insert("name".into(), entry.get("name")?.clone());
                out.insert(
                    "service".into(),
                    Value::String(crate::void::void_deploy::PROXY_SCRIPT_NAME.to_string()),
                );
                for field in [
                    "destination_address",
                    "allowed_destination_addresses",
                    "allowed_sender_addresses",
                ] {
                    if let Some(value) = entry.get(field) {
                        out.insert(field.to_string(), value.clone());
                    }
                }
                Some(Value::Object(out))
            })
            .collect();
        if !send_email.is_empty() {
            config.insert("send_email".into(), Value::Array(send_email));
        }
    }
    if let (Some(binding), Some(version)) = (
        manifest
            .get("bindings")
            .and_then(|bindings| bindings.get("versionMetadata"))
            .and_then(Value::as_str),
        version,
    ) {
        config.insert(
            "version_metadata".into(),
            serde_json::json!({
                "binding": binding,
                "id": version.id,
                "tag": version.tag,
                "timestamp": version.timestamp,
            }),
        );
    }
    if !vars.is_empty() {
        config.insert("vars".into(), Value::Object(vars));
    }
    // Validated above: `cpuMs` (Cello `cpu_ms`, 1..=300000) and
    // `subRequests` (Cello `subrequests`, 1..=4294967295). Absent keys mean
    // Cello's defaults.
    let mut limits = serde_json::Map::new();
    if let Some(cpu_ms) = manifest
        .get("limits")
        .and_then(|limits| limits.get("cpuMs"))
        .and_then(Value::as_u64)
    {
        limits.insert("cpu_ms".into(), Value::from(cpu_ms));
    }
    if let Some(subrequests) = manifest
        .get("limits")
        .and_then(|limits| limits.get("subRequests"))
        .and_then(Value::as_u64)
    {
        limits.insert("subrequests".into(), Value::from(subrequests));
    }
    if !limits.is_empty() {
        config.insert("limits".into(), Value::Object(limits));
    }
    Value::Object(config)
}

/// Test helper: build the config for manifests that carry no deployment
/// identity (every test not exercising `bindings.versionMetadata`).
#[cfg(test)]
pub fn cello_config(slug: &str, validated: &Validated, entry: &str) -> Value {
    cello_config_with_version(slug, validated, entry, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn validate_manifest(
        manifest: &Value,
        edge_enforces_https: bool,
        sandbox_enabled: bool,
    ) -> Result<Validated, Refusal> {
        validate_manifest_with_ai(manifest, edge_enforces_https, sandbox_enabled, false)
    }

    fn minimal(version: u64) -> Value {
        json!({ "version": version, "bindings": {} })
    }

    #[test]
    fn supported_versions_pass() {
        for version in [3, 4, 5, 6, 7, 8, 9, 10] {
            assert!(
                validate_manifest(&minimal(version), false, true).is_ok(),
                "{version}"
            );
        }
    }

    #[test]
    fn v115_worker_readiness_hint_is_accepted() {
        let manifest = json!({
            "version": 7,
            "bindings": {},
            "workerMain": "index.js",
            "workerReadiness": true,
        });
        assert!(validate_manifest(&manifest, false, true).is_ok());
    }

    #[test]
    fn future_version_names_platform_upgrade() {
        let err = validate_manifest(&minimal(11), false, true).unwrap_err();
        let body = err.body();
        assert_eq!(
            body.get("error"),
            Some(&Value::from("unsupported_manifest_version"))
        );
        assert!(
            body.get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("upgrade"),
            "{body}"
        );
    }

    #[test]
    fn ancient_version_names_cli_update() {
        let err = validate_manifest(&minimal(2), false, true).unwrap_err();
        assert!(err
            .body()
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("update void"));
    }

    #[test]
    fn non_object_manifest_refused() {
        assert!(validate_manifest(&json!([1, 2]), false, true).is_err());
    }

    #[test]
    fn images_binding_refused_as_capability() {
        let images = validate_manifest(
            &json!({ "version": 9, "bindings": { "images": "IMAGES" } }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(images.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            images.body().get("capability"),
            Some(&Value::from("images"))
        );
    }

    #[test]
    fn ai_and_email_refused_while_void_auth_is_accepted() {
        let ai = validate_manifest(
            &json!({ "version": 7, "bindings": { "ai": true } }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(ai.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(ai.body().get("capability"), Some(&Value::from("ai")));
        let workers_ai = validate_manifest(
            &json!({ "version": 10, "bindings": { "workersAi": "AI" } }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(workers_ai.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            workers_ai.body().get("capability"),
            Some(&Value::from("workersAi"))
        );
        let ai_ok = validate_manifest_with_ai(
            &json!({ "version": 10, "bindings": { "ai": true, "workersAi": "AI" } }),
            false,
            true,
            true,
        )
        .expect("enabled AI accepts both manifest markers");
        assert_eq!(workers_ai_binding(&ai_ok.manifest), Some("AI"));
        assert!(
            !crate::api::void_platform::edge_wrap::needs_wrapper(&ai_ok.manifest),
            "AI no longer forces the edge wrapper"
        );
        let config = cello_config("my-app", &ai_ok, "index.js");
        assert_eq!(
            config.get("ai"),
            Some(&json!({"binding": "AI", "service": "noite-void-proxy"})),
            "AI is a native Cello binding backed by the cohosted proxy"
        );
        assert_eq!(
            config.get("main"),
            Some(&Value::from("index.js")),
            "AI-only deploys keep the entry unwrapped"
        );
        assert!(config.get("send_email").is_none());
        let conflict = validate_manifest_with_ai(
            &json!({
                "version": 10,
                "bindings": { "workersAi": "AI" },
                "vars": { "AI": "x" },
            }),
            false,
            true,
            true,
        )
        .unwrap_err();
        assert!(conflict
            .body()
            .to_string()
            .contains("conflicts with vars.AI"));
        let email = validate_manifest(
            &json!({ "version": 7, "emailProtocolVersion": 1, "bindings": {} }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(email.body().get("capability"), Some(&Value::from("email")));
        // Void auth with no email handlers is served by platform dispatch
        // (Noite ID); its manifest must not be refused as an email app.
        validate_manifest(
            &json!({ "version": 7, "auth": true, "bindings": {} }),
            false,
            true,
        )
        .expect("auth: true is platform-dispatch sign-in, not email");
    }

    #[test]
    fn v10_worker_settings_are_shape_checked_and_translated() {
        // Version gating follows upstream: v10-only fields fail shape on
        // older manifests before any capability check.
        for version in [7, 9] {
            for manifest in [
                json!({ "version": version, "bindings": { "workersAi": "AI" } }),
                json!({ "version": version, "bindings": { "versionMetadata": "VERSION_METADATA" } }),
                json!({ "version": version, "bindings": {}, "limits": { "subRequests": 50 } }),
                json!({ "version": version, "bindings": {}, "placement": { "mode": "off" } }),
            ] {
                let err = validate_manifest(&manifest, false, true).unwrap_err();
                assert_eq!(
                    err.status(),
                    axum::http::StatusCode::BAD_REQUEST,
                    "{manifest}"
                );
                assert!(
                    err.body()
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .contains("manifest version 10"),
                    "{manifest}: {:?}",
                    err.body()
                );
            }
        }
        // Workers AI still needs the operator's AI capability.
        let workers_ai = validate_manifest(
            &json!({ "version": 10, "bindings": { "workersAi": "AI" } }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(workers_ai.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            workers_ai.body().get("capability"),
            Some(&Value::from("workersAi"))
        );
        let validated = validate_manifest(
            &json!({
                "version": 10,
                "bindings": { "versionMetadata": "VERSION_METADATA" },
                "limits": { "subRequests": 50, "cpuMs": 100 },
                "placement": { "mode": "smart", "hint": "wnam" },
            }),
            false,
            true,
        )
        .expect("v10 worker settings validate");
        let version = VersionMetadata {
            id: "dep-123",
            tag: "",
            timestamp: "2026-12-17T12:00:00.000Z",
        };
        let config = cello_config_with_version("my-app", &validated, "index.js", Some(&version));
        assert_eq!(
            config.get("version_metadata"),
            Some(&json!({
                "binding": "VERSION_METADATA",
                "id": "dep-123",
                "tag": "",
                "timestamp": "2026-12-17T12:00:00.000Z",
            }))
        );
        assert_eq!(
            config.get("limits"),
            Some(&json!({"cpu_ms": 100, "subrequests": 50}))
        );
        assert!(
            config.get("placement").is_none(),
            "placement is accepted as a no-op on one host"
        );
        // Malformed v10 field shapes are 400, matching the stock shape check.
        for manifest in [
            json!({ "version": 10, "bindings": { "workersAi": "__VOID" } }),
            json!({ "version": 10, "bindings": { "versionMetadata": "bad name" } }),
            json!({ "version": 10, "bindings": {}, "limits": { "subRequests": 0 } }),
            json!({ "version": 10, "bindings": {}, "limits": { "subRequests": 4_294_967_296_u64 } }),
            json!({ "version": 10, "bindings": {}, "placement": { "mode": "maybe" } }),
            json!({ "version": 10, "bindings": {}, "placement": { "mode": "off", "extra": 1 } }),
            json!({ "version": 10, "bindings": {}, "placement": { "mode": "off", "hint": 1 } }),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{manifest}"
            );
            assert_eq!(
                err.body().get("error"),
                Some(&Value::from("invalid_manifest")),
                "{manifest}: {:?}",
                err.body()
            );
        }
    }

    #[test]
    fn send_email_bindings_map_to_cello_with_the_proxy_service() {
        let validated = validate_manifest(
            &json!({
                "version": 10,
                "bindings": {},
                "send_email": [
                    {
                        "name": "EMAIL",
                        "destination_address": "verified@example.com",
                        "allowed_sender_addresses": ["noreply@example.com"],
                    },
                    {
                        "name": "SEND_EMAIL",
                        "allowed_destination_addresses": ["a@example.com"],
                    },
                ],
            }),
            false,
            true,
        )
        .expect("send_email validates");
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config.get("send_email"),
            Some(&json!([
                {
                    "name": "EMAIL",
                    "service": "noite-void-proxy",
                    "destination_address": "verified@example.com",
                    "allowed_sender_addresses": ["noreply@example.com"],
                },
                {
                    "name": "SEND_EMAIL",
                    "service": "noite-void-proxy",
                    "allowed_destination_addresses": ["a@example.com"],
                },
            ]))
        );
        for manifest in [
            json!({ "version": 10, "bindings": {}, "send_email": {} }),
            json!({ "version": 10, "bindings": {}, "send_email": [{"destination_address": "a@b"}] }),
            json!({ "version": 10, "bindings": {}, "send_email": [{"name": "EMAIL", "service": "other"}] }),
            json!({ "version": 10, "bindings": {}, "send_email": [{"name": "EMAIL"}, {"name": "EMAIL"}] }),
            json!({ "version": 10, "bindings": {}, "vars": {"EMAIL": "x"}, "send_email": [{"name": "EMAIL"}] }),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{manifest}"
            );
        }
        // A workerless deploy cannot carry bindings.
        let err = validate_manifest(
            &json!({
                "version": 10,
                "type": "static",
                "bindings": {},
                "send_email": [{"name": "EMAIL"}],
            }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn reserved_ai_and_send_email_binding_names_are_refused() {
        for manifest in [
            json!({ "version": 10, "bindings": { "ai": "__VOID_PROXY" } }),
            json!({ "version": 10, "bindings": { "ai": "ASSETS" } }),
            json!({ "version": 10, "bindings": { "ai": " AI " } }),
            json!({ "version": 10, "bindings": { "workersAi": "__PROJECT_ID" } }),
            json!({ "version": 10, "bindings": {}, "send_email": [{ "name": "__VOID_PROXY_TOKEN" }] }),
            json!({ "version": 10, "bindings": {}, "send_email": [{ "name": "ASSETS" }] }),
            json!({ "version": 10, "bindings": {}, "send_email": [{ "name": "USAGE_EVENTS_QUEUE" }] }),
            json!({ "version": 10, "bindings": {}, "send_email": [{ "name": " EMAIL " }] }),
        ] {
            let err = validate_manifest_with_ai(&manifest, false, true, true).unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{manifest}"
            );
        }
        let conflict = validate_manifest_with_ai(
            &json!({
                "version": 10,
                "bindings": { "ai": "MAIL" },
                "send_email": [{ "name": "MAIL" }],
            }),
            false,
            true,
            true,
        )
        .unwrap_err();
        assert!(
            conflict.body().to_string().contains("conflicts"),
            "{:?}",
            conflict.body()
        );
    }

    #[test]
    fn version_metadata_binding_names_must_be_unique() {
        for manifest in [
            json!({
                "version": 10,
                "bindings": { "versionMetadata": "VERSION", "workersAi": "VERSION" },
            }),
            json!({
                "version": 10,
                "bindings": { "versionMetadata": "VERSION" },
                "vars": { "VERSION": "x" },
            }),
        ] {
            let err = validate_manifest_with_ai(&manifest, false, true, true).unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{manifest}"
            );
            assert!(err.body().to_string().contains("conflicts"), "{manifest}");
        }
    }

    #[test]
    fn hyperdrive_browser_sandbox_refused() {
        for manifest in [
            json!({ "version": 7, "bindings": { "hyperdrive": ["db"] } }),
            json!({ "version": 6, "bindings": { "browser": "BROWSER" } }),
            json!({ "version": 7, "bindings": {}, "sandbox": {} }),
        ] {
            assert!(
                validate_manifest(&manifest, false, true).is_err(),
                "{manifest}"
            );
        }
    }
    fn oidc_manifest() -> Value {
        json!({
            "version": 10,
            "bindings": {},
            "oidc_tokens": [{ "binding": "OIDC", "audience": "https://api.noite.now" }],
            "federated_credentials": [{
                "binding": "AWS",
                "provider": "aws",
                "role_arn": "arn:aws:iam::123456789012:role/app",
                "region": "us-east-1",
            }],
        })
    }

    #[test]
    fn oidc_bindings_pass_through_verbatim() {
        let validated = validate_manifest(&oidc_manifest(), false, true).unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config["oidc_tokens"],
            json!([{ "binding": "OIDC", "audience": "https://api.noite.now" }]),
        );
        assert_eq!(
            config["federated_credentials"],
            json!([{
                "binding": "AWS",
                "provider": "aws",
                "role_arn": "arn:aws:iam::123456789012:role/app",
                "region": "us-east-1",
            }]),
        );
    }

    #[test]
    fn oidc_malformed_entries_refuse() {
        for manifest in [
            // Not arrays.
            json!({ "version": 10, "bindings": {}, "oidc_tokens": {} }),
            json!({ "version": 10, "bindings": {}, "federated_credentials": "AWS" }),
            // Non-object entries.
            json!({ "version": 10, "bindings": {}, "oidc_tokens": ["OIDC"] }),
            // Old manifest versions predate the bindings.
            json!({ "version": 9, "bindings": {}, "oidc_tokens": [{ "binding": "OIDC", "audience": "a" }] }),
            json!({ "version": 9, "bindings": {}, "federated_credentials": [{ "binding": "AWS", "provider": "aws", "role_arn": "r", "region": "us-east-1" }] }),
            // Missing/invalid binding names.
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "audience": "a" }] }),
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "9BAD", "audience": "a" }] }),
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "ASSETS", "audience": "a" }] }),
            // Missing/malformed audience and alg.
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "OIDC" }] }),
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "OIDC", "audience": "has space" }] }),
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "OIDC", "audience": "a", "alg": "HS256" }] }),
            // Unknown keys never vanish silently.
            json!({ "version": 10, "bindings": {}, "oidc_tokens": [{ "binding": "OIDC", "audience": "a", "ttl": 60 }] }),
            json!({ "version": 10, "bindings": {}, "federated_credentials": [{ "binding": "AWS", "provider": "aws", "role_arn": "r", "region": "us-east-1", "session": "x" }] }),
            // Unknown provider, missing provider fields.
            json!({ "version": 10, "bindings": {}, "federated_credentials": [{ "binding": "X", "provider": "azure" }] }),
            json!({ "version": 10, "bindings": {}, "federated_credentials": [{ "binding": "AWS", "provider": "aws", "region": "us-east-1" }] }),
            json!({ "version": 10, "bindings": {}, "federated_credentials": [{ "binding": "O", "provider": "openai", "identity_provider_id": "id" }] }),
            // Misplaced under bindings.* instead of the top level.
            json!({ "version": 10, "bindings": { "oidc_tokens": ["OIDC"] } }),
            json!({ "version": 10, "bindings": { "federated_credentials": ["AWS"] } }),
        ] {
            assert!(
                validate_manifest(&manifest, false, true).is_err(),
                "{manifest}"
            );
        }
    }

    #[test]
    fn oidc_binding_names_must_be_fresh() {
        for manifest in [
            // Duplicate across the two arrays.
            json!({
                "version": 10, "bindings": {},
                "oidc_tokens": [{ "binding": "ID", "audience": "a" }],
                "federated_credentials": [{ "binding": "ID", "provider": "aws", "role_arn": "r", "region": "us-east-1" }],
            }),
            // Aliasing a var or another binding.
            json!({
                "version": 10, "bindings": {}, "vars": { "ID": "x" },
                "oidc_tokens": [{ "binding": "ID", "audience": "a" }],
            }),
            json!({
                "version": 10, "bindings": { "kv": ["ID"] },
                "federated_credentials": [{ "binding": "ID", "provider": "aws", "role_arn": "r", "region": "us-east-1" }],
            }),
            json!({
                "version": 10, "bindings": {},
                "send_email": [{ "name": "ID" }],
                "oidc_tokens": [{ "binding": "ID", "audience": "a" }],
            }),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body().to_string().contains("conflicts"),
                "{manifest}: {:?}",
                err.body()
            );
        }
    }

    #[test]
    fn oidc_needs_a_worker() {
        for manifest in [
            json!({ "version": 10, "type": "static", "bindings": {}, "oidc_tokens": [{ "binding": "OIDC", "audience": "a" }] }),
            json!({ "version": 10, "type": "spa", "bindings": {}, "federated_credentials": [{ "binding": "AWS", "provider": "aws", "role_arn": "r", "region": "us-east-1" }] }),
        ] {
            assert!(
                validate_manifest(&manifest, false, true).is_err(),
                "{manifest}"
            );
        }
    }

    #[test]
    fn oidc_providers_accept_their_shapes() {
        let manifest = json!({
            "version": 10,
            "bindings": {},
            "federated_credentials": [
                { "binding": "GCP", "provider": "gcp",
                  "workload_identity_provider": "projects/1/locations/global/workloadIdentityPools/p/providers/q" },
                { "binding": "ANTH", "provider": "anthropic",
                  "organization_id": "00000000-0000-0000-0000-000000000000",
                  "federation_rule_id": "fdrl_abc" },
                { "binding": "OAI", "provider": "openai",
                  "identity_provider_id": "idp_1", "service_account_id": "sa_1" },
            ],
        });
        let validated = validate_manifest(&manifest, false, true).unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config["federated_credentials"],
            manifest["federated_credentials"],
        );
    }

    fn sandbox_manifest() -> Value {
        json!({
            "version": 7,
            "bindings": {},
            "sandbox": {
                "controllerProtocol": 2,
                "bindingName": "SANDBOX",
                "className": "SandboxV1",
                "containerName": "void-sandbox-v1",
                "image": "cloudflare/debian-trixie",
            },
        })
    }

    #[test]
    fn sandbox_accepted_when_plane_enabled() {
        let validated = validate_manifest(&sandbox_manifest(), false, true).unwrap();
        let sb = validated.sandbox.as_ref().expect("sandbox validates");
        assert_eq!(sb.binding, "SANDBOX");
        assert_eq!(sb.class, "SandboxV1");
        assert_eq!(sb.container, "void-sandbox-v1");
        assert_eq!(sb.protocol, SUPPORTED_SANDBOX_PROTOCOL);
        assert_eq!(sb.image, SandboxImage::RunnerDefault);
        // The synthesized config carries both sides: the app's binding +
        // migration and the controller's managed entry in Void's shape.
        let config = cello_config("x", &validated, "index.js");
        assert_eq!(
            config["durable_objects"]["bindings"],
            json!([{ "name": "SANDBOX", "class_name": "SandboxV1" }]),
        );
        assert_eq!(
            config["migrations"],
            json!([{ "tag": "v1", "new_sqlite_classes": ["SandboxV1"] }]),
        );
        assert_eq!(
            config["containers"],
            json!([{
                "name": "void-sandbox-v1",
                "class_name": "SandboxV1",
                "scheduling_policy": "durable_object",
                "images": { "default": { "dockerfile": SANDBOX_DEFAULT_DOCKERFILE_NAME } },
            }]),
        );
    }

    #[test]
    fn sandbox_pinned_registry_image_rides_verbatim() {
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["image"] =
            json!("registry.example/sandbox@sha256:0000000000000000000000000000000000000000000000000000000000000000");
        let validated = validate_manifest(&manifest, false, true).unwrap();
        assert_eq!(
            validated.sandbox.as_ref().expect("sandbox validates").image.clone(),
            SandboxImage::Registry(
                "registry.example/sandbox@sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string()
            ),
        );
        let config = cello_config("x", &validated, "index.js");
        assert_eq!(
            config["containers"][0]["images"]["default"],
            json!({ "image": "registry.example/sandbox@sha256:0000000000000000000000000000000000000000000000000000000000000000" }),
        );
    }

    #[test]
    fn sandbox_pinned_name_shapes() {
        // A digest-pinned registry repo may itself contain "dockerfile":
        // the pin decides, not the substring.
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["image"] =
            json!("registry.example/dockerfile-cache@sha256:0000000000000000000000000000000000000000000000000000000000000000");
        let validated = validate_manifest(&manifest, false, true).unwrap();
        assert!(matches!(
            validated.sandbox.expect("sandbox validates").image,
            SandboxImage::Registry(_)
        ));
        // Tight names refuse at the boundary: uppercase, tags, dot-dot,
        // empty segments, separator-framed labels, whitespace.
        for image in [
            "Registry.example/x@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "registry.example/x:tag@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "example.com/../x@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "example.com//x@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "example.com/-x@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "example.com/x @sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            let mut manifest = sandbox_manifest();
            manifest["sandbox"]["image"] = json!(image);
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(matches!(err, Refusal::Malformed(_)), "{image}: {err:?}");
        }
        // Registry-shaped but unpinned names exactly the pin rule, never
        // the local-Dockerfile sentence.
        for image in [
            "evil.example/sandbox:latest",
            "example.com/dockerfiles/x:latest",
            "registry.example/x@sha256:ZZZZ",
        ] {
            let mut manifest = sandbox_manifest();
            manifest["sandbox"]["image"] = json!(image);
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body()["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("digest-pinned"),
                "{image}: {err:?}"
            );
        }
        // Local paths keep the local-Dockerfile sentence.
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["image"] = json!("/home/user/app/sandbox.Dockerfile");
        let err = validate_manifest(&manifest, false, true).unwrap_err();
        assert!(
            err.body()["message"]
                .as_str()
                .unwrap_or_default()
                .contains("local Dockerfile"),
            "{err:?}"
        );
    }

    #[test]
    fn sandbox_disabled_is_501_capability() {
        let err = validate_manifest(&sandbox_manifest(), false, false).unwrap_err();
        assert!(matches!(
            err,
            Refusal::Capability {
                capability: "sandbox",
                ..
            }
        ));
        assert_eq!(err.status(), axum::http::StatusCode::NOT_IMPLEMENTED,);
    }

    #[test]
    fn sandbox_unknown_protocol_refused() {
        // A newer protocol names the platform upgrade ...
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["controllerProtocol"] = json!(3);
        let err = validate_manifest(&manifest, false, true).unwrap_err();
        assert!(
            err.body()["message"]
                .as_str()
                .unwrap_or_default()
                .contains("upgrade the platform"),
            "{err:?}"
        );
        // ... anything else (older, missing, mistyped) names the CLI upgrade.
        for protocol in [json!(1), Value::Null, json!("2")] {
            let mut manifest = sandbox_manifest();
            manifest["sandbox"]["controllerProtocol"] = protocol;
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body()["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("update void"),
                "{err:?}"
            );
        }
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]
            .as_object_mut()
            .unwrap()
            .remove("controllerProtocol");
        assert!(validate_manifest(&manifest, false, true).is_err());
    }

    #[test]
    fn sandbox_hostile_images_refused() {
        for image in [
            // Unpinned registry refs (typos and mutable tags alike) never
            // reach the staging vetting.
            json!("evil.example/sandbox:latest"),
            json!("registry.cloudflare.com/acct/sandbox@sha256:ZZZZ"),
            // Local Dockerfile paths name files on the developer's
            // machine; only the CLI default substitutes.
            json!("/home/user/app/sandbox.Dockerfile"),
            json!("./Dockerfile.sandbox"),
            json!("void/dist/sandbox.Dockerfile"),
        ] {
            let mut manifest = sandbox_manifest();
            manifest["sandbox"]["image"] = image;
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(matches!(err, Refusal::Malformed(_)), "{err:?}");
        }
    }

    #[test]
    fn sandbox_reserved_and_colliding_names_refused() {
        // The runner-owned injection.
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["bindingName"] = json!("__VOID_SANDBOX");
        assert!(validate_manifest(&manifest, false, true).is_err());
        // A binding or class the deploy already declares.
        for patch in [
            json!({ "bindings": { "d1": ["SANDBOX"] } }),
            json!({ "vars": { "SANDBOX": "x" } }),
            json!({ "durableObjects": { "bindings": [{ "bindingName": "OTHER", "className": "SandboxV1" }] } }),
            json!({ "websocket": { "routes": [{ "pattern": "/ws", "className": "SandboxV1" }] } }),
        ] {
            let mut manifest = sandbox_manifest();
            for (k, v) in patch.as_object().unwrap() {
                manifest[k] = v.clone();
            }
            assert!(
                validate_manifest(&manifest, false, true).is_err(),
                "{patch}"
            );
        }
        // Unknown keys and sizes fail closed.
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["instanceType"] = json!("xxlarge");
        assert!(validate_manifest(&manifest, false, true).is_err());
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["future"] = json!(true);
        assert!(validate_manifest(&manifest, false, true).is_err());
        // Known sizes are accepted (and dropped: the cello config carries
        // no instance type, the controller runs the install default).
        let mut manifest = sandbox_manifest();
        manifest["sandbox"]["instanceType"] = json!("standard-1");
        let validated = validate_manifest(&manifest, false, true).unwrap();
        assert!(validated.sandbox.is_some());
        // Workerless targets carry no Worker for the sandbox.
        let mut manifest = sandbox_manifest();
        manifest["type"] = json!("static");
        assert!(validate_manifest(&manifest, false, true).is_err());
    }

    fn workflow_manifest(entries: Value) -> Value {
        json!({ "version": 7, "bindings": {}, "workflows": entries })
    }

    fn one_workflow() -> Value {
        json!([{ "bindingName": "WORKFLOW_REPORTS", "className": "ReportWorkflow" }])
    }

    #[test]
    fn workflows_require_version_type_and_entries() {
        // Empty, old-version, and non-Worker declarations all fail with
        // the upstream sentence.
        for manifest in [
            workflow_manifest(json!([])),
            json!({ "version": 6, "bindings": {}, "workflows": one_workflow() }),
            json!({ "version": 7, "type": "static", "bindings": {}, "workflows": one_workflow() }),
            json!({
                "version": 7, "type": "spa", "bindings": {}, "workflows": one_workflow(),
            }),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body()
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("requires a Void Worker"),
                "{manifest}"
            );
        }
        assert!(validate_manifest(&workflow_manifest(one_workflow()), false, true).is_ok());
    }

    #[test]
    fn workflows_reject_bad_shapes() {
        // Bad binding, bad class, extra key, duplicate binding, duplicate
        // class: all fail with the upstream uniqueness sentence.
        for entries in [
            json!([{ "bindingName": "REPORTS", "className": "ReportWorkflow" }]),
            json!([{ "bindingName": "workflow_reports", "className": "ReportWorkflow" }]),
            json!([{ "bindingName": "WORKFLOW_REPORTS", "className": "1Report" }]),
            json!([{ "bindingName": "WORKFLOW_REPORTS", "className": "ReportWorkflow", "extra": 1 }]),
            json!([
                { "bindingName": "WORKFLOW_A", "className": "AWorkflow" },
                { "bindingName": "WORKFLOW_A", "className": "BWorkflow" },
            ]),
            json!([
                { "bindingName": "WORKFLOW_A", "className": "SameWorkflow" },
                { "bindingName": "WORKFLOW_B", "className": "SameWorkflow" },
            ]),
        ] {
            let manifest = workflow_manifest(entries);
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body()
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("unique local Workflow bindings and classes"),
                "{manifest}"
            );
        }
        // A clash with any other binding (here a KV name) fails the same way.
        let clash = validate_manifest(
            &json!({
                "version": 7,
                "bindings": { "kv": ["WORKFLOW_DUP"] },
                "workflows": [{ "bindingName": "WORKFLOW_DUP", "className": "DupWorkflow" }],
            }),
            false,
            true,
        )
        .unwrap_err();
        assert!(
            clash
                .body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("unique local Workflow bindings and classes"),
            "{}",
            clash.body()
        );
    }

    #[test]
    fn workflows_reject_untranslatable_declarations() {
        // Settings Cello cannot model, and bindings whose derived name
        // would overflow Cello's 64-character limit, are refused loudly.
        let settings = validate_manifest(
            &workflow_manifest(json!([{
                "bindingName": "WORKFLOW_REPORTS",
                "className": "ReportWorkflow",
                "settings": { "schedules": [{ "cron": "0 0 * * *" }] },
            }])),
            false,
            true,
        )
        .unwrap_err();
        assert!(
            settings
                .body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("not supported on this platform"),
            "{}",
            settings.body()
        );
        let long = format!("WORKFLOW_{}", "A".repeat(120));
        let too_long = validate_manifest(
            &workflow_manifest(json!([{
                "bindingName": long,
                "className": "LongWorkflow",
            }])),
            false,
            true,
        )
        .unwrap_err();
        assert!(
            too_long
                .body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("64 characters"),
            "{}",
            too_long.body()
        );
        // An empty settings object carries nothing: it deploys.
        assert!(validate_manifest(
            &workflow_manifest(json!([{
                "bindingName": "WORKFLOW_REPORTS",
                "className": "ReportWorkflow",
                "settings": {},
            }])),
            false,
            true
        )
        .is_ok());
    }

    #[test]
    fn workflows_translate_to_cello_config() {
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "bindings": { "kv": ["CACHE"] },
                "workflows": [
                    { "bindingName": "WORKFLOW_REPORTS", "className": "ReportWorkflow" },
                    { "bindingName": "WORKFLOW_MAIL_2", "className": "MailWorkflow" },
                ],
            }),
            false,
            true,
        )
        .unwrap();
        let workflows = cello_config("my-app", &validated, "index.js")
            .get("workflows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap();
        assert_eq!(
            workflows,
            vec![
                json!({ "binding": "WORKFLOW_REPORTS", "name": "workflow-reports", "class_name": "ReportWorkflow" }),
                json!({ "binding": "WORKFLOW_MAIL_2", "name": "workflow-mail-2", "class_name": "MailWorkflow" }),
            ]
        );
    }

    #[test]
    fn static_refuses_worker_fields() {
        for manifest in [
            json!({ "version": 3, "type": "static", "bindings": { "kv": ["CACHE"] } }),
            json!({ "version": 3, "type": "spa", "bindings": { "d1": ["DB"] } }),
            json!({ "version": 3, "type": "static", "bindings": {}, "vars": { "A": "b" } }),
            json!({ "version": 3, "type": "static", "bindings": {}, "queues": [{ "name": "q", "bindingName": "Q" }] }),
            json!({ "version": 3, "type": "static", "bindings": {}, "schedules": [{ "cron": "* * * * *" }] }),
            json!({ "version": 3, "type": "static", "bindings": {}, "migrations": { "pending": 1 } }),
            json!({ "version": 3, "type": "static", "bindings": {}, "durableObjects": { "bindings": [] } }),
            json!({ "version": 3, "type": "static", "bindings": {}, "redirectRules": [{ "source": "/old", "destination": "/new", "status": 308 }] }),
            json!({ "version": 3, "type": "spa", "bindings": {}, "headerRules": [{ "pattern": "/a", "headers": [["x-a", "b"]] }] }),
            json!({ "version": 3, "type": "static", "bindings": {}, "fallbackRules": [{ "source": "/app/*", "destination": "/app", "status": 200 }] }),
            json!({ "version": 3, "type": "static", "bindings": {}, "assetConfig": { "run_worker_first": ["/api/*"] } }),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            assert!(
                err.body()
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("static/spa deployments carry none"),
                "{manifest}"
            );
        }
        for manifest in [
            json!({ "version": 3, "type": "static", "bindings": {} }),
            json!({ "version": 3, "type": "spa", "bindings": {} }),
            // Empty rule lists carry nothing to enforce, so they pass;
            // `not_found_handling`/`html_handling` translate into the
            // workerless assets block.
            json!({ "version": 3, "type": "static", "bindings": {}, "redirectRules": [], "headerRules": [], "fallbackRules": [] }),
            json!({ "version": 3, "type": "static", "bindings": {}, "assetConfig": { "not_found_handling": "404-page", "html_handling": "none" } }),
        ] {
            assert!(
                validate_manifest(&manifest, false, true).is_ok(),
                "{manifest}"
            );
        }
    }

    #[test]
    fn static_config_is_workerless_with_spa_fallback() {
        let validated = validate_manifest(
            &json!({ "version": 3, "type": "static", "bindings": {} }),
            false,
            true,
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("main"), None);
        assert_eq!(config.get("no_bundle"), None);
        assert_eq!(config.get("rules"), None);
        let assets = config.get("assets").unwrap();
        assert_eq!(assets.get("not_found_handling"), Some(&json!("none")));
        assert_eq!(assets.get("run_worker_first"), None);
        assert_eq!(assets.get("directory"), Some(&json!("../client")));

        let validated = validate_manifest(
            &json!({ "version": 3, "type": "spa", "bindings": {} }),
            false,
            true,
        )
        .unwrap();
        let assets = cello_config("my-app", &validated, "index.js")
            .get("assets")
            .cloned()
            .unwrap();
        assert_eq!(
            assets.get("not_found_handling"),
            Some(&json!("single-page-application"))
        );
        // `assetConfig` translates key-for-key into the workerless block;
        // no wrapper is ever staged for these types (validation refused any
        // rule that would need one).
        let validated = validate_manifest(
            &json!({ "version": 3, "type": "static", "bindings": {}, "assetConfig": { "not_found_handling": "404-page", "html_handling": "none" } }), false, true)
        .unwrap();
        assert!(!crate::api::void_platform::edge_wrap::needs_wrapper(
            &validated.manifest
        ));
        let assets = cello_config("my-app", &validated, "index.js")
            .get("assets")
            .cloned()
            .unwrap();
        assert_eq!(assets.get("not_found_handling"), Some(&json!("404-page")));
        assert_eq!(assets.get("html_handling"), Some(&json!("none")));
        assert_eq!(assets.get("run_worker_first"), None);
    }

    #[test]
    fn cello_config_honours_manifest_compatibility_date() {
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "bindings": {},
                "compatibilityDate": "2026-11-01",
                "compatibilityFlags": ["export_commonjs_default"],
            }),
            false,
            true,
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("compatibility_date"), Some(&json!("2026-11-01")));
        let flags = config
            .get("compatibility_flags")
            .and_then(Value::as_array)
            .unwrap();
        for flag in [
            "enable_request_signal",
            "nodejs_als",
            "export_commonjs_default",
        ] {
            assert!(flags.contains(&json!(flag)), "missing {flag}: {flags:?}");
        }
    }

    #[test]
    fn cello_config_defaults_compatibility_date_to_deploy_day() {
        let before = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let validated = validate_manifest(&minimal(7), false, true).unwrap();
        let after = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let config = cello_config("my-app", &validated, "index.js");
        let date = config
            .get("compatibility_date")
            .and_then(Value::as_str)
            .unwrap();
        assert!(
            date == before || date == after,
            "expected deploy day {before}..={after}, got {date}"
        );
    }

    #[test]
    fn malformed_compatibility_date_is_refused_naming_the_field() {
        for bad in [
            "2026-1-1",
            "2026-13-01",
            "2026-02-30",
            "2026-11-01T00:00:00Z",
            " 2026-11-01",
            "not-a-date",
            "",
        ] {
            let err = validate_manifest(
                &json!({ "version": 7, "bindings": {}, "compatibilityDate": bad }),
                false,
                true,
            )
            .unwrap_err();
            assert_eq!(err.status().as_u16(), 400, "{bad:?}");
            let body = err.body();
            assert_eq!(body["error"], "invalid_manifest", "{body}");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("compatibilityDate"),
                "{body}"
            );
        }
    }

    #[test]
    fn compatibility_date_refuses_dates_after_utc_today() {
        let today = parse_compat_date("2026-12-15").unwrap();
        assert!(validate_compat_date("2026-12-15", today).is_ok());
        let err = validate_compat_date("2026-12-16", today).unwrap_err();
        assert!(err.contains("compatibilityDate"), "{err}");
        assert!(err.contains("in the future"), "{err}");
        assert!(err.contains("2026-12-15 UTC"), "{err}");

        let err = validate_manifest(
            &json!({ "version": 7, "bindings": {}, "compatibilityDate": "2999-12-31" }),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(err.status().as_u16(), 400);
        let body = err.body();
        assert_eq!(body["error"], "invalid_manifest", "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("compatibilityDate"),
            "{body}"
        );
    }

    #[test]
    fn cello_config_carries_bindings() {
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "bindings": { "d1": ["DB"], "kv": ["CACHE"], "r2": ["FILES"] },
                "schedules": [{ "name": "nightly", "cron": "0 0 * * *" }],
                "vars": { "HELLO": "world" },
                "compatibilityFlags": ["export_commonjs_default"],
            }),
            false,
            true,
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("name"), Some(&Value::from("my-app")));
        assert_eq!(config.get("main"), Some(&Value::from("index.js")));
        let config = cello_config("my-app", &validated, "worker.js");
        assert_eq!(config.get("main"), Some(&Value::from("worker.js")));
        let d1 = config
            .get("d1_databases")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].get("binding"), Some(&Value::from("DB")));
        let triggers = config.get("triggers").unwrap();
        assert_eq!(triggers.get("crons"), Some(&json!(["0 0 * * *"])));
        assert_eq!(
            config.get("vars").and_then(|v| v.get("HELLO")),
            Some(&Value::from("world"))
        );
        let flags = config
            .get("compatibility_flags")
            .and_then(Value::as_array)
            .unwrap();
        assert!(flags.contains(&Value::from("export_commonjs_default")));
        let r2 = config.get("r2_buckets").and_then(Value::as_array).unwrap();
        assert!(r2[0]
            .get("bucket_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .starts_with("my-app-"));
    }

    #[test]
    fn cello_config_do_migrations_match_cello() {
        // Cello refuses anything but an array of {tag, new_sqlite_classes}:
        // a bare object or the legacy `new_classes` key fails the deploy
        // with "config `migrations` must be an array".
        let validated = validate_manifest(&json!({
            "version": 7,
            "bindings": {},
            "durableObjects": {
                "bindings": [{ "bindingName": "COUNTER", "className": "CounterDurableObject", "storage": "sqlite" }]
            },
            // The stock CLI sends no bindingName on websocket routes.
            "websocket": {
                "routes": [{ "pattern": "/notes", "filePath": "routes/notes.ws.ts", "className": "NotesWs", "mode": "room" }],
                "classes": ["NotesWs"],
            },
        }), false, true)
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        let migrations = config.get("migrations").and_then(Value::as_array).unwrap();
        assert_eq!(migrations.len(), 1);
        // Websocket classes translate first, declared DO classes after.
        assert_eq!(
            migrations[0].get("new_sqlite_classes"),
            Some(&json!(["NotesWs", "CounterDurableObject"]))
        );
        let do_bindings = config
            .get("durable_objects")
            .and_then(|v| v.get("bindings"))
            .and_then(Value::as_array)
            .unwrap();
        assert!(
            do_bindings.contains(&json!({ "name": "NotesWs", "class_name": "NotesWs" })),
            "{do_bindings:?}"
        );
    }

    #[test]
    fn artifact_digest_is_stable() {
        let first = validate_manifest(&minimal(7), false, true)
            .unwrap()
            .artifact_digest;
        let second = validate_manifest(&minimal(7), false, true)
            .unwrap()
            .artifact_digest;
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn revalidate_query_allowlist_is_deferred_not_dropped() {
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "bindings": {},
                "revalidate": 60,
                "revalidateQueryAllowlist": ["page"],
            }),
            false,
            true,
        )
        .unwrap();
        assert!(validated.deferred_edge.contains(&"revalidate".to_string()));
        assert!(validated
            .deferred_edge
            .contains(&"revalidateQueryAllowlist".to_string()));
    }

    #[test]
    fn cpu_ms_validates_and_translates() {
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "bindings": {},
                "limits": { "cpuMs": 10_000 },
            }),
            false,
            true,
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("limits"), Some(&json!({ "cpu_ms": 10_000 })));
        // Absent limits means Cello's default: no key emitted.
        let plain = cello_config(
            "my-app",
            &validate_manifest(&minimal(7), false, true).unwrap(),
            "index.js",
        );
        assert!(plain.get("limits").is_none());
    }

    #[test]
    fn cpu_ms_out_of_range_or_unknown_keys_refused() {
        for limits in [
            json!({ "cpuMs": 0 }),
            json!({ "cpuMs": 300_001 }),
            json!({ "cpuMs": "lots" }),
            json!({ "memoryMb": 128 }),
        ] {
            let err = validate_manifest(
                &json!({
                    "version": 7,
                    "bindings": {},
                    "limits": limits,
                }),
                false,
                true,
            )
            .unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{limits}"
            );
        }
    }
    #[test]
    fn edge_shapes_use_stock_sentences() {
        // Shape failures carry the stock CLI's own wording.
        for (manifest, fragment) in [
            (
                json!({"version": 7, "redirectRules": [{"source": "/o", "destination": "/n", "status": 302}, {"source": "/o2", "destination": "/n2", "status": 399}]}),
                "status must be one of",
            ),
            (
                json!({"version": 7, "fallbackRules": [{"source": "/o", "destination": "/n", "status": 301}]}),
                "status must be 200 (fallbacks are rewrites only)",
            ),
            (
                json!({"version": 7, "redirectRules": [{"source": "/o", "destination": "/n?x=1", "status": 200}]}),
                "destination must not contain a query string",
            ),
            (
                json!({"version": 7, "redirectRules": [{"source": "/o", "destination": "https://evil.test/x", "status": 200}]}),
                "destination must be path-absolute",
            ),
            (
                json!({"version": 7, "redirectRules": [{"source": "/o", "destination": "/n", "status": 302, "host": "*.example.com"}]}),
                "must be a literal hostname",
            ),
            (
                json!({"version": 7, "headerRules": [{"pattern": "/a", "headers": [["x-a", 1]]}]}),
                "[name, value] string pairs",
            ),
            (
                json!({"version": 7, "assetConfig": {"not_found_handling": "shell"}}),
                "not_found_handling must be one of",
            ),
            (
                json!({"version": 7, "assetConfig": {"directory": "./x"}}),
                "assetConfig.directory is not supported",
            ),
            (
                json!({"version": 7, "revalidate": "soon"}),
                "revalidate must be a number or object",
            ),
            (
                json!({"version": 7, "pathRevalidate": {"/a": "soon"}}),
                "pathRevalidate./a must be a number",
            ),
            (
                json!({"version": 7, "pages": [{"pattern": "", "revalidate": 60}]}),
                "pattern must be a string",
            ),
            (
                json!({"version": 7, "prerender": ["/ok", 7]}),
                "prerender must be an array of strings",
            ),
        ] {
            let err = validate_manifest(&manifest, false, true).unwrap_err();
            let body = err.body();
            assert_eq!(
                body.get("error"),
                Some(&Value::from("invalid_manifest")),
                "{manifest}"
            );
            assert!(
                body.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains(fragment),
                "{body}"
            );
        }
    }
    #[test]
    fn header_rules_are_capped_and_validated() {
        // 2001 rules trip the per-list bound (every rule runs per request).
        let many: Vec<Value> = (0..2001)
            .map(|i| json!({"pattern": format!("/a{i}"), "headers": [["x-a", "b"]]}))
            .collect();
        let err = validate_manifest(&json!({"version": 7, "headerRules": many}), false, true)
            .unwrap_err();
        assert!(
            err.body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("exceeds the 2000 per-list limit"),
            "{}",
            err.body()
        );
        // 101 pairs in one rule trip the per-rule bound.
        let pairs: Vec<Value> = (0..101).map(|i| json!([format!("x-h{i}"), "v"])).collect();
        let err = validate_manifest(
            &json!({"version": 7, "headerRules": [{"pattern": "/a", "headers": pairs}]}),
            false,
            true,
        )
        .unwrap_err();
        assert!(
            err.body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("exceeds the 100 per-rule limit"),
            "{}",
            err.body()
        );
        // A bad name or a CR in the value would throw in `headers.set`
        // and 500 every matching response: refused at deploy.
        for (headers, fragment) in [
            (json!([["not a name", "v"]]), "not a valid header name"),
            (json!([["x-a", "v\r\nInjected: 1"]]), "invalid header value"),
            (json!([["x-a", "v\0"]]), "invalid header value"),
        ] {
            let err = validate_manifest(
                &json!({"version": 7, "headerRules": [{"pattern": "/a", "headers": headers}]}),
                false,
                true,
            )
            .unwrap_err();
            assert!(
                err.body()
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains(fragment),
                "{}",
                err.body()
            );
        }
        // Boundary passes: 2000 rules, 100 pairs, token names, tab/obs-text.
        let many: Vec<Value> = (0..2000)
            .map(|i| json!({"pattern": format!("/a{i}"), "headers": [["x-a", "b"]]}))
            .collect();
        assert!(
            validate_manifest(&json!({"version": 7, "headerRules": many}), false, true).is_ok()
        );
        let pairs: Vec<Value> = (0..100)
            .map(|i| json!([format!("x-h{i}"), "v\tü"]))
            .collect();
        assert!(validate_manifest(
            &json!({"version": 7, "headerRules": [{"pattern": "/a", "headers": pairs}]}),
            false,
            true
        )
        .is_ok());
    }

    #[test]
    fn always_use_https_true_refused_on_plain_http() {
        let err = validate_manifest(&json!({"version": 7, "alwaysUseHttps": true}), false, true)
            .unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(
            err.body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("alwaysUseHttps is not supported"),
            "{}",
            err.body()
        );
        // Off (or absent) passes: the worker enforces nothing then.
        assert!(
            validate_manifest(&json!({"version": 7, "alwaysUseHttps": false}), false, true).is_ok()
        );
    }

    #[test]
    fn always_use_https_true_accepted_behind_tls_edge() {
        // The public edge upgrades HTTP itself, so the worker's own upgrade
        // never fires and the deploy proceeds.
        let validated =
            validate_manifest(&json!({"version": 7, "alwaysUseHttps": true}), true, true).unwrap();
        assert!(validated
            .deferred_edge
            .contains(&"alwaysUseHttps".to_string()));
    }

    #[test]
    fn edge_sections_pass_and_name_the_log() {
        let validated = validate_manifest(&json!({
            "version": 7,
            "assetConfig": {"not_found_handling": "single-page-application", "html_handling": "none"},
            "redirectRules": [{"source": "/old", "destination": "/new", "status": 308}],
            "headerRules": [{"pattern": "/assets/*", "headers": [["cache-control", "public, max-age=31536000, immutable"]]}],
            "fallbackRules": [{"source": "/app/*", "destination": "/app", "status": 200}],
            "revalidate": 60,
            "pathRevalidate": {"/priced": 30},
            "pages": [{"pattern": "/blog/*", "revalidate": 60}],
            "prerender": ["/about"],
            "hashedAssetsPrefix": "assets",
        }), false, true)
        .unwrap();
        for key in [
            "redirectRules",
            "headerRules",
            "fallbackRules",
            "revalidate",
            "pathRevalidate",
            "pages",
            "prerender",
            "hashedAssetsPrefix",
            "assetConfig(translated)",
        ] {
            assert!(validated.deferred_edge.contains(&key.to_string()), "{key}");
        }
        let config = cello_config("my-app", &validated, "index.js");
        let assets = config.get("assets").unwrap();
        assert_eq!(
            assets.get("not_found_handling"),
            Some(&Value::from("single-page-application"))
        );
        assert_eq!(assets.get("html_handling"), Some(&Value::from("none")));
        assert_eq!(
            assets.get("run_worker_first"),
            Some(&json!(["/**"])),
            "the wrapper is Cello main and must see every request"
        );
        assert_eq!(config.get("main"), Some(&Value::from("index.js")));
    }

    #[test]
    fn host_scoped_rules_pass_to_wrapper() {
        // Host matching lives in the wrapper (Cello files could not spell
        // it); validation only checks the host shape.
        let validated = validate_manifest(&json!({
            "version": 7,
            "redirectRules": [{"source": "/o", "destination": "/n", "status": 302, "host": "WWW.EXAMPLE.COM"}],
        }), false, true)
        .unwrap();
        assert!(crate::api::void_platform::edge_wrap::needs_wrapper(
            &validated.manifest
        ));
    }

    #[test]
    fn wrapper_forces_worker_first_and_main() {
        // Whatever the manifest computes, rules ride the wrapper as Cello
        // main with every request routed worker-first.
        for asset_config in [
            json!({}),
            json!({"run_worker_first": ["/api", "/api/*"]}),
            json!({"run_worker_first": true}),
        ] {
            let validated = validate_manifest(
                &json!({
                    "version": 7,
                    "assetConfig": asset_config,
                    "redirectRules": [{"source": "/old", "destination": "/new", "status": 308}],
                }),
                false,
                true,
            )
            .unwrap();
            let config = cello_config("my-app", &validated, "index.js");
            assert_eq!(config.get("main"), Some(&Value::from("index.js")));
            assert_eq!(
                config.get("assets").and_then(|a| a.get("run_worker_first")),
                Some(&json!(["/**"])),
                "{asset_config:?}"
            );
        }
        // No rules: manifest passes through untouched.
        let validated = validate_manifest(
            &json!({
                "version": 7,
                "assetConfig": {"run_worker_first": ["/api", "/api/*"]},
            }),
            false,
            true,
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config.get("assets").and_then(|a| a.get("run_worker_first")),
            Some(&json!(["/api", "/api/*"]))
        );
    }

    #[test]
    fn asset_defaults_stay_when_unmentioned() {
        let validated = validate_manifest(&minimal(7), false, true).unwrap();
        assert!(validated.deferred_edge.is_empty());
        let config = cello_config("my-app", &validated, "index.js");
        let assets = config.get("assets").unwrap();
        assert_eq!(assets.get("not_found_handling"), Some(&Value::from("none")));
        assert!(assets.get("html_handling").is_none());
    }
}
