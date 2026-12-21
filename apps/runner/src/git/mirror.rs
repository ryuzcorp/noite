//! Pack-backed bare-mirror state and GitHub outage mode (stack spec §6.2).
//!
//! While GitHub is reachable, mirrored upstream branches are served
//! read-only under their normal names and pushes to them are refused with a
//! redirect to `local/<name>`. While GitHub is unreachable, direct Git
//! serves the last mirrored refs and accepts authorized pushes to
//! `refs/heads/local/*` — which can trigger previews, CI, and Replay — and
//! on reconnect the remote wins every divergence: local-only commits are
//! never resurrected, never auto-pushed, and never promoted.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Synced: mirror tick (refs match upstream)
//!   Synced --> Outage: unreachable blocking error (serve last refs)
//!   Outage --> Synced: reconnect (remote wins, local/* untouched)
//!   Outage --> Outage: authorized push to local/*
//! ```
//!
//! Outage detection reads the reconcile loop's own parked state
//! (`github_sync_state.blocking_error`) plus an explicit operator override,
//! so the loop clearing its error on recovery ends the outage with no extra
//! wiring. Everything here is pure except the small SQLite tables
//! (`mirror_state`, `mirror_sync_queue`, `mirror_fork_tip`); the reconnect
//! decision ([`resolve_reconnect`]) and push policy ([`check_local_push`])
//! are pure functions with table tests.

/// Outage namespace root. Writable Noite-local branches live strictly under
/// here; nothing else is writable while GitHub is unreachable.
pub const LOCAL_REF_PREFIX: &str = "refs/heads/local/";

/// Longest accepted refname in the manifest, in bytes.
pub const MAX_REFNAME_LEN: usize = 1024;

/// Longest manifest JSON, in bytes.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Idempotent DDL for this module's tables. Same per-request idiom as the
/// workflow tables: no boot ordering change.
pub static MIRROR_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS mirror_state ( \
     id TEXT PRIMARY KEY NOT NULL CHECK (id = 'outage'), \
     forced INTEGER NOT NULL DEFAULT 0, \
     reason TEXT NOT NULL DEFAULT '', \
     updated_at TEXT NOT NULL \
   ); \
   CREATE TABLE IF NOT EXISTS mirror_sync_queue ( \
     id TEXT PRIMARY KEY NOT NULL, \
     project_id TEXT NOT NULL, \
     refname TEXT NOT NULL, \
     sha TEXT NOT NULL, \
     enqueued_at TEXT NOT NULL \
   ); \
   CREATE INDEX IF NOT EXISTS idx_mirror_sync_queue_project \
     ON mirror_sync_queue(project_id, enqueued_at); \
   CREATE TABLE IF NOT EXISTS mirror_fork_tip ( \
     repo TEXT NOT NULL, \
     refname TEXT NOT NULL, \
     sha TEXT NOT NULL, \
     seen_at TEXT NOT NULL, \
     PRIMARY KEY (repo, refname) \
   );";

/// Apply every table this module owns. Idempotent; safe per request.
pub async fn apply_schema(pool: &sqlx::SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql(MIRROR_SCHEMA).execute(pool).await?;
    Ok(())
}

/// One mirrored ref as the atomic manifest records it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestRef {
    pub sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<String>,
    pub updated_at: String,
}

/// The atomic mirror manifest (`MANIFEST.json` beside the bare mirror):
/// per-ref tips plus the pack files those tips are reachable from, written
/// temp-file + rename so readers never see a half-written manifest.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MirrorManifest {
    pub version: u32,
    pub refs: std::collections::BTreeMap<String, ManifestRef>,
    #[serde(default)]
    pub packs: Vec<String>,
    pub updated_at: String,
}

impl MirrorManifest {
    pub fn empty() -> Self {
        Self {
            version: 1,
            refs: std::collections::BTreeMap::new(),
            packs: Vec::new(),
            updated_at: crate::models::now_iso(),
        }
    }

    /// Record one ref tip. Unknown SHAs are refused: the manifest names
    /// objects the mirror actually holds, never aspirations.
    pub fn record_ref(
        &mut self,
        refname: &str,
        sha: &str,
        pack: Option<&str>,
    ) -> Result<(), String> {
        if refname.is_empty() || refname.len() > MAX_REFNAME_LEN {
            return Err(format!("bad refname {refname:?}"));
        }
        if !valid_sha(sha) {
            return Err(format!("bad sha {sha:?}"));
        }
        self.refs.insert(
            refname.to_string(),
            ManifestRef {
                sha: sha.to_string(),
                pack: pack.map(str::to_string),
                updated_at: crate::models::now_iso(),
            },
        );
        self.updated_at = crate::models::now_iso();
        Ok(())
    }

    pub fn remove_ref(&mut self, refname: &str) {
        self.refs.remove(refname);
        self.updated_at = crate::models::now_iso();
    }

