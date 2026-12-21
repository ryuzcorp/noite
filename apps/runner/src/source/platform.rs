//! The platform source node: one always-on Cello node the runner supervises.
//!
//! The node is not a tenant fleet (it never sleeps, has no desired state,
//! and serves no tenant code): it is platform infrastructure like Caddy,
//! owned by the runner's child supervision (`fleet::children::Supervised`)
//! with the same restart-with-backoff machinery. It stores every project's
//! Artifacts repo under the `platform/` bucket prefix with runner-scoped
//! credentials (like fleets in multi/cloud tenancy), serves smart-HTTP on
//! its loopback public listener (which the runner reverse-proxies as
//! `git.<base>/<slug>`), and answers the host control API on its loopback
//! internal listener. The same boot also serves the platform void-proxy
//! Worker from the platform prefix ([`super::platform_proxy`]): one node
//! for source and proxy, since Artifacts installs on a serving node too.
//!
//! Secrets (operator token + webhook secret) are runner-generated and sealed
//! like other runner secrets: stable rows in `fleet_operator_token` under
//! the `platform` / `platform-webhook` scopes, so restarts reuse them and
//! the bucket snapshot never carries plaintext.

use std::sync::Arc;

use tokio::process::Command;

use crate::config::Config;
use crate::credentials::{self, Scope};

use super::client::{ArtifactsError, ArtifactsHost};
use super::identity::{self, NAMESPACE};

/// Request header carrying the webhook HMAC (`sha256=<hex>`).
pub const SIGNATURE_HEADER: &str = "X-Artifacts-Signature";

/// Scope key of the platform node's operator token row.
pub const OPERATOR_SCOPE: &str = "platform";

/// Scope key of the platform webhook secret row.
pub const WEBHOOK_SCOPE: &str = "platform-webhook";

/// Scope of the platform node's bucket credentials (the `platform/` prefix).
pub fn platform_scope() -> Scope {
    Scope::Platform
}

/// Loopback base of the node's internal listener (the host control API).
pub fn internal_base(cfg: &Config) -> String {
    format!("http://127.0.0.1:{}", cfg.source_internal_port)
}

/// Loopback base of the node's public listener (smart-HTTP `/git/...`).
pub fn public_base(cfg: &Config) -> String {
    format!("http://127.0.0.1:{}", cfg.source_listen_port)
}

/// Where the node POSTs push batches: the runner's own loopback listener,
/// on the port the runner binds (no edge host routes there).
pub fn webhook_url(cfg: &Config) -> String {
    format!(
        "http://127.0.0.1:{}/internal/source-webhook",
        runner_port(cfg)
    )
}

fn runner_port(cfg: &Config) -> u16 {
    cfg.bind
        .rsplit(':')
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or(8080)
}

/// The runner-generated operator token (sealed row, stable across restarts).
pub async fn platform_operator_token(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
) -> anyhow::Result<String> {
    let master = cfg.require_master_key()?;
    credentials::operator_token(pool, master, OPERATOR_SCOPE, OPERATOR_SCOPE).await
}

/// The runner-generated webhook secret (sealed row, stable across restarts).
pub async fn platform_webhook_secret(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
) -> anyhow::Result<String> {
    let master = cfg.require_master_key()?;
    // Owned by the platform, like every platform row: the boot orphan pass
    // keeps `app_id = 'platform'` rows, so a mid-boot drop can never re-mint
    // this secret under the running node (every push webhook would 401).
    credentials::operator_token(pool, master, WEBHOOK_SCOPE, OPERATOR_SCOPE).await
}

