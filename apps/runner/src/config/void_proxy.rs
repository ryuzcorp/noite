//! Void platform proxy and AI/email operator configuration.
use std::env;

use super::common::*;
use super::email::*;
use super::tenancy::Tenancy;
/// Operator config for Noite's Void platform email and AI features (SPEC,
/// Void platform proxy). Email is off unless configured here, and AI is
/// enabled by `NOITE_AI_BASE_URL`. SMTP credentials stay in the runner
/// process; the AI base URL/key/alias map render into the proxy's own vars
/// only, never into app Worker vars.
#[derive(Clone, PartialEq, Eq)]
pub struct VoidProxyConfig {
    // Debug below redacts the SMTP password and AI upstream key.
    /// Sender domain every shared-domain `from` address is pinned to
    /// (`NOITE_EMAIL_DOMAIN` → `__VOID_EMAIL_DOMAIN`, proxy and app).
    pub email_domain: String,
    /// SMTP relay host (`NOITE_SMTP_HOST`); email is enabled iff set.
    pub smtp_host: String,
    /// Explicit relay port (`NOITE_SMTP_PORT`); unset leaves the security
    /// mode's default (587/465/25).
    pub smtp_port: Option<u16>,
    /// Relay transport security (`NOITE_SMTP_SECURITY`).
    pub smtp_security: SmtpSecurity,
    /// Relay username (`NOITE_SMTP_USERNAME`); absent disables AUTH.
    pub smtp_username: Option<String>,
    /// Relay password (`NOITE_SMTP_PASSWORD`).
    pub smtp_password: Option<String>,
    /// Recipient admission policy (`NOITE_EMAIL_RECIPIENTS`).
    pub email_recipients: EmailRecipientsPolicy,
    /// Monthly recipient-attempt allowance (`NOITE_EMAIL_MONTHLY_LIMIT`,
    /// default 200).
    pub email_monthly_limit: u32,
    /// Rolling 60-second recipient-attempt allowance
    /// (`NOITE_EMAIL_MINUTE_LIMIT`, default 10).
    pub email_minute_limit: u32,
    /// Sender-domain allowlist for instance mail (`POST /api/v1/email/send`,
    /// `NOITE_INSTANCE_EMAIL_FROM_DOMAINS`): the `from` address must land on
    /// one of these domains. Empty means [`Self::email_domain`]; read it
    /// through [`Self::effective_instance_email_from_domains`].
    pub instance_email_from_domains: Vec<String>,
    /// Monthly instance-send allowance (`NOITE_INSTANCE_EMAIL_MONTHLY_LIMIT`,
    /// default 3000): a separate bucket from the per-project limits above.
    pub instance_email_monthly_limit: u32,
    /// Rolling 60-second instance-send allowance
    /// (`NOITE_INSTANCE_EMAIL_MINUTE_LIMIT`, default 60).
    pub instance_email_minute_limit: u32,
    /// OpenAI-compatible upstream base URL (`NOITE_AI_BASE_URL`). Setting
    /// it enables AI for every app on this install; empty disables it.
    pub ai_base_url: String,
    /// Optional upstream bearer key (`NOITE_AI_API_KEY`). Rendered only into
    /// each fleet's proxy vars, never into app Worker vars.
    pub ai_api_key: String,
    /// Optional JSON alias map (`NOITE_AI_MODELS`): Void model name ->
    /// upstream model. Unmapped names pass through unchanged.
    pub ai_models: String,
}