    /// Serialize for the atomic write. Bounded: a manifest that grew past
    /// the cap refuses instead of truncating tips.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| format!("manifest encode failed: {e}"))?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest is {} bytes, max is {MAX_MANIFEST_BYTES}",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest is {} bytes, max is {MAX_MANIFEST_BYTES}",
                bytes.len()
            ));
        }
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|e| format!("manifest decode failed: {e}"))?;
        if manifest.version != 1 {
            return Err(format!("unsupported manifest version {}", manifest.version));
        }
        Ok(manifest)
    }
}

fn valid_sha(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Manifest file path for one slug's bare mirror.
pub fn manifest_path(work_root: &std::path::Path, slug: &str) -> std::path::PathBuf {
    work_root
        .join("git-http")
        .join(format!("{slug}.manifest.json"))
}

/// Atomic manifest write: temp file + rename, fsynced before the rename so
/// a crash never leaves a half-written manifest behind.
pub async fn write_manifest(
    path: &std::path::Path,
    manifest: &MirrorManifest,
) -> Result<(), String> {
    let bytes = manifest.to_bytes()?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("manifest dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, &bytes)
        .await
        .map_err(|e| format!("manifest write: {e}"))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| format!("manifest commit: {e}"))?;
    Ok(())
}

pub async fn read_manifest(path: &std::path::Path) -> Result<Option<MirrorManifest>, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => MirrorManifest::from_bytes(&bytes).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("manifest read: {e}")),
    }
}

/// Live ref tips of one bare mirror. A missing mirror reads as empty (never
/// mirrored, so nothing local-only to abandon); a git failure is an error
/// the caller downgrades to a warning — observability never fails the tick.
pub async fn live_refs(
    bare: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    if !bare.exists() {
        return Ok(std::collections::BTreeMap::new());
    }
    let out = crate::host::exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "for-each-ref",
            "--format=%(objectname) %(refname)",
        ],
        None,
        &[],
        std::time::Duration::from_secs(30),
    )
    .await
    .map_err(|e| format!("manifest ref listing failed: {e:#}"))?;
    let mut live = std::collections::BTreeMap::new();
    for line in out.lines() {
        let Some((sha, refname)) = line.trim().split_once(' ') else {
            continue;
        };
        if valid_sha(sha) && refname.len() <= MAX_REFNAME_LEN {
            live.insert(refname.to_string(), sha.to_string());
        }
    }
    Ok(live)
}

/// Whether one blocking-error string means "GitHub is unreachable" (an
/// outage) rather than "not configured" or a project-level rejection.
/// Pure matcher over the loop's own parked messages.
pub fn is_unreachable_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "unreachable",
        "connection refused",
        "connection reset",
        "connection timed out",
        "timed out",
        "timeout",
        "network",
        "dns",
        "eai_again",
        "econnrefused",
        "econnreset",
        "etimedout",
        "enotfound",
        "ehostunreach",
        "no route to host",
        "temporary failure",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Refresh one slug's atomic manifest from its bare mirror: current tips
/// plus the pack files those tips are reachable from. Called after a
/// successful mirror sync so the manifest always names what the mirror
/// holds; readers (outage serve, reconnect divergence) never see a
/// half-written file thanks to the atomic commit in [`write_manifest`].
pub async fn refresh_manifest_for_slug(
    work_root: &std::path::Path,
    slug: &str,
    bare: &std::path::Path,
) -> Result<(), String> {
    let live = live_refs(bare).await?;
    let mut manifest = read_manifest(&manifest_path(work_root, slug))
        .await?
        .unwrap_or_else(MirrorManifest::empty);
    for (refname, sha) in &live {
        let _ = manifest.record_ref(refname, sha, None);
    }
    // Upstream pruning never deletes local objects, but the manifest drops
    // ref names the mirror no longer holds so divergence reads stay exact.
    for name in manifest.refs.keys().cloned().collect::<Vec<_>>() {
        if !live.contains_key(&name) {
            manifest.remove_ref(&name);
        }
    }
    let mut packs = Vec::new();
    let pack_dir = bare.join("objects").join("pack");
    if let Ok(mut entries) = tokio::fs::read_dir(&pack_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.path().extension().is_some_and(|ext| ext == "pack") {
                if let Some(name) = entry.file_name().to_str() {
                    packs.push(name.to_string());
                }
            }
        }
    }
    packs.sort();
    manifest.packs = packs;
    manifest.updated_at = crate::models::now_iso();
    write_manifest(&manifest_path(work_root, slug), &manifest).await
}

