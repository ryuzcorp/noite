//! Mirror sync: the runner keeps its local bare mirrors as caches, synced by
//! `git fetch` from the platform node (operator token), not by reading tip
//! bundles out of the bucket.
//!
//! Two syncs compose here, like the old two-mirror probe:
//! - [`sync_mirror`] fetches every tracked ref into a local bare mirror
//!   (the deploy mirror `repos/<slug>.git` after each push notification, or
//!   the forge mirror `git-http/<slug>.git` before a server-side read or
//!   write), so deploys materialize from local objects;
//! - [`fetch_sha`] fetches one sha by hash (rollbacks and retries whose ref
//!   already moved on), which needs no ref advertisement at all.
//!
//! Server-side ref moves go the other way: [`push_objects`] pushes locally
//! built objects plus one ref update to the node (Bearer + push-policy
//! header), after the caller compared-and-swapped against [`node_tip`].

#[cfg(test)]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{LazyLock, Mutex};

use tokio::process::Command;

use crate::config::Config;

use super::client::ArtifactsHost;
use super::identity::{self, NAMESPACE};
use super::proxy::PushPolicy;

/// Extra header carrying the operator token on every fetch: Bearer over a
/// loopback listener, never a password in a URL (which would land in logs
/// and error strings).
pub fn auth_header(token: &str) -> String {
    format!("Authorization: Bearer {token}")
}

/// Test seam: point one app's node remote at a local bare repo, so unit
/// tests exercise the real `git fetch`/`push` transport (CAS, fast-forward,
/// prune) with no Cello node. Test builds only; production always resolves
/// the platform node.
#[cfg(test)]
static TEST_REMOTES: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Point one app's node remote at a local bare repo for the rest of the
/// test process. Test-only: production code never calls this.
#[cfg(test)]
pub fn set_test_remote(app_id: &str, remote: &str) {
    TEST_REMOTES
        .lock()
        .expect("test remotes")
        .insert(app_id.to_string(), remote.to_string());
}

/// Drop one app's test remote (the panic path of a test harness, so a
/// leftover cannot steer a later test's app id).
#[cfg(test)]
pub fn remove_test_remote(app_id: &str) {
    TEST_REMOTES.lock().expect("test remotes").remove(app_id);
}

#[cfg(not(test))]
fn test_remote(_app_id: &str) -> Option<String> {
    None
}

#[cfg(test)]
fn test_remote(app_id: &str) -> Option<String> {
    TEST_REMOTES
        .lock()
        .expect("test remotes")
        .get(app_id)
        .cloned()
}

/// A fake platform node for tests above the transport: one bare repo per
/// app, wired through the [`set_test_remote`] seam so `node_tip`,
/// `push_objects` and mirror syncs drive the real `git fetch`/`push`
/// transport with no Cello node. This is the one shared fake — the forge
/// harness, the API suites and the transfer tests all seed through here.
/// Dropping the fake unpoints the seam, so a later test can never steer
/// into a deleted dir.
#[cfg(test)]
pub struct FakeNode {
    app_id: String,
    node: std::path::PathBuf,
}

