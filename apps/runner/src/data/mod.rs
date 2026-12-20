//! Tenant data planes: D1/R2/KV/DO bindings behind the Void and data APIs.
//!
//! `storage` is the wrangler-inventory facade over the per-binding backends;
//! `tenant_d1`, `void_cohost` and `void_migrate` move fleet data, never code.
pub mod storage;
pub mod tenant_d1;
pub mod void_cohost;
pub mod void_migrate;