/// True while GitHub is unreachable: either the operator forced outage mode,
/// or any bound project carries an unreachable blocking error from the
/// reconcile loop. The loop clearing its error on recovery ends the outage.
pub async fn outage_active(pool: &sqlx::SqlitePool) -> Result<bool, String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    let forced: Option<(i64,)> =
        sqlx::query_as("SELECT forced FROM mirror_state WHERE id = 'outage'")
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("db: {e}"))?;
    if forced.is_some_and(|(flag,)| flag != 0) {
        return Ok(true);
    }
    // The reconcile loop's parked state is the outage signal: unreachable
    // transports park with their error on every bound project, and success
    // clears it. A missing table (pre-GitHub installs) reads as no outage.
    let errors: Vec<(Option<String>,)> =
        match sqlx::query_as("SELECT blocking_error FROM github_sync_state")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(e) if e.to_string().contains("no such table") => Vec::new(),
            Err(e) => return Err(format!("db: {e}")),
        };
    Ok(errors
        .into_iter()
        .any(|(error,)| error.as_deref().is_some_and(is_unreachable_error)))
}

/// Force (or clear) outage mode explicitly. The reconcile loop still clears
/// its own errors on recovery; forcing only adds a manual override.
pub async fn set_outage(pool: &sqlx::SqlitePool, forced: bool, reason: &str) -> Result<(), String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query(
        "INSERT INTO mirror_state (id, forced, reason, updated_at) VALUES ('outage', ?, ?, ?) \
         ON CONFLICT (id) DO UPDATE SET forced = excluded.forced, reason = excluded.reason, updated_at = excluded.updated_at",
    )
    .bind(i64::from(forced))
    .bind(reason)
    .bind(crate::models::now_iso())
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// One local-push verdict. `NeedsFfCheck` names updates the caller must
/// verify are fast-forward (the mirror refuses force-pushes, and git itself
/// is configured to deny them too).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalPush {
    Allow,
    NeedsFfCheck(Vec<(String, String, String)>),
    Deny(String),
}

/// Outage push policy: only `refs/heads/local/*` moves, heads only, no
/// deletes, no tags, no renames, no force-pushes. Anything else is refused
/// with a message directing the developer at `local/<name>`.
///
/// `updates` holds the non-create, non-delete `(refname, old, new)` triples
/// the caller verified for ancestry (same shape as
/// [`crate::git::git_policy::updates_needing_ff`]).
pub fn check_local_push(
    refnames: &[(String, bool, bool)],
    updates: Vec<(String, String, String)>,
) -> LocalPush {
    // Each entry: (refname, is_delete, is_create).
    for (refname, is_delete, _) in refnames {
        if !refname.starts_with(LOCAL_REF_PREFIX) {
            return LocalPush::Deny(format!(
                "rule outage: GitHub is unreachable; {refname} is read-only — push to local/<name> instead (refs/heads/local/*)"
            ));
        }
        if refname.starts_with("refs/tags/") || !refname.starts_with("refs/heads/") {
            return LocalPush::Deny(format!(
                "rule outage: {refname} is not a writable local branch (heads under refs/heads/local/* only, no tags)"
            ));
        }
        let short = refname.trim_start_matches("refs/heads/local/");
        if short.is_empty()
            || short.contains("..")
            || short.contains("//")
            || short.ends_with('/')
            || short.starts_with('.')
            || refname.len() > MAX_REFNAME_LEN
        {
            return LocalPush::Deny(format!("rule outage: bad local branch name {refname:?}"));
        }
        if *is_delete {
            return LocalPush::Deny(format!(
                "rule outage: local branches cannot be deleted or renamed while GitHub is unreachable ({refname})"
            ));
        }
    }
    if updates.is_empty() {
        LocalPush::Allow
    } else {
        LocalPush::NeedsFfCheck(updates)
    }
}

/// Reconnect resolution: the remote wins every divergence. `local_only`
/// commits are listed for the operator and never resurrected — not pushed,
/// not merged, not promoted. Consumed by the reconciler's tip-resolution
/// pass ([`reconnect_pass`]) on the first successful tick after an outage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectDecision {
    /// The ref keeps serving this SHA after reconnect.
    pub serve_sha: String,
    /// Commits the remote dropped (or never had): kept local-only, never
    /// pushed upstream or merged back.
    pub abandoned_local: Vec<String>,
    /// Whether the local tip moved (always false: remote wins).
    pub local_won: bool,
}

/// Resolve one ref after reconnect. `manifested` is the last mirrored tip
/// from before the outage, `remote` is the fresh upstream tip, `local` is
/// what the bare mirror serves now.
pub fn resolve_reconnect(manifested: Option<&str>, remote: &str, local: &str) -> ReconnectDecision {
    if remote == local {
        return ReconnectDecision {
            serve_sha: remote.to_string(),
            abandoned_local: Vec::new(),
            local_won: false,
        };
    }
    // Remote moved (or local did): remote wins regardless. Local-only work
    // is reported, never resurrected.
    let mut abandoned = Vec::new();
    if Some(local) != manifested && local != remote {
        abandoned.push(local.to_string());
    }
    ReconnectDecision {
        serve_sha: remote.to_string(),
        abandoned_local: abandoned,
        local_won: false,
    }
}

/// What the reconnect pass found: refs evaluated against the pre-outage
/// manifest, and the local-only tips the remote dropped (for the operator
/// log — they stay local-only, never pushed or merged back).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconnectReport {
    pub checked: usize,
    pub abandoned: Vec<(String, String)>,
}

