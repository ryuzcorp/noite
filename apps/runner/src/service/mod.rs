//! Service layer: the one implementation behind the runner's HTTP surface.
//!
//! REST handlers (`crate::api::*`) decode path/query/body, call a service
//! function and encode the result (`ApiError` becomes the HTTP status and a
//! plain-text message). Nothing here knows about axum extractors, and nothing
//! in `crate::api` is imported from here.

pub mod browser_telemetry;
pub mod builds;
pub mod deployments;
pub mod deploys;
pub(crate) mod detached;
pub mod domains;
pub mod edge_state;
pub mod env;
pub mod env_gate;
pub mod environments;
pub mod error_alerts;
pub mod errors;
pub mod events;
pub mod fence;
pub mod git;
pub mod github_sync;
pub mod instance;
pub mod limits;
pub mod look_tokens;
pub mod mutation_gate;
pub mod observe;
pub(crate) mod project_lock;
pub mod projects;
pub mod source;
pub mod storage;
pub mod telemetry;
pub mod transfer;
/// Read-only transfer artifact verification and the importer that installs
/// a verified artifact into a held, empty destination (stack spec §7).
pub(crate) mod transfer_artifact;
pub(crate) mod transfer_import;
pub(crate) mod transfer_verification;
pub mod update_check;

#[cfg(test)]
mod queue_tests;
