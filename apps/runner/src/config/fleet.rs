//! Fleet capacity defaults, build sizing, uid ranges, cpu quota.
use std::env;

use super::common::*;
/// Scale-to-zero's derived idle threshold in seconds: a small box cannot
/// afford resident fleets — a measured tenant fleet is ~40-50 MB, so a dozen
/// idle apps take a gigabyte of a 2 GiB host, and a cold wake costs ~1.33 s —
/// so <= 2 GiB sleeps after 15 min. Bigger hosts keep the previous tiers: a
/// 4 GiB box can hold the fleet of a small install, and 24 h is the least
/// surprising default where memory is not the constraint. Only an unset
/// threshold derives — an explicit `RUNNER_SLEEP_AFTER_MIN` or
/// `RUNNER_SLEEP_AFTER_H` (including 0, which disables) always wins.
pub(crate) fn sleep_after_default_s(total_bytes: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    match total_bytes {
        Some(total) if total <= 2 * GIB => 15 * 60,
        Some(total) if total <= 4 * GIB => 6 * 3600,
        _ => 24 * 3600,
    }
}

/// How often the sleep sweep runs by default (`RUNNER_SLEEP_SWEEP_S`): a
/// quarter of the threshold, so an idle app parks within a quarter of its
/// window of the threshold rather than up to an hour late (an hourly sweep
/// over 15 min would park between 15 and 75 min), floored at five minutes so
/// a tiny threshold does not turn the tick into a hot loop, and capped at the
/// previous hour for the long tiers.
pub(crate) fn sleep_sweep_default_s(sleep_after_s: u64) -> u64 {
    (sleep_after_s / 4).clamp(5 * 60, 3600)
}

/// The longest configurable idle threshold: 30 days, matching the per-app
/// override's ceiling. The sweep turns a threshold into a `chrono::Duration`
/// from an `i64` cast, so an unbounded env value would wrap negative (park
/// immediately) or panic (and leave the sweep latched off); `0` means never.
/// A larger install-wide value is clamped at boot, never refused: an operator
/// who wrote `8760` (`1` year, meaning "never") must not lose the install on
/// upgrade.
pub(crate) const MAX_SLEEP_AFTER_S: i64 = 2_592_000;

/// The operator's idle threshold in seconds: `RUNNER_SLEEP_AFTER_MIN` (minutes)
/// if set, else `RUNNER_SLEEP_AFTER_H` (hours), else the derived default.
/// Minutes are the finer knob the 15-minute default needs, so they win when
/// both are set (compose installs may carry an hours value from an older
/// install); either knob set to `0` disables sleeping install-wide. Blank
/// counts as unset.
pub(crate) fn sleep_after_setting_s(default_s: u64, problems: &mut Vec<String>) -> u64 {
    let set = |key: &str| env::var(key).map(|v| !v.trim().is_empty()).unwrap_or(false);
    // Both knobs are parsed when set (a malformed one is a boot problem even
    // if the other wins), and `0` on either is the install-wide master off —
    // the operator who disables sleeping must not be overruled by the other
    // knob.
    let minutes = set("RUNNER_SLEEP_AFTER_MIN").then(|| {
        env_num(
            "RUNNER_SLEEP_AFTER_MIN",
            default_s / 60,
            "a non-negative integer",
            problems,
        )
    });
    let hours = set("RUNNER_SLEEP_AFTER_H").then(|| {
        env_num(
            "RUNNER_SLEEP_AFTER_H",
            default_s / 3600,
            "a non-negative integer",
            problems,
        )
    });
    if minutes == Some(0) || hours == Some(0) {
        return 0;
    }
    let (var, value, seconds) = match (minutes, hours) {
        (Some(minutes), _) => (
            "RUNNER_SLEEP_AFTER_MIN",
            minutes,
            minutes.saturating_mul(60),
        ),
        (None, Some(hours)) => ("RUNNER_SLEEP_AFTER_H", hours, hours.saturating_mul(3600)),
        (None, None) => return default_s,
    };
    if seconds <= MAX_SLEEP_AFTER_S as u64 {
        return seconds;
    }
    // One warning, then the clamp: a value past the ceiling must not refuse
    // boot (an upgrade would strand an install that wrote `8760`), and it
    // must not reach the sweep's `i64` cast either.
    tracing::warn!(
        "{var}={value} is past the 30-day sleep ceiling; clamping the idle threshold to {MAX_SLEEP_AFTER_S} s"
    );
    MAX_SLEEP_AFTER_S as u64
}

/// A per-fleet local cache's derived cap: a sixteenth of the detected memory,
/// clamped 64..512 MiB (128 when unreadable). Cello's 2 GiB default is sized
/// for one big node; four fleets sharing a 2 GB box are not.
pub(crate) fn fleet_local_cache_default_mb(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes else {
        return 128;
    };
    (total / 16 / (1024 * 1024)).clamp(64, 512)
}