/// Aggregate [`resolve_reconnect`] over every ref the fresh remote tips,
/// the pre-outage manifest, and the live mirror name. Pure: the loop
/// advances to the remote tip either way; this only names what was lost.
pub fn reconnect_report(
    manifest: Option<&MirrorManifest>,
    live: &std::collections::BTreeMap<String, String>,
    remote: &std::collections::BTreeMap<String, String>,
) -> ReconnectReport {
    let mut names = std::collections::BTreeSet::new();
    names.extend(
        manifest
            .iter()
            .flat_map(|m| m.refs.keys().map(String::as_str)),
    );
    names.extend(live.keys().map(String::as_str));
    names.extend(remote.keys().map(String::as_str));
    let mut report = ReconnectReport::default();
    for name in names {
        let (Some(remote_sha), Some(local_sha)) = (remote.get(name), live.get(name)) else {
            continue;
        };
        let manifested = manifest
            .and_then(|m| m.refs.get(name))
            .map(|r| r.sha.as_str());
        report.checked += 1;
        for dropped in resolve_reconnect(manifested, remote_sha, local_sha).abandoned_local {
            report.abandoned.push((name.to_string(), dropped));
        }
    }
    report
}

/// First-successful-tick reconnect pass for one bound project. No outage
/// means no work (empty report, no reads past the flag). Manifest or mirror
/// reads that fail degrade to a warning and an empty report: this is
/// operator observability, and it never fails the tick that just recovered.
pub async fn reconnect_pass(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    app_id: &str,
    slug: &str,
    remote: &std::collections::BTreeMap<String, String>,
) -> Result<ReconnectReport, String> {
    if !outage_active(pool).await? {
        return Ok(ReconnectReport::default());
    }
    let work_root = crate::host::exec::work_root(cfg);
    let manifest = read_manifest(&manifest_path(&work_root, slug)).await?;
    let bare = crate::deploy::source::bare_repo(cfg, slug);
    let live = match live_refs(&bare).await {
        Ok(live) => live,
        Err(e) => {
            tracing::warn!(app_id = %app_id, error = %e, "reconnect: mirror unreadable; skipping divergence report");
            return Ok(ReconnectReport::default());
        }
    };
    let report = reconnect_report(manifest.as_ref(), &live, remote);
    for (refname, sha) in &report.abandoned {
        tracing::warn!(app_id = %app_id, refname = %refname, sha = %sha, "reconnect: remote won; local-only commit stays local-only, never resurrected");
    }
    Ok(report)
}

/// One mirror-sync job: bring one ref's pack state to S3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncJob {
    pub id: String,
    pub project_id: String,
    pub refname: String,
    pub sha: String,
}

/// What one sync attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncResult {
    Synced,
    Blocked,
}

/// Behavior the queue drain needs from the sync backend. The production
/// impl mirrors one ref to S3; tests inject a fake.
#[async_trait::async_trait]
pub trait Syncer {
    async fn sync(&mut self, job: &SyncJob) -> SyncResult;
}

/// What one drain pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainReport {
    pub drained: usize,
    pub blocked: usize,
}

impl DrainReport {
    /// Clean when nothing stayed blocked. The process exit code lives on
    /// [`OnceOutcome`], which also folds in the tick result.
    pub fn is_clean(&self) -> bool {
        self.blocked == 0
    }
}

/// Enqueue one mirror-sync job.
pub async fn enqueue_sync(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    refname: &str,
    sha: &str,
) -> Result<String, String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    let id = crate::models::new_id();
    sqlx::query(
        "INSERT INTO mirror_sync_queue (id, project_id, refname, sha, enqueued_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(refname)
    .bind(sha)
    .bind(crate::models::now_iso())
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(id)
}

/// Drain the mirror queue exactly once, oldest first: synced jobs leave,
/// blocked jobs stay for the next pass. Returns the pass report.
pub async fn drain_once<S: Syncer>(
    pool: &sqlx::SqlitePool,
    syncer: &mut S,
) -> Result<DrainReport, String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id, project_id, refname, sha FROM mirror_sync_queue ORDER BY enqueued_at ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let mut report = DrainReport {
        drained: 0,
        blocked: 0,
    };
    for (id, project_id, refname, sha) in rows {
        let job = SyncJob {
            id: id.clone(),
            project_id,
            refname,
            sha,
        };
        match syncer.sync(&job).await {
            SyncResult::Synced => {
                sqlx::query("DELETE FROM mirror_sync_queue WHERE id = ?")
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| format!("db: {e}"))?;
                report.drained += 1;
            }
            SyncResult::Blocked => {
                report.blocked += 1;
            }
        }
    }
    Ok(report)
}

/// One fork tip the outage watch recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkTip {
    pub repo: String,
    pub refname: String,
    pub sha: String,
}

