use super::*;
use crate::models::DeployStatus;
use serde_json::json;
use std::time::Duration;

/// A builder log that records nothing: the measurement tests care only
/// about the stopwatch and the step outcome.
struct NullLog;

#[async_trait::async_trait]
impl BuildLog for NullLog {
    async fn step(&mut self, _step: &'static str, _detail: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn log(&mut self, _text: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn output(&mut self, _out: &str, _truncated: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

fn builder_sandbox(cache: &std::path::Path) -> Sandbox<'_> {
    Sandbox {
        uid: None,
        gid: None,
        env: &[],
        cache: Some(cache),
        cgroup: None,
        fail_closed: false,
    }
}

mod build;
mod config;
mod environments;
mod migrate;
mod release;
mod rollback;
