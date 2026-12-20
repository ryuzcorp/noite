//! REMAINDER (Farol, stack spec §2): the local control UI is gone.
//!
//! `0.2.x` supervised the control UI as Cello fleet #0: the bundle baked
//! into the image (`/opt/noite/control/dist`), deployed and migrated at
//! boot, and routed on the control hosts. Farol deletes that fleet
//! outright — the container no longer builds, deploys, supervises, or
//! routes any local control UI. The runner boots straight to reconcile
//! and serves only the versioned public API (`/api/v1/...`), MCP, and Git;
//! the optional dashboard is an external browser-direct client.
//!
//! First-boot admin bootstrap and break-glass recovery live on the local
//! admin socket (`authority::admin`: `admin init`, `admin grant`,
//! `admin recover`), never on a loopback worker.
//!
//! What remains in this module is the reserved `_control` key. Telemetry,
//! the cgroup leaf name, and the deploy guards key the control plane off
//! the app namespace by it (there is deliberately no `app` row for it).
//! Nothing supervises a fleet under it anymore.

/// Reserved telemetry/cgroup key of the removed control fleet. There is
/// deliberately no `app` row for it, so nothing that iterates apps may
/// ever treat it as a tenant; the metrics ingest and the deploy guards
/// match it by this key.
pub const SLUG: &str = "_control";
