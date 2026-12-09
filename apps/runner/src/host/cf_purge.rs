//! Cloudflare cache purge on project state change (stack spec §4.5).
//!
//! A state flip (`active` → `held`, and back) swaps what a project's hosts
//! serve — the app one moment, an instance-branded state page the next.
//! Edge caches in front of the hosts would keep serving the stale variant,
//! so the state write purges the project's hosts by hostname when
//! `NOITE_CF_API_TOKEN` + `NOITE_CF_ZONE_ID` are set (absent by default:
//! no purge is attempted).
//!
//! Best-effort by contract: the purge never blocks or fails the state
//! write. It runs after the table push lands, and any failure (DNS,
//! timeout, non-2xx, `success: false`) is a warning, never an error.

use crate::config::Config;

/// Purge one project's hosts from the Cloudflare cache by hostname.
/// Never fails: unconfigured means no-op, and every transport or API
/// failure is a warning for the operator log.
pub async fn purge_project_hosts(cfg: &Config, hosts: &[String]) {
    if let Err(err) = purge_inner(cfg, hosts).await {
        tracing::warn!(error = %err, n = hosts.len(), "cf cache purge failed; state write already landed");
    }
}

async fn purge_inner(cfg: &Config, hosts: &[String]) -> anyhow::Result<()> {
    let (Some(token), Some(zone)) = (cfg.cf_api_token.as_deref(), cfg.cf_zone_id.as_deref()) else {
        return Ok(());
    };
    if hosts.is_empty() {
        return Ok(());
    }
    let url = format!(
        "{}/client/v4/zones/{zone}/purge_cache",
        cfg.cf_api_base.trim_end_matches('/')
    );
    let body = serde_json::json!({ "hosts": hosts });
    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(10))
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let ok = status.is_success() && value.get("success").and_then(|s| s.as_bool()) == Some(true);
    if !ok {
        anyhow::bail!("purge refused (status {status}): {value}");
    }
    tracing::info!(n = hosts.len(), "cf cache purged for state change");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_for_tests;
    use std::sync::{Arc, Mutex};

    /// A stub Cloudflare API: captures the purge request and answers
    /// `{"success": ...}`. The runner talks to it through `cf_api_base`,
    /// so no real call ever leaves the test.
    struct Stub {
        addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
        status: u16,
        success: bool,
    }

    async fn stub(status: u16, success: bool) -> Stub {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let capture = seen.clone();
        let app = axum::Router::new().route(
            "/client/v4/zones/{zone}/purge_cache",
            axum::routing::post(
                move |axum::extract::Path(zone): axum::extract::Path<String>,
                      headers: axum::http::HeaderMap,
                      body: axum::Json<serde_json::Value>| async move {
                    let mut value = body.0;
                    value["zone"] = serde_json::Value::String(zone);
                    value["auth"] = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .into();
                    capture.lock().unwrap().push(value);
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        axum::Json(serde_json::json!({"success": success, "errors": []})),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub serves");
        });
        Stub {
            addr,
            seen,
            status,
            success,
        }
    }

    fn stubbed_cfg(stub: &Stub) -> Config {
        let mut cfg = config_for_tests();
        cfg.cf_api_token = Some("test-token".into());
        cfg.cf_zone_id = Some("test-zone".into());
        cfg.cf_api_base = format!("http://127.0.0.1:{}", stub.addr.port());
        cfg
    }

    #[tokio::test]
    async fn purge_posts_hosts_with_bearer_to_the_zone() {
        let stub = stub(200, true).await;
        let cfg = stubbed_cfg(&stub);
        purge_project_hosts(
            &cfg,
            &["app.example.com".into(), "alias.example.com".into()],
        )
        .await;
        let seen = stub.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one purge call per state change");
        assert_eq!(seen[0]["zone"], "test-zone");
        assert_eq!(seen[0]["auth"], "Bearer test-token");
        assert_eq!(
            seen[0]["hosts"],
            serde_json::json!(["app.example.com", "alias.example.com"])
        );
    }

    #[tokio::test]
    async fn unconfigured_purge_makes_no_call() {
        let stub = stub(200, true).await;
        let cfg = config_for_tests();
        assert!(cfg.cf_api_token.is_none());
        purge_project_hosts(&cfg, &["app.example.com".into()]).await;
        assert!(
            stub.seen.lock().unwrap().is_empty(),
            "no token means no purge is attempted"
        );
    }

    #[tokio::test]
    async fn failed_purge_never_blocks_the_write() {
        let stub = stub(500, false).await;
        assert_eq!(stub.status, 500);
        assert!(!stub.success);
        let cfg = stubbed_cfg(&stub);
        // Returns (rather than raising): the state write already landed.
        purge_project_hosts(&cfg, &["app.example.com".into()]).await;
        assert_eq!(stub.seen.lock().unwrap().len(), 1);
    }

    /// Port of Outer hostile test 12 (Cloudflare half): a refused purge
    /// carries Cloudflare's status, never this install's token — and the
    /// refusal stays in the operator log, never in an error body.
    #[tokio::test]
    async fn hostile_purge_refusal_carries_no_token() {
        let stub = stub(500, false).await;
        let cfg = stubbed_cfg(&stub);
        let error = purge_inner(&cfg, &["app.example.com".to_string()])
            .await
            .expect_err("a 500 purge fails inside");
        let text = format!("{error:#}");
        assert!(
            !text.contains("test-token"),
            "purge refusal echoes the token: {text}"
        );
        assert!(
            text.contains("500"),
            "the refusal names the status: {text}"
        );
    }
}
