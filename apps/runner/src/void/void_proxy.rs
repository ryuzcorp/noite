//! Noite's Void platform proxy as a cohosted script (SPEC, Void platform
//! proxy): the embedded worker sources plus the per-fleet render.
//!
//! Each Void fleet carries one runner-owned `noite-void-proxy` script next
//! to the tenant app, reachable only through the app's in-fleet
//! `__VOID_PROXY` service binding. `/email/send` forwards the runtime's
//! request to the runner's public API origin using the fleet's own token;
//! the runner owns SMTP, recipient state and quotas.
//!
//! Sources: `apps/void-proxy/worker.ts` (the cello `main` entry) plus the
//! whole `src/` tree it imports, embedded with `include_str!` — the same
//! compile-time pattern as the `cf-config.mjs` converter
//! ([`crate::deploy::deploy`] embeds it; the control bundle instead ships on disk
//! because it is built inside the image, while the proxy's dependency-free
//! modules compile straight in). Tests, `test-helpers.ts` and
//! `sockets.d.ts` never ship: the embedded set is an explicit list, pinned
//! by test. cello bundles the `.ts` entry with esbuild at deploy, so
//! there is no build step. The image build copies the same files where the
//! includes resolve (`docker/Dockerfile`, `compose.dev.yaml`).
//!
//! Render ([`render_proxy`]): `wrangler.json` with the proxy's name, main,
//! the `ISR_CACHE` binding (the same namespace id the app's own injection
//! uses, so the proxy purges what the app caches), plus vars: identity
//! (app id, slug, the fleet's token), the runner's public API origin, the
//! optional preview environment id and the AI section. Unset optionals are
//! omitted; the fleet token and AI key are [`RenderedCohost`] secrets, so a
//! rotation flips the content hash and redeploys the proxy. SMTP settings
//! never enter proxy vars — the runner owns them.
//! The operator AI base URL, key and alias map (`NOITE_AI_*`) are
//! proxy-only vars: the key never reaches app Worker vars. The proxy has no
//! per-app credential settings: SMTP belongs to the runner and AI belongs to
//! the operator.

use serde_json::{json, Value};

use crate::config::VoidProxyConfig;
use crate::data::void_cohost::{CohostSource, CohostedScript, RenderedCohost};
use crate::void::void_deploy;

/// The mail-idempotency KV namespace id. Fixed across apps: cello scopes
/// the id to the fleet bucket, so each app and each preview gets its own.
pub const MAIL_IDEMPOTENCY_BINDING: &str = "MAIL_IDEMPOTENCY";
pub const MAIL_IDEMPOTENCY_NAMESPACE_ID: &str = "noite-void-proxy-mail";

// No per-app proxy-only settings remain: email SMTP is runner config and AI
// credentials are operator config rendered into the proxy's own vars.

/// Deploy order among cohosted scripts: the proxy deploys after the
/// sandbox controller ([`crate::sandbox::void_sandbox::SANDBOX_ORDER`]) and before
/// the tenant app (which always deploys last).
pub const PROXY_ORDER: u32 = 10;

/// Vars holding secrets: substituted by their hashes for the content
/// hash, so a rotation redeploys the proxy.
const SECRET_VARS: &[&str] = &[void_deploy::PROXY_TOKEN_VAR, "NOITE_AI_API_KEY"];

