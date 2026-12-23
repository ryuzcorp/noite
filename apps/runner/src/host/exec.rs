//! Tenant build/release sandbox and the runner's command runner: explicit
//! environments, uid/gid drop, rlimits, and the process-group kill that keeps
//! a step from outliving its timeout. S3 lives in `host::s3`; git tip bundles
//! in `crate::git::tips`.

use anyhow::{bail, Context};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

use crate::config::Config;

/// How often the build thrash watchdog samples its cgroup leaf.
const THRASH_SAMPLE: Duration = Duration::from_secs(5);
/// Consecutive samples a leaf must stay pinned before the step is failed
/// (30 s). A build that is merely large dips in and out of the cap; one
/// stuck under full memory pressure stays there.
const THRASH_SAMPLES: u32 = 6;

/// Explicit base environment for tenant builds (SPEC, Build and release sandbox).
/// Nothing is inherited: `run_sandboxed` starts from `env_clear()` plus
/// these, then the already-denylisted tenant vars.
///
/// Every cache lives under the app's own cache root: bun's in `bun/`, jup's
/// store of package managers in `jup/`, and `HOME` is `home/`, which is
/// where npm, pnpm and Yarn keep theirs. A shared `HOME` would be one cache
/// for every tenant.
pub fn base_env(work_tmp: &str, cache: &Path) -> Vec<(String, String)> {
    let sub = |name: &str| cache.join(name).to_string_lossy().into_owned();
    vec![
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("HOME".into(), sub(CACHE_HOME)),
        ("TMPDIR".into(), work_tmp.into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("CI".into(), "1".into()),
        // `CI` alone turns colors on in picocolors (Vite, Rsbuild); the
        // deploy log is plain text.
        ("NO_COLOR".into(), "1".into()),
        ("NODE_ENV".into(), "production".into()),
        ("BUN_INSTALL_CACHE_DIR".into(), sub(CACHE_BUN)),
        ("JUP_HOME".into(), sub(CACHE_JUP)),
        // A build never edits the project: jup would otherwise add a
        // `packageManager` pin to an unpinned package.json.
        ("JUP_ENABLE_AUTO_PIN".into(), "0".into()),
        // Its advisories call the runner's spec file (package_manager.rs) a
        // stray manifest outside the project, which misleads in a deploy log.
        ("JUP_QUIET_ADVISORIES".into(), "1".into()),
    ]
}

/// Share of a build leaf's budget given to V8's old space, in percent.
/// Node sizes its default heap from the leaf's `memory.max` — about half —
/// so a 613 MiB leaf gives a 397-package pnpm install ~306 MB and it aborts
/// with `FATAL ERROR: Reached heap limit` after `added 397, done` (Ember,
/// beta.4). Worse, a heap capped at RAM cannot build at all once the
/// workload needs more than RAM: `tsc -p .` on Ember needs ~630 MB on a 613
/// MiB leaf, so the ceiling must extend into swap — measured with 1023 MiB
/// of swap (tsc needs ~630, passes with ~640 in 16 s, with 900–1200 in 10 s;
/// a full `pnpm -r build` passes at 1200 in 12 s) while a synthetic grower
/// past the ceiling still aborts cleanly in seconds (never the step timeout).
/// Three quarters leaves native headroom (RSS, page cache) while the rest
/// of the leaf — RAM and swap alike — absorbs the working set. A ceiling
/// past RAM is safe to run: the thrash watchdog only fires a leaf that is
/// both pinned and out of swap room (`cgroups::build_thrash_pinned`), and a
/// runaway still meets the oom-kill budget error or the step timeout.
const NODE_HEAP_PCT: u64 = 75;

/// V8 heap ceiling in MiB for a build leaf with `memory_mb` of RAM and
/// `swap_mb` of swap: `None` when builds run uncapped (`0` is the old
/// behavior, no `NODE_OPTIONS`). The ceiling is three quarters of the whole
/// leaf budget: without swap this is three quarters of RAM, as before; with
/// swap it extends into the allowance by the same share, because a workload
/// larger than RAM (Ember's `tsc`, ~630 MB on a 613 MiB leaf) can never pass
/// a RAM-only ceiling. A bigger ceiling is not a bigger allocation — V8 only
/// faults what the build touches, spilling the excess into swap — so an
/// oversized ceiling costs nothing until a build genuinely fills it, and then
/// it meets the budget errors or the step timeout like any other overrun.
/// Runner-owned: tenant `NODE_OPTIONS` is dropped in `db::env`, so nothing
/// the tenant sets can widen or narrow this.
pub(crate) fn build_node_heap_max_mb(memory_mb: u64, swap_mb: u64) -> Option<u64> {
    if memory_mb == 0 {
        return None;
    }
    Some((memory_mb + swap_mb) * NODE_HEAP_PCT / 100)
}

/// The runner-owned `NODE_OPTIONS` for one build step (`None` when builds
/// run uncapped): every Node in the step — jup, the package manager it
/// runs, lifecycle scripts, the config converter — sizes its heap from the
/// leaf's real budget instead of V8's default half-of-cgroup.
pub(crate) fn node_heap_flag() -> Option<String> {
    node_heap_flag_for(
        crate::fleet::cgroups::build_memory_mb()?,
        crate::fleet::cgroups::build_swap_mb().unwrap_or(0),
    )
}

/// The runner-owned `NODE_OPTIONS` for an explicit budget (`None` when the
/// RAM cap is `0`): the CI lane sizes its container from config whether or
/// not cgroup containment is active (without containment the globals above
/// stay unset, so the globals-based flag would silently vanish there). CI
/// containers get no swap (`--memory-swap` equals `--memory`), so the lane
/// passes `0` and keeps the old RAM-only share.
pub(crate) fn node_heap_flag_for(memory_mb: u64, swap_mb: u64) -> Option<String> {
    build_node_heap_max_mb(memory_mb, swap_mb).map(|heap| format!("--max-old-space-size={heap}"))
}

/// MiB of leaf RAM per pnpm tarball worker. pnpm's pool defaults to one
/// worker per CPU minus one (31 on a 32-thread box, 1 on a 2-vCPU one), and
/// every worker faults and extracts concurrently: 31 workers OOM a 613 MiB
/// leaf in fetch within a second, while 1–2 survive (Ember, beta.4, measured
/// at 2 and 32 CPUs). So each worker gets half a GiB of RAM to itself, capped
/// by the leaf's CPU share — never more workers than cores, never fewer
/// than one.
const PNPM_WORKER_RAM_MB: u64 = 512;

/// pnpm tarball-worker cap for a build leaf with `memory_mb` of RAM and
/// `cpu_cores` of CPU share: `None` when builds run uncapped (`0` is the old
/// behavior, no `PNPM_MAX_WORKERS`). Runner-owned: tenant `PNPM_MAX_WORKERS`
/// is dropped in `db::env`, so nothing the tenant sets can widen this.
/// npm, Yarn and bun ignore the name, so it is set unconditionally.
pub(crate) fn build_pnpm_workers_max(memory_mb: u64, cpu_cores: u64) -> Option<u64> {
    if memory_mb == 0 {
        return None;
    }
    Some(1.max(cpu_cores.min(memory_mb / PNPM_WORKER_RAM_MB)))
}

/// The runner-owned `PNPM_MAX_WORKERS` for one build step (`None` when
/// builds run uncapped): pnpm's exact worker count, sized from the leaf's
/// real budget instead of the host's CPU count.
pub(crate) fn pnpm_workers_flag() -> Option<String> {
    pnpm_workers_flag_for(
        crate::fleet::cgroups::build_memory_mb()?,
        crate::fleet::cgroups::build_cpu_cores(),
    )
}

/// The runner-owned `PNPM_MAX_WORKERS` for an explicit budget (`None` when
/// `0`): like [`node_heap_flag_for`], for lanes sized from config instead of
/// the cgroup globals.
pub(crate) fn pnpm_workers_flag_for(memory_mb: u64, cpu_cores: u64) -> Option<String> {
    build_pnpm_workers_max(memory_mb, cpu_cores).map(|workers| workers.to_string())
}

/// A V8 heap abort in a step's output: Node SIGABRTs, so the status has no
/// code (`exit None`) and the raw dump names no knob. The signature (Ember's
/// deploy log, beta.4: `FATAL ERROR: Reached heap limit`) is scanned
/// incrementally while the step's pipes drain, so a marker above the bounded
/// tail still earns the budget error instead of a raw dump. Matched as ASCII
/// bytes, so the stream scan and a whole-string scan agree exactly — a
/// replacement character can never create or destroy pure-ASCII markers.
const V8_OOM_MARKERS: &[&[u8]] = &[b"JavaScript heap out of memory", b"Reached heap limit"];

/// Subdirectories of a per-app build cache root.
const CACHE_BUN: &str = "bun";
const CACHE_JUP: &str = "jup";
const CACHE_HOME: &str = "home";

/// The image's read-only store of bundled package managers
/// (`docker/Dockerfile` seeds it at build time with `JUP_HOME` pointed here):
/// jup's own layout, `v1/<name>/<version>/` entries each carrying jup's `.jup`
/// completion marker. World-readable; the build uid must read but never
/// modify the shared copy, so deploys copy (never symlink) entries into the
/// app's own `JUP_HOME`.
pub const BUNDLED_SEED_DIR: &str = "/opt/jup-bundled";

/// A tenant source root pinned before any tenant code runs: the canonical
/// path plus the device and inode it resolved to. Every containment decision
/// taken after the handover — the deploy root, the generated config, key
/// stripping, `cello deploy --read-root` — derives from the verified
/// canonical path, never from a fresh resolution. A tree that was replaced
/// or moved (a rename swap, a symlink planted where the checkout was) fails
/// [`SrcId::verify`], and the run is refused instead of reading or uploading
/// whatever the path happens to name now.
#[derive(Clone, Debug)]
pub struct SrcId {
    canonical: PathBuf,
    dev: u64,
    ino: u64,
}

/// Pin `dir` before the tenant uid can touch it. The checkout must exist;
/// the pin records what it resolves to right now.
pub fn pin_src_dir(dir: &Path) -> anyhow::Result<SrcId> {
    let canonical = dir
        .canonicalize()
        .with_context(|| format!("resolve the source checkout {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&canonical)
            .with_context(|| format!("stat the source checkout {}", canonical.display()))?;
        Ok(SrcId {
            canonical,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(SrcId {
            canonical,
            dev: 0,
            ino: 0,
        })
    }
}

impl SrcId {
    /// Re-resolve the pinned path and refuse anything but the pinned
    /// directory: `metadata` follows a planted symlink to its target, so a
    /// swap or a link in place resolves to a different device or inode and
    /// fails here. Call after every tenant step and before every runner read
    /// of the tree. Past the take-back no tenant process survives to change
    /// the tree, so a pass means the sources about to deploy are the sources
    /// that were built.
    pub fn verify(&self) -> anyhow::Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&self.canonical).with_context(|| {
                format!(
                    "re-resolve the source checkout {}",
                    self.canonical.display()
                )
            })?;
            if meta.dev() != self.dev || meta.ino() != self.ino {
                anyhow::bail!(
                    "the source checkout {} changed under the build (replaced or relinked); refusing to deploy it",
                    self.canonical.display()
                );
            }
        }
        Ok(self.canonical.clone())
    }
}

/// Resolve a step's working directory against the pinned source identity
/// and refuse anything outside it: `build.cwd` comes from the tenant's
/// config, and a `sub` that is a symlink (or was swapped for one) would
/// otherwise run the step outside the checkout. Call before every tenant
/// step, with no tenant process alive from an earlier step to race the
/// resolution; the post-step [`SrcId::verify`] closes the remaining window.
pub fn contained_step_cwd(pin: &SrcId, cwd: &Path) -> anyhow::Result<PathBuf> {
    let base = pin.verify()?;
    let resolved = cwd
        .canonicalize()
        .with_context(|| format!("resolve the step directory {}", cwd.display()))?;
    if !resolved.starts_with(&base) {
        anyhow::bail!(
            "the step directory {} resolves outside the source checkout",
            cwd.display()
        );
    }
    Ok(resolved)
}

/// Open a directory that must already be a real directory: a symlink (or
/// anything else) at the path fails instead of being followed.
#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL byte")
    })?;
    // SAFETY: `raw` is a valid NUL-terminated C string; the fd is owned and
    // `CLOEXEC` keeps it out of any spawned child.
    let fd = unsafe {
        libc::open(
            raw.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh owned descriptor from the successful open.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Open `name` inside `dirfd` as a directory, never following a link.
#[cfg(unix)]
fn openat_dir(
    dirfd: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    let raw = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "entry name contains a NUL byte",
        )
    })?;
    // SAFETY: `raw` names a single entry (readdir names never hold `/`); the
    // open is anchored at `dirfd` and refuses symlinks.
    let fd = unsafe {
        libc::openat(
            dirfd.as_raw_fd(),
            raw.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fresh owned descriptor from the successful open.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Open `name` inside `dirfd` as a file, never following a link and never
/// blocking: `O_NONBLOCK` keeps a tenant FIFO from hanging the walk.
#[cfg(unix)]
fn openat_file_nofollow(
    dirfd: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    let raw = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "entry name contains a NUL byte",
        )
    })?;
    // SAFETY: as in `openat_dir`.
    let fd = unsafe {
        libc::openat(
            dirfd.as_raw_fd(),
            raw.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fresh owned descriptor from the successful open.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// `stat` an entry without following a final symlink.
#[cfg(unix)]
fn fstatat_nofollow(
    dirfd: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let raw = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "entry name contains a NUL byte",
        )
    })?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `raw` is a valid C string; `st` is a valid out-pointer.
    let r = unsafe {
        libc::fstatat(
            dirfd.as_raw_fd(),
            raw.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// The names directly inside `dirfd`. `fdopendir` lists the directory the
/// descriptor anchors, so nothing resolved by name can escape it — a rename
/// or swap racing the listing cannot redirect the walk out of the tree the
/// way a `read_dir` + reopen sequence can. Test-only now that the walks list
/// through [`DirStream`]: it pins the rewind regression.
#[cfg(all(unix, test))]
fn dir_names(dirfd: std::os::fd::BorrowedFd<'_>) -> Vec<std::ffi::OsString> {
    use std::os::fd::AsRawFd;
    let mut out = Vec::new();
    // SAFETY: `dup` hands fdopendir its own descriptor to own; the caller's
    // stays open whatever happens below.
    let dup = unsafe { libc::dup(dirfd.as_raw_fd()) };
    if dup < 0 {
        return out;
    }
    // SAFETY: `dup` is an owned fd; on success the DIR stream owns it and
    // `closedir` releases it, on failure it is closed here.
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        unsafe { libc::close(dup) };
        return out;
    }
    // `readdir` walks the open file description's offset, which `dup`
    // shares with every other descriptor of this directory: a previous
    // listing leaves it at the end and the next one would read empty.
    // Rewind, so every listing of the same fd sees every entry.
    unsafe { libc::rewinddir(dirp) };
    loop {
        // `readdir` on distinct DIR streams is thread-safe; each walk owns
        // its stream.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated by the kernel.
        let bytes = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        out.push(std::ffi::OsString::from_vec(bytes.to_vec()));
    }
    unsafe { libc::closedir(dirp) };
    out
}

/// Bounds every fd-anchored walk: open descriptors are only ever the
/// ancestors of the current entry — every walk below is iterative, never
/// one fd per pending sibling and never recursion — so the depth cap bounds
/// the open-fd count, and the entry cap bounds the work. A 5,000-entry
/// directory at `RLIMIT_NOFILE` 256 lists fine (two transient fds); a tree
/// past either cap fails the operation cleanly instead of exhausting fds or
/// walking forever. Legitimate trees (VICE checkouts, pnpm stores) stay
/// orders of magnitude inside both caps.
#[cfg(unix)]
const MAX_WALK_DEPTH: usize = 256;
#[cfg(unix)]
const MAX_WALK_ENTRIES: u64 = 2_000_000;

#[cfg(unix)]
struct WalkBudget {
    entries: u64,
    limited: bool,
    cap: u64,
}

#[cfg(unix)]
impl Default for WalkBudget {
    fn default() -> Self {
        Self {
            entries: 0,
            limited: false,
            cap: MAX_WALK_ENTRIES,
        }
    }
}

#[cfg(unix)]
impl WalkBudget {
    /// Charge one visited entry; `false` means the walk must stop and fail
    /// the operation.
    fn charge(&mut self) -> bool {
        self.entries = self.entries.saturating_add(1);
        if self.entries > self.cap {
            self.limited = true;
            return false;
        }
        true
    }

    /// A budget with an injectable entry cap: every sized and listed cache
    /// subdirectory gets its own, and tests shrink it to prove the prune
    /// holds at the limit.
    fn with_cap(cap: u64) -> Self {
        Self {
            entries: 0,
            limited: false,
            cap,
        }
    }
}

/// What an fd-anchored ownership walk changed, skipped, failed on, or
/// refused for exceeding the walk bounds.
#[cfg(unix)]
struct ChownReport {
    changed: u64,
    skipped_hardlinks: u64,
    failed: u64,
    limited: bool,
}

/// Iteratively chown the tree anchored at `root` to (`uid`, `gid`). The
/// descent opens each child from its parent's descriptor with `O_NOFOLLOW`
/// and every chown addresses a (`dirfd`, name) pair with
/// `AT_SYMLINK_NOFOLLOW`, so a link swapped in mid-walk renames an entry
/// inside the tree at worst — the walk never lands outside it. Only ancestor
/// descriptors stay open (never one per pending sibling), bounded by
/// `MAX_WALK_DEPTH`; the entry count is bounded by the budget.
///
/// Every mode is masked to `0o777 & !strip` — setuid, setgid and sticky bits
/// never survive a handover or a take-back — and the mode is cleared on the
/// freshly opened descriptor *before* the chown runs: clearing after would
/// re-apply bits the kernel had just dropped, and on a take-back that would
/// mint a setuid-root file from a tenant's mode. Symlinks are lchown-ed,
/// never followed and never chmod-ed. A regular file with more than one
/// link is never chowned: when `refuse_foreign` is unset (the handover) it
/// is always skipped and counted, since handing any of them to the tenant
/// could hand an outside file over with them; when set (the take-back) only
/// the tenant's own links are skipped — owned by anyone else the walk fails,
/// so a tenant link to an outside file refuses the run instead of handing
/// the file over (a pnpm store hardlinked into `node_modules` stays put
/// until the wipe, inert with no tenant process left). Sockets and anything
/// else unopenable keep the chown without a mode change (they cannot carry
/// setuid execution). Modes go through a freshly opened `O_NOFOLLOW`
/// descriptor, never `fchmodat` by name (which would follow a link swapped
/// in after the stat and chmod the target), and the chown addresses that
/// same descriptor — a swap racing the walk can at worst rename an entry
/// inside the tree, never redirect either call outside it.
/// What a [`chown_tree_fd`] walk hands over or takes back.
#[cfg(unix)]
struct ChownSpec {
    uid: u32,
    gid: u32,
    /// Group/other write bits to clear from every regular file and dir.
    strip: u32,
    /// Restore the permissive-umask floor directories and files had before
    /// a restrictive umask (dirs `go+rx`, files `go+r`): the runner boots
    /// with umask 077, so a checkout arrives `0700`/`0600` and a bare
    /// preserve would leave the CI engine (cap-dropped, `CHOWN` only)
    /// unable to read the tree for its handover `chown -R`, and a container
    /// `COPY` of the taken-back bundle unreadable for a non-root image
    /// user. Set for the tenant handover and take-back; service dirs keep
    /// beta modes exactly.
    floor_other: bool,
    /// Chown the anchored root itself (the handover/take-back roots; the
    /// cache contents walk leaves its roots alone).
    chown_root: bool,
    /// The tenant uid whose own multi-link files are skipped; `None` on
    /// the handover, where every multi-link file is skipped.
    tenant_uid: Option<u32>,
    /// Fail on a multi-link file owned by anyone but the tenant (take-back
    /// only; the handover merely skips them).
    refuse_foreign: bool,
}

#[cfg(unix)]
fn chown_tree_fd(
    root: std::os::fd::OwnedFd,
    spec: &ChownSpec,
    budget: &mut WalkBudget,
) -> ChownReport {
    use std::os::fd::{AsFd, AsRawFd};
    let mut report = ChownReport {
        changed: 0,
        skipped_hardlinks: 0,
        failed: 0,
        limited: false,
    };
    if spec.chown_root {
        // SAFETY: `fchown` on the anchored descriptor addresses exactly it.
        if unsafe { libc::fchown(root.as_raw_fd(), spec.uid, spec.gid) } != 0 {
            report.failed += 1;
        } else {
            report.changed += 1;
        }
    }
    // Strictly sequential levels: a subdirectory is descended immediately
    // and its siblings are not even listed until it drains, so the only
    // open descriptors are the ancestors — bounded by `MAX_WALK_DEPTH`.
    let mut stack = vec![DirStream::open(root, 0)];
    while !stack.is_empty() {
        let name = match stack.last_mut().expect("stack is not empty").next_name() {
            Ok(Some(name)) => name,
            Ok(None) => {
                stack.pop();
                continue;
            }
            Err(_) => {
                // An unreadable level is abandoned, never skipped past.
                report.failed += 1;
                stack.pop();
                continue;
            }
        };
        if !budget.charge() {
            report.limited = true;
            return report;
        }
        let (dirfd, depth) = {
            let level = stack.last().expect("stack is not empty");
            (level.fd.as_fd(), level.depth)
        };
        let Ok(st) = fstatat_nofollow(dirfd, &name) else {
            // An entry that vanishes mid-walk (a build cleaning its own
            // output) counts as failure here (ownership must be exact),
            // unlike the size walk which only measures.
            report.failed += 1;
            continue;
        };
        let Ok(cname) = std::ffi::CString::new(name.as_bytes()) else {
            report.failed += 1;
            continue;
        };
        // SAFETY: every call below addresses (`dirfd`, `cname`) with
        // no-follow flags; the kernel never resolves outside the anchor.
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                let r = unsafe {
                    libc::fchownat(
                        dirfd.as_raw_fd(),
                        cname.as_ptr(),
                        spec.uid,
                        spec.gid,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if r != 0 {
                    report.failed += 1;
                } else {
                    report.changed += 1;
                }
            }
            libc::S_IFDIR => {
                if depth + 1 > MAX_WALK_DEPTH {
                    report.limited = true;
                    return report;
                }
                match openat_dir(dirfd, &name) {
                    Ok(child) => {
                        // Masked first, chown second: the mode can never
                        // carry setuid/setgid/sticky into the new owner.
                        // The floor restores group/other traverse lost to a
                        // restrictive umask (see `floor_other`).
                        let mut mode = (st.st_mode & 0o777) & !spec.strip;
                        if spec.floor_other {
                            mode |= 0o055;
                        }
                        let mut ok = true;
                        if unsafe { libc::fchmod(child.as_raw_fd(), mode) } != 0 {
                            ok = false;
                        }
                        if ok && unsafe { libc::fchown(child.as_raw_fd(), spec.uid, spec.gid) } != 0
                        {
                            ok = false;
                        }
                        if ok {
                            report.changed += 1;
                        } else {
                            report.failed += 1;
                        }
                        stack.push(DirStream::open(child, depth + 1));
                    }
                    Err(_) => {
                        report.failed += 1;
                    }
                }
            }
            _ => {
                if st.st_nlink > 1 && (spec.refuse_foreign && Some(st.st_uid) != spec.tenant_uid) {
                    // Another name owned by someone else addresses the
                    // same bytes: refuse rather than hand the outside
                    // file over.
                    report.failed += 1;
                    continue;
                }
                if st.st_nlink > 1 {
                    report.skipped_hardlinks += 1;
                    continue;
                }
                match openat_file_nofollow(dirfd, &name) {
                    Ok(file) => {
                        // Masked first, chown second, same as dirs above —
                        // both on the freshly opened descriptor, so a swap
                        // racing the walk cannot split them across files.
                        // The floor restores group/other read lost to a
                        // restrictive umask (see `floor_other`); when the
                        // owner execute bit is set the floor adds group/other
                        // execute too, or a `0700` script arrives `0744` and
                        // a non-root image user cannot run it.
                        let mut mode = (st.st_mode & 0o777) & !spec.strip;
                        if spec.floor_other {
                            mode |= 0o044;
                            if mode & 0o100 != 0 {
                                mode |= 0o011;
                            }
                        }
                        if unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0 {
                            report.failed += 1;
                            continue;
                        }
                        if unsafe { libc::fchown(file.as_raw_fd(), spec.uid, spec.gid) } != 0 {
                            report.failed += 1;
                        } else {
                            report.changed += 1;
                        }
                    }
                    Err(_) => {
                        let r = unsafe {
                            libc::fchownat(
                                dirfd.as_raw_fd(),
                                cname.as_ptr(),
                                spec.uid,
                                spec.gid,
                                libc::AT_SYMLINK_NOFOLLOW,
                            )
                        };
                        if r != 0 {
                            report.failed += 1;
                        } else {
                            report.changed += 1;
                        }
                    }
                }
            }
        }
    }
    report
}

/// One directory level of an iterative walk: the descriptor plus its own
/// `getdents64` cursor. The cursor lives in the level (not in a shared
/// stream), so suspending a level to descend and resuming it afterwards
/// re-reads exactly where it stopped — no re-listing, no lost entries, no
/// second offset.
#[cfg(unix)]
struct DirStream {
    fd: std::os::fd::OwnedFd,
    depth: usize,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    exhausted: bool,
}

#[cfg(unix)]
impl DirStream {
    fn open(fd: std::os::fd::OwnedFd, depth: usize) -> Self {
        Self {
            fd,
            depth,
            buf: vec![0u8; 8192],
            pos: 0,
            end: 0,
            exhausted: false,
        }
    }

    /// A second cursor over the same directory: the duplicate shares the
    /// offset, which may sit at the end from an earlier listing, so the
    /// offset is rewound and the new stream reads from the start.
    fn reopen(dirfd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        // SAFETY: `dup` returns an owned descriptor (or -1 with errno).
        let dup = unsafe { libc::dup(dirfd.as_raw_fd()) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // The duplicate shares the open-file offset: rewind it, since an
        // earlier listing may have left it at the end.
        // SAFETY: `lseek` on an owned directory descriptor cannot fail
        // addressably; a failure is reported, never ignored.
        if unsafe { libc::lseek(dup, 0, libc::SEEK_SET) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(dup) };
            return Err(e);
        }
        // SAFETY: fresh owned descriptor from the successful `dup`.
        Ok(Self::open(
            unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) },
            0,
        ))
    }

    /// The next entry name, or `None` once drained. Entries `.` and `..`
    /// are skipped here so no walker can climb out.
    fn next_name(&mut self) -> std::io::Result<Option<std::ffi::OsString>> {
        use std::os::fd::AsRawFd;
        loop {
            if self.pos < self.end {
                // `linux_dirent64`: d_ino u64, d_off i64, d_reclen u16 at 16,
                // d_type u8 at 18, d_name bytes from 19 to the first NUL.
                let base = self.pos;
                let reclen =
                    u16::from_ne_bytes([self.buf[base + 16], self.buf[base + 17]]) as usize;
                if reclen < 19 || base + reclen > self.end {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "short directory entry",
                    ));
                }
                let raw = &self.buf[base + 19..base + reclen];
                let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                self.pos = base + reclen;
                if &raw[..len] == b"." || &raw[..len] == b".." {
                    continue;
                }
                return Ok(Some(std::ffi::OsString::from_vec(raw[..len].to_vec())));
            }
            if self.exhausted {
                return Ok(None);
            }
            // SAFETY: `buf` is a valid out-buffer; `getdents64` fills it
            // with entries of this directory only.
            let n = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    self.fd.as_raw_fd(),
                    self.buf.as_mut_ptr(),
                    self.buf.len(),
                )
            };
            if n < 0 {
                // `syscall` follows the libc convention: -1 with `errno` set.
                return Err(std::io::Error::last_os_error());
            }
            if n == 0 {
                self.exhausted = true;
                return Ok(None);
            }
            self.pos = 0;
            self.end = n as usize;
        }
    }
}

