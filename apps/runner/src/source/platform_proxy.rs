//! The platform node's cohosted void-proxy Worker: the one always-on proxy
//! deployment that serves runner-originated traffic.
//!
//! Tenant fleets each carry their own `noite-void-proxy` next to the tenant
//! app, but the runner itself needs one too: `POST /ai/*` for `void dev`
//! (never-deployed projects have no fleet, and the only runner→fleet
//! channel is `cello invoke`, which does not stream) and runner-originated
//! project mail. That proxy lives on the platform Cello node itself, under
//! the platform bucket prefix, deployed at boot like any other Worker
//! deployment — Cello installs Artifacts on a serving node too, so one node
//! serves both the source plane and the proxy.
//!
//! Deploy-before-boot: the bundle is rendered ([`crate::void::void_proxy`]),
//! deployed with an activating `cello deploy` into the platform prefix, and
//! the node then boots *without* `--no-deployment` so it loads the pointer.
//! The render's content hash is stored beside the platform state dir; a
//! boot whose render matches skips `cello` entirely, and an operator-config
//! change (AI/email vars) redeploys onto the pointer the fresh boot adopts,
//! so the proxy matches the runner. A failed deploy fails the boot rather
//! than serving half a platform. A restart reboots the node; there is no
//! live-reload path — the boot is the upgrade.

use std::time::Duration;

use crate::config::Config;

/// Scope key of the platform proxy token row (sealed like the operator
/// token, stable across restarts). The runner forwards it as `aiToken`;
/// the platform worker runs in platform mode (no `__PROJECT_ID` pin) and
/// accepts any project with this token.
pub const PROXY_TOKEN_SCOPE: &str = "platform-proxy";

/// Name of the file beside the platform state dir carrying the last
/// deployed render's content hash.
const PROXY_HASH_FILE: &str = "proxy.hash";

/// `cello deploy` budget for the containerless proxy bundle (matches the
/// fleet default for containerless scripts).
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(120);

/// The runner-minted platform proxy token (sealed row, stable across
/// restarts).
pub async fn platform_proxy_token(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<String> {
    let master = cfg.require_master_key()?;
    // Owned by the platform, like every platform row: the boot orphan pass
    // keeps `app_id = 'platform'` rows, so a mid-boot drop can never re-mint
    // this token under the deployed proxy Worker (runner-originated /ai/*
    // and mail would 401 against the bundle's rendered token).
    crate::credentials::operator_token(
        pool,
        master,
        PROXY_TOKEN_SCOPE,
        crate::source::platform::OPERATOR_SCOPE,
    )
    .await
}

/// Directory the proxy bundle deploys from: transient build input under
/// the platform state dir, removed after every deploy.
fn proxy_dist_dir(cfg: &Config) -> std::path::PathBuf {
    crate::source::platform::state_dir(cfg).join("proxy-dist")
}

fn proxy_hash_file(cfg: &Config) -> std::path::PathBuf {
    crate::source::platform::state_dir(cfg).join(PROXY_HASH_FILE)
}

fn stored_hash(cfg: &Config) -> String {
    std::fs::read_to_string(proxy_hash_file(cfg))
        .map(|hash| hash.trim().to_string())
        .unwrap_or_default()
}

/// Environment for the deploy invocation: the platform scope's bucket
/// credentials plus region/endpoint, applied over `exec::run_cmd`'s
/// minimal base (`env_clear` at apply, like every other `cello` spawn).
pub fn proxy_deploy_env(
    cfg: &Config,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
) -> Vec<(String, String)> {
    crate::deploy::fleet_env::store_env(
        access_key,
        secret_key,
        session_token,
        &cfg.aws_region,
        &cfg.s3_endpoint,
    )
}

/// Deploy the platform proxy when the render changed since the last
/// deploy. Returns whether `cello deploy` ran. A runner upgrade that
/// changes the proxy bundle or its rendered vars (AI/email operator
/// config, token rotation) redeploys here; the node boot that follows
/// loads the new pointer, so no reload is needed on this path.
pub async fn ensure_platform_proxy(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    deploy_env: &[(String, String)],
) -> anyhow::Result<bool> {
    let token = platform_proxy_token(pool, cfg).await?;
    // The platform proxy calls back into the runner over the runner's own
    // loopback listener, not the hairpinned public API origin: same router,
    // same token-in-body auth, and no public egress for the platform uid.
    // (Per-fleet proxies keep the public origin — tenant uids cannot dial
    // the runner's loopback in enforcing tenancies.)
    let render = crate::void::void_proxy::render_platform_proxy(
        &crate::void::void_proxy::PlatformProxyRenderCtx {
            proxy_token: &token,
            api_origin: &crate::source::platform::loopback_api_origin(cfg),
            operator: &cfg.void_proxy,
        },
    );
    let hash = render.content_hash();
    if stored_hash(cfg) == hash {
        return Ok(false);
    }
    let dir = proxy_dist_dir(cfg);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let deployed = async {
        render.write_project(&dir)?;
        let env: Vec<(&str, &str)> = deploy_env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        crate::host::exec::run_cmd(
            &cfg.cello_bin,
            &[
                "deploy",
                dir.to_str()
                    .ok_or_else(|| anyhow::anyhow!("proxy deploy root is not valid UTF-8"))?,
                "--bucket",
                &crate::source::platform::bucket_uri(cfg),
                "--endpoint",
                &cfg.s3_endpoint,
                "--region",
                &cfg.aws_region,
            ],
            None,
            &env,
            DEPLOY_TIMEOUT,
        )
        .await?;
        std::fs::write(proxy_hash_file(cfg), format!("{hash}\n"))?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    deployed?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_hash_file_reads_as_empty() {
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("noite-platform-proxy-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        assert_eq!(stored_hash(&cfg), "");
    }
}
