//! Embedded installer and ops scripts, plus root elevation for host installs.
//!
//! `noite` ships as a single binary: `curl -fsSL https://noite.now/run.sh |
//! bash -s install` installs only the binary, and `noite up` / `noite update`
//! drive the embedded `docker/install.sh` and materialise the ops scripts
//! (`doctor.sh`, `backup.sh`, `restore.sh`, `usage.sh`, `uninstall.sh` with
//! their `lib.sh`) under `<install-dir>/ops/`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const INSTALLER_SH: &str = include_str!("../../../docker/install.sh");
pub const LIB_SH: &str = include_str!("../../../docker/lib.sh");
pub const DOCTOR_SH: &str = include_str!("../../../docker/doctor.sh");
pub const BACKUP_SH: &str = include_str!("../../../docker/backup.sh");
pub const RESTORE_SH: &str = include_str!("../../../docker/restore.sh");
pub const USAGE_SH: &str = include_str!("../../../docker/usage.sh");
pub const UNINSTALL_SH: &str = include_str!("../../../docker/uninstall.sh");

pub struct EmbeddedScript {
    pub name: &'static str,
    pub source: &'static str,
}

pub const OPS_SCRIPTS: &[EmbeddedScript] = &[
    EmbeddedScript {
        name: "lib.sh",
        source: LIB_SH,
    },
    EmbeddedScript {
        name: "doctor.sh",
        source: DOCTOR_SH,
    },
    EmbeddedScript {
        name: "backup.sh",
        source: BACKUP_SH,
    },
    EmbeddedScript {
        name: "restore.sh",
        source: RESTORE_SH,
    },
    EmbeddedScript {
        name: "usage.sh",
        source: USAGE_SH,
    },
    EmbeddedScript {
        name: "uninstall.sh",
        source: UNINSTALL_SH,
    },
];

#[cfg(unix)]
extern "C" {
    fn geteuid() -> u32;
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and does not touch memory.
        unsafe { geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Materialise any missing embedded ops script under `<dir>/ops/` with mode
/// 0755. Existing files are never overwritten; a dry run prints what it would
/// write and changes nothing.
pub fn ensure_ops_scripts(dir: &Path, dry_run: bool) -> Result<(), String> {
    let ops_dir = dir.join("ops");
    if dry_run {
        for script in OPS_SCRIPTS {
            let path = ops_dir.join(script.name);
            if !path.exists() {
                println!(
                    "[dry-run] write {} (embedded ops/{}, mode 755)",
                    path.display(),
                    script.name
                );
            }
        }
        return Ok(());
    }
    fs::create_dir_all(&ops_dir).map_err(|e| format!("create {}: {e}", ops_dir.display()))?;
    for script in OPS_SCRIPTS {
        let path = ops_dir.join(script.name);
        if path.exists() {
            continue;
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o755);
            let mut file = opts.open(&path)?;
            file.write_all(script.source.as_bytes())?;
            file.sync_all()
        })();
        match write_result {
            Ok(()) => {
                #[cfg(unix)]
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("chmod {}: {e}", path.display()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(format!("write {}: {error}", path.display()));
            }
        }
    }
    Ok(())
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// Strip a release tag's leading `v` only when it prefixes a version number;
/// channels (`alpha`, `beta`, `latest`) stay untouched.
pub fn strip_version_v(raw: &str) -> &str {
    match raw.strip_prefix('v') {
        Some(rest) if rest.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) => rest,
        _ => raw,
    }
}

/// Build the installer environment overrides for `--version` / `--pre`.
/// `--version` wins over `--pre`; without either the installer defaults apply
/// (following the promoted channel / `main`). `env_get` is kept for callers.
pub fn build_installer_env<F>(
    version: Option<&str>,
    pre_tag: Option<&str>,
    env_get: F,
) -> Result<Vec<(String, String)>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let _ = env_get;
    let mut out = Vec::new();
    if let Some(version) = version {
        out.push(("NOITE_VERSION".into(), strip_version_v(version).to_string()));
        return Ok(out);
    }
    if let Some(tag) = pre_tag {
        let tag = tag.trim();
        if tag.is_empty() {
            return Err("--pre: empty release tag".into());
        }
        out.push(("NOITE_REF".into(), tag.to_string()));
        out.push((
            "NOITE_VERSION".into(),
            tag.trim_start_matches('v').to_string(),
        ));
    }
    Ok(out)
}