/// The container-wide Cello shed threshold for installs whose fleets share
/// one cgroup: 75% of the detected memory, clamped 256..8192 MiB, 0 (Cello's
/// own default) when memory is unreadable. Leaving the last quarter for the
/// runner, Caddy, RustFS and the deploying app is what keeps the
/// kernel OOM-killer out of it; over the threshold Cello answers 503 instead.
pub(crate) fn container_shed_default_mb(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes else {
        return 0;
    };
    (total * 3 / 4 / (1024 * 1024)).clamp(256, 8192)
}

/// Fleets started per reconcile pass: one on a small box, two otherwise.
pub(crate) fn fleet_spawn_batch_default(cores: usize) -> u32 {
    if cores <= 2 {
        1
    } else {
        2
    }
}

/// Concurrent tenant deploys: one on a small box, two otherwise.
pub(crate) fn build_concurrency_default(cores: usize) -> u32 {
    if cores <= 2 {
        1
    } else {
        2
    }
}

/// A tenant build's (install, build, release) derived memory cap: half the
/// detected memory, clamped 512..4096 MiB (1024 when unreadable). A Vite /
/// Rolldown build of a Void app peaks around 1.3 GiB; on a 2 GB box the
/// other half is already the runner, Caddy, RustFS and the fleets, so the
/// build is OOM-killed inside its own leaf — failably, with the rest of the
/// install still serving — rather than thrashing the host. Operators with a
/// bigger box raise `RUNNER_BUILD_MEMORY_MB`, or deploy a prebuilt dist from
/// CI so the host only unzips it.
pub(crate) fn build_memory_default_mb(total_bytes: Option<u64>, concurrency: u32) -> u64 {
    let Some(total) = total_bytes else {
        return 1024;
    };
    let total_mb = total / (1024 * 1024);
    let builds = u64::from(concurrency.max(1));
    // Leave a real resident floor: the runner, Caddy, the bundled RustFS
    // (measured ~525 MB after a restart) and the fleets live outside the
    // build's leaf. Half the box ignored them: on a 2 GB install the build
    // could hold ~1 GiB while RustFS and the fleets already held ~1 GB, and
    // the box thrashed until SSH stopped answering. A quarter (at least
    // 1 GiB) stays resident; a 2 GB box then gives one build ~933 MiB.
    // A 1.6 GiB box gets 613 MiB, below the measured ~1.3-1.5 GiB a Vite 8 /
    // Rolldown Void build needs: that is what the leaf's swap allowance
    // (`build_swap_default_mb`) is for, not a reason to lower the floor.
    let reserve = (total_mb / 4).max(1024);
    (total_mb.saturating_sub(reserve) / builds).clamp(512, 4096)
}

/// A build leaf's swap allowance in MiB (`RUNNER_BUILD_SWAP_MB`): the host's
/// swap split across the build slots, `0` when the box has none. The RAM cap
/// stays the guard for the resident services; the overflow swaps (bounded by
/// the leaf's `memory.swap.max`) so a build larger than the box's free RAM
/// can finish instead of thrashing at the cap until the step timeout. A leaf
/// that exhausts RAM and swap is still failed by the exec watchdog. Fleets
/// keep zero swap: a tenant must never push its working set into host swap.
pub(crate) fn build_swap_default_mb(swap_bytes: Option<u64>, concurrency: u32) -> u64 {
    let Some(swap) = swap_bytes else {
        return 0;
    };
    let swap_mb = swap / (1024 * 1024);
    (swap_mb / u64::from(concurrency.max(1))).min(4096)
}
/// First uid of the reserved per-app build range. The range must not overlap
/// the fleet uid (10020) or a system user, and is baked into the image's
/// `/etc/passwd` (docker/Dockerfile) because Node's `os.userInfo()` throws
/// for a uid with no passwd entry.
pub const BUILD_UID_BASE: u32 = 10030;
/// First uid of the reserved per-project range for cloud tenancy (stack
/// spec §4.4). One uid per project covers its fleets AND its builds — the
/// shared fleet uid plus cgroup attribution is not enough against hostile
/// tenants. Must not overlap the build range or a system user; unlike the
/// baked build range it is operator-configured, so `crate::fleet::cloud_uids`
/// materializes it into `/etc/passwd`/`/etc/group` at boot (Node's
/// `os.userInfo()` throws for a uid with no passwd entry).
pub const APP_UID_BASE: u32 = 200_000;
/// Projects covered by the cloud uid range (one uid per project).
pub const APP_UID_RANGE: u32 = 1024;
/// Lowest cloud project uid: system and container users live below.
pub const APP_UID_MIN: u32 = 100_000;
/// Cloud project uids stay below this: container runtimes hand out subuids
/// from 600000 up. Boot also refuses to materialize an end past it.
pub const APP_UID_MAX_END: u32 = 600_000;
/// Apps covered by the build uid range (one uid per app).
pub const BUILD_UID_RANGE: u32 = 1024;
/// Dedicated uid/gid of the platform source node (SPEC, Tenant isolation).
/// The node hosts every project's source repo, the operator token, the push
/// webhook secret and the platform bucket credentials, so it must never
/// share an identity with a tenant: a sandbox escape to the fleet uid
/// (10020) or any build/app uid must not be able to read its state dir.
/// The value sits between the fleet uid and the build range — outside every
/// tenant fleet/build/cloud range — and is baked into the image's
/// `/etc/passwd`/`/etc/group` (docker/Dockerfile) like the fleet user.
/// Operator-configured ranges that would cover it refuse the boot in
/// `Config::validate`.
pub const PLATFORM_UID: u32 = 10025;

