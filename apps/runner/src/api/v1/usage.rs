//! `GET /api/v1/usage`: the service-plane metering feed (stack spec §4.7).
//!
//! Cursor-paged, at-least-once records `{project, kind, window, value}` for
//! per-project metering. Outer bills and alerts from it. Callers need
//! `instance:usage` (or `instance:admin`); the read itself is audited
//! (`usage.read`).
//!
//! Kinds and windows:
//!
//! - `requests`: exact per-minute counts from `edge_minute` (the edge's
//!   exact counters, persisted by the runner). Window is the UTC minute.
//!   Every admitted app request is stamped, whether or not the project sets
//!   a monthly cap or a per-app rate limit: metering is not gated on
//!   enforcement config.
//! - `build_ms`: one record per terminal deploy **and** per terminal
//!   non-serving build check (`POST .../builds`), the wall time from row
//!   creation to close. Window is the completion minute. Every terminal
//!   status counts (success, failed, cancelled, stalled, stale): machine
//!   time is consumed whatever the outcome.
//! - `cpu_ms`: milliseconds of fleet CPU per project-hour, summed over the
//!   project's environments from the hourly rollups.
//! - `memory_bytes`: peak fleet memory per project-hour (the max of the
//!   hourly peaks across environments).
//! - `log_bytes`: ingested log bytes per project-hour, summed over the
//!   project's environments and both sources — the OTel `app_log` lines
//!   and the fleet stdout/stderr journal — from the durable hourly
//!   aggregates (`metrics.app_log_bytes_hour`), never re-derived from the
//!   raw rings, so ring retention (24 h / 2,000 lines, project log
//!   retention) cannot un-count a metered line. Counts are UTF-8 bytes of
//!   the stored bodies. The aggregates prune with the other hourly
//!   counters (`telemetry_retention_days`, per-project retention aside).
//! - `d1_bytes`: the authoritative D1 byte gauge for a project, read from the
//!   durable row the bounded background sampler writes (`crate::telemetry::d1_usage`),
//!   never measured on this request. Window and `sampledAt` name the last
//!   complete sample (not necessarily the current hour); a stored sample
//!   whose serving-config revision no longer matches the app, or that could
//!   not be measured completely, is absent — unknown, never zero. Zero is
//!   explicit only when every configured database is proven never
//!   materialized. `durable_bytes` is a different, coarser gauge (all
//!   non-R2 fleet-prefix bytes incl. engine state) and is never the D1 meter.
//! - `durable_bytes` / `r2_bytes`: storage gauges for the current hour, read from
//!   the durable row the bounded background sampler writes
//!   (`crate::telemetry::storage_usage`), never measured on this request:
//!   `r2/` prefix bytes are R2 objects, all other bytes under the fleet
//!   prefix are D1 durability plus co-located engine state (there is no
//!   separate DO kind). Window names the hour the walk started (a walk that
//!   crosses the hour boundary still belongs to its start hour, so it may
//!   serve briefly or arrive already stale) and `sampledAt` names its exact
//!   sample time. A project whose prefix cannot be walked exactly (bucket
//!   unreachable, a walk cut off by its deadline) or whose sample hour has
//!   rolled over is omitted for that project — unknown, never zero, and the
//!   page never fails because the bucket is slow. Zero is explicit only for
//!   a complete walk over an empty prefix. Egress is not tracked anywhere, so
//!   there is no egress kind. `durable_bytes` counts every byte under the
//!   fleet prefix that is not an R2 object: the D1 SQLite files and journals
//!   plus the co-located Cello engine state (DO snapshots, lease and fence
//!   artefacts) that shares the prefix. Backups under `backups/` are outside
//!   the fleet prefix and never counted. There is no separate DO kind and no
//!   per-database split.
//! - `void_cas_bytes` / `void_cas_blobs`: the project's current Void upload
//!   CAS inventory (worker modules, original-source archives and assets),
//!   as counted by the CAS GC's paginated listing pass (last completed
//!   page cycle; absent until the first sweep). `void_cas_gc_bytes` /
//!   `void_cas_gc_blobs` are per-project-hour counters of orphaned CAS
//!   blobs the GC deleted in that hour.
//!
//! Wire identity and cursor semantics (`feedVersion: 3`): every record carries
//! a stable `recordId` (never an index; build records name their persisted
//! receipt) so a minute window holding several builds does not collapse them.
//! Every non-empty page carries `resumeCursor`, the cursor of the last
//! emitted record — including the final page — while `nextCursor` keeps its
//! has-more-only meaning. Consumers commit `resumeCursor` as their checkpoint.
//! Version 3 is additive on v2: the same IDs, resume cursor and `d1_bytes`
//! samples, plus the optional measured `builderMs` below.
//!
//! Build `value` is admission-to-terminal wall clock, not measured builder
//! time. `source` names the persisted receipt (`deploy` or `build`) and
//! `gapMs`, when the receipt records a start, is the pre-build queue time
//! included in the value. `builderMs`, when the receipt persisted schema
//! 303's `build_stage_ms`, is the measured tenant builder-stage time (CI
//! workflow, package install and build command) only — never estimated from
//! `value` or `gapMs`. A measured sub-millisecond stage is a real `0`; an
//! absent measurement is omitted (unknown), including pre-build rejects,
//! crashed runs and rows written before the measurement existed.
//!
//! At-least-once: counter kinds are stable per `(project, kind, window)`,
//! but the storage gauges re-emit while their hour is current — a consumer
//! that polls across an hour boundary sees the gauge twice. Dedupe on
//! `(project, kind, window, recordId)`; for pre-v2 feeds, `(project, kind,
//! window)`.

use axum::{
    extract::{Query, State},
    routing::get,
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::service::usage::{read_usage, UsagePage, UsageQuery, UsageRecord};
use crate::AppState;

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new().v1_route("/usage", get(usage_handler))
}

/// OpenAPI surface of this module: the REST path plus the schemas it serves.
#[derive(utoipa::OpenApi)]
#[openapi(paths(usage_handler), components(schemas(UsageRecord, UsagePage)))]
pub(super) struct UsageApi;

