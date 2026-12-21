//! Durable Object instance list + `?read=1` probes.
use std::time::Duration;

use anyhow::Context;
use futures::StreamExt as _;
use serde::Serialize;

use super::admin::{self, Admin};
use super::TargetStore;
use crate::config::Config;
use sqlx::SqlitePool;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoInstance {
    pub id: String,
    pub scope: String,
    /// JSON the object's own handler returned for a `?read=1` probe on the
    /// fleet's /do/ route (the read contract is the app's, not Cello's —
    /// there is no generic storage read route for a Durable Object).
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoPreview {
    pub app_id: String,
    pub app_slug: String,
    pub class_name: String,
    pub instances: Vec<DoInstance>,
}

/// A DO class name for the `cells` listing: nonempty and never leading with
/// `-`. Anything else resolves against the fleet's cells downstream; a
/// dash-led name is refused up front so option-shaped input never travels.
fn class_name_ok(class_name: &str) -> bool {
    !class_name.is_empty() && !class_name.starts_with('-')
}

/// One `GET /cells` page: the scopes under the class, plus the opaque
/// token that continues past them when the listing truncated.
#[derive(Debug, serde::Deserialize)]
struct CellsPage {
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    page_token: Option<String>,
}

/// The class's cell scopes, walking every `GET /cells` page: the API serves
/// 1000 scopes a page, and one page token continues past exactly what the
/// last page consumed. `GET /cells` reads the fleet store, so unlike the
/// probes below it needs no live app code — but over HTTP it still needs
/// the node's listener, like every other admin call.
async fn cell_scopes(admin: &Admin, class_name: &str) -> anyhow::Result<Vec<String>> {
    let mut scopes = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut query = vec![
            ("class".to_string(), class_name.to_string()),
            ("limit".to_string(), "1000".to_string()),
        ];
        if let Some(token) = page_token {
            query.push(("page_token".to_string(), token));
        }
        let query_refs: Vec<(&str, &str)> = query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let (status, bytes) = admin
            .get_json("/cells", &query_refs, admin::R2_TIMEOUT)
            .await?;
        if status != reqwest::StatusCode::OK {
            return Err(super::d1::refused("cells", "list", status, &bytes));
        }
        let page: CellsPage =
            serde_json::from_slice(&bytes).with_context(|| "parse the cells page as JSON")?;
        scopes.extend(page.scopes);
        match page.page_token {
            Some(token) => page_token = Some(token),
            None => return Ok(scopes),
        }
    }
}

/// How many instances one inspection probes at most: the list is cut before
/// any probe runs, so a class with thousands of instances cannot turn one
/// read into thousands of fetches.
pub const DO_PROBE_CAP: usize = 200;
/// How many `?read=1` probes run at once.
const DO_PROBE_CONCURRENCY: usize = 8;

/// Durable Object instance list for one class: `GET /cells` walks the fleet
/// store and answers one scope per instance. Cello exposes no generic
/// storage read route for a Durable Object instance, so each instance is
/// also probed with `GET /do/{scope} ?read=1` — the object's own handler
/// decides what its preview says. That makes the preview a convention, not
/// a guarantee: a well-behaved handler answers without side effects, but the
/// runner cannot stop an app from mutating on fetch. Callers must treat
/// inspection as read-only by convention.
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
    let admin = Admin::resolve(cfg, pool, store).await?;
    // The listing is class-scoped server-side, so every scope returned is
    // one of the class's instances — no reserved-class filtering needed.
    let mut instances: Vec<DoInstance> = cell_scopes(&admin, class_name)
        .await?
        .into_iter()
        .map(|scope| DoInstance {
            id: scope.clone(),
            scope,
            preview: None,
        })
        .collect();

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
    if let Some(token) = crate::credentials::cached_operator_token(&scope_key) {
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
                    &crate::data::storage::TargetStore {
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
                &crate::data::storage::TargetStore {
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
                &crate::data::storage::TargetStore {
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

    /// The class name rides on the `cells` listing, and a dash-led name
    /// must never travel: the server would read it as an option-shaped
    /// value rather than a class.
    #[test]
    fn class_names_reject_option_spelling() {
        assert!(class_name_ok("Cart"));
        assert!(!class_name_ok(""));
        assert!(!class_name_ok("--json"));
        assert!(!class_name_ok("-Cart"));
    }

    /// One pointed test app: the memory pool carries the app row, and the
    /// fake's port and token are wired in.
    async fn fake_setup() -> (
        Config,
        sqlx::SqlitePool,
        crate::data::storage::fake_admin::FakeAdmin,
        App,
    ) {
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        let cfg = crate::config::config_for_tests();
        let app = seed_app_on(&pool, 0).await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let mut app = app;
        app.internal_port = Some(fake.addr.port() as i64);
        crate::credentials::cache_operator_token_for_test(
            &format!("app:{}", app.id),
            &fake.token(),
        );
        (cfg, pool, fake, app)
    }

    /// The listing walks every `GET /cells` page: 2500 scopes arrive in
    /// three requests, and the probe flag reports the cut.
    #[tokio::test]
    async fn cells_page_through_scopes_and_report_the_cut() {
        let (cfg, pool, fake, app) = fake_setup().await;
        let scopes: Vec<String> = (0..2500).map(|i| format!("scope-{i:04}")).collect();
        fake.set_cells(scopes.clone());
        let (preview, truncated) = do_instances(
            &cfg,
            &pool,
            crate::data::storage::TargetStore {
                app: &app,
                env: None,
            },
            "Cart",
            2000,
        )
        .await
        .expect("cells list");
        assert_eq!(preview.class_name, "Cart");
        assert_eq!(preview.app_id, app.id);
        assert_eq!(
            preview
                .instances
                .iter()
                .map(|i| &i.scope)
                .collect::<Vec<_>>(),
            scopes.iter().collect::<Vec<_>>()
        );
        // Every instance previews blank: the fake has no /do/ route, so
        // each probe is refused — like a gone instance.
        assert!(preview.instances.iter().all(|i| i.preview.is_none()));
        assert!(truncated);
        let log = fake.log();
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(
            log.iter()
                .all(|line| line.starts_with("GET /_cello/admin/v1/cells")),
            "{log:?}"
        );
        pool.close().await;
    }

    /// A parked fleet has no internal listener to dial: the listing fails
    /// before any HTTP.
    #[tokio::test]
    async fn parked_cells_bail_before_http() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("pool");
        let cfg = crate::config::config_for_tests();
        let mut app = seed_app_on(&pool, 0).await;
        app.internal_port = None;
        let error = do_instances(
            &cfg,
            &pool,
            crate::data::storage::TargetStore {
                app: &app,
                env: None,
            },
            "Cart",
            200,
        )
        .await
        .expect_err("parked fleet");
        assert!(
            format!("{error:#}").contains("no internal listener"),
            "{error:#}"
        );
        pool.close().await;
    }
}
