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

/// Delete one custom hostname by CF id (idempotent: a 404 means the
/// object is already gone, which is the desired end state). The caller
/// treats other failures as a warning (the claim row is already gone).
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
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(());
    }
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

/// Test stub shared by the client tests below and the service-level domain
/// tests (`service::domains`): captures custom-hostname calls and serves a
/// scripted status, so no real call ever leaves the test.
#[cfg(test)]
pub(crate) mod test_stub {
    use super::*;
    use std::sync::{Arc, Mutex};

    pub(crate) struct Stub {
        pub(crate) addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<(String, String, serde_json::Value)>>>,
        status: Arc<Mutex<String>>,
        echo_override: Arc<Mutex<Option<String>>>,
        fail_delete: Arc<Mutex<bool>>,
    }
    impl Stub {
        pub(crate) async fn start() -> Stub {
            Self::start_with("pending").await
        }

        pub(crate) async fn start_with(initial: &str) -> Stub {
            let seen: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> = Arc::default();
            let capture = seen.clone();
            let status: Arc<Mutex<String>> = Arc::new(Mutex::new(initial.to_string()));
            let current = status.clone();
            let polled = status.clone();
            let echo_override: Arc<Mutex<Option<String>>> = Arc::default();
            let echo = echo_override.clone();
            let fail_delete: Arc<Mutex<bool>> = Arc::default();
            let fail = fail_delete.clone();
            let app = Self::app(capture, current, polled, echo, fail);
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
                echo_override,
                fail_delete,
            }
        }

