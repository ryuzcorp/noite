//! `POST /projects/:id/revalidate`: the stock CLI's `void project
//! purge-cache` (`{all: true}`, permission `deploy`, answers
//! `{purged: n}`) plus path-scoped purges (`{paths: [...]}`).
//!
//! The purge runs against the app's own ISR KV namespace (`noite-isr-cache`)
//! in the app's own fleet bucket — per-project by construction, since one
//! Noite app owns one fleet bucket. Keys are the stock runtime's
//! (`@void/isr`, ported byte-identically in the cohosted proxy):
//! `<proj>/isr/v3/<did>/<host>/<path>[#rw=<token>]`, with `<proj>` always
//! `__void_direct__` on this platform (which is why the same two prefixes
//! the proxy purges are purged here). Timed ISR (`revalidate` seconds,
//! `pathRevalidate`, `pages[].revalidate`) needs no endpoint: the app
//! worker enforces it against this same namespace on every request.
//!
//! Two phases, never partial: the full key list is read first (bounded — a
//! cache past the cap fails loudly with nothing deleted), then the matched
//! keys go out in a single `cello kv bulk delete` call. The platform Go edge's
//! ISR store is purged too through Caddy's loopback admin route
//! (`POST /edge/isr/purge`, project-scoped all or normalized paths), so
//! `void project purge-cache` clears the edge copies that serve sleeping apps
//! without waking them. The in-fleet `caches.default` is still per-node and
//! follows its own TTL; a redeploy starts with an empty deployment-scoped
//! cache anyway.

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::{
    authority::{Access, Scope},
    host::{exec, s3},
    AppState,
};

use super::{err, projects::app_scoped};

/// ISR entries across every deployment id (old-deployment keys are orphans,
/// so purge-all also GCs them — same prefix the proxy deletes).
const ISR_PREFIX: &str = "__void_direct__/isr/v3/";
/// Host registry the proxy clears alongside ISR entries.
const ISR_REGISTRY_PREFIX: &str = "void-isr-hosts/";
/// Refuse rather than half-purge: list first, delete only under the cap.
const MAX_PURGE_KEYS: usize = 100_000;
/// At most this many requested paths; the router's body cap bounds the rest.
const MAX_PATHS: usize = 2000;

#[derive(Deserialize)]
pub struct RevalidateBody {
    all: Option<bool>,
    paths: Option<Vec<serde_json::Value>>,
}

/// `normalizeIsrPath` from the cohosted proxy, ported: root is `__index__`
/// (avoids trailing-slash ambiguity), otherwise strip one leading and one
/// trailing slash.
fn normalize_isr_path(pathname: &str) -> String {
    if pathname == "/" {
        return "__index__".to_string();
    }
    let mut normalized = pathname.strip_prefix('/').unwrap_or(pathname);
    if normalized.len() > 1 {
        normalized = normalized.strip_suffix('/').unwrap_or(normalized);
    }
    normalized.to_string()
}

/// Whether an ISR KV key names one of the wanted normalized paths: the
/// match is on the normalized path across every deployment id and host in
/// the scan (a superset of Void's self-host path — over-purging a path only
/// evicts cache). Mirrors the proxy's `isrKeyMatchesPaths`.
fn isr_key_matches_paths(key: &str, wanted: &std::collections::HashSet<String>) -> bool {
    let Some(tail) = key.strip_prefix(ISR_PREFIX) else {
        return false;
    };
    let Some(slash) = tail.find('/') else {
        return false;
    };
    let rest = &tail[slash + 1..];
    let Some(slash) = rest.find('/') else {
        return false;
    };
    let mut key_path = &rest[slash + 1..];
    if key_path.is_empty() {
        return false;
    }
    if let Some(hash) = key_path.find("#rw=") {
        key_path = &key_path[..hash];
    }
    wanted.contains(key_path)
}

