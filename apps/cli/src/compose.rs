//! Engine detection, tenancy resolution, and validated Compose argv builder.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Docker,
    Podman,
}

impl Engine {
    pub fn bin(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tenancy {
    Single,
    Multi,
}

impl Tenancy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Multi => "multi",
        }
    }
}

pub fn validate_project_name(name: &str) -> Result<(), String> {
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(*c, b'-' | b'_'));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid project name `{name}`"))
    }
}

pub fn validate_version_tag(tag: &str) -> Result<(), String> {
    if matches!(tag, "latest" | "alpha" | "beta") {
        return Ok(());
    }
    let t = tag.strip_prefix('v').unwrap_or(tag);
    let ok = !t.is_empty()
        && tag.len() <= 64
        && t.as_bytes()[0].is_ascii_digit()
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid version tag `{tag}`"))
    }
}

pub fn resolve_tenancy(
    explicit: Option<&str>,
    env_map: &BTreeMap<String, String>,
) -> Result<Tenancy, String> {
    let raw = explicit
        .map(str::to_string)
        .or_else(|| std::env::var("NOITE_TENANCY").ok())
        .or_else(|| env_map.get("NOITE_TENANCY").cloned())
        .unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "single" => return Ok(Tenancy::Single),
        "multi" => return Ok(Tenancy::Multi),
        "" => {}
        other => return Err(format!("invalid NOITE_TENANCY `{other}`")),
    }
    let domain = env_map
        .get("BASE_DOMAIN")
        .map(String::as_str)
        .unwrap_or("localhost")
        .trim()
        .to_ascii_lowercase();
    let host = domain.split(':').next().unwrap_or(&domain);
    let local = host.is_empty()
        || matches!(host, "localhost" | "127.0.0.1" | "::1")
        || host.ends_with(".localhost")
        || host.ends_with(".localtest.me");
    Ok(if local {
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
        if Command::new(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return Ok(eng);
        }
    }
    Err("neither `docker` nor `podman` found in PATH".into())
}

pub fn compose_argv(
    dir: &Path,
    project: &str,
    tenancy: Tenancy,
    sub: &[&str],
) -> Result<Vec<String>, String> {
    validate_project_name(project)?;
    let mut args = vec![
        "compose".into(),
        "-p".into(),
        project.into(),
        "-f".into(),
        dir.join("docker/compose.yaml").to_string_lossy().into(),
    ];
    if tenancy == Tenancy::Multi {
        args.extend([
            "-f".into(),
            dir.join("docker/compose.multi.yaml")
                .to_string_lossy()
                .into(),
        ]);
    }
    args.extend(sub.iter().map(|s| (*s).into()));
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn validates_project_version_tenancy_and_argv() {
        assert!(validate_project_name("noite-prod_1").is_ok());
        assert!(validate_project_name("-p").is_err());
        assert!(validate_version_tag("0.3.0-beta.3").is_ok());
        assert!(validate_version_tag("../bad").is_err());
        let mut env = BTreeMap::new();
        env.insert("BASE_DOMAIN".into(), "noite.localtest.me:9443".into());
        assert_eq!(resolve_tenancy(None, &env).unwrap(), Tenancy::Single);
        env.insert("BASE_DOMAIN".into(), "noite.example.com".into());
        assert_eq!(resolve_tenancy(None, &env).unwrap(), Tenancy::Multi);
        let argv = compose_argv(
            &PathBuf::from("/srv/noite"),
            "noite",
            Tenancy::Multi,
            &["up", "-d"],
        )
        .unwrap();
        assert_eq!(argv[1..3], ["-p", "noite"]);
        assert!(argv.iter().any(|a| a.ends_with("compose.multi.yaml")));
    }
}
