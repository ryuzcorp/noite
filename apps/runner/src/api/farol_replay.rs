//! Typed v2 Replay reads and run lifecycle (Farol stack spec §7, §10).
//!
//! Thin adapters over [`crate::replay_scenario::service`], the same shared
//! callbacks the MCP tools call, so HTTP and MCP cannot disagree. Payloads
//! are dedicated DTOs; fixtures, bodies, and secrets never cross this
//! boundary in either direction.
//!
//! The one public route is `GET /api/v1/replay-links/{token}`: a report-link
//! bearer resolves to its redacted diff with no grant, so sticky PR
//! comments and agent handoffs work without runner credentials. It lives in
//! [`public_router`] (merged past the grant middleware, like pairing) while
//! everything else stays behind scoped grants.

use axum::{
    extract::{Extension, Path, Query, State},
    routing::{delete, get, post},
    Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::replay_scenario::diff::{StepDiff, TableDiff};
use crate::replay_scenario::service::{self, DiffView, ReportLink, RunSummary, SchemaDump};
use crate::AppState;

/// v2 route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/replays", post(start_run_handler))
        .farol_route("/replays/{replay_id}", get(run_status_handler))
        .farol_route("/replays/{replay_id}/diff", get(run_diff_handler))
        .farol_route("/replays/{replay_id}/cancel", post(cancel_run_handler))
        .farol_route("/replays/{replay_id}/links", post(issue_link_handler))
        .farol_route(
            "/replays/{replay_id}/links/{link_id}",
            delete(revoke_link_handler),
        )
        .farol_route("/projects/{project_id}/d1/schema", get(dump_schema_handler))
        .farol_route("/replays/{replay_id}/display", get(display_handler))
}

/// Public route table: report-link bearers only, no grant. Merged past the
/// grant middleware so readers without runner credentials can open a
/// linked diff.
pub fn public_router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new().farol_route("/replay-links/{token}", get(link_diff_handler))
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        start_run_handler,
        run_status_handler,
        run_diff_handler,
        cancel_run_handler,
        issue_link_handler,
        revoke_link_handler,
        dump_schema_handler,
        link_diff_handler,
        display_handler
    ),
    components(schemas(
        service::StartRunBody,
        service::StartRunResult,
        RunSummary,
        service::SideErrorView,
        DiffView,
        ReportLink,
        SchemaDump,
        service::IssueLinkBody,
        StepDiff,
        TableDiff,
        ReplayDisplay,
        StubView,
        DisplayBanner,
        SideEffectSummary,
        SideEffectCall
    ))
)]
pub(super) struct ReplayApi;

#[utoipa::path(
    post,
    path = "/api/v1/replays",
    request_body = service::StartRunBody,
    responses((status = 200, description = "Queued replay run", body = service::StartRunResult)),
    security(("grant" = []))
)]
async fn start_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<service::StartRunBody>,
) -> Result<Json<service::StartRunResult>, ApiError> {
    service::start_run(&state, &access, body).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/replays/{replay_id}",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Run lifecycle and pins", body = RunSummary)),
    security(("grant" = []))
)]
async fn run_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<RunSummary>, ApiError> {
    service::run_status(&state, &access, &replay_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/replays/{replay_id}/diff",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Immutable redacted diff", body = DiffView)),
    security(("grant" = []))
)]
async fn run_diff_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<DiffView>, ApiError> {
    service::run_diff(&state, &access, &replay_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/replays/{replay_id}/cancel",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Whether the run moved to cancelled")),
    security(("grant" = []))
)]
async fn cancel_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cancelled = service::cancel_run(&state, &access, &replay_id).await?;
    Ok(Json(serde_json::json!({ "cancelled": cancelled })))
}

#[utoipa::path(
    post,
    path = "/api/v1/replays/{replay_id}/links",
    params(("replay_id" = String, Path, description = "Replay run id")),
    request_body = service::IssueLinkBody,
    responses((status = 200, description = "Revocable report link", body = ReportLink)),
    security(("grant" = []))
)]
async fn issue_link_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
    Json(body): Json<service::IssueLinkBody>,
) -> Result<Json<ReportLink>, ApiError> {
    service::issue_link(&state, &access, &replay_id, body.ttl_hours)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/replays/{replay_id}/links/{link_id}",
    params(
        ("replay_id" = String, Path, description = "Replay run id"),
        ("link_id" = String, Path, description = "Report link id")
    ),
    responses((status = 200, description = "Whether the link revoked")),
    security(("grant" = []))
)]
async fn revoke_link_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((replay_id, link_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let revoked = service::revoke_link(&state, &access, &replay_id, &link_id).await?;
    Ok(Json(serde_json::json!({ "revoked": revoked })))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/d1/schema",
    params(
        ("project_id" = String, Path, description = "Project id"),
        service::SchemaQuery
    ),
    responses((status = 200, description = "Live DDL plus applied migrations, no rows", body = SchemaDump)),
    security(("grant" = []))
)]
async fn dump_schema_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<service::SchemaQuery>,
) -> Result<Json<SchemaDump>, ApiError> {
    let database = query.database.unwrap_or_else(|| "DB".to_string());
    service::dump_schema(&state, &access, &project_id, &database)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/replay-links/{token}",
    params(("token" = String, Path, description = "Report link bearer")),
    responses((status = 200, description = "Immutable redacted diff for the linked report", body = DiffView))
)]
async fn link_diff_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<DiffView>, ApiError> {
    service::diff_by_token(&state, &token).await.map(Json)
}

