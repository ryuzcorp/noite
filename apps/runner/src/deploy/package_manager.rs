//! Which package manager installs and builds a tenant project (SPEC, Package
//! managers).
//!
//! bun ships in the image and stays the default. npm and pnpm ship in the
//! image too (`/opt/jup-bundled`, seeded into each app's `JUP_HOME` at deploy
//! time). Everything else runs through jup (https://github.com/unjs/jup),
//! which downloads the manager into the app's own cache, verifies it against
//! the registry signature, and runs it:
//!
//! 1. A pin in package.json (`packageManager`, `devEngines.packageManager`):
//!    jup runs exactly that, bun included.
//! 2. No pin, a lockfile: the manager that wrote it. jup does not guess from
//!    lockfiles, so the runner hands it a spec file (`JUP_SPEC_FILE`, outside
//!    the tree) naming the manager and the exact bundled release for npm and
//!    `lockfileVersion: 9.0` pnpm (an installed exact version runs with no
//!    registry request), the matching major for older pnpm formats, `^1` for
//!    a `# yarn lockfile v1` file else latest Yarn. The same spec reaches
//!    `npm`/`pnpm`/`yarn` called from package scripts through the image's jup
//!    shims.
//! 3. Neither: bun.

use std::path::Path;

use serde_json::{json, Value};

/// npm bundled in the image (`docker/Dockerfile` `NPM_VERSION`, seeded from
/// `/opt/jup-bundled` into each app's `JUP_HOME` at deploy time).
/// `scripts/check-versions.ts` asserts it matches the Dockerfile pin.
pub const BUNDLED_NPM_VERSION: &str = "12.2.2";
/// pnpm bundled in the image (`docker/Dockerfile` `PNPM_VERSION`).
/// `scripts/check-versions.ts` asserts it matches the Dockerfile pin.
pub const BUNDLED_PNPM_VERSION: &str = "12.18.0";

#[derive(Debug, PartialEq, Eq)]
pub struct PackageManager {
    /// `bun`, `npm`, `pnpm`, `yarn`, or whatever a pin names.
    pub name: String,
    /// Why this one, for the deploy log.
    pub reason: String,
    via_jup: bool,
    /// The version range jup should run when the project pins nothing.
    spec_version: Option<&'static str>,
}

impl PackageManager {
    fn bun(reason: &str) -> Self {
        Self {
            name: "bun".into(),
            reason: reason.into(),
            via_jup: false,
            spec_version: None,
        }
    }

    /// Program and arguments for the install step.
    pub fn install(&self) -> (&str, Vec<&str>) {
        if self.via_jup {
            ("jup", vec!["install"])
        } else {
            ("bun", vec!["install"])
        }
    }

    /// Program and arguments for `run <script>`.
    pub fn run<'a>(&self, script: &'a str) -> (&str, Vec<&'a str>) {
        if self.via_jup {
            ("jup", vec!["run", script])
        } else {
            ("bun", vec!["run", script])
        }
    }

    /// The `JUP_SPEC_FILE` contents for an unpinned project, in package.json
    /// shape; `None` when the project's own pin decides or bun runs.
    pub fn spec_file(&self) -> Option<String> {
        let version = self.spec_version?;
        Some(json!({ "devEngines": { "packageManager": { "name": self.name, "version": version } } }).to_string())
    }

    /// `(name, version)` the image bundles, when the spec names a bundled
    /// exact release; `None` for a range jup must still resolve (older pnpm
    /// majors, Yarn) or a project pin. An exact version jup already has
    /// installed runs with no registry request, so unpinned npm/pnpm projects
    /// never download their manager.
    pub fn bundled(&self) -> Option<(&str, &str)> {
        let version = self.spec_version?;
        match (self.name.as_str(), version) {
            ("npm", BUNDLED_NPM_VERSION) | ("pnpm", BUNDLED_PNPM_VERSION) => {
                Some((self.name.as_str(), version))
            }
            _ => None,
        }
    }
}

