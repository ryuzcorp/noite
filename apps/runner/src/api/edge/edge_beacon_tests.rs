//! Router-level tests for the loopback beacon intake
//! (`POST /v1/edge/beacon`): every case drives the real router with an
//! explicit TCP-peer `ConnectInfo` and the boot-random edge secret header,
//! because both are required — a handler-level call without them would test
//! a different door.
//!
//! Identity comes only from the trusted edge-set headers; the body is
//! visitor-writable and never names its project.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::api::tests::Harness;
use crate::models::{App, EnvironmentKind};

const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";
const HOST: &str = "app.example.com";
const EDGE_SECRET: &str = "test-edge-internal-secret";

fn loopback() -> SocketAddr {
    "127.0.0.1:41000".parse().expect("loopback addr")
}

fn remote() -> SocketAddr {
    "203.0.113.99:41000".parse().expect("remote addr")
}

/// The headers the edge hand-back sets for a same-origin Chrome beacon
/// on `app` (production unless `env_id` names a preview).
fn valid_headers(app_id: &str, env_id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("host", HOST.to_string()),
        ("origin", format!("https://{HOST}/page")),
        ("user-agent", UA.to_string()),
        ("x-noite-beacon-project", app_id.to_string()),
        ("x-noite-client-ip", "203.0.113.9".to_string()),
        ("x-noite-edge-secret", EDGE_SECRET.to_string()),
    ];
    if let Some(env_id) = env_id {
        headers.push(("x-noite-beacon-env", env_id.to_string()));
    }
    headers
}

async fn beacon(
    h: &Harness,
    peer: Option<SocketAddr>,
    headers: &[(&str, String)],
    body: &str,
) -> (StatusCode, HeaderMap) {
    let mut builder = Request::builder().method("POST").uri("/v1/edge/beacon");
    for (name, value) in headers {
        builder = builder.header(*name, value.clone());
    }
    let mut request = builder.body(Body::from(body.to_string())).expect("request");
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = h
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("router call");
    let status = response.status();
    let headers = response.headers().clone();
    (status, headers)
}

fn error_body(message: &str) -> String {
    format!(
        "{{\"type\":\"error\",\"message\":\"{message}\",\"stack\":\"Error: {message}\\n    at boom (https://{HOST}/app.js:1:1)\",\"path\":\"/checkout\"}}"
    )
}

async fn browser_issues(h: &Harness, app: &App, env: &str) -> usize {
    crate::db::list_error_issues(
        &h.state.pool,
        &app.id,
        env,
        Some(crate::models::IssueStatus::Open),
        Some("browser"),
        200,
    )
    .await
    .expect("list issues")
    .len()
}

