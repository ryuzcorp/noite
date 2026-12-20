//! Farol SSE streams: the project event feed, the project/target log
//! tail, and one deployment-scoped build stream. Mounted by the parent
//! `farol` router behind its grant middleware: handlers consume the
//! middleware's `Extension<Access>` at open (scope before existence), capture
//! the bearer via the shared `super::farol::bearer` helper, and re-check it
//! twice per delivery — once per producer tick (prompt termination, also on
//! idle heartbeats with nothing to emit) and once per frame at the yield
//! boundary (backlog buffered before a revocation is discarded, never
//! delivered). A revoked or expired credential ends delivery at once instead
//! of riding out the stall budget.
use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::get,
    Extension, Json, Router,
};
use futures::stream;
use serde::{Deserialize, Serialize};

use crate::api::sse::{StreamEvent, StreamMachine, SNAPSHOT_TIMEOUT, STALL_BUDGET};
use crate::api_error::ApiError;
use crate::authority::{authenticate, Access, Scope};
use crate::db;
use crate::service;
use crate::AppState;

/// Mount contract for the parent's combined router: three GET stream
/// routes, no middleware of their own.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/events/stream", get(events_stream))
        .farol_route("/projects/{project_id}/events", get(events_handler))
        .farol_route("/projects/{project_id}/logs/stream", get(logs_stream))
        .farol_route(
            "/projects/{project_id}/deployments/{deployment_id}/stream",
            get(deployment_stream),
        )
}
/// Cap on one stream-open replay burst: a gap past this needs the
/// cursor-paged REST endpoint, which pages without bound.
const REPLAY_LIMIT: i64 = 200;
/// OpenAPI surface of this module: the three SSE stream routes. The body
/// is the raw event stream (`text/event-stream`); the parent merges this
/// into the combined OpenAPI document and supplies the shared security scheme.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(events_stream, events_handler, logs_stream, deployment_stream),
    components(schemas(EventRecord, EventPage))
)]
pub(super) struct StreamsApi;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsStreamQuery {
    /// Always required: there is no instance-wide feed. Accepts
    /// `project_id` too, so callers need not guess the case convention.
    /// No target selector: the feed is project-wide (see below).
    #[serde(default, alias = "project_id")]
    project_id: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    /// Resume cursor: the rowid after which to replay. Absent starts the
    /// live tail with no replay; `Last-Event-ID` fills the same role when
    /// the query param is absent, so standard `EventSource` reconnects
    /// resume without client code.
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogsStreamQuery {
    /// Absent is production; a given id must be this project's target, else
    /// 404. Resolves through the current environment scope against the
    /// target table — never across projects.
    #[serde(default, alias = "target_id")]
    target_id: Option<String>,
}

fn non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Unreachable behind the parent middleware (it refuses bearer-less
/// requests first); kept so a missing capture fails closed, never open.
fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "bearer token required").into_response()
}

/// What one live-loop tick decided: emit, withhold, or stop delivery. A
/// frame carries the SSE `id:` its snapshot covers (`None` for streams
/// without a cursor contract): the id rides beside the machine, which only
/// compares payloads — every stream whose data changes refetches its id in
/// the same tick, so the latest id always matches the latest payload.
enum Gated {
    Frame {
        data: String,
        id: Option<String>,
    },
    /// Datastore or snapshot failure: no frame this tick, retry the next.
    Hold,
    /// Unknown, revoked, expired, or no-longer-admitted credential: end at once.
    Revoked,
    /// The project or target vanished: end at once (reopening 404s).
    Gone,
}

/// Whether the addressed scope still names live rows. `None` is a datastore
/// failure: withhold, never assume.
enum Liveness {
    Live,
    Gone,
}

/// The immutable project id must still exist, and a target must still belong
/// to it. Guards slug-keyed reads: a deleted project whose slug a successor
/// reused resolves as gone, so the successor's tail never leaks through.
async fn scope_liveness(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    environment_id: &str,
) -> Option<Liveness> {
    let app = match db::get_app(pool, app_id).await {
        Ok(app) => app,
        Err(_) => return None,
    };
    let Some(app) = app else {
        return Some(Liveness::Gone);
    };
    if environment_id.is_empty() {
        return Some(Liveness::Live);
    }
    match db::get_environment(pool, environment_id).await {
        Err(_) => None,
        Ok(Some(env)) if env.app_id == app.id => Some(Liveness::Live),
        Ok(_) => Some(Liveness::Gone),
    }
}

/// Re-check the captured bearer against the grant table: the per-tick
/// counterpart of the open-time `Extension<Access>` check.
enum Gate {
    Open,
    Revoked,
    Hold,
}

async fn gate(
    pool: &sqlx::SqlitePool,
    token: &str,
    scope: Scope,
    project_id: &str,
    target_id: Option<&str>,
) -> Gate {
    match authenticate(pool, token).await {
        Ok(Some(access)) if access.allows(scope, Some(project_id), target_id) => Gate::Open,
        Ok(Some(_)) => Gate::Revoked,
        Ok(None) => Gate::Revoked,
        Err(e) => {
            tracing::warn!(error = %e, "farol stream: grant re-check failed; withholding frame");
            Gate::Hold
        }
    }
}

/// Fresh authorization context for the yield boundary: the immutable
/// project id (never a slug), the addressed target if any, and the bearer
/// captured at open. The project id and target are fixed per stream — a
/// deployment row never changes targets — so this carries no per-frame
/// resolution.
#[derive(Clone)]
struct YieldGate {
    pool: sqlx::SqlitePool,
    token: String,
    project_id: String,
    target_id: Option<String>,
    scope: &'static str,
}

impl YieldGate {
    async fn check(&self) -> Gate {
        gate(
            &self.pool,
            &self.token,
            Scope::ProjectRead,
            &self.project_id,
            self.target_id.as_deref(),
        )
        .await
    }
}