#[cfg(test)]
impl FakeNode {
    /// Create the bare repo under `dir` and point `app_id` at it for the
    /// guard's lifetime.
    pub async fn seed(dir: &Path, app_id: &str) -> anyhow::Result<Self> {
        let node = dir.join(format!("fakenode-{app_id}.git"));
        let out = Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg("--bare")
            .arg("--initial-branch=main")
            .arg(&node)
            .output()
            .await?;
        if !out.status.success() {
            anyhow::bail!(
                "git init --bare failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        // HEAD stays unborn (the node has no checkout): deleting the
        // default branch is allowed, like on the real node.
        let out = Command::new("git")
            .arg("-C")
            .arg(&node)
            .arg("symbolic-ref")
            .arg("HEAD")
            .arg("refs/heads/_fake-unborn")
            .output()
            .await?;
        if !out.status.success() {
            anyhow::bail!(
                "fake node unborn HEAD failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        set_test_remote(app_id, node.to_str().expect("node path"));
        Ok(Self {
            app_id: app_id.to_string(),
            node,
        })
    }

    /// The bare repo standing in for the node (seed refs with
    /// `git update-ref`, which needs no objects for an advertisement).
    #[cfg(test)]
    pub fn path(&self) -> &std::path::Path {
        &self.node
    }
}

#[cfg(test)]
impl Drop for FakeNode {
    fn drop(&mut self) {
        remove_test_remote(&self.app_id);
    }
}

/// Smart-HTTP remote of one project repo on the platform node.
pub fn project_remote(cfg: &Config, app_id: &str) -> String {
    if let Some(remote) = test_remote(app_id) {
        return remote;
    }
    ArtifactsHost::git_remote(
        &super::platform::public_base(cfg),
        NAMESPACE,
        &identity::repo_name(app_id),
    )
}

/// The remote plus whether it is a local test path (no HTTP involved, so no
/// Bearer or policy headers — git ignores them on local transport, and the
/// secret must not ride a command line that does not need it).
fn resolve_remote(cfg: &Config, app_id: &str) -> (String, bool) {
    let local = test_remote(app_id).is_some();
    (project_remote(cfg, app_id), local)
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
    let (remote, local) = resolve_remote(cfg, app_id);
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(mirror);
    if !local {
        cmd.arg("-c")
            .arg(format!("http.extraHeader={}", auth_header(token)));
    }
    cmd.arg("fetch").arg("--quiet").arg(&remote).args(args);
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

/// The node's tip for one ref: `None` when the ref does not exist there yet
/// (nothing pushed, or a deleted branch). Any transport/auth/node failure is
/// an error — the caller heals a missing repo, then retries once.
pub async fn node_tip(
    cfg: &Config,
    token: &str,
    app_id: &str,
    refname: &str,
) -> anyhow::Result<Option<String>> {
    let (remote, local) = resolve_remote(cfg, app_id);
    let mut cmd = Command::new("git");
    if !local {
        cmd.arg("-c")
            .arg(format!("http.extraHeader={}", auth_header(token)));
    }
    let out = cmd
        .arg("ls-remote")
        .arg(&remote)
        .arg(refname)
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!(
            "ls-remote {refname} of {app_id} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut tip = None;
    for line in stdout.lines() {
        let (sha, name) = line.split_once([' ', '\t']).unwrap_or(("", ""));
        if name.trim() == refname && !sha.trim().is_empty() {
            tip = Some(sha.trim().to_lowercase());
        }
    }
    Ok(tip)
}

/// Every tip under one ref prefix on the platform node: `(refname, sha)`
/// pairs (the retired-namespace sweep lists this way; single refs go
/// through [`node_tip`]). The node answers the local `for-each-ref` shape
/// through `ls-remote` with a pattern.
pub async fn node_refs(
    cfg: &Config,
    token: &str,
    app_id: &str,
    prefix: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let (remote, local) = resolve_remote(cfg, app_id);
    let mut cmd = Command::new("git");
    if !local {
        cmd.arg("-c")
            .arg(format!("http.extraHeader={}", auth_header(token)));
    }
    let out = cmd
        .arg("ls-remote")
        .arg(&remote)
        .arg(format!("{prefix}*"))
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!(
            "ls-remote {prefix}* of {app_id} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    let mut tips = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let (sha, name) = line.split_once([' ', '\t']).unwrap_or(("", ""));
        if name.trim().starts_with(prefix) && !sha.trim().is_empty() {
            tips.push((name.trim().to_string(), sha.trim().to_lowercase()));
        }
    }
    Ok(tips)
}

/// Push locally built objects plus one ref update to the node: `new = Some`
/// moves the ref there, `new = None` deletes it. The caller compared-and-
/// swapped against [`node_tip`] first and passes the policy the role maps
/// to (creates/updates stay fast-forward-only; deletes need `any`); the node
/// is the single enforcer past this point. A failure names the ref and the
/// node's stderr, so the caller can re-read the tip and tell a lost race
/// (ref moved: conflict) from a broken transport (retryable).
pub async fn push_objects(
    cfg: &Config,
    token: &str,
    app_id: &str,
    mirror: &Path,
    refname: &str,
    new: Option<&str>,
    policy: PushPolicy,
) -> anyhow::Result<()> {
    let (remote, local) = resolve_remote(cfg, app_id);
    let refspec = match new {
        Some(sha) => format!("{sha}:{refname}"),
        None => format!(":{refname}"),
    };
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(mirror);
    if !local {
        cmd.arg("-c")
            .arg(format!("http.extraHeader={}", auth_header(token)));
        cmd.arg("-c").arg(format!(
            "http.extraHeader={}: {}",
            super::proxy::PUSH_POLICY_HEADER,
            policy.header_value()
        ));
    }
    let out = cmd.arg("push").arg(&remote).arg(&refspec).output().await?;
    if !out.status.success() {
        anyhow::bail!(
            "push {refname} of {app_id} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
    Ok(())
}

/// Sync one local bare mirror from the node (creating the repo there first
/// when the node has never seen it: a retried create converges instead of
/// forking a second incarnation). A failure past the heal is the error the
/// caller degrades or refuses with.
pub async fn ensure_synced(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    app_id: &str,
    mirror: &Path,
) -> anyhow::Result<()> {
    let token = super::platform::platform_operator_token(pool, cfg).await?;
    if let Err(first) = sync_mirror(cfg, &token, app_id, mirror).await {
        if test_remote(app_id).is_some() {
            return Err(first);
        }
        super::platform::ensure_repo(pool, cfg, app_id).await?;
        sync_mirror(cfg, &token, app_id, mirror).await?;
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