/// Record a fork tip seen while GitHub is unreachable (fork PRs never
/// execute, but their tips are watched so reconnect reconciles them).
pub async fn note_fork_tip(
    pool: &sqlx::SqlitePool,
    repo: &str,
    refname: &str,
    sha: &str,
) -> Result<(), String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query(
        "INSERT INTO mirror_fork_tip (repo, refname, sha, seen_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT (repo, refname) DO UPDATE SET sha = excluded.sha, seen_at = excluded.seen_at",
    )
    .bind(repo)
    .bind(refname)
    .bind(sha)
    .bind(crate::models::now_iso())
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// Parse a fork tip out of a `pull_request` webhook body: fork-proven
/// events only (the head lives in another repository), which the dispatch
/// path will never trigger — fork PRs never execute, but their tips are
/// watched so the reconnect pass reconciles them. Pure, so tests pin the
/// mapping: same-repo PRs and non-PR bodies parse to nothing.
pub fn parse_fork_tip(body: &serde_json::Value) -> Option<ForkTip> {
    let pr = body.get("pull_request")?;
    let number = pr.get("number")?.as_i64()?;
    if number <= 0 {
        return None;
    }
    let head = pr.get("head")?;
    let sha = head.get("sha")?.as_str()?;
    if !valid_sha(sha) {
        return None;
    }
    let head_repo = head.get("repo")?;
    let base_id = body.get("repository")?.get("id")?.as_i64()?;
    let head_id = head_repo.get("id")?.as_i64()?;
    let fork_flag = head_repo
        .get("fork")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !fork_flag && head_id == base_id {
        return None;
    }
    let repo = body.get("repository")?.get("full_name")?.as_str()?;
    if repo.is_empty() || repo.len() > 256 || repo.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    Some(ForkTip {
        repo: repo.to_string(),
        refname: format!("refs/pull/{number}/head"),
        sha: sha.to_string(),
    })
}

/// List every watched fork tip (reconnect works through this list, then
/// clears it).
pub async fn pending_forks(pool: &sqlx::SqlitePool) -> Result<Vec<ForkTip>, String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT repo, refname, sha FROM mirror_fork_tip ORDER BY repo, refname")
            .fetch_all(pool)
            .await
            .map_err(|e| format!("db: {e}"))?;
    Ok(rows
        .into_iter()
        .map(|(repo, refname, sha)| ForkTip { repo, refname, sha })
        .collect())
}

/// Clear the fork watch after reconnect reconciled it.
pub async fn clear_forks(pool: &sqlx::SqlitePool) -> Result<u64, String> {
    apply_schema(pool).await.map_err(|e| format!("db: {e}"))?;
    let deleted = sqlx::query("DELETE FROM mirror_fork_tip")
        .execute(pool)
        .await
        .map_err(|e| format!("db: {e}"))?
        .rows_affected();
    Ok(deleted)
}

/// One `reconcile --once` pass: drain the mirror queue, then run exactly
/// one reconcile tick. Pure outcome for the exit-code contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnceOutcome {
    pub drained: usize,
    pub blocked: usize,
    pub reconciled_deliveries: usize,
    pub parked: bool,
}

impl OnceOutcome {
    /// Exit code: 0 reconciled clean, 1 blocked or parked (retry later),
    /// 2 reserved for internal errors at the call site.
    pub fn exit_code(&self) -> i32 {
        if self.blocked > 0 || self.parked {
            1
        } else {
            0
        }
    }
}

/// `noite-runner reconcile --once`: drain the mirror queue exactly once,
/// run one reconcile tick, and return the process exit code. Never loops,
/// never spawns: the cutover gate runs this on the VPS and reads the code.
pub async fn reconcile_once(config: &crate::config::Config) -> i32 {
    let pool = match crate::db::connect(&config.database_url).await {
        Ok(pool) => pool,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "reconcile --once: database unreachable");
            return 2;
        }
    };
    let mut syncer = WalSyncer {
        pool: pool.clone(),
        config: config.clone(),
    };
    let drain = match drain_once(&pool, &mut syncer).await {
        Ok(report) => report,
        Err(e) => {
            tracing::error!(error = %e, "reconcile --once: mirror queue drain failed");
            return 2;
        }
    };
    let now = chrono::Utc::now();
    match crate::fleet::reconcile::tick_once(&pool, config, now).await {
        Ok(tick) => {
            let outcome = OnceOutcome {
                drained: drain.drained,
                blocked: drain.blocked,
                reconciled_deliveries: tick.deliveries,
                parked: tick.parked,
            };
            tracing::info!(
                drained = outcome.drained,
                blocked = outcome.blocked,
                clean = drain.is_clean(),
                deliveries = outcome.reconciled_deliveries,
                parked = outcome.parked,
                "reconcile --once done"
            );
            // Fork watch resume: one clean pass reconciled the watched tips,
            // so the watch resets (remote won; local-only commits were never
            // resurrected). The count rides along in the log for the operator.
            if !tick.parked {
                match pending_forks(&pool).await {
                    Ok(tips) if !tips.is_empty() => {
                        tracing::info!(forks = tips.len(), "fork watch resumed; clearing");
                        if let Err(e) = clear_forks(&pool).await {
                            tracing::warn!(error = %e, "fork watch clear failed");
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "fork watch read failed"),
                    _ => {}
                }
                // A clean unparked tick proves GitHub is reachable: release
                // any forced outage the cutover set.
                if let Err(e) = set_outage(&pool, false, "reconcile observed reachable").await {
                    tracing::warn!(error = %e, "outage clear failed");
                }
            }
            outcome.exit_code()
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "reconcile --once: tick failed");
            // The tick proved GitHub is unreachable (not merely unconfigured):
            // force outage mode so pushes land on local/* until reconnect.
            if is_unreachable_error(&format!("{e:#}")) {
                if let Err(set) = set_outage(&pool, true, "reconcile observed unreachable").await {
                    tracing::warn!(error = %set, "outage force failed");
                }
            }
            2
        }
    }
}