impl std::fmt::Debug for VoidProxyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VoidProxyConfig")
            .field("email_domain", &self.email_domain)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_security", &self.smtp_security)
            .field("smtp_username", &self.smtp_username)
            .field(
                "smtp_password",
                &self.smtp_password.as_ref().map(|_| "<redacted>"),
            )
            .field("email_recipients", &self.email_recipients)
            .field("email_monthly_limit", &self.email_monthly_limit)
            .field("email_minute_limit", &self.email_minute_limit)
            .field(
                "instance_email_from_domains",
                &self.instance_email_from_domains,
            )
            .field(
                "instance_email_monthly_limit",
                &self.instance_email_monthly_limit,
            )
            .field(
                "instance_email_minute_limit",
                &self.instance_email_minute_limit,
            )
            .field("ai_base_url", &self.ai_base_url)
            .field(
                "ai_api_key",
                &(!self.ai_api_key.is_empty()).then_some("<redacted>"),
            )
            .field("ai_models", &self.ai_models)
            .finish()
    }
}

impl Default for VoidProxyConfig {
    fn default() -> Self {
        Self {
            email_domain: String::new(),
            smtp_host: String::new(),
            smtp_port: None,
            smtp_security: SmtpSecurity::Starttls,
            smtp_username: None,
            smtp_password: None,
            email_recipients: EmailRecipientsPolicy::Verified,
            email_monthly_limit: 200,
            email_minute_limit: 10,
            instance_email_from_domains: Vec::new(),
            instance_email_monthly_limit: 3000,
            instance_email_minute_limit: 60,
            ai_base_url: String::new(),
            ai_api_key: String::new(),
            ai_models: String::new(),
        }
    }
}

impl VoidProxyConfig {
    /// Project mail is enabled when the SMTP relay host is configured (boot
    /// validation guarantees the shared sender domain is present too).
    /// With an empty sender domain project mail stays fully off even when
    /// the relay is set for instance mail below.
    pub fn email_enabled(&self) -> bool {
        !self.smtp_host.is_empty() && !self.email_domain.is_empty()
    }

    /// Instance mail (`POST /api/v1/email/send`) is enabled when the SMTP
    /// relay host is configured and a sender domain exists for it: either
    /// the shared project-mail domain or an explicit
    /// [`Self::instance_email_from_domains`] allowlist. An operator can
    /// therefore point the relay at instance-only sender domains without
    /// turning on tenant project mail (`<slug>@<domain>` stays refused
    /// while [`Self::email_domain`] is empty).
    pub fn instance_email_enabled(&self) -> bool {
        !self.smtp_host.is_empty()
            && (!self.email_domain.is_empty() || !self.instance_email_from_domains.is_empty())
    }

    /// The effective SMTP port: explicit override or the security default.
    pub fn effective_smtp_port(&self) -> u16 {
        self.smtp_port
            .unwrap_or_else(|| self.smtp_security.default_port())
    }

    /// The sender domains instance mail may send from: the explicit
    /// allowlist, or the shared mail domain when it is unset (an explicit
    /// empty value counts as unset: unsetting SMTP disables the route, so
    /// there is no way to spell "no sender domain").
    pub fn effective_instance_email_from_domains(&self) -> Vec<String> {
        if self.instance_email_from_domains.is_empty() && !self.email_domain.is_empty() {
            vec![self.email_domain.clone()]
        } else {
            self.instance_email_from_domains.clone()
        }
    }

