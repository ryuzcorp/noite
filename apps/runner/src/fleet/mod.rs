//! Fleet supervision: one Cello process per project, kept alive and fenced.
//!
//! The supervisor spawns and reaps fleets; the reconcile loop drives them
//! toward their desired state; orphans, sleep, cgroups, memory budgets and
//! cloud UIDs are the OS primitives that work answers through.
pub mod cgroups;
pub mod children;
pub mod cloud_uids;
pub mod control;
pub mod fleet_orphans;
pub mod loop_;
pub mod memory;
pub mod reconcile;
pub mod sleep;
pub mod supervisor;