/// The runner's own API, as Caddy reaches it for `api.` and `git.`.
pub const API_UPSTREAM: &str = "127.0.0.1:8080";
/// Default per-fleet `cpu.max` (`quota period`): half a core, the Outer
/// `OUTER_FLEET_CPU_MAX` default.
pub const FLEET_CPU_MAX_DEFAULT: &str = "50000 100000";

/// Split a validated `cpu.max` value (`<quota> <period>` or `max <period>`).
/// `None` on anything else (only a hand-built Config can hold that).
pub(crate) fn cpu_max_parts(raw: &str) -> Option<(Option<u64>, u64)> {
    match raw.split_whitespace().collect::<Vec<_>>().as_slice() {
        [quota, period] => {
            let period = period.parse::<u64>().ok().filter(|p| *p > 0)?;
            if *quota == "max" {
                Some((None, period))
            } else {
                let quota = quota.parse::<u64>().ok().filter(|q| *q > 0)?;
                Some((Some(quota), period))
            }
        }
        _ => None,
    }
}

/// Parse a cgroup v2 `"quota period"` CPU ceiling (`RUNNER_FLEET_CPU_MAX`):
/// two positive integers, or `max <period>` for uncapped quota. Unset or
/// blank is the default; a malformed value is a boot problem yielding the
/// default, so one bad knob cannot uncap every fleet silently.
pub(crate) fn parse_cpu_max(key: &str, default: &str, problems: &mut Vec<String>) -> String {
    let raw = match env::var(key) {
        Err(_) => return default.to_string(),
        Ok(v) if v.trim().is_empty() => return default.to_string(),
        Ok(v) => v,
    };
    let valid = match raw.split_whitespace().collect::<Vec<_>>().as_slice() {
        [quota, period] => {
            (quota == &"max" || quota.parse::<u64>().is_ok_and(|q| q > 0))
                && period.parse::<u64>().is_ok_and(|p| p > 0)
        }
        _ => false,
    };
    if !valid {
        problems.push(format!(
            "{key} must be `<quota> <period>` (cgroup v2 cpu.max, e.g. `50000 100000`), got {:?}",
            raw.trim()
        ));
        return default.to_string();
    }
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use super::*;
    use crate::config::Config;
    #[test]
    fn malformed_numeric_refuses_boot_naming_the_var() {
        with_env(&[("RUNNER_POLL_MS", "abc")], || {
            let err = Config::from_env().expect_err("malformed RUNNER_POLL_MS must fail boot");
            let msg = format!("{err:#}");
            assert!(msg.contains("RUNNER_POLL_MS"), "names the var: {msg}");
            assert!(msg.contains("abc"), "names the bad value: {msg}");
        });
    }

    #[test]
    fn fleet_memory_floor_matches_the_per_app_override() {
        with_env(&[("RUNNER_FLEET_MEMORY_MB", "16")], || {
            let err = Config::from_env().expect_err("16 MiB must fail boot");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("RUNNER_FLEET_MEMORY_MB"),
                "names the var: {msg}"
            );
        });
        for ok in ["0", "64"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MB", ok)], || {
                let cfg = Config::from_env().expect("floor value must boot");
                assert_eq!(cfg.fleet_memory_mb.to_string(), ok);
            });
        }
    }

    #[test]
    fn multi_rejects_an_uncapped_default_but_single_keeps_it() {
        with_env(
            &[("NOITE_TENANCY", "multi"), ("RUNNER_FLEET_MEMORY_MB", "0")],
            || {
                let err = Config::from_env().expect_err("multi+0 must fail boot");
                assert!(
                    format!("{err:#}").contains("multi"),
                    "names the reason: {err:#}"
                );
            },
        );
        with_env(
            &[("NOITE_TENANCY", "single"), ("RUNNER_FLEET_MEMORY_MB", "0")],
            || {
                Config::from_env().expect("single keeps 0 as no cap");
            },
        );
    }

    #[test]
    fn fleet_memory_ceiling_needs_a_floor_and_must_cover_the_default() {
        for bad in ["0", "16"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", bad)], || {
                let err = Config::from_env().expect_err("a floor-less ceiling must fail boot");
                assert!(
                    format!("{err:#}").contains("RUNNER_FLEET_MEMORY_MAX_MB"),
                    "names the var: {err:#}"
                );
            });
        }
        with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", "256")], || {
            let err = Config::from_env().expect_err("a ceiling below the default must fail boot");
            assert!(
                format!("{err:#}").contains("must cover"),
                "says the ceiling must cover the default: {err:#}"
            );
        });
        for ok in ["512", "1024"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", ok)], || {
                let cfg = Config::from_env().expect("a covering ceiling must boot");
                assert_eq!(cfg.fleet_memory_max_mb.to_string(), ok);
            });
        }
    }

    #[test]
    fn every_malformed_numeric_is_listed_at_once() {
        with_env(
            &[
                ("HTTP_PORT", "eighty"),
                ("RUNNER_POLL_MS", "abc"),
                ("RUNNER_MAX_APPS_PER_USER", "ten"),
                ("RUNNER_TELEMETRY_RETENTION_DAYS", "thirty"),
                ("NOITE_FLEET_PORTS", "banana"),
                ("NOITE_EDGE_RPM", "lots"),
                ("NOITE_EDGE_UPLOAD_RPM", "lots"),
                ("RUNNER_BUILD_UID_BASE", "nope"),
                ("RUNNER_WAKE_CONCURRENCY", "4.5"),
                ("RUNNER_FLEET_MEMORY_MAX_MB", "lots"),
            ],
            || {
                let err = Config::from_env().expect_err("malformed values must fail boot");
                let msg = format!("{err:#}");
                for (key, value) in [
                    ("HTTP_PORT", "eighty"),
                    ("RUNNER_POLL_MS", "abc"),
                    ("RUNNER_MAX_APPS_PER_USER", "ten"),
                    ("RUNNER_TELEMETRY_RETENTION_DAYS", "thirty"),
                    ("NOITE_FLEET_PORTS", "banana"),
                    ("NOITE_EDGE_RPM", "lots"),
                    ("NOITE_EDGE_UPLOAD_RPM", "lots"),
                    ("RUNNER_BUILD_UID_BASE", "nope"),
                    ("RUNNER_WAKE_CONCURRENCY", "4.5"),
                    ("RUNNER_FLEET_MEMORY_MAX_MB", "lots"),
                ] {
                    assert!(msg.contains(key), "lists {key}: {msg}");
                    assert!(msg.contains(value), "lists the bad {value}: {msg}");
                }
            },
        );
    }

    #[test]
    fn unset_numerics_mean_defaults() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset numerics must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.http_port, 9080);
            assert_eq!(cfg.https_port, 9443);
            assert_eq!(cfg.poll_ms, 5000);
            assert_eq!(cfg.tip_sweep_s, 60);
            assert_eq!(cfg.max_apps_per_user, 10);
            assert_eq!(cfg.max_environments_per_app, 5);
            assert_eq!(cfg.max_environments, 25);
            assert_eq!(cfg.fleet_max_rss_mb, 0);
            assert_eq!(cfg.fleet_idle_evict_s, 120);
            assert_eq!(cfg.fleet_lease_ttl_ms, 60_000);
            assert_eq!(cfg.fleet_deploy_poll_s, 300);
            // Derived from detected memory, like the other machine-sized knobs.
            assert_eq!(
                cfg.sleep_after_s,
                sleep_after_default_s(crate::fleet::memory::total_bytes())
            );
            assert_eq!(cfg.sleep_sweep_s, sleep_sweep_default_s(cfg.sleep_after_s));
            assert_eq!(cfg.wake_timeout_s, 120);
            assert_eq!(cfg.deploy_probe_path, "/");
            assert_eq!(cfg.deploy_probe_timeout_s, 30);
            assert_eq!(cfg.missing_bundle_grace_s, 900);
            // Derived from the machine, so assert the bands.
            assert!((64..=512).contains(&cfg.fleet_local_cache_mb));
            assert!(cfg.container_shed_mb == 0 || (256..=8192).contains(&cfg.container_shed_mb));
            assert!((1..=2).contains(&cfg.fleet_spawn_batch));
            assert!((1..=2).contains(&cfg.build_concurrency));
            assert_eq!(
                (cfg.pressure_pct, cfg.pressure_idle_s, cfg.pressure_sweep_s),
                (85, 300, 30)
            );
            assert_eq!(cfg.stop_budget_ms, 25000);
            assert_eq!(cfg.build_max_mb, 2048);
            assert_eq!(cfg.build_cache_mb, 1024);
            assert_eq!(cfg.build_timeout_s, 1800);
            assert_eq!(cfg.telemetry_retention_days, 30);
            assert_eq!(cfg.otel_flush_ms, 30000);
            assert_eq!(cfg.build_uid_range, BUILD_UID_RANGE);
            assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (20000, 29999));
            assert_eq!(cfg.build_uid_base, Some(BUILD_UID_BASE));
            assert_eq!(cfg.fleet_uid, Some(10020));
            assert_eq!(cfg.fleet_gid, Some(10020));
            assert_eq!(cfg.edge.client_rpm, 1800);
            assert_eq!(cfg.edge.git_rpm, 120);
            assert_eq!(cfg.edge.upload_rpm, 12000);
            assert_eq!(cfg.edge.app_rpm, 0);
            assert_eq!(cfg.edge.wake_concurrency, 4);
        });
    }

    #[test]
    fn blank_numerics_mean_defaults() {
        // Compose renders an unset var as an empty string: still the default,
        // never a boot failure.
        with_env(
            &[("RUNNER_POLL_MS", ""), ("NOITE_FLEET_PORTS", "  ")],
            || {
                let cfg = Config::from_env().expect("blank numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.poll_ms, 5000);
                assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (20000, 29999));
            },
        );
    }

    #[test]
    fn valid_numerics_parse() {
        with_env(
            &[
                ("RUNNER_POLL_MS", "1000"),
                ("RUNNER_MAX_APPS_PER_USER", "3"),
                ("RUNNER_TELEMETRY_RETENTION_DAYS", " 7 "),
                ("NOITE_FLEET_PORTS", "21000-21999"),
                ("NOITE_EDGE_RPM", "60"),
                ("NOITE_EDGE_UPLOAD_RPM", "24000"),
                ("RUNNER_WAKE_CONCURRENCY", "2"),
                ("RUNNER_BUILD_UID_BASE", "20000"),
                ("RUNNER_FLEET_UID", "10020"),
                ("RUNNER_SLEEP_AFTER_H", "0"),
                ("RUNNER_DEPLOY_PROBE_TIMEOUT_S", "5"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.poll_ms, 1000);
                assert_eq!(cfg.max_apps_per_user, 3);
                assert_eq!(cfg.telemetry_retention_days, 7);
                assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (21000, 21999));
                assert_eq!(cfg.edge.client_rpm, 60);
                assert_eq!(cfg.edge.upload_rpm, 24000);
                assert_eq!(cfg.edge.wake_concurrency, 2);
                assert_eq!(cfg.build_uid_base, Some(20000));
                assert_eq!(cfg.fleet_uid, Some(10020));
                assert_eq!(cfg.sleep_after_s, 0);
                assert_eq!(cfg.deploy_probe_timeout_s, 5);
            },
        );
    }

    #[test]
    fn sleep_default_derives_from_detected_memory() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // A small host cannot afford resident fleets: a quarter hour, not an
        // hour. Bigger hosts keep the old tiers.
        assert_eq!(sleep_after_default_s(Some(2 * GIB)), 15 * 60);
        assert_eq!(sleep_after_default_s(Some(GIB)), 15 * 60);
        assert_eq!(sleep_after_default_s(Some(3 * GIB)), 6 * 3600);
        assert_eq!(sleep_after_default_s(Some(4 * GIB)), 6 * 3600);
        assert_eq!(sleep_after_default_s(Some(8 * GIB)), 24 * 3600);
        assert_eq!(sleep_after_default_s(None), 24 * 3600);
    }

    #[test]
    fn sleep_sweep_follows_the_threshold() {
        // An hourly sweep over a 15-minute threshold parks up to 75 minutes
        // late, so the cadence follows the threshold, floored at five minutes.
        assert_eq!(sleep_sweep_default_s(15 * 60), 300);
        assert_eq!(sleep_sweep_default_s(3600), 900);
        assert_eq!(sleep_sweep_default_s(6 * 3600), 3600);
        assert_eq!(sleep_sweep_default_s(24 * 3600), 3600);
    }

    /// Port of the Outer hostile-3/4 gate config half: `RUNNER_FLEET_CPU_MAX`
    /// parses as cgroup v2 `quota period` and a malformed value is a boot
    /// problem that keeps the default — a bad knob never uncaps every fleet.
    #[test]
    fn fleet_cpu_max_parses_quota_period() {
        with_env(&[("RUNNER_FLEET_CPU_MAX", "25000 100000")], || {
            let cfg = Config::from_env().expect("valid cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, "25000 100000");
        });
        with_env(&[("RUNNER_FLEET_CPU_MAX", "max 100000")], || {
            let cfg = Config::from_env().expect("max quota must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, "max 100000");
        });
        for bad in ["half", "50000", "50000 0", "0 100000", "a b c"] {
            with_env(&[("RUNNER_FLEET_CPU_MAX", bad)], || {
                let err = Config::from_env().expect_err("malformed cpu.max must fail boot");
                let msg = format!("{err:#}");
                assert!(msg.contains("RUNNER_FLEET_CPU_MAX"), "names the var: {msg}");
                assert!(msg.contains(bad), "names the bad value: {msg}");
            });
        }
        // Blank is unset: the default boots clean.
        with_env(&[("RUNNER_FLEET_CPU_MAX", "")], || {
            let cfg = Config::from_env().expect("blank cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, FLEET_CPU_MAX_DEFAULT);
        });
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, FLEET_CPU_MAX_DEFAULT);
        });
    }

    #[test]
    fn sleep_after_settings_beat_the_derived_default() {
        let derived = sleep_after_default_s(crate::fleet::memory::total_bytes());
        with_env(&[("RUNNER_SLEEP_AFTER_H", "0")], || {
            let cfg = Config::from_env().expect("explicit zero must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 0);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_H", "48")], || {
            let cfg = Config::from_env().expect("explicit hours must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 48 * 3600);
        });
        // Minutes express what hours cannot, and win when both are set:
        // compose passes an hours value down by default, so the precise knob
        // must not lose to it.
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "15")], || {
            let cfg = Config::from_env().expect("explicit minutes must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 15 * 60);
        });
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_H", "6"),
                ("RUNNER_SLEEP_AFTER_MIN", "20"),
            ],
            || {
                let cfg = Config::from_env().expect("both knobs must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 20 * 60);
            },
        );
        // `0` on either knob is still the install-wide master off — the
        // finer knob must not overrule a disable.
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", "0"),
                ("RUNNER_SLEEP_AFTER_H", "48"),
            ],
            || {
                let cfg = Config::from_env().expect("zero minutes must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 0);
            },
        );
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", "15"),
                ("RUNNER_SLEEP_AFTER_H", "0"),
            ],
            || {
                let cfg = Config::from_env().expect("zero hours must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 0);
            },
        );
        // The longest window is 30 days; past it the threshold clamps (with a
        // boot warning) instead of failing: `8760` hours was a common way to
        // say "never", and an upgrade must not refuse to boot an install that
        // carries it. The clamp also keeps the sweep's `i64` cast in range.
        with_env(&[("RUNNER_SLEEP_AFTER_H", "8760")], || {
            let cfg = Config::from_env().expect("an over-ceiling threshold must still boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
            assert_eq!(cfg.sleep_sweep_s, 3600);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "43201")], || {
            let cfg = Config::from_env().expect("an over-ceiling threshold must still boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_H", "720")], || {
            let cfg = Config::from_env().expect("30 days is the ceiling");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
        });
        // Blank counts as unset (compose renders an unset var empty), so the
        // other knob still applies.
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", ""),
                ("RUNNER_SLEEP_AFTER_H", "6"),
            ],
            || {
                let cfg = Config::from_env().expect("blank minutes must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 6 * 3600);
            },
        );
        // Nothing set derives, and the sweep cadence follows it.
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset must boot");
            assert_eq!(cfg.sleep_after_s, derived);
            assert_eq!(cfg.sleep_sweep_s, sleep_sweep_default_s(derived));
        });
        // An explicit sweep cadence still wins.
        with_env(&[("RUNNER_SLEEP_SWEEP_S", "60")], || {
            let cfg = Config::from_env().expect("explicit sweep must boot");
            assert_eq!(cfg.sleep_sweep_s, 60);
        });
        // A malformed value is a boot problem naming the var, never silent.
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "soon")], || {
            let err = Config::from_env().expect_err("malformed minutes must fail boot");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("RUNNER_SLEEP_AFTER_MIN"),
                "names the knob: {msg}"
            );
        });
    }

    #[test]
    fn containment_defaults_follow_the_machine() {
        let gb = 1024 * 1024 * 1024;
        // 2 GB box: a sixteenth (128) for the fleet cache, 75% (1536) shed.
        assert_eq!(fleet_local_cache_default_mb(Some(2 * gb)), 128);
        assert_eq!(container_shed_default_mb(Some(2 * gb)), 1536);
        // A 2 GB box leaves 1 GiB resident (RustFS, runner, Caddy, fleets)
        // and gives one build 1024 MiB.
        assert_eq!(build_memory_default_mb(Some(2 * gb), 1), 1024);
        assert_eq!(build_memory_default_mb(Some(256 * 1024 * 1024), 1), 512);
        assert_eq!(build_memory_default_mb(Some(256 * gb), 2), 4096);
        assert_eq!(build_memory_default_mb(None, 1), 1024);
        // A 4 GB box leaves 1 GiB and splits the rest across two slots.
        assert_eq!(build_memory_default_mb(Some(4 * gb), 2), 1536);
        // A 1.6 GiB box (the measured prod install) gets 613 MiB of RAM,
        // below what a Vite 8/Rolldown build needs; swap carries the rest.
        assert_eq!(build_memory_default_mb(Some(1717481472), 1), 613);
        assert_eq!(build_swap_default_mb(Some(gb), 1), 1024);
        assert_eq!(build_swap_default_mb(Some(2 * gb), 2), 1024);
        assert_eq!(build_swap_default_mb(Some(256 * gb), 1), 4096);
        assert_eq!(build_swap_default_mb(None, 1), 0);
        assert_eq!(build_swap_default_mb(Some(0), 1), 0);
        // Clamps keep a tiny and a huge box inside what one process may hold.
        assert_eq!(fleet_local_cache_default_mb(Some(256 * 1024 * 1024)), 64);
        assert_eq!(fleet_local_cache_default_mb(Some(256 * gb)), 512);
        assert_eq!(container_shed_default_mb(Some(256 * 1024 * 1024)), 256);
        assert_eq!(container_shed_default_mb(Some(256 * gb)), 8192);
        // Unreadable memory: no container-wide threshold, Cello's default.
        assert_eq!(fleet_local_cache_default_mb(None), 128);
        assert_eq!(container_shed_default_mb(None), 0);
        // Two cores start one fleet and one build at a time.
        assert_eq!(fleet_spawn_batch_default(1), 1);
        assert_eq!(fleet_spawn_batch_default(2), 1);
        assert_eq!(fleet_spawn_batch_default(8), 2);
        assert_eq!(build_concurrency_default(2), 1);
        assert_eq!(build_concurrency_default(8), 2);
    }

    #[test]
    fn containment_knobs_override_and_validate() {
        with_env(
            &[
                ("RUNNER_FLEET_LOCAL_CACHE_MB", "96"),
                ("RUNNER_FLEET_SPAWN_BATCH", "3"),
                ("RUNNER_BUILD_CONCURRENCY", "2"),
                ("RUNNER_BUILD_MEMORY_MB", "1536"),
                ("RUNNER_BUILD_SWAP_MB", "768"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(
                    (
                        cfg.fleet_local_cache_mb,
                        cfg.fleet_spawn_batch,
                        cfg.build_concurrency,
                        cfg.build_memory_mb,
                        cfg.build_swap_mb
                    ),
                    (96, 3, 2, 1536, 768)
                );
            },
        );
        with_env(&[("RUNNER_BUILD_SWAP_MB", "0")], || {
            let cfg = Config::from_env().expect("zero swap is valid");
            assert_eq!(cfg.build_swap_mb, 0, "0 turns the allowance off");
        });
        with_env(
            &[
                ("RUNNER_FLEET_LOCAL_CACHE_MB", "8"),
                ("RUNNER_FLEET_SPAWN_BATCH", "0"),
                ("RUNNER_BUILD_CONCURRENCY", "0"),
                ("RUNNER_BUILD_MEMORY_MB", "128"),
            ],
            || {
                let error = Config::from_env().expect_err("validate refuses");
                let message = format!("{error:#}");
                for name in [
                    "RUNNER_FLEET_LOCAL_CACHE_MB",
                    "RUNNER_FLEET_SPAWN_BATCH",
                    "RUNNER_BUILD_CONCURRENCY",
                    "RUNNER_BUILD_MEMORY_MB",
                ] {
                    assert!(message.contains(name), "{name} missing from {message}");
                }
            },
        );
    }

    #[test]
    fn pressure_knobs_override_and_validate() {
        with_env(
            &[
                ("RUNNER_PRESSURE_PCT", "70"),
                ("RUNNER_PRESSURE_IDLE_S", "60"),
                ("RUNNER_PRESSURE_SWEEP_S", "20"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(
                    (cfg.pressure_pct, cfg.pressure_idle_s, cfg.pressure_sweep_s),
                    (70, 60, 20)
                );
            },
        );
        with_env(
            &[
                ("RUNNER_PRESSURE_PCT", "101"),
                ("RUNNER_PRESSURE_SWEEP_S", "5"),
            ],
            || {
                let error = Config::from_env().expect_err("validate refuses");
                let message = format!("{error:#}");
                assert!(message.contains("RUNNER_PRESSURE_PCT"), "{message}");
                assert!(message.contains("RUNNER_PRESSURE_SWEEP_S"), "{message}");
            },
        );
    }

    #[test]
    fn uid_sentinels_unset_the_id() {
        with_env(&[("RUNNER_BUILD_UID_BASE", "none")], || {
            let cfg = Config::from_env().expect("`none` must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.build_uid_base, None);
        });
    }

    #[test]
    fn tenant_identities_must_not_be_root() {
        // Dropping to uid/gid 0 succeeds silently, so the boot refuses it
        // naming the var. Padded zero is still zero; garbage still refuses
        // naming the var and value instead of falling back.
        for (var, value) in [("RUNNER_FLEET_UID", "0"), ("RUNNER_FLEET_GID", "0")] {
            with_env(&[(var, value)], || {
                let err = Config::from_env().expect_err("root tenant identity must not boot");
                let msg = format!("{err:#}");
                assert!(msg.contains(var), "names the var: {msg}");
                assert!(msg.contains("root"), "says why: {msg}");
            });
        }
        with_env(&[("RUNNER_FLEET_UID", " 0 ")], || {
            let err = Config::from_env().expect_err("padded zero must not boot");
            assert!(
                format!("{err:#}").contains("RUNNER_FLEET_UID"),
                "names the var"
            );
        });
        with_env(&[("RUNNER_FLEET_GID", "nope")], || {
            let err = Config::from_env().expect_err("garbage gid must not boot");
            let msg = format!("{err:#}");
            assert!(msg.contains("RUNNER_FLEET_GID"), "names the var: {msg}");
            assert!(msg.contains("nope"), "names the bad value: {msg}");
        });
    }

    #[test]
    fn fleet_uid_matching_the_runner_refuses_in_multi() {
        // setuid to self succeeds: in multi/cloud the fleet would silently
        // keep the runner's identity, so the boot refuses it. Single has no
        // uid separation to collapse and keeps booting (unless the uid is
        // root, which the ==0 rule above refuses everywhere).
        let uid = unsafe { libc::geteuid() }.to_string();
        for tenancy in ["multi", "cloud"] {
            with_env(
                &[("NOITE_TENANCY", tenancy), ("RUNNER_FLEET_UID", &uid)],
                || {
                    let err = Config::from_env().expect_err("runner-uid fleet must not boot");
                    let msg = format!("{err:#}");
                    assert!(msg.contains("RUNNER_FLEET_UID"), "names the var: {msg}");
                },
            );
        }
        with_env(&[("RUNNER_FLEET_UID", &uid)], || {
            if unsafe { libc::geteuid() } == 0 {
                Config::from_env().expect_err("root is refused in single too");
            } else {
                Config::from_env().expect("same-uid fleet boots in single");
            }
        });
    }

    #[test]
    fn platform_uid_and_ports_belong_to_no_tenant() {
        // The dedicated uid sits between the fleet uid and the build range:
        // defaults boot, and any tenant identity or fleet port aimed at the
        // platform plane refuses the boot naming the knob.
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults must boot");
            assert_eq!(PLATFORM_UID, 10025);
            assert!(cfg.build_uid_base.is_none_or(|base| {
                PLATFORM_UID < base || PLATFORM_UID >= base + cfg.build_uid_range
            }));
        });
        for (var, value) in [
            ("RUNNER_FLEET_UID", "10025"),
            ("RUNNER_BUILD_UID_BASE", "10000"),
            ("NOITE_SOURCE_LISTEN_PORT", "20001"),
            ("NOITE_SOURCE_INTERNAL_PORT", "29999"),
            ("NOITE_EDGE_AUTH_OWNER", "10025"),
            ("NOITE_EXTERNAL_INGRESS_UID", "10025"),
        ] {
            let extra = if var == "NOITE_EXTERNAL_INGRESS_UID" {
                vec![
                    ("NOITE_INGRESS", "external"),
                    ("NOITE_TUNNEL_EDGE_UPSTREAM", "127.0.0.1:8091"),
                ]
            } else if var == "NOITE_EDGE_AUTH_OWNER" {
                // The hook is inert (and the owner pin unchecked) without
                // its endpoint: configure both so the pin is validated.
                vec![
                    ("NOITE_EDGE_AUTH_SOCKET", "/tmp/noite-test-edge-auth.sock"),
                    ("NOITE_EDGE_AUTH_SECRET", "test-secret"),
                ]
            } else {
                Vec::new()
            };
            let mut vars = vec![(var, value)];
            vars.extend(extra);
            with_env(&vars, || {
                let err = Config::from_env()
                    .expect_err("a tenant identity on the platform plane must fail boot");
                let msg = format!("{err:#}");
                assert!(
                    msg.contains("platform"),
                    "{var}={value} must name the platform plane: {msg}"
                );
            });
        }
    }

    /// The fleet group must not be a build identity: sharing it would let a
    /// fleet reach another app's handed-over tree through the group.
    #[test]
    fn fleet_gid_inside_the_build_range_refuses_boot() {
        with_env(
            &[
                ("RUNNER_BUILD_UID_BASE", "20000"),
                ("RUNNER_BUILD_UID_RANGE", "100"),
                ("RUNNER_FLEET_GID", "20050"),
            ],
            || {
                let err = format!("{:#}", Config::from_env().unwrap_err());
                assert!(
                    err.contains("covers the fleet gid 20050"),
                    "overlapping fleet gid must fail boot: {err}"
                );
            },
        );
        with_env(
            &[
                ("RUNNER_BUILD_UID_BASE", "20000"),
                ("RUNNER_BUILD_UID_RANGE", "100"),
                ("RUNNER_FLEET_GID", "20100"),
            ],
            || {
                Config::from_env().expect("a disjoint fleet gid boots");
            },
        );
    }
}