    pub(crate) fn from_env(problems: &mut Vec<String>) -> Self {
        let smtp_security = match env::var("NOITE_SMTP_SECURITY") {
            Err(_) => SmtpSecurity::Starttls,
            Ok(v) if v.trim().is_empty() => SmtpSecurity::Starttls,
            Ok(v) => match SmtpSecurity::parse(&v) {
                Some(mode) => mode,
                None => {
                    problems.push(format!(
                        "NOITE_SMTP_SECURITY must be `starttls`, `tls` or `none`, got {:?}",
                        v.trim()
                    ));
                    SmtpSecurity::Starttls
                }
            },
        };
        let smtp_port = match env::var("NOITE_SMTP_PORT") {
            Err(_) => None,
            Ok(v) if v.trim().is_empty() => None,
            Ok(v) => match v.trim().parse::<u16>() {
                Ok(0) | Err(_) => {
                    problems.push(format!(
                        "NOITE_SMTP_PORT must be a port number (1-65535), got {:?}",
                        v.trim()
                    ));
                    None
                }
                Ok(port) => Some(port),
            },
        };
        let count = |var: &str, default: u32, problems: &mut Vec<String>| -> u32 {
            match env::var(var) {
                Err(_) => default,
                Ok(v) if v.trim().is_empty() => default,
                Ok(v) => match v.trim().parse::<u32>() {
                    Ok(n) => n,
                    Err(_) => {
                        problems.push(format!(
                            "{var} must be a non-negative whole number, got {:?}",
                            v.trim()
                        ));
                        default
                    }
                },
            }
        };
        let email_recipients = match env::var("NOITE_EMAIL_RECIPIENTS") {
            Err(_) => EmailRecipientsPolicy::Verified,
            Ok(v) if v.trim().is_empty() => EmailRecipientsPolicy::Verified,
            Ok(v) => match EmailRecipientsPolicy::parse(&v) {
                Some(policy) => policy,
                None => {
                    problems.push(format!(
                        "NOITE_EMAIL_RECIPIENTS must be `verified` or `any`, got {:?}",
                        v.trim()
                    ));
                    EmailRecipientsPolicy::Verified
                }
            },
        };
        let optional = |var: &str| -> Option<String> {
            env::var(var)
                .ok()
                .map(|v| {
                    if var == "NOITE_SMTP_PASSWORD" {
                        v
                    } else {
                        v.trim().to_string()
                    }
                })
                .filter(|v| !v.is_empty())
        };
        let email_domain: String = env::var("NOITE_EMAIL_DOMAIN")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let instance_email_from_domains: Vec<String> =
            env::var("NOITE_INSTANCE_EMAIL_FROM_DOMAINS")
                .map(|v| {
                    v.split([',', ' ', '\t', '\n', '\r'])
                        .map(|entry| entry.trim().trim_end_matches('.').to_ascii_lowercase())
                        .filter(|entry| !entry.is_empty())
                        .collect()
                })
                .unwrap_or_default();
        Self {
            email_domain,
            smtp_host: env::var("NOITE_SMTP_HOST")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            smtp_port,
            smtp_security,
            smtp_username: optional("NOITE_SMTP_USERNAME"),
            smtp_password: optional("NOITE_SMTP_PASSWORD"),
            email_recipients,
            email_monthly_limit: count("NOITE_EMAIL_MONTHLY_LIMIT", 200, problems),
            email_minute_limit: count("NOITE_EMAIL_MINUTE_LIMIT", 10, problems),
            instance_email_from_domains,
            instance_email_monthly_limit: count(
                "NOITE_INSTANCE_EMAIL_MONTHLY_LIMIT",
                3000,
                problems,
            ),
            instance_email_minute_limit: count("NOITE_INSTANCE_EMAIL_MINUTE_LIMIT", 60, problems),
            ai_base_url: env::var("NOITE_AI_BASE_URL")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            ai_api_key: env::var("NOITE_AI_API_KEY")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            ai_models: env::var("NOITE_AI_MODELS")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
        }
    }

    /// Whether AI is configured for this install (the base URL is set).
    pub fn ai_enabled(&self) -> bool {
        !self.ai_base_url.is_empty()
    }

