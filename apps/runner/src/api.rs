//! Runner REST surface: thin handlers grouped by API version (`api::v1`,
//! `api::v2`, `api::void_platform`); the route table lives in `api::router`.
//!
//! Where handlers live: edge handlers (`host/edge.rs`: `edge_fallback`,
//! `tls_ask`, `wake`) and git smart-HTTP handlers (`host/git_http.rs`)
//! deliberately live with their host subsystem; everything else lives in
//! `api/`.
pub mod router;
pub mod sse;
pub mod v1;
pub(crate) mod v2;
pub mod void_platform;

#[cfg(test)]
pub(crate) mod tests;

pub use v1::*;
pub(crate) use v2::auditable_id;
