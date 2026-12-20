//! Legacy operator surface: the pre-`/api/v1` `/v1/*` handlers.
//!
//! These routes serve the installed CLI and older automation under the v1
//! bearer middleware; the public `/api/v1` surface lives in `super::v1`.
pub mod admin;
pub mod apps;
pub mod deploys;
pub mod domains;
pub mod env;
pub mod env_gate;
pub mod environments;
pub mod errors;
pub mod events;
pub mod git;
pub mod limits;
pub mod observe;
pub mod source;
pub mod sse;
pub mod storage;
pub mod telemetry;
pub mod update_check;

#[cfg(test)]
mod cancel_tests;
#[cfg(test)]
mod env_gate_tests;