/// Resolve the installer `NOITE_VERSION` / `NOITE_REF` overrides, querying
/// GitHub for `--pre` only when not already resolved across a sudo re-exec.
pub fn resolve_installer_env(
    version: Option<&str>,
    pre: bool,
) -> Result<Vec<(String, String)>, String> {
    if version.is_none() && pre {
        let elevated = std::env::var("NOITE_CLI_ELEVATED").ok().as_deref() == Some("1");
        if elevated
            && env_nonempty("NOITE_VERSION").is_some()
            && env_nonempty("NOITE_REF").is_some()
        {
            return Ok(Vec::new());
        }
        let tag =
            crate::http::latest_release_tag("ryuzcorp/noite").map_err(|e| format!("--pre: {e}"))?;
        return build_installer_env(None, Some(&tag), env_nonempty);
    }
    build_installer_env(version, None, env_nonempty)
}

fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@%+=,-".contains(&b));
    if safe {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        if meta.permissions().mode() & 0o111 == 0 {
            continue;
        }
        return Some(candidate);
    }
    None
}

fn process_env_pairs() -> BTreeMap<String, String> {
    // Only installer knobs cross the sudo boundary; grants and deployment
    // tokens (NOITE_GRANT, NOITE_API_KEY, ...) must never appear in sudo argv.
    const INSTALLER_ENV: &[&str] = &[
        "NOITE_DIR",
        "NOITE_DOMAIN",
        "NOITE_VERSION",
        "NOITE_REF",
        "NOITE_ENGINE",
        "NOITE_INGRESS",
        "NOITE_TELEMETRY",
        "NOITE_UPDATE_CHECK",
        "NOITE_SWAP",
        "NOITE_YES",
        "NOITE_CONFIRM",
        "NOITE_TENANCY",
    ];
    let mut map = BTreeMap::new();
    for key in INSTALLER_ENV {
        if let Some(value) = env_nonempty(key) {
            map.insert((*key).to_string(), value);
        }
    }
    for key in ["PROJECT", "COMPOSE_PROJECT_NAME"] {
        if let Some(value) = env_nonempty(key) {
            map.insert(key.to_string(), value);
        }
    }
    map
}

fn root_hint(dir: &Path, original_args: &[String]) -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "noite".into());
    let has_dir_flag = original_args
        .iter()
        .any(|a| a == "--dir" || a.starts_with("--dir="));
    let mut cmd = String::from("sudo ");
    if !has_dir_flag && dir != Path::new(crate::compose::DEFAULT_INSTALL_DIR) {
        cmd.push_str(&format!(
            "env NOITE_DIR={} ",
            shell_quote(&dir.to_string_lossy())
        ));
    }
    cmd.push_str(&shell_quote(&exe));
    for arg in original_args {
        cmd.push(' ');
        cmd.push_str(&shell_quote(arg));
    }
    format!("requires root: run `{cmd}`")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootOutcome {
    /// Already root: caller should do the work.
    Continue,
    /// Re-exec through sudo ran and succeeded; caller should return.
    Replaced,
}

/// Ensure the current process is root. When interactive with `sudo` on PATH,
/// re-exec the same binary and arguments through `sudo env` preserving the
/// `NOITE_*` plus `PROJECT`/`COMPOSE_PROJECT_NAME` environment.
pub fn ensure_root(
    dir: &Path,
    overrides: &[(String, String)],
    original_args: &[String],
) -> Result<RootOutcome, (u8, String)> {
    if is_root() {
        return Ok(RootOutcome::Continue);
    }
    if std::env::var("NOITE_CLI_ELEVATED").ok().as_deref() == Some("1") {
        return Err((1, root_hint(dir, original_args)));
    }
    let exe =
        std::env::current_exe().map_err(|e| (1, format!("resolve current executable: {e}")))?;
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive && find_in_path("sudo").is_some() {
        let mut env = process_env_pairs();
        for (key, value) in overrides {
            env.insert(key.clone(), value.clone());
        }
        env.insert("NOITE_DIR".into(), dir.to_string_lossy().into_owned());
        env.insert("NOITE_CLI_ELEVATED".into(), "1".into());
        let mut cmd = Command::new("sudo");
        cmd.arg("env");
        for (key, value) in &env {
            cmd.arg(format!("{key}={value}"));
        }
        cmd.arg(&exe);
        cmd.args(original_args);
        let status = cmd
            .status()
            .map_err(|e| (1, format!("failed to run sudo: {e}")))?;
        if status.success() {
            return Ok(RootOutcome::Replaced);
        }
        let code = status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(1);
        return Err((code, String::new()));
    }
    Err((1, root_hint(dir, original_args)))
}

