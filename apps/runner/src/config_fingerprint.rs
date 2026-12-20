//! Exact activated-config fingerprint for the target/deployment journal.
//!
//! The deploy pipeline reads the effective Wrangler config for the exact
//! build it is activating; this module turns that trusted value into the
//! opaque fingerprint recorded on the serving `target_deployment` row. The
//! projection later recomputes the same fingerprint from the observed
//! `app.deployed_config` and compares the two. A fingerprint is never served:
//! only the resulting association word is exposed.
//!
//! The digest covers the exact canonical JSON string the deploy pipeline
//! records (`crate::deploy::effective_config` serializes the parsed config).
//! `None` has its own domain-separated value so "the deploy expected no
//! config" is distinguishable from "this row predates the fingerprint" and
//! from an empty config file.

use sha2::{Digest, Sha256};

const DOMAIN: &[u8] = b"noite-activated-config-v1\0";

/// Fingerprint of an exact effective config. `None` is the explicit
/// no-config value; empty/whitespace-only text is treated the same because
/// the deploy pipeline never records it as a config.
pub fn activated_config_fingerprint(config: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    match config.filter(|text| !text.trim().is_empty()) {
        Some(text) => {
            hasher.update(b"config\0");
            hasher.update(text.as_bytes());
        }
        None => hasher.update(b"no-config\0"),
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The explicit value a successful activation records when the build had no
/// config to activate. Distinct from `NULL` (a row that never recorded one).
pub fn no_config_fingerprint() -> String {
    activated_config_fingerprint(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_domain_separated_and_stable() {
        let none = no_config_fingerprint();
        let empty = activated_config_fingerprint(Some("  "));
        let a = activated_config_fingerprint(Some(r#"{"name":"a"}"#));
        let b = activated_config_fingerprint(Some(r#"{"name":"b"}"#));
        assert_eq!(none, empty);
        assert_ne!(none, a);
        assert_ne!(a, b);
        assert_eq!(a, activated_config_fingerprint(Some(r#"{"name":"a"}"#)));
        assert_eq!(a.len(), 64);
    }
}