/// Receiver-side authorization over the producer channel: every data frame is
/// re-gated as it is dequeued, before Axum's Sse can hand it to the
/// transport. Frames buffered before a revocation are discarded here and the
/// stream ends; the producer notices the closed receiver and stops too.
/// Bytes already yielded to the transport are the only conceded residual.
/// A `Hold` (grant store unavailable) also ends the stream — reopening
/// resyncs from a fresh snapshot, so nothing is silently lost. Producer
/// `Err` items (revocation/gone/stall detected upstream) pass through
/// unchanged.
fn yield_checked_stream(
    rx: tokio::sync::mpsc::Receiver<Result<Event, anyhow::Error>>,
    gate: YieldGate,
) -> impl futures::Stream<Item = Result<Event, anyhow::Error>> + Send {
    // The step future is boxed: `Unfold` is only `Unpin` (and so usable via
    // `StreamExt::next` in tests and middleware) when its future is, and an
    // `async` block holding the receiver across an `await` never is.
    // `Pin<Box<..>>` is unconditionally `Unpin`, so the stream stays usable
    // by value without pinning it at every call site.
    stream::unfold((rx, gate), |(mut rx, gate)| {
        Box::pin(async move {
            match rx.recv().await {
                None => None,
                Some(Err(e)) => Some((Err(e), (rx, gate))),
                Some(Ok(event)) => match gate.check().await {
                    Gate::Open => Some((Ok(event), (rx, gate))),
                    Gate::Hold => {
                        tracing::warn!(
                            scope = gate.scope,
                            "yield withheld: grant store unavailable"
                        );
                        None
                    }
                    Gate::Revoked => {
                        tracing::info!(
                            scope = gate.scope,
                            "yield discarded: grant no longer admitted"
                        );
                        None
                    }
                },
            }
        })
    })
}

/// Shared poll loop for one gated snapshot. Holds ride the [`StreamMachine`]
/// retry path; revocation ends the stream with a terminal error so the
/// client reopens (and re-authenticates) or goes away. Every frame the loop
/// emits additionally passes `yield_gate` at dequeue time, so buffered
/// frames cannot outlive a revocation.
fn spawn_poll_stream<S, F>(
    scope: &'static str,
    interval: Duration,
    gated: F,
    yield_gate: YieldGate,
    initial: Vec<Event>,
    resumed_id: Option<String>,
) -> Response
where
    F: FnMut() -> S + Send + 'static,
    S: Future<Output = Gated> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, anyhow::Error>>(16);
    crate::telemetry::stats::sse_enter(scope);
    let mut gated = gated;
    tokio::spawn(async move {
        let mut machine = StreamMachine::new();
        // Replay burst first: missed events with their own `id:`s, so a
        // reconnecting consumer sees the gap before the live tail. They ride
        // the same channel, so the yield gate still discards them on
        // revocation before delivery.
        let mut pending_id: Option<String> = resumed_id;
        for frame in initial {
            if tx.send(Ok(frame)).await.is_err() {
                crate::telemetry::stats::sse_exit(scope);
                return;
            }
        }
        loop {
            let gated_outcome = match tokio::time::timeout(SNAPSHOT_TIMEOUT, gated()).await {
                Ok(Gated::Frame { data, id }) => {
                    pending_id = id;
                    Ok(StreamEvent::Snapshot(Some(data)))
                }
                Ok(Gated::Hold) => Ok(StreamEvent::PollFailed("snapshot withheld")),
                Ok(Gated::Revoked) => Err("grant revoked, expired, or no longer admitted"),
                Ok(Gated::Gone) => Err("project or target no longer exists"),
                Err(_) => Ok(StreamEvent::PollFailed("timed out")),
            };
            let event = match gated_outcome {
                Ok(event) => event,
                Err(msg) => {
                    let _ = tx
                        .send(Err(anyhow::anyhow!("{scope}: {msg}; reopening re-checks")))
                        .await;
                    break;
                }
            };
            let (next, step) = machine.on(event, Instant::now(), SNAPSHOT_TIMEOUT, STALL_BUDGET);
            machine = next;
            if let Some((failures, kind)) = step.warn {
                tracing::warn!(scope, failures, kind, "stream snapshot produced no frame");
            }
            if let Some(data) = step.frame {
                // A failed send means the client left; end without another event.
                let mut frame = Event::default().data(data);
                if let Some(id) = pending_id.clone() {
                    frame = frame.id(id);
                }
                if tx.send(Ok(frame)).await.is_err() {
                    break;
                }
            }
            if let Some(error) = step.end {
                let _ = tx.send(Err(error)).await;
                break;
            }
            if machine.ended() {
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = tx.closed() => {
                    let _ = machine.on(
                        StreamEvent::ClientGone,
                        Instant::now(),
                        SNAPSHOT_TIMEOUT,
                        STALL_BUDGET,
                    );
                    break;
                }
            }
        }
        crate::telemetry::stats::sse_exit(scope);
    });
    Sse::new(yield_checked_stream(rx, yield_gate))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Project event feed as server-sent events (`project:read` on the project).