/// The package manager for the project at `src_dir` with manifest `package`.
pub fn detect(src_dir: &Path, package: &Value) -> PackageManager {
    if let Some((name, pin)) = pinned(package) {
        return PackageManager {
            reason: format!("pinned: {pin}"),
            name,
            via_jup: true,
            spec_version: None,
        };
    }
    for lock in ["bun.lock", "bun.lockb"] {
        // Strict presence: a planted link must not select the manager by
        // pointing at an outside file.
        if crate::deploy::tenant_read::regular_file_exists(src_dir, lock) {
            return PackageManager::bun(lock);
        }
    }
    let unpinned = |name: &str, lock: &str, version: &'static str| PackageManager {
        name: name.into(),
        reason: lock.into(),
        via_jup: true,
        spec_version: Some(version),
    };
    if let Some(head) = lockfile_head(&src_dir.join("pnpm-lock.yaml")) {
        return unpinned("pnpm", "pnpm-lock.yaml", pnpm_range(&head));
    }
    if let Some(head) = lockfile_head(&src_dir.join("yarn.lock")) {
        // Yarn 1 wrote this header; Yarn 2+ writes `__metadata`. Unpinned,
        // jup would pick Yarn 4, which refuses a v1 lockfile.
        let version = if head.contains("# yarn lockfile v1") {
            "^1"
        } else {
            "*"
        };
        return unpinned("yarn", "yarn.lock", version);
    }
    for lock in ["package-lock.json", "npm-shrinkwrap.json"] {
        if crate::deploy::tenant_read::regular_file_exists(src_dir, lock) {
            return unpinned("npm", lock, BUNDLED_NPM_VERSION);
        }
    }
    PackageManager::bun("default")
}

/// `(name, pin as written)` when package.json pins a manager with a version.
/// `devEngines.packageManager` wins when it names a version, as in jup.
fn pinned(package: &Value) -> Option<(String, String)> {
    let dev = package
        .get("devEngines")
        .and_then(|d| d.get("packageManager"));
    // npm allows an array of alternatives; jup reads the first.
    let dev = match dev {
        Some(Value::Array(items)) => items.first(),
        other => other,
    };
    if let Some(dev) = dev {
        let name = dev.get("name").and_then(Value::as_str);
        let version = dev.get("version").and_then(Value::as_str);
        if let (Some(name), Some(version)) = (name, version) {
            return Some((
                name.to_string(),
                format!("devEngines.packageManager {name}@{version}"),
            ));
        }
    }
    let field = package.get("packageManager").and_then(Value::as_str)?;
    let (name, version) = field.split_once('@')?;
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((name.to_string(), format!("packageManager {field}")))
}

/// The first lines of a lockfile, enough for its format marker.
/// Strict, capped and non-blocking: a planted link or fifo reads as
/// absent (the detect fallback below), never as another manager's marker,
/// and never hangs the worker.
fn lockfile_head(path: &Path) -> Option<String> {
    let (root, rel) = split_root(path)?;
    let head = crate::deploy::tenant_read::read_tenant_prefix(root, rel, 512).ok()??;
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// `path` as the trusted directory plus the single file below it.
/// Lockfiles are always read as direct children of the project root.
fn split_root(path: &Path) -> Option<(&Path, &str)> {
    let rel = path.file_name()?.to_str()?;
    let root = path.parent().filter(|root| !root.as_os_str().is_empty())?;
    Some((root, rel))
}

/// Lockfiles present but unreadable through the strict read (a planted
/// link, fifo, or other non-regular file): `detect` ignores them, so the
/// caller names them in the deploy log instead of silently switching
/// managers on outside bytes.
pub(crate) fn ignored_lockfiles(src_dir: &Path) -> Vec<&'static str> {
    const LOCKS: &[&str] = &[
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "yarn.lock",
        "package-lock.json",
        "npm-shrinkwrap.json",
    ];
    LOCKS
        .iter()
        .copied()
        .filter(|lock| {
            std::fs::symlink_metadata(src_dir.join(lock)).is_ok()
                && !crate::deploy::tenant_read::regular_file_exists(src_dir, lock)
        })
        .collect()
}

