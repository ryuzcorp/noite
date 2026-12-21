//! CPU sampling from `/proc` (UTIME + STIME, subtree-wise) and the Cello
//! telemetry environment every node runs with.

use std::collections::HashMap;

use crate::config::Config;
use crate::fleet::supervisor::ProcMap;

fn read_proc_stat(pid: u32) -> Option<(u64, u64)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = s.rfind(')')?;
    let rest = s[close + 2..].trim();
    // After "pid (comm) ": 0=state 1=ppid 2=pgrp 3=session 4=tty 5=tpgid
    // 6=flags 7=minflt 8=cminflt 9=majflt 10=cmajflt 11=utime 12=stime
    let mut it = rest.split_whitespace();
    for _ in 0..11 {
        it.next()?;
    }
    let utime: u64 = it.next()?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    Some((utime, stime))
}

fn proc_children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .map(|s| {
            s.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Cello may run isolates in descendants — sum the process subtree.
fn proc_cpu_recursive(pid: u32, depth: u32) -> (u64, u64) {
    let mut total = read_proc_stat(pid).unwrap_or((0, 0));
    if depth == 0 {
        return total;
    }
    for child in proc_children(pid) {
        let (u, s) = proc_cpu_recursive(child, depth - 1);
        total.0 += u;
        total.1 += s;
    }
    total
}

/// CPU samples for the tenant fleets, keyed by slug.
pub(super) fn sample_cpu(procs: &ProcMap) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    let Ok(map) = procs.try_lock() else {
        return out;
    };
    for (slug, entry) in map.iter() {
        if let Some(pid) = entry.child().and_then(|child| child.id()) {
            out.insert(slug.clone(), proc_cpu_recursive(pid, 3));
        }
    }
    out
}

/// Telemetry flush interval Cello runs with (`CELLO_OTEL_FLUSH_MS`, from
/// `RUNNER_OTEL_FLUSH_MS`, spec T3.4). 30 s by default: short enough for
/// minute-bucket pricing, 6x fewer PUTs/files than the old 5 s, and only safe
/// because the runner also runs the documented compaction job. Dashboards lag
/// live traffic by up to ~40 s instead of ~15 s (accepted trade-off).
pub(super) fn otel_flush_ms(cfg: &Config) -> u64 {
    cfg.otel_flush_ms.max(1000)
}

/// The Cello telemetry environment every tenant fleet runs with
/// (`crate::fleet::supervisor::ensure_fleet`), so the bucket sink, the flush cadence
/// the ingest assumes and the retention the prune uses can never drift.
/// Cello writes under `telemetry/` relative to its `--bucket`, so a
/// fleet's files land at `<bucket>/telemetry/...` (see
/// [`telemetry_prefix`] for what that prefix is per source).
///
/// With `RUNNER_OTEL_COLLECTOR` set, `CELLO_OTEL` carries the collector URL
/// instead of `1`, plus `CELLO_OTEL_LOGS=bucket`: traces export OTLP while
/// the bucket Parquet stream — the Errors/Logs tabs' and hourly rollups'
/// source — keeps flowing. `CELLO_OTEL_LOGS=0` is never stamped: a
/// traces-only fleet would starve the tabs the bucket feeds.
///
/// A dead collector cannot back-pressure requests: Cello's hot path `record`
/// is a `try_send` on a bounded channel (a full queue sheds, counted), and a
/// failing export owns only its one batch across 5 backoff-capped attempts
/// while the channel keeps shedding behind it.
pub fn otel_env(cfg: &Config) -> Vec<(&'static str, String)> {
    let mut env = vec![
        (
            "CELLO_OTEL",
            cfg.otel_collector.clone().unwrap_or_else(|| "1".into()),
        ),
        ("CELLO_OTEL_FLUSH_MS", cfg.otel_flush_ms.to_string()),
        (
            "CELLO_OTEL_RETENTION",
            format!("{}d", cfg.telemetry_retention_days),
        ),
    ];
    if cfg.otel_collector.is_some() {
        // Bucket logs stay primary: the ingest reads Parquet, not the
        // operator's collector.
        env.push(("CELLO_OTEL_LOGS", "bucket".to_string()));
        if !cfg.otel_headers.is_empty() {
            env.push((
                "OTEL_EXPORTER_OTLP_HEADERS",
                cfg.otel_headers.expose().to_string(),
            ));
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::telemetry::{parse_otel_collector, parse_otel_headers};

    fn env_map(cfg: &Config) -> std::collections::HashMap<&'static str, String> {
        otel_env(cfg).into_iter().collect()
    }

    #[test]
    fn otel_env_is_bucket_only_by_default() {
        let cfg = crate::config::config_for_tests();
        let env = env_map(&cfg);
        assert_eq!(env["CELLO_OTEL"], "1");
        assert!(!env.contains_key("CELLO_OTEL_LOGS"));
        assert!(!env.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
    }

    #[test]
    fn otel_env_exports_traces_with_bucket_logs_primary() {
        let mut cfg = crate::config::config_for_tests();
        cfg.otel_collector =
            parse_otel_collector(Some("https://collector.example:4318")).expect("URL");
        cfg.otel_headers = parse_otel_headers(Some("Authorization=Bearer tok")).expect("headers");
        let env = env_map(&cfg);
        assert_eq!(env["CELLO_OTEL"], "https://collector.example:4318");
        assert_eq!(
            env["CELLO_OTEL_LOGS"], "bucket",
            "logs stay in the bucket the tabs read"
        );
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_HEADERS"],
            "Authorization=Bearer tok"
        );
        assert_eq!(env["CELLO_OTEL_FLUSH_MS"], "30000");
        assert_eq!(env["CELLO_OTEL_RETENTION"], "30d");
    }

    #[test]
    fn otel_env_omits_headers_when_unset() {
        let mut cfg = crate::config::config_for_tests();
        cfg.otel_collector =
            parse_otel_collector(Some("https://collector.example:4318")).expect("URL");
        let env = env_map(&cfg);
        assert_eq!(env["CELLO_OTEL_LOGS"], "bucket");
        assert!(!env.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
    }

    #[test]
    fn cpu_sampling_covers_only_supervised_fleets() {
        // No fleet in the procs map means no sample: nothing outside the
        // supervised tenant fleets is ever attributed.
        let procs = crate::fleet::supervisor::new_procs();
        assert!(sample_cpu(&procs).is_empty());
    }
}
