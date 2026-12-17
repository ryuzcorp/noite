//! Tenancy mode + isolation self-checks (SPEC, Tenancy mode).
//!
//! `NOITE_TENANCY=single|multi` (default multi off localhost). In `multi`,
//! boot runs isolation self-checks (build uid drop works, nft table
//! installed, fleet uid drop works, per-fleet cgroups set up). Any failure
//! keeps `/ready` at 503 with the reason; invites/signups are refused while
//! checks fail (enforced by the control UI reading `/ready`; the runner also
//! refuses builds). In `single` checks run and warn, nothing is refused.

use crate::config::{Config, Tenancy};
use crate::host::{cgroups, exec, netisolation};

/// One isolation capability's state. It used to be a bare `bool` with a reason
/// string next to it, so "the probe never ran" (dev image), "this install never
/// has it" (single tenancy) and "it worked and then failed" (a fleet's cgroup
/// refused after boot) all read as `false`.
///
/// ```text
/// stateDiagram-v2
///     Unprobed --> Ok: boot probe passed
///     Unprobed --> Unavailable: boot probe failed (reason)
/// ```
///
/// A capability that fails *after* boot is not stored here. The cgroup check
/// is re-read from the filesystem on every [`IsolationStatus::failures`] call,
/// so a leaf whose mount went away blocks `/ready` at once. Egress (nft) has
/// no such read — it needs a process to inspect — so `netisolation::status()`
/// is the last *observed* state: a table flushed out-of-band keeps reading
/// `ok` until the 30 s refresh pass re-applies it, and this type does not
/// pretend otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Capability {
    /// The boot probe has not run (or this is a test fixture).
    #[default]
    Unprobed,
    /// The capability works; `detail` is the probe's own wording.
    Ok { detail: String },
    /// It does not work on this install, for `reason`.
    Unavailable { reason: String },
}