/// The embedded proxy worker: `worker.ts` plus the `src/` tree it
/// imports. The list is explicit (and pinned by test) so tests, helpers
/// and type shims can never ship.
const PROXY_SOURCES: &[CohostSource] = &[
    CohostSource {
        path: "worker.ts",
        contents: include_str!("../../../void-proxy/worker.ts"),
    },
    CohostSource {
        path: "src/env.ts",
        contents: include_str!("../../../void-proxy/src/env.ts"),
    },
    CohostSource {
        path: "src/isr-keys.ts",
        contents: include_str!("../../../void-proxy/src/isr-keys.ts"),
    },
    CohostSource {
        path: "src/auth.ts",
        contents: include_str!("../../../void-proxy/src/auth.ts"),
    },
    CohostSource {
        path: "src/revalidate.ts",
        contents: include_str!("../../../void-proxy/src/revalidate.ts"),
    },
    CohostSource {
        path: "src/ai-utils.ts",
        contents: include_str!("../../../void-proxy/src/ai-utils.ts"),
    },
    CohostSource {
        path: "src/ai.ts",
        contents: include_str!("../../../void-proxy/src/ai.ts"),
    },
    CohostSource {
        path: "src/ai-models.ts",
        contents: include_str!("../../../void-proxy/src/ai-models.ts"),
    },
    CohostSource {
        path: "src/ai-markdown.ts",
        contents: include_str!("../../../void-proxy/src/ai-markdown.ts"),
    },
    CohostSource {
        path: "src/email/send.ts",
        contents: include_str!("../../../void-proxy/src/email/send.ts"),
    },
    CohostSource {
        path: "src/config.ts",
        contents: include_str!("../../../void-proxy/src/config.ts"),
    },
    CohostSource {
        path: "src/routes.ts",
        contents: include_str!("../../../void-proxy/src/routes.ts"),
    },
];

/// The proxy as a cohosted script.
pub const PROXY_SCRIPT: CohostedScript = CohostedScript {
    name: void_deploy::PROXY_SCRIPT_NAME,
    main: "worker.ts",
    sources: PROXY_SOURCES,
    order: PROXY_ORDER,
};

/// One fleet's proxy-only settings, split out of the Worker-vars input.
/// Noite has no per-app proxy credentials: email SMTP is runner config and
/// AI credentials are operator config.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProxySettings {}

/// Leave every app Worker setting untouched for the app merges. Kept as a
/// seam for the deploy caller.
pub fn split_proxy_settings(
    settings: Vec<(String, String)>,
) -> (ProxySettings, Vec<(String, String)>) {
    (ProxySettings::default(), settings)
}

/// What one fleet's proxy renders from: identity, the runner API origin and
/// environment id, the operator section and the fleet's proxy-only settings.
pub struct ProxyRenderCtx<'a> {
    pub app_id: &'a str,
    pub app_slug: &'a str,
    pub proxy_token: &'a str,
    pub api_origin: &'a str,
    pub environment_id: Option<&'a str>,
    pub operator: &'a VoidProxyConfig,
    #[allow(dead_code)]
    // seam for per-app proxy credentials; the render reads operator config today
    pub settings: &'a ProxySettings,
}

/// Render one fleet's proxy project: the cohosted script plus its
/// `wrangler.json` (name, main, KV bindings, vars per the SPEC Env
/// contract). Unset optionals are omitted.
/// Insert a var unless its value is empty (the worker treats missing
/// and empty identically, so unset optionals stay out of the config).
fn put(vars: &mut serde_json::Map<String, Value>, name: &str, value: &str) {
    if !value.is_empty() {
        vars.insert(name.to_string(), Value::String(value.to_string()));
    }
}

/// The operator section both renders share: the runner's public API origin
/// (the `/email/send` forward target) plus the email/AI operator config.
/// SMTP credentials never enter proxy vars — the runner owns them.
fn put_operator_section(
    vars: &mut serde_json::Map<String, Value>,
    api_origin: &str,
    operator: &VoidProxyConfig,
) {
    put(vars, "__VOID_API_ORIGIN", api_origin);
    put(vars, void_deploy::EMAIL_DOMAIN_VAR, &operator.email_domain);
    if operator.email_enabled() {
        vars.insert(
            "__VOID_EMAIL_ENABLED".to_string(),
            Value::String("1".to_string()),
        );
    }
    put(vars, "NOITE_AI_BASE_URL", &operator.ai_base_url);
    put(vars, "NOITE_AI_API_KEY", &operator.ai_api_key);
    put(vars, "NOITE_AI_MODELS", &operator.ai_models);
}

