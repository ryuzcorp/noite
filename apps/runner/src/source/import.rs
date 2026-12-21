//! One-shot legacy source migration: import → verify → cutover → purge.
//!
//! Existing installs (noite.now, outer-vps, self-hosters) hold project
//! source in the legacy S3 tip-bundle layout (`git/<slug>/MANIFEST.json`
//! plus `git/<slug>/<ref>/<sha>.bundle`). The platform node serves only
//! Artifacts repos, so the upgrade imports each project's refs once at boot,
//! verifies every legacy ref resolves to the same sha on the node, and cuts
//! reads/writes over. There is no long dual-read window: the importer code
//! is deleted in a later release.
//!
//! ```text
//! stateDiagram-v2
//!     [*] --> pending: legacy MANIFEST.json exists
//!     pending --> imported: bundle posted to an empty node repo
//!     pending --> verified: node refs already match (resume / no-op)
//!     pending --> failed: unreadable manifest, missing bundle, oversize repo, node error
//!     imported --> verified: every legacy ref matches on the node
//!     imported --> failed: post-import refs differ
//!     failed --> imported: next boot retries the post
//!     failed --> verified: refs match on re-check (hand-migrated)
//!     failed --> failed: still broken (detail overwritten)
//!     verified --> [*]: terminal; later boots skip the project
//! ```
//!
//! | from \ to | pending | imported | verified | failed |
//! |---|---|---|---|---|
//! | pending | — | post ok | refs match | any error |
//! | imported | — | — | refs match | refs differ / error |
//! | failed | — | retry post ok | refs match | still broken |
//! | verified | — | — | — | — (terminal) |
//!
//! Rows live in `source_import` (SQLite, `schema.source.sql`), written only
//! by the guarded [`transition`] below. Preview environments need no
//! separate handling: branch environments track refs in the same project
//! repo (`env.git_ref`), so migrating every ref of every project repo
//! carries them along.
//!
//! Boot ([`run_boot_migration`]) runs after the platform node is ready and
//! before the socket binds: for every live project whose node repo is empty
//! or missing while a legacy manifest exists, it materializes all refs from
//! the tip bundles into one `git bundle create --all` and POSTs it to the
//! node's `import-bundle`. Bounded concurrency (2), resumable after a crash
//! (a crash leaves `pending`/`imported`/`failed`, the next boot re-attempts;
//! a `verified` row is a no-op), idempotent (an already-matching node repo
//! verifies without posting), and loud per-project failure that never blocks
//! other projects. Repos over the node's 1 GiB import cap fail with the
//! manual path instead of a truncated import.
//!
//! The git routes refuse every non-`verified` row ([`require_imported`])
//! with a clear error until the project resolves. Purging the legacy `git/`
//! prefixes is a separate explicit operator step
//! (`noite admin source purge-legacy`, [`purge_legacy`]): it refuses unless
//! every row is `verified`, re-checks refs live per project, then deletes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::git::git_store::GitWal;
use crate::host::exec;
use crate::models::App;

use super::client::ArtifactsHost;
use super::identity::{self, NAMESPACE};

/// The whole source-plane schema (shared with the webhook delivery log; both
/// `ensure_schema` entry points are idempotent).
pub const IMPORT_SCHEMA: &str = include_str!("../../schema.source.sql");

/// Node-side cap on one `import-bundle` body (contract §2): a larger legacy
/// repo fails with the manual path instead of a truncated import.
pub const MAX_IMPORT_BYTES: u64 = 1024 * 1024 * 1024;

/// How long the boot sweep waits for the platform node before giving up for
/// this boot (rows stay as they are; the next boot retries).
const READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// At most this many projects import concurrently (matches the node's own
/// 2-clone import ceiling).
const IMPORT_CONCURRENCY: usize = 2;

/// One project's migration state. Wire strings are the lowercase names;
/// [`transition`] is the only writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportState {
    Pending,
    Imported,
    Verified,
    Failed,
}

impl ImportState {
    /// Wire spelling (`pending`/`imported`/`verified`/`failed`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Imported => "imported",
            Self::Verified => "verified",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "imported" => Some(Self::Imported),
            "verified" => Some(Self::Verified),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Legal predecessors of a transition *to* `self`: the guarded writer
    /// refuses anything else. `Verified` is terminal (later boots skip the
    /// project); nothing returns to `Pending` (rows are born pending, a
    /// retry re-attempts from `failed`).
    pub fn predecessors(self) -> &'static [ImportState] {
        match self {
            // Born, never returned to.
            Self::Pending => &[],
            Self::Imported => &[ImportState::Pending, ImportState::Failed],
            Self::Verified => &[
                ImportState::Pending,
                ImportState::Imported,
                ImportState::Failed,
            ],
            Self::Failed => &[
                ImportState::Pending,
                ImportState::Imported,
                ImportState::Failed,
            ],
        }
    }
}

/// Whether the guarded [`transition`] write landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Applied,
    Refused,
}

/// One project's migration row, as `admin source status` serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMigration {
    pub app_id: String,
    pub slug: String,
    pub state: ImportState,
    pub detail: String,
    pub updated_at: String,
}

/// Apply [`IMPORT_SCHEMA`] on a pool. Idempotent; safe on every boot.
pub async fn ensure_schema(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::Executor::execute(&mut *conn, sqlx::raw_sql(IMPORT_SCHEMA)).await?;
    Ok(())
}