/// How long the `rm -rf` of a tenant tree may run: deletions are fast (a
/// 100,000-level chain removes in half a second with a 256-fd limit), so ten
/// minutes is a generous ceiling that still fails a wedged filesystem
/// instead of hanging the caller.
#[cfg(unix)]
const RM_TREE_TIMEOUT: Duration = Duration::from_secs(600);

/// The pre-spawn verdict for [`remove_tree_rm`]: the target is already gone,
/// unlinked directly, or a real directory for `rm` to remove.
#[cfg(unix)]
enum RmTarget {
    Gone,
    Unlinked,
    RemoveDir,
}

/// `lstat` the target and check the parent, before any child spawns: a
/// missing target is already gone; a symlink or non-directory unlinks as the
/// entry itself (never its target); a real directory needs a runner-owned
/// parent at this moment — every caller removes below `cache/<slug>`,
/// `builds/<slug>` or a caller-owned temp dir — and an absolute path, so the
/// child addresses exactly this tree.
#[cfg(unix)]
fn rm_tree_precheck(path: &Path) -> anyhow::Result<RmTarget> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RmTarget::Gone),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            std::fs::remove_file(path).with_context(|| format!("unlink {}", path.display()))?;
            Ok(RmTarget::Unlinked)
        }
        Ok(_) => {
            if !path.is_absolute() {
                anyhow::bail!("refuse to remove a relative tree {}", path.display());
            }
            let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
                anyhow::bail!(
                    "refuse to remove a tree without a parent {}",
                    path.display()
                );
            };
            let owner = std::fs::metadata(parent)
                .with_context(|| format!("inspect the parent of {}", path.display()))?;
            use std::os::unix::fs::MetadataExt;
            // SAFETY: `geteuid` cannot fail.
            if owner.uid() != unsafe { libc::geteuid() } {
                anyhow::bail!(
                    "refuse to remove {}: its parent is not runner-owned",
                    path.display()
                );
            }
            Ok(RmTarget::RemoveDir)
        }
    }
}

/// Delete the whole tree at `path`, never following anything: a missing path
/// is already gone; a symlink or non-directory unlinks as the entry itself
/// (never its target); a real directory goes through coreutils `rm -rf
/// --one-file-system -- <absolute path>` as a spawned child (cleared env
/// with a fixed `PATH`, stdin null, output captured with a cap,
/// `kill_on_drop`, a generous timeout). No walker, no depth or entry limit,
/// no per-level descriptor: tenant-shaped chains of any depth remove without
/// exhausting the runner. An error when `rm` fails or the target still exists
/// afterwards.
#[cfg(unix)]
pub async fn remove_tree_rm(path: PathBuf) -> anyhow::Result<()> {
    remove_tree_rm_impl(path, Path::new("rm")).await
}

/// [`remove_tree_rm`] with an injectable `rm` binary: tests point it at a
/// failing command to prove a surviving target is an error.
#[cfg(unix)]
async fn remove_tree_rm_impl(path: PathBuf, rm: &Path) -> anyhow::Result<()> {
    match rm_tree_precheck(&path)? {
        RmTarget::Gone | RmTarget::Unlinked => Ok(()),
        RmTarget::RemoveDir => {
            let mut cmd = tokio::process::Command::new(rm);
            cmd.args(["-rf", "--one-file-system", "--"])
                .arg(&path)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            {
                use std::os::unix::process::CommandExt;
                cmd.as_std_mut().process_group(0);
            }
            let child = cmd
                .spawn()
                .with_context(|| format!("spawn rm for {}", path.display()))?;
            let pid = child.id();
            // Bounded wait with the runner's caps: a wedged filesystem fails
            // the wipe instead of hanging the worker.
            let output = finish_bounded(child, pid, RM_TREE_TIMEOUT, None).await?;
            if !output.status.success() {
                anyhow::bail!(
                    "rm {} failed: {}",
                    path.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            if std::fs::symlink_metadata(&path).is_ok() {
                anyhow::bail!("rm {} left the tree behind", path.display());
            }
            Ok(())
        }
    }
}

/// Blocking half of [`remove_tree_rm`]: the same precheck, then a
/// synchronous `rm` child for sync contexts (bundled-manager seeding) and
/// for `Drop` guards with no runtime to spawn on. Async callers use
/// [`remove_tree_rm`], which never blocks a worker.
#[cfg(unix)]
pub fn remove_tree_rm_blocking(path: &Path) -> anyhow::Result<()> {
    match rm_tree_precheck(path)? {
        RmTarget::Gone | RmTarget::Unlinked => Ok(()),
        RmTarget::RemoveDir => {
            let out = std::process::Command::new("rm")
                .args(["-rf", "--one-file-system", "--"])
                .arg(path)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::null())
                .output()
                .with_context(|| format!("spawn rm for {}", path.display()))?;
            if !out.status.success() {
                anyhow::bail!(
                    "rm {} failed: {}",
                    path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if std::fs::symlink_metadata(path).is_ok() {
                anyhow::bail!("rm {} left the tree behind", path.display());
            }
            Ok(())
        }
    }
}

/// Non-Unix fallback: no `rm --one-file-system` here, so a plain recursive
/// removal. Production runs on Linux; this only keeps macOS dev builds
/// compiling.
#[cfg(not(unix))]
pub async fn remove_tree_rm(path: PathBuf) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(&path),
        Ok(_) => std::fs::remove_file(&path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
    .with_context(|| format!("remove {}", path.display()))
}

/// Non-Unix fallback for [`remove_tree_rm_blocking`].
#[cfg(not(unix))]
pub fn remove_tree_rm_blocking(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
    .with_context(|| format!("remove {}", path.display()))
}

/// Make `path` a real directory with `mode`, never following a link: a
/// symlink or file where the directory belongs is unlinked (the entry
/// itself, never its target) and replaced with a fresh directory; a missing
/// directory is created; an existing real directory keeps its entries. Every
/// directory the runner creates beside tenant-writable ground (cache roots,
/// throwaway caches, the per-step tmp) goes through this, so a link a tenant
/// planted between steps becomes a real dir instead of a chown, chmod or
/// copy through it. The mode goes through the anchored descriptor, so even a
/// swap racing this call still chmods the directory, never a target.
#[cfg(unix)]
pub fn ensure_real_dir(path: &Path, mode: u32) -> anyhow::Result<()> {
    // Parents are runner-controlled in every flow that calls this (work and
    // cache roots the runner created, or an existing checkout), so they are
    // created normally; only the final component — the one a tenant could
    // have swapped for a link — is repaired without following.
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent of {}", path.display()))?;
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            std::fs::remove_file(path)
                .with_context(|| format!("unlink a planted entry at {}", path.display()))?;
            std::fs::create_dir(path)
                .with_context(|| format!("create directory {}", path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path)
                .with_context(|| format!("create directory {}", path.display()))?;
        }
        Err(e) => {
            return Err(e).with_context(|| format!("inspect {}", path.display()));
        }
    }
    let fd =
        open_dir_nofollow(path).with_context(|| format!("reopen directory {}", path.display()))?;
    use std::os::fd::AsRawFd;
    // SAFETY: `fchmod` on the anchored descriptor cannot address another file.
    if unsafe { libc::fchmod(fd.as_raw_fd(), mode as libc::mode_t) } != 0 {
        anyhow::bail!("chmod the directory {}", path.display());
    }
    Ok(())
}

/// Recursively hand `path` to (`uid`, `gid`) for a tenant step, never
/// following symlinks: a tenant tree can contain `x -> /data/noite.sqlite`,
/// and a following chown run by the runner (`CAP_CHOWN`) would give the build
/// uid the platform database. Other-write bits are stripped from every entry
/// (and setuid, setgid and sticky bits, cleared before the chown runs, so a
/// tenant `chmod 4755` can never become a setuid-tenant binary) — while the
/// permissive-umask read/execute floor is restored (a restrictive umask must
/// not leave the tree untraversable for the CI engine or unreadable for a
/// non-root container image user). Containment rests on the `0750` work dir
/// above, which no other uid can traverse. `root_mode` reseats the top
/// directory itself (the source root becomes `0755`). Returns false when any
/// entry could not be moved (needs `CAP_CHOWN`) or the walk bounds trip.
#[cfg(unix)]
pub fn handover_tree(path: &Path, uid: u32, gid: u32, root_mode: Option<u32>) -> bool {
    handover_tree_strip(path, uid, gid, root_mode, 0o002, true)
}

/// The pre-handover twin of [`take_back_tree`] for every other state dir the
/// runner hands to a service uid (fleet state, replay sides, the platform
/// dir): fd-anchored, no-follow, special bits cleared. Ordinary modes are
/// preserved exactly as the old name-based walk left them (it never chmod-ed
/// at all) — service uids keep reading what they read before.
#[cfg(unix)]
pub fn lchown_tree(path: &Path, uid: u32, gid: u32) -> bool {
    handover_tree_strip(path, uid, gid, None, 0o000, false)
}

/// [`handover_tree`] and [`lchown_tree`] with the caller-chosen strip set:
/// tenant checkouts lose other-write (`0o002`), service dirs lose nothing
/// (`0o000`); setuid/setgid/sticky never survive either way. The tenant
/// handover also restores the other read/execute floor (see
/// [`ChownSpec::floor_other`]).
#[cfg(unix)]
fn handover_tree_strip(
    path: &Path,
    uid: u32,
    gid: u32,
    root_mode: Option<u32>,
    strip: u32,
    floor_other: bool,
) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(fd) = open_dir_nofollow(path) else {
        return false;
    };
    // SAFETY: anchored descriptor calls; the mode is cleared before the
    // chown so it can never carry special bits into the new owner.
    if let Some(mode) = root_mode {
        if unsafe { libc::fchmod(fd.as_raw_fd(), mode as libc::mode_t) } != 0 {
            return false;
        }
    }
    if unsafe { libc::fchown(fd.as_raw_fd(), uid, gid) } != 0 {
        return false;
    }
    let mut budget = WalkBudget::default();
    let spec = ChownSpec {
        uid,
        gid,
        strip,
        floor_other,
        chown_root: false,
        tenant_uid: None,
        refuse_foreign: false,
    };
    let report = chown_tree_fd(fd, &spec, &mut budget);
    report.failed == 0 && !report.limited
}

/// What a take-back changed, skipped, failed on, or refused for exceeding
/// the walk bounds, counted so the caller can tell a clean tree from one
/// that held outside links.
#[cfg(unix)]
pub struct TakeBackReport {
    pub changed: u64,
    pub skipped_hardlinks: u64,
    pub failed: u64,
    pub limited: bool,
}

/// Take `path` back from the tenant uid `tenant_uid` to (`uid`, `gid`) once
/// its processes are confirmed dead, fd-anchored end to end: no
/// check-then-reopen by name anywhere, so a link swapped in mid-walk cannot
/// redirect the walk outside the tree. Group/other write bits are stripped
/// from every entry, setuid/setgid/sticky bits unconditionally, and the mode
/// is cleared *before* the chown runs so a tenant `chmod 4755` can never
/// come back as a setuid-root file. A regular file with more than one link
/// owned by the tenant uid is skipped and counted, never chowned: a pnpm
/// store hardlinked into `node_modules` stays tenant-owned until the
/// worktree is wiped, which is inert with no tenant process left. The same
/// shape owned by anyone else fails the walk: a tenant link to an outside
/// file refuses the run instead of handing the file over.
#[cfg(unix)]
pub fn take_back_tree(path: &Path, uid: u32, gid: u32, tenant_uid: u32) -> TakeBackReport {
    use std::os::fd::AsRawFd;
    let clean = TakeBackReport {
        changed: 0,
        skipped_hardlinks: 0,
        failed: 0,
        limited: false,
    };
    let Ok(fd) = open_dir_nofollow(path) else {
        return TakeBackReport { failed: 1, ..clean };
    };
    // SAFETY: anchored descriptor calls on the take-back root; masked mode
    // first so nothing special survives into the runner's ownership.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return TakeBackReport { failed: 1, ..clean };
    }
    let mode = (st.st_mode & 0o777) & !(0o022 as libc::mode_t);
    if unsafe { libc::fchmod(fd.as_raw_fd(), mode) } != 0 {
        return TakeBackReport { failed: 1, ..clean };
    }
    if unsafe { libc::fchown(fd.as_raw_fd(), uid, gid) } != 0 {
        return TakeBackReport { failed: 1, ..clean };
    }
    let mut budget = WalkBudget::default();
    let spec = ChownSpec {
        uid,
        gid,
        strip: 0o022,
        floor_other: true,
        chown_root: false,
        tenant_uid: Some(tenant_uid),
        refuse_foreign: true,
    };
    let report = chown_tree_fd(fd, &spec, &mut budget);
    TakeBackReport {
        changed: report.changed + 1,
        skipped_hardlinks: report.skipped_hardlinks,
        failed: report.failed,
        limited: report.limited,
    }
}