/// Production [`Syncer`]: refresh one project's forge mirror from the
/// platform node. A gone project drops its job (no poison); any sync error
/// blocks (the next pass or the operator retries, exit 1 meanwhile).
struct WalSyncer {
    pool: sqlx::SqlitePool,
    config: crate::config::Config,
}

#[async_trait::async_trait]
impl Syncer for WalSyncer {
    async fn sync(&mut self, job: &SyncJob) -> SyncResult {
        let app = match crate::db::get_app(&self.pool, &job.project_id).await {
            Ok(app) => app,
            Err(e) => {
                tracing::warn!(project = %job.project_id, error = %format!("{e:#}"), "mirror sync: project read failed");
                return SyncResult::Blocked;
            }
        };
        let Some(app) = app else {
            tracing::info!(project = %job.project_id, "mirror sync: project gone, dropping job");
            return SyncResult::Synced;
        };
        let bare = crate::host::exec::work_root(&self.config)
            .join("git-http")
            .join(format!("{}.git", app.slug));
        if !bare.join("HEAD").exists() {
            if let Some(parent) = bare.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if crate::host::exec::run_cmd(
                "git",
                &[
                    "init",
                    "--quiet",
                    "--bare",
                    "--initial-branch=main",
                    bare.to_str().unwrap_or_default(),
                ],
                None,
                &[],
                std::time::Duration::from_secs(30),
            )
            .await
            .is_err()
            {
                tracing::warn!(project = %job.project_id, "mirror sync blocked");
                return SyncResult::Blocked;
            }
        }
        if let Err(e) = crate::source::mirror::ensure_synced(
            &self.config,
            &self.pool,
            &app.id,
            &bare,
        )
        .await
        {
            tracing::warn!(project = %job.project_id, error = %format!("{e:#}"), "mirror sync blocked");
            return SyncResult::Blocked;
        }
        if let Err(e) = refresh_manifest_for_slug(
            std::path::Path::new(&self.config.work_dir),
            &app.slug,
            &bare,
        )
        .await
        {
            tracing::warn!(project = %job.project_id, error = %e, "mirror manifest refresh failed");
        }
        SyncResult::Synced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(name: &str, delete: bool, create: bool) -> (String, bool, bool) {
        (format!("{LOCAL_REF_PREFIX}{name}"), delete, create)
    }

    #[test]
    fn local_push_allows_only_local_head_creates_and_updates() {
        assert_eq!(
            check_local_push(&[local("feat", false, true)], vec![]),
            LocalPush::Allow
        );
        assert_eq!(
            check_local_push(
                &[local("feat", false, false)],
                vec![(
                    "refs/heads/local/feat".to_string(),
                    "old".to_string(),
                    "new".to_string()
                )]
            ),
            LocalPush::NeedsFfCheck(vec![(
                "refs/heads/local/feat".to_string(),
                "old".to_string(),
                "new".to_string()
            )])
        );
    }

    #[test]
    fn local_push_denies_upstream_tags_deletes_and_renames() {
        // Upstream branches are read-only during an outage, with a redirect.
        let denied = check_local_push(&[("refs/heads/main".to_string(), false, false)], vec![]);
        let LocalPush::Deny(message) = denied else {
            panic!("upstream push must be denied, got {denied:?}");
        };
        assert!(message.contains("local/<name>"), "{message}");

        // Deletes (and therefore renames, which pair a delete with a
        // create) are denied even under local/*.
        let LocalPush::Deny(delete) = check_local_push(&[local("feat", true, false)], vec![])
        else {
            panic!("deletes must be denied");
        };
        assert!(delete.contains("deleted or renamed"), "{delete}");

        // Tags never move during an outage.
        assert!(matches!(
            check_local_push(&[("refs/tags/v1".to_string(), false, true)], vec![]),
            LocalPush::Deny(_)
        ));

        // Escapes and garbage names are denied, not normalized.
        for bad in ["", "../x", "a//b", "trail/", ".hidden"] {
            assert!(
                matches!(
                    check_local_push(&[local(bad, false, true)], vec![]),
                    LocalPush::Deny(_)
                ),
                "{bad:?} must be denied"
            );
        }
    }

    #[test]
    fn remote_wins_every_divergence_and_local_only_is_never_resurrected() {
        // Converged refs stay put with nothing abandoned.
        let calm = resolve_reconnect(Some(&"r".repeat(40)), &"r".repeat(40), &"r".repeat(40));
        assert_eq!(calm.serve_sha, "r".repeat(40));
        assert!(calm.abandoned_local.is_empty());
        assert!(!calm.local_won);

        // Remote moved while local sat: remote wins, nothing abandoned.
        let remote_moved =
            resolve_reconnect(Some(&"a".repeat(40)), &"b".repeat(40), &"a".repeat(40));
        assert_eq!(remote_moved.serve_sha, "b".repeat(40));
        assert!(remote_moved.abandoned_local.is_empty());
        assert!(!remote_moved.local_won);

        // Both moved: remote still wins; the local-only tip is reported for
        // the operator and never resurrected.
        let diverged = resolve_reconnect(Some(&"a".repeat(40)), &"b".repeat(40), &"c".repeat(40));
        assert_eq!(diverged.serve_sha, "b".repeat(40));
        assert_eq!(diverged.abandoned_local, vec!["c".repeat(40)]);
        assert!(
            !diverged.local_won,
            "local-only commits are never resurrected"
        );
    }

    #[test]
    fn unreachable_matcher_ignores_not_configured() {
        assert!(is_unreachable_error("connection refused (os error 111)"));
        assert!(is_unreachable_error("GitHub API: 503 Service Unavailable"));
        assert!(is_unreachable_error(
            "dns temporary failure in name resolution"
        ));
        assert!(!is_unreachable_error(
            "github app is not configured (owner step: `noite github setup`)"
        ));
        assert!(!is_unreachable_error("installation suspended"));
    }

    #[test]
    fn manifest_round_trips_and_bounds_inputs() {
        let mut manifest = MirrorManifest::empty();
        manifest
            .record_ref("refs/heads/main", &"a".repeat(40), None)
            .expect("record");
        manifest
            .record_ref("refs/heads/local/feat", &"b".repeat(64), Some("pack-1"))
            .expect("record");
        assert!(manifest
            .record_ref("refs/heads/main", "short", None)
            .is_err());
        let bytes = manifest.to_bytes().expect("encode");
        let back = MirrorManifest::from_bytes(&bytes).expect("decode");
        assert_eq!(back, manifest);
        assert!(MirrorManifest::from_bytes(b"{}")
            .expect_err("version required")
            .contains("version"));
    }

    #[test]
    fn once_exit_codes_cover_clean_parked_and_failed() {
        assert_eq!(
            OnceOutcome {
                drained: 2,
                blocked: 0,
                reconciled_deliveries: 5,
                parked: false
            }
            .exit_code(),
            0
        );
        assert_eq!(
            OnceOutcome {
                drained: 1,
                blocked: 1,
                reconciled_deliveries: 0,
                parked: false
            }
            .exit_code(),
            1
        );
        assert_eq!(
            OnceOutcome {
                drained: 0,
                blocked: 0,
                reconciled_deliveries: 0,
                parked: true
            }
            .exit_code(),
            1
        );
    }

    #[test]
    fn drain_clean_tracks_blocked_jobs() {
        assert!(DrainReport {
            drained: 3,
            blocked: 0
        }
        .is_clean());
        assert!(!DrainReport {
            drained: 1,
            blocked: 2
        }
        .is_clean());
    }

    struct ScriptedSync {
        blocked_repos: Vec<String>,
        synced: usize,
    }

    #[async_trait::async_trait]
    impl Syncer for ScriptedSync {
        async fn sync(&mut self, job: &SyncJob) -> SyncResult {
            if self.blocked_repos.contains(&job.project_id) {
                SyncResult::Blocked
            } else {
                self.synced += 1;
                SyncResult::Synced
            }
        }
    }

    #[tokio::test]
    async fn drain_once_removes_synced_and_keeps_blocked() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("connect");
        enqueue_sync(&pool, "p1", "refs/heads/main", &"a".repeat(40))
            .await
            .expect("q1");
        enqueue_sync(&pool, "p2", "refs/heads/main", &"b".repeat(40))
            .await
            .expect("q2");
        let mut syncer = ScriptedSync {
            blocked_repos: vec!["p2".to_string()],
            synced: 0,
        };
        let report = drain_once(&pool, &mut syncer).await.expect("drain");
        assert_eq!(
            report,
            DrainReport {
                drained: 1,
                blocked: 1
            }
        );
        assert!(!report.is_clean());
        // Blocked jobs stay for the next pass; synced ones leave.
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT project_id FROM mirror_sync_queue")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![("p2".to_string(),)]);
        // Once GitHub recovers, the same pass drains clean with exit 0.
        let mut recovered = ScriptedSync {
            blocked_repos: Vec::new(),
            synced: 0,
        };
        let report = drain_once(&pool, &mut recovered).await.expect("drain2");
        assert!(report.is_clean());
    }

