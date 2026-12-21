//! Move/copy lifecycle: project import, rename, purge, and teardown.
//!
//! Every destructive step shares the S3-move discipline (`transfer`,
//! `transfer_d1` for D1 verification); `import` copies from GitHub,
//! `purge` and `env_teardown` delete, `rehydrate` rebuilds.
#[cfg(test)]
pub mod fakenode;
pub mod env_teardown;
pub mod import;
pub mod purge;
pub mod rehydrate;
pub mod rename;
// Same name as this module by design: the S3 move core keeps its file name
// across the host/ split.
#[allow(clippy::module_inception)]
pub mod transfer;
pub mod transfer_d1;
