//! OS/infra primitives: process spawn, isolation, object transport, snapshots.
//!
//! This module stays small on purpose: everything with domain logic lives
//! in the top-level bounded contexts (`deploy`, `fleet`, `git`, `edge`,
//! `telemetry`, `data`, `transfer`, `sandbox`, `replay`, `credentials`,
//! `void`). Only raw mechanism remains here.
pub mod exec;
pub mod isolation;
pub mod netisolation;
pub mod s3;
pub mod state;
