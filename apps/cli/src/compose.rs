//! Engine detection, tenancy resolution (matching runner/lib.sh), and Compose argv builder.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DEFAULT_INSTALL_DIR: &str = "/opt/noite";

/// Explicit `--dir` wins, then non-empty `NOITE_DIR`, then `/opt/noite` for
/// managed host operations. Never defaults to the current directory.
pub fn resolve_install_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Ok(dir) = std::env::var("NOITE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    PathBuf::from(DEFAULT_INSTALL_DIR)
}

/// Host Compose project: `--project` flag (handled by callers), then `PROJECT`
/// env, then `noite`.
pub fn default_project() -> String {
    std::env::var("PROJECT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "noite".into())
}

/// `compose.yaml` may live at the install root or under `docker/` (checkout).
pub fn is_installed(install_dir: &Path) -> bool {
    install_dir.join(".env").is_file() && compose_dir(install_dir).join("compose.yaml").is_file()
}

/// Dry runs still print an argv when no engine is installed; fall back to
/// docker so the planned command is visible.
pub fn engine_for(dry_run: bool) -> Result<Engine, String> {
    if dry_run {
        Ok(detect_engine().unwrap_or(Engine::Docker))
    } else {
        detect_engine()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Docker,
    Podman,
}
impl Engine {
    pub fn bin(self) -> &'static str {
        if self == Self::Docker {
            "docker"
        } else {
            "podman"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tenancy {
    Single,
    Multi,
    Cloud,
}
impl Tenancy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Multi => "multi",
            Self::Cloud => "cloud",
        }
    }
}

pub fn validate_project_name(name: &str) -> Result<(), String> {
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && matches!(b[0], b'a'..=b'z' | b'0'..=b'9')
        && b.iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
    ok.then_some(())
        .ok_or_else(|| format!("invalid project name `{name}`"))
}

pub fn validate_version_tag(tag: &str) -> Result<(), String> {
    let t = tag.strip_prefix('v').unwrap_or(tag);
    let ok = matches!(tag, "latest" | "alpha" | "beta")
        || (!t.is_empty()
            && tag.len() <= 64
            && t.as_bytes()[0].is_ascii_digit()
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')));
    ok.then_some(())
        .ok_or_else(|| format!("invalid version tag `{tag}`"))
}

/// Mirror `apps/runner/src/config.rs` (`is_localhost_domain` / `parse_tenancy`) and `docker/lib.sh`.
pub fn resolve_tenancy(
    explicit: Option<&str>,
    env_map: &BTreeMap<String, String>,
) -> Result<Tenancy, String> {
    let raw = explicit
        .map(str::to_string)
        .or_else(|| std::env::var("NOITE_TENANCY").ok())
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env_map.get("NOITE_TENANCY").cloned())
        .unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "single" => return Ok(Tenancy::Single),
        "multi" => return Ok(Tenancy::Multi),
        "cloud" => return Ok(Tenancy::Cloud),
        "" => {}
        other => return Err(format!("invalid NOITE_TENANCY `{other}`")),
    }
    let base = env_map
        .get("BASE_DOMAIN")
        .map_or("localhost", String::as_str)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    Ok(if base == "localhost" || base.ends_with(".localhost") {
        Tenancy::Single
    } else {
        Tenancy::Multi
    })
}

pub fn detect_engine() -> Result<Engine, String> {
    if let Ok(pref) = std::env::var("NOITE_ENGINE") {
        match pref.trim().to_ascii_lowercase().as_str() {
            "" => {}
            "docker" => return Ok(Engine::Docker),
            "podman" => return Ok(Engine::Podman),
            other => return Err(format!("invalid NOITE_ENGINE `{other}`")),
        }
    }
    for (bin, eng) in [("docker", Engine::Docker), ("podman", Engine::Podman)] {
        let ok = Command::new(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(eng);
        }
    }
    Err("neither `docker` nor `podman` found in PATH".into())
}

pub fn compose_dir(install_dir: &Path) -> PathBuf {
    if install_dir.join("compose.yaml").exists() {
        install_dir.to_path_buf()
    } else {
        install_dir.join("docker")
    }
}

pub fn compose_argv(
    dir: &Path,
    project: &str,
    tenancy: Tenancy,
    sub: &[&str],
) -> Result<Vec<String>, String> {
    validate_project_name(project)?;
    let cdir = compose_dir(dir);
    let mut args = vec!["compose".into(), "-p".into(), project.into()];
    let env_file = dir.join(".env");
    if env_file.exists() {
        args.extend(["--env-file".into(), env_file.to_string_lossy().into()]);
    }
    let push_file = |args: &mut Vec<String>, name: &str| {
        args.extend(["-f".into(), cdir.join(name).to_string_lossy().into()]);
    };
    push_file(&mut args, "compose.yaml");
    if matches!(tenancy, Tenancy::Multi | Tenancy::Cloud) {
        push_file(&mut args, "compose.multi.yaml");
    }
    if cdir.join("compose.tunnel.yaml").exists() {
        push_file(&mut args, "compose.tunnel.yaml");
    }
    args.extend(sub.iter().map(|s| (*s).into()));
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn tenancy_parity_and_env_file_argv() {
        let mut env = BTreeMap::new();
        for (d, exp) in [
            ("localhost", Tenancy::Single),
            ("a.localhost.", Tenancy::Single),
            ("127.0.0.1", Tenancy::Multi),
            ("a.localtest.me:9443", Tenancy::Multi),
            ("a.example.com", Tenancy::Multi),
        ] {
            env.insert("BASE_DOMAIN".into(), d.into());
            assert_eq!(resolve_tenancy(None, &env).unwrap(), exp, "{d}");
        }
        assert_eq!(
            resolve_tenancy(Some("cloud"), &env).unwrap(),
            Tenancy::Cloud
        );
        assert!(
            resolve_tenancy(Some("hosted"), &env).is_err(),
            "hosted is not a tenancy"
        );
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-cmp-{ns}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "BASE_DOMAIN=a.example.com\n").unwrap();
        let argv = compose_argv(&dir, "noite", Tenancy::Multi, &["up", "-d"]).unwrap();
        assert!(argv
            .windows(2)
            .any(|w| w[0] == "--env-file" && w[1].ends_with("/.env")));
        assert!(argv.iter().any(|a| a.ends_with("compose.multi.yaml")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_install_dir_and_installed_detection() {
        let explicit = PathBuf::from("/tmp/explicit-noite-dir");
        assert_eq!(resolve_install_dir(Some(explicit.clone())), explicit);

        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-installed-{ns}"));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_installed(&dir));
        std::fs::write(dir.join(".env"), "BASE_DOMAIN=localhost\n").unwrap();
        assert!(!is_installed(&dir));
        std::fs::write(dir.join("compose.yaml"), "services: {}\n").unwrap();
        assert!(is_installed(&dir));
        assert_eq!(compose_dir(&dir), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
