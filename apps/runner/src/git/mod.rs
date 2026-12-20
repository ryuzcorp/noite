//! Git source plane: smart-HTTP serving, mirror storage, and forge reads.
//!
//! Pushes land in the mirror (`git_store`, served by `git_http`); `forge`
//! is the read facade for the source page and browser commits; `tips` wakes
//! reconcile per ref so polls stay a fallback.
pub mod forge;
pub mod git_http;
pub mod git_identity;
pub mod git_policy;
pub mod git_store;
pub mod mirror;
pub mod tips;