/// One `cello kv` invocation against the app's fleet bucket. The env carries
/// the store credentials plus the fleet's operator token exactly like the
/// deploy plane's own invocations.
async fn cello_kv(
    state: &AppState,
    app: &crate::models::App,
    args: &[&str],
) -> anyhow::Result<String> {
    // Same scope key as the deploy plane (`app:{id}`): the fleet operator
    // token the runner cached at deploy time authenticates the KV calls.
    let scope = crate::host::credentials::Scope::app(app).key();
    let env_owned = s3::cello_cli_env(&state.config, &scope);
    let env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let full: Vec<&str> = std::iter::once(state.config.cello_bin.as_str())
        .chain(args.iter().copied())
        .collect();
    let (program, rest) = full.split_first().expect("cello argv is never empty");
    exec::run_cmd(
        program,
        rest,
        None,
        &env,
        std::time::Duration::from_secs(300),
    )
    .await
}

/// Every key under `prefix`, via `cello kv list --all --json`
/// (newline-delimited row objects). Bounded: past the cap the purge fails
/// before deleting anything.
async fn list_keys(
    state: &AppState,
    app: &crate::models::App,
    bucket: &str,
    namespace: &str,
    prefix: &str,
) -> anyhow::Result<Vec<String>> {
    let stdout = cello_kv(
        state,
        app,
        &[
            "kv",
            "list",
            namespace,
            "--bucket",
            bucket,
            "--endpoint",
            state.config.s3_endpoint.as_str(),
            "--region",
            state.config.aws_region.as_str(),
            "--prefix",
            prefix,
            "--json",
            "--all",
        ],
    )
    .await?;
    let mut keys = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)?;
        if let Some(name) = value.get("name").and_then(serde_json::Value::as_str) {
            keys.push(name.to_string());
        }
        if keys.len() > MAX_PURGE_KEYS {
            anyhow::bail!(
                "too many cached keys under {prefix:?} (over {MAX_PURGE_KEYS}); refusing to half-purge"
            );
        }
    }
    Ok(keys)
}

/// Delete `keys` in Wrangler-shaped chunks through a temp key-list file
/// (`cello kv bulk delete` reads an array of key names).
async fn delete_keys(
    state: &AppState,
    app: &crate::models::App,
    bucket: &str,
    namespace: &str,
    keys: &[String],
) -> anyhow::Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let dir = std::env::temp_dir().join(format!("void-revalidate-{}", crate::models::new_id()));
    tokio::fs::create_dir_all(&dir).await?;
    let file = dir.join("keys.json");
    let result: anyhow::Result<()> = async {
        tokio::fs::write(&file, serde_json::to_string(keys)?).await?;
        let path = file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("keys path is not UTF-8"))?;
        cello_kv(
            state,
            app,
            &[
                "kv",
                "bulk",
                "delete",
                namespace,
                path,
                "--bucket",
                bucket,
                "--endpoint",
                state.config.s3_endpoint.as_str(),
                "--region",
                state.config.aws_region.as_str(),
            ],
        )
        .await?;
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result
}

/// Refusal audit: denied and failed purges are recorded with the acting
/// grant, like `void.project.delete`'s refusals.
async fn audit_revalidate(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: Option<&str>,
    outcome: &str,
) {
    crate::authority::write_audit(
        pool,
        &crate::authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "void.revalidate".to_string(),
            project_id: project_id.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    .ok();
}

/// Purge the platform edge's ISR store for one project through Caddy's
/// loopback admin API (`POST /edge/isr/purge`). `all` clears every
/// deployment/host entry for the project; otherwise only the normalized
/// paths. Returns the edge-reported purged entry count.
async fn purge_edge_isr(
    state: &AppState,
    project_id: &str,
    all: bool,
    paths: &[String],
) -> anyhow::Result<usize> {
    #[derive(Deserialize)]
    struct PurgeOut {
        #[serde(default)]
        purged: usize,
    }
    let url = format!(
        "{}/edge/isr/purge",
        state.config.caddy_admin_url.trim_end_matches('/')
    );
    let payload = serde_json::json!({
        "project_id": project_id,
        "all": all,
        "paths": paths,
    });
    let resp = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(&url)
        .json(&payload)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let tail: String = body.chars().take(200).collect();
        anyhow::bail!("caddy /edge/isr/purge {status}: {tail}");
    }
    let out: PurgeOut = resp.json().await.unwrap_or(PurgeOut { purged: 0 });
    Ok(out.purged)
}

