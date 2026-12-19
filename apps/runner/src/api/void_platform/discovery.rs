//! `/.well-known/void-platform` (schema 3: custom `noite` login method) and
//! the deploy-gate `GET /capabilities` probe surface.
//!
//! `apiUrl`/`proxyUrl` name the configured control origin: the request's
//! `Host` is caller-controlled and must never steer the CLI. The exception
//! is a loopback `Host`, where dev talks straight to the runner's own port.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::{json, Value};

use crate::AppState;

/// The stock `void` CLI contract this platform tracks. Discovery's
/// `platformVersion` must clear every supported CLI's `MIN_PLATFORM_VERSION`
/// (1.18.1 for `void@1.18.1`; earlier 1.17.1 and 1.13.1 CLIs accept a newer
/// platform and keep their own wire paths). `workerModuleStore` advertises the
/// 1.15 content-addressed module store used for unchanged-module reuse and
/// original sources.
pub const PLATFORM_VERSION: &str = "1.18.1";

/// `customDomains` is on: the domain routes are backed by Noite's
/// `app_domain`/`domain_cf` service. Every capability Cello-backed Noite
/// cannot serve stays off; each route behind one answers the standard 501
/// instead of silently ignoring it. `sandbox` follows the install's sandbox
/// plane (`NOITE_SANDBOX`, stack spec §14 slice 2): the runner accepts and
/// stages `manifest.sandbox` exactly when it advertises `true` here.
pub const CAPABILITIES: &[(&str, bool)] = &[
    ("ai", false),
    ("workersAi", false),
    ("customDomains", true),
    ("email", false),
    ("githubActions", false),
    ("githubOAuth", false),
    ("googleOAuth", false),
    ("managedBuilds", false),
    ("sandbox", false),
    ("securityAudits", false),
    ("flagship", false),
    ("images", false),
];

pub(crate) fn capabilities_json(
    sandbox_enabled: bool,
    ai_enabled: bool,
    email_enabled: bool,
) -> Value {
    let mut map = serde_json::Map::new();
    for (name, on) in CAPABILITIES {
        let on = match *name {
            "sandbox" => sandbox_enabled,
            "ai" | "workersAi" => ai_enabled,
            "email" => email_enabled,
            _ => *on,
        };
        map.insert((*name).to_string(), Value::Bool(on));
    }
    Value::Object(map)
}

/// The install's capability map derived from one config snapshot.
pub(crate) fn capabilities_for(config: &crate::config::Config) -> Value {
    capabilities_json(
        !config.sandbox_disabled,
        config.void_proxy.ai_enabled(),
        config.void_proxy.email_enabled(),
    )
}

fn host_only(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    match host.split_once(':') {
        Some((bare, _)) => bare,
        None => host,
    }
}

fn is_localhost_family(host: &str) -> bool {
    matches!(host_only(host), "localhost" | "127.0.0.1" | "::1")
}

/// The externally reachable origin of this request. Never the runner's raw
/// bind address: the CLI sends every later call here.
pub fn request_origin(host: &str) -> String {
    if is_localhost_family(host) {
        format!("http://{host}")
    } else {
        format!("https://{host}")
    }
}

/// Like [`request_origin`], but the `Host` header is never echoed raw: only
/// a valid `host[:port]` shape (letters, digits, `.` `-` `:` and v6
/// brackets) is accepted, so a crafted header cannot inject userinfo,
/// paths, or credentials into `apiUrl` and the upload URLs. Anything else
/// falls back to loopback, which fails closed on a real edge.
pub fn sanitized_origin(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if !valid {
        return "http://localhost".to_string();
    }
    request_origin(host)
}
/// The origin discovery advertises (`apiUrl`/`proxyUrl`) and upload-URL
/// minting builds on: [`crate::config::Config::public_api_origin`], never
/// the caller-controlled `Host` header. A poisoned `Host` (or one the edge
/// rewrote) cannot redirect the CLI at another origin. The exception is a
/// loopback `Host`: dev connects straight at the runner's own port, which
/// no configured edge origin names, so loopback keeps its sanitized self.
pub fn api_origin(cfg: &crate::config::Config, host: &str) -> String {
    if is_localhost_family(host) {
        return sanitized_origin(host);
    }
    cfg.public_api_origin()
}