/// Only a loopback peer with the edge secret may set trusted identity:
/// remote peers, peer-less calls, and loopback calls without the secret are
/// refused before budgets or storage, even with perfect headers — and even
/// bearer-less, the route is not public.
#[tokio::test]
async fn beacon_refuses_non_loopback_peers() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-loop").await;
    let headers = valid_headers(&app.id, None);
    let (status, _) = beacon(&h, Some(remote()), &headers, &error_body("boom")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = beacon(&h, None, &headers, &error_body("boom")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let no_secret: Vec<(&str, String)> = headers
        .iter()
        .filter(|(name, _)| *name != "x-noite-edge-secret")
        .cloned()
        .collect();
    let (status, _) = beacon(&h, Some(loopback()), &no_secret, &error_body("boom")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let wrong_secret: Vec<(&str, String)> = headers
        .iter()
        .map(|(name, value)| {
            if *name == "x-noite-edge-secret" {
                (*name, "wrong-secret".to_string())
            } else {
                (*name, value.clone())
            }
        })
        .collect();
    let (status, _) = beacon(&h, Some(loopback()), &wrong_secret, &error_body("boom")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(browser_issues(&h, &app, "").await, 0, "nothing recorded");
    // Unknown project (or a missing project header) is a plain 404 for
    // the loopback caller.
    let (status, _) = beacon(
        &h,
        Some(loopback()),
        &valid_headers("no-such-project", None),
        &error_body("boom"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let no_project: Vec<(&str, String)> = valid_headers(&app.id, None)
        .into_iter()
        .filter(|(name, _)| *name != "x-noite-beacon-project")
        .collect();
    let (status, _) = beacon(&h, Some(loopback()), &no_project, &error_body("boom")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The peer gate runs before the body is buffered: an oversize body
    // from a remote peer answers 403 (untrusted hop), never 413 — the
    // runner does not spend its buffer on a peer it will refuse.
    let fat = "x".repeat(17 * 1024);
    let (status, _) = beacon(&h, Some(remote()), &valid_headers(&app.id, None), &fat).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    h.finish().await;
}

/// Same-host proof is required: no Origin/fetch-metadata, or a foreign
/// Origin, refuses 403; `Sec-Fetch-Site: same-origin` alone suffices.
#[tokio::test]
async fn beacon_requires_same_host_proof() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-origin").await;
    let bare: Vec<(&str, String)> = valid_headers(&app.id, None)
        .into_iter()
        .filter(|(name, _)| *name != "origin")
        .collect();
    let (status, _) = beacon(&h, Some(loopback()), &bare, &error_body("boom-a")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let foreign: Vec<(&str, String)> = valid_headers(&app.id, None)
        .into_iter()
        .map(|(name, value)| {
            if name == "origin" {
                (name, "https://evil.example.com/page".to_string())
            } else {
                (name, value)
            }
        })
        .collect();
    let (status, _) = beacon(&h, Some(loopback()), &foreign, &error_body("boom-b")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut fetch_only = bare.clone();
    fetch_only.push(("sec-fetch-site", "same-origin".to_string()));
    let (status, _) = beacon(&h, Some(loopback()), &fetch_only, &error_body("boom-c")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(browser_issues(&h, &app, "").await, 1);
    h.finish().await;
}

/// Opt-out (DB setting recheck) and bot UAs drop 204 without recording
/// — and without spending budget, so re-enabling works immediately.
#[tokio::test]
async fn beacon_drops_opted_out_and_bot_uas() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-drop").await;
    let headers = valid_headers(&app.id, None);
    crate::db::set_browser_telemetry(&h.state.pool, &app.id, false, "test")
        .await
        .expect("opt out");
    let (status, _) = beacon(&h, Some(loopback()), &headers, &error_body("opted out")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(browser_issues(&h, &app, "").await, 0);
    crate::db::set_browser_telemetry(&h.state.pool, &app.id, true, "test")
        .await
        .expect("re-enable");
    for ua in ["HeadlessChrome/131.0.0.0", "curl/8.0", ""] {
        let bot: Vec<(&str, String)> = headers
            .iter()
            .map(|(name, value)| {
                if *name == "user-agent" {
                    (*name, ua.to_string())
                } else {
                    (*name, value.clone())
                }
            })
            .collect();
        let (status, _) = beacon(&h, Some(loopback()), &bot, &error_body("bot boom")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "ua {ua:?}");
    }
    assert_eq!(browser_issues(&h, &app, "").await, 0, "bots record nothing");
    h.finish().await;
}

async fn seed_environment(h: &Harness, app: &App) -> crate::models::Environment {
    crate::db::create_environment(
        &h.state.pool,
        &h.state.config,
        crate::db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label: "feat",
            kind: EnvironmentKind::Branch,
            git_ref: "refs/heads/feat",
            created_by: "user-1",
            listen: 30010,
            internal: 30011,
        },
    )
    .await
    .expect("seed environment")
}

/// A gated preview needs a valid env-gate cookie (401 without); the
/// same beacon with the minted cookie records env-scoped, and a public
/// preview needs no cookie. An env header naming another app's
/// environment is a 404.
#[tokio::test]
async fn beacon_gated_preview_needs_the_env_cookie() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-env").await;
    let other = h.seed_app("beacon-env-other").await;
    let env = seed_environment(&h, &app).await;
    let headers = valid_headers(&app.id, Some(&env.id));
    let (status, _) = beacon(&h, Some(loopback()), &headers, &error_body("gated boom")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let forged: Vec<(&str, String)> = {
        let mut v = headers.clone();
        v.push((
            "cookie",
            "__noite_preview=forged.9999999999.dead".to_string(),
        ));
        v
    };
    let (status, _) = beacon(&h, Some(loopback()), &forged, &error_body("gated boom")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let minted = crate::edge::env_gate::mint_cookie(&h.state.config, &env.id);
    let admitted: Vec<(&str, String)> = {
        let mut v = headers.clone();
        v.push(("cookie", format!("__noite_preview={minted}")));
        v
    };
    let (status, _) = beacon(&h, Some(loopback()), &admitted, &error_body("gated boom")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(browser_issues(&h, &app, &env.id).await, 1, "env-scoped");
    assert_eq!(
        browser_issues(&h, &app, "").await,
        0,
        "production stays clean"
    );
    // Another app's environment id under this project: 404.
    let other_env = seed_environment(&h, &other).await;
    let (status, _) = beacon(
        &h,
        Some(loopback()),
        &valid_headers(&app.id, Some(&other_env.id)),
        &error_body("wrong scope"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Public preview: no cookie needed.
    crate::db::set_environment_public(&h.state.pool, &env.id, true)
        .await
        .expect("make public");
    let public_body = "{\"type\":\"error\",\"message\":\"public boom\",\"stack\":\"Error: public boom\\n    at publicFn (https://app.example.com/app.js:1:1)\",\"path\":\"/checkout\"}";
    let (status, _) = beacon(&h, Some(loopback()), &headers, public_body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(browser_issues(&h, &app, &env.id).await, 2);
    h.finish().await;
}

/// DB-backed budgets: a spent client window and a spent project window
/// both answer 429 with `Retry-After` (seeded at the limit, so the
/// next beacon trips).
#[tokio::test]
async fn beacon_budgets_answer_429_with_retry_after() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-budget").await;
    let window = chrono::Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string();
    let seed = |subject: String, count: i64| {
        let pool = h.state.pool.clone();
        let window = window.clone();
        async move {
            sqlx::query(
                "INSERT INTO metrics.beacon_budget (subject, window_start, count) VALUES (?, ?, ?)",
            )
            .bind(subject)
            .bind(window)
            .bind(count)
            .execute(&pool)
            .await
            .expect("seed budget");
        }
    };
    seed(
        crate::db::client_subject(&h.state.config, &app.id, Some("203.0.113.9")),
        600,
    )
    .await;
    let (status, headers) = beacon(
        &h,
        Some(loopback()),
        &valid_headers(&app.id, None),
        &error_body("one too many"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        headers.get("retry-after").is_some(),
        "429 carries Retry-After"
    );
    // Project budget on a fresh app: the per-client budget is untouched
    // yet the project window refuses.
    let app2 = h.seed_app("beacon-budget-app").await;
    seed(crate::db::project_subject(&app2.id), 10_000).await;
    let (status, headers) = beacon(
        &h,
        Some(loopback()),
        &valid_headers(&app2.id, None),
        &error_body("project flood"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.get("retry-after").is_some());
    h.finish().await;
}

/// Body discipline after budgets: >16 KiB is 413, bad JSON is 400,
/// unknown types drop 204 — and none of them record.
#[tokio::test]
async fn beacon_body_caps_and_parse_failures() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-body").await;
    let headers = valid_headers(&app.id, None);
    let fat = format!(
        "{{\"type\":\"error\",\"message\":\"{}\"}}",
        "x".repeat(17 * 1024)
    );
    let (status, _) = beacon(&h, Some(loopback()), &headers, &fat).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = beacon(&h, Some(loopback()), &headers, "not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = beacon(
        &h,
        Some(loopback()),
        &headers,
        "{\"type\":\"mystery\",\"path\":\"/x\"}",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(browser_issues(&h, &app, "").await, 0);
    h.finish().await;
}

/// Errors are scrubbed before storage: a query token in the message
/// (and stack) never reaches the stored occurrence.
#[tokio::test]
async fn beacon_error_is_scrubbed_before_storage() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-scrub").await;
    let body = format!(
        "{{\"type\":\"error\",\"message\":\"failed https://{HOST}/callback?code=secret123 now\",\"stack\":\"Error: failed\\n    at fn (https://{HOST}/app.js?token=secret123:1:1)\",\"path\":\"/callback?code=secret123\"}}"
    );
    let (status, _) = beacon(&h, Some(loopback()), &valid_headers(&app.id, None), &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let issues = crate::db::list_error_issues(
        &h.state.pool,
        &app.id,
        "",
        Some(crate::models::IssueStatus::Open),
        Some("browser"),
        200,
    )
    .await
    .expect("issues");
    assert_eq!(issues.len(), 1);
    assert!(
        !issues[0].message.contains("secret123"),
        "{}",
        issues[0].message
    );
    let events = crate::db::list_error_events(&h.state.pool, &app.id, "", &issues[0].fingerprint)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert!(!events[0].message.contains("secret123"));
    assert!(
        !events[0].frames.contains("secret123"),
        "{}",
        events[0].frames
    );
    assert_eq!(events[0].path, "/callback");
    h.finish().await;
}

/// SPA pageviews land as `spa_path` + browser/os/referrer dims only:
/// the query (utm included) is stripped, and no utm/country/device/
/// visitor dimension is ever written.
#[tokio::test]
async fn beacon_pageview_records_spa_dims_only() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-page").await;
    let body = "{\"type\":\"pageview\",\"path\":\"/pricing?utm_source=spring\",\"referrer\":\"https://www.google.com/search?q=secret\"}";
    let (status, _) = beacon(&h, Some(loopback()), &valid_headers(&app.id, None), body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let dims: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, value, requests FROM metrics.app_hour_dim WHERE app_id = ? ORDER BY kind, value",
    )
    .bind(&app.id)
    .fetch_all(&h.state.pool)
    .await
    .expect("dims");
    let kinds: Vec<&str> = dims.iter().map(|(k, _, _)| k.as_str()).collect();
    assert_eq!(kinds, vec!["browser", "os", "referrer", "spa_path"]);
    assert!(
        dims.iter()
            .any(|(k, v, _)| k == "spa_path" && v == "/pricing"),
        "{dims:?}"
    );
    assert!(
        dims.iter()
            .any(|(k, v, _)| k == "referrer" && v == "Google"),
        "{dims:?}"
    );
    assert!(
        dims.iter().any(|(k, v, _)| k == "browser" && v == "Chrome"),
        "{dims:?}"
    );
    assert!(dims.iter().all(|(_, _, n)| *n == 1), "{dims:?}");
    h.finish().await;
}

/// Beacon nav visit rows require the path to be a document view that day,
/// forward Sec-CH-UA classification, and drop never-served paths.
#[tokio::test]
async fn beacon_pageview_nav_is_visit_gated_and_keeps_sec_ch_ua() {
    let h = Harness::new().await;
    let app = h.seed_app("beacon-visit").await;
    let now_us = chrono::Utc::now().timestamp_micros();
    let secs = now_us / 1_000_000;
    let bucket = crate::db::traffic_visit::hour_stamp(secs.div_euclid(3600) * 3600);
    let day = crate::db::traffic::day_of_us(now_us);
    let doc = crate::db::traffic_visit::VisitView {
        host: HOST.to_string(),
        path: "/pricing".to_string(),
        kind: "document",
        bot_label: "",
        bot_group: "",
        referrer: "google.com".to_string(),
        country: "US".to_string(),
        device: "desktop",
        browser: "Chrome",
        user_agent: UA.to_string(),
    };
    let mut conn = h.state.pool.acquire().await.expect("conn");
    crate::db::traffic_visit::record_visit(&mut conn, &app.id, "", &bucket, day, &doc)
        .await
        .expect("document view");
    drop(conn);

    let mut headers = valid_headers(&app.id, None);
    headers.push(("sec-ch-ua-mobile", "?1".to_string()));
    headers.push(("sec-ch-ua", "\"Brave\";v=\"131\"".to_string()));
    let body = "{\"type\":\"pageview\",\"path\":\"/pricing\",\"referrer\":\"https://www.google.com/search?q=secret\"}";
    let (status, _) = beacon(&h, Some(loopback()), &headers, body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // A forged path never served as a document view writes no visit row.
    let forged =
        "{\"type\":\"pageview\",\"path\":\"/forged\",\"referrer\":\"https://evil.example/\"}";
    let (status, _) = beacon(&h, Some(loopback()), &headers, forged).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT path, device, browser, country, referrer \
         FROM metrics.traffic_visit_hour WHERE app_id = ? AND kind = 'nav'",
    )
    .bind(&app.id)
    .fetch_all(&h.state.pool)
    .await
    .expect("nav visit rows");
    assert_eq!(
        rows,
        vec![(
            "/pricing".to_string(),
            "mobile".to_string(),
            "Brave".to_string(),
            String::new(),
            "google.com".to_string(),
        )],
        "only the served document path is counted, with Sec-CH-UA classification"
    );
    h.finish().await;
}