fn now_utc() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `true` when the database error is just the migration table not existing
/// yet: the boot sweep creates it before serving, but direct handler tests
/// (and a fresh database whose sweep has not run) have no rows to consult —
/// and no rows means nothing to migrate, so the gate passes instead of
/// failing those reads closed.
fn is_missing_table(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(db) => db.message().contains("no such table: source_import"),
        _ => false,
    }
}

async fn find_row(
    pool: &sqlx::SqlitePool,
    app_id: &str,
) -> Result<Option<ProjectMigration>, sqlx::Error> {
    let row: Option<(String, String, String, String, String)> = match sqlx::query_as(
        "SELECT app_id, slug, state, detail, updated_at FROM source_import WHERE app_id = ? LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    {
        Err(e) if is_missing_table(&e) => None,
        other => other?,
    };
    let Some((app_id, slug, state, detail, updated_at)) = row else {
        return Ok(None);
    };
    // An unknown state string is not a missing row: surface it as a decode
    // failure rather than silently dropping the project.
    let Some(state) = ImportState::parse(&state) else {
        return Err(sqlx::Error::Decode(
            format!("unknown source_import state for {app_id}").into(),
        ));
    };
    Ok(Some(ProjectMigration {
        app_id,
        slug,
        state,
        detail,
        updated_at,
    }))
}

/// Every migration row, oldest first.
pub async fn list_rows(pool: &sqlx::SqlitePool) -> Result<Vec<ProjectMigration>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, String)> = match sqlx::query_as(
        "SELECT app_id, slug, state, detail, updated_at FROM source_import ORDER BY updated_at ASC",
    )
    .fetch_all(pool)
    .await
    {
        // No table, no rows (see `is_missing_table`).
        Err(e) if is_missing_table(&e) => Vec::new(),
        other => other?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for (app_id, slug, state, detail, updated_at) in rows {
        let Some(state) = ImportState::parse(&state) else {
            return Err(sqlx::Error::Decode(
                format!("unknown source_import state for {app_id}").into(),
            ));
        };
        out.push(ProjectMigration {
            app_id,
            slug,
            state,
            detail,
            updated_at,
        });
    }
    Ok(out)
}

/// Insert the `pending` row for a project that needs migration, or keep the
/// existing row when a crash left one behind.
async fn ensure_row(pool: &sqlx::SqlitePool, app_id: &str, slug: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO source_import (app_id, slug, state, detail, updated_at) VALUES (?, ?, 'pending', '', ?) \
         ON CONFLICT (app_id) DO NOTHING",
    )
    .bind(app_id)
    .bind(slug)
    .bind(now_utc())
    .execute(pool)
    .await?;
    Ok(())
}

/// Guarded writer: moves `app_id` to `to` (with `detail`) only from one of
/// [`ImportState::predecessors`]`(to)`. Reports [`Transition::Refused`]
/// instead of overwriting a state the transition table forbids.
pub async fn transition(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    to: ImportState,
    detail: &str,
) -> Result<Transition, sqlx::Error> {
    // Dynamic `IN (...)` over a caller-built placeholder list: every element
    // is a `?` and every bound value is a closed enum spelling, so the shape
    // is injection-free by construction (audited: no input reaches the SQL).
    let predecessors: Vec<&str> = to.predecessors().iter().map(|s| s.as_str()).collect();
    let placeholders = predecessors
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "UPDATE source_import SET state = ?, detail = ?, updated_at = ? \
         WHERE app_id = ? AND state IN ({placeholders})"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(to.as_str())
        .bind(detail)
        .bind(now_utc())
        .bind(app_id);
    for predecessor in &predecessors {
        query = query.bind(predecessor);
    }
    let done = query.execute(pool).await?.rows_affected();
    Ok(if done == 1 {
        Transition::Applied
    } else {
        Transition::Refused
    })
}

/// Gate for the git routes (`info/refs`, `upload-pack`, `receive-pack`): a
/// project with no migration row (never held legacy data, or created on the
/// node directly) and a `verified` project pass; anything else refuses with
/// a clear error. Disabled entirely while the source plane is off (legacy
/// serving is untouched then).
pub async fn require_imported(
    cfg: &Config,
    pool: &sqlx::SqlitePool,
    app_id: &str,
) -> Result<(), (StatusCode, String)> {
    if !cfg.source_enabled {
        return Ok(());
    }
    let row = find_row(pool, app_id).await.map_err(|e| {
        tracing::warn!(app_id, error = %format!("{e:#}"), "import gate: row read failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_string(),
        )
    })?;
    match row {
        None => Ok(()),
        Some(row) if row.state == ImportState::Verified => Ok(()),
        Some(row) if row.state == ImportState::Failed => Err((
            StatusCode::CONFLICT,
            format!(
                "source migration for this project failed: {}; resolve it (see `noite admin source status`), then retry",
                row.detail
            ),
        )),
        Some(_) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "source migration for this project has not finished yet; retry shortly".to_string(),
        )),
    }
}