pub async fn discovery_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let origin = api_origin(&state.config, host);
    let base_domain = state.config.base_domain.clone();
    (
        StatusCode::OK,
        Json(json!({
            "apiUrl": origin,
            "applicationDomain": base_domain,
            "authenticationProviders": ["noite"],
            "authentication": {
                "methods": [
                    // kind must be github|google|oidc|cloudflare-access
                    // (platform contract); oidc is the closest family for a
                    // challenge-bound local approval the CLI redeems.
                    { "id": "noite", "kind": "oidc", "label": "Noite operator approval" }
                ],
                "protectedByAccess": false,
            },
            "capabilities": capabilities_for(&state.config),
            "displayName": "Noite",
            "directWorkerUpload": true,
            "installationId": null,
            "platformVersion": PLATFORM_VERSION,
            "proxyUrl": origin,
            "schemaVersion": 3,
            "usageProtocolVersion": 0,
            "workerModuleStore": true,
        })),
    )
}

/// Deploy-gate probes (`--skip-migrations`, read replication, Browser Run,
/// feature flags, Cloudflare Images, worker settings). `originalSources` is
/// on: the runner accepts and retains the deployment's original sources
/// separately from the Worker bundle in the `void_original_sources` CAS store.
/// `workersAi` follows the operator's AI config (`bindings.workersAi` is served
/// by Cello's native AI binding). `workerSettings` is on: `versionMetadata`,
/// `limits.subRequests` and `placement` are all honoured. The rest stay off so
/// the CLI refuses those features client-side with its own upgrade message
/// before any byte is uploaded.
pub async fn capabilities_handler(State(state): State<AppState>) -> impl IntoResponse {
    Json(deploy_capabilities_json(
        state.config.void_proxy.ai_enabled(),
    ))
}

fn deploy_capabilities_json(ai_enabled: bool) -> Value {
    json!({
        "acceptsExecutionPlans": true,
        "skipMigrations": false,
        "d1ReadReplication": false,
        "browserRun": false,
        "originalSources": true,
        "flagship": false,
        "images": false,
        "workersAi": ai_enabled,
        "workerSettings": true,
        "migrationProtocolVersion": 2,
        "supportedClassifierVersions": [1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localhost_origins_stay_plaintext() {
        assert_eq!(request_origin("localhost:9173"), "http://localhost:9173");
        assert_eq!(request_origin("127.0.0.1:9173"), "http://127.0.0.1:9173");
        assert_eq!(request_origin("[::1]:9173"), "http://[::1]:9173");
    }

    #[test]
    fn public_origins_assume_edge_tls() {
        assert_eq!(request_origin("api.example.com"), "https://api.example.com");
    }
    #[test]
    fn api_origin_ignores_non_loopback_host() {
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "noite.now".into();
        cfg.auto_https = false;
        cfg.http_port = 9080;
        cfg.https_port = 443;
        // A hostile or rewritten Host never steers the CLI: the origin is
        // the api host under the first tenant base, always https outside
        // localhost (TLS is terminated at or before the edge).
        assert_eq!(
            api_origin(&cfg, "evil.example.com"),
            "https://api.noite.now"
        );
        // Loopback keeps its sanitized self: dev talks straight to the
        // runner's own port, which no configured origin names.
        assert_eq!(api_origin(&cfg, "localhost:9173"), "http://localhost:9173");
        assert_eq!(api_origin(&cfg, "localhost:1@evil.com"), "http://localhost");
    }

    #[test]
    fn discovery_advertises_noite_login_schema_3() {
        for (sandbox_enabled, ai_enabled, email_enabled) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let caps = capabilities_json(sandbox_enabled, ai_enabled, email_enabled);
            for (name, on) in CAPABILITIES {
                let want = match *name {
                    "sandbox" => sandbox_enabled,
                    "ai" | "workersAi" => ai_enabled,
                    "email" => email_enabled,
                    _ => *on,
                };
                assert_eq!(caps.get(*name), Some(&Value::Bool(want)), "{name}");
            }
            assert!(caps.get("flagship").is_some());
        }
    }

    #[test]
    fn platform_version_clears_cli_minimum() {
        let parts: Vec<u64> = PLATFORM_VERSION
            .split('.')
            .map(|p| p.parse().expect("semver"))
            .collect();
        assert_eq!(parts, vec![1, 18, 1]);
    }

    #[test]
    fn deploy_capabilities_are_complete_and_honest() {
        for (ai_enabled, want) in [(false, false), (true, true)] {
            let caps = deploy_capabilities_json(ai_enabled);
            for (name, expected) in [
                ("skipMigrations", false),
                ("d1ReadReplication", false),
                ("browserRun", false),
                ("originalSources", true),
                ("flagship", false),
                ("images", false),
                ("workersAi", want),
                ("workerSettings", true),
            ] {
                assert_eq!(caps.get(name), Some(&Value::Bool(expected)), "{name}");
            }
            assert_eq!(caps.get("acceptsExecutionPlans"), Some(&Value::Bool(true)));
            assert_eq!(caps.get("migrationProtocolVersion"), Some(&json!(2)));
            assert_eq!(caps.get("supportedClassifierVersions"), Some(&json!([1])));
        }
    }
}