    /// Boot validation for the proxy section, appended to `validate`'s
    /// problems: shapes first, then the cross-field rules that would
    /// otherwise fail only at send time. The runner itself sends mail, so a
    /// loopback SMTP sink with `none` security works in every tenancy; any
    /// remote relay in multi/cloud tenancy must still be publicly
    /// reachable (the previous SSRF/private-address policy).
    pub(crate) fn validate(&self, tenancy: Tenancy, problems: &mut Vec<String>) {
        if !self.email_domain.is_empty()
            && (self
                .email_domain
                .contains([' ', '\t', '\n', '\r', '@', '/'])
                || !self.email_domain.contains('.'))
        {
            problems.push(format!(
                "NOITE_EMAIL_DOMAIN must be a bare domain (e.g. `mail.example.com`), got {:?}",
                self.email_domain
            ));
        }
        for domain in &self.instance_email_from_domains {
            if domain.contains([' ', '\t', '\n', '\r', '@', '/']) || !domain.contains('.') {
                problems.push(format!(
                    "NOITE_INSTANCE_EMAIL_FROM_DOMAINS must hold bare domains (e.g. `mail.example.com`), got {domain:?}"
                ));
            }
        }
        if self.smtp_host.contains([' ', '\t', '\n', '\r', '/']) {
            problems.push(format!(
                "NOITE_SMTP_HOST must be a hostname or IP, got {:?}",
                self.smtp_host
            ));
        }
        for (var, value) in [
            ("NOITE_SMTP_USERNAME", self.smtp_username.as_deref()),
            ("NOITE_SMTP_PASSWORD", self.smtp_password.as_deref()),
        ] {
            if let Some(value) = value {
                if value.contains(['\r', '\n', '\0']) || value.len() > 512 {
                    problems.push(format!(
                        "{var} must be at most 512 characters with no control line breaks"
                    ));
                }
            }
        }
        if self.smtp_security == SmtpSecurity::None
            && !self.smtp_host.is_empty()
            && !is_loopback_host(&self.smtp_host)
        {
            problems.push(format!(
                "NOITE_SMTP_SECURITY=none is allowed only for loopback hosts (got {:?}); use `starttls` or `tls` for a remote relay",
                self.smtp_host
            ));
        }
        if !self.smtp_host.is_empty()
            && self.email_domain.is_empty()
            && self.instance_email_from_domains.is_empty()
        {
            problems.push(
                "NOITE_SMTP_HOST is set but neither NOITE_EMAIL_DOMAIN nor NOITE_INSTANCE_EMAIL_FROM_DOMAINS is set (instance mail needs an allowlisted sender domain)"
                    .into(),
            );
        }
        let smtp_refusal = if tenancy.enforces_isolation() && !self.smtp_host.is_empty() {
            if self.smtp_security == SmtpSecurity::None && is_loopback_host(&self.smtp_host) {
                None
            } else {
                proxy_egress_refusal(&self.smtp_host)
            }
        } else {
            None
        };
        if let Some(reason) = smtp_refusal {
            problems.push(format!(
                "NOITE_SMTP_HOST {:?} is unreachable in multi/cloud tenancy ({}; use a publicly reachable relay)",
                self.smtp_host, reason
            ));
        }
        if !self.ai_base_url.is_empty() {
            match reqwest::Url::parse(&self.ai_base_url) {
                Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
                    let host = url.host_str().unwrap_or("");
                    if url.scheme() == "http" && !is_loopback_host(host) {
                        problems.push(format!(
                            "NOITE_AI_BASE_URL uses a plaintext http endpoint; http is allowed only for loopback hosts (got {:?})",
                            self.ai_base_url
                        ));
                    }
                    let egress_refusal = if tenancy.enforces_isolation() {
                        proxy_egress_refusal(host).map(|reason| (host, reason))
                    } else {
                        None
                    };
                    if let Some((host, reason)) = egress_refusal {
                        problems.push(format!(
                            "NOITE_AI_BASE_URL host {:?} is unreachable from tenant fleets in multi/cloud tenancy ({}; fleet egress rejects loopback and private destinations, so use a publicly reachable endpoint)",
                            host, reason
                        ));
                    }
                }
                _ => problems.push(format!(
                    "NOITE_AI_BASE_URL must be an http(s) URL, got {:?}",
                    self.ai_base_url
                )),
            }
        }
        if !self.ai_models.is_empty() {
            match serde_json::from_str::<serde_json::Value>(&self.ai_models) {
                Ok(serde_json::Value::Object(map)) => {
                    for (model, target) in &map {
                        if target
                            .as_str()
                            .is_none_or(|upstream| upstream.trim().is_empty())
                        {
                            problems.push(format!(
                                "NOITE_AI_MODELS[{:?}] must map to a non-empty upstream model string",
                                model
                            ));
                        }
                    }
                }
                _ => problems.push(
                    "NOITE_AI_MODELS must be a JSON object mapping Void model names to upstream model names, e.g. `{\"@cf/meta/llama-3.3-70b-instruct-fp8-fast\":\"gpt-4o-mini\"}`"
                        .into(),
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use super::*;
    use crate::config::Config;
    /// Unset proxy section: email and AI off, the boot passes — the proxy
    /// still deploys (revalidate needs no operator config).
    #[test]
    fn void_proxy_defaults_to_disabled() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset proxy section must boot");
            let proxy = &cfg.void_proxy;
            assert_eq!(*proxy, VoidProxyConfig::default());
            assert!(proxy.email_domain.is_empty());
            assert!(proxy.smtp_host.is_empty());
            assert_eq!(proxy.smtp_port, None);
            assert_eq!(proxy.smtp_security, SmtpSecurity::Starttls);
            assert_eq!(proxy.smtp_username, None);
            assert_eq!(proxy.smtp_password, None);
            assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Verified);
            assert_eq!(proxy.email_monthly_limit, 200);
            assert_eq!(proxy.email_minute_limit, 10);
            assert!(!proxy.email_enabled());
            assert!(!proxy.ai_enabled());
            assert!(proxy.ai_base_url.is_empty());
            assert!(proxy.ai_api_key.is_empty());
            assert!(proxy.ai_models.is_empty());
        });
    }

    /// SMTP plus instance-only sender domains boots without the shared
    /// project-mail domain: project mail stays fully off while instance
    /// mail is on, so a tenant app can never send from the relay.
    #[test]
    fn smtp_with_instance_domains_boots_without_shared_domain() {
        with_env(
            &[
                ("NOITE_SMTP_HOST", "smtp.example.com"),
                (
                    "NOITE_INSTANCE_EMAIL_FROM_DOMAINS",
                    "outer.now, notify.outer.now",
                ),
            ],
            || {
                let cfg = Config::from_env().expect("instance-only relay must boot");
                let proxy = &cfg.void_proxy;
                assert!(proxy.email_domain.is_empty());
                assert!(!proxy.email_enabled());
                assert!(proxy.instance_email_enabled());
                assert_eq!(
                    proxy.effective_instance_email_from_domains(),
                    vec!["outer.now".to_string(), "notify.outer.now".to_string()]
                );
                assert!(crate::email::instance_smtp_params(&cfg).is_some());
                assert!(crate::email::smtp_params(&cfg).is_none());
            },
        );
    }

    /// SMTP with neither sender domain refuses the boot, naming the choice.
    #[test]
    fn smtp_without_any_sender_domain_refuses_boot() {
        with_env(&[("NOITE_SMTP_HOST", "smtp.example.com")], || {
            let err = Config::from_env().expect_err("relay with no sender domain must fail boot");
            let msg = format!("{err:#}");
            assert!(msg.contains("NOITE_INSTANCE_EMAIL_FROM_DOMAINS"), "{msg}");
        });
    }

    /// A fully configured section parses: SMTP relay fields, recipient
    /// policy, quotas and the operator AI settings pass through verbatim.
    #[test]
    fn void_proxy_full_config_parses() {
        with_env(
            &[
                ("NOITE_SMTP_HOST", "smtp.example.com"),
                ("NOITE_SMTP_PORT", "2525"),
                ("NOITE_SMTP_SECURITY", "tls"),
                ("NOITE_SMTP_USERNAME", " relay-user "),
                ("NOITE_SMTP_PASSWORD", " relay-pass "),
                ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ("NOITE_EMAIL_RECIPIENTS", "any"),
                ("NOITE_EMAIL_MONTHLY_LIMIT", "500"),
                ("NOITE_EMAIL_MINUTE_LIMIT", "25"),
                ("NOITE_AI_BASE_URL", "https://ai.example.com/v1"),
                ("NOITE_AI_API_KEY", "operator-key"),
                ("NOITE_AI_MODELS", r#"{"@cf/meta/llama":"gpt-4o-mini"}"#),
            ],
            || {
                let cfg = Config::from_env().expect("full proxy config must boot");
                let proxy = &cfg.void_proxy;
                assert_eq!(proxy.email_domain, "mail.example.com");
                assert_eq!(proxy.smtp_host, "smtp.example.com");
                assert_eq!(proxy.smtp_port, Some(2525));
                assert_eq!(proxy.smtp_security, SmtpSecurity::Tls);
                assert_eq!(proxy.smtp_username.as_deref(), Some("relay-user"));
                assert_eq!(proxy.smtp_password.as_deref(), Some(" relay-pass "));
                assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Any);
                assert_eq!(proxy.email_monthly_limit, 500);
                assert_eq!(proxy.email_minute_limit, 25);
                assert!(proxy.email_enabled());
                assert!(proxy.ai_enabled());
                assert_eq!(proxy.ai_base_url, "https://ai.example.com/v1");
                assert_eq!(proxy.ai_api_key, "operator-key");
                assert_eq!(proxy.ai_models, r#"{"@cf/meta/llama":"gpt-4o-mini"}"#);
            },
        );
    }

    /// Every malformed proxy value refuses the boot naming the var: modes,
    /// ports, flags, domain/host shapes, allowlist entries and the AI base
    /// URL/alias map — plus the cross-field rules (host without domain,
    /// plain without the allowance, non-loopback plaintext AI URLs).
    #[test]
    fn void_proxy_misconfiguration_fails_boot_naming_the_var() {
        let cases: &[(&[(&str, &str)], &str)] = &[
            (&[("NOITE_SMTP_SECURITY", "ssl")], "NOITE_SMTP_SECURITY"),
            (&[("NOITE_SMTP_PORT", "smtp")], "NOITE_SMTP_PORT"),
            (&[("NOITE_SMTP_PORT", "0")], "NOITE_SMTP_PORT"),
            (
                &[
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_SECURITY", "none"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ],
                "NOITE_SMTP_SECURITY",
            ),
            (
                &[("NOITE_EMAIL_DOMAIN", "not a domain")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[("NOITE_EMAIL_DOMAIN", "user@example.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            // A CR would inject an SMTP line through `EHLO ${domain}`.
            // (Interior: the parse trims the value's edges first.)
            (
                &[("NOITE_EMAIL_DOMAIN", "mail.exam\rple.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp example.com"),
                ],
                "NOITE_SMTP_HOST",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.exam\rple.com"),
                ],
                "NOITE_SMTP_HOST",
            ),
            (
                &[("NOITE_SMTP_HOST", "smtp.example.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_USERNAME", "user\rname"),
                ],
                "NOITE_SMTP_USERNAME",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_PASSWORD", "pass\nword"),
                ],
                "NOITE_SMTP_PASSWORD",
            ),
            (
                &[("NOITE_EMAIL_RECIPIENTS", "everyone")],
                "NOITE_EMAIL_RECIPIENTS",
            ),
            (
                &[("NOITE_EMAIL_MONTHLY_LIMIT", "many")],
                "NOITE_EMAIL_MONTHLY_LIMIT",
            ),
            (
                &[("NOITE_EMAIL_MINUTE_LIMIT", "-1")],
                "NOITE_EMAIL_MINUTE_LIMIT",
            ),
            (&[("NOITE_AI_BASE_URL", "not-a-url")], "NOITE_AI_BASE_URL"),
            (
                &[("NOITE_AI_BASE_URL", "ftp://ai.example.com/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (
                &[("NOITE_AI_BASE_URL", "http://ai.example.com/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (
                &[("NOITE_AI_BASE_URL", "http://nas.local:8080/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (&[("NOITE_AI_MODELS", "not json")], "NOITE_AI_MODELS"),
            (&[("NOITE_AI_MODELS", "[1]")], "NOITE_AI_MODELS"),
            (
                &[("NOITE_AI_MODELS", r#"{"m":{"upstream":1}}"#)],
                "NOITE_AI_MODELS",
            ),
            (&[("NOITE_AI_MODELS", r#"{"m":""}"#)], "NOITE_AI_MODELS"),
        ];
        for (vars, var) in cases {
            with_env(vars, || {
                let err = Config::from_env().expect_err("proxy misconfig must fail boot");
                let msg = format!("{:#}", err);
                assert!(msg.contains(var), "names {}: {}", var, msg);
            });
        }
        // The security parse is case-insensitive; `none` boots for a
        // loopback sink; blank optional fields stay absent.
        with_env(
            &[
                ("NOITE_SMTP_HOST", "127.0.0.1"),
                ("NOITE_SMTP_SECURITY", "NONE"),
                ("NOITE_SMTP_PORT", "2525"),
                ("NOITE_SMTP_USERNAME", " "),
                ("NOITE_SMTP_PASSWORD", ""),
                ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ("NOITE_EMAIL_RECIPIENTS", "ANY"),
                ("NOITE_EMAIL_MONTHLY_LIMIT", "0"),
                ("NOITE_EMAIL_MINUTE_LIMIT", "0"),
            ],
            || {
                let cfg = Config::from_env().expect("loopback none must boot");
                let proxy = &cfg.void_proxy;
                assert_eq!(proxy.smtp_security, SmtpSecurity::None);
                assert_eq!(proxy.effective_smtp_port(), 2525);
                assert_eq!(proxy.smtp_username, None);
                assert_eq!(proxy.smtp_password, None);
                assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Any);
                assert_eq!(proxy.email_monthly_limit, 0);
                assert_eq!(proxy.email_minute_limit, 0);
                assert!(proxy.email_enabled());
                assert!(!proxy.ai_enabled());
            },
        );
        // Security defaults: unset port follows the transport.
        let mut proxy = VoidProxyConfig {
            smtp_host: "smtp.example.com".into(),
            email_domain: "mail.example.com".into(),
            ..VoidProxyConfig::default()
        };
        assert_eq!(proxy.effective_smtp_port(), 587);
        proxy.smtp_security = SmtpSecurity::Tls;
        assert_eq!(proxy.effective_smtp_port(), 465);
        proxy.smtp_security = SmtpSecurity::None;
        assert_eq!(proxy.effective_smtp_port(), 25);
        // Plaintext `http` AI base URLs boot for loopback hosts without any
        // extra allowance flag.
        with_env(
            &[
                ("NOITE_AI_BASE_URL", "http://127.0.0.1:8080/v1"),
                ("NOITE_AI_API_KEY", "local-key"),
                ("NOITE_AI_MODELS", r#"{"@cf/m":"local-model"}"#),
            ],
            || {
                let cfg = Config::from_env().expect("http loopback base must boot");
                assert!(cfg.void_proxy.ai_enabled());
                assert_eq!(cfg.void_proxy.ai_api_key, "local-key");
            },
        );
    }

    /// In multi tenancy the proxy's upstreams must be publicly reachable:
    /// the proxy runs in the tenant fleet, whose egress policy rejects
    /// loopback/private destinations. Every refused form — loopback,
    /// private (v4 + ULA), link-local and CGNAT literals, `localhost`,
    /// `*.local`, `*.internal` and single-label names — fails the boot
    /// naming the var; the same values boot in single tenancy.
    #[test]
    fn void_proxy_multi_refuses_fleet_unreachable_upstreams() {
        // SMTP relay spellings: bare hosts plus the operator-written
        // `:port` and bracketed forms, which classify by their host part.
        let refused_relays = [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "127.0.0.1:2525",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "::ffff:10.0.0.1",
            "169.254.169.254",
            "fe80::1",
            "100.64.0.1",
            "0.0.0.0",
            "[::]",
            "100.127.255.255",
            "fc00::1",
            "fd12:3456::1",
            "localhost",
            "app.localhost",
            "smtp.local",
            "smtp.internal",
            "smtp",
        ];
        for host in refused_relays {
            with_env(
                &[
                    ("NOITE_TENANCY", "multi"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", host),
                ],
                || {
                    let err = Config::from_env().expect_err("multi must refuse the relay");
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("NOITE_SMTP_HOST"),
                        "names the var for {host:?}: {msg}"
                    );
                },
            );
            with_env(
                &[
                    ("NOITE_TENANCY", "single"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", host),
                ],
                || {
                    Config::from_env().expect("single keeps the relay it always allowed");
                },
            );
        }
        // AI base URLs on the same forms: both https private/loopback hosts
        // and http loopback hosts boot in single tenancy and fail in multi
        // because the tenant fleet egress policy cannot reach them.
        let refused_endpoints = [
            "https://127.0.0.1/v1",
            "https://[::1]/v1",
            "https://10.0.0.5/v1",
            "https://172.16.0.1/v1",
            "https://192.168.1.1/v1",
            "https://[::ffff:10.0.0.1]/v1",
            "https://169.254.169.254/v1",
            "https://[fe80::1]/v1",
            "https://100.64.0.1/v1",
            "https://[fd00::1]/v1",
            "https://localhost:11434/v1",
            "https://app.localhost/v1",
            "https://ai.local/v1",
            "https://ai.internal/v1",
            "https://modelserver/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:11434/v1",
        ];
        for endpoint in refused_endpoints {
            with_env(
                &[("NOITE_TENANCY", "multi"), ("NOITE_AI_BASE_URL", endpoint)],
                || {
                    let err = Config::from_env().expect_err("multi must refuse the endpoint");
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("NOITE_AI_BASE_URL"),
                        "names the var for {endpoint:?}: {msg}"
                    );
                },
            );
            with_env(
                &[("NOITE_TENANCY", "single"), ("NOITE_AI_BASE_URL", endpoint)],
                || {
                    Config::from_env().expect("single keeps the endpoint it always allowed");
                },
            );
        }
    }

    /// Public upstreams boot in both tenancies: names, public literals,
    /// and the addresses just outside each refused range. The bracketed
    /// public IPv6 endpoint pins that `url_host` yields the literal, not
    /// `[` (which would refuse as a single-label name).
    #[test]
    fn void_proxy_public_upstreams_boot_in_both_tenancies() {
        let relays = [
            "smtp.example.com",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.167.0.1",
            "169.253.0.1",
            "2606:4700:4700::1111",
        ];
        let endpoints = [
            "https://ai.example.com/v1",
            "https://8.8.8.8/v1",
            "https://100.128.0.1/v1",
            "https://[2606:4700:4700::1111]/v1",
        ];
        for tenancy in ["single", "multi"] {
            for host in relays {
                with_env(
                    &[
                        ("NOITE_TENANCY", tenancy),
                        ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                        ("NOITE_SMTP_HOST", host),
                    ],
                    || {
                        Config::from_env().expect("public relay must boot");
                    },
                );
            }
            for endpoint in endpoints {
                with_env(
                    &[("NOITE_TENANCY", tenancy), ("NOITE_AI_BASE_URL", endpoint)],
                    || {
                        Config::from_env().expect("public endpoint must boot");
                    },
                );
            }
        }
    }
}
