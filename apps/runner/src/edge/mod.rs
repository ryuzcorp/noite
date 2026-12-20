//! Edge routing: Caddy config, route table, tunnels, and gate hooks.
//!
//! `edge_table` is the single route writer; `caddy` renders its config;
//! `tunnel` and the `cf_*` modules bind external ingress; the `*_gate`,
//! `preview_auth` and `target_fence` modules decide per request.
pub mod caddy;
pub mod cf_hostnames;
pub mod cf_purge;
// Same name as this module by design: the edge route-table core keeps its
// file name across the host/ split.
#[allow(clippy::module_inception)]
pub mod edge;
pub mod edge_counts;
pub mod edge_table;
pub mod env_gate;
pub mod env_label;
pub mod preview_auth;
pub mod publish_gate;
pub mod target_fence;
pub mod tunnel;