/// The pnpm jup should run for a `pnpm-lock.yaml` format: the bundled exact
/// release for `9.0` (what every supported pnpm writes today), the matching
/// major for older formats (newer pnpm rewrites an older lockfile and
/// `--frozen-lockfile`, the CI default, then fails). Unknown formats keep
/// today's behavior (the registry's newest).
fn pnpm_range(head: &str) -> &'static str {
    let version = head
        .lines()
        .find_map(|l| l.trim().strip_prefix("lockfileVersion:"))
        .map(|v| v.trim().trim_matches(['\'', '"']))
        .unwrap_or("");
    match version {
        "9.0" => BUNDLED_PNPM_VERSION,
        "6.0" | "6.1" => "^8",
        "5.4" => "^7",
        "5.3" => "^6",
        v if v.starts_with("5.") || v == "5" => "^5",
        _ => "*",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, files: &[(&str, &str)]) -> crate::testutil::TempDir {
        let guard = crate::testutil::TempDir::new(&format!("noite-pm-{name}"));
        for (file, text) in files {
            std::fs::write(guard.path().join(file), text).unwrap();
        }
        guard
    }

    fn spec(pm: &PackageManager) -> Option<Value> {
        pm.spec_file().map(|s| serde_json::from_str(&s).unwrap())
    }

    #[test]
    fn a_pin_wins_and_needs_no_spec() {
        let guard_pin = project("pin", &[("bun.lock", "")]);
        let dir = guard_pin.path().to_path_buf();
        let pm = detect(&dir, &json!({ "packageManager": "pnpm@9.15.0+sha512.abc" }));
        assert_eq!(pm.name, "pnpm");
        assert_eq!(pm.install(), ("jup", vec!["install"]));
        assert_eq!(pm.run("build"), ("jup", vec!["run", "build"]));
        assert!(pm.spec_file().is_none());
        assert!(pm.reason.contains("pnpm@9.15.0"), "{}", pm.reason);

        let pm = detect(
            &dir,
            &json!({ "packageManager": "yarn@1.22.22", "devEngines": { "packageManager": { "name": "bun", "version": "^1.2" } } }),
        );
        assert_eq!(pm.name, "bun");
        assert_eq!(
            pm.install().0,
            "jup",
            "a pinned bun version comes from jup too"
        );
    }

    #[test]
    fn a_bare_name_is_no_pin() {
        let guard_bare = project("bare", &[]);
        let dir = guard_bare.path().to_path_buf();
        assert_eq!(
            detect(&dir, &json!({ "packageManager": "pnpm" })).name,
            "bun"
        );
        let pm = detect(
            &dir,
            &json!({ "devEngines": { "packageManager": { "name": "pnpm" } } }),
        );
        assert_eq!(pm.name, "bun");
    }

    /// A planted lockfile link out of the tree selects nothing: the outside
    /// bytes are never sniffed for a format marker, so the project falls
    /// back to bun instead of running the attacker's manager.
    #[test]
    #[cfg(unix)]
    fn symlinked_lockfiles_select_nothing() {
        use std::os::unix::fs::symlink;
        let guard_outside = project(
            "lock-outside",
            &[("marker", "lockfileVersion: '9.0'\n# yarn lockfile v1\n{}")],
        );
        let outside = guard_outside.path().join("marker");
        for lock in ["pnpm-lock.yaml", "yarn.lock", "package-lock.json"] {
            let guard_link = project("lock-link", &[]);
            let dir = guard_link.path().canonicalize().unwrap();
            symlink(&outside, dir.join(lock)).unwrap();
            let pm = detect(&dir, &json!({}));
            assert_eq!(pm.name, "bun", "{lock} must not select a manager");
        }
        // Even `bun.lock` as a link reads as absent: the fallback default,
        // not the lockfile, decides.
        let guard_bun_link = project("bun-link", &[]);
        let dir = guard_bun_link.path().canonicalize().unwrap();
        symlink(&outside, dir.join("bun.lock")).unwrap();
        let pm = detect(&dir, &json!({}));
        assert_eq!((pm.name.as_str(), pm.reason.as_str()), ("bun", "default"));
    }

    /// A fifo lockfile cannot hang detection: it reads as absent (off-thread
    /// with a deadline, so a regression fails by timeout).
    #[test]
    #[cfg(unix)]
    fn fifo_lockfile_never_blocks() {
        let guard_fifo = project("lock-fifo", &[]);
        let dir = guard_fifo.path().canonicalize().unwrap();
        let fifo = dir.join("pnpm-lock.yaml");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(detect(&dir, &serde_json::json!({})));
        });
        let pm = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("lockfile detect blocked past 10s");
        assert_eq!(pm.name, "bun");
    }

    /// In-tree links elsewhere in the tree (node_modules, pnpm stores) do
    /// not disturb detection: a real `bun.lock` still selects bun.
    #[test]
    #[cfg(unix)]
    fn in_tree_links_elsewhere_are_fine() {
        use std::os::unix::fs::symlink;
        let guard_legit = project("lock-legit", &[("bun.lock", "")]);
        let dir = guard_legit.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        symlink("elsewhere", dir.join("node_modules/.bin")).unwrap();
        assert_eq!(detect(&dir, &json!({})).name, "bun");
    }

    /// Present-but-unreadable lockfiles are named for the deploy log: a
    /// real lockfile and a missing one stay silent, a link or fifo does
    /// not (detection ignores it, the warning names it).
    #[test]
    #[cfg(unix)]
    fn ignored_lockfiles_names_only_the_unreadable() {
        use std::os::unix::fs::symlink;
        let guard_real = project(
            "lock-ignored-real",
            &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")],
        );
        let real = guard_real.path().canonicalize().unwrap();
        assert!(ignored_lockfiles(&real).is_empty());
        let guard_missing = project("lock-ignored-missing", &[]);
        assert!(ignored_lockfiles(&guard_missing.path().canonicalize().unwrap()).is_empty());
        let guard_outside = project(
            "lock-ignored-outside",
            &[("marker", "lockfileVersion: '9.0'\n")],
        );
        let outside = guard_outside.path().join("marker");
        let guard_link = project("lock-ignored-link", &[]);
        let dir = guard_link.path().canonicalize().unwrap();
        symlink(&outside, dir.join("yarn.lock")).unwrap();
        let fifo = dir.join("package-lock.json");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert_eq!(ignored_lockfiles(&dir), ["yarn.lock", "package-lock.json"]);
    }

    #[test]
    fn lockfiles_pick_the_manager_and_its_major() {
        let guard_pnpm9 = project(
            "pnpm9",
            &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n\nsettings:\n")],
        );
        let pnpm9 = guard_pnpm9.path().to_path_buf();
        let pm = detect(&pnpm9, &json!({}));
        assert_eq!(
            (pm.name.as_str(), pm.reason.as_str()),
            ("pnpm", "pnpm-lock.yaml")
        );
        // A lockfile-9 project names the bundled pnpm exactly, so jup runs it
        // with no registry request (flake B).
        assert_eq!(
            spec(&pm).unwrap()["devEngines"]["packageManager"],
            json!({ "name": "pnpm", "version": BUNDLED_PNPM_VERSION })
        );

        let guard_pnpm8 = project("pnpm8", &[("pnpm-lock.yaml", "lockfileVersion: '6.0'\n")]);
        let pnpm8 = guard_pnpm8.path().to_path_buf();
        assert_eq!(
            spec(&detect(&pnpm8, &json!({}))).unwrap()["devEngines"]["packageManager"]["version"],
            "^8"
        );

        let guard_yarn1 = project(
            "yarn1",
            &[(
                "yarn.lock",
                "# THIS IS AN AUTOGENERATED FILE.\n# yarn lockfile v1\n\n",
            )],
        );
        let yarn1 = guard_yarn1.path().to_path_buf();
        let pm = detect(&yarn1, &json!({}));
        assert_eq!(pm.name, "yarn");
        assert_eq!(
            spec(&pm).unwrap()["devEngines"]["packageManager"]["version"],
            "^1"
        );

        let guard_berry = project("berry", &[("yarn.lock", "__metadata:\n  version: 8\n")]);
        let berry = guard_berry.path().to_path_buf();
        assert_eq!(
            spec(&detect(&berry, &json!({}))).unwrap()["devEngines"]["packageManager"]["version"],
            "*"
        );

        let guard_npm = project("npm", &[("package-lock.json", "{}")]);
        let npm = guard_npm.path().to_path_buf();
        let pm = detect(&npm, &json!({}));
        assert_eq!(pm.name, "npm");
        assert_eq!(pm.install(), ("jup", vec!["install"]));
        // An npm-lockfile project names the bundled npm exactly, so jup runs
        // it with no registry request (flake B).
        assert_eq!(
            spec(&pm).unwrap()["devEngines"]["packageManager"]["version"],
            BUNDLED_NPM_VERSION
        );
    }

    #[test]
    fn bun_is_the_default_and_wins_a_mixed_tree() {
        let guard_none = project("none", &[]);
        let none = guard_none.path().to_path_buf();
        let pm = detect(&none, &json!({}));
        assert_eq!((pm.name.as_str(), pm.reason.as_str()), ("bun", "default"));
        assert_eq!(pm.install(), ("bun", vec!["install"]));
        assert!(pm.spec_file().is_none());

        let guard_mixed = project("mixed", &[("bun.lock", ""), ("package-lock.json", "{}")]);
        let mixed = guard_mixed.path().to_path_buf();
        assert_eq!(detect(&mixed, &json!({})).name, "bun");
    }

    #[test]
    fn pnpm_lockfile_versions() {
        assert_eq!(pnpm_range("lockfileVersion: 5.4\n"), "^7");
        assert_eq!(pnpm_range("lockfileVersion: '6.1'\n"), "^8");
        assert_eq!(pnpm_range("lockfileVersion: \"5.3\"\n"), "^6");
        assert_eq!(pnpm_range("lockfileVersion: 5.1\n"), "^5");
        assert_eq!(pnpm_range("garbage"), "*");
    }

    #[test]
    fn only_bundled_specs_seed() {
        let guard_bundled = project("bundled", &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")]);
        let dir = guard_bundled.path().to_path_buf();
        assert_eq!(
            detect(&dir, &json!({})).bundled(),
            Some(("pnpm", BUNDLED_PNPM_VERSION))
        );
        let guard_bundled_npm = project("bundled-npm", &[("package-lock.json", "{}")]);
        let dir = guard_bundled_npm.path().to_path_buf();
        assert_eq!(
            detect(&dir, &json!({})).bundled(),
            Some(("npm", BUNDLED_NPM_VERSION))
        );
        let guard_old_pnpm = project(
            "old-pnpm",
            &[("pnpm-lock.yaml", "lockfileVersion: '6.0'\n")],
        );
        let dir = guard_old_pnpm.path().to_path_buf();
        assert_eq!(detect(&dir, &json!({})).bundled(), None);
        let guard_pinned = project("pinned", &[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")]);
        let dir = guard_pinned.path().to_path_buf();
        assert_eq!(
            detect(&dir, &json!({ "packageManager": "pnpm@9.15.0" })).bundled(),
            None
        );
        let guard_bun = project("bun", &[]);
        let dir = guard_bun.path().to_path_buf();
        assert_eq!(detect(&dir, &json!({})).bundled(), None);
    }
}
