//! Operator data-plane admin HTTP client: every D1/KV/R2/cells call to the
//! target fleet's internal `/_cello/admin/v1` listener.
//!
//! This replaces the `cello d1|kv|r2|cell` subprocesses (one spawn per
//! statement or call). The route set, authentication, and error contract
//! live in `local://data-http-contract.md`: the operator token gates every
//! route (401 without it), SQL/cell failures keep their status and body, and
//! R2/cells read the fleet store (503 on a node without one).
//!
//! Reachability is the CLI's, not the reconciler's: the loopback address
//! comes from the same `internal_port` the Durable Object probe dials, and
//! the call is made whether or not the runner has a live child for the
//! fleet — exactly like the CLI, which found its node through the bucket
//! leases rather than the proc map. No fleet is ever started here: a parked
//! fleet with no live node refuses the connection, and the backends map
//! that to the same store error the CLI's "no node leases" mapped to.
//! R2 and the cell listing used to work fleetlessly (the CLI opened the
//! store directly); over HTTP they need the node's listener, so a parked
//! fleet now reads as unavailable there too.

use std::time::Duration;

use anyhow::Context;

use crate::config::Config;
use crate::data::storage::TargetStore;

/// D1 statement calls, like the CLI subprocess deadline they replace.
pub const D1_TIMEOUT: Duration = Duration::from_secs(30);
/// D1 export and snapshot replay, like the deploy's 300 s dump budget.
pub const D1_EXPORT_TIMEOUT: Duration = Duration::from_secs(300);
/// KV calls, like the CLI subprocess deadline they replace.
pub const KV_TIMEOUT: Duration = Duration::from_secs(30);
/// R2 list/head/delete and the cell listing.
pub const R2_TIMEOUT: Duration = Duration::from_secs(120);
/// R2 bodies (one download, one upload): the transfer, not the verdict.
pub const R2_TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);

/// The fleet's admin surface: its internal listener's base URL plus the
/// operator token that gates every route on it.
pub struct Admin {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl Admin {
    /// Resolve the target fleet's admin surface: the loopback internal
    /// listener from the target's own row, and the scope's operator token
    /// (minted on first use, like the fleet spawn's — the same row, so the
    /// same token the node was born with). A target with no internal port,
    /// or a token that cannot be minted, is a backend failure the callers
    /// scrub, never a silent anonymous call.
    pub async fn resolve(
        cfg: &Config,
        pool: &sqlx::SqlitePool,
        store: TargetStore<'_>,
    ) -> anyhow::Result<Self> {
        let Some(port) = store.internal_port() else {
            anyhow::bail!("the fleet has no internal listener");
        };
        let scope = store.scope();
        let token = crate::credentials::operator_token(
            pool,
            cfg.require_master_key()?,
            &scope.key(),
            scope.app_id(),
        )
        .await
        .context("mint the fleet operator token")?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("build the fleet admin client")?;
        Ok(Self {
            client,
            base: format!("http://127.0.0.1:{port}/_cello/admin/v1"),
            token,
        })
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }

    /// POST a JSON document; the reply body is collected whole. Transport
    /// failures (refused, timed out) are the error; every answered status —
    /// including the cell's own 400s and 503s, whose bodies the backends
    /// map — comes back for the caller to classify.
    pub async fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> anyhow::Result<(reqwest::StatusCode, Vec<u8>)> {
        let response = self
            .post(path)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .with_context(|| format!("reach the fleet admin at {path}"))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("read the fleet admin reply from {path}"))?;
        Ok((status, bytes.to_vec()))
    }

    /// GET with query pairs; same transport/answered split as [`post_json`].
    pub async fn get_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> anyhow::Result<(reqwest::StatusCode, Vec<u8>)> {
        let response = self
            .get(path)
            .timeout(timeout)
            .query(query)
            .send()
            .await
            .with_context(|| format!("reach the fleet admin at {path}"))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("read the fleet admin reply from {path}"))?;
        Ok((status, bytes.to_vec()))
    }

    /// GET a body that streams (an R2 object): the status is answered
    /// eagerly so a missing key bails before any byte is yielded; the body
    /// stays on the wire for the caller to bound and poll.
    pub async fn get_stream(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> anyhow::Result<reqwest::Response> {
        self.get(path)
            .timeout(timeout)
            .query(query)
            .send()
            .await
            .with_context(|| format!("reach the fleet admin at {path}"))
    }

    /// POST a JSON document and stream the reply (a D1 export): the status
    /// is answered eagerly so a refusal never opens the body stream.
    pub async fn post_stream(
        &self,
        path: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> anyhow::Result<reqwest::Response> {
        self.post(path)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .with_context(|| format!("reach the fleet admin at {path}"))
    }

    /// PUT a streamed body (an R2 object) with extra headers; the reply is
    /// small and collected whole.
    pub async fn put_stream(
        &self,
        path: &str,
        query: &[(&str, String)],
        headers: Vec<(String, String)>,
        body: reqwest::Body,
        timeout: Duration,
    ) -> anyhow::Result<(reqwest::StatusCode, Vec<u8>)> {
        let mut request = self
            .client
            .put(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(timeout)
            .query(query)
            .body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("reach the fleet admin at {path}"))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("read the fleet admin reply from {path}"))?;
        Ok((status, bytes.to_vec()))
    }
}
