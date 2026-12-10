//! Service layer: the one implementation behind the runner's HTTP surface.
//!
//! REST handlers (`crate::api::*`) decode path/query/body, call a service
//! function and encode the result (`ApiError` becomes the HTTP status and a
//! plain-text message). Nothing here knows about axum extractors, and nothing
//! in `crate::api` is imported from here.

pub mod apps;
pub mod deploys;
pub(crate) mod detached;
pub mod domains;
pub mod edge_state;
pub mod env;
pub mod env_gate;
pub mod environments;
pub mod errors;
pub mod events;
pub mod fence;
pub mod git;
pub mod github_sync;
pub mod limits;
pub mod look_tokens;
pub mod mutation_gate;
pub mod observe;
pub(crate) mod project_lock;
pub mod source;
pub mod storage;
pub mod telemetry;
pub mod transfer;
/// Read-only transfer artifact verification for the phase-4 importer. The
/// importer that consumes it lands as a separate slice, so in this worktree
/// the module is exercised only by its own tests; the non-test target must
/// not report the not-yet-wired interface as dead code.
#[allow(dead_code)]
pub(crate) mod transfer_artifact;
pub mod update_check;

#[cfg(test)]
mod queue_tests;