impl Capability {
    /// The reason it is not in place, when it is not.
    pub fn failure(&self) -> Option<String> {
        match self {
            Capability::Unprobed => Some("not probed".to_string()),
            Capability::Ok { .. } => None,
            Capability::Unavailable { reason } => Some(reason.clone()),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct IsolationStatus {
    pub tenancy: String,
    pub build_uid: Capability,
    pub fleet_uid: Capability,
    pub nft: Capability,
    pub cgroups: Capability,
    /// Every warning the check produced, joined; `/ready` and `make doctor`
    /// print this next to the failing capabilities.
    pub detail: String,
    /// What tenant fleets hold (SPEC, Scoped credentials): `scoped (...)`
    /// or `root (<why>)`. Root is an explicit documented mode in `multi`,
    /// never in `hosted`: that install refuses to boot with it, and this
    /// flag keeps `/ready` blocked if such a process ever asks.
    pub credentials: String,
    /// Whether fleets hold prefix-scoped keys. `hosted` fails closed on
    /// `false`; `multi` keeps its warned root mode.
    pub credentials_scoped: bool,
}

impl IsolationStatus {
    /// Hard failure in multi/hosted (blocks `/ready` and builds). Derived, never
    /// stored: the boot warnings plus anything that failed since.
    pub fn blocked(&self) -> bool {
        matches!(self.tenancy.as_str(), "multi" | "hosted") && !self.failures().is_empty()
    }

    /// Everything that makes the isolation checks fail right now, as
    /// operator-readable sentences: the boot capabilities joined with the
    /// *live* cgroup and egress probes. This is what `/ready` and
    /// `make doctor` report, so an install that loses its nft table or has a
    /// fleet's cgroup refused after boot no longer reads healthy.
    ///
    /// Root bucket keys are a hard failure in `hosted` only: `multi` keeps
    /// them as an explicit, documented mode (`self.detail` records it as a
    /// warning, `credentials` names it on every answer), and blocking there
    /// would 503 every install on R2, Tigris or plain AWS keys. `hosted`
    /// refuses the boot with them, so this entry exists to keep `/ready`
    /// blocked rather than healthy if a running process ever reports root.
    pub fn failures(&self) -> Vec<String> {
        // The boot snapshot's warnings are already joined in `detail`; the
        // capabilities are added here so a caller that built the status from
        // parts still gets the unproven ones. Duplicates are dropped.
        let mut out: Vec<String> = Vec::new();
        let push = |out: &mut Vec<String>, failure: String| {
            if !out.contains(&failure) {
                out.push(failure);
            }
        };
        for (name, cap) in [
            ("build uid drop", &self.build_uid),
            ("fleet uid drop", &self.fleet_uid),
            ("egress policy", &self.nft),
            ("per-fleet cgroups", &self.cgroups),
        ] {
            if let Some(why) = cap.failure() {
                push(&mut out, format!("{name}: {why}"));
            }
        }
        // Live probe: the cgroup anchor is a directory tree, so this one can
        // be re-read for real — a leaf whose mount went away reads failed.
        let (cgroups_ok, cgroups_detail) = cgroups::live_status();
        if !cgroups_ok {
            push(&mut out, format!("per-fleet cgroups: {cgroups_detail}"));
        }
        let (nft_ok, nft_detail) = netisolation::status();
        if !nft_ok {
            push(&mut out, format!("egress policy: {nft_detail}"));
        }
        if let Some(failure) = self.credential_failure() {
            push(&mut out, failure);
        }
        out
    }

    /// The hosted-only credential failure: strangers never share the store's
    /// root keys, so a hosted status that reports root keeps `/ready` at 503
    /// even though the install should have refused the boot before serving.
    fn credential_failure(&self) -> Option<String> {
        (!self.credentials_scoped && self.tenancy == "hosted").then(|| {
            format!(
                "scoped bucket credentials: hosted requires them, tenant fleets would hold the root keys ({})",
                self.credentials
            )
        })
    }
}

/// The sandbox gateway runs without per-app attribution exactly when the
/// install is single-tenant (or hosted, whose strangers need attribution
/// too), sandboxing is on, and no per-fleet cgroup anchor exists to
/// attribute with. Pure so the table test pins the branches. Multi keeps its
/// historical shape (a missing anchor fails the spawn closed instead).
fn sandbox_unattributed(tenancy: &Tenancy, cgroup_anchor: bool, sandbox_disabled: bool) -> bool {
    matches!(tenancy, Tenancy::Single | Tenancy::Hosted) && !cgroup_anchor && !sandbox_disabled
}

pub async fn self_check(cfg: &Config, nft_installed: bool) -> IsolationStatus {
    // One probe is enough: every uid in the range drops the same way. In
    // hosted tenancy the project's own uid covers fleets AND builds, so both
    // probes target the per-project range; the shared fleet uid is unused.
    let hosted = cfg.tenancy.is_hosted();
    let build_base = if hosted {
        cfg.app_uid_base
    } else {
        cfg.build_uid_base
    };
    let build_uid_ok = match build_base {
        Some(base) => exec::can_drop_uid(base, base),
        None => false,
    };
    let fleet_uid_ok = if hosted {
        match cfg.app_uid_base {
            Some(base) => exec::can_drop_uid(base, base),
            None => false,
        }
    } else {
        match (cfg.fleet_uid, cfg.fleet_gid) {
            (Some(u), Some(g)) => exec::can_drop_uid(u, g),
            (Some(u), None) => exec::can_drop_uid(u, u),
            _ => false,
        }
    };
    let (nft_ok, nft_detail) = if nft_installed {
        (true, "nft noite table installed".to_string())
    } else {
        netisolation::status()
    };
    let (cgroup_ok, cgroup_detail) = cgroups::status();
    let build_uid = capability(
        build_uid_ok,
        "build uid drop unavailable (needs CAP_SETUID/CAP_SETGID)",
        "build uid drop works",
    );
    let fleet_uid = capability(
        fleet_uid_ok,
        "fleet uid drop unavailable (needs CAP_SETUID/CAP_SETGID)",
        "fleet uid drop works",
    );
    let nft = capability(nft_ok, &nft_detail, &nft_detail);
    let cgroups = capability(cgroup_ok, &cgroup_detail, &cgroup_detail);
    let mut problems: Vec<String> = [
        ("build uid drop", &build_uid),
        ("fleet uid drop", &fleet_uid),
        ("egress policy", &nft),
        ("per-fleet cgroups", &cgroups),
    ]
    .into_iter()
    .filter_map(|(name, cap)| cap.failure().map(|why| format!("{name}: {why}")))
    .collect();
    // Root bucket keys are an explicit, warned mode in multi. Hosted never
    // reaches this point with them (boot refuses), and if it ever did the
    // status's `credentials_scoped` keeps `/ready` blocked.
    let credentials = cfg.credentials.summary();
    let credentials_scoped = cfg.credentials.is_scoped();
    if !credentials_scoped {
        if cfg.tenancy.is_hosted() {
            tracing::error!(
                credentials = %credentials,
                "hosted install reports root bucket keys; /ready stays 503"
            );
        } else if cfg.tenancy.enforces_isolation() {
            tracing::warn!(credentials = %credentials, "multi-tenant install without scoped bucket keys");
        }
        problems.push(format!(
            "tenant fleets hold the root bucket keys ({credentials})"
        ));
    }
    // Sandbox gateway attribution (SPEC, Sandbox containers): single tenancy
    // without per-fleet cgroups cannot tell fleets apart, so an
    // otherwise-valid dial to a known fleet's container is allowed degraded
    // (one trust domain). Warn once here — boot log, `/ready` detail and
    // doctor — never per dial.
    if sandbox_unattributed(
        &cfg.tenancy,
        crate::host::cgroups::anchor().is_some(),
        cfg.sandbox_disabled,
    ) {
        problems.push("sandbox dials not attributed per app: no per-fleet cgroups".to_string());
    }
    let status = IsolationStatus {
        tenancy: cfg.tenancy.as_str().to_string(),
        build_uid,
        fleet_uid,
        nft,
        cgroups,
        detail: problems.join("; "),
        credentials,
        credentials_scoped,
    };
    if status.blocked() {
        tracing::error!(tenancy = %cfg.tenancy.as_str(), problems = ?problems, "isolation self-check failed");
    } else if !problems.is_empty() {
        tracing::warn!(tenancy = %cfg.tenancy.as_str(), problems = ?problems, "isolation self-check warnings");
    }
    status
}

/// One capability from a probe's verdict: `ok` carries the probe's own detail,
/// a failure its reason.
fn capability(ok: bool, failure: &str, success: &str) -> Capability {
    if ok {
        Capability::Ok {
            detail: success.to_string(),
        }
    } else {
        Capability::Unavailable {
            reason: failure.to_string(),
        }
    }
}

/// Keep platform files away from the sandboxed users (SPEC, Data directory).
///
/// The runner runs with umask 077, so everything it and its children create
/// is private. Existing state from earlier boots is tightened too: the
/// SQLite database, git mirrors, control and Caddy state become owner-only.
/// The sandboxed users need to reach what was handed to them
/// (`builds/<slug>/<ts>` for builds, `fleets/<slug>` and
/// `envs/<slug>/<label>` for fleets), and bun
/// resolves a project by listing its parent directories, so those parents
/// are 0755: names are visible, contents are not (everything in them is
/// owner-only).
///
/// Each app's builds run as their own uid (`db::ensure_app_build_uid`), so
/// the 0700 worktree and cache leaves are readable by that app alone — a
/// sibling build's uid cannot even enter them.
#[cfg(unix)]
pub fn harden_data_dir(cfg: &Config) {
    use std::path::{Path, PathBuf};

    // SAFETY: umask only changes this process's file-creation mask.
    unsafe {
        libc::umask(0o077);
    }
    // Open each path with O_NOFOLLOW and chmod the descriptor, so a symlink
    // planted in the data dir (including inside fleets/ or cache/) is skipped
    // and its target's mode is never touched.
    let set = |path: &Path, mode: u32| {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;

        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: `path` is a valid NUL-terminated C string; the returned fd
        // is owned and closed by the File below.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return;
        }
        // SAFETY: `fd` is a fresh, owned descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        // SAFETY: `file` is an open descriptor; fchmod cannot follow symlinks.
        let _ = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
    };
    let work = PathBuf::from(&cfg.work_dir);
    let traverse: Vec<PathBuf> = {
        let mut dirs = vec![
            work.join("builds"),
            work.join("fleets"),
            work.join("envs"),
            work.join("cache"),
        ];
        let _ = dirs.iter().try_for_each(std::fs::create_dir_all);
        dirs.push(work.clone());
        if let Some(root) = work.parent() {
            dirs.push(root.to_path_buf());
        }
        dirs
    };
    for dir in &traverse {
        set(dir, 0o755);
    }
    // Per-slug parents: builds/<slug>/ and envs/<slug>/ are
    // traversal-only because app leaves live deeper (builds/<slug>/<ts>
    // and envs/<slug>/<label>). fleets/<slug>/ and cache/<slug>/ are
    // leaf dirs themselves (fleet state and the bun cache the fleet uid
    // reads), so they stay owner-only across restarts.
    for top in ["builds", "envs", "fleets", "cache"] {
        let mode = if matches!(top, "builds" | "envs") {
            0o755
        } else {
            0o700
        };
        if let Ok(entries) = std::fs::read_dir(work.join(top)) {
            for entry in entries.flatten() {
                set(&entry.path(), mode);
            }
        }
    }
    // Everything else directly under the volume root and the work dir.
    for dir in [work.parent().map(Path::to_path_buf), Some(work.clone())]
        .into_iter()
        .flatten()
    {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if traverse.contains(&path) {
                continue;
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            set(&path, if is_dir { 0o700 } else { 0o600 });
        }
    }
    // The database and its sidecars, wherever NOITE_DB points.
    if let Some(db) = crate::db::local_db_path(cfg) {
        for suffix in ["", "-wal", "-shm"] {
            set(Path::new(&format!("{}{suffix}", db.display())), 0o600);
        }
    }
}

#[cfg(not(unix))]
pub fn harden_data_dir(_cfg: &Config) {}

#[cfg(test)]
mod tests {
    use super::{harden_data_dir, sandbox_unattributed, IsolationStatus, Tenancy};

    #[test]
    fn degraded_attribution_is_single_or_hosted_without_cgroups_only() {
        // The installs that cannot attribute: single tenancy, and hosted
        // (whose strangers need attribution too), with no per-fleet cgroup
        // anchor and sandboxing on.
        assert!(sandbox_unattributed(&Tenancy::Single, false, false));
        assert!(sandbox_unattributed(&Tenancy::Hosted, false, false));
        // Any per-fleet cgroups keep the cgroup verdict authoritative.
        assert!(!sandbox_unattributed(&Tenancy::Single, true, false));
        assert!(!sandbox_unattributed(&Tenancy::Hosted, true, false));
        // Disabled sandboxing attributes nothing because nothing dials.
        assert!(!sandbox_unattributed(&Tenancy::Single, false, true));
        assert!(!sandbox_unattributed(&Tenancy::Hosted, false, true));
        // Multi never takes the degraded path: unknown stays refused.
        assert!(!sandbox_unattributed(&Tenancy::Multi, false, false));
        assert!(!sandbox_unattributed(&Tenancy::Multi, true, false));
        assert!(!sandbox_unattributed(&Tenancy::Multi, false, true));
    }
    /// Restores the process umask on drop. `harden_data_dir` sets 077
    /// process-wide (production relies on it from boot), but tests share
    /// one process across parallel threads: a leaked 077 strips the
    /// group/other exec bits from files other tests check out mid-suite.
    #[cfg(unix)]
    struct RestoreUmask(libc::mode_t);
    #[cfg(unix)]
    impl Drop for RestoreUmask {
        fn drop(&mut self) {
            // SAFETY: restores the mask this scope found; async-signal-safe.
            unsafe { libc::umask(self.0) };
        }
    }

    /// Port of Outer hostile test 10 (per-project data dirs isolated): the
    /// parents a sandboxed uid must cross stay traverse-only in practice —
    /// names visible (bun resolves projects by listing them) but every
    /// content owner-only — while per-slug fleet dirs join the same
    /// tightening as builds/cache/envs, so a world-writable `fleets/<slug>`
    /// left behind by an earlier install cannot stay listable.
    #[cfg(unix)]
    #[test]
    fn hostile_data_dir_layout_isolates_apps() {
        // `harden_data_dir` sets the process umask 077 (production relies
        // on it process-wide); restore it on drop so parallel tests never
        // observe it.
        let _restore = RestoreUmask(unsafe { libc::umask(0o077) });
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "noite-harden-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        // A hostile leftover: world-writable per-slug dirs everywhere,
        // plus a private leaf and stray files at the top.
        for top in ["builds", "fleets", "envs", "cache"] {
            for slug in ["hostile", "sibling"] {
                let dir = work.join(top).join(slug);
                std::fs::create_dir_all(&dir).expect("seed slug dir");
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))
                    .expect("seed mode");
            }
        }
        let leaf = work.join("builds").join("hostile").join("worktree");
        std::fs::create_dir_all(&leaf).expect("seed leaf");
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o700))
            .expect("seed leaf mode");
        std::fs::write(work.join("stray.txt"), "x").expect("seed stray file");
        std::fs::set_permissions(
            work.join("stray.txt"),
            std::fs::Permissions::from_mode(0o666),
        )
        .expect("seed stray mode");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = work.to_string_lossy().into_owned();
        harden_data_dir(&cfg);
        let mode = |path: &std::path::Path| {
            std::fs::symlink_metadata(path)
                .unwrap_or_else(|_| panic!("{} exists", path.display()))
                .permissions()
                .mode()
                & 0o777
        };
        // Traverse parents: names visible, contents owner-only.
        for top in ["builds", "fleets", "envs", "cache"] {
            assert_eq!(mode(&work.join(top)), 0o755, "{top} traverses only");
            for slug in ["hostile", "sibling"] {
                let expected = if matches!(top, "builds" | "envs") {
                    0o755
                } else {
                    0o700
                };
                assert_eq!(
                    mode(&work.join(top).join(slug)),
                    expected,
                    "{top}/{slug} tightened from its hostile leftover"
                );
            }
        }
        // Deeper leaves keep their owner-only mode; strays go private.
        assert_eq!(mode(&leaf), 0o700, "app leaf stays private");
        assert_eq!(mode(&work.join("stray.txt")), 0o600, "stray file private");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Symlinks planted inside the data dir's per-slug trees (`fleets/`,
    /// `cache/`) are skipped: the target keeps its mode and stays a symlink.
    #[cfg(unix)]
    #[test]
    fn harden_data_dir_skips_symlinks_inside_slug_trees() {
        let _restore = RestoreUmask(unsafe { libc::umask(0o077) });
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "noite-harden-symlink-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        // Outside the hardened volume root: `harden_data_dir` legitimately
        // tightens direct children of the volume root, so the target lives in
        // its own directory to prove the symlink itself was skipped.
        let target = std::env::temp_dir().join(format!(
            "noite-harden-target-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(&target).expect("target dir");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("target mode");
        for top in ["fleets", "cache"] {
            let dir = work.join(top);
            std::fs::create_dir_all(&dir).expect("seed tree");
            std::os::unix::fs::symlink(&target, dir.join("victim")).expect("plant symlink");
        }
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = work.to_string_lossy().into_owned();
        harden_data_dir(&cfg);
        let target_mode = std::fs::symlink_metadata(&target)
            .expect("target metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(target_mode, 0o755, "symlink target mode untouched");
        for top in ["fleets", "cache"] {
            let link = work.join(top).join("victim");
            let meta = std::fs::symlink_metadata(&link).expect("link metadata");
            assert!(
                meta.file_type().is_symlink(),
                "{top}/victim stays a symlink"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// A restart re-runs `harden_data_dir` over the live volume: leaf
    /// fleet and cache dirs must stay owner-only while build/env
    /// parents remain traversable.
    #[cfg(unix)]
    #[test]
    fn harden_data_dir_is_idempotent_across_restart() {
        let _restore = RestoreUmask(unsafe { libc::umask(0o077) });
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "noite-harden-restart-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        for top in ["builds", "fleets", "envs", "cache"] {
            let dir = work.join(top).join("app");
            std::fs::create_dir_all(&dir).expect("seed slug dir");
        }
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = work.to_string_lossy().into_owned();
        harden_data_dir(&cfg);
        harden_data_dir(&cfg);
        let mode = |path: &std::path::Path| {
            std::fs::symlink_metadata(path)
                .unwrap_or_else(|_| panic!("{} exists", path.display()))
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(
            mode(&work.join("fleets").join("app")),
            0o700,
            "fleet leaf stays owner-only"
        );
        assert_eq!(
            mode(&work.join("cache").join("app")),
            0o700,
            "cache leaf stays owner-only"
        );
        for top in ["builds", "envs"] {
            assert_eq!(
                mode(&work.join(top).join("app")),
                0o755,
                "{top}/app stays traversable"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Hosted strangers never share the store's root keys: the isolation
    /// status turns that mode into a `/ready` failure, while multi keeps the
    /// explicit root mode it documents.
    #[test]
    fn hosted_status_blocks_on_root_bucket_keys() {
        let status = |tenancy: &str, scoped: bool| IsolationStatus {
            tenancy: tenancy.into(),
            credentials: if scoped {
                "scoped (rustfs)".into()
            } else {
                "root (NOITE_CREDENTIAL_PROVIDER=root)".into()
            },
            credentials_scoped: scoped,
            ..Default::default()
        };
        let hosted_root = status("hosted", false);
        assert!(
            hosted_root
                .credential_failure()
                .expect("hosted root is a failure")
                .contains("scoped bucket credentials"),
            "the failure names the scoped requirement"
        );
        assert!(hosted_root
            .failures()
            .iter()
            .any(|f| f.starts_with("scoped bucket credentials:")));
        assert!(status("hosted", true).credential_failure().is_none());
        // Multi and single keep the documented root mode.
        assert!(status("multi", false).credential_failure().is_none());
        assert!(status("single", false).credential_failure().is_none());
    }
}
