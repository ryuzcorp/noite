//! Telemetry, update-check and sandbox kill switches; CI enablement.
//! Plus the opt-in OTLP collector export (`RUNNER_OTEL_COLLECTOR`): when set,
//! every fleet points its Cello traces at the operator's collector while the
//! bucket Parquet stream stays primary (see `crate::telemetry::metrics::otel_env`).
use std::env;
/// `NOITE_TELEMETRY` kill switch: `0`/`false`/`off` (case-insensitive) lock the
/// instance heartbeat off. Anything else — including unset — leaves it on
/// (opt-out).
pub fn parse_telemetry_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}
/// `NOITE_UPDATE_CHECK` force-off: `0`/`false`/`off` (case-insensitive) lock
/// the opt-out update check off. Anything else — including unset — leaves the
/// stored preference (on unless the admin disables it) in charge.
pub fn parse_update_check_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// `NOITE_SANDBOX` force-off: `0`/`false`/`off` (case-insensitive) disables
/// Sandbox containers for the whole install (no engine proxy, no relay, and
/// fleets get no `DOCKER_HOST`); deploys declaring `containers` are refused.
/// Anything else, including unset, leaves them on when an engine answers.
pub fn parse_sandbox_disabled(raw: Option<&str>) -> bool {
    parse_update_check_disabled(raw)
}

/// `DO_NOT_TRACK` (https://donottrack.sh): any non-empty value other than `0`
/// is a global opt-out and locks telemetry off.
pub fn parse_do_not_track(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| !v.is_empty() && v != "0")
}

/// OTLP exporter auth headers (`RUNNER_OTEL_HEADERS`, passed to fleets as
/// `OTEL_EXPORTER_OTLP_HEADERS`). Usually carries a collector auth token, so
/// `Debug` redacts the value; the fleet spawn reads it via [`OtelHeaders::expose`].
#[derive(Clone, Default)]
pub struct OtelHeaders(String);

impl OtelHeaders {
    /// The header list exactly as the operator wrote it (`name=value,...`).
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether any headers were configured.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for OtelHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OtelHeaders(<redacted>)")
    }
}

/// Parse `RUNNER_OTEL_COLLECTOR`: empty/unset disables the export (bucket sink
/// only, as before); otherwise an HTTP(S) collector base URL. Mirrors the
/// checks Cello's own `CELLO_OTEL` parsing applies (scheme, host, no
/// query/fragment) plus a userinfo refusal, so a value the fleet would refuse
/// to boot on fails here instead — with the operator's own config in front of
/// them. A refused value never echoes the raw string: a URL can carry
/// credentials in its userinfo, and those must not reach a boot log.
pub fn parse_otel_collector(raw: Option<&str>) -> Result<Option<String>, String> {
    let raw = raw.map(str::trim).filter(|v| !v.is_empty());
    let Some(value) = raw else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(value).map_err(|_| {
        format!("RUNNER_OTEL_COLLECTOR must be an http(s) collector base URL, got {value:?}")
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!(
            "RUNNER_OTEL_COLLECTOR must be an http(s) collector base URL, got {value:?}"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "RUNNER_OTEL_COLLECTOR must not contain userinfo (credentials in a URL would ride along to every fleet env)".into(),
        );
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "RUNNER_OTEL_COLLECTOR must be a bare collector base URL (no query or fragment), got {value:?}"
        ));
    }
    Ok(Some(url.as_str().trim_end_matches('/').to_string()))
}