/// Boot entry point: import every project that still holds legacy source,
/// then return. Never fails the boot — per-project failures log loudly and
/// leave the row for the git gate and the next boot — but a missing node or
/// database error fails loudly here (the next boot retries everything).
pub async fn run_boot_migration(state: &crate::AppState) {
    match sweep(&state.pool, &state.config, &state.wal).await {
        Ok(report) => {
            if report.failed > 0 {
                tracing::error!(?report, "legacy source migration sweep left failures; those projects' git routes refuse until a later boot resolves them");
            } else {
                tracing::info!(?report, "legacy source migration sweep done");
            }
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "legacy source migration sweep failed; git routes for unmigrated projects refuse until a later boot resolves them");
        }
    }
}

/// What one boot sweep did, for the boot log and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    /// Projects examined.
    pub attempted: usize,
    /// Projects that verified this boot (fresh import or re-check).
    pub migrated: usize,
    /// Projects with nothing to do (no legacy data, already verified).
    pub skipped: usize,
    /// Projects that failed loudly (row carries the detail).
    pub failed: usize,
}

/// One boot sweep over every live project. See [`run_boot_migration`].
pub async fn sweep(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    wal: &GitWal,
) -> anyhow::Result<SweepReport> {
    ensure_schema(pool).await?;
    wait_ready(cfg, pool).await?;
    let apps = crate::db::list_all_apps(pool).await?;
    let mut report = SweepReport {
        attempted: apps.len(),
        migrated: 0,
        skipped: 0,
        failed: 0,
    };
    if apps.is_empty() {
        return Ok(report);
    }
    let host = super::platform::host_client(pool, cfg).await?;
    let semaphore = Arc::new(Semaphore::new(IMPORT_CONCURRENCY));
    let mut tasks = Vec::with_capacity(apps.len());
    for app in apps {
        let permit = semaphore.clone().acquire_owned().await?;
        let pool = pool.clone();
        let cfg = cfg.clone();
        let wal = wal.clone();
        let host = host.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = permit;
            let outcome = migrate_one(&pool, &cfg, &wal, &host, &app).await;
            (app.id.clone(), app.slug.clone(), outcome)
        }));
    }
    for task in tasks {
        let (id, slug, outcome) = task.await?;
        match outcome {
            MigrationOutcome::Skipped => report.skipped += 1,
            MigrationOutcome::Migrated => report.migrated += 1,
            MigrationOutcome::Failed(detail) => {
                report.failed += 1;
                tracing::error!(app_id = %id, slug = %slug, %detail, "legacy source migration failed; this project's git routes refuse until it resolves");
            }
        }
    }
    Ok(report)
}