/// The purge itself, after auth: `all` wins over paths, two phases, never
/// partial.
async fn purge(
    state: &AppState,
    access: &Access,
    app: &crate::models::App,
    body: RevalidateBody,
) -> axum::response::Response {
    let namespace = crate::host::void_deploy::ISR_CACHE_NAMESPACE_ID;
    let bucket = app.fleet_bucket.clone();
    let all_requested = body.all == Some(true);
    let (prefixes, wanted, edge_paths): (
        Vec<&str>,
        Option<std::collections::HashSet<String>>,
        Vec<String>,
    ) = if all_requested {
        (vec![ISR_PREFIX, ISR_REGISTRY_PREFIX], None, Vec::new())
    } else {
        let raw = body.paths.unwrap_or_default();
        if raw.len() > MAX_PATHS {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!(
                    "paths has {} entries, exceeds the {MAX_PATHS} entry limit",
                    raw.len()
                ),
            );
        }
        let list: Vec<String> = raw
            .iter()
            .filter_map(|p| p.as_str())
            .map(normalize_isr_path)
            .collect();
        if list.is_empty() {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "purged": 0 })),
            )
                .into_response();
        }
        let wanted: std::collections::HashSet<String> = list.iter().cloned().collect();
        (vec![ISR_PREFIX], Some(wanted), list)
    };

    // Phase one: list everything matched, bounded, before deleting a key.
    let mut matched: Vec<String> = Vec::new();
    for prefix in &prefixes {
        match list_keys(state, app, &bucket, namespace, prefix).await {
            Ok(keys) => {
                if let Some(wanted) = &wanted {
                    matched.extend(
                        keys.into_iter()
                            .filter(|k| isr_key_matches_paths(k, wanted)),
                    );
                } else {
                    matched.extend(keys);
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "void revalidate list failed");
                // The client gets a fixed message: the failure above
                // carries the store path, bucket, and command output.
                audit_revalidate(&state.pool, access, Some(&app.id), "failed").await;
                return err(
                    StatusCode::BAD_GATEWAY,
                    "purge_failed",
                    "cache purge failed".to_string(),
                );
            }
        }
    }
    if matched.len() > MAX_PURGE_KEYS {
        tracing::error!(matched = matched.len(), "void revalidate over purge cap");
        // Audited like every other failed purge: an over-cap refusal still
        // names the addressed project in the operator log.
        audit_revalidate(&state.pool, access, Some(&app.id), "failed").await;
        return err(
            StatusCode::BAD_GATEWAY,
            "purge_failed",
            format!("too many cached keys (over {MAX_PURGE_KEYS}); refusing to half-purge"),
        );
    }
    if let Err(e) = delete_keys(state, app, &bucket, namespace, &matched).await {
        tracing::error!(error = %e, "void revalidate delete failed");
        audit_revalidate(&state.pool, access, Some(&app.id), "failed").await;
        return err(
            StatusCode::BAD_GATEWAY,
            "purge_failed",
            "cache purge failed".to_string(),
        );
    }
    match purge_edge_isr(state, &app.id, all_requested, &edge_paths).await {
        Ok(edge_purged) => {
            let purged = matched.len();
            tracing::info!(
                project = %app.id,
                purged,
                edge_purged,
                "void revalidate purged ISR keys and edge entries"
            );
            audit_revalidate(&state.pool, access, Some(&app.id), "ok").await;
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "purged": purged })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void revalidate edge purge failed");
            audit_revalidate(&state.pool, access, Some(&app.id), "failed").await;
            err(
                StatusCode::BAD_GATEWAY,
                "purge_failed",
                "cache purge failed".to_string(),
            )
        }
    }
}