/// Parse `RUNNER_OTEL_HEADERS` (`name=value` pairs, comma-separated — the
/// `OTEL_EXPORTER_OTLP_HEADERS` shape Cello parses fleet-side). Empty/unset
/// means no headers. Malformed pairs fail boot here rather than failing every
/// fleet's Cello boot. The value is secret-bearing (collector auth tokens),
/// so errors name the offending pair only, never the whole list.
pub fn parse_otel_headers(raw: Option<&str>) -> Result<OtelHeaders, String> {
    let raw = raw.map(str::trim).filter(|v| !v.is_empty());
    let Some(value) = raw else {
        return Ok(OtelHeaders::default());
    };
    for (index, pair) in value
        .split(',')
        .filter(|pair| !pair.trim().is_empty())
        .enumerate()
    {
        let bad = pair
            .split_once('=')
            .is_none_or(|(name, _)| name.trim().is_empty());
        if bad {
            // The entry index, not the entry: the value may hold a secret.
            return Err(format!(
                "RUNNER_OTEL_HEADERS entry {} must be name=value",
                index + 1
            ));
        }
    }
    Ok(OtelHeaders(value.to_string()))
}
/// Noite CI's kill switch: unset or blank is on (the config file is opt-in),
/// `0`/`false`/`off` is off, `1`/`true`/`on` is on, and anything else is a
/// boot problem (same strictness as `env_flag`, different default).
pub(crate) fn ci_enabled_from_env(problems: &mut Vec<String>) -> bool {
    let raw = match env::var("RUNNER_CI") {
        Err(_) => return true,
        Ok(v) if v.trim().is_empty() => return true,
        Ok(v) => v,
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => {
            problems.push(format!(
                "RUNNER_CI must be `1`, `true`, `on`, `0`, `false` or `off` (or unset), got {:?}",
                raw.trim()
            ));
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use super::*;
    use crate::config::{config_for_tests, Config};
    #[test]
    fn ci_defaults_and_overrides() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(cfg.ci_enabled);
            assert_eq!(cfg.ci_default_image, "oven/bun:1.4.4");
            assert!(cfg
                .ci_allowed_images
                .iter()
                .any(|image| image == "oven/bun:1.4.4"));
            assert_eq!(cfg.ci_network, "bridge");
            assert_eq!(cfg.ci_docker_bin, "docker");
        });
        with_env(
            &[
                ("RUNNER_CI", "0"),
                ("RUNNER_CI_IMAGE", "node:24-bookworm-slim"),
                ("RUNNER_CI_IMAGES", "other:1"),
                ("RUNNER_CI_NETWORK", "none"),
                ("RUNNER_CI_DOCKER_BIN", "podman"),
            ],
            || {
                let cfg = Config::from_env().expect("overrides boot");
                assert!(!cfg.ci_enabled);
                assert_eq!(cfg.ci_default_image, "node:24-bookworm-slim");
                // The default image is always allowed, plus the explicit one.
                assert!(cfg
                    .ci_allowed_images
                    .iter()
                    .any(|image| image == "node:24-bookworm-slim"));
                assert!(cfg.ci_allowed_images.iter().any(|image| image == "other:1"));
                assert_eq!(cfg.ci_network, "none");
                assert_eq!(cfg.ci_docker_bin, "podman");
            },
        );
    }

    #[test]
    fn ci_bad_network_and_flag_are_boot_problems() {
        with_env(&[("RUNNER_CI_NETWORK", "host")], || {
            let error = Config::from_env().expect_err("a bad CI network must not boot");
            assert!(format!("{error:#}").contains("RUNNER_CI_NETWORK"));
        });
        with_env(&[("RUNNER_CI", "yes")], || {
            let error = Config::from_env().expect_err("a bad CI flag must not boot");
            assert!(format!("{error:#}").contains("RUNNER_CI"));
        });
    }

    #[test]
    fn telemetry_kill_switches_parse() {
        for raw in ["0", "false", "off", " OFF ", "False"] {
            assert!(
                parse_telemetry_disabled(Some(raw)),
                "{raw:?} disables telemetry"
            );
        }
        for raw in ["1", "true", "on", "", "yes"] {
            assert!(
                !parse_telemetry_disabled(Some(raw)),
                "{raw:?} does not disable telemetry"
            );
        }
        assert!(!parse_telemetry_disabled(None), "unset leaves it enabled");

        for raw in ["1", "true", "yes", "false", " 1 "] {
            assert!(parse_do_not_track(Some(raw)), "{raw:?} opts out");
        }
        for raw in ["0", "", "  "] {
            assert!(!parse_do_not_track(Some(raw)), "{raw:?} does not opt out");
        }
        assert!(!parse_do_not_track(None), "unset does not opt out");
    }

    #[test]
    fn otel_collector_parses_and_validates() {
        assert_eq!(parse_otel_collector(None), Ok(None));
        assert_eq!(parse_otel_collector(Some("")), Ok(None));
        assert_eq!(parse_otel_collector(Some("  ")), Ok(None));
        assert_eq!(
            parse_otel_collector(Some("https://collector.example:4318")),
            Ok(Some("https://collector.example:4318".into()))
        );
        assert_eq!(
            parse_otel_collector(Some("http://10.0.0.7:4318/v1/traces/")),
            Ok(Some("http://10.0.0.7:4318/v1/traces".into()))
        );
        for bad in [
            "collector.example:4318",
            "udp://collector.example:4318",
            "https://",
            "https://collector.example/x?token=1",
            "https://collector.example/x#frag",
        ] {
            assert!(
                parse_otel_collector(Some(bad)).is_err(),
                "{bad:?} must refuse boot"
            );
        }
        // Userinfo carries credentials: refused, and the error must not echo
        // the URL back into the boot log.
        let error = parse_otel_collector(Some("https://user:pass@collector.example"))
            .expect_err("userinfo must refuse boot");
        assert!(error.contains("userinfo"), "{error}");
        assert!(!error.contains("pass"), "{error}");
    }

    #[test]
    fn otel_headers_parse_and_stay_redacted() {
        assert!(parse_otel_headers(None).expect("unset").is_empty());
        assert!(parse_otel_headers(Some("")).expect("blank").is_empty());
        let headers =
            parse_otel_headers(Some("Authorization=Bearer tok, x-team = acme ")).expect("pairs");
        assert!(!headers.is_empty());
        assert_eq!(headers.expose(), "Authorization=Bearer tok, x-team = acme");
        assert_eq!(format!("{headers:?}"), "OtelHeaders(<redacted>)");
        assert!(
            parse_otel_headers(Some("Authorization")).is_err(),
            "a pair without `=` must refuse boot"
        );
        assert!(
            parse_otel_headers(Some("=tok")).is_err(),
            "an empty name must refuse boot"
        );
    }

    #[test]
    fn otel_headers_never_leak_through_config_debug() {
        let mut cfg = config_for_tests();
        cfg.otel_headers =
            parse_otel_headers(Some("Authorization=Bearer super-secret")).expect("pairs");
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    fn otel_misconfig_refuses_boot() {
        with_env(
            &[("RUNNER_OTEL_COLLECTOR", "udp://collector.example:4318")],
            || {
                let error = Config::from_env().expect_err("a bad collector must not boot");
                assert!(format!("{error:#}").contains("RUNNER_OTEL_COLLECTOR"));
            },
        );
        with_env(
            &[("RUNNER_OTEL_HEADERS", "Authorization=Bearer op")],
            || {
                let error =
                    Config::from_env().expect_err("headers without a collector must not boot");
                assert!(format!("{error:#}").contains("RUNNER_OTEL_COLLECTOR"));
            },
        );
        with_env(
            &[
                ("RUNNER_OTEL_COLLECTOR", "https://collector.example:4318"),
                ("RUNNER_OTEL_HEADERS", "Authorization=Bearer op"),
            ],
            || {
                let cfg = Config::from_env().expect("a valid pair boots");
                assert_eq!(
                    cfg.otel_collector.as_deref(),
                    Some("https://collector.example:4318")
                );
                assert!(!cfg.otel_headers.is_empty());
            },
        );
    }

    #[test]
    fn telemetry_lock_precedence() {
        let mut cfg = config_for_tests();
        // localhost (the test default) is a local domain.
        assert_eq!(cfg.telemetry_lock_reason(), Some("local domain"));

        cfg.base_domain = "noite.now".into();
        assert_eq!(cfg.telemetry_lock_reason(), None, "a public domain is open");

        cfg.do_not_track = true;
        assert_eq!(cfg.telemetry_lock_reason(), Some("DO_NOT_TRACK"));

        // NOITE_TELEMETRY=0 is listed first and wins over DO_NOT_TRACK.
        cfg.telemetry_disabled = true;
        assert_eq!(cfg.telemetry_lock_reason(), Some("NOITE_TELEMETRY=0"));

        // A lock from env holds even on a public domain.
        cfg.do_not_track = false;
        assert_eq!(cfg.telemetry_lock_reason(), Some("NOITE_TELEMETRY=0"));
    }
}
