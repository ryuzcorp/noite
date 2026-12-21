//! Project source on the platform Cello node.
//!
//! Source storage moved off the runner's own S3 tip-bundle `git/` prefix
//! onto **Cello Artifacts**, driven from the host through the platform node's
//! host control API (`/_cello/artifacts/v1`):
//!
//! - [`identity`] — repo identity: one namespace (`noite`), one repo per
//!   immutable project id (rename never moves objects);
//! - [`client`] — typed host control client (create/info/delete/fork/
//!   import-bundle/tokens/refs/log/commits/tree/blobs/file);
//! - [`platform`] — the always-on platform node: supervision, config knobs,
//!   sealed secrets, spawn, readiness probe;
//! - [`receiver`] — the push webhook receiver (HMAC, dedupe, TipNotify);
//! - [`mirror`] — the runner's local bare mirror, now synced by `git fetch`
//!   from the platform node (including fetch-by-sha for rollbacks);
//! - [`proxy`] — the authenticated streaming smart-HTTP reverse proxy
//!   behind `git.<base>/<slug>`.
//!
//! Server-side writes (web commits, drafts, branch create), the GitHub sync
//! push target, build-check input bundles and the legacy importer still read
//! the old WAL — they move in later slices.

pub mod client;
pub mod identity;
pub mod mirror;
pub mod platform;
pub mod proxy;
pub mod receiver;
#[cfg(test)]
pub(crate) mod tests;
