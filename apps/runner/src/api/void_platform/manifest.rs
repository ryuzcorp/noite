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
    /// Manifest sections accepted but deferred to edge-rule translation
    /// (MVP gap): named in the deploy log, never silently dropped.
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

    let mut deferred_edge = Vec::new();
    for key in [
        "revalidate",
        "revalidateQueryAllowlist",
        "pathRevalidate",
        "pages",
        "prerender",
        "assetConfig",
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
    config.insert(
        "assets".into(),
        serde_json::json!({
            "binding": "ASSETS",
            "not_found_handling": "none",
            "run_worker_first": ["/**"],
            "directory": "../client",
        }),
    );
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
}
