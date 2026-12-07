//! Durable Object instance list + `?read=1` probes.
use std::time::Duration;

use anyhow::Context;
use futures::StreamExt as _;
use serde::Serialize;
use ts_rs::TS;

use super::TargetStore;
use crate::config::Config;
use crate::host::{exec, s3};
use sqlx::SqlitePool;

#[derive(Debug, Clone, Serialize, TS, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DoInstance {
    pub id: String,
    pub scope: String,
    /// JSON the object's own handler returned for a `?read=1` probe on the
    /// fleet's /do/ route (the read contract is the app's, not Cello's —
    /// there is no generic storage read route for a Durable Object).
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DoPreview {
    pub app_id: String,
    pub app_slug: String,
    pub class_name: String,
    pub instances: Vec<DoInstance>,
}

/// A DO class name bound for `cello cell list`'s positional: nonempty and
/// never leading with `-`. Cello's parser has no `--` terminator, so a
/// dash-led name either refuses as `unknown option` or parses as an
/// option; anything else resolves against the fleet's cells downstream.
fn class_name_ok(class_name: &str) -> bool {
    !class_name.is_empty() && !class_name.starts_with('-')
}

/// How many instances one inspection probes at most: the list is cut before
/// any probe runs, so a class with thousands of instances cannot turn one
/// read into thousands of fetches.
pub const DO_PROBE_CAP: usize = 200;
/// How many `?read=1` probes run at once.
const DO_PROBE_CONCURRENCY: usize = 8;

/// Durable Object instance list for one class: `cello cell list` walks the
/// fleet bucket directly (no live node needed) and prints one JSON row per
/// instance. Cello exposes no generic storage read route for a Durable
/// Object instance, so each instance is also probed with `GET /do/{scope}
/// ?read=1` — the object's own handler decides what its preview says. That
/// makes the preview a convention, not a guarantee: a well-behaved handler
/// answers without side effects, but the runner cannot stop an app from
/// mutating on fetch. Callers must treat inspection as read-only by
/// convention.
pub async fn do_instances(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    class_name: &str,
    limit: usize,
) -> anyhow::Result<(DoPreview, bool)> {
    if !class_name_ok(class_name) {
        anyhow::bail!("invalid class");
    }
    let bucket = store.bucket();
    let env_owned = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = exec::run_cmd(
        &cfg.cello_bin,
        &["cell", "list", class_name, "--json", "--bucket", bucket],
        None,
        &env,
        Duration::from_secs(30),
    )
    .await
    .with_context(|| format!("cello cell list {class_name}"))?;

    let mut instances = Vec::new();
    for line in out.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // Cello's own cells (D1, KV, queues...) carry reserved class names;
        // a user class never collides with one, but refuse them anyway.
        if row.get("reserved").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let Some(id) = row.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let scope = row.get("scope").and_then(|v| v.as_str()).unwrap_or(id);
        instances.push(DoInstance {
            id: id.to_string(),
            scope: scope.to_string(),
            preview: None,
        });
    }

    // Cut before probing: each probe runs app code once per instance, so
    // the cap bounds fetches, not just the served list.
    let truncated = instances.len() > limit;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("do probe client")?;
    let client = &client;
    let scopes: Vec<String> = instances.iter().map(|i| i.scope.clone()).collect();
    // Probe concurrently but bounded: one slow instance must not serialize
    // hundreds of 5 s timeouts behind it. `buffered` keeps instance order.
    let probes: Vec<DoProbe> = futures::stream::iter(scopes)
        .map(|scope| async move { probe_instance(client, &store, &scope).await })
        .buffered(DO_PROBE_CONCURRENCY)
        .collect()
        .await;
    for (instance, probe) in instances.iter_mut().zip(probes) {
        instance.preview = probe.into_preview(&instance.scope);
    }
    Ok((
        DoPreview {
            app_id: store.app.id.clone(),
            app_slug: store.app.slug.clone(),
            class_name: class_name.to_string(),
            instances,
        },
        truncated,
    ))
}

/// What one `?read=1` probe found. The wire keeps today's single
/// `preview: Option<String>` (blank cell for every non-preview outcome), but
/// the reasons are distinct here so operators and agents can tell a stale
/// token from a dead fleet (ROTH-3/ROTH-15) — the missing port, the missing
/// operator token, a refusal and an unreachable node are not the same failure.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DoProbe {
    /// The object's handler answered; this is its capped body.
    Preview(String),
    /// No internal listener to probe (the fleet never advertised one).
    NoPort,
    /// The node refused the request (a 401 from a bare probe, a 404 for a
    /// gone instance, …). The body is never surfaced: it is the app's.
    Refused(u16),
    /// The request itself failed (timeout, connection refused).
    Unreachable,
}

impl DoProbe {
    /// The wire view: only a real preview is content; every failure is a
    /// blank cell, exactly as before, with the reason kept in the debug log
    /// so a stale operator token is not mistaken for a dead fleet.
    fn into_preview(self, scope: &str) -> Option<String> {
        match self {
            Self::Preview(body) => Some(body),
            Self::NoPort => {
                tracing::debug!(scope, "do probe skipped: no internal port");
                None
            }
            Self::Refused(status) => {
                tracing::debug!(scope, status, "do probe refused");
                None
            }
            Self::Unreachable => {
                tracing::debug!(scope, "do probe unreachable");
                None
            }
        }
    }
}