/// Run the embedded `docker/install.sh` with inherited stdio/terminal.
pub fn run_embedded_installer(
    dir: &Path,
    overrides: &[(String, String)],
    yes: bool,
) -> Result<(), (u8, String)> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(INSTALLER_SH).arg("install.sh");
    if yes {
        cmd.arg("--yes");
    }
    cmd.env("NOITE_DIR", dir);
    for (key, value) in overrides {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = cmd
        .status()
        .map_err(|e| (1, format!("failed to run embedded installer: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        let code = status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(1);
        Err((code, String::new()))
    }
}

pub fn print_dry_run_installer(dir: &Path, overrides: &[(String, String)], yes: bool) {
    let mut vars = BTreeMap::new();
    for (key, value) in overrides {
        if key != "NOITE_DIR" {
            vars.insert(key.clone(), value.clone());
        }
    }
    let mut line = format!(
        "[dry-run] NOITE_DIR={} ",
        shell_quote(&dir.to_string_lossy())
    );
    for (key, value) in vars {
        line.push_str(&format!("{key}={} ", shell_quote(&value)));
    }
    line.push_str("bash -c <embedded docker/install.sh> install.sh");
    if yes {
        line.push_str(" --yes");
    }
    println!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-{tag}-{ns}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn version_and_pre_env_resolution() {
        assert_eq!(
            build_installer_env(Some("0.3.0-beta.3"), None, |_| None).unwrap(),
            vec![("NOITE_VERSION".to_string(), "0.3.0-beta.3".to_string())]
        );
        assert_eq!(
            build_installer_env(Some("v0.3.0-beta.3"), None, |_| None).unwrap(),
            vec![("NOITE_VERSION".to_string(), "0.3.0-beta.3".to_string())]
        );
        assert_eq!(
            build_installer_env(Some("alpha"), None, |_| None).unwrap(),
            vec![("NOITE_VERSION".to_string(), "alpha".to_string())]
        );
        assert_eq!(
            build_installer_env(None, Some("v0.3.0-beta.13"), |_| None).unwrap(),
            vec![
                ("NOITE_REF".to_string(), "v0.3.0-beta.13".to_string()),
                ("NOITE_VERSION".to_string(), "0.3.0-beta.13".to_string()),
            ]
        );
        // --version wins over --pre.
        assert_eq!(
            build_installer_env(Some("0.3.0"), Some("v0.4.0"), |_| None).unwrap(),
            vec![("NOITE_VERSION".to_string(), "0.3.0".to_string())]
        );
        // No explicit choice leaves the installer channel defaults in force.
        assert!(build_installer_env(None, None, |_| None)
            .unwrap()
            .is_empty());
        assert!(build_installer_env(None, None, |key| match key {
            "NOITE_VERSION" => Some("alpha".into()),
            "NOITE_REF" => Some("main".into()),
            _ => None,
        })
        .unwrap()
        .is_empty());
    }

    #[test]
    fn ops_scripts_materialize_missing_and_never_overwrite() {
        let dir = temp_dir("ops");
        ensure_ops_scripts(&dir, false).unwrap();
        let ops = dir.join("ops");
        let lib = ops.join("lib.sh");
        assert_eq!(fs::read_to_string(&lib).unwrap(), LIB_SH);
        let doctor = ops.join("doctor.sh");
        assert_eq!(fs::read_to_string(&doctor).unwrap(), DOCTOR_SH);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&doctor).unwrap().permissions().mode() & 0o777,
            0o755
        );

        fs::write(&doctor, "custom doctor\n").unwrap();
        fs::remove_file(&lib).unwrap();
        ensure_ops_scripts(&dir, false).unwrap();
        assert_eq!(fs::read_to_string(&doctor).unwrap(), "custom doctor\n");
        assert_eq!(fs::read_to_string(&lib).unwrap(), LIB_SH);

        // Dry run creates nothing.
        let dry = temp_dir("ops-dry");
        ensure_ops_scripts(&dry, true).unwrap();
        assert!(!dry.join("ops").exists());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dry);
    }

    #[test]
    fn root_hint_is_an_exact_sudo_command() {
        let hint = root_hint(
            Path::new(crate::compose::DEFAULT_INSTALL_DIR),
            &["up".into()],
        );
        assert!(hint.starts_with("requires root: run `sudo "), "{hint}");
        assert!(hint.ends_with(" up`"), "{hint}");
        let custom = root_hint(Path::new("/tmp/noite dir"), &["up".into()]);
        assert!(custom.contains("NOITE_DIR='/tmp/noite dir'"), "{custom}");
    }
}