/// The `projectId` selector is required: there is no instance-wide feed.
/// Browsers use `fetch`, not `EventSource`: the grant travels in the
/// `Authorization` header and is rechecked on every frame.
///
/// Resumable: `?cursor=` (or the `Last-Event-ID` header when the param is
/// absent) replays every event after that rowid as individual `replay`
/// frames with `id:`, before the live tail. Every snapshot frame also
/// carries `id:` = the newest rowid it covers, so a client that tracks the
/// last id it saw misses nothing across restarts. Gaps past
/// [`REPLAY_LIMIT`] need the cursor-paged REST endpoint below instead.
#[utoipa::path(
    get,
    path = "/api/v1/events/stream",
    params(
        ("projectId" = Option<String>, Query, description = "Project id (`project_id` is accepted too)"),
        ("channel" = Option<String>, Query, description = "Optional channel filter"),
        ("limit" = Option<i64>, Query, description = "Optional replay limit before the live tail"),
        ("cursor" = Option<String>, Query, description = "Rowid to resume after (`Last-Event-ID` works too)")
    ),
    responses(
        (status = 200, description = "Project event feed as server-sent events", content_type = "text/event-stream", body = String),
    ),
    security(("grant" = []))
)]
async fn events_stream(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(q): Query<EventsStreamQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(project_id) = non_empty(q.project_id.as_deref()) else {
        return ApiError::bad("project_id is required").into_response();
    };
    let app = match crate::service::projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        |access, canonical| {
            if access.allows(Scope::ProjectRead, Some(canonical), None) {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this project"))
            }
        },
    )
    .await
    {
        Ok(app) => app,
        Err(e) => return e.into_response(),
    };
    let Some(token) = super::farol::bearer(&headers).map(str::to_string) else {
        return unauthorized();
    };
    // The query param wins; the header lets standard `EventSource`
    // reconnects resume without client code.
    let cursor_raw = q
        .cursor
        .as_deref()
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });
    let after = match parse_cursor(cursor_raw.as_deref()) {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    let limit = q.limit.unwrap_or(200).clamp(1, 200);
    let channel = non_empty(q.channel.as_deref());
    // The gap replay, capped: a client that slept past the cap pages the
    // REST endpoint instead of drowning the stream.
    let (initial, resumed_id) = match db::list_app_events_after(
        &state.pool,
        &app.id,
        channel.as_deref(),
        after,
        REPLAY_LIMIT,
    )
    .await
    {
        Ok(rows) => {
            let (pairs, resumed) = replay_frames(&rows);
            let frames: Vec<Event> = pairs
                .into_iter()
                .map(|(id, data)| Event::default().event("replay").data(data).id(id))
                .collect();
            (frames, resumed)
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "farol-events: replay read failed");
            (Vec::new(), None)
        }
    };
    let pool = state.pool.clone();
    let app_id = app.id.clone();
    let yield_token = token.clone();
    let yield_app = app_id.clone();
    spawn_poll_stream(
        "farol-events",
        Duration::from_secs(2),
        move || {
            let pool = pool.clone();
            let token = token.clone();
            let app_id = app_id.clone();
            let channel = channel.clone();
            async move {
                // The id first, then the feed: an event landing between the
                // two reads appears in the snapshot, and the stale id replays
                // it as a duplicate — at-least-once, never a loss.
                let max_rowid = db::max_app_event_rowid(&pool, &app_id, channel.as_deref())
                    .await
                    .ok();
                let snapshot = {
                    let feed = db::list_app_events(&pool, &app_id, channel.as_deref(), limit).await;
                    let channels = db::list_app_channels(&pool, &app_id).await;
                    let insights = db::list_app_insights(&pool, &app_id).await;
                    match (feed, channels, insights) {
                        (Ok(feed), Ok(channels), Ok(insights)) => Some(
                            serde_json::json!({
                                "feed": feed,
                                "channels": channels,
                                "insights": insights,
                            })
                            .to_string(),
                        ),
                        _ => None,
                    }
                };
                // Producer-side verdict at the send boundary; the yield
                // wrapper re-checks at dequeue, discarding backlog.
                match (
                    snapshot,
                    gate(&pool, &token, Scope::ProjectRead, &app_id, None).await,
                ) {
                    (Some(data), Gate::Open) => Gated::Frame {
                        data,
                        id: max_rowid.map(|n| n.to_string()),
                    },
                    (_, Gate::Revoked) => Gated::Revoked,
                    _ => Gated::Hold,
                }
            }
        },
        YieldGate {
            pool: state.pool.clone(),
            token: yield_token,
            project_id: yield_app,
            target_id: None,
            scope: "farol-events",
        },
        initial,
        resumed_id,
    )
}

/// One tenant event with its stable resume cursor: `rowid` orders every
/// insert while `ts` ties collide, so a consumer that advances `cursor` to
/// the last row it kept misses nothing. The SSE stream's replay frames carry
/// the same `id:`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    /// Resume cursor for this row (`Last-Event-ID` / `?cursor=` upstream).
    pub cursor: String,
    /// The tenant event (same shape as the stream's `replay` frames).
    pub event: serde_json::Value,
}

/// Keyset page of [`EventRecord`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventPage {
    /// Events in oldest-first order, at most the requested limit.
    pub events: Vec<EventRecord>,
    /// Cursor for the next page, if more rows remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET /api/v1/projects/{project_id}/events`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct EventsQuery {
    /// Resume after this rowid; absent/empty starts from the first row.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max rows; defaults to 100, clamps to 1–200 (the stream's replay cap).
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 200)]
    pub limit: Option<i64>,
    /// Narrow to one channel. A value naming nothing reads as an empty
    /// page, never an error.
    #[serde(default)]
    #[param(required = false)]
    pub channel: Option<String>,
}

/// Build the SSE replay burst for rows already read: one `(id, data)` pair
/// per row plus the cursor the live tail resumes from. Pure, so the resume
/// contract stays unit-testable without opening a stream; the caller turns
/// each pair into a `replay` frame with its `id:`.
fn replay_frames(
    rows: &[(i64, crate::models::AppEvent)],
) -> (Vec<(String, String)>, Option<String>) {
    let frames: Vec<(String, String)> = rows
        .iter()
        .filter_map(|(rowid, event)| {
            serde_json::to_string(event)
                .ok()
                .map(|data| (rowid.to_string(), data))
        })
        .collect();
    let resumed = rows.last().map(|(rowid, _)| rowid.to_string());
    (frames, resumed)
}

/// Parse a resume cursor: absent/empty is the live tail (0), otherwise a
/// non-negative integer rowid.
fn parse_cursor(raw: Option<&str>) -> Result<i64, ApiError> {
    match raw.filter(|c| !c.is_empty()) {
        None => Ok(0),
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if n >= 0 => Ok(n),
            _ => Err(ApiError::bad("cursor must be a non-negative integer")),
        },
    }
}