/// A runner-owned work dir the tenant group may list and traverse but never
/// write or rename in: root-owned, group `gid`, `0750`. The source checkout
/// below it is handed over separately; nothing else inside ever belongs to
/// the tenant. Package managers list parent directories while resolving the
/// project, so traverse-only (`0710`) breaks real installs; group
/// list-plus-traverse keeps them working while other apps' uids — neither
/// root nor in this group — still cannot read, write, traverse or even list
/// a live worktree.
#[cfg(unix)]
pub fn confine_work_dir(work: &Path, gid: u32) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(fd) = open_dir_nofollow(work) else {
        return false;
    };
    // SAFETY: anchored descriptor calls.
    unsafe { libc::fchown(fd.as_raw_fd(), 0, gid) == 0 && libc::fchmod(fd.as_raw_fd(), 0o750) == 0 }
}

/// Copy one regular file without following either end: the source opens
/// `O_NOFOLLOW`, the target is created `O_CREAT | O_EXCL | O_NOFOLLOW`, so a
/// link swapped in at either end fails the copy instead of redirecting it.
#[cfg(unix)]
fn copy_file_at(
    src: std::os::fd::BorrowedFd<'_>,
    dst: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    mode: u32,
) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, IntoRawFd};
    let raw = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "entry name contains a NUL byte",
        )
    })?;
    // SAFETY: (`src`, `raw`) / (`dst`, `raw`) anchored opens; the target is
    // exclusive-create, so a pre-existing entry (a swapped-in link included)
    // fails instead of being overwritten.
    let s = unsafe {
        libc::openat(
            src.as_raw_fd(),
            raw.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if s < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let d = unsafe {
        libc::openat(
            dst.as_raw_fd(),
            raw.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if d < 0 {
        unsafe { libc::close(s) };
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both are fresh owned descriptors from the successful opens.
    let mut s = unsafe { std::fs::File::from_raw_fd(s) };
    let mut d = unsafe { std::fs::File::from_raw_fd(d) };
    let result = std::io::copy(&mut s, &mut d).map(|_| ());
    // `into_raw_fd` keeps the descriptors open for the chmod below; they
    // close when `s`/`d` drop at the end of this function.
    let (s_raw, d_raw) = (s.into_raw_fd(), d.into_raw_fd());
    // SAFETY: both descriptors are still open and owned here.
    let chmod = unsafe { libc::fchmod(d_raw, (mode & 0o777) as libc::mode_t) };
    unsafe {
        libc::close(s_raw);
        libc::close(d_raw);
    }
    result?;
    if chmod != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// One level of an iterative copy: the source listing plus the target
/// directory it fills. Ancestors only, like every other walk here.
#[cfg(unix)]
struct CopyLevel {
    src: DirStream,
    dst: std::os::fd::OwnedFd,
}

/// Recursively copy `src` into `dst` without following symlinks on either
/// side: directories are created fresh (`EEXIST` — a swapped-in entry —
/// aborts), links are recreated from their (unresolved) targets, files go
/// through [`copy_file_at`]. Sockets, fifos and devices in an image-owned
/// seed carry no package bytes and are skipped rather than recreated.
#[cfg(unix)]
fn copy_tree_fd(
    src: std::os::fd::OwnedFd,
    dst: std::os::fd::OwnedFd,
    budget: &mut WalkBudget,
) -> std::io::Result<()> {
    use std::os::fd::{AsFd, AsRawFd};
    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, msg);
    let mut stack = vec![CopyLevel {
        src: DirStream::open(src, 0),
        dst,
    }];
    while !stack.is_empty() {
        let name = match stack
            .last_mut()
            .expect("stack is not empty")
            .src
            .next_name()
        {
            Ok(Some(name)) => name,
            Ok(None) => {
                stack.pop();
                continue;
            }
            Err(e) => return Err(e),
        };
        if !budget.charge() {
            return Err(invalid("copy exceeds the walk entry budget"));
        }
        let (srcfd, dstfd, depth) = {
            let level = stack.last().expect("stack is not empty");
            (level.src.fd.as_fd(), level.dst.as_fd(), level.src.depth)
        };
        let st = fstatat_nofollow(srcfd, &name)?;
        let cname = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "entry name contains a NUL byte",
            )
        })?;
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFDIR {
            if depth + 1 > MAX_WALK_DEPTH {
                return Err(invalid("copy exceeds the walk depth limit"));
            }
            // SAFETY: anchored `mkdirat`; the target tree is fresh, so
            // `EEXIST` means a planted entry and aborts the copy.
            let r = unsafe { libc::mkdirat(dstfd.as_raw_fd(), cname.as_ptr(), 0o755) };
            if r != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let s = openat_dir(srcfd, &name)?;
            let d = openat_dir(dstfd, &name)?;
            if unsafe { libc::fchmod(d.as_raw_fd(), st.st_mode & 0o777) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            stack.push(CopyLevel {
                src: DirStream::open(s, depth + 1),
                dst: d,
            });
        } else if kind == libc::S_IFLNK {
            let mut size = 256usize;
            let target = loop {
                let mut buf = vec![0u8; size];
                // SAFETY: `buf` is a valid out-buffer of `buf.len()` bytes.
                let n = unsafe {
                    libc::readlinkat(
                        srcfd.as_raw_fd(),
                        cname.as_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                if n < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if (n as usize) < buf.len() {
                    buf.truncate(n as usize);
                    break buf;
                }
                size *= 2;
                if size > 65536 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "link target too long",
                    ));
                }
            };
            let target = std::ffi::CString::new(target).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "link target contains a NUL byte",
                )
            })?;
            // SAFETY: anchored `symlinkat`; recreates the link itself.
            let r = unsafe { libc::symlinkat(target.as_ptr(), dstfd.as_raw_fd(), cname.as_ptr()) };
            if r != 0 {
                return Err(std::io::Error::last_os_error());
            }
        } else if kind == libc::S_IFREG {
            copy_file_at(srcfd, dstfd, &name, st.st_mode)?;
        }
    }
    if budget.limited {
        return Err(invalid("copy exceeds the walk entry budget"));
    }
    Ok(())
}

/// Copy a bundled manager (`name@version`, e.g. from
/// `package_manager::PackageManager::bundled`) from `seed_dir` (production:
/// `BUNDLED_SEED_DIR`) into the app's `JUP_HOME`, so jup runs the installed
/// exact version with no registry request. Copies only when the versioned
/// entry (with jup's `.jup` marker) is missing; returns true when the entry is
/// present afterwards. Any failure returns false so the caller falls back to
/// today's behavior (jup downloads the release): dev targets and old images
/// have no seed.
///
/// The app cache persists across deploys and held tenant writes, so every
/// level is opened without following: a planted link becomes a repair, never
/// a copy through it. An entry that is a link or a file is unlinked (itself);
/// a real directory without the marker (a half-written copy, tenant debris)
/// is discarded whole and copied fresh; a copy that fails midway is removed
/// again, so a half-written entry never satisfies the next deploy.
pub fn seed_bundled_manager(seed_dir: &Path, cache: &Path, name: &str, version: &str) -> bool {
    #[cfg(not(unix))]
    {
        let _ = (seed_dir, cache, name, version);
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        // The chain stays runner-owned here (the handover below moves only
        // the contents): a link at any level is unlinked and recreated.
        let jup = cache.join(CACHE_JUP);
        for dir in [jup.clone(), jup.join("v1"), jup.join("v1").join(name)] {
            if ensure_real_dir(&dir, 0o755).is_err() {
                return false;
            }
        }
        let target = jup.join("v1").join(name).join(version);
        // Already seeded: a real directory carrying jup's marker. The marker
        // read goes through the anchored descriptor, so a link at the entry
        // reads as absent instead of following out.
        if let Ok(fd) = open_dir_nofollow(&target) {
            let seeded = fstatat_nofollow(fd.as_fd(), std::ffi::OsStr::new(".jup"))
                .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG);
            if seeded {
                return true;
            }
            // A real dir without the marker: discard the whole entry, then
            // copy fresh below.
            if remove_tree_rm_blocking(&target).is_err() {
                return false;
            }
        } else if std::fs::symlink_metadata(&target).is_ok() {
            // A symlink or file at the entry: unlink the entry itself.
            if std::fs::remove_file(&target).is_err() {
                return false;
            }
        }
        let source = seed_dir.join("v1").join(name).join(version);
        let Ok(src_fd) = open_dir_nofollow(&source) else {
            let _ = remove_tree_rm_blocking(&target);
            return false;
        };
        if std::fs::create_dir(&target).is_err() {
            let _ = remove_tree_rm_blocking(&target);
            return false;
        }
        let Ok(dst_fd) = open_dir_nofollow(&target) else {
            let _ = remove_tree_rm_blocking(&target);
            return false;
        };
        let mut budget = WalkBudget::default();
        if copy_tree_fd(src_fd, dst_fd, &mut budget).is_err() {
            let _ = remove_tree_rm_blocking(&target);
            return false;
        }
        // The fds moved into the copy; re-open to check the marker through
        // a fresh anchored descriptor.
        if let Ok(fd) = open_dir_nofollow(&target) {
            use std::os::fd::AsFd;
            if fstatat_nofollow(fd.as_fd(), std::ffi::OsStr::new(".jup"))
                .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG)
            {
                return true;
            }
        }
        let _ = remove_tree_rm_blocking(&target);
        false
    }
}

/// Tenant sandbox: uid/gid drop + explicit env (SPEC, Build and release sandbox).
/// `uid: None` = current user (dev only, single-tenant).
/// `cache: None` = a throwaway `.build-cache` inside the worktree; `Some` =
/// the persistent per-app cache root (T5.1).
/// `cgroup: None` = no build containment on this install; `Some` = the
/// deploy's capped build leaf, which the step enters before dropping uid.
/// `fail_closed` = cloud tenancy: the step fails when its leaf's processes
/// cannot be confirmed dead afterwards, instead of today's killpg best
/// effort. Single-tenant installs without cgroups keep working as before.
pub struct Sandbox<'a> {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub env: &'a [(&'a str, &'a str)],
    pub cache: Option<&'a Path>,
    pub cgroup: Option<&'a Path>,
    pub fail_closed: bool,
}

/// Probe whether uid drops work (needs CAP_SETUID/CAP_SETGID or root).
pub fn can_drop_uid(uid: u32, gid: u32) -> bool {
    #[cfg(unix)]
    {
        // Fork-free probe: try setuid in a child `id` process via `su`-less
        // `setpriv`-style check is overkill; attempt a no-op `sh` with uid
        // set and see if it spawns. Cheap and cached by the caller.
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("/bin/true");
        cmd.uid(uid).gid(gid);
        cmd.status().map(|s| s.success()).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = (uid, gid);
        false
    }
}