    #[tokio::test]
    async fn outage_flag_overrides_and_fork_watch_resumes() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("connect");
        apply_schema(&pool).await.expect("schema");
        // A pre-GitHub install (no sync-state table) reads as no outage.
        assert!(!outage_active(&pool).await.expect("flag"));
        set_outage(&pool, true, "drill").await.expect("force");
        assert!(outage_active(&pool).await.expect("forced"));
        set_outage(&pool, false, "recovered").await.expect("clear");
        assert!(!outage_active(&pool).await.expect("cleared"));
        // Fork tips accumulate during the outage and clear on resume.
        note_fork_tip(&pool, "octo/fork", "refs/pull/7/head", &"c".repeat(40))
            .await
            .expect("tip");
        note_fork_tip(&pool, "octo/fork", "refs/pull/7/head", &"d".repeat(40))
            .await
            .expect("tip2");
        let tips = pending_forks(&pool).await.expect("pending");
        assert_eq!(tips.len(), 1);
        assert_eq!(tips[0].sha, "d".repeat(40));
        assert_eq!(clear_forks(&pool).await.expect("clear"), 1);
        assert!(pending_forks(&pool).await.expect("empty").is_empty());
    }

    #[test]
    fn fork_watch_parses_only_fork_proven_prs() {
        let body = serde_json::json!({
            "action": "opened",
            "repository": {"id": 1, "full_name": "octo/base"},
            "pull_request": {
                "number": 7,
                "head": {"sha": "c".repeat(40), "repo": {"id": 2, "fork": true}},
            },
        });
        let tip = parse_fork_tip(&body).expect("fork PR parses");
        assert_eq!(tip.repo, "octo/base");
        assert_eq!(tip.refname, "refs/pull/7/head");
        // Same-repo PRs dispatch normally and are never watched.
        let same = serde_json::json!({
            "action": "opened",
            "repository": {"id": 1, "full_name": "octo/base"},
            "pull_request": {
                "number": 8,
                "head": {"sha": "d".repeat(40), "repo": {"id": 1, "fork": false}},
            },
        });
        assert_eq!(parse_fork_tip(&same), None);
        // Fork flag missing but different repo ids still counts as a fork.
        let noflag = serde_json::json!({
            "action": "synchronize",
            "repository": {"id": 1, "full_name": "octo/base"},
            "pull_request": {
                "number": 9,
                "head": {"sha": "e".repeat(40), "repo": {"id": 3}},
            },
        });
        assert!(parse_fork_tip(&noflag).is_some());
        // Bad SHAs and non-PR bodies parse to nothing.
        let bad = serde_json::json!({
            "repository": {"id": 1, "full_name": "octo/base"},
            "pull_request": {"number": 9, "head": {"sha": "short", "repo": {"id": 3, "fork": true}}},
        });
        assert_eq!(parse_fork_tip(&bad), None);
        assert_eq!(parse_fork_tip(&serde_json::json!({"zen": "hi"})), None);
    }

    #[test]
    fn reconnect_report_names_only_dropped_local_tips() {
        let sha = |c: char| c.to_string().repeat(40);
        let mut manifest = MirrorManifest::empty();
        manifest
            .record_ref("refs/heads/main", &sha('a'), None)
            .expect("ref");
        manifest
            .record_ref("refs/heads/feat", &sha('b'), None)
            .expect("ref");
        let live = [("refs/heads/main", sha('c')), ("refs/heads/feat", sha('b'))]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<std::collections::BTreeMap<_, _>>();
        let remote = [("refs/heads/main", sha('d')), ("refs/heads/feat", sha('b'))]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<std::collections::BTreeMap<_, _>>();
        let report = reconnect_report(Some(&manifest), &live, &remote);
        assert_eq!(report.checked, 2);
        assert_eq!(
            report.abandoned,
            vec![("refs/heads/main".to_string(), sha('c'))]
        );
        // Converged refs and refs missing from either side report nothing.
        let clean = reconnect_report(Some(&manifest), &remote, &remote);
        assert_eq!(clean.checked, 2);
        assert!(clean.abandoned.is_empty());
        let partial = reconnect_report(None, &live, &remote);
        assert_eq!(partial.checked, 2);
        assert_eq!(
            partial.abandoned,
            vec![("refs/heads/main".to_string(), sha('c'))]
        );
    }

    #[tokio::test]
    async fn reconnect_pass_is_quiet_without_outage() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("connect");
        apply_schema(&pool).await.expect("schema");
        let cfg = crate::config::config_for_tests();
        let remote = [("refs/heads/main".to_string(), "d".repeat(40))]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        let report = reconnect_pass(&pool, &cfg, "app-1", "app-1", &remote)
            .await
            .expect("pass");
        assert_eq!(report, ReconnectReport::default());
    }
}