/// MCP/HTTP shared read: cursor-paged tenant events, oldest first. Scope
/// first (403): a grant that cannot read the project learns nothing about
/// its events.
pub async fn read_events(
    state: &AppState,
    access: &Access,
    project: &str,
    query: EventsQuery,
) -> Result<EventPage, ApiError> {
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if access.allows(Scope::ProjectRead, Some(canonical), None) {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this project"))
            }
        },
    )
    .await?;
    let after = parse_cursor(query.cursor.as_deref())?;
    let limit = query.limit.unwrap_or(100).clamp(1, 200);
    let channel = non_empty(query.channel.as_deref());
    let rows =
        db::list_app_events_after(&state.pool, &app.id, channel.as_deref(), after, limit + 1)
            .await
            .map_err(|e| {
                tracing::warn!(error = %format!("{e:#}"), "farol-events: read failed");
                ApiError::internal("internal error")
            })?;
    let has_more = rows.len() as i64 > limit;
    let events: Vec<EventRecord> = rows
        .into_iter()
        .take(limit as usize)
        .map(|(rowid, event)| EventRecord {
            cursor: rowid.to_string(),
            event: serde_json::to_value(&event).unwrap_or(serde_json::Value::Null),
        })
        .collect();
    let next_cursor = has_more
        .then(|| events.last().map(|r| r.cursor.clone()))
        .flatten();
    Ok(EventPage {
        events,
        next_cursor,
    })
}

/// Cursor-paged project event feed (`project:read` on the project): the
/// restart-proof counterpart to `/api/v1/events/stream`. A client that slept
/// past the stream's replay cap pages here instead of drowning the stream,
/// and a client that tracks the last `id:` it saw resumes exactly there.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/events",
    params(
        ("project_id" = String, Path, description = "Project id"),
        EventsQuery
    ),
    responses(
        (status = 200, description = "Oldest-first event page", body = EventPage),
    ),
    security(("grant" = []))
)]
async fn events_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<EventPage>, ApiError> {
    read_events(&state, &access, &project_id, query)
        .await
        .map(Json)
}

/// Live log tail for one project (or one of its targets): the merged
/// ingested-OTel ring plus the fleet's in-memory tail, woken by the existing
/// `log_notify` watch. Every wake resolves a fresh scope and re-checks
/// liveness after the read, so a renamed slug or a deleted project never
/// serves stale bytes; the grant verdict comes last, at the yield boundary.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/logs/stream",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("targetId" = Option<String>, Query, description = "Target id; absent is production")
    ),
    responses(
        (status = 200, description = "Live log tail as server-sent events", content_type = "text/event-stream", body = String),
    ),
    security(("grant" = []))
)]
async fn logs_stream(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(q): Query<LogsStreamQuery>,
    headers: HeaderMap,
) -> Response {
    let target = non_empty(q.target_id.as_deref());
    let app = match crate::service::projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        |access, canonical| {
            if access.allows(Scope::ProjectRead, Some(canonical), target.as_deref()) {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this target"))
            }
        },
    )
    .await
    {
        Ok(app) => app,
        Err(e) => return e.into_response(),
    };
    let project_id = app.id;
    let source = match service::observe::log_source(&state, &project_id, target.as_deref()).await {
        Ok(source) => source,
        Err(e) => return e.into_response(),
    };
    let Some(token) = super::farol::bearer(&headers).map(str::to_string) else {
        return unauthorized();
    };
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, anyhow::Error>>(16);
    crate::telemetry::stats::sse_enter("farol-logs");
    let mut notify = state.log_notify.subscribe();
    // Mark seen so snapshots that predate the subscription don't replay.
    let _ = notify.borrow_and_update();
    let yield_gate = YieldGate {
        pool: state.pool.clone(),
        token: token.clone(),
        project_id: source.scope.app_id.clone(),
        target_id: target.clone(),
        scope: "farol-logs",
    };
    tokio::spawn(async move {
        let mut machine = StreamMachine::new();
        loop {
            let gated_outcome = match tokio::time::timeout(
                SNAPSHOT_TIMEOUT,
                gated_log_frame(&state, &project_id, target.as_deref(), &token),
            )
            .await
            {
                Ok(Gated::Frame { data, id: _ }) => Ok(StreamEvent::Snapshot(Some(data))),
                Ok(Gated::Hold) => Ok(StreamEvent::PollFailed("snapshot withheld")),
                Ok(Gated::Revoked) => Err("grant revoked, expired, or no longer admitted"),
                Ok(Gated::Gone) => Err("project or target no longer exists"),
                Err(_) => Ok(StreamEvent::PollFailed("timed out")),
            };
            let event = match gated_outcome {
                Ok(event) => event,
                Err(msg) => {
                    let _ = tx
                        .send(Err(anyhow::anyhow!(
                            "farol-logs: {msg}; reopening re-checks"
                        )))
                        .await;
                    break;
                }
            };
            let (next, step) = machine.on(event, Instant::now(), SNAPSHOT_TIMEOUT, STALL_BUDGET);
            machine = next;
            if let Some((failures, kind)) = step.warn {
                tracing::warn!(
                    scope = "farol-logs",
                    failures,
                    kind,
                    "logs stream produced no frame"
                );
            }
            if let Some(data) = step.frame {
                if tx.send(Ok(Event::default().data(data))).await.is_err() {
                    break;
                }
            }
            if let Some(error) = step.end {
                let _ = tx.send(Err(error)).await;
                break;
            }
            if machine.ended() {
                break;
            }
            // Wake on new ingested logs, on a 30 s heartbeat cadence, or stop
            // promptly when the client leaves.
            tokio::select! {
                _ = notify.changed() => {}
                () = tokio::time::sleep(Duration::from_secs(30)) => {}
                () = tx.closed() => break,
            }
        }
        crate::telemetry::stats::sse_exit("farol-logs");
    });
    Sse::new(yield_checked_stream(rx, yield_gate))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn gated_log_frame(
    state: &AppState,
    project_id: &str,
    target_id: Option<&str>,
    token: &str,
) -> Gated {
    // Fresh scope on every wake: the fleet key follows renames, and a
    // deleted project or a target that changed owners resolves as gone
    // instead of serving the slug key's stale tail.
    let source = match service::observe::log_source(state, project_id, target_id).await {
        Ok(source) => source,
        Err(ApiError::NotFound(_)) => return Gated::Gone,
        Err(_) => return Gated::Hold,
    };
    let lines = source.lines(state).await;
    // Still live after the read? A delete/recreate inside the window must
    // discard the frame, never deliver a successor's bytes.
    match scope_liveness(
        &state.pool,
        &source.scope.app_id,
        &source.scope.environment_id,
    )
    .await
    {
        Some(Liveness::Live) => {}
        Some(Liveness::Gone) => return Gated::Gone,
        None => return Gated::Hold,
    }
    let snapshot = match serde_json::to_string(&lines) {
        Ok(data) => Some(data),
        Err(e) => {
            tracing::warn!(error = %e, "farol-logs: dropping unserializable snapshot");
            None
        }
    };
    // Yield boundary, as in the poll loop: no awaits between this verdict
    // and the send.
    match (
        snapshot,
        gate(
            &state.pool,
            token,
            Scope::ProjectRead,
            source.scope.app_id.as_str(),
            target_id,
        )
        .await,
    ) {
        (Some(data), Gate::Open) => Gated::Frame { data, id: None },
        (_, Gate::Revoked) => Gated::Revoked,
        _ => Gated::Hold,
    }
}

