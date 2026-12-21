//! Tenancy profile selection and vocabulary.
use super::common::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tenancy {
    Single,
    Multi,
    /// Full managed-cloud platform profile (stack spec §4.4): every multi
    /// check plus one uid per project for fleets and builds, per-project
    /// cgroup caps, a per-project egress fence, scoped R2 credentials and
    /// fail-closed `/ready`, with every Noite platform surface enabled.
    /// Explicit opt-in only, never the default.
    Cloud,
}

impl Tenancy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tenancy::Single => "single",
            Tenancy::Multi => "multi",
            Tenancy::Cloud => "cloud",
        }
    }

    /// Whether this mode enforces tenant isolation at all: multi and
    /// cloud fail closed on missing containment, single only warns.
    pub fn enforces_isolation(&self) -> bool {
        !matches!(self, Tenancy::Single)
    }

    pub fn is_cloud(&self) -> bool {
        matches!(self, Tenancy::Cloud)
    }

    pub fn is_single(&self) -> bool {
        matches!(self, Tenancy::Single)
    }
}
/// Default instance accepted wrangler config keys (stack spec §4.6): the
/// ported Outer `ACCEPTED_CONFIG_KEYS` vocabulary
/// (`crates/outer/src/deploy/pipeline.rs`). `release`/`build` are not
/// listed: the runner consumes and strips them before the check runs.
pub const DEFAULT_ACCEPTED_CONFIG_KEYS: &[&str] = &[
    "$schema",
    "name",
    "main",
    "no_bundle",
    "compatibility_date",
    "compatibility_flags",
    "durable_objects",
    "migrations",
    "assets",
    "services",
    "triggers",
    "vars",
    "ai",
    "send_email",
    "version_metadata",
    "limits",
    "placement",
    "d1_databases",
    "kv_namespaces",
    "queues",
    "oidc_tokens",
    "federated_credentials",
    "workflows",
    "r2_buckets",
    "worker_loaders",
    "containers",
    "define",
    "rules",
];
pub(crate) fn parse_tenancy(raw: Option<&str>, base_domain: &str) -> Result<Tenancy, String> {
    let raw = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_ascii_lowercase());
    match raw.as_deref() {
        Some("single") => Ok(Tenancy::Single),
        Some("multi") => Ok(Tenancy::Multi),
        Some("cloud") => Ok(Tenancy::Cloud),
        Some(other) => Err(format!(
            "NOITE_TENANCY={other:?} is not a valid tenancy (expected `single`, `multi` or `cloud`)"
        )),
        None => Ok(if is_localhost_domain(base_domain) {
            Tenancy::Single
        } else {
            Tenancy::Multi
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::super::common::{with_env, with_env_locked, ENV_LOCK};
    use super::super::fleet::APP_UID_BASE;
    use super::*;
    use crate::config::{config_for_tests, Config};
    use crate::credentials::{Credentials, ProviderSetting, StoreAccess};
    #[test]
    fn tenancy_defaults_single_on_the_localhost_family() {
        assert_eq!(parse_tenancy(None, "localhost"), Ok(Tenancy::Single));
        assert_eq!(parse_tenancy(None, "noite.localhost"), Ok(Tenancy::Single));
        assert_eq!(parse_tenancy(None, "noite.now"), Ok(Tenancy::Multi));
        assert_eq!(
            parse_tenancy(Some("multi"), "noite.localhost"),
            Ok(Tenancy::Multi)
        );
        assert_eq!(
            parse_tenancy(Some("single"), "noite.now"),
            Ok(Tenancy::Single)
        );
    }

    #[test]
    fn tenancy_cloud_is_explicit_opt_in() {
        // Cloud is never the default: strangers need an explicit decision.
        assert_eq!(parse_tenancy(None, "noite.now"), Ok(Tenancy::Multi));
        assert_eq!(
            parse_tenancy(Some("cloud"), "noite.now"),
            Ok(Tenancy::Cloud)
        );
        assert_eq!(
            parse_tenancy(Some("cloud"), "noite.localhost"),
            Ok(Tenancy::Cloud)
        );
        assert_eq!(
            parse_tenancy(Some(" CLOUD "), "noite.now"),
            Ok(Tenancy::Cloud)
        );
        // Retired profile names are rejected, never aliased.
        for invalid in ["hosted", " HOSTED ", "cloudy"] {
            assert!(
                parse_tenancy(Some(invalid), "noite.now").is_err(),
                "{invalid}"
            );
        }
        assert!(Tenancy::Cloud.enforces_isolation());
        assert!(Tenancy::Cloud.is_cloud());
        assert!(Tenancy::Multi.enforces_isolation());
        assert!(!Tenancy::Multi.is_cloud());
        assert!(!Tenancy::Single.enforces_isolation());
    }

    #[test]
    fn invalid_tenancy_refuses_boot() {
        for value in ["hosted", "bogus"] {
            with_env(&[("NOITE_TENANCY", value)], || {
                let error = Config::from_env().expect_err("unknown tenancy must refuse boot");
                assert!(
                    format!("{error:#}").contains("NOITE_TENANCY"),
                    "the refusal names the variable: {error:#}"
                );
            });
        }
    }

    #[test]
    fn cloud_tenancy_validates_its_uid_range() {
        let mut cfg = config_for_tests();
        cfg.tenancy = Tenancy::Cloud;
        // The test cfg carries no app range: cloud refuses without one.
        assert!(cfg.validate().is_err(), "cloud without an app range");
        cfg.app_uid_base = Some(APP_UID_BASE);
        assert!(cfg.validate().is_ok(), "cloud with the default range");
        // The per-project range must not take another range's uids.
        cfg.app_uid_base = Some(10030);
        cfg.app_uid_range = 1024;
        assert!(cfg.validate().is_err(), "app range over build range");
        cfg.app_uid_base = Some(10020);
        cfg.app_uid_range = 1;
        assert!(cfg.validate().is_err(), "app range over fleet uid");
        // System users stay out of the tenant range.
        cfg.app_uid_base = Some(999);
        assert!(cfg.validate().is_err(), "app range under 100000");
        cfg.app_uid_base = Some(APP_UID_BASE);
        cfg.app_uid_range = 1_000_000;
        assert!(cfg.validate().is_err(), "app range past 600000");
        // Zero range refuses in every mode.
        cfg.app_uid_range = 0;
        assert!(cfg.validate().is_err(), "empty app range");
    }

    #[test]
    fn cloud_tenancy_refuses_root_bucket_credentials() {
        let store = StoreAccess {
            endpoint: "http://rustfs:9000".into(),
            identity_endpoint: "http://rustfs:9000".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        };
        let mut cfg = config_for_tests();
        cfg.tenancy = Tenancy::Cloud;
        cfg.app_uid_base = Some(APP_UID_BASE);
        // `auto` against an unidentified store is undecided here: the boot
        // probe decides, and main.rs re-checks with the same helper.
        assert!(cfg.validate().is_ok(), "undecided auto still validates");
        assert!(
            cfg.cloud_credentials_refusal().is_some(),
            "the unresolved case refuses once the probe has run"
        );
        cfg.credentials = Credentials::configure(ProviderSetting::Rustfs, &store, "noite");
        assert!(cfg.validate().is_ok(), "scoped credentials boot");
        assert!(cfg.cloud_credentials_refusal().is_none());
        // Explicit root, and R2 with no temporary-credentials inputs, both
        // resolve to root and refuse instead of booting with warnings.
        for root in [
            Credentials::Root {
                reason: "NOITE_CREDENTIAL_PROVIDER=root".into(),
            },
            Credentials::configure(ProviderSetting::R2, &store, "noite"),
        ] {
            cfg.credentials = root;
            let error = cfg.validate().expect_err("cloud refuses root keys");
            let message = format!("{error:#}");
            assert!(
                message.contains("NOITE_TENANCY=cloud requires prefix-scoped bucket credentials"),
                "{message}"
            );
            assert!(
                message.contains("NOITE_R2_API_TOKEN"),
                "the refusal names the R2 fix: {message}"
            );
            assert!(cfg.cloud_credentials_refusal().is_some());
        }
        // Outside cloud the same provider is the explicit, warned mode.
        for tenancy in [Tenancy::Multi, Tenancy::Single] {
            cfg.tenancy = tenancy;
            assert!(
                cfg.validate().is_ok(),
                "{} keeps the root mode",
                tenancy.as_str()
            );
            assert!(cfg.cloud_credentials_refusal().is_none());
        }
    }

    #[test]
    fn state_prefix_trailing_slash_is_normalized() {
        with_env(&[("NOITE_STATE_PATH_PREFIX", "/.outer/")], || {
            let cfg = Config::from_env().expect("state prefix");
            assert_eq!(cfg.state_path_prefix, "/.outer");
        });
        with_env(&[("NOITE_STATE_PATH_PREFIX", "/")], || {
            assert!(Config::from_env().is_err(), "the whole site is reserved");
        });
    }

    #[test]
    fn cookie_prefix_blank_is_unset_but_garbage_refuses() {
        // Compose forwards `NOITE_COOKIE_PREFIX:` as absent when unset, and
        // every other reader treats blank as unset: an explicit empty keeps
        // the default instead of refusing the boot.
        with_env(&[("NOITE_COOKIE_PREFIX", "")], || {
            let cfg = Config::from_env().expect("blank prefix boots");
            assert_eq!(cfg.cookie_prefix, "__Host-n.");
        });
        with_env(&[("NOITE_COOKIE_PREFIX", "  ")], || {
            let cfg = Config::from_env().expect("whitespace prefix boots");
            assert_eq!(cfg.cookie_prefix, "__Host-n.");
        });
        with_env(&[("NOITE_COOKIE_PREFIX", "nope")], || {
            let error = Config::from_env().expect_err("bare prefix must not boot");
            assert!(
                format!("{error:#}").contains("NOITE_COOKIE_PREFIX"),
                "the refusal names the var: {error:#}"
            );
        });
    }

    #[test]
    fn cookie_isolation_defaults_on_for_multi_and_cloud() {
        // Hostile strangers share base domains in every multi-tenant mode:
        // multi and cloud boot isolated unless the operator opts out.
        with_env(&[("NOITE_TENANCY", "cloud")], || {
            let cfg = Config::from_env().expect("cloud boots");
            assert!(cfg.cookie_isolation, "cloud defaults to isolation on");
        });
        with_env(&[("NOITE_TENANCY", "multi")], || {
            let cfg = Config::from_env().expect("multi boots");
            assert!(cfg.cookie_isolation, "multi defaults to isolation on");
        });
        // Single is one operator's own apps: opt-in only, as before.
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(!cfg.cookie_isolation, "single stays opt-in");
        });
        // Explicit opt-out boots in either multi-tenant mode (the boot log
        // warns, `/ready` reports); explicit opt-in works in single; garbage
        // refuses the boot.
        with_env(
            &[("NOITE_TENANCY", "cloud"), ("NOITE_COOKIE_ISOLATION", "0")],
            || {
                let cfg = Config::from_env().expect("explicit opt-out boots");
                assert!(!cfg.cookie_isolation);
            },
        );
        with_env(
            &[
                ("NOITE_TENANCY", "multi"),
                ("NOITE_COOKIE_ISOLATION", "off"),
            ],
            || {
                let cfg = Config::from_env().expect("explicit multi opt-out boots");
                assert!(!cfg.cookie_isolation);
            },
        );
        with_env(&[("NOITE_COOKIE_ISOLATION", "yes")], || {
            let cfg = Config::from_env().expect("explicit single opt-in boots");
            assert!(cfg.cookie_isolation);
        });
        with_env(
            &[
                ("NOITE_TENANCY", "cloud"),
                ("NOITE_COOKIE_ISOLATION", "bogus"),
            ],
            || {
                let error = Config::from_env().expect_err("garbage must not boot");
                assert!(
                    format!("{error:#}").contains("NOITE_COOKIE_ISOLATION"),
                    "the refusal names the flag: {error:#}"
                );
            },
        );
    }

    #[test]
    fn with_env_seals_noite_tenancy_both_ways() {
        // A caller-shell value must not leak in, and a test-set value must
        // not leak out (NOITE_TENANCY sits outside STRICT_NUMERIC_VARS). The
        // whole test — the value it reads first, every `with_env` call, and
        // the restore — is one critical section: saving the initial value
        // outside `ENV_LOCK` let a parallel test's restore delete the value
        // this test had just set (`left: Err(NotPresent)` on a good day, a
        // tenancy leak into another test's `from_env` on a bad one).
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let initial = env::var("NOITE_TENANCY").ok();
        env::set_var("NOITE_TENANCY", "single");
        with_env_locked(&[], || {
            assert!(env::var("NOITE_TENANCY").is_err());
        });
        assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("single"));
        with_env_locked(&[("NOITE_TENANCY", "multi")], || {
            assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("multi"));
        });
        assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("single"));
        match initial {
            Some(v) => env::set_var("NOITE_TENANCY", v),
            None => env::remove_var("NOITE_TENANCY"),
        }
    }
}