// v2.1 display arms (stack spec §7.2): stubs, banners, and side-effect diffs.
//
// Display only: every function here reads immutable run/report rows and
// returns owned DTOs. Nothing in this section writes to any store, starts a
// fleet, applies a migration, or posts anywhere — side-effect diffs are
// *listed*, never applied, and `applied` is always false by construction.
// Execution (`replay_scenario::{run, service::drive}`) is untouched.

/// One declared outbound stub as the display renders it: method + match URL
/// from the scenario's `stubs:` block (parsed, never executed here).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StubView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub method: String,
    pub url: String,
}

/// One display banner. Kinds are closed: `missing-fixture` (the scenario
/// references fixture bindings the run stored no seed for),
/// `degraded-edge` (truncated diffs, missing artifacts, errored run, or an
/// unparseable stored scenario), and `reviewed-against-prod` (an Observe-mode
/// summary retained after artifact expiry: re-run before acting on it).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DisplayBanner {
    /// `missing-fixture` | `degraded-edge` | `reviewed-against-prod`.
    pub kind: String,
    pub message: String,
}

/// One recorded side-effect call: what the app under test *would have*
/// written (D1 row write, R2/object write) on one side of the comparison.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SideEffectCall {
    /// `base` | `head`.
    pub side: String,
    /// `d1-write` | `r2-put` | `object-write`.
    pub op: String,
    /// Table/binding or bucket/key the write targeted.
    pub target: String,
}

/// The side-effect diff: base-vs-head recorded calls, listed and capped.
/// `applied` is always false — the display layer never applies anything.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SideEffectSummary {
    /// Whether the executor recorded side-effect calls for this run. False
    /// until the stub proxy lands: old runs show empty lists, honestly.
    pub recorded: bool,
    pub applied: bool,
    pub added: Vec<SideEffectCall>,
    pub removed: Vec<SideEffectCall>,
    pub unchanged: usize,
}

/// The v2.1 display document: lifecycle + banners + stubs + side effects.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReplayDisplay {
    pub replay_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<bool>,
    /// `run` (fresh execution from pinned SHAs) or `observe` (retained
    /// summary after artifact expiry: diffs as recorded, not re-executable).
    pub mode: String,
    pub reviewed_against_prod: bool,
    pub banners: Vec<DisplayBanner>,
    pub stubs: Vec<StubView>,
    pub truncated: bool,
    pub side_effects: SideEffectSummary,
}

/// Diff two recorded call multisets: added/removed hold capped detail, the
/// counts are exact. Pure: inputs are borrowed, the summary is owned, and
/// nothing is applied — `applied` is always false by construction.
pub fn summarize_side_effects(
    base_calls: &[SideEffectCall],
    head_calls: &[SideEffectCall],
) -> SideEffectSummary {
    use std::collections::BTreeMap;
    const MAX_RECORDED: usize = 50;
    let key = |call: &SideEffectCall| format!("{}\0{}", call.op, call.target);
    let mut base_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut base_example: BTreeMap<String, &SideEffectCall> = BTreeMap::new();
    for call in base_calls {
        *base_counts.entry(key(call)).or_default() += 1;
        base_example.entry(key(call)).or_insert(call);
    }
    let mut head_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut head_example: BTreeMap<String, &SideEffectCall> = BTreeMap::new();
    for call in head_calls {
        *head_counts.entry(key(call)).or_default() += 1;
        head_example.entry(key(call)).or_insert(call);
    }
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut unchanged = 0;
    let mut keys: Vec<&String> = base_counts.keys().chain(head_counts.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        let base = base_counts.get(key).copied().unwrap_or(0);
        let head = head_counts.get(key).copied().unwrap_or(0);
        unchanged += base.min(head);
        if head > base && added.len() < MAX_RECORDED {
            if let Some(example) = head_example.get(key) {
                added.push(SideEffectCall {
                    side: "head".to_string(),
                    op: example.op.clone(),
                    target: example.target.clone(),
                });
            }
        }
        if base > head && removed.len() < MAX_RECORDED {
            if let Some(example) = base_example.get(key) {
                removed.push(SideEffectCall {
                    side: "base".to_string(),
                    op: example.op.clone(),
                    target: example.target.clone(),
                });
            }
        }
    }
    SideEffectSummary {
        recorded: !(base_calls.is_empty() && head_calls.is_empty()),
        applied: false,
        added,
        removed,
        unchanged,
    }
}

