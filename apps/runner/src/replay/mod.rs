//! Noite Replay v1 (stack spec §7): strict scenario contract, disposable
//! dual-fleet execution, and semantic comparison.
//!
//! The contract half parses `noite.replay.yaml` (or the inline JSON twin
//! the MCP/API surface accepts), validates every bounded input, pins
//! canonical digests, renders per-step requests from prior captures,
//! carries the cookie jar, normalizes declared volatile fields, and
//! compares base/head outcomes into a redacted [`diff::DiffReport`].
//!
//! The execution half runs it: [`run`] provisions two fenced side fleets
//! from pinned SHAs, seeds the same fixture SQL, applies that revision's
//! `migrations_dir`, executes the steps sequentially, runs read-only
//! assertions, and records an immutable report. [`egress`] refuses the run
//! when the host cannot fence it; [`fixtures`] owns seed splitting,
//! migration ordering, schema dumps, and the preview auto-seed hook;
//! [`store`] persists runs, reports, and revocable links; [`service`]
//! exposes the auth-checked operations the REST and MCP surfaces share.
//!
//! Fleet provisioning is the one seam: [`run::SideProvisioner`] is
//! implemented by the delivery wave against Cello fleets. Everything else
//! in this module is real and complete.
//!
//! Parent wiring (kept out of this change on purpose):
//! - `apps/runner/src/main.rs`: add `mod replay_scenario;` (alphabetical,
//!   after `recover`).
//! - `apps/runner/Cargo.toml` `[dependencies]`: add `serde_yaml_ng = "0.10"`
//!   (already in `Cargo.lock` at 0.10.0 via `ryuz_workflow`; building
//!   refreshes the package's dependency list).
//! - No `schema.sql` / `schema_version.rs` change: the replay tables live in
//!   `schema.replay.sql`, applied at boot by `db::ensure_boot_schema`, and
//!   digests travel inside the executor-owned `replay_run` row.

pub mod diff;
pub mod egress;
pub mod fixtures;
pub mod materialize;
pub mod normalize;
pub mod run;
pub mod scenario;
pub mod service;
pub mod store;

use sha2::{Digest as _, Sha256};

/// Domain separator for [`scenario_digest_hex`]: scenario digests must never
/// collide with digests of other runner objects.
pub const SCENARIO_DIGEST_DOMAIN: &str = "noite-replay-scenario/v1";
/// Domain separator for [`materialize::input_fingerprint_hex`].
pub const INPUT_FINGERPRINT_DOMAIN: &str = "noite-replay-input/v1";

/// Lowercase hex encoding for digests. Used instead of `format!("{:x}",
/// …)`: the pinned `generic-array` version does not implement `LowerHex`,
/// and one encoder keeps every digest in the module identical.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Canonical digest of one fixture's raw bytes (UTF-8 seed SQL). The pin the
/// executor stores as `fixture_digest` and re-checks before seeding.
pub fn fixture_digest_hex(bytes: &[u8]) -> String {
    hex_digest(Sha256::digest(bytes).as_slice())
}

/// Canonical digest of [`Scenario::canonical_json`]: the pin the executor
/// stores as `scenario_digest`. `canonical` must be exactly the module's
/// canonical bytes (sorted keys, compact JSON); any other input yields an
/// unrelated digest by construction.
pub fn scenario_digest_hex(canonical: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(SCENARIO_DIGEST_DOMAIN.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical);
    hex_digest(hasher.finalize().as_slice())
}
pub mod nft_egress;
pub mod side_provisioner;
