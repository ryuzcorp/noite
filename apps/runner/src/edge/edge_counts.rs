//! Pull the edge's exact counters into the runner (stack spec §4.5).
//!
//! The edge counts every admitted request per app zone, per minute and per
//! month. This pull runs on every route push (changed or not): per-minute
//! buckets land in `edge_minute` for the usage feed, and the month total
//! refreshes `project_edge.month_used`, which the next table push carries
//! back as the monthly-cap baseline. A failed pull only warns: the edge
//! keeps counting, and the next tick retries. A retried pull never
//! double-counts — `edge_minute` rows are keyed by `(app_id, minute_ts)`
//! and `month_used` only moves to the edge's cumulative max.

use std::collections::HashMap;

use crate::config::Config;
use crate::db;

/// One pull of `GET /edge/counts`: per-zone minute buckets (unix minutes as
/// JSON string keys) and per-zone month totals.
#[derive(Debug, serde::Deserialize)]
struct CountsPayload {
    #[serde(default)]
    minutes: HashMap<String, HashMap<String, u64>>,
    #[serde(default)]
    months: HashMap<String, HashMap<String, u64>>,
    /// One-time look-token hashes the edge admitted since the last pull.
    #[serde(default)]
    consumed: Vec<String>,
}

fn admin_url(cfg: &Config) -> String {
    format!("{}/edge/counts", cfg.caddy_admin_url.trim_end_matches('/'))
}

/// The app zone of one slug, as `edge_table::app_zone` names it. Parsed
/// back here so the pull attributes each zone to its project: zones the
/// runner did not name (platform zones, unknown slugs) are skipped, never
/// attributed to the wrong app.
fn zone_slug(zone: &str) -> Option<&str> {
    zone.strip_prefix("app:")?.strip_suffix(":all")
}

/// Pull the edge counters and persist them. Best-effort: any failure is a
/// warning, never a push failure.
pub async fn pull_edge_counts(pool: &sqlx::SqlitePool, cfg: &Config) {
    if let Err(err) = pull_inner(pool, cfg).await {
        tracing::warn!(error = %err, "edge counts pull failed; the edge keeps counting");
    }
}

