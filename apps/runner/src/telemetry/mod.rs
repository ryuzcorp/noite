//! Telemetry and metrics: fleet ingest, access logs, and platform notices.
//!
//! `metrics` owns the Parquet ingest and aggregation pipeline; `accesslog`
//! attributes per-host traffic; the rest report (errors, stats, d1_usage,
//! storage_usage) or notify (telemetry_report, opt_out, update_check). `cli`
//! is the `telemetry reingest` operator command.
pub mod accesslog;
pub mod cli;
pub mod d1_usage;
pub mod error_alerts;
pub mod errors;
pub mod logs;
pub mod metrics;
pub mod opt_out;
pub mod sourcemaps;
pub mod stats;
pub mod storage_usage;
pub mod telemetry_report;
pub mod update_check;
