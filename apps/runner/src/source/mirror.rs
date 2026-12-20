//! Deploy mirror sync: the runner keeps its local bare mirror as a cache,
//! now synced by `git fetch` from the platform node (operator token), not by
//! reading tip bundles out of the bucket.
//!
//! Two syncs compose here, like the old two-mirror probe:
//! - [`sync_mirror`] fetches every tracked ref into the deploy mirror
//!   (`repos/<slug>.git`, the mirror the pipeline reads) after each push
//!   notification, so deploys materialize from local objects;
//! - [`fetch_sha`] fetches one sha by hash (rollbacks and retries whose ref
//!   already moved on), which needs no ref advertisement at all.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::config::Config;

use super::client::ArtifactsHost;
use super::identity::{self, NAMESPACE};

/// Extra header carrying the operator token on every fetch: Bearer over a
/// loopback listener, never a password in a URL (which would land in logs
/// and error strings).
pub fn auth_header(token: &str) -> String {
    format!("Authorization: Bearer {token}")
}

/// Smart-HTTP remote of one project repo on the platform node.
pub fn project_remote(cfg: &Config, app_id: &str) -> String {
    ArtifactsHost::git_remote(
        &super::platform::public_base(cfg),
        NAMESPACE,
        &identity::repo_name(app_id),
    )
}

/// Fetch every ref of one project repo into the local bare mirror, pruning
/// deleted refs. `git fetch` (not clone): the mirror persists across syncs,
/// so each sync only moves the new objects.
pub async fn sync_mirror(
    cfg: &Config,
    token: &str,
    app_id: &str,
    mirror: &Path,
) -> anyhow::Result<()> {
    run_fetch(cfg, token, app_id, mirror, &["+refs/*:refs/*", "--prune"]).await
}

/// Fetch one sha by hash into the mirror (rollback path): the sha may no
/// longer be any ref's tip, so no refspec would carry it.
pub async fn fetch_sha(
    cfg: &Config,
    token: &str,
    app_id: &str,
    mirror: &Path,
    sha: &str,
) -> anyhow::Result<()> {
    if !sha.bytes().all(|c| c.is_ascii_hexdigit()) || sha.len() > 64 || sha.len() < 7 {
        anyhow::bail!("refusing to fetch non-sha {sha:?}");
    }
    run_fetch(cfg, token, app_id, mirror, &[sha]).await
}

async fn run_fetch(
    cfg: &Config,
    token: &str,
    app_id: &str,
    mirror: &Path,
    args: &[&str],
) -> anyhow::Result<()> {
    let remote = project_remote(cfg, app_id);
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(mirror)
        .arg("-c")
        .arg(format!("http.extraHeader={}", auth_header(token)))
        .arg("fetch")
        .arg("--quiet")
        .arg(&remote)
        .args(args);
    // The extra header carries the whole credential: it must never reach a
    // child that does not need it, and this fetch is the only child here.
    let out = cmd.output().await?;
    if !out.status.success() {
        anyhow::bail!(
            "fetch {} into {} failed: {}",
            app_id,
            mirror.display(),
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    Ok(())
}

/// The deploy mirror: `repos/<slug>.git`, where the deploy pipeline reads
/// the tip it builds. Unchanged from the bundle era — only what fills it
/// moved (platform fetch instead of bundle materialization).
pub fn bare_repo(cfg: &Config, slug: &str) -> PathBuf {
    crate::deploy::source::bare_repo(cfg, slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_names_the_project_repo() {
        let mut cfg = crate::config::config_for_tests();
        cfg.source_listen_port = 18901;
        assert_eq!(
            project_remote(&cfg, "abc"),
            "http://127.0.0.1:18901/git/noite/p-abc.git"
        );
    }

    #[test]
    fn bearer_header_never_embeds_the_secret_in_a_url() {
        let header = auth_header("tok");
        assert!(header.starts_with("Authorization: Bearer "));
        assert!(!project_remote(&crate::config::config_for_tests(), "a").contains("tok"));
    }

    #[tokio::test]
    async fn non_sha_fetch_refuses() {
        let cfg = crate::config::config_for_tests();
        let err = fetch_sha(&cfg, "t", "a", Path::new("/nonexistent"), "main")
            .await
            .expect_err("must refuse");
        assert!(format!("{err:#}").contains("non-sha"));
    }
}
