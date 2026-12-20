//! Telemetry, update-check and sandbox kill switches; CI enablement.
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
