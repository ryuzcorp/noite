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
//! - [`platform_proxy`] — the node's cohosted void-proxy Worker: render,
//!   content-hash deploy skip, boot deploy (the boot is the upgrade);
//! - [`receiver`] — the push webhook receiver (HMAC, dedupe, TipNotify);
//! - [`mirror`] — the runner's local bare mirrors, synced by `git fetch`
//!   from the platform node (including fetch-by-sha for rollbacks), plus the
//!   server-side write transport: CAS against the node's tip
//!   ([`mirror::node_tip`]) and `git push` with the operator token and the
//!   push-policy header ([`mirror::push_objects`]);
//! - [`proxy`] — the authenticated streaming smart-HTTP reverse proxy
//!   behind `git.<base>/<slug>`.
//!
//! - [`import`] — the one-shot legacy migration: boot import → verify →
//!   cutover, the git-route gate for unmigrated projects, and the explicit
//!   `admin source purge-legacy` that deletes the old `git/` prefixes. The
//!   importer is deleted in a later release; it is a migration tool, not a
//!   second serving path.
//!
//! Server-side writes (web commits, draft create/promote/delete, branch
//! create/delete), the GitHub sync push target and build-check input pins
//! publish through [`mirror::push_objects`].

pub mod client;
pub mod identity;
pub mod import;
pub mod mirror;
pub mod platform;
pub mod platform_proxy;
pub mod proxy;
pub mod receiver;
#[cfg(test)]
pub(crate) mod tests;