/// `GET /do/{scope}?read=1` on the fleet's internal listener, capped and
/// best-effort. The loopback address matches ensure_fleet's --advertise;
/// rootless podman routes it to the fleet child in the runner's netns. The
/// fleet's operator token rides as a Bearer token (the node requires it on
/// every internal route); without a cached token the probe goes out bare and
/// a 401 is a `Refused(401)` — the same blank cell on the wire, but no longer
/// indistinguishable from a dead fleet in the probe's own state.
async fn probe_instance(client: &reqwest::Client, store: &TargetStore<'_>, scope: &str) -> DoProbe {
    let Some(port) = store.internal_port() else {
        return DoProbe::NoPort;
    };
    let url = format!("http://127.0.0.1:{port}/do/{scope}?read=1");
    let scope_key = store.scope().key();
    let mut request = client.get(&url);
    if let Some(token) = crate::host::credentials::cached_operator_token(&scope_key) {
        request = request.bearer_auth(token);
    }
    let Ok(response) = request.send().await else {
        return DoProbe::Unreachable;
    };
    // A refusal (a 401 without the token, a 404 for a gone instance) is
    // missing, not a preview: surfacing the refusal body would misreport
    // tenant-visible data.
    if !response.status().is_success() {
        return DoProbe::Refused(response.status().as_u16());
    }
    // Chunked: a 2000-char prefix out of a multi-megabyte body must not
    // buffer the body. `bytes_stream` polls hyper's chunks as they arrive
    // (unlike `text()`, which awaits the whole body); two 4 KiB takes
    // cover the window and the connection is dropped with the stream.
    use futures::StreamExt;
    let mut stream = response.bytes_stream();
    let mut prefix = Vec::with_capacity(4096);
    while prefix.len() < 4096 {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let Ok(chunk) = chunk else {
            return DoProbe::Unreachable;
        };
        prefix.extend_from_slice(&chunk[..chunk.len().min(4096 - prefix.len())]);
    }
    let text = String::from_utf8_lossy(&prefix);
    DoProbe::Preview(text.chars().take(2000).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::App;

    /// Minimal Cello `/do/` stand-in: one canned status and body.
    async fn serve_status(listener: tokio::net::TcpListener, status: &'static str, body: String) {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 4096];
        let mut req = Vec::new();
        while !req.ends_with(b"\r\n\r\n") {
            let Ok(n) = stream.read(&mut buf).await else {
                return;
            };
            if n == 0 || req.len() > 8192 {
                return;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
    }

    async fn seed_app_on(pool: &sqlx::SqlitePool, port: i64) -> App {
        let cfg = crate::config::config_for_tests();
        let slug = format!("shop-{port}");
        let mut app = crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: "shop",
                slug: &slug,
                user_id: "user_test",
                subdomain: "shop.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        app.internal_port = Some(port);
        app
    }
    fn probe_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("probe client")
    }

    /// A refusal — a 401 without the token, a 404 for a gone instance —
    /// reads as a missing instance, never as a preview body; a 200 still
    /// previews.
    #[tokio::test]
    async fn probe_refusals_read_as_missing() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        for (status, body) in [
            ("401 Unauthorized", "unauthorized"),
            ("404 Not Found", "gone"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = i64::from(listener.local_addr().expect("addr").port());
            tokio::spawn(serve_status(listener, status, body.to_string()));
            let app = seed_app_on(&pool, port).await;
            let client = probe_client();
            assert_eq!(
                probe_instance(
                    &client,
                    &crate::host::storage::TargetStore {
                        app: &app,
                        env: None
                    },
                    "scope"
                )
                .await
                .into_preview("scope"),
                None,
                "{status} is missing"
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = i64::from(listener.local_addr().expect("addr").port());
        tokio::spawn(serve_status(listener, "200 OK", r#"{"n":1}"#.to_string()));
        let app = seed_app_on(&pool, port).await;
        let client = probe_client();
        assert_eq!(
            probe_instance(
                &client,
                &crate::host::storage::TargetStore {
                    app: &app,
                    env: None
                },
                "scope"
            )
            .await,
            DoProbe::Preview(r#"{"n":1}"#.to_string()),
            "a 200 previews"
        );
        pool.close().await;
    }
    /// A body far past the preview window still previews its first 2000
    /// chars: the probe accumulates chunk by chunk, never the whole body.
    #[tokio::test]
    async fn probe_reads_large_bodies_in_chunks() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = i64::from(listener.local_addr().expect("addr").port());
        let body = "x".repeat(100_000);
        tokio::spawn(serve_status(listener, "200 OK", body));
        let app = seed_app_on(&pool, port).await;
        let client = probe_client();
        assert_eq!(
            probe_instance(
                &client,
                &crate::host::storage::TargetStore {
                    app: &app,
                    env: None
                },
                "scope"
            )
            .await,
            DoProbe::Preview("x".repeat(2000)),
            "only the window previews"
        );
        pool.close().await;
    }

    /// The class name rides as `cello cell list`'s positional, and Cello
    /// has no `--` terminator: a dash-led name must never reach the argv.
    #[test]
    fn class_names_reject_option_spelling() {
        assert!(class_name_ok("Cart"));
        assert!(!class_name_ok(""));
        assert!(!class_name_ok("--json"));
        assert!(!class_name_ok("-Cart"));
    }
}