/// The persistent cache root stays runner-owned with real `bun`, `jup` and
/// `home` subdirectories: a missing root or subdir is created, a symlink or
/// file where one belongs is unlinked (the entry itself, never its target)
/// and replaced with a real directory. The tenant owns only what is inside
/// the subdirectories (see [`handover_cache_contents`]); the root and the
/// subdirectories themselves never change hands, so one deploy cannot
/// redirect another's cache through a planted link.
#[cfg(unix)]
pub fn ensure_build_cache_dirs(cache: &Path) -> anyhow::Result<()> {
    ensure_real_dir(cache, 0o711)?;
    // An existing root from the old layout is tenant-owned: take it back to
    // the runner, or the next handover would run inside a tenant-owned
    // directory. A non-root dev install cannot chown to root and keeps its
    // self-owned root; the privileged lane proves the production path.
    let fd = open_dir_nofollow(cache)
        .with_context(|| format!("reopen cache root {}", cache.display()))?;
    {
        use std::os::fd::AsRawFd;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` on the anchored descriptor.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            anyhow::bail!("stat cache root {}", cache.display());
        }
        if st.st_uid != 0 || st.st_gid != 0 {
            // SAFETY: anchored descriptor call.
            if unsafe { libc::fchown(fd.as_raw_fd(), 0, 0) } != 0 {
                // SAFETY: geteuid cannot fail.
                if unsafe { libc::geteuid() } == 0 {
                    anyhow::bail!("take cache root {} back to the runner", cache.display());
                }
            }
            if unsafe { libc::fchmod(fd.as_raw_fd(), 0o711) } != 0 {
                anyhow::bail!("chmod cache root {}", cache.display());
            }
        }
    }
    for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
        ensure_real_dir(&cache.join(sub), 0o755)?;
    }
    Ok(())
}

/// Hand the cache contents — never the root or the subdirectories
/// themselves — to the tenant uid: each subdirectory stays runner-owned,
/// group `gid`, `0770` (the tenant writes through its group; other apps'
/// uids see `---`), and every entry inside moves to (`uid`, `gid`) with
/// other bits stripped, fd-anchored like every other walk here. Returns
/// false when anything could not be moved (needs `CAP_CHOWN`); the caller
/// keeps today's warn-and-continue.
#[cfg(unix)]
pub fn handover_cache_contents(cache: &Path, uid: u32, gid: u32) -> bool {
    use std::os::fd::AsRawFd;
    let mut ok = true;
    let mut budget = WalkBudget::default();
    for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
        let Ok(fd) = open_dir_nofollow(&cache.join(sub)) else {
            ok = false;
            continue;
        };
        // SAFETY: anchored descriptor calls; masked mode first so nothing
        // special survives, then the owner moves.
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o770) } != 0 {
            ok = false;
            continue;
        }
        if unsafe { libc::fchown(fd.as_raw_fd(), 0, gid) } != 0 {
            ok = false;
            continue;
        }
        let spec = ChownSpec {
            uid,
            gid,
            strip: 0o007,
            floor_other: false,
            chown_root: false,
            tenant_uid: None,
            refuse_foreign: false,
        };
        let report = chown_tree_fd(fd, &spec, &mut budget);
        if report.failed > 0 || report.limited {
            ok = false;
        }
    }
    ok
}

/// Total bytes under `dir`, never following symlinks: a link counts nothing
/// (its target lives outside the accounting) and a real directory is
/// measured without following. A missing directory counts nothing; a
/// directory that cannot be read is an error, never a silent zero — quota
/// and prune decisions must not rest on an unread tree.
pub fn dir_bytes(dir: &Path) -> anyhow::Result<u64> {
    #[cfg(unix)]
    {
        dir_bytes_with_cap(dir, MAX_WALK_ENTRIES)
    }
    #[cfg(not(unix))]
    {
        let mut total = 0u64;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = std::fs::read_dir(&d).with_context(|| format!("list {}", d.display()))?;
            for entry in rd.flatten() {
                let Ok(m) = std::fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if m.file_type().is_dir() {
                    stack.push(entry.path());
                } else if !m.file_type().is_symlink() {
                    total = total.saturating_add(m.len());
                }
            }
        }
        Ok(total)
    }
}

/// [`dir_bytes`] with an injectable walk entry cap: the prune sizes every
/// cache subdirectory against its own budget.
#[cfg(unix)]
fn dir_bytes_with_cap(dir: &Path, entry_cap: u64) -> anyhow::Result<u64> {
    use std::os::fd::AsFd;
    let fd = match open_dir_nofollow(dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(e).with_context(|| format!("open {}", dir.display()));
        }
    };
    let mut budget = WalkBudget::with_cap(entry_cap);
    tree_bytes_limited(fd.as_fd(), &mut budget)
}

/// Byte size of the tree anchored at `root`, never following symlinks.
/// Iterative over strictly sequential levels (ancestors only, bounded by
/// `MAX_WALK_DEPTH`); the entry count is bounded by the budget.
#[cfg(unix)]
fn tree_bytes_limited(
    dirfd: std::os::fd::BorrowedFd<'_>,
    budget: &mut WalkBudget,
) -> anyhow::Result<u64> {
    use std::os::fd::AsFd;
    let mut total = 0u64;
    let mut stack = vec![DirStream::reopen(dirfd)?];
    while !stack.is_empty() {
        let name = match stack.last_mut().expect("stack is not empty").next_name() {
            Ok(Some(name)) => name,
            Ok(None) => {
                stack.pop();
                continue;
            }
            Err(e) => {
                return Err(e).context("list a worktree level");
            }
        };
        if !budget.charge() {
            anyhow::bail!("worktree exceeds the walk entry budget");
        }
        let (dirfd, depth) = {
            let level = stack.last().expect("stack is not empty");
            (level.fd.as_fd(), level.depth)
        };
        let Ok(st) = fstatat_nofollow(dirfd, &name) else {
            continue;
        };
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            if depth + 1 > MAX_WALK_DEPTH {
                anyhow::bail!("worktree exceeds the walk depth limit");
            }
            match openat_dir(dirfd, &name) {
                Ok(child) => stack.push(DirStream::open(child, depth + 1)),
                // A vanished entry (a build cleaning its own output) stays
                // skipped, like the failed stat above; anything else —
                // notably an unreadable level — fails the walk instead of
                // silently undercounting the quota.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "cannot read a worktree level at {}",
                            std::path::Path::new(&name).display()
                        )
                    });
                }
            }
        } else if st.st_mode & libc::S_IFMT != libc::S_IFLNK {
            total = total.saturating_add(st.st_size.max(0) as u64);
        }
    }
    if budget.limited {
        anyhow::bail!("worktree exceeds the walk entry budget");
    }
    Ok(total)
}

/// Refuse a worktree above the disk quota (SPEC, Build and release sandbox).
pub fn check_work_quota(work: &Path, max_mb: u64) -> anyhow::Result<()> {
    let max = max_mb.saturating_mul(1024 * 1024);
    let used = dir_bytes(work)?;
    if used > max {
        anyhow::bail!("build worktree {used} bytes exceeds RUNNER_BUILD_MAX_MB={max_mb}");
    }
    Ok(())
}

/// Persistent per-app build cache root (T5.1): `/data/runner/cache/<slug>`,
/// holding `bun/`, `jup/` and `home/` (see `base_env`). Per app, never shared
/// across tenants (a shared cache would let one tenant's build poison
/// another's packages). Deleted with the app (`purge_slug`) and moved on
/// rename.
pub fn build_cache_dir(cfg: &Config, slug: &str) -> PathBuf {
    work_root(cfg).join("cache").join(slug)
}

/// Prune the persistent build cache until it fits `max_mb`
/// (RUNNER_BUILD_CACHE_MB), dropping whole units, oldest first: a cache
/// with single files missing (a pnpm release in jup's store, a package in
/// pnpm's) breaks the next build, and a missing cache only costs a download.
/// The units are the entries below `bun/`, `jup/` and `home/`; `home/` holds
/// npm's, pnpm's and Yarn's caches side by side.
///
/// Every step is anchored at a no-follow descriptor: sizes come from
/// `fstatat` (a tenant link to a platform file counts nothing, instead of
/// forcing the eviction of real caches). Removal goes through
/// [`remove_tree_rm`] — no walker, so no depth or entry limit — and a
/// planted link unlinks as the entry itself, its target never touched. A
/// missing dir is a no-op; a symlink or file at the cache root is unlinked
/// and left for the next build's `ensure` to recreate.
///
/// A subdirectory that cannot be sized or listed (past the walk bounds, or
/// an unreadable level) forfeits its whole content: it is removed and
/// recreated runner-side, so one hostile shape cannot disable the cache
/// limit. When the unit pass still leaves the cache over the limit, every
/// subdirectory's content goes the same way. The prune never returns with
/// the cache over the limit without an error in the log.
pub async fn prune_build_cache(dir: &Path, max_mb: u64) -> anyhow::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (dir, max_mb);
        return Ok(());
    }
    #[cfg(unix)]
    {
        prune_build_cache_with_cap(dir, max_mb, MAX_WALK_ENTRIES).await
    }
}

/// [`prune_build_cache`] with an injectable walk entry cap: tests run the
/// prune against a tiny budget to prove a cache at the entry limit still
/// ends below the byte limit.
#[cfg(unix)]
pub(crate) async fn prune_build_cache_with_cap(
    dir: &Path,
    max_mb: u64,
    entry_cap: u64,
) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            std::fs::remove_file(dir).with_context(|| format!("unlink {}", dir.display()))?;
            return Ok(());
        }
        Ok(_) => {}
    }
    let max = max_mb.saturating_mul(1024 * 1024);
    // Size each subdirectory with its own entry budget, off the async
    // worker: one hostile shape must not eat the budget of the others, and
    // the walks must not stall deploys sharing the worker.
    let mut total = 0u64;
    let mut sized: Vec<(&str, u64)> = Vec::new();
    for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
        let path = dir.join(sub);
        let bytes = size_cache_subdir(path, entry_cap).await;
        match bytes {
            Ok(bytes) => {
                total = total.saturating_add(bytes);
                sized.push((sub, bytes));
            }
            Err(e) => {
                // Unsizable (past the walk bounds or unreadable): the whole
                // subdirectory's content goes, then it is recreated
                // runner-side — the limit stays enforced.
                tracing::warn!(dir = %dir.display(), sub, error = %format!("{e:#}"), "build cache subdir cannot be sized; removing its content");
                empty_cache_subdir(dir, sub).await?;
            }
        }
    }
    if total <= max {
        return Ok(());
    }
    // Over the limit: list each subdirectory's units (own budget each) and
    // remove them oldest first, every removal checked.
    let mut units: Vec<CacheUnit> = Vec::new();
    for (sub, bytes) in sized {
        let path = dir.join(sub);
        match list_cache_units(path.clone(), entry_cap).await {
            Ok(mut listed) => {
                units.extend(listed.drain(..).map(|mut u| {
                    u.sub = sub;
                    u
                }));
            }
            Err(e) => {
                tracing::warn!(dir = %dir.display(), sub, error = %format!("{e:#}"), "build cache subdir cannot be listed; removing its content");
                empty_cache_subdir(dir, sub).await?;
                total = total.saturating_sub(bytes);
            }
        }
    }
    units.sort_by(|a, b| (a.mtime, &a.name).cmp(&(b.mtime, &b.name)));
    let mut pruned = 0u64;
    let mut pruned_bytes = 0u64;
    for unit in &units {
        if total <= max {
            break;
        }
        let path = dir.join(unit.sub).join(&unit.name);
        match remove_tree_rm(path.clone()).await {
            Ok(()) => {
                total = total.saturating_sub(unit.bytes);
                pruned += 1;
                pruned_bytes += unit.bytes;
            }
            Err(e) => {
                // Checked, and the failure stands: the final pass below
                // removes the whole subdirectory's content instead.
                tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "build cache unit removal failed");
            }
        }
    }
    if total > max {
        // The unit pass did not fit the cache under the limit: remove every
        // remaining subdirectory's content, then prove the result.
        for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
            tracing::warn!(dir = %dir.display(), sub, "build cache still over the limit; removing the subdir content");
            empty_cache_subdir(dir, sub).await?;
        }
        total = 0;
        for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
            total = total.saturating_add(size_cache_subdir(dir.join(sub), entry_cap).await?);
        }
    }
    if total > max {
        tracing::error!(dir = %dir.display(), total, max_mb, "build cache still over the limit after a full prune");
        anyhow::bail!("build cache {total} bytes still exceeds RUNNER_BUILD_CACHE_MB={max_mb}");
    }
    tracing::info!(dir = %dir.display(), pruned, pruned_bytes, max_mb, "pruned build cache");
    Ok(())
}

/// Byte size of one cache subdirectory, walked off the async worker.
#[cfg(unix)]
async fn size_cache_subdir(path: PathBuf, entry_cap: u64) -> anyhow::Result<u64> {
    let display = path.clone();
    tokio::task::spawn_blocking(move || dir_bytes_with_cap(&path, entry_cap))
        .await
        .with_context(|| format!("size {}", display.display()))?
}

/// One prune unit: a top-level entry of a cache subdirectory with its size
/// and modification time (oldest removes first).
#[cfg(unix)]
struct CacheUnit {
    sub: &'static str,
    name: std::ffi::OsString,
    bytes: u64,
    mtime: i64,
}

/// List one cache subdirectory's units with their own entry budget, off the
/// async worker. Any walk limit or read error fails the whole listing: the
/// caller removes the subdirectory's content instead of pruning blind.
#[cfg(unix)]
async fn list_cache_units(path: PathBuf, entry_cap: u64) -> anyhow::Result<Vec<CacheUnit>> {
    let display = path.clone();
    tokio::task::spawn_blocking(move || {
        let fd = open_dir_nofollow(&path).with_context(|| format!("open {}", path.display()))?;
        use std::os::fd::AsFd;
        let mut stream =
            DirStream::reopen(fd.as_fd()).with_context(|| format!("list {}", path.display()))?;
        let mut budget = WalkBudget::with_cap(entry_cap);
        let mut units = Vec::new();
        loop {
            let Some(name) = stream
                .next_name()
                .with_context(|| format!("list {}", path.display()))?
            else {
                break;
            };
            if !budget.charge() {
                anyhow::bail!("{} exceeds the walk entry budget", path.display());
            }
            let st = match fstatat_nofollow(fd.as_fd(), &name) {
                Ok(st) => st,
                // Vanished mid-listing: nothing to size or remove.
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("inspect {}", path.display()));
                }
            };
            let (bytes, mtime) = if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                match openat_dir(fd.as_fd(), &name) {
                    Ok(child) => {
                        let mut unit_budget = WalkBudget::with_cap(entry_cap);
                        let bytes = tree_bytes_limited(child.as_fd(), &mut unit_budget)
                            .with_context(|| format!("size {}", path.display()))?;
                        (bytes, st.st_mtime)
                    }
                    // A link swapped in where the dir was: removes as an
                    // entry below, counts nothing.
                    Err(_) => (0, st.st_mtime),
                }
            } else if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
                (0, st.st_mtime)
            } else {
                (st.st_size.max(0) as u64, st.st_mtime)
            };
            units.push(CacheUnit {
                sub: "",
                name,
                bytes,
                mtime,
            });
        }
        if budget.limited {
            anyhow::bail!("{} exceeds the walk entry budget", path.display());
        }
        Ok(units)
    })
    .await
    .with_context(|| format!("list {}", display.display()))?
    .with_context(|| format!("list {}", display.display()))
}

/// Remove a whole cache subdirectory's content and recreate it runner-side
/// with the owner and mode a fresh `ensure` leaves: root-owned, `0755`. The
/// next handover sets the tenant group and mode; until then nothing
/// tenant-owned is reachable through it.
#[cfg(unix)]
async fn empty_cache_subdir(dir: &Path, sub: &str) -> anyhow::Result<()> {
    let path = dir.join(sub);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
        Ok(_) => {}
    }
    remove_tree_rm(path.clone()).await?;
    ensure_real_dir(&path, 0o755)?;
    Ok(())
}

/// How long a finished tenant step waits for its cgroup leaf to read empty
/// after `cgroup.kill`: long enough for the kernel to tear down a large
/// step, short enough to fail a stuck one before the next step starts.
#[cfg(unix)]
const STEP_KILL_WAIT: Duration = Duration::from_secs(10);

/// The cleanup a tenant step owns from spawn to return: on drop the thrash
/// watchdog is aborted, the step's process group is SIGKILLed, and its
/// cgroup leaf (when the step ran in one) is killed best-effort. The async
/// path below does the same work and waits for the leaf to read empty; this
/// guard covers the paths that never get there — a timeout that drops the
/// future, an operator stop, a deploy superseded mid-step — where `Drop` is
/// the only cleanup that still runs. Sync kills only: the wait for empty
/// cannot block in `Drop`, so the async path's confirmation stands.
#[cfg(unix)]
struct StepGuard {
    pid: Option<u32>,
    cgroup: Option<PathBuf>,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for StepGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.watchdog.take() {
            // A leaked watchdog would later `killpg` a recycled pid.
            handle.abort();
        }
        if let Some(pid) = self.pid {
            // SAFETY: signals only the process group this step created.
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
        if let Some(leaf) = self.cgroup.take() {
            if crate::fleet::cgroups::is_build_leaf(&leaf) {
                let _ = std::fs::write(leaf.join("cgroup.kill"), "1");
            }
        }
    }
}

/// Bytes kept per tenant-step stream: covers the largest log consumer
/// (`deploy::FAILURE_TAIL`, 24 KiB), so every downstream re-tail keeps
/// today's visible bytes while runner memory stays bounded no matter how
/// chatty the step is. Both pipes drain to EOF concurrently — a step that
/// floods one stream can never wedge the other — and the cut is
/// line-agnostic but char-boundary safe (like `lifecycle::tail_utf8`).
pub(crate) const STEP_STREAM_TAIL: usize = 24 * 1024;

/// What a finished tenant step leaves behind: the bounded tail of its
/// stdout (what the log keeps) plus whether either stream dropped head
/// bytes. The row's truncation flag — what `void build logs -f` reads as
/// `logsComplete` — comes from this, never from the tail's length: a short
/// tail of a chatty step is still a truncated log.
#[derive(Debug)]
pub(crate) struct StepOutput {
    pub stdout: String,
    pub truncated: bool,
}

/// A failed tenant step, carried as the error (not the message) so closers
/// can still mark the row's truncation flag without parsing text. `Display`
/// is today's message text — invocation, budget header, bounded stream
/// tails — so every existing reader (`to_string`, `{e:#}`, the
/// first-line strippers) sees byte-identical output.
#[derive(Debug)]
pub(crate) struct StepError {
    pub message: String,
    pub truncated: bool,
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for StepError {}

/// Whether `e` (through any context wrapper) is a failed tenant step that
/// dropped head bytes from either stream.
pub(crate) fn step_truncated(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<StepError>().is_some_and(|s| s.truncated))
}

/// One drained tenant-step stream: the bounded tail, whether head bytes were
/// dropped, and whether the V8 heap marker appeared anywhere in the full
/// stream (scanned incrementally, so a marker above the tail still names the
/// budget instead of a raw dump).
struct StreamTail {
    text: String,
    truncated: bool,
    heap_oom: bool,
}

/// The two pipe drains, owned together: dropping them (timeout, operator
/// stop, a cut future) aborts both, so no drain outlives the step's own
/// cleanup and a hung pipe never wedges the worker.
struct DrainGuard {
    stdout: tokio::task::JoinHandle<std::io::Result<StreamTail>>,
    stderr: tokio::task::JoinHandle<std::io::Result<StreamTail>>,
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
    }
}

/// Drain `pipe` to EOF keeping only the last `STEP_STREAM_TAIL` bytes.
/// Bytes accumulate raw — a multi-byte glyph may split across reads — and
/// decode once at the end after advancing the cut to a char boundary, so
/// the tail never opens with a replacement character; `from_utf8_lossy` past
/// that is belt-and-braces for garbage the step printed mid-stream.
async fn drain_to_tail<R>(mut pipe: R) -> std::io::Result<StreamTail>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    const SCAN_CARRY: usize = 32;
    let mut data: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut heap_oom = false;
    let mut carry: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let bytes = &chunk[..n];
        // Marker scan over the carry + chunk window: every marker fits in
        // it, so a marker split across reads still matches, exactly like a
        // scan of the whole stream.
        let mut window = std::mem::take(&mut carry);
        window.extend_from_slice(bytes);
        heap_oom |= V8_OOM_MARKERS
            .iter()
            .any(|m| window.len() >= m.len() && window.windows(m.len()).any(|w| w == *m));
        carry = window[window.len().saturating_sub(SCAN_CARRY)..].to_vec();
        data.extend_from_slice(bytes);
        if data.len() > STEP_STREAM_TAIL {
            truncated = true;
            let excess = data.len() - STEP_STREAM_TAIL;
            data.drain(..excess);
        }
    }
    // Drop a head-split glyph: advance to the first char boundary so the
    // tail never opens with a replacement character.
    let mut start = 0;
    while start < data.len() {
        match std::str::from_utf8(&data[start..]) {
            Ok(_) => break,
            Err(e) if e.valid_up_to() > 0 => break,
            Err(_) => start += 1,
        }
    }
    Ok(StreamTail {
        text: String::from_utf8_lossy(&data[start..]).into_owned(),
        truncated,
        heap_oom,
    })
}

