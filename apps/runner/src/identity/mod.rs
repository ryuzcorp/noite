//! Noite ID: the per-instance passkey identity provider served on `id.<base>`
//! (Pocket ID model) plus the OIDC provider apps connect to and the edge
//! hand-off contract (see [`edge`]).
//!
//! End users are a directory separate from operator `principal` rows. The
//! module owns its schema tables (`identity_*`), its own host-only
//! `__Host-noite_id_session` cookie, the public OIDC endpoints, the hosted
//! sign-in/sign-up/account pages, and the `/api/v1/identity/*` admin API.

pub mod admin;
pub mod edge;
pub mod email;
pub mod jwt;
pub mod oidc;
pub mod pages;
pub mod redirect;
pub mod router;
pub mod store;

#[allow(unused_imports)]
pub use edge::EdgeIdentity;
#[allow(unused_imports)]
pub use store::{normalize_binding_host, SESSION_COOKIE};

#[cfg(test)]
mod tests;
