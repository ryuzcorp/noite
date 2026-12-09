//! Cloudflare for SaaS custom hostnames (stack spec §4.5).
//!
//! When the instance configures `NOITE_CF_API_TOKEN` + `NOITE_CF_ZONE_ID`,
//! custom-domain add/verify/remove go through Noite's Cloudflare calls —
//! the service (Outer) never touches the CF API itself:
//! - `add` registers the hostname (`POST …/custom_hostnames`);
//! - `verify` polls the hostname until Cloudflare reports `active`, and
//!   only then flips our claim to verified;
//! - `remove` deletes the hostname (best-effort: the claim row is already
//!   gone, a leftover CF object is reaped on the next add/remove).
//!
//! Without the CF credentials the TXT-proof flow is unchanged. Every
//! failure names the kind (status, CF error code), never the token or the
//! zone's secrets; tests run against an axum stub through `cf_api_base`.

use crate::config::Config;

/// A CF custom hostname as Noite tracks it: the CF id plus the raw status
/// (`pending`, `active`, …). Only `active` flips our claim to verified.
#[derive(Debug, Clone)]
pub struct CustomHostname {
    pub id: String,
    pub hostname: String,
    pub status: String,
}

impl CustomHostname {
    pub fn is_active(&self) -> bool {
        self.status.eq_ignore_ascii_case("active")
    }
}

fn base(cfg: &Config) -> anyhow::Result<(&str, &str, &str)> {
    let (Some(token), Some(zone)) = (cfg.cf_api_token.as_deref(), cfg.cf_zone_id.as_deref()) else {
        anyhow::bail!("Cloudflare is not configured (NOITE_CF_API_TOKEN/NOITE_CF_ZONE_ID)");
    };
    Ok((cfg.cf_api_base.trim_end_matches('/'), token, zone))
}

/// Register `hostname` on the instance's zone. The hostname starts
/// `pending` at Cloudflare (ownership verification); `verify` polls.
pub async fn create_custom_hostname(
    cfg: &Config,
    hostname: &str,
) -> anyhow::Result<CustomHostname> {
    let (base, token, zone) = base(cfg)?;
    let url = format!("{base}/client/v4/zones/{zone}/custom_hostnames");
    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(15))
        .json(&serde_json::json!({
            "hostname": hostname,
            "ssl": {"method": "http", "type": "dv"},
        }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("custom-hostname create unreachable: {}", short(&e)))?;
    read_hostname(response, "create").await
}

/// Re-read one custom hostname by CF id (the `verify` poll).
pub async fn get_custom_hostname(cfg: &Config, cf_id: &str) -> anyhow::Result<CustomHostname> {
    let (base, token, zone) = base(cfg)?;
    let url = format!("{base}/client/v4/zones/{zone}/custom_hostnames/{cf_id}");
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("custom-hostname poll unreachable: {}", short(&e)))?;
    read_hostname(response, "poll").await
}

/// Delete one custom hostname by CF id. The caller treats failure as a
/// warning (the claim row is already gone).
pub async fn delete_custom_hostname(cfg: &Config, cf_id: &str) -> anyhow::Result<()> {
    let (base, token, zone) = base(cfg)?;
    let url = format!("{base}/client/v4/zones/{zone}/custom_hostnames/{cf_id}");
    let response = reqwest::Client::new()
        .delete(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("custom-hostname delete unreachable: {}", short(&e)))?;
    let status = response.status();
    let value: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let ok = status.is_success() && value.get("success").and_then(|s| s.as_bool()) == Some(true);
    if !ok {
        anyhow::bail!(
            "custom-hostname delete refused (status {status}): {}",
            short(&cf_errors(&value))
        );
    }
    Ok(())
}

async fn read_hostname(response: reqwest::Response, op: &str) -> anyhow::Result<CustomHostname> {
    let status = response.status();
    let value: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let ok = status.is_success() && value.get("success").and_then(|s| s.as_bool()) == Some(true);
    if !ok {
        anyhow::bail!(
            "custom-hostname {op} refused (status {status}): {}",
            short(&cf_errors(&value))
        );
    }
    let result = value.get("result").unwrap_or(&serde_json::Value::Null);
    let id = result
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let hostname = result
        .get("hostname")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cf_status = result
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("pending")
        .to_string();
    if id.is_empty() || hostname.is_empty() {
        anyhow::bail!("custom-hostname {op} answered without an id/hostname");
    }
    Ok(CustomHostname {
        id,
        hostname,
        status: cf_status,
    })
}