        fn app(
            capture: Arc<Mutex<Vec<(String, String, serde_json::Value)>>>,
            current: Arc<Mutex<String>>,
            polled: Arc<Mutex<String>>,
            echo_override: Arc<Mutex<Option<String>>>,
            fail_delete: Arc<Mutex<bool>>,
        ) -> axum::Router {
            let delete_fail = fail_delete.clone();
            let create_echo = echo_override.clone();
            // The call log is shared: the collection route's create POST
            // and the item route's poll GET and delete all append to it.
            let delete_capture = capture.clone();
            let delete_current = current.clone();
            // The collection route takes the create POST (no id segment);
            // the item route takes the poll GET and the delete.
            let create = move |axum::extract::Path(zone): axum::extract::Path<String>,
                               headers: axum::http::HeaderMap,
                               body: axum::Json<serde_json::Value>| {
                let capture = capture.clone();
                let current = current.clone();
                let create_echo = create_echo.clone();
                async move {
                    let mut value = body.0;
                    value["zone"] = serde_json::Value::String(zone);
                    value["auth"] = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .into();
                    value["method"] = "POST".into();
                    let echoed = create_echo
                        .lock()
                        .unwrap()
                        .clone()
                        .map(serde_json::Value::String)
                        .unwrap_or_else(|| value["hostname"].clone());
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
                                "hostname": echoed,
                                "status": current.lock().unwrap().clone(),
                            },
                        })),
                    )
                }
            };
            axum::Router::new()
                .route(
                    "/client/v4/zones/{zone}/custom_hostnames",
                    axum::routing::post(create),
                )
                .route(
                    "/client/v4/zones/{zone}/custom_hostnames/{rest}",
                    axum::routing::get(
                    move |axum::extract::Path((_zone, rest)): axum::extract::Path<(String, String)>| {
                        let polled = polled.clone();
                        async move {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "success": true,
                                    "result": {
                                        "id": rest,
                                        "hostname": "app.example.com",
                                        "status": polled.lock().unwrap().clone(),
                                    },
                                })),
                            )
                        }
                    },
                )
                .delete(
                    move |axum::extract::Path((zone, rest)): axum::extract::Path<(
                        String,
                        String,
                    )>| {
                        let capture = delete_capture.clone();
                        let current = delete_current.clone();
                        let delete_fail = delete_fail.clone();
                        async move {
                            capture.lock().unwrap().push((
                                "DELETE".to_string(),
                                current.lock().unwrap().clone(),
                                serde_json::json!({"zone": zone, "id": rest}),
                            ));
                            if *delete_fail.lock().unwrap() {
                                return (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    axum::Json(
                                        serde_json::json!({"success": false, "errors": [{"code": 9000}]}),
                                    ),
                                );
                            }
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(
                                    serde_json::json!({"success": true, "result": {"id": "cf-host-1"}}),
                                ),
                            )
                        }
                    },
                ),
            )
        }

        /// Script the create echo: answers a fixed hostname instead of
        /// the requested one (the echo-mismatch test).
        pub(crate) fn set_echo(&self, hostname: &str) {
            *self.echo_override.lock().unwrap() = Some(hostname.to_string());
        }

        /// Script DELETE to fail (the orphan-retention test).
        pub(crate) fn set_fail_delete(&self, fail: bool) {
            *self.fail_delete.lock().unwrap() = fail;
        }

        /// Script the status the stub serves from now on (`pending` holds
        /// a verify, `active` flips it).
        pub(crate) fn set_status(&self, status: &str) {
            *self.status.lock().unwrap() = status.to_string();
        }

        /// Every captured call: `(method, served status, body + zone/auth)`.
        pub(crate) fn calls(&self) -> Vec<(String, String, serde_json::Value)> {
            self.seen.lock().unwrap().clone()
        }

        /// A client config pointed at this stub (token + zone set, so the
        /// CF path engages).
        pub(crate) fn cfg(&self) -> Config {
            let mut cfg = crate::config::config_for_tests();
            cfg.cf_api_token = Some("test-token".into());
            cfg.cf_zone_id = Some("test-zone".into());
            cfg.cf_api_base = format!("http://127.0.0.1:{}", self.addr.port());
            cfg
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_stub::Stub;
    use super::*;

    #[tokio::test]
    async fn create_registers_the_hostname_on_the_zone() {
        let stub = Stub::start().await;
        let cfg = stub.cfg();
        let created = create_custom_hostname(&cfg, "app.example.com")
            .await
            .expect("create succeeds");
        assert_eq!(created.id, "cf-host-1");
        assert!(!created.is_active(), "fresh CF hostname is pending");
        let seen = stub.calls();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "POST");
        assert_eq!(seen[0].2["hostname"], "app.example.com");
        assert_eq!(seen[0].2["zone"], "test-zone");
        assert_eq!(seen[0].2["auth"], "Bearer test-token");
    }

    #[tokio::test]
    async fn poll_reports_active_and_delete_removes() {
        let stub = Stub::start().await;
        stub.set_status("active");
        let cfg = stub.cfg();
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
        let stub = Stub::start().await;
        let cfg = crate::config::config_for_tests();
        assert!(cfg.cf_api_token.is_none());
        let err = create_custom_hostname(&cfg, "app.example.com")
            .await
            .expect_err("unconfigured create fails inside");
        assert!(
            stub.calls().is_empty(),
            "no credentials means no call is attempted"
        );
        assert!(!format!("{err:#}").contains("test-token"));
    }

    /// Port of Outer hostile test 12 (Cloudflare half): a refused CF call
    /// carries the status and CF's error codes, never this install's token.
    #[tokio::test]
    async fn hostile_refusal_carries_no_token() {
        let app = axum::Router::new().route(
            "/client/v4/zones/{zone}/custom_hostnames",
            axum::routing::post(
                |axum::extract::Path(_zone): axum::extract::Path<String>| async move {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(
                            serde_json::json!({"success": false, "errors": [{"code": 10000}]}),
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

    /// Deleting an already-gone object (404) is success: the desired end
    /// state holds, so callers do not treat it as a failure.
    #[tokio::test]
    async fn delete_tolerates_already_gone_object() {
        let app = axum::Router::new().route(
            "/client/v4/zones/{zone}/custom_hostnames/{rest}",
            axum::routing::delete(|| async {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"success": false, "errors": [{"code": 7003}]})),
                )
            }),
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
        delete_custom_hostname(&cfg, "gone-id")
            .await
            .expect("a 404 delete is the desired end state");
    }
}