pub async fn revalidate_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<RevalidateBody>,
) -> impl IntoResponse {
    // Scope before existence, through the shared resolver: a grant that
    // cannot deploy reads the same 403 for a missing id and a foreign
    // project alike — never a 404/403 split that confirms the id exists.
    // Every denial is audited against the addressed id.
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => {
            audit_revalidate(&state.pool, &access, Some(id.trim()), "refused").await;
            return res;
        }
    };
    purge(&state, &access, &app, body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_normalizes_to_index() {
        assert_eq!(normalize_isr_path("/"), "__index__");
        assert_eq!(normalize_isr_path("/about"), "about");
        assert_eq!(normalize_isr_path("/about/"), "about");
        assert_eq!(normalize_isr_path("about/"), "about");
    }

    #[test]
    fn key_matching_spans_deployments_hosts_and_variants() {
        let wanted: std::collections::HashSet<String> = ["about".to_string()].into_iter().collect();
        assert!(isr_key_matches_paths(
            "__void_direct__/isr/v3/d1/example.com/about",
            &wanted
        ));
        assert!(isr_key_matches_paths(
            "__void_direct__/isr/v3/d2/other.test/about#rw=0123456789abcdef",
            &wanted
        ));
        assert!(!isr_key_matches_paths(
            "__void_direct__/isr/v3/d1/example.com/about/team",
            &wanted
        ));
        assert!(!isr_key_matches_paths(
            "__void_direct__/isr/v3/d1/example.com/",
            &wanted
        ));
        assert!(!isr_key_matches_paths(
            "void-isr-hosts/example.com",
            &wanted
        ));
        assert!(!isr_key_matches_paths(
            "__void_direct__/isr/v2/d1/example.com/about",
            &wanted
        ));
    }

    #[test]
    fn registry_keys_purge_under_all_but_never_paths() {
        // `all` purges by prefix (registry included); paths only match
        // versioned page keys through the matcher itself, so a registry
        // key never counts as a page — asserted through the real matcher,
        // not just prefix constants.
        for wanted in [
            std::collections::HashSet::from(["about".to_string()]),
            std::collections::HashSet::from([
                "void-isr-hosts".to_string(),
                "example.com".to_string(),
            ]),
            std::collections::HashSet::from(["__index__".to_string()]),
        ] {
            assert!(!isr_key_matches_paths(
                "void-isr-hosts/example.com",
                &wanted
            ));
            assert!(!isr_key_matches_paths(
                "void-isr-hosts/example.com#rw=0123456789abcdef",
                &wanted
            ));
        }
        // And a versioned page key does match its own path (the matcher
        // is not just refusing everything).
        let wanted: std::collections::HashSet<String> = ["about".to_string()].into_iter().collect();
        assert!(isr_key_matches_paths(
            "__void_direct__/isr/v3/d1/example.com/about",
            &wanted
        ));
    }

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn void_test_state() -> AppState {
        void_test_state_with(|_| {}).await
    }

    async fn void_test_state_with(tweak: impl FnOnce(&mut crate::config::Config)) -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-revalidate-test-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        tweak(&mut cfg);
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool,
            config: std::sync::Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        }
    }

    async fn insert_app(state: &AppState, id: &str, slug: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(slug)
        .bind(slug)
        .bind(slug)
        .bind("g")
        .bind(format!("bucket-{id}"))
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
    }

    async fn mint(
        state: &AppState,
        principal: &str,
        scopes: Vec<Scope>,
        resource: crate::authority::Resource,
    ) -> String {
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind(principal)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &crate::authority::NewGrant {
                principal_id: principal.to_string(),
                label: "test".to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn router_app(state: &AppState) -> axum::Router {
        super::super::public_router()
            .merge(super::super::router(state))
            .with_state(state.clone())
    }

    async fn post_revalidate(
        app: axum::Router,
        id: &str,
        token: &str,
        ip: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let req = Request::builder()
            .method("POST")
            .uri(format!("/projects/{id}/revalidate"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("x-noite-client-ip", ip)
            .body(Body::from(body.to_string()))
            .expect("request");
        let res = app.oneshot(req).await.expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn refused_count(state: &AppState) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'void.revalidate' AND outcome = 'refused'",
        )
        .fetch_one(&state.pool)
        .await
        .expect("audit count")
    }

    /// Scope before existence, through the real middleware: a read-only
    /// grant, a grant for another project, and a missing id all read as
    /// the same 403 — never a 404/403 split that confirms the id exists.
    /// Every denial is audited against the addressed id.
    #[tokio::test]
    async fn scope_failures_share_one_forbidden_without_oracle() {
        let state = void_test_state().await;
        insert_app(&state, "app_1", "void-one").await;
        insert_app(&state, "app_2", "void-two").await;
        use crate::authority::Resource;
        let read_only = mint(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let foreign = mint(
            &state,
            "other",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_2".to_string(),
            },
        )
        .await;
        let missing = mint(
            &state,
            "ghost",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_nope".to_string(),
            },
        )
        .await;
        let body = serde_json::json!({"all": true});
        let (s1, b1) = post_revalidate(
            router_app(&state),
            "app_1",
            &read_only,
            "10.9.0.1",
            body.clone(),
        )
        .await;
        let (s2, b2) = post_revalidate(
            router_app(&state),
            "app_1",
            &foreign,
            "10.9.0.2",
            body.clone(),
        )
        .await;
        let (s3, b3) = post_revalidate(
            router_app(&state),
            "app_nope",
            &missing,
            "10.9.0.3",
            body.clone(),
        )
        .await;
        for (status, body) in [(s1, &b1), (s2, &b2), (s3, &b3)] {
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(
                body.get("error"),
                Some(&serde_json::Value::from("forbidden")),
                "{body}"
            );
        }
        assert_eq!(refused_count(&state).await, 3, "every denial audited");
    }

    /// The revalidate endpoint triggers the edge ISR purge through Caddy's
    /// loopback admin route: `all` sends the project-wide purge, paths send
    /// normalized path names.
    #[tokio::test]
    async fn revalidate_purges_edge_cache_for_all_and_paths() {
        let captured: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&captured);
        let admin = axum::Router::new().route(
            "/edge/isr/purge",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let sink = std::sync::Arc::clone(&sink);
                async move {
                    sink.lock().expect("capture lock").push(body);
                    axum::Json(serde_json::json!({ "purged": 1 }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind purge stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, admin).await;
        });

        let dir =
            std::env::temp_dir().join(format!("noite-revalidate-edge-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("stub dir");
        let script = dir.join("cello-stub.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("stub script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub");
        }
        let admin_url = format!("http://{addr}");
        let cello_bin = script.to_string_lossy().into_owned();
        let state = void_test_state_with(move |cfg| {
            cfg.caddy_admin_url = admin_url;
            cfg.cello_bin = cello_bin;
        })
        .await;
        insert_app(&state, "app_1", "void-one").await;
        use crate::authority::Resource;
        let token = mint(
            &state,
            "deployer",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;

        let (status, body) = post_revalidate(
            router_app(&state),
            "app_1",
            &token,
            "10.9.0.5",
            serde_json::json!({"all": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));
        {
            let calls = captured.lock().expect("capture lock");
            assert_eq!(calls.len(), 1, "all purge must hit the edge once");
            assert_eq!(calls[0]["project_id"], serde_json::json!("app_1"));
            assert_eq!(calls[0]["all"], serde_json::json!(true));
        }

        let (status, body) = post_revalidate(
            router_app(&state),
            "app_1",
            &token,
            "10.9.0.6",
            serde_json::json!({"paths": ["/about/", "/", "/contact", 7]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        {
            let calls = captured.lock().expect("capture lock");
            assert_eq!(calls.len(), 2, "paths purge must hit the edge once");
            assert_eq!(calls[1]["project_id"], serde_json::json!("app_1"));
            assert_eq!(calls[1]["all"], serde_json::json!(false));
            assert_eq!(
                calls[1]["paths"],
                serde_json::json!(["about", "__index__", "contact"])
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `paths` over the limit is a 400 on the caller's own project.
    #[tokio::test]
    async fn paths_over_limit_rejected() {
        let state = void_test_state().await;
        insert_app(&state, "app_1", "void-one").await;
        use crate::authority::Resource;
        let token = mint(
            &state,
            "deployer",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let paths: Vec<serde_json::Value> = (0..MAX_PATHS + 1)
            .map(|i| serde_json::Value::from(format!("/p{i}")))
            .collect();
        let (status, body) = post_revalidate(
            router_app(&state),
            "app_1",
            &token,
            "10.9.0.4",
            serde_json::json!({"paths": paths}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.get("message")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .contains("exceeds"),
            "{body}"
        );
    }
}