fn cohost_config(vars: serde_json::Map<String, Value>) -> RenderedCohost {
    RenderedCohost {
        script: &PROXY_SCRIPT,
        secret_vars: SECRET_VARS,
        config: json!({
            "name": void_deploy::PROXY_SCRIPT_NAME,
            "main": PROXY_SCRIPT.main,
            "compatibility_date": "2026-09-01",
            "kv_namespaces": [
                {"binding": void_deploy::ISR_CACHE_BINDING, "id": void_deploy::ISR_CACHE_NAMESPACE_ID},
            ],
            "vars": Value::Object(vars),
        }),
        // Fully embedded, config-carried, containerless: the proxy needs
        // none of the runtime render inputs.
        extra_sources: Vec::new(),
        extra_hash_input: Vec::new(),
        declares_containers: false,
        read_root: None,
    }
}

pub fn render_proxy(ctx: &ProxyRenderCtx<'_>) -> RenderedCohost {
    let mut vars = serde_json::Map::new();
    put(&mut vars, void_deploy::PROJECT_ID_VAR, ctx.app_id);
    put(&mut vars, void_deploy::PROJECT_SLUG_VAR, ctx.app_slug);
    // The token is minted non-empty; `put` still guards the render.
    put(&mut vars, void_deploy::PROXY_TOKEN_VAR, ctx.proxy_token);
    if let Some(environment_id) = ctx.environment_id {
        put(&mut vars, "__VOID_ENVIRONMENT_ID", environment_id);
    }
    put_operator_section(&mut vars, ctx.api_origin, ctx.operator);
    cohost_config(vars)
}

/// What the platform proxy renders from: the runner API origin, the
/// platform proxy token and the operator section. No project pin, no slug,
/// no environment — the platform worker authenticates the runner's forward
/// (token equality) and trusts its project attribution, so one deployment
/// serves every project.
pub struct PlatformProxyRenderCtx<'a> {
    pub proxy_token: &'a str,
    pub api_origin: &'a str,
    pub operator: &'a VoidProxyConfig,
}

