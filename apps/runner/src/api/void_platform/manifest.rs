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

pub fn validate_manifest(manifest: &Value) -> Result<Validated, Refusal> {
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
    if obj.contains_key("workflows") {
        return Err(Refusal::Malformed(
            "Workflows are not supported on this platform".into(),
        ));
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

    validate_edge(obj)?;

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
fn validate_edge(obj: &serde_json::Map<String, Value>) -> Result<(), Refusal> {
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
            for pair in headers {
                let ok = pair
                    .as_array()
                    .is_some_and(|pair| pair.len() == 2 && pair.iter().all(Value::is_string));
                if !ok {
                    return Err(malformed(
                        "headerRules headers entries must be [name, value] string pairs",
                    ));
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
                    // through in `cello_config`; a narrower list additionally
                    // needs `_redirects`/`_headers` files (see `edge_files`).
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
        if https == &Value::Bool(true) {
            return Err(Refusal::Malformed(
                "alwaysUseHttps is not supported on this platform (Cello terminates no TLS; the worker's own upgrade would loop on plain-HTTP serving). Terminate TLS in front of the runner or leave it off."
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
    config.insert("main".into(), Value::from(entry));
    config.insert(
        "compatibility_date".into(),
        Value::String(default_compat_date()),
    );
    config.insert(
        "compatibility_flags".into(),
        Value::Array(flags.into_iter().map(Value::String).collect()),
    );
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
    // worker-only static deploys) and Cello takes the same shapes. When the
    // list narrows, redirect/header/fallback rules additionally ship as
    // `_redirects`/`_headers` files (see `edge_files`); under `["/**"]` or
    // `true` the uploaded worker serves them itself (the stock build
    // compiles them into the worker), so no file is emitted.
    // `html_handling` is only set when the manifest names it; otherwise
    // Cello's default (`auto-trailing-slash`) applies, as on Cloudflare.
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
    // The stock platform enforces redirect/header/fallback rules in front of
    // a worker-first worker (dispatch); here the asset layer is that front.
    // It narrows to the CLI's own API/internal list: API, auth and `__void`
    // calls still reach the worker first, asset hits serve directly, and
    // anything the asset layer misses falls through to the worker (SSR
    // included).
    // `true` stays: a worker-only static deploy enforces its own compiled
    // entry rules. But `["/**"]` (or absent) with rules would route every
    // request past the files above, so it narrows (see comment above).
    let narrow = has_edge_rules(manifest)
        && effective_worker_first(manifest).as_bool() != Some(true)
        && is_worker_first(&effective_worker_first(manifest));
    if narrow {
        assets["run_worker_first"] = serde_json::json!(["/api", "/api/*", "/__void", "/__void/*"]);
    }
    config.insert("assets".into(), assets);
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

/// Staged `_redirects`/`_headers` files for the asset directory, or `None`
/// when the manifest carries no rule.
///
/// The uploaded worker bundle does not enforce these rules (the stock CLI
/// leaves them in the manifest for the platform dispatch), so whenever rules
/// exist they ship as files — the same `_redirects`/`_headers` the stock CLI
/// generates for static deploys; Cello honours both, first match wins for
/// redirects — and `cello_config` narrows a worker-first `run_worker_first`
/// so asset-path requests actually reach them. Anything Cello cannot express
/// is refused here,
/// naming the rule: a host-scoped redirect/rewrite (Cello `_redirects`
/// sources take no absolute URL), a pattern Cello cannot compile (`:name*`
/// catch-alls, a second `*`, a `:9x`-style placeholder Cello would read as
/// literal text, a duplicated placeholder), or a file past Cello's 100 KiB
/// cap. Host-scoped *header* rules stay expressible (Cello `_headers`
/// patterns take absolute URLs) and keep their host.
#[derive(Debug)]
pub struct EdgeFiles {
    pub redirects: Option<String>,
    pub headers: Option<String>,
}

/// The effective `run_worker_first` the Cello assets block will carry:
/// the manifest's verbatim, or the worker-first default.
fn effective_worker_first(manifest: &Value) -> Value {
    manifest
        .get("assetConfig")
        .and_then(|edge| edge.get("run_worker_first"))
        .cloned()
        .unwrap_or(Value::Array(vec![Value::from("/**")]))
}

/// Whether every request reaches the worker (no asset file needed).
fn is_worker_first(worker_first: &Value) -> bool {
    if worker_first.as_bool() == Some(true) {
        return true;
    }
    worker_first
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some("/**")))
}

/// A Void source pattern Cello's `_redirects`/`_headers` can compile:
/// literal text (Cello escapes everything but `*` and `:param`), one `*`
/// splat at most, `:name` single-segment placeholders with a Cello-valid
/// name — and no `:name*` catch-all, which Cello cannot spell.
fn check_pattern(pattern: &str, owner: &str) -> Result<(), Refusal> {
    let malformed = |detail: String| Refusal::Malformed(detail);
    let mut splats = 0;
    let mut names = std::collections::HashSet::new();
    let mut chars = pattern.chars().peekable();
    while let Some(char) = chars.next() {
        if char == '*' {
            splats += 1;
            if splats > 1 {
                return Err(malformed(format!(
                    "{owner} pattern {pattern:?} has more than one `*`: Cello rules take a single splat"
                )));
            }
        } else if char == ':' {
            let mut name = String::new();
            while chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_')
            {
                name.push(chars.next().expect("peeked placeholder char"));
            }
            if name.is_empty() {
                continue; // Literal colon in both syntaxes.
            }
            if chars.peek() == Some(&'*') {
                return Err(malformed(format!(
                    "{owner} pattern {pattern:?} uses :{name}* (multi-segment placeholder): Cello rules cannot spell it"
                )));
            }
            if !name
                .bytes()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic())
            {
                return Err(malformed(format!(
                    "{owner} pattern {pattern:?} placeholder :{name} does not start with a letter: Cello would match it literally"
                )));
            }
            if !names.insert(name.clone()) {
                return Err(malformed(format!(
                    "{owner} pattern {pattern:?} repeats placeholder :{name}: Cello refuses duplicated placeholders"
                )));
            }
        }
    }
    Ok(())
}

/// File bytes for one Cello `_redirects`/`_headers` file, capped at Cello's
/// 100 KiB per file (a bigger translation fails the deploy here, with the
/// file named, instead of mid-pipeline at `cello deploy`).
fn cap_file(name: &str, body: String) -> Result<String, Refusal> {
    if body.len() > 100_000 {
        return Err(Refusal::Malformed(format!(
            "edge rules do not fit in the Cello {name} file (past 100 KiB); split the app or drop rules"
        )));
    }
    Ok(body)
}

/// Routing entries out of one manifest list. Shapes were refused in
/// `validate_edge`, so a misshapen row is skipped, never trusted.
fn routing_entries(list: Option<&Value>) -> Vec<(Option<String>, String, String, u64)> {
    let mut out = Vec::new();
    for rule in list.and_then(Value::as_array).cloned().unwrap_or_default() {
        let (Some(source), Some(destination), Some(status)) = (
            rule.get("source").and_then(Value::as_str),
            rule.get("destination").and_then(Value::as_str),
            rule.get("status").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let host = rule.get("host").and_then(Value::as_str).map(str::to_string);
        out.push((host, source.to_string(), destination.to_string(), status));
    }
    out
}

/// Whether the manifest carries any rule the asset layer may need to
/// serve (worker-first apps rely on the platform for these: the uploaded
/// worker bundle does not enforce them).
pub fn has_edge_rules(manifest: &Value) -> bool {
    ["redirectRules", "headerRules", "fallbackRules"]
        .iter()
        .any(|key| {
            manifest
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|rules| !rules.is_empty())
        })
}

pub fn edge_files(validated: &Validated) -> Result<Option<EdgeFiles>, Refusal> {
    let manifest = &validated.manifest;
    if !has_edge_rules(manifest) {
        return Ok(None);
    }
    let mut redirects = String::new();
    let mut headers = String::new();
    for (host, source, destination, status) in routing_entries(manifest.get("redirectRules"))
        .into_iter()
        .chain(routing_entries(manifest.get("fallbackRules")))
    {
        let owner = if status == 200 {
            "fallback"
        } else {
            "redirect"
        };
        check_pattern(&source, owner)?;
        if host.is_some() {
            return Err(Refusal::Malformed(format!(
                "{owner} rule for {source:?} is host-scoped: Cello `_redirects` sources take no absolute URL, and the uploaded worker does not enforce host rules, so this rule has nowhere to run"
            )));
        }
        redirects.push_str(&format!("{source} {destination} {status}\n"));
    }
    for rule in manifest
        .get("headerRules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let (Some(pattern), Some(pairs)) = (
            rule.get("pattern").and_then(Value::as_str),
            rule.get("headers").and_then(Value::as_array),
        ) else {
            continue; // Shapes were refused in `validate_edge`.
        };
        check_pattern(pattern, "header")?;
        let mut absolute = pattern.to_string();
        if let Some(host) = rule.get("host").and_then(Value::as_str) {
            absolute = format!("https://{host}{pattern}");
        }
        headers.push_str(&absolute);
        headers.push('\n');
        for pair in pairs {
            let (Some(name), Some(value)) = (
                pair.as_array()
                    .and_then(|pair| pair.first())
                    .and_then(Value::as_str),
                pair.get(1).and_then(Value::as_str),
            ) else {
                continue; // Shapes were refused in `validate_edge`.
            };
            if name.contains(['\n', '\r']) || value.contains(['\n', '\r']) {
                return Err(Refusal::Malformed(format!(
                    "header rule for {pattern:?} carries a newline in its {name:?} entry: Cello `_headers` values are single lines"
                )));
            }
            headers.push_str(&format!("  {name}: {value}\n"));
        }
    }
    Ok(Some(EdgeFiles {
        redirects: if redirects.is_empty() {
            None
        } else {
            Some(cap_file("_redirects", redirects)?)
        },
        headers: if headers.is_empty() {
            None
        } else {
            Some(cap_file("_headers", headers)?)
        },
    }))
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
            assert!(validate_manifest(&minimal(version)).is_ok(), "{version}");
        }
    }

    #[test]
    fn future_version_names_platform_upgrade() {
        let err = validate_manifest(&minimal(9)).unwrap_err();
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
        let err = validate_manifest(&minimal(2)).unwrap_err();
        assert!(err
            .body()
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("update void"));
    }

    #[test]
    fn non_object_manifest_refused() {
        assert!(validate_manifest(&json!([1, 2])).is_err());
    }

    #[test]
    fn ai_and_email_refused_as_capabilities() {
        let ai =
            validate_manifest(&json!({ "version": 7, "bindings": { "ai": true } })).unwrap_err();
        assert_eq!(ai.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(ai.body().get("capability"), Some(&Value::from("ai")));
        let email =
            validate_manifest(&json!({ "version": 7, "auth": true, "bindings": {} })).unwrap_err();
        assert_eq!(email.body().get("capability"), Some(&Value::from("email")));
    }

    #[test]
    fn hyperdrive_browser_sandbox_workflows_refused() {
        for manifest in [
            json!({ "version": 7, "bindings": { "hyperdrive": ["db"] } }),
            json!({ "version": 6, "bindings": { "browser": "BROWSER" } }),
            json!({ "version": 7, "bindings": {}, "sandbox": {} }),
            json!({ "version": 7, "bindings": {}, "workflows": [] }),
        ] {
            assert!(validate_manifest(&manifest).is_err(), "{manifest}");
        }
    }

    #[test]
    fn cello_config_carries_bindings() {
        let validated = validate_manifest(&json!({
            "version": 7,
            "bindings": { "d1": ["DB"], "kv": ["CACHE"], "r2": ["FILES"] },
            "schedules": [{ "name": "nightly", "cron": "0 0 * * *" }],
            "vars": { "HELLO": "world" },
            "compatibilityFlags": ["export_commonjs_default"],
        }))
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
        }))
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
        let first = validate_manifest(&minimal(7)).unwrap().artifact_digest;
        let second = validate_manifest(&minimal(7)).unwrap().artifact_digest;
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn revalidate_query_allowlist_is_deferred_not_dropped() {
        let validated = validate_manifest(&json!({
            "version": 7,
            "bindings": {},
            "revalidate": 60,
            "revalidateQueryAllowlist": ["page"],
        }))
        .unwrap();
        assert!(validated.deferred_edge.contains(&"revalidate".to_string()));
        assert!(validated
            .deferred_edge
            .contains(&"revalidateQueryAllowlist".to_string()));
    }

    #[test]
    fn cpu_ms_validates_and_translates() {
        let validated = validate_manifest(&json!({
            "version": 7,
            "bindings": {},
            "limits": { "cpuMs": 10_000 },
        }))
        .unwrap();
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(config.get("limits"), Some(&json!({ "cpu_ms": 10_000 })));
        // Absent limits means Cello's default: no key emitted.
        let plain = cello_config(
            "my-app",
            &validate_manifest(&minimal(7)).unwrap(),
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
            let err = validate_manifest(&json!({
                "version": 7,
                "bindings": {},
                "limits": limits,
            }))
            .unwrap_err();
            assert_eq!(
                err.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{limits}"
            );
        }
    }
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
            let err = validate_manifest(&manifest).unwrap_err();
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
    fn always_use_https_true_is_refused_not_dropped() {
        let err = validate_manifest(&json!({"version": 7, "alwaysUseHttps": true})).unwrap_err();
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
        assert!(validate_manifest(&json!({"version": 7, "alwaysUseHttps": false})).is_ok());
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
        }))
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
            Some(&json!(["/api", "/api/*", "/__void", "/__void/*"])),
            "worker-first narrows so asset-path requests reach the emitted files"
        );
    }

    #[test]
    fn narrow_worker_first_emits_files() {
        let validated = validate_manifest(&json!({
            "version": 7,
            "assetConfig": {
                "not_found_handling": "single-page-application",
                "run_worker_first": ["/api", "/api/*"],
            },
            "redirectRules": [{"source": "/old", "destination": "/new", "status": 308}],
            "fallbackRules": [{"source": "/app/*", "destination": "/app", "status": 200}],
            "headerRules": [{"pattern": "/assets/*", "headers": [["cache-control", "public, max-age=60"]]}],
        }))
        .unwrap();
        let files = edge_files(&validated).unwrap().expect("files emitted");
        assert_eq!(
            files.redirects.as_deref(),
            Some("/old /new 308\n/app/* /app 200\n")
        );
        assert!(files
            .headers
            .unwrap()
            .contains("cache-control: public, max-age=60"));
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config.get("assets").and_then(|a| a.get("run_worker_first")),
            Some(&json!(["/api", "/api/*"]))
        );
    }

    #[test]
    fn files_emit_whenever_rules_exist() {
        // No rules: nothing to serve, even worker-first.
        for asset_config in [
            json!({}),
            json!({"run_worker_first": true}),
            json!({"run_worker_first": ["/**"]}),
        ] {
            let validated =
                validate_manifest(&json!({"version": 7, "assetConfig": asset_config})).unwrap();
            assert!(edge_files(&validated).unwrap().is_none());
        }
        // Rules under `["/**"]`: files emit AND the config narrows so
        // asset-path requests reach them (the worker bundle itself does
        // not enforce them — proven against the stock 1.13.1 build).
        let validated = validate_manifest(&json!({
            "version": 7,
            "redirectRules": [{"source": "/old", "destination": "/new", "status": 308}],
        }))
        .unwrap();
        let files = edge_files(&validated).unwrap().expect("files emitted");
        assert_eq!(files.redirects.as_deref(), Some("/old /new 308\n"));
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config.get("assets").and_then(|a| a.get("run_worker_first")),
            Some(&json!(["/api", "/api/*", "/__void", "/__void/*"]))
        );
        // `true` (worker-only static entry) keeps the worker authoritative.
        let validated = validate_manifest(&json!({
            "version": 7,
            "assetConfig": {"run_worker_first": true},
            "redirectRules": [{"source": "/old", "destination": "/new", "status": 308}],
        }))
        .unwrap();
        assert!(edge_files(&validated).unwrap().is_some());
        let config = cello_config("my-app", &validated, "index.js");
        assert_eq!(
            config.get("assets").and_then(|a| a.get("run_worker_first")),
            Some(&json!(true))
        );
    }

    #[test]
    fn run_worker_first_shape_refused() {
        let err =
            validate_manifest(&json!({"version": 7, "assetConfig": {"run_worker_first": "yes"}}))
                .unwrap_err();
        assert!(
            err.body()
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("must be a boolean or an array"),
            "{}",
            err.body()
        );
    }

    #[test]
    fn inexpressible_narrow_rules_refused() {
        for (manifest, fragment) in [
            (
                json!({"version": 7,
                    "assetConfig": {"run_worker_first": ["/api/*"]},
                    "redirectRules": [{"source": "/o", "destination": "/n", "status": 302, "host": "www.example.com"}]}),
                "host-scoped",
            ),
            (
                json!({"version": 7,
                    "assetConfig": {"run_worker_first": ["/api/*"]},
                    "redirectRules": [{"source": "/a/:rest*", "destination": "/b", "status": 302}]}),
                "multi-segment placeholder",
            ),
            (
                json!({"version": 7,
                    "assetConfig": {"run_worker_first": ["/api/*"]},
                    "redirectRules": [{"source": "/a/*/*", "destination": "/b", "status": 302}]}),
                "more than one",
            ),
        ] {
            // validate_manifest passes (shapes are fine); edge_files refuses.
            let validated = validate_manifest(&manifest).unwrap_or_else(|_| panic!("{manifest}"));
            let err = edge_files(&validated).unwrap_err();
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
    fn asset_defaults_stay_when_unmentioned() {
        let validated = validate_manifest(&minimal(7)).unwrap();
        assert!(validated.deferred_edge.is_empty());
        let config = cello_config("my-app", &validated, "index.js");
        let assets = config.get("assets").unwrap();
        assert_eq!(assets.get("not_found_handling"), Some(&Value::from("none")));
        assert!(assets.get("html_handling").is_none());
    }
}