/// One deployment attempt's row as it runs: the distinct path for following
/// a single build. The row is looked up scoped by the path's project (a
/// foreign deployment reads as 404), and the grant must clear
/// `project:read` on the deployment's own target — so a target-scoped grant
/// follows only its target's attempts, never production's.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/deployments/{deployment_id}/stream",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Deployment attempt id")
    ),
    responses(
        (status = 200, description = "One deployment attempt as it runs, as server-sent events", content_type = "text/event-stream", body = String),
    ),
    security(("grant" = []))
)]
pub async fn deployment_stream(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, deployment_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let app = match crate::service::projects::resolve_project(&state.pool, project_id.trim()).await
    {
        Ok(app) => app,
        Err(e) => return e.into_response(),
    };
    let deploy = match db::get_deploy(&state.pool, &app.id, &deployment_id).await {
        Ok(Some(deploy)) => deploy,
        Ok(None) => return ApiError::not_found("deployment not found").into_response(),
        Err(e) => return ApiError::internal(e.to_string()).into_response(),
    };
    if !access.allows(
        Scope::ProjectRead,
        Some(app.id.as_str()),
        deploy.environment_id.as_deref(),
    ) {
        return ApiError::forbidden("grant does not allow this deployment").into_response();
    }
    let Some(token) = super::farol::bearer(&headers).map(str::to_string) else {
        return unauthorized();
    };
    let pool = state.pool.clone();
    let app_id = app.id.clone();
    let yield_token = token.clone();
    let yield_target = deploy.environment_id.clone();
    let yield_app = app_id.clone();
    spawn_poll_stream(
        "farol-deployment",
        Duration::from_secs(2),
        move || {
            let pool = pool.clone();
            let token = token.clone();
            let app_id = app_id.clone();
            let deployment_id = deployment_id.clone();
            async move {
                // The row carries its own target; re-resolve it per tick so the
                // allows check always names the deployment's target.
                let deploy = match db::get_deploy(&pool, &app_id, &deployment_id).await {
                    Ok(Some(deploy)) => deploy,
                    Ok(None) => return Gated::Gone,
                    Err(_) => return Gated::Hold,
                };
                let snapshot = serde_json::to_string(&deploy).ok();
                match (
                    snapshot,
                    gate(
                        &pool,
                        &token,
                        Scope::ProjectRead,
                        &app_id,
                        deploy.environment_id.as_deref(),
                    )
                    .await,
                ) {
                    (Some(json), Gate::Open) => Gated::Frame {
                        data: json,
                        id: None,
                    },
                    (_, Gate::Revoked) => Gated::Revoked,
                    _ => Gated::Hold,
                }
            }
        },
        YieldGate {
            pool: state.pool.clone(),
            token: yield_token,
            project_id: yield_app,
            target_id: yield_target,
            scope: "farol-deployment",
        },
        Vec::new(),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    use crate::authority::Resource;

    struct GrantFixture {
        id: String,
        bearer: String,
    }

    impl GrantFixture {
        async fn issue(pool: &sqlx::SqlitePool, scopes: Vec<Scope>, resource: Resource) -> Self {
            let principal_id = crate::authority::new_principal_id();
            crate::authority::create_principal(pool, &principal_id, "operator", "test")
                .await
                .expect("seed principal");
            let (meta, bearer) = crate::authority::create_grant(
                pool,
                &crate::authority::NewGrant {
                    principal_id,
                    label: "test".to_string(),
                    scopes,
                    resource,
                    expires_at: None,
                },
            )
            .await
            .expect("seed grant");
            Self {
                id: meta.id,
                bearer,
            }
        }

        async fn revoke(&self, pool: &sqlx::SqlitePool) {
            assert!(
                crate::authority::revoke_grant(pool, &self.id)
                    .await
                    .expect("revoke grant"),
                "the seeded grant is live until this test revokes it"
            );
        }

        fn authed(&self, uri: &str) -> Request<Body> {
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", format!("Bearer {}", self.bearer))
                .body(Body::empty())
                .expect("request")
        }
    }

    /// The real combined router: the parent's grant middleware manages the
    /// `Extension<Access>`, so these tests exercise the production auth path.
    fn combined(state: &AppState) -> axum::Router {
        super::super::farol::router(state, Default::default()).with_state(state.clone())
    }

    async fn status(router: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
        let res = router.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let content_type = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        (status, content_type)
    }

    fn plain(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    async fn seed_env(
        pool: &sqlx::SqlitePool,
        app: &crate::models::App,
    ) -> crate::models::Environment {
        let cfg = crate::config::config_for_tests();
        db::create_environment(
            pool,
            &cfg,
            db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "preview",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feat",
                created_by: "test",
                listen: 30012,
                internal: 30013,
            },
        )
        .await
        .expect("seed environment")
    }

    #[tokio::test]
    async fn streams_reject_missing_bearer() {
        let harness = crate::api::tests::Harness::new().await;
        let router = combined(&harness.state);
        for uri in [
            "/api/v1/events/stream?project_id=x",
            "/api/v1/projects/x/logs/stream",
            "/api/v1/projects/x/deployments/d/stream",
        ] {
            assert_eq!(
                status(&router, plain(uri)).await.0,
                StatusCode::UNAUTHORIZED,
                "{uri} without a bearer is refused before any lookup"
            );
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn events_stream_requires_project_selector() {
        let harness = crate::api::tests::Harness::new().await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let router = combined(&harness.state);
        // Missing entirely …
        assert_eq!(
            status(&router, grant.authed("/api/v1/events/stream"))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        // … and blank both refuse before any project lookup.
        assert_eq!(
            status(
                &router,
                grant.authed("/api/v1/events/stream?project_id=%20")
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn revoked_grant_opens_nothing() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-revoked").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        let uri = format!("/api/v1/events/stream?project_id={}", app.id);
        let (code, content_type) = status(&router, grant.authed(&uri)).await;
        assert_eq!(code, StatusCode::OK, "a live grant opens the stream");
        assert_eq!(content_type, "text/event-stream", "the open stream is SSE");
        grant.revoke(&harness.state.pool).await;
        // A revoked bearer opens nothing new …
        assert_eq!(
            status(&router, grant.authed(&uri)).await.0,
            StatusCode::UNAUTHORIZED,
            "a revoked bearer is refused at open"
        );
        // … and the already-open stream stops on its next tick.
        assert!(
            matches!(
                gate(
                    &harness.state.pool,
                    &grant.bearer,
                    Scope::ProjectRead,
                    &app.id,
                    None
                )
                .await,
                Gate::Revoked
            ),
            "the per-tick re-check reports the revoked grant so the loop ends delivery"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn project_grant_cannot_read_another_project() {
        let harness = crate::api::tests::Harness::new().await;
        let own = harness.seed_app("farol-own").await;
        let other = harness.seed_app("farol-other").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: own.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        // Scope is checked before existence: a foreign project never reaches
        // the lookup.
        for uri in [
            format!("/api/v1/events/stream?project_id={}", other.id),
            format!("/api/v1/projects/{}/logs/stream", other.id),
            "/api/v1/events/stream?project_id=no-such-project".to_string(),
        ] {
            assert_eq!(
                status(&router, grant.authed(&uri)).await.0,
                StatusCode::FORBIDDEN,
                "{uri} stays inside the grant's project"
            );
        }
        // An instance grant passes scope, so an unknown project 404s.
        let admin = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::InstanceAdmin],
            Resource::Instance,
        )
        .await;
        assert_eq!(
            status(
                &router,
                admin.authed("/api/v1/events/stream?project_id=no-such-project")
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn target_grant_cannot_read_project_events_or_foreign_targets() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-target").await;
        let env = seed_env(&harness.state.pool, &app).await;
        let prod_deploy = db::queue_deploy(
            &harness.state.pool,
            &app.id,
            None,
            crate::models::DeployIntent::Rollback,
            "abc1234",
            None,
        )
        .await
        .expect("seed production deploy");
        let env_deploy = db::queue_deploy(
            &harness.state.pool,
            &app.id,
            Some(&env.id),
            crate::models::DeployIntent::Redeploy,
            "def5678",
            None,
        )
        .await
        .expect("seed target deploy");
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Target {
                project_id: app.id.clone(),
                target_id: env.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        // The event feed is project-wide: a target grant never reads it, with
        // or without a target selector.
        assert_eq!(
            status(
                &router,
                grant.authed(&format!("/api/v1/events/stream?project_id={}", app.id))
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "a target grant cannot read the project-wide event feed"
        );
        // Production logs and deployments are outside its target.
        assert_eq!(
            status(
                &router,
                grant.authed(&format!("/api/v1/projects/{}/logs/stream", app.id))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/deployments/{prod_deploy}/stream",
                    app.id
                ))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        // Its own target streams open …
        let (code, content_type) = status(
            &router,
            grant.authed(&format!(
                "/api/v1/projects/{}/logs/stream?target_id={}",
                app.id, env.id
            )),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(content_type, "text/event-stream");
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/deployments/{env_deploy}/stream",
                    app.id
                ))
            )
            .await
            .0,
            StatusCode::OK
        );
        // … while a sibling target stays forbidden.
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/logs/stream?target_id=other-target",
                    app.id
                ))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        grant.revoke(&harness.state.pool).await;
        harness.finish().await;
    }

    #[tokio::test]
    async fn deployment_stream_scopes_to_its_own_project() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-deploy").await;
        let other = harness.seed_app("farol-deploy-other").await;
        let deploy_id = db::queue_deploy(
            &harness.state.pool,
            &app.id,
            None,
            crate::models::DeployIntent::Rollback,
            "abc1234",
            None,
        )
        .await
        .expect("seed deploy");
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/deployments/{deploy_id}/stream",
                    app.id
                ))
            )
            .await
            .0,
            StatusCode::OK,
            "a project grant follows its own deployment"
        );
        // Same deployment id under another project's path is a 404: the
        // lookup binds the path's project, so no cross-project oracle.
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/deployments/{deploy_id}/stream",
                    other.id
                ))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(
                &router,
                grant.authed(&format!(
                    "/api/v1/projects/{}/deployments/nope/stream",
                    app.id
                ))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        grant.revoke(&harness.state.pool).await;
        harness.finish().await;
    }

    #[tokio::test]
    async fn reserved_control_slug_has_no_project() {
        // Nothing serves the retired control fleet anymore: `_control` is a
        // reserved slug with no `app` row, so every stream answers 404
        // through the normal project lookup, not a special case.
        let harness = crate::api::tests::Harness::new().await;
        let admin = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::InstanceAdmin],
            Resource::Instance,
        )
        .await;
        let router = combined(&harness.state);
        let slug = crate::fleet::control::SLUG;
        for uri in [
            format!("/api/v1/events/stream?project_id={slug}"),
            format!("/api/v1/projects/{slug}/logs/stream"),
            format!("/api/v1/projects/{slug}/deployments/d/stream"),
        ] {
            assert_eq!(
                status(&router, admin.authed(&uri)).await.0,
                StatusCode::NOT_FOUND,
                "{uri} has no project"
            );
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn slug_reuse_does_not_resurrect_scope() {
        let harness = crate::api::tests::Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("farol-reuse").await;
        let env = seed_env(pool, &app).await;
        assert!(matches!(
            scope_liveness(pool, &app.id, "").await,
            Some(Liveness::Live)
        ));
        assert!(matches!(
            scope_liveness(pool, &app.id, &env.id).await,
            Some(Liveness::Live)
        ));
        // A torn-down target resolves as gone, never as its successor.
        db::delete_environment_row(pool, &env.id)
            .await
            .expect("delete env");
        assert!(matches!(
            scope_liveness(pool, &app.id, &env.id).await,
            Some(Liveness::Gone)
        ));
        db::delete_app(pool, &app.id).await.expect("delete app");
        assert!(matches!(
            scope_liveness(pool, &app.id, "").await,
            Some(Liveness::Gone)
        ));
        // Same slug, new immutable id: the old scope stays gone while the
        // new one lives — per-tick log reads can tell them apart.
        let again = harness.seed_app("farol-reuse").await;
        assert_ne!(again.id, app.id);
        assert!(matches!(
            scope_liveness(pool, &app.id, "").await,
            Some(Liveness::Gone)
        ));
        assert!(matches!(
            scope_liveness(pool, &again.id, "").await,
            Some(Liveness::Live)
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn revoked_stream_delivers_no_further_frames() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-frames").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        let uri = format!("/api/v1/events/stream?project_id={}", app.id);
        let res = router
            .clone()
            .oneshot(grant.authed(&uri))
            .await
            .expect("response");
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        // The loop emits the current snapshot at once: wait for a data
        // frame, skipping keep-alive comments.
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !buf.windows(10).any(|w| w == b"\"channels\"") {
                match body.frame().await {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            buf.extend_from_slice(&data);
                        }
                    }
                    Some(Err(_)) | None => break,
                }
            }
        })
        .await
        .expect("first data frame arrives");
        assert!(
            buf.windows(10).any(|w| w == b"\"channels\""),
            "the open stream delivers event bytes"
        );
        grant.revoke(&harness.state.pool).await;
        // The next tick re-gates at the yield boundary and ends the stream:
        // keep-alive comments may pass, but no `data:` frame may follow.
        let leaked = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match body.frame().await {
                    Some(Err(_)) | None => break false,
                    Some(Ok(frame)) => {
                        let data = frame.into_data().unwrap_or_default();
                        if data.windows(5).any(|w| w == b"data:") {
                            break true;
                        }
                    }
                }
            }
        })
        .await
        .expect("the stream settles after revocation");
        assert!(!leaked, "no data frame is delivered after revocation");
        harness.finish().await;
    }

    fn test_gate(
        pool: &sqlx::SqlitePool,
        bearer: &str,
        project_id: &str,
        target_id: Option<&str>,
    ) -> YieldGate {
        YieldGate {
            pool: pool.clone(),
            token: bearer.to_string(),
            project_id: project_id.to_string(),
            target_id: target_id.map(str::to_string),
            scope: "test",
        }
    }

    /// A frame buffered before revocation must not leave once the body is
    /// first polled: the yield wrapper discards it and ends the stream.
    /// No ticks, no sleeps — the backlog is queued directly.
    #[tokio::test]
    async fn yield_wrapper_discards_revoked_backlog() {
        use futures::StreamExt as _;
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-yield").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Live bearer: the queued frame passes through untouched.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.send(Ok(Event::default().data("{\"marker\":\"live\"}")))
            .await
            .expect("queue frame");
        drop(tx);
        let mut live = yield_checked_stream(
            rx,
            test_gate(&harness.state.pool, &grant.bearer, &app.id, None),
        );
        assert!(
            matches!(live.next().await, Some(Ok(_))),
            "a live grant yields the queued frame"
        );
        // Revoked before first poll: the same queued bytes never leave.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.send(Ok(Event::default().data("{\"marker\":\"revoked\"}")))
            .await
            .expect("queue frame");
        drop(tx);
        grant.revoke(&harness.state.pool).await;
        let mut dead = yield_checked_stream(
            rx,
            test_gate(&harness.state.pool, &grant.bearer, &app.id, None),
        );
        assert!(
            dead.next().await.is_none(),
            "a revoked bearer discards the buffered frame and ends the stream"
        );
        // Producer terminal errors pass through ungated: the stream is
        // ending anyway, and the grant is already dead here.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.send(Err(anyhow::anyhow!("upstream terminal")))
            .await
            .expect("queue error");
        drop(tx);
        let mut ended = yield_checked_stream(
            rx,
            test_gate(&harness.state.pool, &grant.bearer, &app.id, None),
        );
        assert!(
            matches!(ended.next().await, Some(Err(_))),
            "producer terminal errors pass through even for a dead grant"
        );
        harness.finish().await;
    }

    fn event_row(id: &str, channel: &str, name: &str) -> (i64, crate::models::AppEvent) {
        (
            id.parse().expect("numeric rowid"),
            crate::models::AppEvent {
                id: format!("evt-{id}"),
                app_id: "app".into(),
                channel: channel.into(),
                event: name.into(),
                description: String::new(),
                icon: String::new(),
                tags: "{}".into(),
                user_id: String::new(),
                ts: "2026-12-09T07:42:00Z".into(),
            },
        )
    }

    #[test]
    fn replay_frames_carry_ids_in_rowid_order() {
        let rows = vec![
            event_row("7", "ops", "first"),
            event_row("9", "ops", "second"),
        ];
        let (frames, resumed) = replay_frames(&rows);
        assert_eq!(frames.len(), 2, "one replay frame per missed row");
        assert_eq!(resumed.as_deref(), Some("9"));
        assert_eq!(frames[0].0, "7", "first frame carries the first rowid");
        assert!(
            frames[0].1.contains("\"event\":\"first\""),
            "first frame carries the first row, got {}",
            frames[0].1
        );
        assert_eq!(frames[1].0, "9", "second frame carries the second rowid");
        assert!(
            frames[1].1.contains("\"event\":\"second\""),
            "second frame carries the second row, got {}",
            frames[1].1
        );
        let no_rows: &[(i64, crate::models::AppEvent)] = &[];
        let (empty, none) = replay_frames(no_rows);
        assert!(empty.is_empty() && none.is_none());
    }

    #[test]
    fn parse_cursor_accepts_empty_and_refuses_junk() {
        assert_eq!(parse_cursor(None).expect("absent"), 0);
        assert_eq!(parse_cursor(Some("")).expect("empty"), 0);
        assert_eq!(parse_cursor(Some("42")).expect("rowid"), 42);
        assert!(parse_cursor(Some("bogus")).is_err());
        assert!(parse_cursor(Some("-1")).is_err());
    }

    async fn seed_events(pool: &sqlx::SqlitePool, app: &crate::models::App) {
        for (i, name) in ["first", "second", "third"].iter().enumerate() {
            db::insert_app_event(
                pool,
                &format!("evt-{i}"),
                &app.id,
                "ops",
                name,
                "",
                "",
                "{}",
                "",
                &format!("2026-12-09T07:4{i}:00Z"),
            )
            .await
            .expect("seed event");
        }
    }

    async fn get_json(
        router: &axum::Router,
        req: Request<Body>,
    ) -> (StatusCode, serde_json::Value) {
        let res = router.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    #[tokio::test]
    async fn events_rest_pages_oldest_first_by_cursor() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-events-rest").await;
        seed_events(&harness.state.pool, &app).await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let router = combined(&harness.state);
        let base = format!("/api/v1/projects/{}/events", app.id);

        // Bad cursors refuse before any read.
        assert_eq!(
            get_json(&router, grant.authed(&format!("{base}?cursor=bogus")))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        // Unknown projects 404 for a grant that passes scope.
        assert_eq!(
            get_json(&router, grant.authed("/api/v1/projects/no-such/events"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );

        // First page: the two oldest rows plus the next cursor.
        let (code, page) = get_json(&router, grant.authed(&format!("{base}?limit=2"))).await;
        assert_eq!(code, StatusCode::OK);
        let names: Vec<String> = page
            .get("events")
            .and_then(|v| v.as_array())
            .expect("events array")
            .iter()
            .map(|e| {
                e.get("event")
                    .and_then(|v| v.get("event"))
                    .and_then(|v| v.as_str())
                    .expect("event name")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["first".to_string(), "second".to_string()]);
        let next = page
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .expect("next cursor")
            .to_string();

        // Second page resumes after the cursor: only the last row, no cursor.
        let (code, tail) = get_json(&router, grant.authed(&format!("{base}?cursor={next}"))).await;
        assert_eq!(code, StatusCode::OK);
        let names: Vec<String> = tail
            .get("events")
            .and_then(|v| v.as_array())
            .expect("events array")
            .iter()
            .map(|e| {
                e.get("event")
                    .and_then(|v| v.get("event"))
                    .and_then(|v| v.as_str())
                    .expect("event name")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["third".to_string()]);
        assert!(
            tail.get("nextCursor").is_none(),
            "the last page carries no next cursor"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn events_rest_and_stream_share_scope_before_existence() {
        let harness = crate::api::tests::Harness::new().await;
        let own = harness.seed_app("farol-events-own").await;
        let other = harness.seed_app("farol-events-other").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: own.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        // No bearer is 401 on the REST feed too.
        assert_eq!(
            get_json(
                &router,
                plain(&format!("/api/v1/projects/{}/events", own.id))
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        // A foreign project is 403 before any existence check.
        for uri in [
            format!("/api/v1/projects/{}/events", other.id),
            "/api/v1/events/stream?project_id=no-such-project".to_string(),
        ] {
            assert_eq!(
                status(&router, grant.authed(&uri)).await.0,
                StatusCode::FORBIDDEN,
                "{uri} stays inside the grant's project"
            );
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn events_stream_rejects_bad_resume_cursors() {
        let harness = crate::api::tests::Harness::new().await;
        let app = harness.seed_app("farol-events-cursor").await;
        let grant = GrantFixture::issue(
            &harness.state.pool,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let router = combined(&harness.state);
        let uri = format!("/api/v1/events/stream?project_id={}&cursor=bogus", app.id);
        assert_eq!(
            status(&router, grant.authed(&uri)).await.0,
            StatusCode::BAD_REQUEST,
            "a junk ?cursor= refuses instead of replaying from zero"
        );
        // `Last-Event-ID` fills the same role when the query param is absent:
        // junk there refuses the same way.
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/events/stream?project_id={}", app.id))
            .header("authorization", format!("Bearer {}", grant.bearer))
            .header("last-event-id", "bogus")
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            status(&router, req).await.0,
            StatusCode::BAD_REQUEST,
            "a junk Last-Event-ID refuses instead of replaying from zero"
        );
        harness.finish().await;
    }
}
