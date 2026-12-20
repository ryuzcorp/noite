//! Edge hooks: unauthenticated external ingress surface.
//!
//! Beacon and error/telemetry ingest plus the Void-access gate run outside
//! the v1 bearer middleware with their own posture (key checks, open CORS,
//! browser session cookies).
pub mod edge_beacon;
pub(crate) mod ingest;
pub mod void_access;

#[cfg(test)]
mod edge_beacon_tests;
#[cfg(test)]
mod void_access_tests;