async fn pull_inner(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<()> {
    let payload: CountsPayload = reqwest::Client::new()
        .get(admin_url(cfg))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let apps = db::list_apps(pool).await?;
    let by_slug: HashMap<&str, &str> = apps
        .iter()
        .map(|app| (app.slug.as_str(), app.id.as_str()))
        .collect();
    let window = db::current_month_window();
    for (zone, minutes) in &payload.minutes {
        let Some(slug) = zone_slug(zone) else {
            continue;
        };
        let Some(app_id) = by_slug.get(slug) else {
            continue;
        };
        let mut rows = Vec::with_capacity(minutes.len());
        for (minute_unix, count) in minutes {
            let Ok(unix) = minute_unix.parse::<i64>() else {
                continue;
            };
            let Some(ts) = chrono::DateTime::from_timestamp(unix, 0) else {
                continue;
            };
            rows.push((ts.format("%Y-%m-%dT%H:%MZ").to_string(), *count as i64));
        }
        db::record_edge_minutes(pool, app_id, &rows).await?;
    }
    // The month baseline only moves to the edge's cumulative max within
    // the running window: the edge restarts at zero, the runner never
    // moves the baseline backwards.
    let policies = db::list_project_edges(pool).await?;
    for policy in policies {
        if policy.month_window != window {
            continue;
        }
        let Some(app) = apps.iter().find(|a| a.id == policy.app_id) else {
            continue;
        };
        let zone = format!("app:{}:all", app.slug);
        let edge_total = payload
            .months
            .get(&zone)
            .and_then(|m| m.get(&window))
            .copied()
            .unwrap_or(0) as i64;
        if edge_total > policy.month_used {
            persist_month_baseline(pool, &policy.app_id, &window, edge_total).await?;
        }
    }
    // One-time look admissions are spent: marking them used drops them
    // from the next pushed table (durable single use to back the edge's
    // in-memory first-presentation-wins mark). Runs once per pull, not per
    // policy: the mark is idempotent, but a per-policy call would re-mark
    // (and re-GC) the same set once per project.
    if !payload.consumed.is_empty() {
        db::mark_look_tokens_used(pool, &payload.consumed).await?;
    }
    Ok(())
}

/// Persist one project's monthly baseline under the migration barrier, writing
/// only the derived counter.
///
/// The caller's `list_project_edges` snapshot is pre-lock: another writer may
/// have changed `index_policy`/`monthly_cap` since. So this takes
/// `BEGIN IMMEDIATE` (like every settings writer), and the UPDATE itself is
/// column-scoped (`month_used` only, `MAX`-merged, window-checked), never a
/// whole-row rewrite that would revert that policy change. A fenced project
/// keeps its old baseline; the next pull after resume retries.
async fn persist_month_baseline(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    window: &str,
    month_used: i64,
) -> anyhow::Result<()> {
    let mut tx = match crate::db::fence::begin_write(pool, app_id).await {
        Ok(tx) => tx,
        Err(
            crate::db::fence::WriteRefusal::Fenced(_)
            | crate::db::fence::WriteRefusal::Embargoed(_),
        ) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    db::advance_month_used(&mut *tx, app_id, window, month_used).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::persist_month_baseline;
    use crate::db;
    use crate::models::ProjectEdge;

    async fn pool_and_app() -> (
        sqlx::SqlitePool,
        crate::models::App,
        crate::testutil::TempDir,
    ) {
        let guard = crate::testutil::TempDir::new("noite-edge-counts");
        let url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        let pool = db::connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = db::create_app(
            &pool,
            &cfg,
            db::NewApp {
                name: "counted",
                slug: "counted",
                user_id: "local",
                subdomain: "counted.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        (pool, app, guard)
    }

    /// The pull reads `list_project_edges` before its write transaction. A
    /// whole-row rewrite from that snapshot reverted a policy change committed
    /// in between (and ignored the `MAX` rule); the column-scoped advance
    /// cannot.
    #[tokio::test]
    async fn a_stale_pull_snapshot_cannot_revert_a_policy_change() {
        let (pool, app, _guard) = pool_and_app().await;
        let window = db::current_month_window();
        // What the pull's `list_project_edges` saw: the defaults.
        let stale = db::get_project_edge(&pool, &app.id).await.unwrap();
        assert_eq!(stale.index_policy, "index");
        // A limits write commits after that snapshot and before the pull's
        // own write transaction.
        let mut tx = db::fence::begin_write(&pool, &app.id).await.unwrap();
        db::set_project_edge(
            &mut *tx,
            &ProjectEdge {
                app_id: app.id.clone(),
                index_policy: "noindex".into(),
                monthly_cap: Some(500),
                month_used: 0,
                month_window: window.clone(),
                updated_at: crate::models::now_iso(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        // The pull persists its observation from the stale snapshot.
        persist_month_baseline(&pool, &stale.app_id, &window, 42)
            .await
            .unwrap();
        let edge = db::get_project_edge(&pool, &app.id).await.unwrap();
        assert_eq!(edge.index_policy, "noindex", "policy reverted by the pull");
        assert_eq!(edge.monthly_cap, Some(500), "cap reverted by the pull");
        assert_eq!(edge.month_used, 42);
        // A retried or lagging pull never moves the baseline backwards.
        persist_month_baseline(&pool, &stale.app_id, &window, 7)
            .await
            .unwrap();
        assert_eq!(
            db::get_project_edge(&pool, &app.id)
                .await
                .unwrap()
                .month_used,
            42
        );
        // A fenced project keeps its old baseline; the next pull retries.
        let _ = db::fence::begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin fence");
        persist_month_baseline(&pool, &stale.app_id, &window, 99)
            .await
            .expect("a fenced pull is skipped, not an error");
        assert_eq!(
            db::get_project_edge(&pool, &app.id)
                .await
                .unwrap()
                .month_used,
            42
        );
    }

    /// Outer prod shape, end to end through the real edge: `cloud` tenancy,
    /// external ingress, the signed edge-auth hook armed on every app route,
    /// and the image-built Caddy binary serving the runner-rendered
    /// Caddyfile. An ordinary customer app — no monthly cap, no per-app
    /// rate limit — must still land exact per-minute rows that read back
    /// through the usage feed itself: metering is not gated on enforcement
    /// config. The capped app beside it is the control: it counted even
    /// before the fix, so an empty control means the harness is broken,
    /// not the product.
    #[cfg(unix)]
    #[tokio::test]
    async fn prod_shape_uncapped_app_requests_reach_the_usage_feed() {
        use crate::api::tests::Harness;
        use crate::authority::grants::{self, NewGrant};
        use crate::authority::{Resource, Scope};
        use crate::config::{EdgeAuthConfig, Tenancy};
        use crate::edge::tunnel::PublicApiMode;
        use crate::models::new_id;
        use tower::ServiceExt;

        // The image-built Caddy (Dockerfile caddy-build stage, carrying the
        // `edge_routes` module): `NOITE_CADDY_BIN` first, `caddy` on PATH.
        // CI provisions it and refuses to skip; a local run without one
        // skips with a message instead of failing.
        let caddy = std::env::var("NOITE_CADDY_BIN")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::process::Command::new("caddy")
                    .arg("version")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
                    .then(|| "caddy".to_string())
            });
        let Some(caddy) = caddy else {
            if std::env::var("CI").is_ok() {
                panic!(
                    "usage counts test needs the image-built caddy: CI provisions it \
                     via the Dockerfile caddy-build stage (NOITE_CADDY_BIN)"
                );
            }
            eprintln!("SKIP prod-shape counts test: no caddy binary (set NOITE_CADDY_BIN)");
            return;
        };

        async fn free_port() -> u16 {
            tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("ephemeral port")
                .local_addr()
                .expect("port addr")
                .port()
        }
        let site_port = free_port().await;
        let admin_port = free_port().await;
        let hook_secret = "test-hook-secret-0123456789abcdef".to_string();
        let hook_dir = std::env::temp_dir().join(format!("noite-edge-hook-{}", new_id()));
        let socket_path = hook_dir.join("edge.sock");
        let hook_secret_cfg = hook_secret.clone();
        let routes_path = std::env::temp_dir()
            .join(format!("noite-edge-routes-{}.json", new_id()))
            .to_string_lossy()
            .into_owned();
        let caddyfile_path = std::env::temp_dir()
            .join(format!("noite-edge-Caddyfile-{}", new_id()))
            .to_string_lossy()
            .into_owned();
        let access_log_path = std::env::temp_dir()
            .join(format!("noite-edge-access-{}.log", new_id()))
            .to_string_lossy()
            .into_owned();
        let h = Harness::with_config(move |cfg| {
            std::fs::create_dir_all(&hook_dir).expect("hook dir");
            std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o700))
                .expect("hook dir mode");
            cfg.tenancy = Tenancy::Cloud;
            cfg.external_ingress = true;
            cfg.external_ingress_uids = vec![20000];
            cfg.edge_auth = Some(EdgeAuthConfig {
                socket: socket_path.to_string_lossy().into_owned(),
                secret: hook_secret_cfg.clone(),
                timeout_ms: 2000,
                cookies: vec!["__Host-outer-access".into()],
                challenge_path: "/.noite/auth".into(),
                report_path: String::new(),
                owner_uid: None,
            });
            cfg.tunnel_edge_bind = format!("127.0.0.1:{site_port}");
            cfg.caddy_admin_url = format!("http://127.0.0.1:{admin_port}");
            cfg.routes_path = routes_path.clone();
            // Both survive the Harness temp dir so a failure leaves the
            // exact rendering and the access log behind for diagnosis.
            cfg.caddyfile_path = caddyfile_path.clone();
            cfg.caddy_access_log = access_log_path.clone();
            cfg.tunnel_public_api = PublicApiMode::GrantsViaTunnel;
        })
        .await;
        use std::os::unix::fs::PermissionsExt;

        // One fake fleet behind both apps: every proxied request answers
        // 200 with a plain body (no HTML, so the cloud telemetry pass
        // leaves it alone), including the edge readiness probe
        // (`/.well-known/cello/health`), which must answer 200 or the
        // hold renders Starting instead of proxying.
        let fleet_ok = || async { ([(axum::http::header::CONTENT_TYPE, "text/plain")], "ok") };
        let fleet_app = axum::Router::new()
            .route("/", axum::routing::any(fleet_ok))
            .route("/{*rest}", axum::routing::any(fleet_ok));
        let fleet_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fleet bind");
        let fleet_port = fleet_listener.local_addr().expect("fleet port").port() as i64;
        tokio::spawn(async move {
            axum::serve(fleet_listener, fleet_app)
                .await
                .expect("fleet serve");
        });

        async fn running_app(
            pool: &sqlx::SqlitePool,
            cfg: &crate::config::Config,
            slug: &str,
            port: i64,
        ) -> crate::models::App {
            let app = db::create_app(
                pool,
                cfg,
                db::NewApp {
                    name: slug,
                    slug,
                    user_id: "local",
                    subdomain: &format!("{slug}.localhost"),
                    listen: port,
                    internal: port + 1,
                },
            )
            .await
            .expect("seed app");
            sqlx::query(
                "UPDATE app SET status = 'running', last_deploy_sha = 'abc1234' WHERE id = ?",
            )
            .bind(&app.id)
            .execute(pool)
            .await
            .expect("mark deployed");
            app
        }
        let plain = running_app(&h.state.pool, &h.state.config, "plain", fleet_port).await;
        let capped = running_app(&h.state.pool, &h.state.config, "capped", fleet_port).await;
        // The control carries a monthly cap through the real limits writer,
        // the way an operator sets one.
        crate::service::limits::set(
            &h.state,
            &capped.id,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(1_000_000),
            None,
            None,
            None,
            Some("admin"),
        )
        .await
        .expect("monthly cap");

        // The co-located authority: an allow-all signer over the real Unix
        // socket transport, answering the edge's 204 allow with a valid
        // response HMAC.
        let socket = h
            .state
            .config
            .edge_auth
            .as_ref()
            .expect("hook armed")
            .socket
            .clone();
        let socket = std::path::PathBuf::from(socket);
        if socket.exists() {
            std::fs::remove_file(&socket).ok();
        }
        let hook_listener = tokio::net::UnixListener::bind(&socket).expect("hook bind");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = hook_listener.accept().await else {
                    return;
                };
                let secret = hook_secret.clone();
                tokio::spawn(async move {
                    let serve = hyper::server::conn::http1::Builder::new().serve_connection(
                        hyper_util::rt::TokioIo::new(stream),
                        hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let secret = secret.clone();
                                async move {
                                    let collected =
                                        http_body_util::BodyExt::collect(req.into_body())
                                            .await
                                            .map_err(anyhow::Error::from)?;
                                    let payload: serde_json::Value =
                                        serde_json::from_slice(&collected.to_bytes())
                                            .map_err(anyhow::Error::from)?;
                                    let id = payload
                                        .get("request_id")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or_default();
                                    let material = format!("response\n{id}\n204\n\n\n");
                                    use hmac::{KeyInit, Mac};
                                    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(
                                        secret.as_bytes(),
                                    )
                                    .map_err(anyhow::Error::from)?;
                                    mac.update(material.as_bytes());
                                    let sig = format!(
                                        "sha256={}",
                                        mac.finalize()
                                            .into_bytes()
                                            .iter()
                                            .map(|b| format!("{b:02x}"))
                                            .collect::<String>()
                                    );
                                    hyper::Response::builder()
                                        .status(hyper::StatusCode::NO_CONTENT)
                                        .header("X-Noite-Edge-Auth-Response-Signature", sig)
                                        .body(http_body_util::Full::new(bytes::Bytes::new()))
                                        .map_err(anyhow::Error::from)
                                }
                            },
                        ),
                    );
                    serve.await.ok();
                });
            }
        });

        // The production rendering for this config, byte-identical except
        // the loopback admin endpoint, which moves to an ephemeral port so
        // parallel lanes never collide.
        crate::edge::caddy::write_static_caddyfile(&h.state.config)
            .await
            .expect("render caddyfile");
        let raw = tokio::fs::read_to_string(&h.state.config.caddyfile_path)
            .await
            .expect("read caddyfile");
        assert!(
            raw.contains("edge_routes {"),
            "rendered Caddyfile lost the edge module"
        );
        let rendered = raw.replace(
            "admin 127.0.0.1:2019",
            &format!("admin 127.0.0.1:{admin_port}"),
        );
        tokio::fs::write(&h.state.config.caddyfile_path, rendered)
            .await
            .expect("write caddyfile");
        let mut child = tokio::process::Command::new(&caddy)
            .args([
                "run",
                "--config",
                &h.state.config.caddyfile_path,
                "--adapter",
                "caddyfile",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("caddy spawn");
        // Readiness without a wall-clock sleep: the test watches the
        // child's own log for the line Caddy prints once it serves, and the
        // admin endpoint starts before that line, so one GET after it lands
        // cannot race. The tail stays in memory for the failure message.
        let mut stderr = child.stderr.take().expect("caddy stderr");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let log_tail: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tail_writer = std::sync::Arc::clone(&log_tail);
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(&mut stderr).lines();
            let mut ready_tx = Some(ready_tx);
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("serving initial configuration") {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(());
                    }
                }
                if let Ok(mut tail) = tail_writer.lock() {
                    tail.push(line);
                    if tail.len() > 30 {
                        tail.remove(0);
                    }
                }
            }
        });
        if tokio::time::timeout(std::time::Duration::from_secs(20), ready_rx)
            .await
            .is_err()
        {
            let tail = log_tail
                .lock()
                .map(|tail| tail.join("\n"))
                .unwrap_or_default();
            child.kill().await.ok();
            panic!("caddy never served; log tail:\n{tail}");
        }
        let admin = h.state.config.caddy_admin_url.clone();
        let admin_client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("admin client");
        let live = admin_client
            .get(format!("{admin}/edge/routes"))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .expect("edge admin answers once Caddy serves");
        assert!(
            live.status().is_success(),
            "edge module must be loaded: {}",
            live.status()
        );

        // The real table push, then real bytes through the real edge.
        let pushed = crate::edge::edge_table::push_routes(&h.state.pool, &h.state.config)
            .await
            .expect("push routes");
        assert_eq!(
            pushed,
            crate::edge::edge_table::Pushed::Accepted,
            "table push must land on the live edge"
        );

        async fn edge_get(site_port: u16, host: &str) -> (u16, String) {
            let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{site_port}"))
                .await
                .expect("edge dial");
            let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            tokio::io::AsyncWriteExt::write_all(&mut stream, req.as_bytes())
                .await
                .expect("edge write");
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
                .await
                .expect("edge read");
            let text = String::from_utf8_lossy(&buf).into_owned();
            let status = text
                .lines()
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .nth(1)
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            (status, text)
        }
        for _ in 0..5 {
            let (status, body) = edge_get(site_port, "plain.localhost").await;
            assert_eq!(
                status, 200,
                "fleet not reached through prod-shape edge: {body}"
            );
            assert!(body.ends_with("ok"), "unexpected fleet body: {body}");
        }
        for _ in 0..3 {
            let (status, body) = edge_get(site_port, "capped.localhost").await;
            assert_eq!(
                status, 200,
                "fleet not reached through prod-shape edge: {body}"
            );
            assert!(body.ends_with("ok"), "unexpected fleet body: {body}");
        }

        // The real pull, then the usage feed itself.
        super::pull_edge_counts(&h.state.pool, &h.state.config).await;
        async fn minute_total(pool: &sqlx::SqlitePool, app_id: &str) -> i64 {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT SUM(requests) FROM edge_minute WHERE app_id = ?",
            )
            .bind(app_id)
            .fetch_one(pool)
            .await
            .expect("sum minutes")
            .unwrap_or(0)
        }
        assert_eq!(
            minute_total(&h.state.pool, &capped.id).await,
            3,
            "control app rows must be exact; the harness is broken otherwise"
        );
        assert_eq!(
            minute_total(&h.state.pool, &plain.id).await,
            5,
            "uncapped app requests never reached edge_minute"
        );

        let principal = new_id();
        crate::authority::create_principal(&h.state.pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: vec![Scope::InstanceUsage],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        let res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri("/api/v1/usage?kind=requests&limit=100")
                    .header("authorization", format!("Bearer {bearer}"))
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router call");
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("usage body");
        let page: serde_json::Value = serde_json::from_slice(&bytes).expect("usage json");
        fn feed_total(page: &serde_json::Value, project: &str) -> i64 {
            page.get("records")
                .and_then(|v| v.as_array())
                .map(|records| {
                    records
                        .iter()
                        .filter(|r| r.get("project").and_then(|v| v.as_str()) == Some(project))
                        .filter_map(|r| r.get("value").and_then(|v| v.as_i64()))
                        .sum()
                })
                .unwrap_or(0)
        }
        assert_eq!(
            feed_total(&page, &capped.id),
            3,
            "control app missing from the usage feed"
        );
        assert_eq!(
            feed_total(&page, &plain.id),
            5,
            "uncapped app missing from the usage feed"
        );
        h.finish().await;
    }
}