/// Poll the node's control API until it answers or the deadline passes. No
/// fixed sleeps (a paused clock would break a real subprocess boot): the
/// loop yields between attempts and the timeout bounds a node that never
/// comes up.
async fn wait_ready(cfg: &Config, pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    let host = super::platform::host_client(pool, cfg).await?;
    let outcome = tokio::time::timeout(READINESS_TIMEOUT, async {
        loop {
            if host.reachable().await {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    match outcome {
        Ok(()) => Ok(()),
        Err(_) => anyhow::bail!(
            "platform node never became ready within {}s",
            READINESS_TIMEOUT.as_secs()
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MigrationOutcome {
    /// Nothing to do: no legacy manifest, empty manifest, or already verified.
    Skipped,
    /// The project verified this boot (fresh import or re-check).
    Migrated,
    /// Loud per-project failure; the row carries the detail.
    Failed(String),
}

/// Migrate one project: legacy manifest → tip bundles → one full-history
/// bundle → `import-bundle` → ref-for-ref verify. Holds the project's WAL
/// lock throughout so a legacy-path writer cannot move a ref between the
/// manifest read and the verify.
async fn migrate_one(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    wal: &GitWal,
    host: &ArtifactsHost,
    app: &App,
) -> MigrationOutcome {
    let failed = |detail: String| async move {
        if let Err(e) = fail_row(pool, &app.id, &app.slug, &detail).await {
            tracing::warn!(app_id = %app.id, error = %format!("{e:#}"), "migration row write failed");
        }
        MigrationOutcome::Failed(detail)
    };
    // A verified row is a no-op: later boots skip the project without
    // touching the node (no re-POST, no new incarnation). Drift between a
    // verified row and the legacy prefix is the purge's problem
    // (`verify_live` fails that closed); the boot never re-opens it.
    if let Ok(Some(row)) = find_row(pool, &app.id).await {
        if row.state == ImportState::Verified {
            return MigrationOutcome::Skipped;
        }
    }
    let _guard = wal.lock(&app.slug).await;
    // The legacy manifest is the authority on what to migrate; a missing or
    // empty one means nothing to do (a fresh project, or an already-purged
    // prefix). A manifest that will not decode is a loud failure, never an
    // empty repo: mistaking corruption for "nothing there" would strand
    // history the node can never recover.
    let manifest = match wal.read_manifest(&app.slug).await {
        Ok(manifest) => manifest,
        Err(e) => {
            return failed(format!(
                "legacy manifest for {} unreadable: {e:#}",
                app.slug
            ))
            .await;
        }
    };
    let legacy_refs: BTreeMap<String, ryuz_git::ManifestRef> = manifest
        .map(|manifest| {
            <ryuz_git::RefsCodec as ryuz_git::ManifestCodec>::refs(&ryuz_git::RefsCodec, &manifest)
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    if legacy_refs.is_empty() {
        return resolve_absent_legacy(pool, &app.id).await;
    }
    if let Err(e) = ensure_row(pool, &app.id, &app.slug).await {
        return failed(format!("migration row write failed: {e:#}")).await;
    }
    // The node side: missing repo → create (a retried create after a crash
    // converges on ALREADY_EXISTS); any other error fails this project.
    let name = identity::repo_name(&app.id);
    match host.repo_info(NAMESPACE, &name).await {
        Ok(_) => {}
        Err(e) if e.is_not_found() => {
            if let Err(e) = create_repo(host, &name).await {
                return failed(format!("create source repo: {e}")).await;
            }
        }
        Err(e) => return failed(format!("source repo lookup failed: {e}")).await,
    }
    let node_refs = match list_all_refs(host, &name).await {
        Ok(refs) => refs,
        Err(e) => return failed(format!("source repo refs unreadable: {e}")).await,
    };
    match refs_equal(&legacy_refs, &node_refs) {
        // A crash between the import POST and the verify, a hand-migrated
        // repo, or a second boot: the node already holds every legacy ref.
        // No POST, no new incarnation — just record the match.
        Ok(()) => {
            return record_verified(pool, &app.id, legacy_refs.len()).await;
        }
        Err(divergence) => {
            if !node_refs.is_empty() {
                return failed(format!(
                    "node repo holds diverging history ({divergence}); refusing to overwrite: push the missing refs to the project repo by hand (operator token over the node's smart-HTTP), then a later boot verifies"
                ))
                .await;
            }
        }
    }
    // The node repo is empty: build one full-history bundle from the tip
    // bundles and hand it to the node.
    let bundle = match materialize_bundle(cfg, wal, app, &legacy_refs).await {
        Ok(bundle) => bundle,
        Err(e) => return failed(format!("{e:#}")).await,
    };
    match host.import_bundle(NAMESPACE, &name, bundle).await {
        Ok(_) => {}
        Err(e) if e.is_conflict() => {
            // A concurrent first push (or a crashed-then-retried POST that
            // landed): fall through to the verify, which decides.
        }
        Err(e) => return failed(format!("import-bundle rejected: {e}")).await,
    }
    if let Err(e) = transition(pool, &app.id, ImportState::Imported, "bundle posted").await {
        return failed(format!("migration row write failed: {e:#}")).await;
    }
    let node_refs = match list_all_refs(host, &name).await {
        Ok(refs) => refs,
        Err(e) => return failed(format!("post-import refs unreadable: {e}")).await,
    };
    match refs_equal(&legacy_refs, &node_refs) {
        Ok(()) => record_verified(pool, &app.id, legacy_refs.len()).await,
        Err(divergence) => {
            failed(format!(
                "post-import refs differ ({divergence}); the import did not land every ref"
            ))
            .await
        }
    }
}

/// A project whose manifest is missing or ref-less: without a row there is
/// nothing to do; a `pending`/`failed` row left by a crash (or by an
/// operator who cleared the prefix by hand) resolves to `verified` — there
/// is nothing left to migrate, so refusing its git routes forever would be
/// wrong. `imported`/`verified` rows are untouched.
async fn resolve_absent_legacy(pool: &sqlx::SqlitePool, app_id: &str) -> MigrationOutcome {
    let row = match find_row(pool, app_id).await {
        Ok(row) => row,
        Err(e) => return MigrationOutcome::Failed(format!("migration row read failed: {e:#}")),
    };
    let Some(row) = row else {
        return MigrationOutcome::Skipped;
    };
    match row.state {
        ImportState::Verified | ImportState::Imported => MigrationOutcome::Skipped,
        ImportState::Pending | ImportState::Failed => match transition(
            pool,
            app_id,
            ImportState::Verified,
            "legacy git/ prefix absent on re-check; nothing left to migrate",
        )
        .await
        {
            Ok(_) => MigrationOutcome::Migrated,
            Err(e) => MigrationOutcome::Failed(format!("migration row write failed: {e:#}")),
        },
    }
}

async fn fail_row(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    slug: &str,
    detail: &str,
) -> Result<(), sqlx::Error> {
    ensure_row(pool, app_id, slug).await?;
    // A refused transition (verified row, or a lost race) keeps the old
    // state: never overwrite a verdict with a stale failure.
    let _ = transition(pool, app_id, ImportState::Failed, detail).await?;
    Ok(())
}

async fn record_verified(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    ref_count: usize,
) -> MigrationOutcome {
    let detail = format!("{ref_count} refs match the platform node");
    match transition(pool, app_id, ImportState::Verified, &detail).await {
        Ok(Transition::Applied) => MigrationOutcome::Migrated,
        // Already verified by a concurrent boot: still a success.
        Ok(Transition::Refused) => MigrationOutcome::Migrated,
        Err(e) => MigrationOutcome::Failed(format!("migration row write failed: {e:#}")),
    }
}

async fn create_repo(
    host: &ArtifactsHost,
    name: &str,
) -> Result<(), super::client::ArtifactsError> {
    match host.create_repo(NAMESPACE, name, "main").await {
        Ok(_) => Ok(()),
        Err(e) if e.is_conflict() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Every ref of one node repo, following the refs cursor to the end.
async fn list_all_refs(
    host: &ArtifactsHost,
    name: &str,
) -> Result<BTreeMap<String, String>, super::client::ArtifactsError> {
    let mut refs = BTreeMap::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = host
            .list_refs_cursor(NAMESPACE, name, None, cursor.as_deref())
            .await?;
        for git_ref in page.refs {
            refs.insert(git_ref.name, git_ref.hash);
        }
        match page.cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(refs)
}

/// `Ok` when every legacy ref resolves to the same sha on the node;
/// otherwise a short divergence summary for the failure detail.
fn refs_equal(
    legacy: &BTreeMap<String, ryuz_git::ManifestRef>,
    node: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut moved = Vec::new();
    for (name, entry) in legacy {
        match node.get(name) {
            None => missing.push(name.clone()),
            Some(node_sha) if node_sha != &entry.sha => {
                moved.push(format!("{name} {} != {node_sha}", entry.sha))
            }
            Some(_) => {}
        }
    }
    if missing.is_empty() && moved.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("missing on node: {}", missing.join(", ")));
    }
    if !moved.is_empty() {
        parts.push(format!("diverged: {}", moved.join(", ")));
    }
    Err(parts.join("; "))
}

/// Fetch every tip bundle out of the legacy prefix and `git bundle create
/// --all` them into one full-history bundle for `import-bundle`. The tip
/// bundles are full-history already (bundle storage mode), so fetching each
/// tip carries its history; `--all` then packs every ref into one file.
async fn materialize_bundle(
    cfg: &Config,
    wal: &GitWal,
    app: &App,
    legacy_refs: &BTreeMap<String, ryuz_git::ManifestRef>,
) -> anyhow::Result<Vec<u8>> {
    let scratch = scratch_root(cfg).join(&app.id);
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    tokio::fs::create_dir_all(&scratch).await?;
    // Best-effort cleanup on every path below: the scratch dir holds whole
    // bundles, so a failed project must not leak them into the work root.
    let built = build_full_bundle(wal, app, legacy_refs, &scratch).await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    let bytes = built?;
    if bytes.is_empty() {
        anyhow::bail!("bundling {} produced an empty bundle", app.slug);
    }
    Ok(bytes)
}

/// Fetch every tip bundle and `git bundle create --all` them into one
/// full-history bundle. Runs inside `materialize_bundle`'s scratch dir, so
/// every error path still cleans up.
async fn build_full_bundle(
    wal: &GitWal,
    app: &App,
    legacy_refs: &BTreeMap<String, ryuz_git::ManifestRef>,
    scratch: &Path,
) -> anyhow::Result<Vec<u8>> {
    let mut total: u64 = 0;
    let mut tip_paths = Vec::with_capacity(legacy_refs.len());
    for (git_ref, entry) in legacy_refs {
        // Bundle-mode manifests record the exact tip key; fall back to the
        // layout default for manifests that only carry the sha.
        let key = entry.bundle.clone().unwrap_or_else(|| {
            wal.config()
                .layout
                .bundle_key(&app.slug, git_ref, &entry.sha)
        });
        let bytes = download_bundle(wal, &key).await?;
        total += bytes.len() as u64;
        if total > MAX_IMPORT_BYTES {
            anyhow::bail!(
                "legacy repo for {} is over the node's 1 GiB import cap ({} bytes in tip bundles): migrate it by hand — fetch the tip bundles under git/{}/ and push every ref to the project repo with the operator token over the node's smart-HTTP — then a later boot verifies and marks the project migrated",
                app.slug,
                total,
                app.slug,
            );
        }
        let file_name = format!("tip-{}.bundle", tip_paths.len());
        let path = scratch.join(file_name);
        tokio::fs::write(&path, &bytes).await?;
        tip_paths.push((git_ref.clone(), path));
    }
    git(&scratch, &["init", "--bare", "--quiet", "repo.git"]).await?;
    for (git_ref, path) in &tip_paths {
        git(
            &scratch,
            &[
                "--git-dir=repo.git",
                "fetch",
                "--quiet",
                &path.to_string_lossy(),
                &format!("{git_ref}:{git_ref}"),
            ],
        )
        .await?;
    }
    let full = scratch.join("full.bundle");
    git(
        &scratch,
        &[
            "--git-dir=repo.git",
            "bundle",
            "create",
            &full.to_string_lossy(),
            "--all",
        ],
    )
    .await?;
    let bytes = tokio::fs::read(&full).await?;
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        anyhow::bail!(
            "legacy repo for {} packs to {} bytes, over the node's 1 GiB import cap: migrate it by hand — push every ref to the project repo with the operator token over the node's smart-HTTP — then a later boot verifies and marks the project migrated",
            app.slug,
            bytes.len(),
        );
    }
    Ok(bytes)
}

/// Download one tip bundle through the WAL store (the same conditional
/// object contract every other git read uses, so a missing bundle reads as
/// missing — never as a transport wobble).
async fn download_bundle(wal: &GitWal, key: &str) -> anyhow::Result<Vec<u8>> {
    use ryuz_git::store::GetOptions;
    let result = wal
        .store()
        .get(key, GetOptions::default())
        .await
        .map_err(|e| anyhow::anyhow!("read tip bundle {key}: {e:#}"))?;
    match result.bytes().await {
        Ok(Some((_, bytes))) => Ok(bytes.to_vec()),
        Ok(None) => anyhow::bail!("tip bundle {key} vanished mid-import"),
        Err(e) => Err(anyhow::anyhow!("read tip bundle {key}: {e:#}")),
    }
}

/// Run git in `dir`, failing with the child's stderr. Async like the mirror
/// sync (never a blocking wait on a runtime worker).
async fn git(dir: impl AsRef<Path>, args: &[&str]) -> anyhow::Result<()> {
    let out = tokio::process::Command::new("git")
        .current_dir(dir.as_ref())
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("spawn git {args:?}: {e:#}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Scratch root for one boot's materialization.
fn scratch_root(cfg: &Config) -> PathBuf {
    exec::work_root(cfg).join("source-import")
}

/// `true` when no legacy WAL object remains under the prefix — only the
/// transfer slice's `noite-uploads/` artifacts, which the purge never
/// touches. This is the already-purged shape that keeps a second purge a
/// no-op.
async fn only_uploads_remain(cfg: &Config, slug: &str) -> anyhow::Result<bool> {
    let prefix = format!("git/{slug}/");
    let listing = crate::host::s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix)
        .await
        .map_err(|e| anyhow::anyhow!("list legacy prefix {prefix}: {e:#}"))?;
    let parsed: serde_json::Value = serde_json::from_str(&listing)
        .map_err(|e| anyhow::anyhow!("parse legacy listing: {e:#}"))?;
    let kept = format!("{prefix}noite-uploads/");
    Ok(parsed
        .get("Contents")
        .and_then(|contents| contents.as_array())
        .map(|contents| {
            contents.iter().all(|o| {
                o.get("Key")
                    .and_then(|k| k.as_str())
                    .is_some_and(|k| k.starts_with(&kept))
            })
        })
        .unwrap_or(true))
}

/// One purged project's legacy prefix, as `admin source purge-legacy`
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgedProject {
    pub app_id: String,
    pub slug: String,
}

/// Delete the legacy WAL objects of every migrated project (manifest, tip
/// bundles, WAL log/checkpoints, plus the `build-checks/<slug>/` input
/// bundles) — never `git/<slug>/noite-uploads/`, which stays put. Refuses
/// unless every migration row is `verified` — and re-checks each project's
/// refs live before deleting, so a ref that moved in the legacy prefix after
/// the boot verify (a writer the later slices have not moved yet) fails the
/// whole purge closed instead of deleting the last copy of a commit.
pub async fn purge_legacy(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
) -> anyhow::Result<Vec<PurgedProject>> {
    ensure_schema(pool).await?;
    let rows = list_rows(pool).await?;
    let unverified: Vec<&ProjectMigration> = rows
        .iter()
        .filter(|row| row.state != ImportState::Verified)
        .collect();
    if !unverified.is_empty() {
        let names = unverified
            .iter()
            .map(|row| format!("{} ({})", row.slug, row.state.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "refusing: {n} project(s) not verified: {names}; resolve them (see `noite admin source status`), then re-run purge-legacy",
            n = unverified.len(),
        );
    }
    let wal = crate::git::git_store::build_wal(cfg);
    let host = super::platform::host_client(pool, cfg).await?;
    let mut purged = Vec::with_capacity(rows.len());
    for row in &rows {
        verify_live(pool, cfg, &wal, &host, row).await?;
        // Only legacy WAL objects go: manifest, tip bundles, WAL
        // log/checkpoints — never the transfer slice's drive-upload
        // artifacts under `noite-uploads/`.
        let prefix = format!("git/{}/", row.slug);
        crate::host::s3::s3_rm_prefix_except_verified(
            cfg,
            &cfg.s3_bucket,
            &prefix,
            // Void drive-upload artifacts (`git/<slug>/noite-uploads/`,
            // owned by the transfer slice): upload artifacts, not git.
            &["noite-uploads/"],
        )
        .await
        .map_err(|e| anyhow::anyhow!("purge legacy prefix {prefix}: {e:#}"))?;
        // Per-build input bundles of non-serving build checks live under
        // their own top prefix (no uploads there — whole-prefix wipe).
        let checks = format!("{}/{}/", crate::deploy::builds::INPUT_PREFIX, row.slug);
        crate::host::s3::s3_rm_prefix_verified(cfg, &cfg.s3_bucket, &checks)
            .await
            .map_err(|e| anyhow::anyhow!("purge legacy prefix {checks}: {e:#}"))?;
        purged.push(PurgedProject {
            app_id: row.app_id.clone(),
            slug: row.slug.clone(),
        });
    }
    Ok(purged)
}

/// Live re-check before a purge deletes: the legacy manifest refs must still
/// resolve to the same shas on the node. Anything else (moved ref, missing
/// repo, unreadable manifest) fails the whole purge closed — deleting is
/// irreversible, so doubt means stop.
async fn verify_live(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    wal: &GitWal,
    host: &ArtifactsHost,
    row: &ProjectMigration,
) -> anyhow::Result<()> {
    let _ = (pool, cfg);
    let manifest = wal
        .read_manifest(&row.slug)
        .await
        .map_err(|e| anyhow::anyhow!("{}: legacy manifest unreadable: {e:#}", row.slug))?;
    let Some(manifest) = manifest else {
        // No manifest and no WAL objects left is a completed purge, so a
        // second run stays a no-op success (uploads may still be there —
        // they are never the importer's business). Anything else with no
        // manifest has nothing to compare against — fail closed instead of
        // deleting blind.
        if only_uploads_remain(cfg, &row.slug).await? {
            return Ok(());
        }
        anyhow::bail!(
            "{}: legacy manifest is gone but WAL objects remain; refusing to purge what cannot be compared",
            row.slug
        );
    };
    let legacy_refs: BTreeMap<String, ryuz_git::ManifestRef> =
        <ryuz_git::RefsCodec as ryuz_git::ManifestCodec>::refs(&ryuz_git::RefsCodec, &manifest)
            .into_iter()
            .collect();
    let name = identity::repo_name(&row.app_id);
    let node_refs = list_all_refs(host, &name)
        .await
        .map_err(|e| anyhow::anyhow!("{}: node refs unreadable: {e}", row.slug))?;
    refs_equal(&legacy_refs, &node_refs).map_err(|divergence| {
        anyhow::anyhow!(
            "{}: refs drifted since verify ({divergence}); refusing to purge",
            row.slug
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_strings_round_trip() {
        for state in [
            ImportState::Pending,
            ImportState::Imported,
            ImportState::Verified,
            ImportState::Failed,
        ] {
            assert_eq!(ImportState::parse(state.as_str()), Some(state));
        }
        assert_eq!(ImportState::parse("migrated"), None);
        assert_eq!(ImportState::parse(""), None);
    }

    /// The transition table from the module docs, exhaustively: every
    /// (from, to) pair either lands in `predecessors(to)` or it does not.
    #[test]
    fn transition_table() {
        use ImportState::*;
        let all = [Pending, Imported, Verified, Failed];
        // (from, to, allowed)
        let cases = [
            (Pending, Imported, true),
            (Pending, Verified, true),
            (Pending, Failed, true),
            (Imported, Imported, false),
            (Imported, Verified, true),
            (Imported, Failed, true),
            (Failed, Imported, true),
            (Failed, Verified, true),
            (Failed, Failed, true),
            (Verified, Imported, false),
            (Verified, Verified, false),
            (Verified, Failed, false),
            (Pending, Pending, false),
            (Imported, Pending, false),
            (Failed, Pending, false),
            (Verified, Pending, false),
        ];
        assert_eq!(cases.len(), all.len() * all.len());
        for (from, to, allowed) in cases {
            assert_eq!(
                to.predecessors().contains(&from),
                allowed,
                "{from:?} -> {to:?}"
            );
        }
    }

    #[test]
    fn verified_is_terminal_and_pending_is_birth_only() {
        let all = [
            ImportState::Pending,
            ImportState::Imported,
            ImportState::Verified,
            ImportState::Failed,
        ];
        for state in all {
            // Verified is terminal: it is nobody's predecessor (the table
            // test above pins every (verified → *) pair to refused).
            assert!(!state.predecessors().contains(&ImportState::Verified));
        }
        // Rows are born pending: nothing transitions *to* it, pinned by the
        // (from, pending) → refused column of the table test.
        assert!(ImportState::Pending.predecessors().is_empty());
    }

    #[tokio::test]
    async fn guarded_writer_applies_and_refuses() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("pool");
        ensure_schema(&pool).await.expect("schema");
        ensure_row(&pool, "app-1", "demo").await.expect("row");
        // pending -> imported: allowed.
        assert_eq!(
            transition(&pool, "app-1", ImportState::Imported, "posted")
                .await
                .expect("write"),
            Transition::Applied
        );
        // imported -> imported: refused (not a predecessor of itself).
        assert_eq!(
            transition(&pool, "app-1", ImportState::Imported, "again")
                .await
                .expect("write"),
            Transition::Refused
        );
        // imported -> verified: allowed.
        assert_eq!(
            transition(&pool, "app-1", ImportState::Verified, "match")
                .await
                .expect("write"),
            Transition::Applied
        );
        // verified -> failed: refused (terminal).
        assert_eq!(
            transition(&pool, "app-1", ImportState::Failed, "late")
                .await
                .expect("write"),
            Transition::Refused
        );
        let rows = list_rows(&pool).await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, ImportState::Verified);
        assert_eq!(rows[0].detail, "match");
        // Unknown row: nothing to update, refused rather than created.
        assert_eq!(
            transition(&pool, "nope", ImportState::Failed, "x")
                .await
                .expect("write"),
            Transition::Refused
        );
    }

    #[tokio::test]
    async fn gate_passes_verified_and_disabled_and_refuses_the_rest() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("pool");
        ensure_schema(&pool).await.expect("schema");
        let mut cfg = crate::config::config_for_tests();
        cfg.source_enabled = true;
        // No row: nothing to migrate (fresh or node-created project).
        require_imported(&cfg, &pool, "ghost")
            .await
            .expect("no row passes");
        ensure_row(&pool, "a", "demo").await.expect("row");
        // Pending: not finished — retryable.
        let (status, _) = require_imported(&cfg, &pool, "a")
            .await
            .expect_err("pending refuses");
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        transition(&pool, "a", ImportState::Failed, "boom")
            .await
            .expect("fail");
        // Failed: the detail travels in the refusal.
        let (status, message) = require_imported(&cfg, &pool, "a")
            .await
            .expect_err("failed refuses");
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert!(message.contains("boom"), "detail travels: {message}");
        transition(&pool, "a", ImportState::Verified, "match")
            .await
            .expect("verify");
        require_imported(&cfg, &pool, "a")
            .await
            .expect("verified passes");
        // Source plane off: the legacy serving path is untouched.
        cfg.source_enabled = false;
        ensure_row(&pool, "b", "old").await.expect("row");
        require_imported(&cfg, &pool, "b")
            .await
            .expect("disabled passes");
    }

    #[tokio::test]
    async fn unknown_state_string_is_never_a_missing_row() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("pool");
        ensure_schema(&pool).await.expect("schema");
        sqlx::query(
            "INSERT INTO source_import (app_id, slug, state, detail, updated_at) VALUES ('a', 's', 'bogus', '', 't')",
        )
        .execute(&pool)
        .await
        .expect("raw insert");
        assert!(list_rows(&pool).await.is_err());
    }

    /// `git bundle create --all` over tip bundles: two branches plus an
    /// annotated tag round-trip byte-identical through the bundle the
    /// importer would POST.
    #[tokio::test]
    async fn tip_bundles_materialize_to_a_full_bundle() {
        if git_present().is_none() {
            eprintln!("SKIP tip_bundles_materialize: no git CLI");
            return;
        }
        let dir = std::env::temp_dir().join(format!("noite-import-ut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let seed = dir.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        git_blocking(&seed, &["init", "-q", "."]);
        std::fs::write(seed.join("f.txt"), "v1\n").expect("write");
        git_blocking(&seed, &["add", "."]);
        git_blocking(&seed, &["commit", "-qm", "one"]);
        git_blocking(&seed, &["branch", "-M", "main"]);
        git_blocking(&seed, &["checkout", "-qb", "feat"]);
        std::fs::write(seed.join("f.txt"), "v2\n").expect("write");
        git_blocking(&seed, &["commit", "-qam", "two"]);
        git_blocking(&seed, &["tag", "-a", "v1", "-m", "one"]);
        git_blocking(&seed, &["checkout", "-q", "main"]);
        let main_sha = git_blocking(&seed, &["rev-parse", "HEAD"]);
        let feat_sha = git_blocking(&seed, &["rev-parse", "feat"]);
        let tag_sha = git_blocking(&seed, &["rev-parse", "v1"]);
        // One tip bundle per ref, like the legacy bundle layout stores.
        let tips = dir.join("tips");
        std::fs::create_dir_all(&tips).expect("tips");
        for (name, git_ref) in [("main", "refs/heads/main"), ("feat", "refs/heads/feat")] {
            git_blocking(
                &seed,
                &[
                    "bundle",
                    "create",
                    &tips.join(name).to_string_lossy(),
                    git_ref,
                ],
            );
        }
        git_blocking(
            &seed,
            &[
                "bundle",
                "create",
                &tips.join("tag").to_string_lossy(),
                "v1",
            ],
        );
        // The importer's materialization: fetch each tip, bundle --all.
        let bare = dir.join("repo.git");
        git_blocking(&dir, &["init", "--bare", "--quiet", "repo.git"]);
        for (name, git_ref) in [
            ("main", "refs/heads/main"),
            ("feat", "refs/heads/feat"),
            ("tag", "refs/tags/v1"),
        ] {
            git_blocking(
                &dir,
                &[
                    "--git-dir=repo.git",
                    "fetch",
                    "--quiet",
                    &tips.join(name).to_string_lossy(),
                    &format!("{git_ref}:{git_ref}"),
                ],
            );
        }
        let full = dir.join("full.bundle");
        git_blocking(
            &dir,
            &[
                "--git-dir=repo.git",
                "bundle",
                "create",
                &full.to_string_lossy(),
                "--all",
            ],
        );
        // `bundle verify` needs repository context; the seed repo will do.
        // (The "is okay" verdict lands on stderr; stdout carries the bundle
        // contents — success itself is the validity proof, asserted by the
        // helper.)
        let verify = git_blocking(&seed, &["bundle", "verify", &full.to_string_lossy()]);
        assert!(
            verify.contains("The bundle records a complete history"),
            "full-history bundle: {verify}"
        );
        // Unbundle elsewhere: every ref resolves to its tip sha.
        let clone = dir.join("clone");
        std::fs::create_dir_all(&clone).expect("clone");
        git_blocking(&clone, &["init", "--bare", "--quiet", "."]);
        git_blocking(
            &clone,
            &["fetch", "--quiet", &full.to_string_lossy(), "refs/*:refs/*"],
        );
        assert_eq!(
            git_blocking(&clone, &["rev-parse", "refs/heads/main"]).trim(),
            main_sha.trim()
        );
        assert_eq!(
            git_blocking(&clone, &["rev-parse", "refs/heads/feat"]).trim(),
            feat_sha.trim()
        );
        assert_eq!(
            git_blocking(&clone, &["rev-parse", "refs/tags/v1"]).trim(),
            tag_sha.trim()
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = bare;
    }

    fn git_present() -> Option<()> {
        std::process::Command::new("git")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .status()
            .ok()
            .filter(|s| s.success())
            .map(|_| ())
    }

    fn git_blocking(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}
