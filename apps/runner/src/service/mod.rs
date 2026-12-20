//! Service layer: the one implementation behind the runner's HTTP surface.
//!
//! REST handlers (`crate::api::*`) decode path/query/body, call a service
//! function and encode the result (`ApiError` becomes the HTTP status and a
//! plain-text message). Nothing here knows about axum extractors, and nothing
//! in `crate::api` is imported from here.

pub mod builds;
pub mod data;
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
pub mod sandbox;
pub mod source;
pub mod telemetry;
/// Per-app move (stack spec §7): export, artifact verification, import
/// (parse/plan, apply, resume) and the read-only verification projection.
pub mod transfer;
pub mod update_check;
pub mod usage;

#[cfg(test)]
mod queue_tests;
