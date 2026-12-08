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
/// translates exists by v5; v6+ browser/run fields are refused above, so
/// accepting the version while refusing the field would lie — refusal wins.
const SUPPORTED: &[u64] = &[3, 4, 5, 6, 7, 8];

/// Cello `compatibility_date` default: the deploy day (UTC). The worker was
/// built against its own config date; a runtime date is never older than
/// the build in normal operation. (MVP: read the linked source tree's
/// `void.config.ts` when present.)
fn default_compat_date() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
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

/// The validated manifest plus its canonical digest (the deployment's
/// `manifest` pointer in listings).
#[derive(Debug)]
pub struct Validated {
    pub manifest: Value,
    pub artifact_digest: String,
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

/// `edge_enforces_https` names a public edge that upgrades HTTP itself
/// (Caddy automatic HTTPS / tunnel in front of an https origin): with it,
/// `alwaysUseHttps: true` is accepted and the edge does the upgrade (the
/// worker's own upgrade never fires on edge-terminated traffic); without it
/// the manifest is refused instead of shipping a redirect loop.
pub fn validate_manifest(
    manifest: &Value,
    edge_enforces_https: bool,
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
    // The stock CLI sets `emailProtocolVersion: 1` exactly when the app has
    // email handlers, so its presence IS the email declaration (there is no
    // separate email binding). This platform has email off: refuse clearly.
    if obj.contains_key("emailProtocolVersion") {
        return Err(Refusal::Capability {
            capability: "email",
            message: "This Void platform does not enable email.".into(),
        });
    }
    if obj.get("auth") == Some(&Value::Bool(true)) {
        return Err(Refusal::Capability {
            capability: "email",
            message: "This Void platform does not enable email.".into(),
        });
    }
    let bindings = obj.get("bindings").and_then(Value::as_object);
    let binding_names = |key: &str| -> Vec<String> {
        bindings
            .and_then(|b| b.get(key))
            .and_then(str_array)
            .unwrap_or_default()
    };
    if bindings.and_then(|b| b.get("ai")) == Some(&Value::Bool(true)) {
        return Err(Refusal::Capability {
            capability: "ai",
            message: "This Void platform does not enable Workers AI.".into(),
        });
    }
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
    if bindings.and_then(|b| b.get("flagship")).is_some() {
        return Err(Refusal::Capability {
            capability: "flagship",
            message: "This Void platform does not enable feature flags.".into(),
        });
    }
    if obj.contains_key("sandbox") {
        return Err(Refusal::Capability {
            capability: "sandbox",
            message: "This Void platform does not enable sandboxes.".into(),
        });
    }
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
        for key in ["durableObjects", "websocket", "live", "migrations"] {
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

    // `limits.cpuMs` is the only limit Cello honours (`limits.cpu_ms`,
    // whole milliseconds, 1..=300000 — the workerd 5-minute ceiling; see
    // cello/docs/reference/cloudflare-compat.md). Anything else in
    // `limits` would die at activation, so refuse it here, loudly.
    if let Some(limits) = obj.get("limits") {
        let limits_obj = limits.as_object().ok_or_else(|| {
            Refusal::Malformed("invalid manifest shape: limits must be an object".into())
        })?;
        for key in limits_obj.keys() {
            if key != "cpuMs" {
                return Err(Refusal::Malformed(format!(
                    "manifest limits.{key} is not supported on this platform"
                )));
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

    let canonical_json = canonical(manifest);
    Ok(Validated {
        manifest: manifest.clone(),
        artifact_digest: digest(&canonical_json),
        deferred_edge,
    })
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
pub fn cello_config(slug: &str, validated: &Validated, entry: &str) -> Value {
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
    config.insert(
        "compatibility_date".into(),
        Value::String(default_compat_date()),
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

    if !vars.is_empty() {
        config.insert("vars".into(), Value::Object(vars));
    }
    // Validated above: the only key that can be present is `cpuMs`, in
    // Cello's 1..=300000 range. Absent `limits` means Cello's default.
    if let Some(cpu_ms) = manifest
        .get("limits")
        .and_then(|limits| limits.get("cpuMs"))
        .and_then(Value::as_u64)
    {
        config.insert("limits".into(), serde_json::json!({ "cpu_ms": cpu_ms }));
    }
    Value::Object(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal(version: u64) -> Value {
        json!({ "version": version, "bindings": {} })
    }

    #[test]
    fn supported_versions_pass() {
        for version in [3, 4, 5, 6, 7, 8] {
            assert!(
                validate_manifest(&minimal(version), false).is_ok(),
                "{version}"
            );
        }
    }

    #[test]
    fn future_version_names_platform_upgrade() {
        let err = validate_manifest(&minimal(9), false).unwrap_err();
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
        let err = validate_manifest(&minimal(2), false).unwrap_err();
        assert!(err
            .body()
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("update void"));
    }

    #[test]
    fn non_object_manifest_refused() {
        assert!(validate_manifest(&json!([1, 2]), false).is_err());
    }

    #[test]
    fn ai_and_email_refused_as_capabilities() {
        let ai = validate_manifest(&json!({ "version": 7, "bindings": { "ai": true } }), false)
            .unwrap_err();
        assert_eq!(ai.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(ai.body().get("capability"), Some(&Value::from("ai")));
        let email = validate_manifest(
            &json!({ "version": 7, "auth": true, "bindings": {} }),
            false,
        )
        .unwrap_err();
        assert_eq!(email.body().get("capability"), Some(&Value::from("email")));
    }

    #[test]
    fn hyperdrive_browser_sandbox_refused() {
        for manifest in [
            json!({ "version": 7, "bindings": { "hyperdrive": ["db"] } }),
            json!({ "version": 6, "bindings": { "browser": "BROWSER" } }),
            json!({ "version": 7, "bindings": {}, "sandbox": {} }),
        ] {
            assert!(validate_manifest(&manifest, false).is_err(), "{manifest}");
        }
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
            let err = validate_manifest(&manifest, false).unwrap_err();
            assert!(
                err.body()
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("requires a Void Worker"),
                "{manifest}"
            );
        }
        assert!(validate_manifest(&workflow_manifest(one_workflow()), false).is_ok());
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
            let err = validate_manifest(&manifest, false).unwrap_err();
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
            false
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
            let err = validate_manifest(&manifest, false).unwrap_err();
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
            assert!(validate_manifest(&manifest, false).is_ok(), "{manifest}");
        }
    }

    #[test]
    fn static_config_is_workerless_with_spa_fallback() {
        let validated = validate_manifest(
            &json!({ "version": 3, "type": "static", "bindings": {} }),
            false,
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
            &json!({ "version": 3, "type": "static", "bindings": {}, "assetConfig": { "not_found_handling": "404-page", "html_handling": "none" } }),
            false,
        )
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
        }), false)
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
        let first = validate_manifest(&minimal(7), false)
            .unwrap()
            .artifact_digest;
        let second = validate_manifest(&minimal(7), false)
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
        )
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("limits"), Some(&json!({ "cpu_ms": 10_000 })));
        // Absent limits means Cello's default: no key emitted.
        let plain = cello_config(
            "my-app",
            &validate_manifest(&minimal(7), false).unwrap(),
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
            let err = validate_manifest(&manifest, false).unwrap_err();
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
        let err =
            validate_manifest(&json!({"version": 7, "headerRules": many}), false).unwrap_err();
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
        assert!(validate_manifest(&json!({"version": 7, "headerRules": many}), false).is_ok());
        let pairs: Vec<Value> = (0..100)
            .map(|i| json!([format!("x-h{i}"), "v\tü"]))
            .collect();
        assert!(validate_manifest(
            &json!({"version": 7, "headerRules": [{"pattern": "/a", "headers": pairs}]}),
            false,
        )
        .is_ok());
    }

    #[test]
    fn always_use_https_true_refused_on_plain_http() {
        let err =
            validate_manifest(&json!({"version": 7, "alwaysUseHttps": true}), false).unwrap_err();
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
        assert!(validate_manifest(&json!({"version": 7, "alwaysUseHttps": false}), false).is_ok());
    }

    #[test]
    fn always_use_https_true_accepted_behind_tls_edge() {
        // The public edge upgrades HTTP itself, so the worker's own upgrade
        // never fires and the deploy proceeds.
        let validated =
            validate_manifest(&json!({"version": 7, "alwaysUseHttps": true}), true).unwrap();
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
        }), false)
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
        }), false)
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
        let validated = validate_manifest(&minimal(7), false).unwrap();
        assert!(validated.deferred_edge.is_empty());
        let config = cello_config("my-app", &validated, "index.js");
        let assets = config.get("assets").unwrap();
        assert_eq!(assets.get("not_found_handling"), Some(&Value::from("none")));
        assert!(assets.get("html_handling").is_none());
    }
}