#[utoipa::path(
    get,
    path = "/api/v1/usage",
    params(UsageQuery),
    responses((status = 200, description = "Cursor-paged metering records", body = UsagePage)),
    security(("grant" = []))
)]
async fn usage_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsagePage>, ApiError> {
    read_usage(&state, &access, query).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{Resource, Scope};
    use crate::models::{new_id, now_iso};
    use crate::service::usage::{
        attempt_id, cell_id, current_hour, minute_of, page_cursor, split_cursor, UsageRecord,
    };
    use crate::telemetry::storage_usage::split_bucket_uri;
    use tower::ServiceExt;

    /// `minutes` before now, truncated to the minute. Fixtures seeded from it
    /// stay inside the default 24 h `since` no matter when the suite runs.
    fn minutes_ago(minutes: i64) -> chrono::DateTime<chrono::Utc> {
        let then = chrono::Utc::now() - chrono::Duration::minutes(minutes);
        chrono::DateTime::from_timestamp(then.timestamp() - then.timestamp().rem_euclid(60), 0)
            .expect("a valid UTC instant")
    }

    /// A real instance grant minted in runner SQLite, authenticated back to
    /// an [`Access`] for the service calls (plus its bearer for HTTP).
    async fn instance_grant(pool: &sqlx::SqlitePool, scopes: &[Scope]) -> (Access, String) {
        let principal = new_id();
        crate::authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        let access = crate::authority::authenticate(pool, &bearer)
            .await
            .expect("db")
            .expect("grant authenticates");
        (access, bearer)
    }

    async fn http(
        h: &Harness,
        path: &str,
        bearer: Option<&str>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder().method("GET").uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::empty()).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    #[test]
    fn cursor_round_trips() {
        let record = UsageRecord {
            record_id: cell_id("requests", "abc", "2026-12-09T07:42:00Z"),
            project: "abc".to_string(),
            kind: "requests".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 3,
            pos: String::new(),
            sampled_at: None,
            source: None,
            gap_ms: None,
            builder_ms: None,
        };
        let cursor = page_cursor(&record);
        assert_eq!(cursor, "2026-12-09T07:42:00Z|abc|requests");
        let parsed = split_cursor(&cursor).expect("round trip");
        assert_eq!(
            (parsed.window, parsed.project, parsed.kind, parsed.pos),
            (record.window, record.project, record.kind, String::new())
        );
        // A `build_ms` cursor carries the intra-window position.
        let build = UsageRecord {
            record_id: attempt_id("deploy", "def"),
            project: "abc".to_string(),
            kind: "build_ms".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 9,
            pos: "2026-12-09T07:42:11Z|def".to_string(),
            sampled_at: None,
            source: Some("deploy".to_string()),
            gap_ms: None,
            builder_ms: None,
        };
        let cursor = page_cursor(&build);
        assert_eq!(
            cursor,
            "2026-12-09T07:42:00Z|abc|build_ms|2026-12-09T07:42:11Z|def"
        );
        let parsed = split_cursor(&cursor).expect("positional round trip");
        assert_eq!(parsed.pos, "2026-12-09T07:42:11Z|def");
        // Old bare-triple cursors still parse (in-flight pagers survive).
        assert!(split_cursor("2026-12-09T07:42:00Z|abc|build_ms").is_ok());
        assert!(split_cursor("no-separators").is_err());
        assert!(split_cursor("w|p|bogus").is_err());
        assert!(split_cursor("w|p|requests|only-four").is_err());
        assert!(split_cursor("w|p|requests|||").is_err());
        // A position on any other kind is a 400, never a silently accepted
        // extra: only `build_ms` pages mint positions.
        assert!(split_cursor("w|p|requests|2026-12-09T07:42:11Z|def").is_err());
        assert!(split_cursor("w|p|cpu_ms|2026-12-09T07:42:11Z|def").is_err());
        assert!(split_cursor("w|p|build_ms|2026-12-09T07:42:11Z|def").is_ok());
        assert_eq!(
            minute_of("2026-12-09T07:42:11.123Z"),
            "2026-12-09T07:42:00Z"
        );
    }

    #[test]
    fn bucket_uri_splits() {
        assert_eq!(
            split_bucket_uri("s3://noite/fleets/shop"),
            Some(("noite".to_string(), "fleets/shop/".to_string()))
        );
        assert!(split_bucket_uri("fleets/shop").is_none());
        assert!(split_bucket_uri("s3://noite").is_none());
    }

    /// The usage feed needs `instance:usage`: no bearer is 401, a
    /// project-scoped data grant is 403, and the service grant from the
    /// closed set reads (possibly empty) pages.
    #[tokio::test]
    async fn usage_plane_auth() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-auth").await;

        let (status, _) = http(&h, "/api/v1/usage", None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);

        let principal = new_id();
        crate::authority::create_principal(&h.state.pool, &principal, "operator", "test")
            .await
            .expect("principal");
        let (_, bearer) = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: vec![Scope::ProjectDataRead],
                resource: Resource::Project {
                    project_id: app.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let (status, _) = http(&h, "/api/v1/usage", Some(&bearer)).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Unknown kinds are 400, never silently empty.
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let (status, _) = http(&h, "/api/v1/usage?kind=bogus", Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    /// Requests recorded in `edge_minute` surface verbatim; cursors advance
    /// past them and unknown projects read as empty pages.
    #[tokio::test]
    async fn usage_requests_round_trip() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-req").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:00Z").to_string();
        let first = minutes_ago(10);
        let first_window = fmt(first);
        let window = fmt(first + chrono::Duration::minutes(1));
        for (window, requests) in [(first_window.clone(), 11_i64), (window.clone(), 17_i64)] {
            sqlx::query("INSERT INTO edge_minute (app_id, minute_ts, requests) VALUES (?, ?, ?)")
                .bind(&app.id)
                .bind(window)
                .bind(requests)
                .execute(&h.state.pool)
                .await
                .expect("seed minute");
        }
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=requests&limit=1", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].get("window").and_then(|v| v.as_str()),
            Some(first_window.as_str())
        );
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(11));
        assert_eq!(
            records[0].get("project").and_then(|v| v.as_str()),
            Some(app.id.as_str())
        );
        let cursor = page
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .expect("cursor");
        let (status, next) = http(
            &h,
            &format!(
                "/api/v1/usage?project={}&kind=requests&cursor={cursor}",
                app.id
            ),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let second = next
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].get("window").and_then(|v| v.as_str()),
            Some(window.as_str())
        );
        assert_eq!(second[0].get("value").and_then(|v| v.as_i64()), Some(17));
        assert!(
            next.get("nextCursor").is_none(),
            "last page carries no cursor"
        );
        // Unknown projects read as empty pages, never errors.
        let (status, empty) = http(
            &h,
            "/api/v1/usage?project=nope&kind=requests",
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            empty
                .get("records")
                .and_then(|v| v.as_array())
                .map(|v| v.len()),
            Some(0)
        );
        h.finish().await;
    }

    /// Terminal deploys surface as `build_ms` windowed by completion minute;
    /// in-flight rows never do.
    #[tokio::test]
    async fn usage_builds_from_terminal_deploys() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("abc")
        .bind("success")
        .bind("2026-12-09T07:40:00.000Z")
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("seed deploy");
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("def")
        .bind("building")
        .bind("2026-12-09T07:40:00.000Z")
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("seed in-flight deploy");
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=build_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "only the terminal row reports");
        assert_eq!(
            records[0].get("kind").and_then(|v| v.as_str()),
            Some("build_ms")
        );
        assert!(
            records[0]
                .get("value")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                > 0
        );
        h.finish().await;
    }

    /// Terminal non-serving build checks meter exactly like deploys: one
    /// `build_ms` record each, and a mixed minute pages across both tables
    /// without dropping or duplicating a row.
    #[tokio::test]
    async fn usage_build_ms_merges_deploys_and_build_checks() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-check").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let base = minutes_ago(30);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("abc")
        .bind("success")
        .bind(at(0))
        .bind(at(11))
        .execute(&h.state.pool)
        .await
        .expect("seed deploy");
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, finished_at) \
             VALUES (?, ?, 'refs/drafts/d1', 'def', '', 'success', '', 0, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind(at(1))
        .bind(at(31))
        .bind(at(31))
        .execute(&h.state.pool)
        .await
        .expect("seed build check");
        let mut cursor: Option<String> = None;
        let mut windows = Vec::new();
        for _ in 0..3 {
            let uri = match &cursor {
                Some(cursor) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=1&cursor={cursor}",
                    app.id
                ),
                None => format!("/api/v1/usage?project={}&kind=build_ms&limit=1", app.id),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            for record in page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records")
            {
                windows.push(record.get("value").and_then(|v| v.as_i64()).expect("value"));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        windows.sort_unstable();
        assert_eq!(windows, vec![11_000, 30_000]);
        h.finish().await;
    }

    /// Five terminal deploys in one minute walk exactly once with `limit=2`:
    /// the old page-2 SQL re-read the first rows (no floor in SQL) and the
    /// minute-level cursor dropped same-window ties, so records vanished.
    #[tokio::test]
    async fn usage_builds_cursor_walk_exact() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-walk").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut expected = Vec::new();
        let base = chrono::Utc::now();
        for i in 0..5 {
            // Distinct completion seconds about a minute ago: distinct wall
            // ms, all inside the default 24 h `since`.
            let updated = base - chrono::Duration::seconds(60 + i);
            let created = updated - chrono::Duration::seconds(120 + i);
            let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let created_s = fmt(created);
            let updated_s = fmt(updated);
            let ms = (updated - created).num_milliseconds();
            expected.push(ms);
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id())
            .bind(&app.id)
            .bind(format!("walk{i}"))
            .bind("success")
            .bind(&created_s)
            .bind(&updated_s)
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
        }
        expected.sort_unstable();
        let mut seen: Vec<i64> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                None => format!("/api/v1/usage?project={}&kind=build_ms&limit=2", app.id),
                Some(c) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&cursor={c}",
                    app.id
                ),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            let records = page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records");
            for record in records {
                seen.push(record.get("value").and_then(|v| v.as_i64()).expect("ms"));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        seen.sort_unstable();
        assert_eq!(seen, expected, "all five builds exactly once");
        assert!(cursor.is_none(), "the walk terminates");
        h.finish().await;
    }

    /// Hourly rollups and log bytes surface under their kinds with hour windows.
    #[tokio::test]
    async fn usage_hourly_and_logs() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-hour").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let hour = "2026-01-05T07:00:00Z";
        sqlx::query(
            "INSERT INTO metrics.app_hour (app_id, environment_id, bucket_hour, requests, cpu_ms, mem_max_bytes) VALUES (?, '', ?, 5, 120, 8192)",
        )
        .bind(&app.id)
        .bind(hour)
        .execute(&h.state.pool)
        .await
        .expect("seed hour");
        let now = chrono::Utc::now().timestamp_micros();
        let hour_start = now - now.rem_euclid(3_600_000_000);
        // Seed through the ingest writer: raw ring inserts bypass the
        // durable aggregates the feed now reads.
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "",
            hour_start,
            hour_start + 3_600_000_000,
            &[(now, "hello".to_string())],
        )
        .await
        .expect("seed log");
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=cpu_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        // The seeded 2026 hour predates the default 24 h `since`; an
        // explicit `since` reaches it.
        assert_eq!(records.len(), 0);
        let (status, page) = http(
            &h,
            &format!(
                "/api/v1/usage?project={}&kind=cpu_ms&since=2026-01-01T00:00:00Z",
                app.id
            ),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(120));
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=log_bytes", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "this hour's log bytes report");
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(5));
        h.finish().await;
    }

    /// `log_bytes` counts UTF-8 bytes from BOTH sources (OTel ring and the
    /// fleet journal, prod and env scopes) into one project-hour, and the
    /// total survives the raw rings being pruned past retention.
    #[tokio::test]
    async fn usage_log_bytes_both_sources_utf8_and_prune_survival() {
        use crate::db::log_journal::{insert_lines, LogStream, NewLogLine};
        let h = Harness::new().await;
        let app = h.seed_app("usage-logsrc").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = chrono::Utc::now().timestamp_micros();
        let hour_us = 3_600_000_000_i64;
        let h0 = now - now.rem_euclid(hour_us) - 2 * hour_us;
        let bucket = chrono::DateTime::from_timestamp_micros(h0)
            .expect("valid")
            .format("%Y-%m-%dT%H:00:00Z")
            .to_string();
        let otel_prod = "héllo→";
        let otel_env = "env-line";
        let journal_prod = "boot ✓";
        let journal_env = "panic→×";
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "",
            h0,
            h0 + hour_us,
            &[(h0 + 1_000, otel_prod.to_string())],
        )
        .await
        .expect("seed otel prod");
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "env-1",
            h0,
            h0 + hour_us,
            &[(h0 + 1_500, otel_env.to_string())],
        )
        .await
        .expect("seed otel env");
        insert_lines(
            &h.state.pool,
            &app.id,
            "",
            &[NewLogLine {
                ts_us: h0 + 2_000,
                stream: LogStream::Stdout,
                body: journal_prod.to_string(),
            }],
        )
        .await
        .expect("seed journal prod");
        insert_lines(
            &h.state.pool,
            &app.id,
            "env-1",
            &[NewLogLine {
                ts_us: h0 + 3_000,
                stream: LogStream::Stderr,
                body: journal_env.to_string(),
            }],
        )
        .await
        .expect("seed journal env");
        let expected =
            (otel_prod.len() + otel_env.len() + journal_prod.len() + journal_env.len()) as i64;
        let uri = format!(
            "/api/v1/usage?project={}&kind=log_bytes&since={bucket}",
            app.id
        );
        let (status, page) = http(&h, &uri, Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "one project-hour across sources and envs");
        assert_eq!(
            records[0].get("window").and_then(|v| v.as_str()),
            Some(bucket.as_str())
        );
        assert_eq!(
            records[0].get("value").and_then(|v| v.as_i64()),
            Some(expected),
            "UTF-8 bytes, not characters"
        );
        // Retention prunes both raw rings (the journal writer-side bound
        // and the OTel tick prune); the durable totals must not move.
        for env in ["", "env-1"] {
            crate::db::prune_app_logs(&h.state.pool, &app.id, env, now, 2_000)
                .await
                .expect("prune otel ring");
            crate::db::log_journal::prune_scope(&h.state.pool, &app.id, env, now, 0)
                .await
                .expect("prune journal");
        }
        let (status, page) = http(&h, &uri, Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "the hour still reports after ring prune");
        assert_eq!(
            records[0].get("value").and_then(|v| v.as_i64()),
            Some(expected)
        );
        h.finish().await;
    }

    /// Paging `log_bytes` walks oldest first across projects and hours with
    /// every group exactly once — the old newest-first row cap dropped the
    /// oldest windows entirely once the newest hour held enough lines.
    #[tokio::test]
    async fn usage_log_bytes_walk_oldest_first_exact() {
        use crate::db::log_journal::{insert_lines, LogStream, NewLogLine};
        let h = Harness::new().await;
        let app_a = h.seed_app("usage-log-a").await;
        let app_b = h.seed_app("usage-log-b").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = chrono::Utc::now().timestamp_micros();
        let hour_us = 3_600_000_000_i64;
        let h0 = now - now.rem_euclid(hour_us) - 3 * hour_us;
        let bucket = |off: i64| {
            chrono::DateTime::from_timestamp_micros(h0 + off * hour_us)
                .expect("valid")
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string()
        };
        let mut expected: Vec<(String, String, i64)> = Vec::new();
        for (app, tag) in [(&app_a, 0_i64), (&app_b, 100)] {
            for idx in 0..3_i64 {
                let body = "x".repeat((10 * (idx + 1) + tag) as usize);
                let mut value = body.len() as i64;
                let mut lines = vec![NewLogLine {
                    ts_us: h0 + idx * hour_us + 1_234,
                    stream: LogStream::Stdout,
                    body,
                }];
                if app.id == app_a.id && idx == 2 {
                    // Enough newest-hour lines to blow the old row cap.
                    for i in 0..250_i64 {
                        lines.push(NewLogLine {
                            ts_us: h0 + idx * hour_us + 2_000 + i,
                            stream: LogStream::Stderr,
                            body: "y".to_string(),
                        });
                        value += 1;
                    }
                }
                insert_lines(&h.state.pool, &app.id, "", &lines)
                    .await
                    .expect("seed journal");
                expected.push((bucket(idx), app.id.clone(), value));
            }
        }
        expected.sort();
        let since = bucket(0);
        let mut seen: Vec<(String, String, i64)> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let uri = match &cursor {
                None => format!("/api/v1/usage?kind=log_bytes&limit=2&since={since}"),
                Some(c) => format!("/api/v1/usage?kind=log_bytes&limit=2&since={since}&cursor={c}"),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            for record in page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records")
            {
                seen.push((
                    record
                        .get("window")
                        .and_then(|v| v.as_str())
                        .expect("window")
                        .to_string(),
                    record
                        .get("project")
                        .and_then(|v| v.as_str())
                        .expect("project")
                        .to_string(),
                    record.get("value").and_then(|v| v.as_i64()).expect("value"),
                ));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(
            seen, expected,
            "every project-hour exactly once, oldest first"
        );
        assert!(cursor.is_none(), "the walk terminates");
        h.finish().await;
    }
    /// The schema-303 builder measurement rides the existing `build_ms`
    /// attempt record: a stored positive (including a failed attempt) and a
    /// stored zero both surface as `builderMs`, an unmeasured receipt omits
    /// the field, and an in-flight attempt never reports. Deploy and
    /// build-check rows share one completion minute, so walking `limit=2`
    /// also proves the stable IDs and the resume cursor across both tables.
    #[tokio::test]
    async fn build_attempts_report_measured_builder_ms() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-builder-field").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let base = minutes_ago(25);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        let since = (base - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:00Z")
            .to_string();
        let mut ids = Vec::new();
        for (sha, status, created, updated, stage) in [
            ("zero", "success", 0, 10, Some(0_i64)),
            ("positive", "failed", 2, 20, Some(1_234_i64)),
            ("unknown", "success", 3, 30, None),
        ] {
            let id = new_id();
            ids.push(id.clone());
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at, build_stage_ms) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&app.id)
            .bind(sha)
            .bind(status)
            .bind(at(created))
            .bind(at(updated))
            .bind(stage)
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
        }
        // A non-terminal row is not an attempt; it never reports, measured or
        // not.
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at, build_stage_ms) \
             VALUES (?, ?, 'running', 'building', ?, ?, 999)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind(at(4))
        .bind(at(40))
        .execute(&h.state.pool)
        .await
        .expect("seed in-flight deploy");
        let check = new_id();
        ids.push(check.clone());
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, finished_at, build_stage_ms) \
             VALUES (?, ?, 'refs/drafts/d1', 'check', '', 'success', '', 0, ?, ?, ?, ?, 777)",
        )
        .bind(&check)
        .bind(&app.id)
        .bind(at(5))
        .bind(at(50))
        .bind(at(6))
        .bind(at(50))
        .execute(&h.state.pool)
        .await
        .expect("seed build check");
        // Each page records the cursor that produced it, so a re-fetch can
        // prove the same rows resume under the same IDs.
        let mut pages: Vec<(Option<String>, Vec<serde_json::Value>)> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                Some(c) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}&cursor={c}",
                    app.id
                ),
                None => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}",
                    app.id
                ),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(page["feedVersion"], 3);
            let records: Vec<serde_json::Value> =
                page["records"].as_array().expect("records").to_vec();
            if records.is_empty() {
                break;
            }
            let terminal = page.get("nextCursor").is_none();
            pages.push((cursor.clone(), records));
            cursor = page["nextCursor"].as_str().map(str::to_string);
            if terminal {
                break;
            }
        }
        assert_eq!(pages.len(), 2, "four attempts, two per page");
        let mut record_by_id = std::collections::HashMap::new();
        for (_, records) in &pages {
            for record in records {
                let rid = record["recordId"].as_str().expect("recordId").to_string();
                assert!(
                    record_by_id.insert(rid.clone(), record.clone()).is_none(),
                    "duplicate {rid}"
                );
            }
        }
        assert_eq!(record_by_id.len(), 4, "in-flight attempt stays hidden");
        let zero = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[0]))
            .expect("zero-stage attempt");
        assert_eq!(zero["builderMs"], 0, "a measured zero is real");
        assert_eq!(zero["value"], 10_000, "value stays wall clock");
        let failed = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[1]))
            .expect("failed attempt is still metered");
        assert_eq!(failed["builderMs"], 1_234);
        assert_eq!(failed["value"], 18_000);
        assert_eq!(failed["source"], "deploy");
        let unknown = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[2]))
            .expect("unmeasured attempt");
        assert!(
            unknown.get("builderMs").is_none(),
            "NULL is unknown, omitted, never estimated"
        );
        let check = record_by_id
            .get(&format!("build_ms:build:{}", ids[3]))
            .expect("measured build check");
        assert_eq!(check["builderMs"], 777);
        assert_eq!(check["gapMs"], 1_000);
        assert_eq!(check["source"], "build");
        assert!(
            record_by_id.values().all(|r| r["value"] != 999),
            "a non-terminal row's stored stage never leaks"
        );
        // The old page cursor still resumes: fetching page 2 again with the
        // exact `nextCursor` page 1 returned yields the same rows and IDs.
        let page2_cursor = pages[1].0.as_deref();
        let (status, again) = http(
            &h,
            &format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}&cursor={}",
                app.id,
                page2_cursor.expect("page 2 was reached through nextCursor")
            ),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let again_ids: Vec<String> = again["records"]
            .as_array()
            .expect("records")
            .iter()
            .map(|r| r["recordId"].as_str().expect("recordId").to_string())
            .collect();
        assert_eq!(
            again_ids,
            vec![
                format!("build_ms:deploy:{}", ids[2]),
                format!("build_ms:build:{}", ids[3])
            ],
            "resume keeps the stable attempt IDs"
        );
        h.finish().await;
    }

    // --- authoritative d1_bytes meter (background sampler) -----------------

    fn fake_cello(tag: &str) -> (crate::testutil::TempDir, String) {
        let dir = crate::testutil::TempDir::new(&format!("noite-d1-size-{tag}"));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-d1-size.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).expect("symlink fake");
        let bin = dir.path().join("cello").to_string_lossy().into_owned();
        (dir, bin)
    }

    async fn harness_with_fake(tag: &str) -> (Harness, crate::testutil::TempDir) {
        let (dir, bin) = fake_cello(tag);
        let h = Harness::with_config(|cfg| {
            cfg.cello_bin = bin;
            // The sampler only ever uses store credentials; a root single
            // install issues them without an IAM round trip.
            cfg.credentials = crate::credentials::Credentials::Root {
                reason: "test".into(),
            };
        })
        .await;
        (h, dir)
    }

    async fn serving_app(h: &Harness, slug: &str, databases: &[&str]) -> crate::models::App {
        let app = h.seed_app(slug).await;
        let list: Vec<serde_json::Value> = databases
            .iter()
            .map(|name| serde_json::json!({"binding": "DB", "database_name": name}))
            .collect();
        let config = serde_json::json!({"name": slug, "d1_databases": list}).to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(&config))
            .await
            .expect("config");
        sqlx::query("UPDATE app SET status = 'running', desired_state = 'running' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("running");
        activate_serving(h, &app.id, 1).await;
        crate::db::get_app(&h.state.pool, &app.id)
            .await
            .expect("db")
            .expect("app")
    }

    /// Commit a production serving activation (generation + deployment) for
    /// an app. The config bytes are untouched, so a second activation is the
    /// identical-config deploy/rollback the feed must treat as unknown.
    async fn activate_serving(h: &Harness, app_id: &str, generation: i64) -> String {
        let now = now_iso();
        let deployment = new_id();
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, current_generation, serving_sha, \
              serving_deployment_id, created_at, updated_at) \
             VALUES (?, ?, 'production', 'production', ?, ?, ?, ?, ?) \
             ON CONFLICT(app_id, source_ref) DO UPDATE SET \
             current_generation = excluded.current_generation, \
             serving_sha = excluded.serving_sha, \
             serving_deployment_id = excluded.serving_deployment_id, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id())
        .bind(app_id)
        .bind(generation)
        .bind(format!("sha-{generation}"))
        .bind(&deployment)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("target");
        let target: String = sqlx::query_scalar(
            "SELECT id FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
        )
        .bind(app_id)
        .fetch_one(&h.state.pool)
        .await
        .expect("target id");
        sqlx::query(
            "INSERT INTO target_deployment \
             (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'deploy', 'serving', ?, ?)",
        )
        .bind(&deployment)
        .bind(&target)
        .bind(generation)
        .bind(format!("sha-{generation}"))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("activation");
        target
    }

    async fn d1_records(h: &Harness, token: &str, app_id: &str) -> serde_json::Value {
        let (status, page) = http(
            h,
            &format!("/api/v1/usage?project={app_id}&kind=d1_bytes"),
            Some(token),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        page
    }

    /// Cello's explicit never-materialized zero is the only zero; a config
    /// change invalidates the old sample (unknown until remeasured); a
    /// partial measurement keeps the previous complete row.
    #[tokio::test]
    async fn d1_gauge_explicit_zero_revision_and_partial() {
        let (h, fx) = harness_with_fake("zero").await;
        let app = serving_app(&h, "d1-zero", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":0,"materialized":false}"#,
        )
        .unwrap();
        let report = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (1, 0));
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["feedVersion"], 3);
        let records = page["records"].as_array().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], "d1_bytes");
        assert_eq!(records[0]["value"], 0, "explicit unused zero");
        assert!(records[0]["sampledAt"].as_str().is_some());
        assert!(records[0]["recordId"]
            .as_str()
            .is_some_and(|id| id.starts_with("d1_bytes:")));
        assert!(records[0]["window"].as_str().is_some());
        assert!(
            page["resumeCursor"].as_str().is_some(),
            "final page resumes"
        );
        assert!(
            page.get("nextCursor").is_none(),
            "final page has no next cursor"
        );

        // The serving config now declares another database: the stored sample
        // belongs to the old revision and is not served.
        let grown = serde_json::json!({
            "name": "d1-zero",
            "d1_databases": [
                {"binding": "DB", "database_name": "main"},
                {"binding": "EXTRA", "database_name": "extra"}
            ]
        })
        .to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(&grown))
            .await
            .unwrap();
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "stale revision is unknown, never the old total"
        );

        // A complete remeasurement sums the zero and the measured database.
        let report = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.sampled, 1);
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096);

        // One failing database omits the whole new sample; the previous
        // complete 4096 stays served.
        std::fs::write(fx.path().join("size-extra.fail"), "boom").unwrap();
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":8192,"materialized":true}"#,
        )
        .unwrap();
        let report = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (0, 1));
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096, "no partial total");
        h.finish().await;
    }

    /// A measured database can shrink (delete/vacuum): the gauge reports the
    /// new lower total, and a fresh router over the same database (a restart)
    /// still serves the durable row without measuring.
    #[tokio::test]
    async fn d1_gauge_correction_downward_and_restart() {
        let (h, fx) = harness_with_fake("shrink").await;
        let app = serving_app(&h, "d1-shrink", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":8192,"materialized":true}"#,
        )
        .unwrap();
        crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 8192);

        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":4096,"materialized":true}"#,
        )
        .unwrap();
        crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096, "downward correction");

        // Restart: a new router over the same pool serves the durable row;
        // no sampler ran between the two reads.
        let restarted = crate::api::router::router_for_tests(h.state.clone());
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/v1/usage?project={}&kind=d1_bytes", app.id))
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .expect("request");
        let res = tower::ServiceExt::oneshot(restarted, request)
            .await
            .expect("router");
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let page: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["records"][0]["value"], 4096);
        h.finish().await;
    }

    /// An identical-config deploy/rollback activates a new production
    /// generation: the stored sample no longer certifies until it is
    /// remeasured, and removing the only production target makes it unknown.
    #[tokio::test]
    async fn d1_gauge_activation_change_is_unknown_until_remeasured() {
        let (h, _fx) = harness_with_fake("activation").await;
        let app = serving_app(&h, "d1-activation", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096);

        // Same config bytes, new activation (a code-only deploy or a
        // rollback): the previous sample must not certify the new generation.
        activate_serving(&h, &app.id, 2).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "identical-config activation invalidates the old sample"
        );

        // A fresh complete sample under the new activation serves again.
        crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"].as_array().map(Vec::len), Some(1));

        // No production target at all: unknown, even with a stored row.
        sqlx::query("DELETE FROM deployment_target WHERE app_id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("delete target");
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "no production target is unknown"
        );
        h.finish().await;
    }

    /// A failing project's attempt key moves behind a successful project's,
    /// so the next tick starts with the healthy one: one slow/failing
    /// inventory cannot pin the head of the queue.
    #[tokio::test]
    async fn d1_tick_advances_failed_attempts_behind_healthy_projects() {
        let (h, fx) = harness_with_fake("fair").await;
        let a = serving_app(&h, "d1-fair-a", &["a"]).await;
        let b = serving_app(&h, "d1-fair-b", &["b"]).await;
        std::fs::write(fx.path().join("size-a.fail"), "boom").unwrap();
        let _ = std::fs::write(
            fx.path().join("size-b.json"),
            r#"{"version":1,"bytes":4096,"materialized":true}"#,
        );
        let first = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((first.sampled, first.omitted), (1, 1));
        let next = |id: String| {
            let pool = h.state.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT next_attempt_at FROM d1_usage_attempt WHERE app_id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("attempt key")
            }
        };
        let (a_next, b_next) = tokio::join!(next(a.id.clone()), next(b.id.clone()));
        assert!(
            a_next > b_next,
            "a failed attempt backs off past the healthy project"
        );

        // Clear the fake's argv log; the next tick must attempt the healthy
        // project first despite the first tick's ordering.
        let log = fx.path().join("argv.log");
        std::fs::write(&log, "").unwrap();
        crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let argv = std::fs::read_to_string(&log).unwrap();
        let first_line = argv.lines().next().expect("one size call");
        assert!(
            first_line.contains("d1 size b"),
            "healthy project samples first: {argv}"
        );
        h.finish().await;
    }

    /// The gauge pages with every other kind exactly once, the final page
    /// carries a resume cursor, and resuming from it reads nothing again.
    #[tokio::test]
    async fn d1_gauge_pages_and_final_resume_cursor() {
        let (h, _fx) = harness_with_fake("pages").await;
        let _a = serving_app(&h, "d1-pages-a", &["main"]).await;
        let _b = serving_app(&h, "d1-pages-b", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let report = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.sampled, 2);
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        let mut final_resume: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                Some(c) => format!("/api/v1/usage?kind=d1_bytes&limit=1&cursor={c}"),
                None => {
                    "/api/v1/usage?kind=d1_bytes&limit=1&since=2026-12-01T00:00:00Z".to_string()
                }
            };
            let (status, page) = http(&h, &uri, Some(&token)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(page["feedVersion"], 3);
            let records = page["records"].as_array().expect("records");
            if records.is_empty() {
                assert!(page.get("resumeCursor").is_none());
                assert!(page.get("nextCursor").is_none());
                break;
            }
            for record in records {
                assert_eq!(record["kind"], "d1_bytes");
                seen.push(format!(
                    "{}|{}",
                    record["window"].as_str().unwrap(),
                    record["project"].as_str().unwrap()
                ));
            }
            assert!(page["resumeCursor"].as_str().is_some());
            final_resume = page["resumeCursor"].as_str().map(str::to_string);
            cursor = page["nextCursor"].as_str().map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 2, "two gauges, each exactly once");
        // Resuming past the final page is empty, never a re-read.
        let (status, page) = http(
            &h,
            &format!(
                "/api/v1/usage?kind=d1_bytes&limit=1&since=2026-12-01T00:00:00Z&cursor={}",
                final_resume.expect("final resume")
            ),
            Some(&token),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(page["records"].as_array().map(Vec::len), Some(0));
        h.finish().await;
    }

    /// Two terminal deploys in one minute stay distinct on the wire through
    /// `recordId`; the final page's `resumeCursor` resumes past both builds.
    #[tokio::test]
    async fn build_records_have_stable_ids_and_final_resume_cursor() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-ids").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut ids = Vec::new();
        for (i, value) in [11_i64, 30_i64].into_iter().enumerate() {
            let id = new_id();
            ids.push(id.clone());
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) \
                 VALUES (?, ?, ?, 'success', ?, ?)",
            )
            .bind(&id)
            .bind(&app.id)
            .bind(format!("sha{i}"))
            .bind("2026-12-09T07:40:00.000Z")
            .bind(format!("2026-12-09T07:40:{:02}.000Z", 11 + i))
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
            let _ = value;
        }
        let uri = |cursor: Option<&str>| {
            match cursor {
            Some(c) => format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=1&since=2026-12-09T00:00:00Z&cursor={c}",
                app.id
            ),
            None => format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=1&since=2026-12-09T00:00:00Z",
                app.id
            ),
        }
        };
        let (status, first) = http(&h, &uri(None), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(first["feedVersion"], 3);
        let first_records = first["records"].as_array().expect("records");
        assert_eq!(first_records.len(), 1);
        let first_id = first_records[0]["recordId"].as_str().expect("recordId");
        assert!(first_id.starts_with("build_ms:deploy:"), "{first_id}");
        assert!(first["nextCursor"].as_str().is_some());
        assert!(first["resumeCursor"].as_str().is_some());

        let (status, second) = http(&h, &uri(first["nextCursor"].as_str()), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let second_records = second["records"].as_array().expect("records");
        assert_eq!(second_records.len(), 1, "both builds surface");
        let second_id = second_records[0]["recordId"].as_str().expect("recordId");
        assert_ne!(first_id, second_id, "same minute, distinct attempts");
        assert!(second.get("nextCursor").is_none(), "final page");
        let resume = second["resumeCursor"]
            .as_str()
            .expect("final resume cursor");

        let (status, third) = http(&h, &uri(Some(resume)), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(third["records"].as_array().map(Vec::len), Some(0));
        assert!(third.get("nextCursor").is_none());
        assert!(third.get("resumeCursor").is_none());
        h.finish().await;
    }

    /// A build-check receipt reports its source and the known pre-build queue
    /// gap; the value stays admission-to-terminal wall clock.
    #[tokio::test]
    async fn build_check_reports_source_and_gap() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-gap").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let base = minutes_ago(20);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, finished_at) \
             VALUES (?, ?, 'refs/drafts/d1', 'def', '', 'success', '', 0, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind(at(0))
        .bind(at(120))
        .bind(at(30))
        .bind(at(90))
        .execute(&h.state.pool)
        .await
        .expect("seed build");
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=build_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let record = &page["records"][0];
        assert_eq!(record["source"], "build");
        assert_eq!(record["value"], 120_000, "admission to terminal");
        assert_eq!(record["gapMs"], 30_000, "pre-build queue");
        assert!(record["recordId"]
            .as_str()
            .is_some_and(|id| id.starts_with("build_ms:build:")));
        h.finish().await;
    }

    /// The tick clamps the number of projects it measures; credentials stay in
    /// the child environment (never argv) and never reach the stored sample
    /// or the wire, even if a command echoes them on stdout.
    #[tokio::test]
    async fn d1_tick_is_bounded_and_never_exposes_credentials() {
        let (dir, bin) = fake_cello("bounded");
        const SECRET: &str = "d1-usage-super-secret-value";
        let h = Harness::with_config(|cfg| {
            cfg.cello_bin = bin;
            cfg.aws_secret_access_key = SECRET.into();
            cfg.credentials = crate::credentials::Credentials::Root {
                reason: "test".into(),
            };
        })
        .await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut first = None;
        for i in 0..12 {
            let app = serving_app(&h, &format!("d1-cap-{i}"), &["main"]).await;
            first.get_or_insert(app);
        }
        std::fs::write(dir.path().join("leak-env"), "1").unwrap();
        let report = crate::telemetry::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.considered, 8, "tick cap");
        assert_eq!(report.sampled, 8);
        let argv = std::fs::read_to_string(dir.path().join("argv.log")).expect("argv log");
        let invocations = argv.lines().filter(|line| line.contains("d1 size")).count();
        assert_eq!(invocations, 8, "one size call per measured project");
        assert!(
            !argv.contains(SECRET),
            "credentials travel via env, never argv"
        );
        let stored: String = sqlx::query_scalar("SELECT samples FROM d1_usage LIMIT 1")
            .fetch_one(&h.state.pool)
            .await
            .expect("stored samples");
        assert!(!stored.contains(SECRET));
        let (_, page) = http(
            &h,
            &format!(
                "/api/v1/usage?kind=d1_bytes&since=2026-12-01T00:00:00Z&project={}",
                first.expect("app").id
            ),
            Some(&token),
        )
        .await;
        assert!(!page.to_string().contains(SECRET));
        h.finish().await;
    }

    /// `d1_bytes` requires `instance:usage`: no bearer is 401 and a
    /// project-scoped grant is 403 (it learns nothing about any project).
    #[tokio::test]
    async fn d1_gauge_requires_instance_usage() {
        let h = Harness::new().await;
        let app = h.seed_app("d1-auth").await;
        let (status, _) = http(
            &h,
            &format!("/api/v1/usage?kind=d1_bytes&project={}", app.id),
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        let principal = new_id();
        crate::authority::create_principal(&h.state.pool, &principal, "operator", "test")
            .await
            .expect("principal");
        let (_, bearer) = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: vec![Scope::ProjectDataRead],
                resource: Resource::Project {
                    project_id: app.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let (status, _) = http(
            &h,
            &format!("/api/v1/usage?kind=d1_bytes&project={}", app.id),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        h.finish().await;
    }

    /// Void CAS GC counters page exactly past many project-hours that share an
    /// hour and expand to two records each (the old floor-only cursor bound
    /// livelocked once `want` rows stayed before the cursor).
    #[tokio::test]
    async fn void_cas_gc_usage_pages_past_cursor_across_many_project_hours() {
        let h = Harness::new().await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let hour = current_hour();
        for i in 0..5 {
            sqlx::query(
                "INSERT INTO void_cas_gc_hour (project_id, bucket_hour, blobs, bytes) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(format!("project-{i}"))
            .bind(&hour)
            .bind(i + 1)
            .bind((i + 1) * 10)
            .execute(&h.state.pool)
            .await
            .expect("seed gc hour");
        }
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..20 {
            let uri = match cursor.as_deref() {
                Some(cursor) => format!("/api/v1/usage?limit=1&cursor={cursor}"),
                None => "/api/v1/usage?limit=1".to_string(),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{page}");
            for record in page["records"].as_array().expect("records") {
                seen.push(record["recordId"].as_str().expect("recordId").to_string());
            }
            match page["nextCursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 10, "five project-hours, two GC kinds each");
        h.finish().await;
    }

    // --- cached storage gauges (background sampler) ------------------------

    /// Seed one mixed prefix directly in the stub store: R2 objects plus
    /// durability/engine state. Returns the exact `(r2, durable)` sums the
    /// walk must report.
    fn seed_storage_prefix(
        h: &Harness,
        slug: &str,
        r2: &[(String, usize)],
        other: &[(String, usize)],
    ) -> (i64, i64) {
        let prefix = format!("fleets/{slug}/");
        let mut map = h.s3_objects.lock().unwrap();
        let mut sums = (0_i64, 0_i64);
        for (name, len) in r2 {
            map.insert(format!("{prefix}r2/{name}"), "x".repeat(*len));
            sums.0 += *len as i64;
        }
        for (name, len) in other {
            map.insert(format!("{prefix}{name}"), "x".repeat(*len));
            sums.1 += *len as i64;
        }
        sums
    }

    async fn storage_records(h: &Harness, token: &str, query: &str) -> serde_json::Value {
        let (status, page) = http(h, query, Some(token)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        page
    }

    /// The sampler's row serves the feed with no bucket access: after the
    /// tick the page carries both gauges with `sampledAt`, and emptying the
    /// bucket changes neither the values nor the LIST count.
    #[tokio::test]
    async fn storage_gauge_cached_without_bucket_access() {
        let h = Harness::new().await;
        let app = h.seed_app("storage-cached").await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let (want_r2, want_other) = seed_storage_prefix(
            &h,
            &app.slug,
            &[("a.bin".to_string(), 100), ("b.bin".to_string(), 300)],
            &[
                ("d1/db.sqlite".to_string(), 1000),
                ("lease/fence".to_string(), 50),
            ],
        );
        let report =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (1, 0));
        let lists_before = crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST");

        let page = storage_records(
            &h,
            &token,
            &format!("/api/v1/usage?project={}&kind=durable_bytes", app.id),
        )
        .await;
        assert_eq!(page["feedVersion"], 3);
        let records = page["records"].as_array().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], "durable_bytes");
        assert_eq!(records[0]["value"], want_other);
        assert_eq!(records[0]["project"], app.id);
        assert!(records[0]["sampledAt"].as_str().is_some());
        assert!(records[0]["recordId"]
            .as_str()
            .is_some_and(|id| id.starts_with("durable_bytes:")));
        assert!(
            page["resumeCursor"].as_str().is_some(),
            "final page resumes"
        );

        let page = storage_records(
            &h,
            &token,
            &format!("/api/v1/usage?project={}&kind=r2_bytes", app.id),
        )
        .await;
        assert_eq!(page["records"][0]["value"], want_r2);

        // The bucket is gone (emptied below the sampler): the feed still
        // serves the cached sample and issues no new LISTs.
        h.s3_objects.lock().unwrap().clear();
        let page = storage_records(&h, &token, "/api/v1/usage?kind=durable_bytes").await;
        let records = page["records"].as_array().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["value"], want_other);
        let page = storage_records(&h, &token, "/api/v1/usage?kind=r2_bytes").await;
        assert_eq!(page["records"][0]["value"], want_r2);
        assert_eq!(
            crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST"),
            lists_before,
            "reads never list the bucket"
        );
        h.finish().await;
    }

    /// An hour rollover makes the stored sample stale: the gauge is absent
    /// (unknown, never zero) until the next tick walks the new hour.
    #[tokio::test]
    async fn storage_gauge_hour_rollover_is_unknown_until_resampled() {
        let h = Harness::new().await;
        let app = h.seed_app("storage-roll").await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        seed_storage_prefix(
            &h,
            &app.slug,
            &[("a.bin".to_string(), 8)],
            &[("d1/db.sqlite".to_string(), 16)],
        );
        crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = storage_records(
            &h,
            &token,
            &format!("/api/v1/usage?project={}&kind=durable_bytes", app.id),
        )
        .await;
        assert_eq!(page["records"].as_array().map(Vec::len), Some(1));

        // Two hours back: outside the current hour, so the gauge goes absent.
        let stale = (chrono::Utc::now() - chrono::Duration::hours(2))
            .format("%Y-%m-%dT%H:00:00Z")
            .to_string();
        sqlx::query("UPDATE storage_usage SET window = ? WHERE app_id = ?")
            .bind(&stale)
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("age the sample");
        for kind in ["durable_bytes", "r2_bytes"] {
            let page = storage_records(
                &h,
                &token,
                &format!("/api/v1/usage?project={}&kind={kind}", app.id),
            )
            .await;
            assert_eq!(
                page["records"].as_array().map(Vec::len),
                Some(0),
                "{kind} after rollover is unknown, never zero"
            );
        }

        // The next tick re-walks the new hour and the gauge serves again.
        crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = storage_records(
            &h,
            &token,
            &format!("/api/v1/usage?project={}&kind=durable_bytes", app.id),
        )
        .await;
        assert_eq!(page["records"][0]["value"], 16);
        assert_eq!(
            page["records"][0]["window"].as_str(),
            Some(current_hour().as_str())
        );
        h.finish().await;
    }

    /// A fleet bucket that is not an `s3://` URI is never attempted: no row
    /// is stored (unknown, never zero) and no attempt key is written. A walk
    /// that starts but cannot finish exactly stores nothing either (a
    /// partial sum must never read as an exact total) while still advancing
    /// the round-robin key — see the hung-project tick test.
    #[tokio::test]
    async fn storage_gauge_failed_sample_stays_absent() {
        let h = Harness::new().await;
        let app = h.seed_app("storage-relative").await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        sqlx::query("UPDATE app SET fleet_bucket = 'relative/no-scheme' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("relative bucket");
        let report =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(
            (report.considered, report.sampled, report.omitted),
            (0, 0, 0),
            "the relative bucket is never attempted"
        );
        for kind in ["durable_bytes", "r2_bytes"] {
            let page = storage_records(
                &h,
                &token,
                &format!("/api/v1/usage?project={}&kind={kind}", app.id),
            )
            .await;
            assert_eq!(
                page["records"].as_array().map(Vec::len),
                Some(0),
                "unwalkable bucket is unknown, never zero"
            );
        }
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT app_id FROM storage_usage WHERE app_id = ?")
                .bind(&app.id)
                .fetch_all(&h.state.pool)
                .await
                .expect("no stored row");
        assert!(rows.is_empty());
        let attempt: Option<String> = sqlx::query_scalar(
            "SELECT next_attempt_at FROM storage_usage_attempt WHERE app_id = ?",
        )
        .bind(&app.id)
        .fetch_optional(&h.state.pool)
        .await
        .expect("attempt key");
        assert!(attempt.is_none(), "never attempted, never keyed");
        h.finish().await;
    }

    /// The timeout case is gone: with many projects holding multi-page
    /// prefixes the page completes fast and issues no LISTs at all (every
    /// walk happened in the sampler, off the request).
    #[tokio::test]
    async fn storage_page_completes_fast_with_many_projects() {
        let h = Harness::new().await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut ids = Vec::new();
        for i in 0..12 {
            let app = h.seed_app(&format!("storage-many-{i}")).await;
            // 2,500 one-byte keys: three LIST pages per walk under the old
            // read path, zero on the new one.
            let prefix = format!("fleets/{}/", app.slug);
            let mut map = h.s3_objects.lock().unwrap();
            for j in 0..2_500 {
                let key = if j % 2 == 0 {
                    format!("{prefix}r2/{j:04}")
                } else {
                    format!("{prefix}d1/{j:04}")
                };
                map.insert(key, "x".to_string());
            }
            ids.push(app.id);
        }
        // Twelve projects rotate through two ticks of eight.
        for _ in 0..2 {
            let report =
                crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
            assert_eq!(report.omitted, 0);
        }
        let lists_before = crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST");
        let start = std::time::Instant::now();
        // Every storage record on one page: the old path re-walked all
        // twelve prefixes here; the new path reads twelve rows.
        let (status, page) = http(
            &h,
            "/api/v1/usage?kind=durable_bytes&limit=1000",
            Some(&token),
        )
        .await;
        let (rstatus, rpage) =
            http(&h, "/api/v1/usage?kind=r2_bytes&limit=1000", Some(&token)).await;
        let elapsed = start.elapsed();
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(rstatus, axum::http::StatusCode::OK);
        assert_eq!(page["feedVersion"], 3);
        assert_eq!(page["records"].as_array().map(Vec::len), Some(12));
        assert_eq!(rpage["records"].as_array().map(Vec::len), Some(12));
        for record in page["records"]
            .as_array()
            .expect("records")
            .iter()
            .chain(rpage["records"].as_array().expect("records"))
        {
            assert_eq!(record["value"], 1250);
            assert!(record["sampledAt"].as_str().is_some());
        }
        assert_eq!(
            crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST"),
            lists_before,
            "the page never lists the bucket"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "twelve cached projects read in {elapsed:?}"
        );
        let _ = ids;
        h.finish().await;
    }

    /// An S3 stand-in that answers empty listings until armed, then hangs on
    /// every connection whose request target contains `hang_filter` (`None`
    /// hangs on all of them). Returns the endpoint, the arm flag, and a
    /// counter of connections seen while armed.
    async fn spawn_hang_on_arm_s3_stub(
        hang_filter: Option<&str>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind hang stub");
        let addr = listener.local_addr().expect("hang stub addr");
        let hang: std::sync::Arc<AtomicBool> = Default::default();
        let armed_hits: std::sync::Arc<AtomicU64> = Default::default();
        let flag = hang.clone();
        let hits = armed_hits.clone();
        let filter = hang_filter.map(str::to_string);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let flag = flag.clone();
                let hits = hits.clone();
                let filter = filter.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let read = sock.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let target = request.split_whitespace().nth(1).unwrap_or_default();
                    let filtered = filter.as_deref().is_none_or(|f| target.contains(f));
                    if filtered && flag.load(Ordering::SeqCst) {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // Hang past every test bound (no clock sleep: a
                        // pending future never resolves): a request-path LIST
                        // here would stall the page, not fail it.
                        std::future::pending::<()>().await;
                        return;
                    }
                    let is_delete = target.contains("delete") || request.starts_with("POST ");
                    let (status, body) = if target.contains("list-type") {
                        (
                            "200 OK",
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                             <Name>noite</Name><MaxKeys>1000</MaxKeys>\
                             <IsTruncated>false</IsTruncated></ListBucketResult>"
                                .to_string(),
                        )
                    } else if is_delete {
                        (
                            "200 OK",
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                             </DeleteResult>"
                                .to_string(),
                        )
                    } else if request.starts_with("PUT ") || request.starts_with("DELETE ") {
                        ("200 OK", String::new())
                    } else {
                        (
                            "404 Not Found",
                            "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code>\
                             <Message>missing</Message></Error>"
                                .to_string(),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), hang, armed_hits)
    }

    /// Past-hour samples read as absent, so the tick walks stale projects
    /// and skips fresh ones: with nine projects holding samples, only the
    /// one stale gauge is re-walked while every fresh row stays untouched.
    #[tokio::test]
    async fn storage_tick_refreshes_stale_hours_first() {
        let h = Harness::new().await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut ids: Vec<String> = Vec::new();
        for i in 0..9 {
            ids.push(h.seed_app(&format!("storage-stale-{i}")).await.id);
        }
        ids.sort();
        let hour = current_hour();
        let stale_hour = (chrono::Utc::now() - chrono::Duration::hours(2))
            .format("%Y-%m-%dT%H:00:00Z")
            .to_string();
        let sentinel = "2020-01-01T00:00:00.000Z".to_string();
        for id in &ids {
            let window = if *id == ids[0] { &stale_hour } else { &hour };
            sqlx::query(
                "INSERT INTO storage_usage (app_id, r2_bytes, durable_bytes, window, sampled_at) \
                 VALUES (?, 0, 0, ?, ?)",
            )
            .bind(id)
            .bind(window)
            .bind(&sentinel)
            .execute(&h.state.pool)
            .await
            .expect("seed sample row");
        }
        let report =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(
            (report.considered, report.sampled, report.omitted),
            (1, 1, 0),
            "only the stale project is walked"
        );
        // The stale gauge (smallest id, so id order alone would not prefer
        // it) was re-walked into the current hour.
        let refreshed: Vec<(String, String)> =
            sqlx::query_as("SELECT window, sampled_at FROM storage_usage WHERE app_id = ?")
                .bind(&ids[0])
                .fetch_all(&h.state.pool)
                .await
                .expect("stale row");
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].0, hour);
        assert_ne!(refreshed[0].1, sentinel);
        // Every fresh project kept its row untouched: no re-walk.
        for id in ids.iter().skip(1) {
            let waiting: Vec<(String, String)> =
                sqlx::query_as("SELECT window, sampled_at FROM storage_usage WHERE app_id = ?")
                    .bind(id)
                    .fetch_all(&h.state.pool)
                    .await
                    .expect("waiting row");
            assert_eq!(
                waiting,
                vec![(hour.clone(), sentinel.clone())],
                "fresh project {id} is not re-walked"
            );
        }
        // And the feed serves the refreshed gauge again.
        let page = storage_records(
            &h,
            &token,
            &format!("/api/v1/usage?project={}&kind=durable_bytes", ids[0]),
        )
        .await;
        assert_eq!(page["records"].as_array().map(Vec::len), Some(1));
        h.finish().await;
    }

    /// The request path makes zero object-store calls: with 25 cached
    /// projects and a store that hangs on every connection, the full
    /// Outer-style page walk over both storage kinds returns immediately.
    /// Under the old read path each page re-walked every prefix serially and
    /// a single hung prefix stalled the page past the 15 s deadline.
    #[tokio::test]
    async fn storage_page_returns_immediately_when_store_hangs() {
        use std::sync::atomic::Ordering;

        let (endpoint, hang, armed_hits) = spawn_hang_on_arm_s3_stub(None).await;
        let h = Harness::with_config(|cfg| {
            cfg.s3_endpoint = endpoint.clone();
            cfg.s3_public_endpoint = endpoint;
        })
        .await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let hour = current_hour();
        let now = now_iso();
        for i in 0..25 {
            let app = h.seed_app(&format!("storage-hang-{i}")).await;
            sqlx::query(
                "INSERT INTO storage_usage (app_id, r2_bytes, durable_bytes, window, sampled_at) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&app.id)
            .bind(100 + i)
            .bind(200 + i)
            .bind(&hour)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .expect("seed cached sample");
        }
        hang.store(true, Ordering::SeqCst);
        let start = std::time::Instant::now();
        for kind in ["r2_bytes", "durable_bytes"] {
            let base = if kind == "r2_bytes" { 100 } else { 200 };
            let mut cursor: Option<String> = None;
            let mut values: Vec<i64> = Vec::new();
            for _ in 0..10 {
                let uri = match &cursor {
                    Some(c) => format!("/api/v1/usage?kind={kind}&limit=5&cursor={c}"),
                    None => format!("/api/v1/usage?kind={kind}&limit=5"),
                };
                let (status, page) = http(&h, &uri, Some(&token)).await;
                assert_eq!(status, axum::http::StatusCode::OK, "{page}");
                assert_eq!(page["feedVersion"], 3);
                for record in page["records"].as_array().expect("records") {
                    assert_eq!(record["kind"], kind);
                    assert_eq!(record["window"].as_str(), Some(hour.as_str()));
                    assert!(record["sampledAt"].as_str().is_some());
                    values.push(record["value"].as_i64().expect("value"));
                }
                match page["nextCursor"].as_str() {
                    Some(next) => cursor = Some(next.to_string()),
                    None => break,
                }
            }
            values.sort();
            let want: Vec<i64> = (0..25).map(|i| base + i).collect();
            assert_eq!(values, want, "every cached gauge exactly once");
        }
        let elapsed = start.elapsed();
        assert_eq!(
            armed_hits.load(Ordering::SeqCst),
            0,
            "the page never touches the store"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "25 cached projects over small pages read in {elapsed:?}"
        );
        h.finish().await;
    }

    /// No per-tick project cap: one tick walks all sixty stale projects and
    /// samples every one for the current hour. The tick after walks nothing:
    /// fresh projects are skipped, so each is walked about once per hour and
    /// an all-fresh tick costs no LISTs at all.
    #[tokio::test]
    async fn storage_tick_samples_sixty_projects_in_one_tick() {
        let h = Harness::new().await;
        for i in 0..60 {
            h.seed_app(&format!("storage-rot-{i:02}")).await;
        }
        let report =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(
            (report.considered, report.sampled, report.omitted),
            (60, 60, 0)
        );
        let hour = current_hour();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT app_id, window FROM storage_usage WHERE window = ?")
                .bind(&hour)
                .fetch_all(&h.state.pool)
                .await
                .expect("sample rows");
        assert_eq!(rows.len(), 60, "every project sampled this hour");
        let lists_before = crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST");
        let again =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(
            (again.considered, again.sampled, again.omitted),
            (0, 0, 0),
            "fresh projects are not re-walked"
        );
        assert_eq!(
            crate::testutil::stub_s3_op_count(&h.s3_objects, "LIST"),
            lists_before,
            "an all-fresh tick lists nothing"
        );
        h.finish().await;
    }

    /// There is no page cap: a 120k-key prefix (past the old 100-page cap)
    /// is walked to completion and its exact sums stored.
    #[tokio::test]
    async fn storage_tick_measures_beyond_the_old_page_cap() {
        let h = Harness::new().await;
        let app = h.seed_app("storage-huge").await;
        let prefix = format!("fleets/{}/", app.slug);
        let mut want = (0_i64, 0_i64);
        {
            let mut map = h.s3_objects.lock().unwrap();
            for i in 0..120_000 {
                if i % 2 == 0 {
                    map.insert(format!("{prefix}r2/k-{i:06}"), "xx".to_string());
                    want.0 += 2;
                } else {
                    map.insert(format!("{prefix}d1/k-{i:06}"), "yyy".to_string());
                    want.1 += 3;
                }
            }
        }
        let report =
            crate::telemetry::storage_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (1, 0));
        assert_eq!(report.pages, 120, "every LIST page walked");
        let row: (i64, i64, String) = sqlx::query_as(
            "SELECT r2_bytes, durable_bytes, window FROM storage_usage WHERE app_id = ?",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .expect("stored sample");
        assert_eq!((row.0, row.1), want, "exact sums, never partial");
        assert_eq!(row.2, current_hour());
        h.finish().await;
    }

    /// One hung prefix does not stop the others: with a stuck walk holding
    /// a slot, the remaining projects still sample on the same tick while
    /// the stuck one is omitted (and keyed for backoff, never a zero row).
    #[tokio::test]
    async fn storage_tick_hung_project_does_not_stop_the_others() {
        use std::sync::atomic::Ordering;

        let (endpoint, hang, _) = spawn_hang_on_arm_s3_stub(Some("stuck")).await;
        let h = Harness::with_config(|cfg| {
            cfg.s3_endpoint = endpoint.clone();
            cfg.s3_public_endpoint = endpoint;
        })
        .await;
        let stuck = h.seed_app("storage-stuck-0").await;
        let mut others = Vec::new();
        for i in 0..4 {
            others.push(h.seed_app(&format!("storage-hang-ok-{i}")).await);
        }
        hang.store(true, Ordering::SeqCst);
        let budgets = crate::telemetry::storage_usage::TickBudgets {
            tick: std::time::Duration::from_secs(60),
            walk: std::time::Duration::from_secs(3),
        };
        let start = std::time::Instant::now();
        let report = crate::telemetry::storage_usage::sample_tick_with(
            &h.state.pool,
            &h.state.config,
            &budgets,
        )
        .await;
        let elapsed = start.elapsed();
        assert_eq!(
            (report.considered, report.sampled, report.omitted),
            (5, 4, 1)
        );
        let hour = current_hour();
        for app in &others {
            let window: Option<String> =
                sqlx::query_scalar("SELECT window FROM storage_usage WHERE app_id = ?")
                    .bind(&app.id)
                    .fetch_optional(&h.state.pool)
                    .await
                    .expect("other row");
            assert_eq!(window.as_deref(), Some(hour.as_str()));
        }
        let stuck_row: Option<String> =
            sqlx::query_scalar("SELECT window FROM storage_usage WHERE app_id = ?")
                .bind(&stuck.id)
                .fetch_optional(&h.state.pool)
                .await
                .expect("stuck row");
        assert!(stuck_row.is_none(), "hung walk stores nothing");
        let attempt: Option<String> = sqlx::query_scalar(
            "SELECT next_attempt_at FROM storage_usage_attempt WHERE app_id = ?",
        )
        .bind(&stuck.id)
        .fetch_optional(&h.state.pool)
        .await
        .expect("attempt key");
        assert!(attempt.is_some(), "failed walk backs off");
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the tick ends at the walk budget, not the tick budget: {elapsed:?}"
        );
        h.finish().await;
    }
}
