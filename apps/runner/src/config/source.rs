//! Platform source node knobs (project source on Cello Artifacts).
//!
//! The runner supervises one always-on platform Cello node (loopback only)
//! that owns every project's Artifacts repo under the `platform/` bucket
//! prefix. These knobs name its two loopback ports and the push cap the node
//! enforces.

use super::common::*;

/// Default loopback port of the platform node's public listener (smart-HTTP
/// `/git/...` the runner reverse-proxies).
pub const DEFAULT_LISTEN_PORT: u16 = 18901;

/// Default loopback port of the platform node's internal listener (the
/// `_cello/artifacts/v1` host control API).
pub const DEFAULT_INTERNAL_PORT: u16 = 18902;

/// Default push cap in bytes (`CELLO_ARTIFACTS_MAX_PUSH_BYTES` default).
pub const DEFAULT_MAX_PUSH_BYTES: u64 = 32 * 1024 * 1024;

/// Smallest accepted push cap (Cello refuses below 1 MiB).
pub const MIN_MAX_PUSH_BYTES: u64 = 1024 * 1024;

/// Largest accepted push cap (Cello refuses above 1 GiB).
pub const MAX_MAX_PUSH_BYTES: u64 = 1024 * 1024 * 1024;

/// Parsed platform source knobs: two loopback ports plus the push cap.
pub struct SourcePorts {
    pub listen_port: u16,
    pub internal_port: u16,
    pub max_push_bytes: u64,
}

fn parse_port(key: &str, default: u16, problems: &mut Vec<String>) -> u16 {
    let port: u16 = env_num(key, default, "a port number", problems);
    if port == 0 {
        problems.push(format!("{key} must be a non-zero port"));
        default
    } else {
        port
    }
}

/// Read the platform source knobs. A half pair refuses the boot (a node with
/// no control API, or a control API with no smart-HTTP, is a
/// misconfiguration, not a default); equal ports refuse too.
pub(crate) fn parse_source(problems: &mut Vec<String>) -> SourcePorts {
    let listen_port = parse_port("NOITE_SOURCE_LISTEN_PORT", DEFAULT_LISTEN_PORT, problems);
    let internal_port = parse_port(
        "NOITE_SOURCE_INTERNAL_PORT",
        DEFAULT_INTERNAL_PORT,
        problems,
    );
    if listen_port == internal_port {
        problems.push("NOITE_SOURCE_LISTEN_PORT and NOITE_SOURCE_INTERNAL_PORT must differ".into());
    }
    let max_push_bytes = env_u64_bounded(
        "NOITE_SOURCE_MAX_PUSH_BYTES",
        DEFAULT_MAX_PUSH_BYTES,
        MAX_MAX_PUSH_BYTES,
        "a byte count up to 1073741824",
        problems,
    );
    if max_push_bytes < MIN_MAX_PUSH_BYTES {
        problems.push(format!(
            "NOITE_SOURCE_MAX_PUSH_BYTES={max_push_bytes} is below the 1048576 minimum"
        ));
    }
    SourcePorts {
        listen_port,
        internal_port,
        max_push_bytes: max_push_bytes.max(MIN_MAX_PUSH_BYTES),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::common::with_env;

    #[test]
    fn defaults_are_two_distinct_loopback_ports() {
        // `with_env` (locking), never the unlocked body: a sibling test
        // sets both ports equal while this one reads, and without the
        // lock that interleaving flakes (`must differ` on defaults).
        with_env(&[], || {
            let mut problems = Vec::new();
            let parsed = parse_source(&mut problems);
            assert!(problems.is_empty());
            assert_eq!(parsed.listen_port, DEFAULT_LISTEN_PORT);
            assert_eq!(parsed.internal_port, DEFAULT_INTERNAL_PORT);
            assert_ne!(parsed.listen_port, parsed.internal_port);
            assert_eq!(parsed.max_push_bytes, DEFAULT_MAX_PUSH_BYTES);
        });
    }

    #[test]
    fn equal_ports_refuse() {
        with_env(
            &[
                ("NOITE_SOURCE_LISTEN_PORT", "19001"),
                ("NOITE_SOURCE_INTERNAL_PORT", "19001"),
            ],
            || {
                let mut problems = Vec::new();
                parse_source(&mut problems);
                assert!(problems.iter().any(|p| p.contains("must differ")));
            },
        );
    }

    #[test]
    fn tiny_push_cap_refuses() {
        with_env(&[("NOITE_SOURCE_MAX_PUSH_BYTES", "1024")], || {
            let mut problems = Vec::new();
            parse_source(&mut problems);
            assert!(problems.iter().any(|p| p.contains("minimum")));
        });
    }
}