/// Render the platform node's proxy project: the same script and operator
/// section as a fleet render, but with no `__PROJECT_ID` (which is what
/// switches the worker into platform mode) and no per-project vars.
pub fn render_platform_proxy(ctx: &PlatformProxyRenderCtx<'_>) -> RenderedCohost {
    let mut vars = serde_json::Map::new();
    put(&mut vars, void_deploy::PROXY_TOKEN_VAR, ctx.proxy_token);
    put_operator_section(&mut vars, ctx.api_origin, ctx.operator);
    cohost_config(vars)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operator() -> VoidProxyConfig {
        VoidProxyConfig {
            email_domain: "mail.example.com".to_string(),
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: Some(2525),
            smtp_security: crate::config::SmtpSecurity::Tls,
            smtp_username: Some("ops".to_string()),
            smtp_password: Some("shared-smtp-secret".to_string()),
            email_recipients: crate::config::EmailRecipientsPolicy::Verified,
            email_monthly_limit: 200,
            email_minute_limit: 10,
            instance_email_from_domains: vec!["mail.example.com".to_string()],
            instance_email_monthly_limit: 3000,
            instance_email_minute_limit: 60,
            ai_base_url: "https://ai.example.com/v1".to_string(),
            ai_api_key: "operator-ai-key".to_string(),
            ai_models: r#"{"@cf/m":"gpt-4o-mini"}"#.to_string(),
        }
    }

    fn settings() -> ProxySettings {
        ProxySettings::default()
    }

    /// The embedded set is exactly SPEC's list — the entry plus the `src/`
    /// tree — and the entry is the configured `main`. Tests, helpers and
    /// the socket types cannot ship: they are not in the list, and
    /// `include_str!` fails the build if a listed file is missing.
    #[test]
    fn embedded_sources_are_exactly_the_shipped_tree() {
        let paths: Vec<&str> = PROXY_SCRIPT.sources.iter().map(|s| s.path).collect();
        assert_eq!(
            paths,
            [
                "worker.ts",
                "src/env.ts",
                "src/isr-keys.ts",
                "src/auth.ts",
                "src/revalidate.ts",
                "src/ai-utils.ts",
                "src/ai.ts",
                "src/ai-models.ts",
                "src/ai-markdown.ts",
                "src/email/send.ts",
                "src/config.ts",
                "src/routes.ts",
            ]
        );
        assert!(
            PROXY_SCRIPT
                .sources
                .iter()
                .any(|s| s.path == PROXY_SCRIPT.main),
            "main must be an embedded source"
        );
        for source in PROXY_SCRIPT.sources {
            assert!(
                !source.contents.is_empty(),
                "{} embedded empty",
                source.path
            );
            assert!(
                !source.contents.contains("test-helpers"),
                "{} imports test helpers",
                source.path
            );
        }
    }

    /// The golden render: name, main, the ISR KV binding, the API origin
    /// and every var the render contract names — identity, operator
    /// section, per-app credentials — with nothing else. SMTP settings
    /// never enter proxy vars.
    #[test]
    fn golden_render_carries_the_env_contract() {
        let ctx = ProxyRenderCtx {
            app_id: "app-1",
            app_slug: "blog",
            proxy_token: "fleet-token",
            api_origin: "https://api.noite.example",
            environment_id: Some("env-1"),
            operator: &operator(),
            settings: &settings(),
        };
        let rendered = render_proxy(&ctx);
        assert_eq!(rendered.script.name, "noite-void-proxy");
        assert_eq!(
            rendered.config,
            json!({
                "name": "noite-void-proxy",
                "main": "worker.ts",
                "compatibility_date": "2026-09-01",
                "kv_namespaces": [
                    {"binding": "ISR_CACHE", "id": "noite-isr-cache"},
                ],
                "vars": {
                    "__PROJECT_ID": "app-1",
                    "__VOID_PROJECT_SLUG": "blog",
                    "__VOID_PROXY_TOKEN": "fleet-token",
                    "__VOID_API_ORIGIN": "https://api.noite.example",
                    "__VOID_ENVIRONMENT_ID": "env-1",
                    "__VOID_EMAIL_DOMAIN": "mail.example.com",
                    "__VOID_EMAIL_ENABLED": "1",
                    "NOITE_AI_BASE_URL": "https://ai.example.com/v1",
                    "NOITE_AI_API_KEY": "operator-ai-key",
                    "NOITE_AI_MODELS": r#"{"@cf/m":"gpt-4o-mini"}"#,
                },
            })
        );
        let text = serde_json::to_string(&rendered.config).unwrap();
        for secret in ["smtp.example.com", "shared-smtp-secret", "ops"] {
            assert!(!text.contains(secret), "proxy vars must not carry {secret}");
        }
    }

    /// The disabled-operator golden: no email/AI section, no credentials —
    /// identity, the API origin and the binding only. The proxy still
    /// deploys: `/revalidate` needs no operator config.
    #[test]
    fn golden_render_with_everything_unset_is_identity_only() {
        let ctx = ProxyRenderCtx {
            app_id: "app-1",
            app_slug: "blog",
            proxy_token: "fleet-token",
            api_origin: "https://api.noite.example",
            environment_id: None,
            operator: &VoidProxyConfig::default(),
            settings: &ProxySettings::default(),
        };
        let rendered = render_proxy(&ctx);
        assert_eq!(
            rendered.config,
            json!({
                "name": "noite-void-proxy",
                "main": "worker.ts",
                "compatibility_date": "2026-09-01",
                "kv_namespaces": [
                    {"binding": "ISR_CACHE", "id": "noite-isr-cache"},
                ],
                "vars": {
                    "__PROJECT_ID": "app-1",
                    "__VOID_PROJECT_SLUG": "blog",
                    "__VOID_PROXY_TOKEN": "fleet-token",
                    "__VOID_API_ORIGIN": "https://api.noite.example",
                },
            })
        );
    }

    /// The platform golden: no project pin (its absence is what switches
    /// the worker into platform mode), no slug, no environment — the
    /// platform token plus the same operator section as a fleet render.
    #[test]
    fn golden_platform_render_has_no_project_pin() {
        let rendered = render_platform_proxy(&PlatformProxyRenderCtx {
            proxy_token: "platform-token",
            api_origin: "https://api.noite.example",
            operator: &operator(),
        });
        assert_eq!(rendered.script.name, "noite-void-proxy");
        assert_eq!(
            rendered.config,
            json!({
                "name": "noite-void-proxy",
                "main": "worker.ts",
                "compatibility_date": "2026-09-01",
                "kv_namespaces": [
                    {"binding": "ISR_CACHE", "id": "noite-isr-cache"},
                ],
                "vars": {
                    "__VOID_PROXY_TOKEN": "platform-token",
                    "__VOID_API_ORIGIN": "https://api.noite.example",
                    "__VOID_EMAIL_DOMAIN": "mail.example.com",
                    "__VOID_EMAIL_ENABLED": "1",
                    "NOITE_AI_BASE_URL": "https://ai.example.com/v1",
                    "NOITE_AI_API_KEY": "operator-ai-key",
                    "NOITE_AI_MODELS": r#"{"@cf/m":"gpt-4o-mini"}"#,
                },
            })
        );
        for secret in ["smtp.example.com", "shared-smtp-secret", "ops"] {
            let text = serde_json::to_string(&rendered.config).unwrap();
            assert!(!text.contains(secret), "proxy vars must not carry {secret}");
        }
    }

    /// Isolation, render-level: two fleets' renders never carry each
    /// other's identity or credentials and never the operator SMTP secret;
    /// the operator email/AI section is shared.
    #[test]
    fn fleet_renders_never_carry_each_others_secrets() {
        let operator = operator();
        let a = render_proxy(&ProxyRenderCtx {
            app_id: "app-a",
            app_slug: "a",
            proxy_token: "token-a",
            api_origin: "https://api.noite.example",
            environment_id: None,
            operator: &operator,
            settings: &ProxySettings::default(),
        });
        let b = render_proxy(&ProxyRenderCtx {
            app_id: "app-b",
            app_slug: "b",
            proxy_token: "token-b",
            api_origin: "https://api.noite.example",
            environment_id: Some("env-b"),
            operator: &operator,
            settings: &ProxySettings::default(),
        });
        let a_text = serde_json::to_string(&a.config).unwrap();
        let b_text = serde_json::to_string(&b.config).unwrap();
        for secret in ["token-a", "shared-smtp-secret"] {
            assert!(!b_text.contains(secret), "B's render leaks {}", secret);
        }
        for secret in ["token-b", "shared-smtp-secret"] {
            assert!(!a_text.contains(secret), "A's render leaks {}", secret);
        }
        assert!(b_text.contains("env-b"), "B's render lost its environment");
        assert!(
            !a_text.contains("env-b"),
            "A's render leaked B's environment"
        );
        // …while the operator section, including the proxy-only AI key,
        // is shared by every fleet.
        for shared in [
            "api.noite.example",
            "mail.example.com",
            "ai.example.com",
            "operator-ai-key",
        ] {
            assert!(a_text.contains(shared), "A lost {}", shared);
            assert!(b_text.contains(shared), "B lost {}", shared);
        }
    }

    /// Noite has no per-app proxy credentials: every Worker setting passes
    /// through to the app merges untouched and in order.
    #[test]
    fn proxy_only_settings_split_out_of_worker_vars() {
        let (proxy, rest) = split_proxy_settings(vec![
            ("MODEL".to_string(), "x".to_string()),
            ("PORT".to_string(), "1".to_string()),
            ("NOITE_AI_MODELS".to_string(), "m".to_string()),
        ]);
        assert_eq!(proxy, ProxySettings::default());
        assert_eq!(
            rest,
            vec![
                ("MODEL".to_string(), "x".to_string()),
                ("PORT".to_string(), "1".to_string()),
                ("NOITE_AI_MODELS".to_string(), "m".to_string()),
            ]
        );
    }
}