/// Tenant build/release sandbox: `env_clear`, BASE_ENV + tenant vars, uid/gid
/// drop, new process group, rlimits (NPROC, FSIZE), and the step's own
/// cgroup leaf when one is configured. After the wait — success, timeout,
/// operator stop, or a dropped future — the step's processes are killed via
/// the leaf's `cgroup.kill` (which also reaches `setsid` survivors a
/// process-group SIGKILL cannot), and the leaf must read empty before the
/// next step runs; in cloud tenancy an unconfirmed leaf fails the step.
/// Network egress is closed by the nft policy in `host::netisolation`, which
/// also covers this uid.
pub async fn run_sandboxed(
    program: &str,
    args: &[&str],
    cwd: &Path,
    sb: &Sandbox<'_>,
    timeout: Duration,
) -> anyhow::Result<StepOutput> {
    crate::telemetry::stats::count_spawn(program);
    // Fail closed before spawning: a cloud step without a usable, verified
    // build leaf has nothing that can confirm its processes dead afterwards,
    // so it must not run at all — not even under killpg best effort. A
    // missing leaf (`build_leaf_for` returned `None`) and a misconfigured
    // one (anything the leaf check refuses) both count as unusable. Other
    // tenancies keep today's killpg best effort (their uid drop is still
    // enforced at admission; only cloud refuses outright), so a multi
    // install without cgroup delegation contains steps by uid and
    // no-new-privs but cannot prove a `setsid` survivor dead — run that
    // shape single-tenant or fix the delegation, never multi-tenant.
    #[cfg(unix)]
    {
        let contained = sb.cgroup.is_some_and(crate::fleet::cgroups::is_build_leaf);
        if sb.fail_closed && !contained {
            anyhow::bail!(
                "tenant step refused: no usable build cgroup leaf (fail-closed containment)"
            );
        }
    }
    use std::os::unix::process::CommandExt;
    // The step's tmp and cache are created beside tenant-writable ground (the
    // cwd belongs to the tenant uid in every flow that reaches here), so a
    // link planted between steps must become a real dir, never a chown
    // through it.
    let tmp = cwd.join(".tmp-sandbox");
    if ensure_real_dir(&tmp, 0o700).is_err() {
        anyhow::bail!("build tmp {} is unusable", tmp.display());
    }
    // Persistent per-app cache (T5.1) when the caller hands one over;
    // otherwise the old throwaway inside the worktree.
    let cache_owned;
    let cache: &Path = match sb.cache {
        Some(dir) => dir,
        None => {
            cache_owned = cwd.join(".build-cache");
            &cache_owned
        }
    };
    if sb.cache.is_some() {
        ensure_build_cache_dirs(cache)
            .with_context(|| format!("build cache {} is unusable", cache.display()))?;
    } else if ensure_real_dir(cache, 0o700).is_err() {
        anyhow::bail!("build cache {} is unusable", cache.display());
    }
    for sub in [CACHE_BUN, CACHE_JUP, CACHE_HOME] {
        if ensure_real_dir(&cache.join(sub), 0o755).is_err() {
            anyhow::bail!("build cache {} is unusable", cache.join(sub).display());
        }
    }
    // The tmp and the throwaway cache are the runner's inside the tenant's
    // checkout: give them to the sandbox user too, or TMPDIR and the build
    // cache are unwritable. The persistent cache keeps its runner-owned root
    // and subdirs (group `gid`, `0770`); only its contents move over.
    if let Some(uid) = sb.uid {
        let gid = sb.gid.unwrap_or(uid);
        if sb.cache.is_some() {
            if !handover_cache_contents(cache, uid, gid) {
                tracing::warn!(
                    "chown build cache to build uid failed; continuing (needs CAP_CHOWN)"
                );
            }
        } else if !handover_tree(cache, uid, gid, Some(0o700)) {
            tracing::warn!("chown build cache to build uid failed; continuing (needs CAP_CHOWN)");
        }
        if !handover_tree(&tmp, uid, gid, Some(0o700)) {
            tracing::warn!("chown build tmp to build uid failed; continuing (needs CAP_CHOWN)");
        }
    }
    let drops_uid = sb.uid.is_some();
    // Move the build into its capped leaf before the build uid is applied
    // (cgroup.procs is root-owned; after setuid the write is refused), so the
    // whole step — install, build, release — runs under the build budget.
    let build_procs = match sb.cgroup {
        Some(dir) => Some(
            std::ffi::CString::new(dir.join("cgroup.procs").as_os_str().as_bytes())
                .map_err(|_| anyhow::anyhow!("build cgroup path contains a NUL byte"))?,
        ),
        None => None,
    };
    let oom_kills_before = sb.cgroup.and_then(crate::fleet::cgroups::build_oom_kills);
    let credentials = sb.uid.map(|uid| (uid, sb.gid.unwrap_or(uid)));
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in base_env(&tmp.to_string_lossy(), cache) {
        cmd.env(k, v);
    }
    for (k, v) in sb.env {
        cmd.env(k, v);
    }
    // The runner's own V8 ceiling (tenant `NODE_OPTIONS` is dropped in
    // `db::env`, so this name is always the runner's to set): without it a
    // 397-package pnpm install aborts after `added 397, done` on a small
    // leaf, as SIGABRT (`exit None`) with a raw V8 dump. Set after the step
    // env so nothing the step carries can narrow it.
    if let Some(flag) = node_heap_flag() {
        cmd.env("NODE_OPTIONS", flag);
    }
    // The runner's own pnpm worker cap (tenant `PNPM_MAX_WORKERS` is dropped
    // in `db::env`, so this name is always the runner's to set): pnpm sizes
    // its tarball pool from the host's CPU count, and 31 workers OOM a small
    // leaf in fetch before the heap ceiling ever matters. npm, Yarn and bun
    // ignore the name. Set after the step env like the heap ceiling above.
    if let Some(workers) = pnpm_workers_flag() {
        cmd.env("PNPM_MAX_WORKERS", workers);
    }
    {
        let std_cmd = cmd.as_std_mut();
        std_cmd.process_group(0);
        // SAFETY: pre_exec runs between fork and exec; only async-signal-safe
        // libc calls. Cgroup move, credentials, then rlimits: cgroup.procs
        // needs root, and NPROC is only meaningful for the dedicated build
        // uid (on the runner's own uid it would cap the runner and fleets).
        unsafe {
            std_cmd.pre_exec(move || {
                if let Some(path) = &build_procs {
                    let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let moved = libc::write(fd, b"0".as_ptr().cast(), 1);
                    libc::close(fd);
                    if moved != 1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if let Some((uid, gid)) = credentials {
                    // Clear root's supplementary groups before gid/uid, or the
                    // build keeps group access it was never granted.
                    if libc::setgroups(0, std::ptr::null()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::setgid(gid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::setuid(uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if drops_uid {
                    let nproc = libc::rlimit {
                        rlim_cur: 512,
                        rlim_max: 512,
                    };
                    if libc::setrlimit(libc::RLIMIT_NPROC, &nproc) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                let fsize = libc::rlimit {
                    rlim_cur: 4 * 1024 * 1024 * 1024,
                    rlim_max: 4 * 1024 * 1024 * 1024,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &fsize) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // No new privileges for anything the step execs, ever: a
                // setuid/setgid bit that survived to exec time — one the
                // step set on its own files, or one the runner missed —
                // can never raise the step past the build uid. Set last, so
                // the privileged setup above (cgroup move, uid drop) still
                // runs with the rights it needs.
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().with_context(|| format!("spawn {program}"))?;
    let pid = child.id();
    // The step's cleanup, owned from spawn to return: the async path below
    // kills and confirms, and the guard repeats the kills when the future is
    // dropped before it gets there (a timeout or supersede that cuts the
    // future short). Only a verified build leaf is ever killed through the
    // guard — never a fleet or another app's leaf.
    #[cfg(unix)]
    let mut guard = StepGuard {
        pid,
        cgroup: sb
            .cgroup
            .filter(|leaf| crate::fleet::cgroups::is_build_leaf(leaf))
            .map(|leaf| leaf.to_path_buf()),
        watchdog: None,
    };
    // A build pinned at its cap never OOMs: it reclaims its own page cache
    // continuously, re-reading the files it just evicted, until the step
    // timeout. Sample the leaf while the step runs and kill it once the leaf
    // proves it is stuck (see `build_thrash_pinned`); the flag turns the exit
    // into the budget error below instead of a bare exit 137.
    let thrash = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Only a capped leaf can thrash; an uncapped install (0 = uncapped) has
    // no `memory.max` to pin against, so skip the sampler entirely.
    #[cfg(unix)]
    {
        guard.watchdog = sb
            .cgroup
            .filter(|_| crate::fleet::cgroups::build_memory_mb().is_some_and(|mb| mb > 0))
            .map(|leaf| {
                let leaf = leaf.to_path_buf();
                let thrash = thrash.clone();
                tokio::spawn(async move {
                    let mut pinned = 0u32;
                    loop {
                        tokio::time::sleep(THRASH_SAMPLE).await;
                        pinned = if crate::fleet::cgroups::build_thrash_pinned(&leaf) {
                            pinned + 1
                        } else {
                            0
                        };
                        if pinned >= THRASH_SAMPLES {
                            if let Some(pid) = pid {
                                kill_group(pid);
                            }
                            thrash.store(true, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                    }
                })
            });
    }
    #[cfg(not(unix))]
    let watchdog: Option<tokio::task::JoinHandle<()>> = None;
    // Both pipes drain to EOF concurrently from spawn: a step flooding one
    // stream never wedges the other, and runner memory never holds more
    // than the bounded tail per stream no matter how chatty the step is.
    let stdout_pipe = child.stdout.take().context("stdout pipe")?;
    let stderr_pipe = child.stderr.take().context("stderr pipe")?;
    let mut drains = DrainGuard {
        stdout: tokio::spawn(drain_to_tail(stdout_pipe)),
        stderr: tokio::spawn(drain_to_tail(stderr_pipe)),
    };
    let deadline = tokio::time::Instant::now() + timeout;
    // The step ends at the child's exit plus both pipes' EOF, under the one
    // deadline and the operator stop: a background child the leader left
    // behind (`build-css & build-js`) keeps its pipes open, so killing at
    // the leader's exit would murder it mid-write and still report success.
    // The stop is carried out of the select as a value, never as a `bail!`,
    // so the shared cleanup below still kills the leaf and confirms it
    // empty — and the dropped guards repeat the kills and the drain aborts
    // when the future never resumes.
    let collect = async {
        let status = child.wait().await.context("wait output")?;
        let out = (&mut drains.stdout)
            .await
            .context("stdout drain")?
            .context("stdout drain")?;
        let err = (&mut drains.stderr)
            .await
            .context("stderr drain")?
            .context("stderr drain")?;
        anyhow::Ok((status, out, err))
    };
    let (finished, cancelled) = match crate::deploy::cancel::current() {
        Some(token) => tokio::select! {
            r = tokio::time::timeout_at(deadline, collect) => match r {
                Ok(r) => (Some(r?), false),
                Err(_) => (None, false),
            },
            () = token.cancelled() => (None, true),
        },
        None => match tokio::time::timeout_at(deadline, collect).await {
            Ok(r) => (Some(r?), false),
            Err(_) => (None, false),
        },
    };
    #[cfg(not(unix))]
    if let Some(watchdog) = watchdog {
        watchdog.abort();
    }
    // Whatever happened, nothing the step started may outlive it: a build
    // that leaves a watcher, a server, or a `setsid` survivor behind would
    // otherwise keep running as the build uid into the take-back and the
    // next step. `cgroup.kill` reaches even the `setsid` survivors a
    // process-group SIGKILL cannot; the leaf reading empty proves nothing of
    // the step can act anymore (a wait that timed out may still leave the
    // leader as an unreaped zombie, which is dead either way). Once the leaf
    // reads empty there is nothing left to signal, so the group kill is
    // skipped and the guard disarmed — never signal a possibly recycled pid.
    // The group kill stays only for the unconfirmed path and where cgroups
    // are unavailable; ESRCH when the group is already empty is fine.
    #[cfg(unix)]
    let leaf_confirmed = match guard.cgroup.as_deref() {
        Some(leaf) => crate::fleet::cgroups::kill_and_wait_empty(leaf, STEP_KILL_WAIT).await,
        None => true,
    };
    #[cfg(unix)]
    match (leaf_confirmed, guard.cgroup.is_some(), pid) {
        // The leaf reads empty: nothing of the step can act anymore, so the
        // group kill is skipped and the guard disarmed — never signal a
        // possibly recycled pid.
        (true, true, _) => {
            guard.pid = None;
        }
        // No leaf (today's killpg best effort on installs without cgroups)
        // or an unconfirmed leaf: the group kill is the cleanup. ESRCH when
        // the group is already empty is fine. `pid` is always `Some` after
        // a successful spawn; the wildcard only satisfies exhaustiveness.
        (_, _, Some(pid)) => {
            // SAFETY: signals only the process group this call created.
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
        _ => {}
    }
    #[cfg(unix)]
    if !leaf_confirmed {
        if sb.fail_closed {
            anyhow::bail!(
                "the build step's processes could not be confirmed dead in its cgroup leaf; refusing to continue"
            );
        }
        tracing::warn!(
            "build step leaf still populated after cgroup.kill; continuing (no cloud fail-closed)"
        );
    }
    // An operator stop ends here, after the shared cleanup above killed
    // everything the step started; the drains abort on the guard's drop.
    if cancelled {
        bail!("cancelled by the operator");
    }
    let timed_out = || anyhow::anyhow!("{program} {args:?} timed out after {timeout:?}");
    // The thrash and OOM kills win over a plain timeout, as before: a step
    // the watchdog or the kernel already reaped for its budget reports the
    // budget and the way out, never a bare deadline. A step that merely ran
    // out of time keeps the timeout text.
    let succeeded = matches!(&finished, Some((status, _, _)) if status.success());
    if thrash.load(std::sync::atomic::Ordering::SeqCst) && !succeeded {
        let swap = crate::fleet::cgroups::build_swap_mb().unwrap_or(0);
        let swap_note = if swap > 0 {
            format!(" and {swap} MiB swap (RUNNER_BUILD_SWAP_MB)")
        } else {
            String::new()
        };
        bail!(
            "the build is not making progress inside its {} MiB memory budget (RUNNER_BUILD_MEMORY_MB{swap_note}): it stays pinned and stalls on reclaim, so it would only end at the step timeout. Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving",
            crate::fleet::cgroups::build_memory_mb().unwrap_or(0)
        );
    }
    // A rise in the leaf's OOM counter is this step outgrowing its budget:
    // say so, instead of a bare signal or timeout and a log the operator has
    // to correlate with `dmesg`. The rest of the install kept running.
    if let Some(before) = oom_kills_before {
        if sb
            .cgroup
            .and_then(crate::fleet::cgroups::build_oom_kills)
            .is_some_and(|after| after > before)
        {
            let swap = crate::fleet::cgroups::build_swap_mb().unwrap_or(0);
            let swap_note = if swap > 0 {
                format!(" plus {swap} MiB swap")
            } else {
                String::new()
            };
            // Without host swap the leaf cannot overflow past RAM at all: an
            // install that links hundreds of megabytes transiently (an
            // Ember-size tree needs ~0.5 GiB of swap on a 613 MiB leaf at 2
            // CPUs, measured) dies here even with the heap ceiling doing its
            // job. Name the missing swap, not just the RAM budget.
            let way_out = if swap > 0 {
                "Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI"
            } else {
                "The leaf has no swap to overflow into — RUNNER_BUILD_SWAP_MB only splits existing host swap. Add host swap, raise the budget, or deploy a prebuilt dist from CI"
            };
            bail!(
                "the build exceeded its memory budget ({} MiB, RUNNER_BUILD_MEMORY_MB{swap_note}) and the kernel killed it inside its own cgroup. {way_out}; the runner and the apps kept serving",
                crate::fleet::cgroups::build_memory_mb().unwrap_or(0)
            );
        }
    }
    match finished {
        Some((status, out_tail, err_tail)) => {
            let truncated = out_tail.truncated || err_tail.truncated;
            if !status.success() {
                // stdout first: a build's progress goes there and its error
                // to stderr, and the deploy log keeps the tail.
                let mut message = format!(
                    "{program} {args:?} exit {:?}\n{}{}",
                    status.code(),
                    out_tail.text,
                    err_tail.text
                );
                // A V8 heap abort (SIGABRT, `exit None`) is the step
                // outgrowing its JavaScript heap, not the leaf: name the
                // ceiling and the two budgets instead of the raw dump
                // alone. The invocation line stays first, like the generic
                // message below: the convert step strips it (its argv
                // carries the whole converter script), and the header must
                // survive that. The marker was scanned incrementally, so a
                // marker above the bounded tail still matches.
                if out_tail.heap_oom || err_tail.heap_oom {
                    let memory = crate::fleet::cgroups::build_memory_mb().unwrap_or(0);
                    let swap = crate::fleet::cgroups::build_swap_mb().unwrap_or(0);
                    let heap = match build_node_heap_max_mb(memory, swap) {
                        Some(heap) => format!("{heap} MiB"),
                        None => "unset".to_string(),
                    };
                    message = format!(
                        "{program} {args:?} exit {:?}\nthe build step ran out of JavaScript heap (Node aborted with `FATAL ERROR: Reached heap limit`; the V8 ceiling is {heap} from a {memory} MiB RAM budget, RUNNER_BUILD_MEMORY_MB, plus {swap} MiB swap, RUNNER_BUILD_SWAP_MB). Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving\n{}{}",
                        status.code(),
                        out_tail.text,
                        err_tail.text
                    );
                }
                return Err(StepError { message, truncated }.into());
            }
            Ok(StepOutput {
                stdout: out_tail.text,
                truncated,
            })
        }
        // Neither the exit nor both pipes' EOF arrived in time (or the
        // collect itself failed): the thrash and OOM checks above already
        // had their say, so this is a plain deadline.
        None => Err(timed_out()),
    }
}

/// SIGKILL a process group this module created (group id = leader pid).
/// ESRCH when the group is already empty is fine — the call sites run it
/// unconditionally after the wait, exactly like `run_sandboxed`.
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) {
    // SAFETY: signals only the process group this call created.
    unsafe {
        libc::killpg(pid as i32, libc::SIGKILL);
    }
}

/// Runner-owned command (git, cello): explicit env, piped output, and
/// — like [`run_sandboxed`] — its own process group, so a timed-out step's
/// grandchildren die with it instead of keeping its port or lock.
pub async fn run_cmd(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<String> {
    let output = run_cmd_output(program, args, cwd, env, timeout).await?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        bail!(
            "{program} {:?} exit {:?}\n{err}{out}",
            args,
            output.status.code()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run a command with stdin bytes; returns raw stdout (no UTF-8 requirement).
/// Grouped like [`run_cmd`]: a timed-out step's grandchildren die with it.
pub async fn run_cmd_stdin(
    program: &str,
    args: &[&str],
    stdin: &[u8],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    let output = run_cmd_output_stdin(program, args, Some(stdin), cwd, env, timeout).await?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{program} {:?} exit {:?}\n{err}",
            args,
            output.status.code()
        );
    }
    Ok(output.stdout)
}

/// Largest single stdout a waited child may produce (64 MiB): `wait_with_output`
/// reads unbounded, so a runaway child could exhaust the runner before its
/// timeout fires. Past the cap the group is killed and the step fails.
/// stderr is capped at 1 MiB (error text only) and silently truncated.
pub const EXEC_STDOUT_CAP: u64 = 64 * 1024 * 1024;
const EXEC_STDERR_CAP: u64 = 1024 * 1024;

/// Bounded equivalent of `wait_with_output`: the child is spawned with piped
/// stdout/stderr elsewhere; here the streams are read with hard caps, then
/// the group is killed and reaped. Timeout and operator-cancel semantics
/// match the old behavior (`command timeout`, operator wins the race).
async fn finish_bounded(
    mut child: tokio::process::Child,
    pid: Option<u32>,
    timeout: Duration,
    writer: Option<tokio::task::JoinHandle<()>>,
) -> anyhow::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;
    // One deadline for the whole wait: the old `wait_with_output` ran
    // entirely under the timeout, so the post-exit pipe reads share it
    // instead of hanging on a grandchild that kept a pipe. The readers
    // drain concurrently (a large answer must flow while the child still
    // runs) and expire themselves at the same deadline, so no abort or
    // detached task is ever needed.
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stdout = child.stdout.take().context("stdout pipe")?;
    let mut stderr = child.stderr.take().context("stderr pipe")?;
    let stdout_task = tokio::spawn(async move {
        let mut out = Vec::new();
        match tokio::time::timeout_at(
            deadline,
            (&mut stdout)
                .take(EXEC_STDOUT_CAP + 1)
                .read_to_end(&mut out),
        )
        .await
        {
            Ok(Ok(_)) => Ok(out),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "command timeout",
            )),
        }
    });
    let stderr_task = tokio::spawn(async move {
        let mut err = Vec::new();
        match tokio::time::timeout_at(
            deadline,
            (&mut stderr)
                .take(EXEC_STDERR_CAP + 1)
                .read_to_end(&mut err),
        )
        .await
        {
            Ok(Ok(_)) => Ok(err),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "command timeout",
            )),
        }
    });
    let (result, stopped) = match crate::deploy::cancel::current() {
        Some(token) => tokio::select! {
            r = tokio::time::timeout_at(deadline, child.wait()) => (r, false),
            () = token.cancelled() => (
                Ok(Err(std::io::Error::from(std::io::ErrorKind::Interrupted))),
                true,
            ),
        },
        None => (tokio::time::timeout_at(deadline, child.wait()).await, false),
    };
    #[cfg(unix)]
    if let Some(pid) = pid {
        kill_group(pid);
    }
    let _ = child.wait().await;
    if stopped {
        if let Some(writer) = writer {
            writer.abort();
        }
        bail!("cancelled by the operator");
    }
    let status = result.context("command timeout")?.context("wait output")?;
    if let Some(writer) = writer {
        let _ = writer.await;
    }
    let stdout = stdout_task
        .await
        .context("stdout read")?
        .context("stdout read")?;
    let mut stderr = stderr_task
        .await
        .context("stderr read")?
        .context("stderr read")?;
    stderr.truncate(EXEC_STDERR_CAP as usize);
    if stdout.len() as u64 > EXEC_STDOUT_CAP {
        // Over the cap with the group already killed above: kill again —
        // a grandchild spawned between the kill and the read still dies.
        #[cfg(unix)]
        if let Some(pid) = pid {
            kill_group(pid);
        }
        bail!("command output exceeded 64 MiB");
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// One finished child process: its exit status plus both captured streams.
/// Unlike [`run_cmd`], a nonzero exit is data rather than an error: some
/// commands print their verdict on stdout however they exited (`cello r2
/// get|head --json` prints the `not_found` object for an absent key), so
/// the caller — not the spawn — decides what the status means.
#[derive(Debug)]
pub struct CmdOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run a command and return its output however it exited: the spawn,
/// timeout and process-group kill are exactly [`run_cmd`]'s (a timeout is
/// still an error), but the exit status comes back for the caller to
/// interpret instead of failing here.
pub async fn run_cmd_output(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<CmdOutput> {
    run_cmd_output_stdin(program, args, None, cwd, env, timeout).await
}

/// [`run_cmd_output`] with the child's stdin fed, then closed: for commands
/// that answer bytes — `cello r2 get` never reads stdin, so the closed pipe
/// is never observed (the same reason [`run_cmd_stdin`] exists). `None`
/// leaves stdin inherited, as [`run_cmd`] does.
pub async fn run_cmd_output_stdin(
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<CmdOutput> {
    use tokio::io::AsyncWriteExt;
    crate::telemetry::stats::count_spawn(program);
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if stdin.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    }
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = cmd.spawn().with_context(|| format!("spawn {program}"))?;
    let pid = child.id();
    // Feed stdin from its own task: a command that answers with more than a
    // pipe buffer holds (batch `git cat-file`) blocks on stdout, and if we
    // were still blocked writing stdin the two would deadlock.
    let writer = match stdin {
        Some(input) => {
            let mut pipe = child.stdin.take().context("stdin pipe")?;
            let input = input.to_vec();
            Some(tokio::spawn(async move {
                let _ = pipe.write_all(&input).await;
                let _ = pipe.shutdown().await;
            }))
        }
        None => None,
    };
    // Bounded wait: same cancel/timeout/kill-group semantics as before, but
    // stdout past 64 MiB fails the step instead of exhausting the runner.
    let output = finish_bounded(child, pid, timeout, writer).await?;
    Ok(CmdOutput {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

pub fn work_root(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.work_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runaway stdout past 64 MiB fails the step instead of exhausting
    /// the runner: `head` streams 70 MiB off `/dev/zero` in milliseconds.
    #[tokio::test]
    async fn stdout_past_the_cap_fails_the_step() {
        let err = run_cmd_output(
            "head",
            &["-c", "73400320", "/dev/zero"],
            None,
            &[],
            Duration::from_secs(30),
        )
        .await
        .expect_err("70 MiB of stdout must exceed the cap");
        assert!(err.to_string().contains("exceeded 64 MiB"), "{err:?}");
    }

    /// The operator's stop reaches a running step: the wait returns with the
    /// cancel line instead of holding for the step timeout, and the child is
    /// killed, not orphaned. The trip runs on the second poll — after
    /// `run_cmd_output` spawned the child (the current-thread runtime polls
    /// the join's branches in order) — so the stop lands mid-step.
    #[tokio::test]
    async fn a_cancelled_run_ends_at_once_with_the_operator_line() {
        let cancels = crate::deploy::cancel::Cancels::default();
        let token = cancels.register("deploy-test");
        let started = std::time::Instant::now();
        let run = crate::deploy::cancel::with(
            token,
            run_cmd_output("sleep", &["30"], None, &[], Duration::from_secs(60)),
        );
        let stop = async {
            tokio::task::yield_now().await;
            assert_eq!(
                cancels.cancel("deploy-test"),
                crate::deploy::cancel::CancelOutcome::Signalled
            );
        };
        let (result, ()) = tokio::join!(run, stop);
        let Err(err) = result else {
            panic!("a stopped run is an error");
        };
        assert!(
            err.to_string().contains("cancelled by the operator"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the stop waited {:?}",
            started.elapsed()
        );
        // The token is gone with the run (the deploy's release guard, the
        // same one the pipeline holds): a second stop answers from the row.
        cancels.release("deploy-test");
        assert_eq!(
            cancels.cancel("deploy-test"),
            crate::deploy::cancel::CancelOutcome::Missing
        );
    }

    /// A token only exists between register and release; ids are opaque, so
    /// one deploy's stop can never touch another's.
    #[test]
    fn the_registry_trips_only_the_registered_deploy() {
        let cancels = crate::deploy::cancel::Cancels::default();
        let token = cancels.register("a");
        assert!(!token.is_cancelled());
        assert_eq!(
            cancels.cancel("b"),
            crate::deploy::cancel::CancelOutcome::Missing
        );
        assert_eq!(
            cancels.cancel("a"),
            crate::deploy::cancel::CancelOutcome::Signalled
        );
        assert!(token.is_cancelled());
        cancels.release("a");
        assert_eq!(
            cancels.cancel("a"),
            crate::deploy::cancel::CancelOutcome::Missing
        );

        // Past the point of no return the stop is refused, not half-applied.
        let committed = cancels.register("c");
        committed.commit();
        assert_eq!(
            cancels.cancel("c"),
            crate::deploy::cancel::CancelOutcome::Committed
        );
        assert!(!committed.is_cancelled());
    }

    #[test]
    fn seed_copies_the_bundled_entry_once() {
        let root = std::env::temp_dir().join(format!("noite-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seed = root.join("seed");
        let cache = root.join("cache");
        let entry = seed.join("v1").join("pnpm").join("9.9.9");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join(".jup"), "{}").unwrap();
        std::fs::write(entry.join("pnpm"), vec![0u8; 1024]).unwrap();

        // Missing seed: false, and no half-written entry left behind.
        assert!(!seed_bundled_manager(
            &root.join("absent"),
            &cache,
            "pnpm",
            "9.9.9"
        ));
        assert!(!cache.join("jup/v1/pnpm/9.9.9").exists());

        // Present seed: copies the entry with its marker.
        assert!(seed_bundled_manager(&seed, &cache, "pnpm", "9.9.9"));
        assert!(cache.join("jup/v1/pnpm/9.9.9/.jup").is_file());
        assert_eq!(
            std::fs::read(cache.join("jup/v1/pnpm/9.9.9/pnpm"))
                .unwrap()
                .len(),
            1024
        );

        // Second deploy: already seeded, no copy (a stray file survives).
        std::fs::write(cache.join("jup/v1/pnpm/9.9.9/stray"), "x").unwrap();
        assert!(seed_bundled_manager(&seed, &cache, "pnpm", "9.9.9"));
        assert!(cache.join("jup/v1/pnpm/9.9.9/stray").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Over the byte limit the prune removes whole units oldest first: with
    /// two 2 MiB units and a 3 MiB cap, the older unit goes and the newer
    /// survives — and the survivor is intact, never half-deleted.
    #[tokio::test]
    #[cfg(unix)]
    async fn prune_drops_oldest_units_first() {
        use std::os::unix::ffi::OsStrExt;
        let dir = crate::testutil::TempDir::new("noite-prune");
        let mb = 1024 * 1024;
        let old = dir.path().join("bun").join("old-pkg");
        let new = dir.path().join("bun").join("new-pkg");
        for path in [&old, &new] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("index.js"), vec![0u8; 2 * mb]).unwrap();
        }
        // Pin the ages: `old-pkg` is a day older than `new-pkg`, whatever
        // the clock says.
        let stamp = |path: &std::path::Path, secs: i64| {
            let times = [
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: 0,
                },
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: 0,
                },
            ];
            let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `raw` is a valid NUL-terminated path; the stamp only
            // touches the test's own scratch tree.
            assert_eq!(
                unsafe { libc::utimensat(libc::AT_FDCWD, raw.as_ptr(), times.as_ptr(), 0) },
                0
            );
        };
        stamp(&old, 1_700_000_000);
        stamp(&new, 1_700_086_400);
        std::fs::create_dir_all(dir.path().join("jup")).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();

        // 4 MiB against a 3 MiB cap: the older unit goes, the newer stays.
        prune_build_cache(dir.path(), 3)
            .await
            .expect("the prune fits the cache under the cap");
        assert!(
            !old.exists(),
            "the older unit is removed first, not the newer one"
        );
        assert!(new.join("index.js").is_file(), "the survivor stays whole");
    }

    /// A hostile shape past the walk bounds forfeits its cache instead of
    /// disabling the limit: a 300-deep chain inside `bun/` (past the
    /// depth cap) plus an oversized tree ends the prune below the cap —
    /// the whole subdirectory goes through `rm`, with no depth limit and
    /// no per-level descriptor.
    #[tokio::test]
    #[cfg(unix)]
    async fn prune_deletes_what_it_cannot_size() {
        let dir = crate::testutil::TempDir::new("noite-prune-deep");
        let mb = 1024 * 1024;
        // A deep chain past the depth cap: 300 levels of single dirs with a
        // 2 MiB file at the bottom, so plain bytes alone already exceed a
        // 1 MiB cap even before the width below.
        let mut deep = dir.path().join("bun");
        for _ in 0..300 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("big"), vec![0u8; 2 * mb]).unwrap();
        std::fs::create_dir_all(dir.path().join("jup")).unwrap();
        std::fs::write(dir.path().join("jup").join("small"), vec![0u8; 512]).unwrap();
        // Below the cap the deep chain would read 2 MiB + change; the cap is
        // 1 MiB, and the chain cannot even be sized — its contents go, and
        // the prune ends below the limit instead of giving up on it.
        prune_build_cache(dir.path(), 1)
            .await
            .expect("the unsizable prune fits the cache under the cap");
        let left = dir_bytes(dir.path()).expect("the drained cache sizes");
        assert!(
            left < mb as u64,
            "the prune ends below the cap, left {left} bytes"
        );
        assert!(
            !dir.path().join("bun").join("d").exists(),
            "the unsizable chain is deleted, not kept"
        );
        assert!(dir.path().join("jup").join("small").exists());
        // No deep chain is left for the TempDir drop: the prune's whole
        // point is that the unsizable chain is gone, and the remainder is
        // two levels deep.
    }

    /// Repeated listings of the same descriptor see every entry: `readdir`
    /// walks the shared open-file offset, so the listing rewinds first —
    /// without that, a second walk (prune's units after its sizing, a
    /// take-back after a handover) would silently see nothing.
    #[test]
    fn repeated_listings_see_every_entry() {
        use std::os::fd::AsFd;
        let d = crate::testutil::TempDir::new("noite-rewind");
        std::fs::create_dir_all(d.path().join("v1").join("pnpm")).unwrap();
        std::fs::write(d.path().join("v1").join("pnpm").join("f"), vec![0u8; 16]).unwrap();
        let fd = open_dir_nofollow(d.path()).unwrap();
        assert_eq!(dir_names(fd.as_fd()).len(), 1);
        assert_eq!(dir_names(fd.as_fd()).len(), 1);
        assert_eq!(dir_names(fd.as_fd()).len(), 1);
        let mut budget = WalkBudget::default();
        assert_eq!(tree_bytes_limited(fd.as_fd(), &mut budget).unwrap(), 16);
        remove_tree_rm_blocking(&d.path().join("v1")).expect("the listed tree removes");
        assert!(!d.path().join("v1").exists());
    }

    /// A timed-out step must not leave grandchildren: `sh` backgrounds a
    /// `sleep` (the step's grandchild, in its process group) and waits, the
    /// timeout fires, and the group kill must reap the whole tree — the old
    /// `kill_on_drop`-only code left the sleep holding the step's port.
    #[tokio::test]
    async fn run_cmd_timeout_kills_grandchildren() {
        // Unique per test-process run: a fixed marker lets a sleeper
        // orphaned by an aborted earlier run (a killed test binary never
        // reaches the group kill) satisfy this run's /proc scan, failing it
        // until someone kills the stale sleeper by hand. The guard kills
        // this run's marker on every exit path — pass, fail or panic — so
        // this test never orphans one itself.
        let marker = format!("31337{}", std::process::id());
        let _cleanup = crate::testutil::KillMarkerOnDrop::new(&marker);
        let script = format!("sleep {marker} & wait");
        let err = run_cmd(
            "sh",
            &["-c", script.as_str()],
            None,
            &[],
            Duration::from_secs(2),
        )
        .await
        .expect_err("sleep must hit the timeout");
        assert!(err.to_string().contains("command timeout"), "{err:#}");
        assert!(
            crate::testutil::wait_for_cmdline_gone(&marker, Duration::from_secs(5)).await,
            "timed-out step left a grandchild behind (sleep {marker} still live 5s after the group kill)"
        );
    }

    /// The clone's size walk never fails: an entry that vanishes between the
    /// listing and the stat (git renames lock/tmp files aside mid-clone)
    /// counts as nothing instead of failing the walk with ENOENT — the poll
    /// in `run_grouped` must not turn clone churn into a failed clone.
    #[test]
    fn dir_bytes_skips_what_is_not_there() {
        let dir = crate::testutil::TempDir::new("noite-dir-bytes");
        std::fs::write(dir.path().join("a"), "12345").expect("seed file");
        assert_eq!(dir_bytes(dir.path()).unwrap(), 5);
        assert_eq!(dir_bytes(&dir.path().join("missing")).unwrap(), 0);
    }

    /// The build leaf's V8 ceiling is three quarters of its whole budget: a
    /// swapless 613 MiB leaf (a 1.6 GiB box) gives pnpm 459 MB, past the ~320
    /// MB an Ember install needs where V8's default half-of-cgroup (~306 MB)
    /// aborts it — and with 1023 MiB of swap the same leaf gives 1227 MB, past
    /// the ~630 MB Ember's `tsc` needs. Uncapped builds (`0`) keep the old
    /// behavior: no `NODE_OPTIONS`.
    #[test]
    fn the_heap_ceiling_is_three_quarters_of_the_leaf_budget() {
        assert_eq!(build_node_heap_max_mb(0, 0), None);
        assert_eq!(build_node_heap_max_mb(0, 1024), None);
        assert_eq!(build_node_heap_max_mb(613, 0), Some(459));
        assert_eq!(build_node_heap_max_mb(512, 0), Some(384));
        assert_eq!(build_node_heap_max_mb(1024, 0), Some(768));
        assert_eq!(build_node_heap_max_mb(4096, 0), Some(3072));
        assert_eq!(build_node_heap_max_mb(613, 1023), Some(1227));
        assert_eq!(build_node_heap_max_mb(613, 600), Some(909));
    }

    /// The V8 signature matches the real abort (Ember's deploy log, beta.4:
    /// `jup ["install"] exit None` over a `FATAL ERROR: Reached heap limit`
    /// dump) and not an ordinary step failure, so only a heap abort earns
    /// the budget error. Proved at the drain seam, where the scan really
    /// runs — including a marker split across reads.
    #[tokio::test]
    async fn the_heap_signature_matches_only_a_v8_abort() {
        async fn drain(bytes: &[u8]) -> StreamTail {
            drain_to_tail(bytes).await.expect("drain")
        }
        let err = "<--- Last few GCs --->\n\
             [22:0x26912000] 1288 ms: Mark-Compact 307.1 (436.4) -> 302.7 (433.1) MB, \
             pooled: 3 MB, 15.83 / 0.00 ms allocation failure\n\
             FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n";
        assert!(drain(err.as_bytes()).await.heap_oom);
        assert!(
            !drain(b"ERR_PNPM_NO_MATCHING_VERSION No matching version found for foo@^99\n")
                .await
                .heap_oom
        );
        assert!(!drain(b"").await.heap_oom);
        // A marker split across 1-byte reads still matches, exactly like a
        // whole-stream scan.
        struct OneByte<'a> {
            rest: &'a [u8],
        }
        impl tokio::io::AsyncRead for OneByte<'_> {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.rest.is_empty() {
                    return std::task::Poll::Ready(Ok(()));
                }
                let n = 1.min(buf.remaining());
                buf.put_slice(&self.rest[..n]);
                self.rest = &self.rest[n..];
                std::task::Poll::Ready(Ok(()))
            }
        }
        let split = drain_to_tail(OneByte {
            rest: b"xxJavaScript heap out of memory",
        })
        .await
        .expect("drain");
        assert!(split.heap_oom, "split marker matches");
        assert_eq!(split.text, "xxJavaScript heap out of memory");
    }

    /// The runner's own V8 ceiling reaches the step: with a 613 MiB build
    /// budget the step sees `NODE_OPTIONS=--max-old-space-size=459`, and a
    /// value under the name can never narrow the runner's — tenant
    /// `NODE_OPTIONS` is dropped in `db::env`, so the runner owns it.
    #[tokio::test]
    async fn run_sandboxed_sets_the_runner_heap_ceiling() {
        crate::fleet::cgroups::set_build_budgets_for_tests(613, 0);
        let dir = crate::testutil::TempDir::new("noite-node-heap");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[("NODE_OPTIONS", "--max-old-space-size=128")],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let out = run_sandboxed(
            "sh",
            &["-c", "echo $NODE_OPTIONS"],
            dir.path(),
            &sb,
            Duration::from_secs(30),
        )
        .await
        .expect("echo the step env");
        assert!(
            out.stdout.trim_end().ends_with("--max-old-space-size=459"),
            "the runner's ceiling wins, got {out:?}"
        );
    }

    /// The pnpm worker cap follows RAM and the leaf's CPU share: 613 MiB
    /// with 31 cores still gets 1 worker (half a GiB each), a 4096 MiB leaf
    /// with room gets 8, and uncapped builds (`0`) keep the old behavior.
    #[test]
    fn the_worker_cap_follows_ram_and_cpu_share() {
        assert_eq!(build_pnpm_workers_max(0, 31), None);
        assert_eq!(build_pnpm_workers_max(613, 31), Some(1));
        assert_eq!(build_pnpm_workers_max(613, 1), Some(1));
        assert_eq!(build_pnpm_workers_max(1024, 3), Some(2));
        assert_eq!(build_pnpm_workers_max(4096, 31), Some(8));
        assert_eq!(build_pnpm_workers_max(4096, 1), Some(1));
    }

    /// The runner's own worker cap reaches the step: with a 613 MiB build
    /// budget the step sees `PNPM_MAX_WORKERS=1` on any host, and a step
    /// value under the name can never widen the runner's — tenant
    /// `PNPM_MAX_WORKERS` is dropped in `db::env`, so the runner owns it.
    #[tokio::test]
    async fn run_sandboxed_sets_the_runner_worker_cap() {
        crate::fleet::cgroups::set_build_budgets_for_tests(613, 0);
        let dir = crate::testutil::TempDir::new("noite-pnpm-workers");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[("PNPM_MAX_WORKERS", "31")],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let out = run_sandboxed(
            "sh",
            &["-c", "echo $PNPM_MAX_WORKERS"],
            dir.path(),
            &sb,
            Duration::from_secs(30),
        )
        .await
        .expect("echo the step env");
        assert_eq!(
            out.stdout.trim_end(),
            "1",
            "the runner's cap wins, got {out:?}"
        );
    }

    /// A heap abort keeps the invocation line first: the convert step strips
    /// it (its argv carries the whole converter script), so the header must
    /// sit on line two to survive — first-line strippers then keep it too.
    #[tokio::test]
    async fn run_sandboxed_heap_abort_keeps_invocation_first() {
        crate::fleet::cgroups::set_build_budgets_for_tests(613, 0);
        let dir = crate::testutil::TempDir::new("noite-heap-shape");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let err = run_sandboxed(
            "sh",
            &[
                "-c",
                "echo 'FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory' >&2; exit 1",
            ],
            dir.path(),
            &sb,
            Duration::from_secs(30),
        )
        .await
        .expect_err("a failing step is an error");
        let message = err.to_string();
        let mut lines = message.lines();
        let first = lines.next().unwrap_or("");
        assert!(
            first.starts_with("sh "),
            "invocation first, got {message:?}"
        );
        assert!(
            message.contains("the build step ran out of JavaScript heap"),
            "header survives, got {message:?}"
        );
    }

    /// A step flooding both pipes (250 MiB each) keeps runner memory
    /// bounded: only the tail per stream is kept, the step still succeeds,
    /// and the tail ends at the step's own last line.
    #[tokio::test]
    async fn run_sandboxed_bounds_a_flooded_step_to_its_tail() {
        let dir = crate::testutil::TempDir::new("noite-flood");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let out = run_sandboxed(
            "sh",
            &[
                "-c",
                "yes FLOOD-OUT-LINE-0123456789 | head -c 250000000; \
                 yes FLOOD-ERR-LINE-0123456789 | head -c 250000000 >&2; \
                 echo FINAL-MARKER-7f3a",
            ],
            dir.path(),
            &sb,
            Duration::from_secs(180),
        )
        .await
        .expect("a chatty step still succeeds");
        assert!(out.truncated, "half a gigabyte of output truncates");
        assert!(
            out.stdout.len() <= STEP_STREAM_TAIL,
            "the kept tail stays capped, got {}",
            out.stdout.len()
        );
        assert!(
            out.stdout.ends_with("FINAL-MARKER-7f3a\n"),
            "the tail ends at the last line, got {:?}",
            out.stdout[out.stdout.len().saturating_sub(64)..].to_string()
        );
        assert!(
            out.stdout.contains("FLOOD-OUT-LINE"),
            "the tail is still real output"
        );
    }

    /// A failing flooded step stays bounded too: the error carries the tail
    /// (never the half gigabyte), still names the exit code and the last
    /// line, and still marks the truncation.
    #[tokio::test]
    async fn run_sandboxed_bounds_a_flooded_failure() {
        let dir = crate::testutil::TempDir::new("noite-flood-fail");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let err = run_sandboxed(
            "sh",
            &[
                "-c",
                "yes FAIL-LINE-0123456789 | head -c 30000000; echo LAST-WORD-9e1c; exit 3",
            ],
            dir.path(),
            &sb,
            Duration::from_secs(120),
        )
        .await
        .expect_err("exit 3 is an error");
        let message = err.to_string();
        assert!(
            message.contains("exit Some(3)"),
            "the exit code survives, got {message:?}"
        );
        assert!(
            message.contains("LAST-WORD-9e1c"),
            "the last line survives, got {}",
            &message[message.len().saturating_sub(64)..]
        );
        assert!(
            message.len() <= 2 * STEP_STREAM_TAIL + 1024,
            "the error stays bounded, got {}",
            message.len()
        );
        assert!(step_truncated(&err), "the failure marks its truncation");
    }

    /// A background child the leader left behind keeps the step alive: the
    /// wait covers the child's exit plus both pipes' EOF, so a
    /// `"build": "build-css & build-js"` shape is never killed mid-write
    /// and reported success. The file proves the child lived past its
    /// sleep; the line proves the drain waited for its pipe.
    #[tokio::test]
    async fn run_sandboxed_waits_for_a_background_childs_output() {
        let dir = crate::testutil::TempDir::new("noite-bg-child");
        let file = dir.path().join("bg-wrote");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let out = run_sandboxed(
            "sh",
            &[
                "-c",
                &format!(
                    "(sleep 1; echo BG-WROTE > {}; echo BG-LINE) &",
                    file.display()
                ),
            ],
            dir.path(),
            &sb,
            Duration::from_secs(60),
        )
        .await
        .expect("the step succeeds once its background child finishes");
        assert_eq!(
            std::fs::read_to_string(&file)
                .expect("the background child wrote")
                .trim_end(),
            "BG-WROTE",
            "the background child was not killed mid-write"
        );
        assert!(
            out.stdout.contains("BG-LINE"),
            "the drain waited for the background child's line: {out:?}"
        );
        assert!(!out.truncated, "a short step marks nothing");
    }

    /// A background child holding a pipe past the deadline ends the step
    /// with the timeout error — and is dead afterwards. The leader already
    /// exited; only the pipe holder kept the step alive. The holder is a
    /// uniquely-named wrapper script, so its absence from the process table
    /// proves the cleanup killed it.
    #[tokio::test]
    async fn run_sandboxed_times_out_a_pipe_holding_background_child() {
        let dir = crate::testutil::TempDir::new("noite-bg-hold");
        let script = dir
            .path()
            .join(format!("bg-hold-{}.sh", std::process::id()));
        std::fs::write(&script, "exec sleep 300\n").expect("holder script");
        let marker = script
            .file_name()
            .expect("script name")
            .to_string_lossy()
            .into_owned();
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let err = run_sandboxed(
            "sh",
            &["-c", &format!("(exec sh {}) &", script.display())],
            dir.path(),
            &sb,
            Duration::from_secs(10),
        )
        .await
        .expect_err("a pipe held past the deadline is a timeout");
        assert!(
            err.to_string().contains("timed out after"),
            "the deadline reports a timeout, got {err:?}"
        );
        assert!(
            crate::testutil::wait_for_cmdline_gone(&marker, Duration::from_secs(15)).await,
            "the pipe holder is dead after the timeout"
        );
    }

    /// A cut landing inside a multi-byte glyph advances to the char
    /// boundary: the tail never opens with a replacement character.
    #[tokio::test]
    async fn drain_to_tail_never_splits_a_glyph() {
        // 20000 `✓` (60000 bytes) plus one byte: the tail cut lands one
        // byte past a glyph start.
        let mut bytes = "✓".repeat(20_000).into_bytes();
        bytes.push(b'x');
        let tail = drain_to_tail(&bytes[..]).await.expect("drain");
        assert!(tail.truncated);
        assert!(
            !tail.text.contains('�'),
            "no replacement character, got {:?}",
            &tail.text[..32.min(tail.text.len())]
        );
        assert_eq!(tail.text, format!("{}{}", "✓".repeat(8191), "x"));
    }

    /// The tests below prove the containment invariants. Most run anywhere.
    /// The ownership walks (root) and the process-kill proofs (root plus a
    /// writable cgroup v2 mount) are `hostile_` and `#[ignore]`d: the cloud
    /// workflow's privileged lane runs them as root and fails on any `SKIP:`,
    /// so a test that cannot prove never passes vacuously there.
    #[cfg(unix)]
    fn have_root() -> bool {
        // SAFETY: geteuid cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[cfg(unix)]
    fn skip_without_root(name: &str) -> bool {
        if have_root() {
            return false;
        }
        eprintln!("SKIP: {name} needs root (CAP_CHOWN)");
        true
    }

    /// A one-off build leaf for the kill proofs: a real cgroup v2 directory
    /// named like one, or `None` (loud skip) where the mount is not
    /// writable. Unique per run (a crashed run's leaf never blocks the
    /// next); emptied leaves from earlier crashed runs are swept first
    /// (`rmdir` only succeeds on an empty leaf, so live ones are kept).
    /// Removed by the caller once empty.
    #[cfg(unix)]
    fn test_build_leaf(tag: &str) -> Option<PathBuf> {
        const PREFIX: &str = "_build-noite-test-";
        if let Ok(rd) = std::fs::read_dir("/sys/fs/cgroup") {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(PREFIX) {
                    let _ = std::fs::remove_dir(Path::new("/sys/fs/cgroup").join(name.as_ref()));
                }
            }
        }
        let leaf = PathBuf::from(format!(
            "/sys/fs/cgroup/{PREFIX}{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        if std::fs::create_dir(&leaf).is_err() || !leaf.join("cgroup.procs").is_file() {
            let _ = std::fs::remove_dir(&leaf);
            eprintln!("SKIP: {} is not a writable cgroup v2 mount", leaf.display());
            return None;
        }
        Some(leaf)
    }

    /// A pinned source that is replaced (rename swap) or relinked (symlink
    /// planted where the checkout was) fails verification; the untouched
    /// tree verifies. The deploy refuses the run on the error instead of
    /// deploying whatever the path names now.
    #[test]
    fn src_pin_refuses_a_replaced_or_relinked_tree() {
        let root = crate::testutil::TempDir::new("noite-src-pin");
        let src = root.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("app.js"), "main\n").unwrap();
        let pin = pin_src_dir(&src).expect("pin the checkout");
        assert_eq!(
            pin.verify().expect("untouched tree verifies"),
            src.canonicalize().expect("canonical test path")
        );

        // Rename swap: the name now addresses a different directory.
        let moved = root.path().join("src.moved");
        std::fs::rename(&src, &moved).unwrap();
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("evil.js"), "evil\n").unwrap();
        assert!(
            pin.verify().is_err(),
            "a swapped-in checkout must fail verification"
        );

        // Symlink in place: the name now resolves to a different directory.
        // (`remove_dir_all` on a real dir; the new checkout holds `evil.js`.)
        // A link back at the original directory would preserve the identity
        // and rightly verify — so the link aims at a planted replacement.
        std::fs::remove_dir_all(&src).unwrap();
        let evil = root.path().join("evil");
        std::fs::create_dir(&evil).unwrap();
        std::fs::write(evil.join("evil.js"), "evil\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&evil, &src).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir(&src).unwrap();
        assert!(
            pin.verify().is_err(),
            "a symlinked checkout must fail verification"
        );
    }

    /// The size walk never follows symlinks: a tenant link to a big platform
    /// file counts nothing, so quota and prune accounting cannot be fooled
    /// (or burst) by links.
    #[test]
    fn dir_bytes_ignores_symlink_targets() {
        let dir = crate::testutil::TempDir::new("noite-dir-bytes-link");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a"), "12345").expect("seed file");
        let outside = dir.path().join("outside.bin");
        std::fs::write(&outside, vec![0u8; 1024 * 1024]).expect("outside file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, sub.join("link.bin")).unwrap();
        // The target lives outside the walked tree: only the real file counts.
        // (The old walk resolved the link and counted the megabyte.)
        assert_eq!(dir_bytes(&sub).unwrap(), 5);
        std::fs::remove_file(&outside).unwrap();
        #[cfg(unix)]
        assert_eq!(
            dir_bytes(&sub).unwrap(),
            5,
            "a dangling link must count nothing"
        );
    }

    /// Pruning never sizes or deletes a link target: a link nested inside a
    /// real cache entry counts nothing, so a prune provoked by it leaves the
    /// real caches alone — the old target-following accounting inflated the
    /// whole entry and evicted it instead.
    #[tokio::test]
    async fn prune_ignores_planted_link_targets() {
        let dir = crate::testutil::TempDir::new("noite-prune-link");
        let sentinel = dir.path().join("sentinel.bin");
        std::fs::write(&sentinel, vec![0u8; 2 * 1024 * 1024]).unwrap();
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(cache.join("home").join("store")).unwrap();
        std::fs::write(cache.join("home").join("store").join("small"), vec![0u8; 8]).unwrap();
        std::fs::create_dir_all(cache.join("bun").join("pkg@1")).unwrap();
        std::fs::write(
            cache.join("bun").join("pkg@1").join("index.js"),
            vec![0u8; 8],
        )
        .unwrap();
        // Nested one level down, so it inflates the `store` unit instead of
        // standing as a unit of its own.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sentinel, cache.join("home").join("store").join("biglink"))
            .unwrap();

        // 2 MiB behind the link against a 1 MiB cap: the link counts
        // nothing, so the 16 real bytes fit and nothing is pruned. (The old
        // accounting counted the target, saw 2 MiB over cap, and deleted the
        // whole `store` entry to pay for it.)
        prune_build_cache(&cache, 1)
            .await
            .expect("a link-provoked prune fits under the cap");
        assert!(sentinel.is_file(), "prune must never touch a link target");
        assert!(
            cache.join("home").join("store").join("small").is_file()
                && cache.join("bun").join("pkg@1").join("index.js").is_file(),
            "the real caches must survive a prune provoked by a planted link"
        );
    }

    /// Seeding through a planted link repairs the link (unlinked, itself)
    /// and copies into a fresh real dir: the outside tree gains nothing.
    #[test]
    fn seed_repairs_planted_links_without_touching_the_target() {
        let root = crate::testutil::TempDir::new("noite-seed-link");
        let sentinel = root.path().join("sentinel");
        std::fs::create_dir_all(&sentinel).unwrap();
        let seed = root.path().join("seed");
        let entry = seed.join("v1").join("pnpm").join("9.9.9");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join(".jup"), "{}").unwrap();
        std::fs::write(entry.join("pnpm"), vec![0u8; 64]).unwrap();

        let cache = root.path().join("cache");
        std::fs::create_dir_all(cache.join("jup")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sentinel, cache.join("jup").join("v1")).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir_all(cache.join("jup").join("v1")).unwrap();

        assert!(seed_bundled_manager(&seed, &cache, "pnpm", "9.9.9"));
        assert!(
            std::fs::read_dir(&sentinel).unwrap().next().is_none(),
            "the seed must not write through the planted link"
        );
        assert!(cache.join("jup").join("v1").is_dir() && !cache.join("jup/v1").is_symlink());
        assert!(cache.join("jup/v1/pnpm/9.9.9/.jup").is_file());
        assert_eq!(
            std::fs::read(cache.join("jup/v1/pnpm/9.9.9/pnpm"))
                .unwrap()
                .len(),
            64,
            "the entry copies through the repaired chain"
        );
    }

    /// Ensuring the cache dirs discards a planted link (unlinked, itself)
    /// and rebuilds a real dir, leaving the target alone.
    #[test]
    fn cache_ensure_discards_planted_links() {
        let root = crate::testutil::TempDir::new("noite-cache-ensure");
        let sentinel = root.path().join("sentinel");
        std::fs::create_dir_all(&sentinel).unwrap();
        std::fs::write(sentinel.join("keep"), "x").unwrap();
        let cache = root.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sentinel, cache.join("home")).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir_all(cache.join("home")).unwrap();

        #[cfg(unix)]
        {
            ensure_build_cache_dirs(&cache).expect("ensure repairs the link");
            assert!(cache.join("home").is_dir() && !cache.join("home").is_symlink());
            assert_eq!(
                std::fs::read(sentinel.join("keep")).unwrap(),
                b"x",
                "the link target is untouched"
            );
        }
    }

    /// The handover strips other-write bits, never follows links, and
    /// clears setuid/setgid/sticky bits before the chown: a tenant `chmod
    /// 4755` can never become a setuid-tenant binary. Ordinary read/execute
    /// bits survive (containment rests on the `0750` work dir above, and a
    /// container `COPY` stays readable for non-root image users).
    #[test]
    #[cfg(unix)]
    #[ignore = "needs root (CAP_CHOWN); the privileged lane runs it with sudo"]
    fn hostile_handover_clears_special_bits_and_never_follows() {
        if skip_without_root("hostile_handover_clears_special_bits_and_never_follows") {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = crate::testutil::TempDir::new("noite-handover");
        let sentinel = root.path().join("sentinel.txt");
        std::fs::write(&sentinel, "platform\n").unwrap();
        std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o640)).unwrap();
        let tree = root.path().join("src");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("app.js"), "main\n").unwrap();
        std::fs::set_permissions(tree.join("app.js"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::create_dir(tree.join("lib")).unwrap();
        std::fs::set_permissions(tree.join("lib"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(tree.join("lib").join("x.js"), "x\n").unwrap();
        // What a restrictive umask (077, which the runner boots with) leaves
        // behind: the handover restores the other read/execute floor, or the
        // CI engine and container image users could not read the tree.
        std::fs::create_dir(tree.join("tight")).unwrap();
        std::fs::set_permissions(tree.join("tight"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::write(tree.join("tight").join("f"), "x\n").unwrap();
        std::fs::set_permissions(
            tree.join("tight").join("f"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        // A tenant can set these bits on its own files without any
        // privilege; the handover must clear them before the chown.
        std::fs::write(tree.join("suid"), "x").unwrap();
        std::fs::set_permissions(tree.join("suid"), std::fs::Permissions::from_mode(0o4755))
            .unwrap();
        std::fs::write(tree.join("sgid"), "x").unwrap();
        std::fs::set_permissions(tree.join("sgid"), std::fs::Permissions::from_mode(0o2755))
            .unwrap();
        std::os::unix::fs::symlink(&sentinel, tree.join("x")).unwrap();

        use std::os::unix::fs::MetadataExt;
        let uid = 65534u32;
        assert!(handover_tree(&tree, uid, uid, Some(0o700)));
        assert_eq!(
            std::fs::symlink_metadata(&sentinel).unwrap().uid(),
            0,
            "the link target must keep its owner"
        );
        assert_eq!(
            std::fs::metadata(&sentinel).unwrap().permissions().mode() & 0o7777,
            0o640,
            "the link target must keep its mode"
        );
        assert_eq!(
            std::fs::symlink_metadata(tree.join("x")).unwrap().uid(),
            uid,
            "the link itself moves over"
        );
        assert_eq!(
            std::fs::metadata(tree.join("app.js"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644,
            "ordinary modes survive the handover (only other-write goes)"
        );
        assert_eq!(
            std::fs::metadata(tree.join("lib"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "directory modes survive the handover too"
        );
        assert_eq!(
            std::fs::metadata(tree.join("tight"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "the handover restores the permissive-umask floor lost to a restrictive umask"
        );
        assert_eq!(
            std::fs::metadata(tree.join("tight").join("f"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644,
            "the handover restores other-read lost to a restrictive umask"
        );
        assert_eq!(
            std::fs::metadata(tree.join("suid"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755,
            "setuid is cleared before the chown, not carried into the tenant uid"
        );
        assert_eq!(
            std::fs::metadata(tree.join("sgid"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755,
            "setgid is cleared before the chown, not carried into the tenant uid"
        );
        assert_eq!(
            std::fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
            0o700,
            "the handed-over root keeps the requested mode"
        );
    }

    /// The take-back strips group/other write bits and every special bit
    /// before the chown runs, so a tenant `chmod 4755` can never come back
    /// as a setuid-root file — while ordinary read/execute bits survive, so
    /// a `COPY` of the tree into a container image stays readable for a
    /// non-root image user. A multi-link file owned by the build uid is
    /// skipped and counted (a pnpm store stays put until the wipe, inert
    /// with no tenant process left); the same shape owned by anyone else
    /// fails the run instead of handing the outside file over.
    #[test]
    #[cfg(unix)]
    #[ignore = "needs root (CAP_CHOWN); the privileged lane runs it with sudo"]
    fn hostile_take_back_clears_special_bits_and_refuses_foreign_links() {
        if skip_without_root("hostile_take_back_clears_special_bits_and_refuses_foreign_links") {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = crate::testutil::TempDir::new("noite-take-back");
        // The tenant's own multi-link file (its cache, hardlinked into the
        // tree the way pnpm hardlinks its store): skipped, never chowned.
        let own = root.path().join("own.txt");
        std::fs::write(&own, "cache\n").unwrap();
        std::os::unix::fs::chown(&own, Some(65534), Some(65534)).unwrap();
        let tree = root.path().join("src");
        std::fs::create_dir(&tree).unwrap();
        std::fs::hard_link(&own, tree.join("linked")).unwrap();
        std::fs::write(tree.join("out.css"), "x").unwrap();
        std::fs::set_permissions(tree.join("out.css"), std::fs::Permissions::from_mode(0o664))
            .unwrap();
        // Setuid/setgid the tenant set on its own files: the take-back must
        // clear them before the chown, never mint setuid-root.
        std::fs::write(tree.join("suid"), "x").unwrap();
        std::fs::set_permissions(tree.join("suid"), std::fs::Permissions::from_mode(0o4755))
            .unwrap();
        assert!(handover_tree(&tree, 65534, 65534, Some(0o700)));

        use std::os::unix::fs::MetadataExt;
        let report = take_back_tree(&tree, 0, 0, 65534);
        assert_eq!(report.failed, 0, "a clean take-back fails on nothing");
        assert!(!report.limited, "the fixture stays inside the walk bounds");
        assert!(
            report.skipped_hardlinks >= 1,
            "the tenant-owned hardlink must be skipped and counted"
        );
        assert_eq!(
            std::fs::symlink_metadata(&own).unwrap().uid(),
            65534,
            "the tenant-owned outside file must keep its owner"
        );
        // `0664` keeps its modes at handover (only other-write would go, and
        // there is none) and loses group-write at take-back (`0644`); the
        // setuid file loses everything special but keeps its read/execute.
        assert_eq!(
            std::fs::metadata(tree.join("out.css"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o644,
            "group/other write bits are stripped on take-back, read/execute stay"
        );
        assert_eq!(
            std::fs::metadata(tree.join("suid"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755,
            "setuid is cleared before the take-back chown: no setuid-root"
        );
        assert_eq!(
            std::fs::symlink_metadata(&tree).unwrap().uid(),
            0,
            "the tree itself comes back to the runner"
        );
        assert_eq!(
            std::fs::symlink_metadata(tree.join("linked"))
                .unwrap()
                .uid(),
            65534,
            "the skipped link stays with the build uid until the wipe"
        );

        // A multi-link file owned by anyone else refuses the run: a tenant
        // link to an outside file must never hand that file over.
        let foreign = root.path().join("foreign.txt");
        std::fs::write(&foreign, "platform\n").unwrap();
        std::os::unix::fs::chown(&foreign, Some(0), Some(0)).unwrap();
        std::fs::hard_link(&foreign, tree.join("evil")).unwrap();
        let report = take_back_tree(&tree, 0, 0, 65534);
        assert!(
            report.failed > 0,
            "a foreign-owned hardlink must fail the take-back"
        );
        assert_eq!(
            std::fs::symlink_metadata(&foreign).unwrap().uid(),
            0,
            "the refused run leaves the outside file untouched"
        );
    }

    /// Confining a work dir leaves it runner-owned, group list-plus-traverse
    /// and closed to everyone else: the tenant group lists and crosses it
    /// but cannot write or rename entries in it (package managers list
    /// parent directories while resolving, so traverse-only would break
    /// real installs).
    #[test]
    #[cfg(unix)]
    #[ignore = "needs root (CAP_CHOWN); the privileged lane runs it with sudo"]
    fn hostile_confine_work_dir_lists_for_the_group_only() {
        if skip_without_root("hostile_confine_work_dir_lists_for_the_group_only") {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testutil::TempDir::new("noite-confine-work");
        assert!(confine_work_dir(dir.path(), 65534));
        let meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o750);
        assert_eq!(meta.permissions().mode() & 0o007, 0);
        assert_eq!(std::os::unix::fs::MetadataExt::uid(&meta), 0);
        assert_eq!(std::os::unix::fs::MetadataExt::gid(&meta), 65534);
    }

    /// A fifo, a socket and a mode-000 file in the tree never block or fail
    /// a take-back: the fifo meets `O_NONBLOCK` opens, the socket meets the
    /// unopenable-entry chown (sockets cannot carry setuid execution), and
    /// the unreadable file still chowns — the walk opens everything
    /// `O_NONBLOCK`, so a planted fifo cannot hang it.
    #[test]
    #[cfg(unix)]
    #[ignore = "needs root (CAP_CHOWN); the privileged lane runs it with sudo"]
    fn hostile_take_back_never_blocks_on_special_files() {
        if skip_without_root("hostile_take_back_never_blocks_on_special_files") {
            return;
        }
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        let root = crate::testutil::TempDir::new("noite-take-back-special");
        let tree = root.path().join("src");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("app.js"), "main\n").unwrap();
        let pipe = tree.join("pipe");
        let raw = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o644) }, 0);
        let sock = tree.join("sock");
        std::os::unix::net::UnixListener::bind(&sock).expect("bind the fixture socket");
        std::fs::write(tree.join("locked"), "x").unwrap();
        std::fs::set_permissions(tree.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        assert!(handover_tree(&tree, 65534, 65534, Some(0o755)));
        let report = take_back_tree(&tree, 0, 0, 65534);
        assert_eq!(
            report.failed, 0,
            "special files must not fail the take-back"
        );
        assert!(!report.limited, "the fixture stays inside the walk bounds");
        assert!(std::fs::symlink_metadata(&pipe)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(std::fs::symlink_metadata(&sock)
            .unwrap()
            .file_type()
            .is_socket());
        assert_eq!(
            std::fs::symlink_metadata(tree.join("locked"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o044,
            "the unreadable file gains the read floor through the take-back (never less readable)"
        );
        for name in ["app.js", "pipe", "sock", "locked"] {
            assert_eq!(
                std::fs::symlink_metadata(tree.join(name)).unwrap().uid(),
                0,
                "{name} comes back to the runner"
            );
        }
    }

    /// A tenant step that escapes its process group still dies with the
    /// step: `setsid` detaches the survivor from the group SIGKILL, so only
    /// the leaf kill removes it — and the step waits until the leaf reads
    /// empty before returning.
    #[tokio::test]
    #[cfg(unix)]
    #[ignore = "needs root and a writable cgroup v2 mount; the privileged lane runs it with sudo"]
    async fn hostile_sandboxed_step_kills_setsid_survivors() {
        let Some(leaf) = test_build_leaf("survivor") else {
            return;
        };
        let marker = format!("31338{}", std::process::id());
        let _cleanup = crate::testutil::KillMarkerOnDrop::new(&marker);
        let dir = crate::testutil::TempDir::new("noite-survivor");
        let sb = Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: None,
            cgroup: Some(&leaf),
            fail_closed: true,
        };
        // The leader exits only after the grandchild proves it detached
        // (flag file written past `setsid`): without the wait the leader
        // could exit — and the group kill could land — before the detach,
        // making the test vacuous. Detached, the sleeper would outlive any
        // process-group kill; only the leaf kill removes it.
        let flag = dir.path().join("detached");
        let script = format!(
            "setsid sh -c 'echo x > \"$1\"; exec sleep {marker}' _ {} >/dev/null 2>&1 <&- & while [ ! -f {} ]; do :; done; exit 0",
            flag.display(),
            flag.display()
        );
        run_sandboxed(
            "sh",
            &["-c", script.as_str()],
            dir.path(),
            &sb,
            Duration::from_secs(60),
        )
        .await
        .expect("the step itself succeeds");
        assert!(
            crate::testutil::wait_for_cmdline_gone(&marker, Duration::from_secs(15)).await,
            "a setsid survivor must be dead before the step returns"
        );
        let procs = std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap_or_default();
        assert!(
            procs.trim().is_empty(),
            "the leaf reads empty after the step"
        );
        let _ = std::fs::remove_dir(&leaf);
    }

    /// Cutting a running step's future short (a timeout or supersede that
    /// drops it mid-step) still leaves nothing running: the drop guard kills
    /// the leaf the async path never got to confirm.
    #[tokio::test]
    #[cfg(unix)]
    #[ignore = "needs root and a writable cgroup v2 mount; the privileged lane runs it with sudo"]
    async fn hostile_dropped_sandboxed_step_leaves_nothing_running() {
        let Some(leaf) = test_build_leaf("dropped") else {
            return;
        };
        let marker = format!("31339{}", std::process::id());
        let _cleanup = crate::testutil::KillMarkerOnDrop::new(&marker);
        let dir = crate::testutil::TempDir::new("noite-dropped");
        // A detached copy: the spawned future owns everything it needs.
        // The sleeper proves it detached (flag file) before the holder
        // starts: cutting the future earlier could land the kill while the
        // sleeper is still in the leader's group, making the test vacuous.
        let leaf_owned = leaf.clone();
        let dir_owned = dir.path().to_path_buf();
        let flag = dir_owned.join("detached");
        let script = format!(
            "setsid sh -c 'echo x > \"$1\"; exec sleep {marker}' _ {} >/dev/null 2>&1 <&- & sleep 300",
            flag.display()
        );
        let handle = tokio::spawn(async move {
            let sb = Sandbox {
                uid: None,
                gid: None,
                env: &[],
                cache: None,
                cgroup: Some(leaf_owned.as_path()),
                fail_closed: true,
            };
            let _ = run_sandboxed(
                "sh",
                &["-c", script.as_str()],
                dir_owned.as_path(),
                &sb,
                Duration::from_secs(300),
            )
            .await;
        });
        // Wait until the sleeper provably detached (flag file past `setsid`,
        // marker visible, both leaders in the leaf) — then cut the future:
        // without the drop guard that sleeper survives.
        let marker_alive = || {
            std::fs::read_dir("/proc").is_ok_and(|rd| {
                rd.flatten().any(|entry| {
                    std::fs::read(entry.path().join("cmdline"))
                        .is_ok_and(|raw| String::from_utf8_lossy(&raw).contains(&marker))
                })
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let procs = std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap_or_default();
            if flag.is_file() && marker_alive() && procs.split_whitespace().count() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the step never populated its leaf"
            );
            tokio::task::yield_now().await;
        }
        handle.abort();
        let _ = handle.await;
        assert!(
            crate::testutil::wait_for_cmdline_gone(&marker, Duration::from_secs(15)).await,
            "a dropped step must leave nothing running"
        );
        let _ = std::fs::remove_dir(&leaf);
    }

    /// `PR_SET_NO_NEW_PRIVS` on every tenant step: a setuid-root binary the
    /// step can exec (planted before the step, or missed by an earlier
    /// take-back) can never raise the step past the build uid.
    #[tokio::test]
    #[cfg(unix)]
    #[ignore = "needs root (setuid fixture plus uid drop); the privileged lane runs it with sudo"]
    async fn hostile_no_new_privs_blocks_setuid_exec() {
        if skip_without_root("hostile_no_new_privs_blocks_setuid_exec") {
            return;
        }
        let dir = crate::testutil::TempDir::new("noite-no-new-privs");
        // A real setuid-root binary the step can exec: `id` copied in and
        // owned by root with the setuid bit, the shape a missed take-back
        // would leave behind.
        let suid = dir.path().join("id-suid");
        std::fs::copy("/usr/bin/id", &suid).expect("/usr/bin/id exists for the probe");
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::chown(&suid, Some(0), Some(0)).unwrap();
        std::fs::set_permissions(&suid, std::fs::Permissions::from_mode(0o4755)).unwrap();
        let sb = Sandbox {
            uid: Some(65534),
            gid: Some(65534),
            env: &[],
            cache: None,
            cgroup: None,
            fail_closed: false,
        };
        let out = run_sandboxed(
            "sh",
            &["-c", &format!("{} -u", suid.display())],
            dir.path(),
            &sb,
            Duration::from_secs(60),
        )
        .await
        .expect("the step itself succeeds");
        assert_eq!(
            out.stdout.trim(),
            "65534",
            "no_new_privs holds: the setuid-root binary cannot raise the step"
        );
    }

    /// An existing cache root from the old layout — tenant-owned with
    /// tenant-owned subdirs — comes back to the runner: root-owned `0711`
    /// with real subdirectories, the tenant owning only what is inside them
    /// after the next handover.
    #[test]
    #[cfg(unix)]
    #[ignore = "needs root (CAP_CHOWN); the privileged lane runs it with sudo"]
    fn hostile_cache_root_returns_to_runner() {
        if skip_without_root("hostile_cache_root_returns_to_runner") {
            return;
        }
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = crate::testutil::TempDir::new("noite-cache-takeback");
        let cache = root.path().join("cache");
        std::fs::create_dir_all(cache.join("home").join("store")).unwrap();
        std::fs::write(cache.join("home").join("store").join("pkg"), "x").unwrap();
        // The old layout: everything handed to the tenant uid, root included.
        assert!(handover_tree(&cache, 65534, 65534, None));
        assert_eq!(
            std::fs::symlink_metadata(&cache).unwrap().uid(),
            65534,
            "the fixture really starts tenant-owned"
        );
        ensure_build_cache_dirs(&cache).expect("ensure takes the root back");
        let meta = std::fs::symlink_metadata(&cache).unwrap();
        assert_eq!(meta.uid(), 0, "the cache root returns to the runner");
        assert_eq!(meta.permissions().mode() & 0o777, 0o711);
        assert!(cache.join("home").is_dir() && !cache.join("home").is_symlink());
        // The next handover moves only the contents; the root stays put.
        assert!(handover_cache_contents(&cache, 65534, 65534));
        assert_eq!(std::fs::symlink_metadata(&cache).unwrap().uid(), 0);
        assert_eq!(
            std::fs::symlink_metadata(cache.join("home").join("store").join("pkg"))
                .unwrap()
                .uid(),
            65534,
            "the contents move to the tenant uid"
        );
    }

    /// The step-kill helper empties a real leaf: a sleeper moved into the
    /// leaf dies on `cgroup.kill` and the wait confirms it. This is the
    /// primitive the pre-handover sweep and every step's cleanup run.
    #[tokio::test]
    #[cfg(unix)]
    #[ignore = "needs root and a writable cgroup v2 mount; the privileged lane runs it with sudo"]
    async fn hostile_build_leaf_kill_empties_before_handover() {
        let Some(leaf) = test_build_leaf("killcheck") else {
            return;
        };
        let marker = format!("31340{}", std::process::id());
        let _cleanup = crate::testutil::KillMarkerOnDrop::new(&marker);
        let mut child = std::process::Command::new("sleep")
            .arg(&marker)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep spawns for the probe");
        let pid = child.id().to_string();
        std::fs::write(leaf.join("cgroup.procs"), &pid).expect("the sleeper moves into the leaf");
        assert!(crate::fleet::cgroups::is_build_leaf(&leaf));
        assert!(
            crate::fleet::cgroups::kill_and_wait_empty(&leaf, Duration::from_secs(10)).await,
            "the leaf kill empties the leaf"
        );
        let _ = child.wait();
        assert!(
            crate::testutil::wait_for_cmdline_gone(&marker, Duration::from_secs(5)).await,
            "the sleeper is dead after the leaf kill"
        );
        // A fleet-shaped directory is never a build leaf: the kill refuses it.
        let fleet_shaped = leaf.parent().unwrap().join("shop.production");
        assert!(!crate::fleet::cgroups::is_build_leaf(&fleet_shaped));
        assert!(
            !crate::fleet::cgroups::kill_and_wait_empty(&fleet_shaped, Duration::from_secs(1))
                .await
        );
        let _ = std::fs::remove_dir(&leaf);
    }

    /// A step directory that resolves outside the pinned checkout is
    /// refused before the step spawns — including a `build.cwd` that is a
    /// symlink to elsewhere, which the config parser cannot see.
    #[test]
    fn step_cwd_outside_the_pin_is_refused() {
        let root = crate::testutil::TempDir::new("noite-step-cwd");
        let src = root.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let pin = pin_src_dir(&src).expect("pin the checkout");
        // The checkout itself and a real subdir resolve inside.
        assert!(contained_step_cwd(&pin, &src).is_ok());
        let sub = src.join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(
            contained_step_cwd(&pin, &sub).unwrap(),
            sub.canonicalize().unwrap()
        );
        // A symlink at the cwd to anywhere else is refused.
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let link = src.join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir(&link).unwrap();
        #[cfg(unix)]
        assert!(
            contained_step_cwd(&pin, &link).is_err(),
            "a symlinked cwd must be refused before the step spawns"
        );
    }

    /// A 5,000-entry directory walks under a 256-fd budget: levels hold one
    /// cursor each and only ancestors stay open, so the count never depends
    /// on the fd ceiling. The walk runs in a forked child with the ceiling
    /// lowered, so the test process — and its parallel neighbours — keep
    /// their own limits.
    #[test]
    #[cfg(unix)]
    fn wide_flat_tree_walks_under_a_tight_fd_budget() {
        let dir = crate::testutil::TempDir::new("noite-wide-walk");
        for i in 0..5000 {
            std::fs::write(dir.path().join(format!("f{i:05}")), "x").unwrap();
        }
        // SAFETY: `fork` in a multithreaded test binary; the child touches
        // nothing shared — it closes the inherited table (parallel siblings
        // may hold hundreds of descriptors), lowers its own NOFILE ceiling,
        // walks the inherited path, and `_exit`s with the outcome. No
        // locks, no Rust destructors run.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork the budgeted walk");
        if pid == 0 {
            if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
                let mut held: Vec<i32> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
                    .collect();
                held.sort_unstable();
                for fd in held {
                    if fd > 2 {
                        unsafe { libc::close(fd) };
                    }
                }
            }
            let lim = libc::rlimit {
                rlim_cur: 256,
                rlim_max: 256,
            };
            let mut code = 2u8;
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } == 0 {
                let total = dir_bytes(dir.path());
                code = u8::from(total.is_err() || total.unwrap() != 5000);
            }
            unsafe { libc::_exit(code as i32) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the 5,000-entry walk fits a 256-fd budget (child status {status:#x})"
        );
    }

    /// A 10,000-deep tree fails the walk cleanly at the depth cap (256)
    /// instead of exhausting fds or hanging: bounded, never best-effort.
    /// Built by descriptor chaining, since paths cannot reach that deep.
    #[test]
    #[cfg(unix)]
    fn too_deep_a_tree_fails_cleanly() {
        let root = crate::testutil::TempDir::new("noite-deep-walk");
        let inner = root.path().join("tree");
        std::fs::create_dir(&inner).unwrap();
        let mut dirfd = open_dir_nofollow(&inner).unwrap();
        for _ in 0..10_000 {
            use std::os::fd::AsRawFd;
            let cname = std::ffi::CString::new("d").unwrap();
            // SAFETY: anchored `mkdirat`/`openat` on the level just created.
            assert_eq!(
                unsafe { libc::mkdirat(dirfd.as_raw_fd(), cname.as_ptr(), 0o755) },
                0
            );
            dirfd =
                openat_dir(std::os::fd::AsFd::as_fd(&dirfd), std::ffi::OsStr::new("d")).unwrap();
        }
        drop(dirfd);
        let err = dir_bytes(&inner).expect_err("a 10,000-deep tree must exceed the cap");
        assert!(
            err.to_string().contains("depth"),
            "the failure names the depth limit, got {err:#}"
        );
        // Clean up with `rm`: a 10,000-deep chain is exactly what it is for
        // (a recursive removal would overflow here, and so would the TempDir
        // drop that follows this test).
        remove_tree_rm_blocking(&inner).expect("the deep chain removes");
    }

    /// A missing target is already gone; a surviving target is an error: the
    /// helper reports `rm` failures and refuses to pretend a standing tree
    /// was removed.
    #[tokio::test]
    #[cfg(unix)]
    async fn rm_missing_is_fine_but_a_survivor_is_an_error() {
        let dir = crate::testutil::TempDir::new("noite-rm-survivor");
        // Missing: fine, both halves.
        remove_tree_rm(dir.path().join("absent").to_path_buf())
            .await
            .expect("a missing target is already gone");
        remove_tree_rm_blocking(&dir.path().join("absent"))
            .expect("a missing target is already gone");
        // A symlink unlinks as the entry itself: the target survives.
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "platform").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link")).unwrap();
        remove_tree_rm(dir.path().join("link").to_path_buf())
            .await
            .expect("a link unlinks");
        assert!(
            target.is_file(),
            "unlinking a link never touches its target"
        );
        // A surviving tree is an error: point the helper at a command that
        // always fails, so the tree stands and the error must surface.
        let stood = dir.path().join("stood");
        std::fs::create_dir_all(stood.join("sub")).unwrap();
        std::fs::write(stood.join("sub").join("f"), "x").unwrap();
        let err = remove_tree_rm_impl(stood.to_path_buf(), std::path::Path::new("/bin/false"))
            .await
            .expect_err("a surviving tree must error");
        assert!(
            err.to_string().contains("left the tree behind") || err.to_string().contains("failed"),
            "the error names the failure, got {err:#}"
        );
        assert!(stood.join("sub").join("f").is_file(), "the tree stands");
        remove_tree_rm_blocking(&stood).expect("cleanup removes the tree");
    }

    /// Decoy trash names beside a deep chain all go: files named
    /// `.noite-trash-1` in several directories are ordinary entries to `rm`,
    /// and links and hardlinks inside the tree never reach outside it.
    #[test]
    #[cfg(unix)]
    fn rm_removes_trash_named_files_beside_a_deep_chain() {
        let root = crate::testutil::TempDir::new("noite-rm-trash");
        // Sentinels outside the removed tree: a link target and a file with
        // a second hardlink inside the tree.
        let link_target = root.path().join("link-target.txt");
        std::fs::write(&link_target, "platform").unwrap();
        let hard_target = root.path().join("hard-target.txt");
        std::fs::write(&hard_target, "shared").unwrap();
        // The condemned tree: a 200-deep chain plus decoy trash names in
        // several directories beside it.
        let mut chain = root.path().join("tree");
        std::fs::create_dir_all(&chain).unwrap();
        std::fs::write(chain.join(".noite-trash-1"), "decoy").unwrap();
        for i in 0..200 {
            chain = chain.join("d");
            std::fs::create_dir_all(&chain).unwrap();
            if i % 50 == 0 {
                std::fs::write(chain.join(".noite-trash-1"), "decoy").unwrap();
            }
        }
        std::fs::write(chain.join("leaf"), "x").unwrap();
        std::os::unix::fs::symlink(&link_target, root.path().join("tree").join("link")).unwrap();
        std::fs::hard_link(&hard_target, root.path().join("tree").join("hard")).unwrap();

        remove_tree_rm_blocking(&root.path().join("tree")).expect("the tree removes");
        assert!(
            !root.path().join("tree").exists(),
            "the chain and every decoy trash name go"
        );
        assert_eq!(
            std::fs::read(&link_target).unwrap(),
            b"platform",
            "a link inside never reaches its outside target"
        );
        assert_eq!(
            std::fs::read(&hard_target).unwrap(),
            b"shared",
            "a hardlink inside never takes its outside twin down"
        );
    }

    /// A 100,000-level tree built by renaming (`mkdir n; mv top n/d; mv n
    /// top` adds a level without ever walking the chain) removes with a
    /// 256-fd limit: `rm` holds no descriptor per level, where a walker
    /// would exhaust the process or overflow its stack.
    #[test]
    #[cfg(unix)]
    fn rm_removes_a_100k_deep_tree_under_a_tight_fd_budget() {
        let root = crate::testutil::TempDir::new("noite-rm-deep");
        let top = root.path().join("top");
        std::fs::create_dir_all(&top).unwrap();
        for _ in 0..100_000 {
            let n = root.path().join("n");
            std::fs::create_dir_all(&n).unwrap();
            std::fs::rename(&top, n.join("d")).unwrap();
            std::fs::rename(&n, &top).unwrap();
        }
        assert!(top.join("d").join("d").is_dir(), "the chain is deep");
        // SAFETY: `fork` in a multithreaded test binary; the child touches
        // nothing shared — it closes the inherited table, lowers its own
        // NOFILE ceiling, runs the blocking `rm` on the inherited path, and
        // `_exit`s with the outcome. No locks, no Rust destructors run.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork the budgeted removal");
        if pid == 0 {
            if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
                let mut held: Vec<i32> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
                    .collect();
                held.sort_unstable();
                for fd in held {
                    if fd > 2 {
                        unsafe { libc::close(fd) };
                    }
                }
            }
            let lim = libc::rlimit {
                rlim_cur: 256,
                rlim_max: 256,
            };
            let mut code = 2u8;
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } == 0 {
                code = u8::from(remove_tree_rm_blocking(&top).is_err());
            }
            unsafe { libc::_exit(code as i32) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the 100,000-level removal fits a 256-fd budget (child status {status:#x})"
        );
        assert!(!top.exists(), "the deep chain is gone");
        // Belt and braces for the TempDir drop below: if the budgeted child
        // failed, the parent (under no fd limit) removes the chain itself
        // so no deep tree ever reaches a recursive deletion.
        if top.exists() {
            remove_tree_rm_blocking(&top).expect("the parent removes the leftover chain");
        }
    }

    /// The same deep chain inside a cache removes the same way: cache
    /// contents are ordinary trees to `rm`, whatever shape a tenant gave
    /// them.
    #[test]
    #[cfg(unix)]
    fn rm_removes_a_deep_chain_inside_a_cache() {
        let root = crate::testutil::TempDir::new("noite-rm-cache-deep");
        let cache = root.path().join("cache");
        let top = cache.join("bun");
        std::fs::create_dir_all(&top).unwrap();
        for _ in 0..20_000 {
            let n = cache.join("n");
            std::fs::create_dir_all(&n).unwrap();
            std::fs::rename(&top, n.join("d")).unwrap();
            std::fs::rename(&n, &top).unwrap();
        }
        std::fs::write(top.join(".noite-trash-1"), "decoy").unwrap();
        let sentinel = root.path().join("sentinel.txt");
        std::fs::write(&sentinel, "platform").unwrap();

        remove_tree_rm_blocking(&cache).expect("the cache tree removes");
        assert!(!cache.exists(), "the deep cache chain and the decoy go");
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"platform",
            "outside files survive a cache removal"
        );
    }

    /// A cache at the walk entry limit still ends below the byte limit: the
    /// subdir past the limit forfeits its whole content, and large files in
    /// the sized subdirs remove oldest first.
    #[tokio::test]
    #[cfg(unix)]
    async fn prune_at_the_entry_limit_ends_below_the_cap() {
        let dir = crate::testutil::TempDir::new("noite-prune-limit");
        let cache = dir.path().join("cache");
        // `bun/` holds 150 tiny units against a 100-entry cap: unsizable,
        // so its whole content goes.
        for i in 0..150 {
            let unit = cache.join("bun").join(format!("u{i:03}"));
            std::fs::create_dir_all(&unit).unwrap();
            std::fs::write(unit.join("f"), "x").unwrap();
        }
        // `jup/` sizes fine (one 3 MiB unit) but exceeds the 1 MiB cap: the
        // unit removes through the helper.
        let mb = 1024 * 1024;
        std::fs::create_dir_all(cache.join("jup").join("store")).unwrap();
        std::fs::write(
            cache.join("jup").join("store").join("big"),
            vec![0u8; 3 * mb],
        )
        .unwrap();
        std::fs::create_dir_all(cache.join("home")).unwrap();

        prune_build_cache_with_cap(&cache, 1, 100)
            .await
            .expect("the entry-limited prune fits under the cap");
        let left = dir_bytes(&cache).expect("the pruned cache sizes");
        assert!(
            left < mb as u64,
            "the prune ends below the cap, left {left} bytes"
        );
        assert!(
            !cache.join("jup").join("store").exists(),
            "the oversized unit removes"
        );
        assert!(
            cache.join("bun").is_dir()
                && std::fs::read_dir(cache.join("bun"))
                    .unwrap()
                    .next()
                    .is_none(),
            "the unsizable subdir is recreated empty, runner-side"
        );
    }

    /// The floor restores execute as well as read: a `0700` script arrives
    /// `0755` and a `0600` file arrives `0644`, so a non-root image user can
    /// run and read what the tree looked like under a restrictive umask.
    #[test]
    #[cfg(unix)]
    fn handover_floor_restores_execute() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid`/`getegid` cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let dir = crate::testutil::TempDir::new("noite-floor-exec");
        let tree = dir.path().join("src");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("run.sh"), "run\n").unwrap();
        std::fs::set_permissions(tree.join("run.sh"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::write(tree.join("data"), "data\n").unwrap();
        std::fs::set_permissions(tree.join("data"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(
            handover_tree(&tree, uid, gid, None),
            "a chown to the runner's own uid succeeds without privilege"
        );
        assert_eq!(
            std::fs::metadata(tree.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "owner execute restores group/other execute too"
        );
        assert_eq!(
            std::fs::metadata(tree.join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644,
            "plain files keep the read floor"
        );
    }

    /// Dropping a running step kills its child: the command is spawned
    /// `kill_on_drop`, so a cancelled probe (a dropped future, no operator
    /// token involved) leaves no `index-pack` behind. The child sleeps under
    /// a distinctive duration, which the poll below hunts in `/proc`.
    #[tokio::test]
    async fn a_dropped_run_kills_its_child() {
        fn sleep_child_alive() -> bool {
            let Ok(proc) = std::fs::read_dir("/proc") else {
                return false;
            };
            for entry in proc.flatten() {
                let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
                let parts: Vec<&str> = cmdline
                    .split(|b| *b == 0)
                    .filter_map(|p| std::str::from_utf8(p).ok())
                    .filter(|p| !p.is_empty())
                    .collect();
                if parts == ["sleep", "47"] {
                    return true;
                }
            }
            false
        }
        let handle = tokio::spawn(run_cmd(
            "sleep",
            &["47"],
            None,
            &[],
            Duration::from_secs(120),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if sleep_child_alive() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the step never spawned its child"
            );
            tokio::task::yield_now().await;
        }
        handle.abort();
        let _ = handle.await;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if !sleep_child_alive() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a dropped run left its child alive"
            );
            tokio::task::yield_now().await;
        }
    }
}