/// Cloudflare's error codes joined for the operator log — never the token.
fn cf_errors(value: &serde_json::Value) -> String {
    value
        .get("errors")
        .and_then(|e| e.as_array())
        .map(|errors| {
            errors
                .iter()
                .map(|e| {
                    e.get("code")
                        .and_then(|c| c.as_u64())
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string())
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

/// One-line error text with no payload: transport errors can echo the URL.
fn short(e: &dyn std::fmt::Display) -> String {
    e.to_string().chars().take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A stub Cloudflare API: captures custom-hostname calls, serves
    /// scripted statuses. The client talks to it through `cf_api_base`,
    /// so no real call ever leaves the test.
    struct Stub {
        addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<(String, String, serde_json::Value)>>>,
        status: Arc<Mutex<String>>,
    }

    async fn stub() -> Stub {
        let seen: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> = Arc::default();
        let capture = seen.clone();
        let status: Arc<Mutex<String>> = Arc::new(Mutex::new("pending".to_string()));
        let current = status.clone();
        let app = axum::Router::new().route(
            "/client/v4/zones/{zone}/custom_hostnames/{rest}",
            axum::routing::post(
                move |axum::extract::Path((zone, rest)): axum::extract::Path<(String, String)>,
                      headers: axum::http::HeaderMap,
                      body: axum::Json<serde_json::Value>| async move {
                    let _ = rest;
                    let mut value = body.0;
                    value["zone"] = serde_json::Value::String(zone);
                    value["auth"] = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .into();
                    value["method"] = "POST".into();
                    capture.lock().unwrap().push((
                        "POST".to_string(),
                        current.lock().unwrap().clone(),
                        value,
                    ));
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "success": true,
                            "result": {
                                "id": "cf-host-1",
                                "hostname": "app.example.com",
                                "status": current.lock().unwrap().clone(),
                            },
                        })),
                    )
                },
            )
            .get(
                move |axum::extract::Path((zone, rest)): axum::extract::Path<(String, String)>,
                      headers: axum::http::HeaderMap| async move {
                    let _ = (zone, headers);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "success": true,
                            "result": {
                                "id": rest,
                                "hostname": "app.example.com",
                                "status": "active",
                            },
                        })),
                    )
                },
            )
            .delete(
                move |axum::extract::Path((_zone, _rest)): axum::extract::Path<(
                    String,
                    String,
                )>| async move {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(
                            serde_json::json!({"success": true, "result": {"id": "cf-host-1"}}),
                        ),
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
        Stub { addr, seen, status }
    }

    fn stubbed_cfg(stub: &Stub) -> Config {
        let mut cfg = crate::config::config_for_tests();
        cfg.cf_api_token = Some("test-token".into());
        cfg.cf_zone_id = Some("test-zone".into());
        cfg.cf_api_base = format!("http://127.0.0.1:{}", stub.addr.port());
        cfg
    }

    #[tokio::test]
    async fn create_registers_the_hostname_on_the_zone() {
        let stub = stub().await;
        let cfg = stubbed_cfg(&stub);
        let created = create_custom_hostname(&cfg, "app.example.com")
            .await
            .expect("create succeeds");
        assert_eq!(created.id, "cf-host-1");
        assert!(!created.is_active(), "fresh CF hostname is pending");
        let seen = stub.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "POST");
        assert_eq!(seen[0].2["hostname"], "app.example.com");
        assert_eq!(seen[0].2["zone"], "test-zone");
        assert_eq!(seen[0].2["auth"], "Bearer test-token");
    }

    #[tokio::test]
    async fn poll_reports_active_and_delete_removes() {
        let stub = stub().await;
        let cfg = stubbed_cfg(&stub);
        let polled = get_custom_hostname(&cfg, "cf-host-1")
            .await
            .expect("poll succeeds");
        assert!(polled.is_active(), "stub poll answers active");
        delete_custom_hostname(&cfg, "cf-host-1")
            .await
            .expect("delete succeeds");
    }

    #[tokio::test]
    async fn unconfigured_client_makes_no_call() {
        let stub = stub().await;
        let cfg = crate::config::config_for_tests();
        assert!(cfg.cf_api_token.is_none());
        let err = create_custom_hostname(&cfg, "app.example.com")
            .await
            .expect_err("unconfigured create fails inside");
        assert!(
            stub.seen.lock().unwrap().is_empty(),
            "no credentials means no call is attempted"
        );
        assert!(!format!("{err:#}").contains("test-token"));
    }

    /// Port of Outer hostile test 12 (Cloudflare half): a refused CF call
    /// carries the status and CF's error codes, never this install's token.
    #[tokio::test]
    async fn hostile_refusal_carries_no_token() {
        let app = axum::Router::new().route(
            "/client/v4/zones/{zone}/custom_hostnames/{rest}",
            axum::routing::post(
                |axum::extract::Path((_zone, _rest)): axum::extract::Path<(String, String)>| async move {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({"success": false, "errors": [{"code": 10000}]})),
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
        let mut cfg = crate::config::config_for_tests();
        cfg.cf_api_token = Some("test-token".into());
        cfg.cf_zone_id = Some("test-zone".into());
        cfg.cf_api_base = format!("http://127.0.0.1:{}", addr.port());
        let err = create_custom_hostname(&cfg, "app.example.com")
            .await
            .expect_err("a 403 create fails inside");
        let text = format!("{err:#}");
        assert!(
            !text.contains("test-token"),
            "refusal echoes the token: {text}"
        );
        assert!(text.contains("403"), "the refusal names the status: {text}");
    }
}