/// Render the display document from immutable inputs. Reads only: the
/// summary, the optional diff, and the stored scenario/fixture texts.
pub fn render_display(
    summary: &RunSummary,
    diff: Option<&DiffView>,
    scenario_text: &str,
    fixtures_text: &str,
) -> ReplayDisplay {
    let mut banners = Vec::new();
    let mut stubs = Vec::new();
    match crate::replay_scenario::scenario::Scenario::parse_yaml(scenario_text) {
        Ok(scenario) => {
            for stub in &scenario.stubs {
                stubs.push(StubView {
                    name: stub.name.clone(),
                    method: stub.method.clone(),
                    url: stub.url.clone(),
                });
            }
            if !scenario.fixture.d1.is_empty() {
                let stored: serde_json::Value =
                    serde_json::from_str(fixtures_text).unwrap_or(serde_json::Value::Null);
                let missing: Vec<&String> = scenario
                    .fixture
                    .d1
                    .keys()
                    .filter(|binding| stored.get(binding.as_str()).is_none())
                    .collect();
                if !missing.is_empty() {
                    let names: Vec<&str> = missing.iter().map(|s| s.as_str()).collect();
                    banners.push(DisplayBanner {
                        kind: "missing-fixture".to_string(),
                        message: format!(
                            "scenario references fixture binding(s) with no stored seed: {}; \
                             assertion tables for these bindings compare empty state",
                            names.join(", ")
                        ),
                    });
                }
            }
        }
        Err(e) => banners.push(DisplayBanner {
            kind: "degraded-edge".to_string(),
            message: format!(
                "stored scenario does not parse ({e}); stubs and fixture coverage unknown"
            ),
        }),
    }
    let mut truncated = false;
    let (verdict, matched) = match diff {
        Some(view) => {
            truncated = view.truncated || view.schemas_truncated;
            if truncated {
                banners.push(DisplayBanner {
                    kind: "degraded-edge".to_string(),
                    message: "diff detail hit a recording cap; verdicts come from full data, shown rows do not".to_string(),
                });
            }
            (Some(view.verdict.clone()), Some(view.matched))
        }
        None => (None, None),
    };
    if summary.side_error.is_some() {
        banners.push(DisplayBanner {
            kind: "degraded-edge".to_string(),
            message:
                "run errored: the failing side and stage are named in the status, not in a diff"
                    .to_string(),
        });
    }
    // Observe mode: a retained summary whose artifacts are gone cannot be
    // re-executed — the diffs are as recorded. Anything else is a live run.
    let verdict_present = verdict.is_some();
    let artifacts_gone = summary.base_artifact.is_none() && summary.head_artifact.is_none();
    let mode = if verdict_present && artifacts_gone {
        "observe"
    } else {
        "run"
    };
    let fixtures_empty = fixtures_text.trim().is_empty() || fixtures_text.trim() == "{}";
    let reviewed_against_prod = mode == "observe" && !fixtures_empty;
    if reviewed_against_prod {
        banners.push(DisplayBanner {
            kind: "reviewed-against-prod".to_string(),
            message: "retained summary only: its fixtures may derive from production data — re-run against current SHAs before acting on it".to_string(),
        });
    }
    ReplayDisplay {
        replay_id: summary.replay_id.clone(),
        status: summary.status.clone(),
        verdict,
        matched,
        mode: mode.to_string(),
        reviewed_against_prod,
        banners,
        stubs,
        truncated,
        // The executor records no side-effect calls yet (the stub proxy
        // lands with execution): the empty case flows through the same
        // differ, honestly marked unrecorded.
        side_effects: summarize_side_effects(&[], &[]),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/replays/{replay_id}/display",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "v2.1 display document: banners, stubs, side-effect diffs", body = ReplayDisplay))
)]
async fn display_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<ReplayDisplay>, ApiError> {
    let summary = service::run_status(&state, &access, replay_id.trim()).await?;
    let store = crate::replay_scenario::store::ReplayStore::new(state.pool.clone());
    let row = store
        .get_run(replay_id.trim())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("replay not found"))?;
    let diff = service::run_diff(&state, &access, replay_id.trim())
        .await
        .ok();
    Ok(Json(render_display(
        &summary,
        diff.as_ref(),
        &row.scenario_text,
        &row.fixtures_text,
    )))
}

#[cfg(test)]
mod display_tests {
    use super::*;

