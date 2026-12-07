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
//! keys go out in one `cello kv bulk delete` per chunk. The per-node
//! `caches.default` edge entries are out of reach from the runner (Cello
//! keeps them in memory per node, purgeable only by URL from a worker), so
//! a purge clears the KV source of truth and the edge follows on its own
//! TTL; a redeploy starts with an empty edge cache anyway.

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

use super::{
    err,
    projects::{app_or_404, check},
};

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

pub async fn revalidate_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<RevalidateBody>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    // Scope before existence beyond the 404 above: `check` runs on the
    // resolved row, so a grant for another project learns nothing about
    // this one's cache (no cross-project oracle).
    if let Err(res) = check(&access, Scope::ProjectDeploy, &app.id) {
        return res;
    }
    let namespace = crate::host::void_deploy::ISR_CACHE_NAMESPACE_ID;
    let bucket = app.fleet_bucket.clone();

    // `all: true` wins over paths (the proxy's historical behavior).
    let (prefixes, wanted): (Vec<&str>, Option<std::collections::HashSet<String>>) =
        if body.all == Some(true) {
            (vec![ISR_PREFIX, ISR_REGISTRY_PREFIX], None)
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
            let wanted: std::collections::HashSet<String> = raw
                .iter()
                .filter_map(|p| p.as_str())
                .map(normalize_isr_path)
                .collect();
            if wanted.is_empty() {
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({ "ok": true, "purged": 0 })),
                )
                    .into_response();
            }
            (vec![ISR_PREFIX], Some(wanted))
        };

    // Phase one: list everything matched, bounded, before deleting a key.
    let mut matched: Vec<String> = Vec::new();
    for prefix in &prefixes {
        match list_keys(&state, &app, &bucket, namespace, prefix).await {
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
                return err(
                    StatusCode::BAD_GATEWAY,
                    "purge_failed",
                    format!("cache purge failed: {e:#}"),
                );
            }
        }
    }
    if matched.len() > MAX_PURGE_KEYS {
        return err(
            StatusCode::BAD_GATEWAY,
            "purge_failed",
            format!("too many cached keys (over {MAX_PURGE_KEYS}); refusing to half-purge"),
        );
    }
    match delete_keys(&state, &app, &bucket, namespace, &matched).await {
        Ok(()) => {
            let purged = matched.len();
            tracing::info!(project = %app.id, purged, "void revalidate purged ISR keys");
            crate::authority::write_audit(
                &state.pool,
                &crate::authority::AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "void.revalidate".to_string(),
                    project_id: Some(app.id.clone()),
                    target_id: Some(if body.all == Some(true) {
                        "all".to_string()
                    } else {
                        "paths".to_string()
                    }),
                    sha: None,
                    scopes: access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await
            .ok();
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "purged": purged })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void revalidate delete failed");
            err(
                StatusCode::BAD_GATEWAY,
                "purge_failed",
                format!("cache purge failed: {e:#}"),
            )
        }
    }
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
        // versioned page keys, so a registry key never counts as a page.
        assert!("void-isr-hosts/example.com"
            .strip_prefix(ISR_PREFIX)
            .is_none());
        assert!("void-isr-hosts/example.com"
            .strip_prefix(ISR_REGISTRY_PREFIX)
            .is_some());
    }
}