/// Host client for the platform node, from config + the sealed token.
pub async fn host_client(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<ArtifactsHost> {
    let token = platform_operator_token(pool, cfg).await?;
    Ok(ArtifactsHost::new(&internal_base(cfg), &token))
}

/// Create the project's repo on the platform node. A retried create after a
/// crash converges (`ALREADY_EXISTS` reads as success) instead of forking a
/// second incarnation — identity is the immutable project id, so the repo is
/// already the right one.
pub async fn ensure_repo(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    app_id: &str,
) -> anyhow::Result<()> {
    let client = host_client(pool, cfg).await?;
    let name = identity::repo_name(app_id);
    match client.create_repo(NAMESPACE, &name, "main").await {
        Ok(_) => Ok(()),
        Err(e) if e.is_conflict() => Ok(()),
        Err(e) => anyhow::bail!("create source repo for {app_id}: {e}"),
    }
}

/// The platform node's tip for one ref of one project repo: `None` when the
/// ref does not exist there yet (nothing pushed, or a deleted branch). A
/// `NOT_FOUND` error means the repo itself is absent — the caller heals it
/// with [`ensure_repo`] — while any other error (transport, auth, node-side
/// failure) means the sweep cannot judge this tick and stays queued.
pub async fn ref_tip(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    app_id: &str,
    git_ref: &str,
) -> Result<Option<String>, ArtifactsError> {
    let client = host_client(pool, cfg)
        .await
        .map_err(|e| ArtifactsError::transport(format!("{e:#}")))?;
    let name = identity::repo_name(app_id);
    let list = client.list_refs(NAMESPACE, &name, Some(git_ref)).await?;
    Ok(list
        .refs
        .iter()
        .find(|r| r.name == git_ref)
        .map(|r| r.hash.clone()))
}
/// Delete the project's repo (purge path). An already-absent repo converges
/// the retry the same way `ensure_repo` does.
pub async fn delete_repo(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    app_id: &str,
) -> anyhow::Result<()> {
    let client = host_client(pool, cfg).await?;
    let name = identity::repo_name(app_id);
    match client.delete_repo(NAMESPACE, &name).await {
        Ok(_) => Ok(()),
        Err(e) if e.is_not_found() => Ok(()),
        Err(e) => anyhow::bail!("delete source repo for {app_id}: {e}"),
    }
}

/// Bucket URI the platform node opens: the shared bucket under its own
/// prefix, so tenant fleet prefixes stay disjoint from source objects.
pub fn bucket_uri(cfg: &Config) -> String {
    format!(
        "s3://{}/{}",
        cfg.s3_bucket,
        identity::BUCKET_PREFIX.trim_matches('/')
    )
}

/// State dir of the platform node: `<work>/source-platform`, its own tree
/// like every fleet's state dir.
pub fn state_dir(cfg: &Config) -> std::path::PathBuf {
    crate::host::exec::work_root(cfg).join("source-platform")
}

/// Ensure the platform node's state dir exists and belongs to the uid the
/// node runs as. The runner boots as root, so a bare `create_dir_all` leaves
/// a root-owned dir the fleet-uid node cannot even stat (`read NAME_MAX for
/// <dir>`, unreadable `node-id`, crash-looping supervision). Mirrors
/// `fleet::supervisor::spawn_fleet_inner`: hand the whole tree to the fleet
/// uid/gid, then carve the private `tmp/` scratch dir the node's `TMPDIR`
/// points at.
pub async fn ensure_state_dir(cfg: &Config) -> anyhow::Result<std::path::PathBuf> {
    let dir = state_dir(cfg);
    tokio::fs::create_dir_all(&dir).await?;
    #[cfg(unix)]
    if let Some(uid) = cfg.fleet_uid {
        if !crate::host::exec::lchown_tree(&dir, uid, cfg.fleet_gid.unwrap_or(uid)) {
            tracing::warn!("could not hand the platform state dir to the fleet user");
        }
    }
    crate::deploy::fleet_env::prepare_tmp_dir(&dir, cfg.fleet_uid, cfg.fleet_gid.or(cfg.fleet_uid))
        .await
        .map_err(|e| anyhow::anyhow!("platform state tmp dir: {e:#}"))?;
    Ok(dir)
}

/// The Cello argv for one platform spawn: bucket, stores, two loopback
/// listeners and loopback advertise (single node: the runner already reaches
/// it at 127.0.0.1, and a hostname advertise would not resolve
/// in-container). No `--no-deployment`: the node serves the platform
/// void-proxy Worker from the platform prefix *and* the Artifacts host API
/// from the same boot — a serving Cello node installs Artifacts regardless
/// of the deployment pointer, so source and proxy share one node. Mirrors
/// `fleet::supervisor::fleet_cello_args` so the flags cannot drift from the
/// listeners under probe.
pub fn platform_cello_args(cfg: &Config) -> Vec<String> {
    vec![
        "--bucket".into(),
        bucket_uri(cfg),
        "--endpoint".into(),
        cfg.s3_endpoint.clone(),
        "--region".into(),
        cfg.aws_region.clone(),
        "--listen".into(),
        format!("127.0.0.1:{}", cfg.source_listen_port),
        "--internal-listen".into(),
        format!("127.0.0.1:{}", cfg.source_internal_port),
        "--advertise".into(),
        format!("127.0.0.1:{}", cfg.source_internal_port),
        "--require-drain-proof".into(),
    ]
}

/// Full environment for one platform spawn, in apply order: explicit values
/// only (`env_clear` at apply), so the node never inherits the runner's own
/// bearer token, ambient credential chains, or operator-global `CELLO_*`.
/// No tenant vars, no Worker egress policy (the node serves no tenant code;
/// like Caddy it is infrastructure, and its bucket credentials are already
/// scoped to `platform/`).
pub fn platform_env(
    cfg: &Config,
    state_dir: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    operator_token: &str,
    webhook_secret: &str,
) -> Vec<(String, String)> {
    let inherited = crate::deploy::fleet_env::runner_inherited();
    let mut env = crate::deploy::fleet_env::base_env(state_dir, &inherited);
    env.extend(crate::deploy::fleet_env::store_env(
        access_key,
        secret_key,
        session_token,
        &cfg.aws_region,
        &cfg.s3_endpoint,
    ));
    let mut put = |key: &str, value: String| env.push((key.to_string(), value));
    put("CELLO_WATCH", state_dir.to_string());
    put("CELLO_DURABILITY", "bucket".to_string());
    put("CELLO_READY_FLEET_GATE_MS", "0".to_string());
    put(
        "CELLO_SHUTDOWN_TOTAL_MS",
        cfg.fleet_shutdown_ms().to_string(),
    );
    put("RUST_LOG", cfg.fleet_log.clone());
    put("CELLO_IDLE_EVICT_S", cfg.fleet_idle_evict_s.to_string());
    put("CELLO_TTL_MS", cfg.fleet_lease_ttl_ms.to_string());
    put("CELLO_DEPLOY_POLL_S", cfg.fleet_deploy_poll_s.to_string());
    put("CELLO_TRUST_FORWARDED_HEADERS", "1".to_string());
    put(
        crate::credentials::OPERATOR_TOKEN_ENV,
        operator_token.to_string(),
    );
    // The one public URL the node mints (`remote` in create results): its
    // own loopback public listener, since nothing external dials the node
    // directly (clients go through `git.<base>` on the runner).
    put("CELLO_ARTIFACTS_URL", public_base(cfg));
    put("CELLO_ARTIFACTS_WEBHOOK_URL", webhook_url(cfg));
    put("CELLO_ARTIFACTS_WEBHOOK_SECRET", webhook_secret.to_string());
    put(
        "CELLO_ARTIFACTS_MAX_PUSH_BYTES",
        cfg.source_max_push_bytes.to_string(),
    );
    env
}

/// Supervise the platform node: start it now and keep it running until the
/// returned handle stops, with the same restart-with-backoff machinery as
/// Caddy (`fleet::children::Supervised`).
///
/// The node runs as the install's fleet uid when one is configured (never a
/// project's own uid — it serves every project) and in its own process
/// group, so a stop kills the whole tree.
pub fn supervise(cfg: &Config, env: &[(String, String)]) -> crate::fleet::children::Supervised {
    let cello_bin = Arc::new(cfg.cello_bin.clone());
    let args = Arc::new(platform_cello_args(cfg));
    let env = Arc::new(env.to_vec());
    let uid = cfg.fleet_uid;
    let gid = cfg.fleet_gid;
    crate::fleet::children::Supervised::start("source-platform", move || {
        let mut cmd = Command::new(cello_bin.as_str());
        cmd.args(args.as_slice());
        crate::deploy::fleet_env::apply(&mut cmd, &env);
        cmd.kill_on_drop(true);
        spawn_detach(&mut cmd, uid, gid);
        cmd
    })
}

/// Drop privileges and detach the spawn into its own process group: the
/// stops below kill the whole tree, so an orphaned worker can never keep the
/// node's port into the next spawn.
fn spawn_detach(cmd: &mut Command, uid: Option<u32>, gid: Option<u32>) {
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
        match (uid, gid) {
            (Some(uid), Some(gid)) => unsafe {
                cmd.as_std_mut().pre_exec(move || {
                    if libc::geteuid() != 0 {
                        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
                    }
                    let groups = [gid as libc::gid_t];
                    let mut ret = libc::setgroups(groups.len(), groups.as_ptr());
                    if ret == 0 {
                        ret = libc::setgid(gid as libc::gid_t);
                    }
                    if ret == 0 {
                        ret = libc::setuid(uid as libc::gid_t);
                    }
                    if ret != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            },
            (Some(uid), None) => {
                cmd.as_std_mut().uid(uid);
            }
            (None, Some(gid)) => {
                cmd.as_std_mut().gid(gid);
            }
            (None, None) => {}
        }
    }
}

/// Readiness probe for `/ready`: the control API answers a 1-row listing
/// only when the node is up, authed, and serving Artifacts.
pub async fn probe(client: &ArtifactsHost) -> Result<(), String> {
    client
        .list_repos(NAMESPACE, 1, None)
        .await
        .map(|_| ())
        .map_err(|e| format!("source platform unreachable: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_is_runner_loopback_internal() {
        let mut cfg = crate::config::config_for_tests();
        cfg.bind = "0.0.0.0:8080".to_string();
        assert_eq!(
            webhook_url(&cfg),
            "http://127.0.0.1:8080/internal/source-webhook"
        );
        cfg.bind = "127.0.0.1:9999".to_string();
        assert_eq!(
            webhook_url(&cfg),
            "http://127.0.0.1:9999/internal/source-webhook"
        );
    }

    #[test]
    fn argv_names_loopback_listeners_and_platform_bucket() {
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_bucket = "noite".to_string();
        cfg.source_listen_port = 18901;
        cfg.source_internal_port = 18902;
        let args = platform_cello_args(&cfg);
        let flag = |key: &str| {
            args.iter()
                .position(|a| a == key)
                .and_then(|i| args.get(i + 1).cloned())
                .expect(key)
        };
        assert_eq!(flag("--bucket"), "s3://noite/platform");
        assert_eq!(flag("--listen"), "127.0.0.1:18901");
        assert_eq!(flag("--internal-listen"), "127.0.0.1:18902");
        assert!(
            !args.contains(&"--no-deployment".to_string()),
            "the node serves the platform proxy Worker AND Artifacts from one boot"
        );
    }

    #[tokio::test]
    async fn state_dir_is_fleet_owned_with_private_tmp() {
        let work =
            std::env::temp_dir().join(format!("noite-platform-statedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = work.to_string_lossy().into_owned();
        #[cfg(unix)]
        {
            // Chown to another uid needs privilege, so the node claims our
            // own: the contract is the dir ends up owned by the node's uid.
            cfg.fleet_uid = Some(unsafe { libc::getuid() });
            cfg.fleet_gid = Some(unsafe { libc::getgid() });
        }
        let dir = ensure_state_dir(&cfg).await.expect("ensure state dir");
        assert_eq!(dir, state_dir(&cfg));
        assert!(dir.is_dir());
        let tmp = dir.join(crate::deploy::fleet_env::FLEET_TMP_SUBDIR);
        assert!(tmp.is_dir(), "the node TMPDIR exists before spawn");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&dir).expect("stat state dir").uid(),
                unsafe { libc::getuid() },
                "a root-created state dir must be handed to the node uid"
            );
            assert_eq!(
                std::fs::metadata(&tmp).expect("stat tmp").mode() & 0o777,
                0o700,
                "tmp stays private to the node uid"
            );
        }
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn env_carries_webhook_pair_and_push_cap() {
        let mut cfg = crate::config::config_for_tests();
        cfg.source_max_push_bytes = 32 * 1024 * 1024;
        let env = platform_env(
            &cfg,
            "/work/source-platform",
            "ak",
            "sk",
            None,
            "op-token",
            "wh-secret",
        );
        let flat: std::collections::HashMap<_, _> = env.into_iter().collect();
        assert_eq!(flat["CELLO_OPERATOR_TOKEN"], "op-token");
        assert_eq!(flat["CELLO_ARTIFACTS_WEBHOOK_URL"], webhook_url(&cfg));
        assert_eq!(flat["CELLO_ARTIFACTS_WEBHOOK_SECRET"], "wh-secret");
        assert_eq!(flat["CELLO_ARTIFACTS_MAX_PUSH_BYTES"], "33554432");
        assert!(!flat.contains_key("CELLO_EGRESS"));
        assert!(!flat.contains_key("RUNNER_TOKEN"));
    }
}