    fn summary(status: &str) -> RunSummary {
        RunSummary {
            replay_id: "r1".to_string(),
            project_id: "p1".to_string(),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            status: status.to_string(),
            input_fingerprint: "fp".to_string(),
            scenario_digest: "sd".to_string(),
            fence: "block".to_string(),
            base_artifact: Some("art-base".to_string()),
            head_artifact: Some("art-head".to_string()),
            side_error: None,
            report_id: None,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        }
    }

    const SCENARIO: &str = "version: 1\nfixture:\n  d1: { DB: fixtures/seed.sql }\n\
        stubs:\n  - { method: POST, url: https://api.stripe.com/v1/charges, name: stripe }\n\
        steps:\n  - name: list\n    request: { method: GET, path: /items }\n    expect_status: [200]\n";

    #[test]
    fn stubs_render_and_missing_fixtures_banner() {
        let shown = render_display(&summary("diff_found"), None, SCENARIO, "{}");
        assert_eq!(shown.stubs.len(), 1);
        assert_eq!(shown.stubs[0].method, "POST");
        assert_eq!(shown.stubs[0].url, "https://api.stripe.com/v1/charges");
        assert_eq!(shown.mode, "run");
        assert!(!shown.reviewed_against_prod);
        assert!(
            shown
                .banners
                .iter()
                .any(|b| b.kind == "missing-fixture" && b.message.contains("DB")),
            "{:?}",
            shown.banners
        );
        assert!(!shown.side_effects.recorded);
        assert!(!shown.side_effects.applied, "display never applies");
    }

    #[test]
    fn missing_artifacts_flip_to_observe_with_prod_banner() {
        let mut errored = summary("matched");
        errored.base_artifact = None;
        errored.head_artifact = None;
        let diff = DiffView {
            replay_id: "r1".to_string(),
            verdict: "matched".to_string(),
            matched: true,
            step_diffs: Vec::new(),
            table_diffs: Vec::new(),
            truncated: false,
            base_schema: String::new(),
            head_schema: String::new(),
            schemas_truncated: false,
        };
        let shown = render_display(&errored, Some(&diff), SCENARIO, "{\"DB\": \"seed\"}");
        assert_eq!(shown.mode, "observe");
        assert!(shown.reviewed_against_prod);
        assert!(shown
            .banners
            .iter()
            .any(|b| b.kind == "reviewed-against-prod"));
    }

    #[test]
    fn truncated_and_errored_runs_banner_degraded_edge() {
        let mut status = summary("errored");
        status.side_error = Some(service::SideErrorView {
            side: Some("head".to_string()),
            stage: "running".to_string(),
            message: "timeout".to_string(),
        });
        let diff = DiffView {
            replay_id: "r1".to_string(),
            verdict: "diff_found".to_string(),
            matched: false,
            step_diffs: Vec::new(),
            table_diffs: Vec::new(),
            truncated: true,
            base_schema: String::new(),
            head_schema: String::new(),
            schemas_truncated: true,
        };
        let shown = render_display(&status, Some(&diff), "not: [valid", "{}");
        assert!(shown.truncated);
        assert_eq!(
            shown
                .banners
                .iter()
                .filter(|b| b.kind == "degraded-edge")
                .count(),
            3,
            "{:?}",
            shown.banners
        );
    }

    fn call(side: &str, op: &str, target: &str) -> SideEffectCall {
        SideEffectCall {
            side: side.to_string(),
            op: op.to_string(),
            target: target.to_string(),
        }
    }

    #[test]
    fn side_effect_diffs_list_without_applying() {
        let base = vec![
            call("base", "d1-write", "orders"),
            call("base", "d1-write", "orders"),
            call("base", "r2-put", "receipts/1"),
        ];
        let head = vec![
            call("head", "d1-write", "orders"),
            call("head", "d1-write", "orders_audit"),
            call("head", "object-write", "exports/dump"),
        ];
        let before_base = base.clone();
        let before_head = head.clone();
        let summary = summarize_side_effects(&base, &head);
        // Multiset diff: one shared d1-write stays, the rest move.
        assert_eq!(summary.unchanged, 1);
        assert!(summary
            .added
            .iter()
            .any(|c| c.op == "d1-write" && c.target == "orders_audit"));
        assert!(summary.added.iter().any(|c| c.op == "object-write"));
        assert!(summary.removed.iter().any(|c| c.op == "r2-put"));
        assert!(summary.recorded);
        assert!(
            !summary.applied,
            "side-effect diffs are listed, never applied"
        );
        // The diff borrows: inputs are untouched by construction.
        assert_eq!(base, before_base);
        assert_eq!(head, before_head);
        // Empty both sides reads as unrecorded, never as matched-applied.
        let empty = summarize_side_effects(&[], &[]);
        assert!(!empty.recorded);
        assert!(!empty.applied);
        assert!(empty.added.is_empty() && empty.removed.is_empty());
    }
}
