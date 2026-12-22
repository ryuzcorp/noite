//! Farol project sandbox policy and container engine selection.
use std::env;

use super::common::*;
/// The container engine behind the sandbox plane (stack spec §14): Docker or
/// rootful Podman. Selected by `NOITE_ENGINE` (`docker`/`podman`,
/// case-insensitive); unset or blank stays Docker. Anything else records a
/// boot problem naming the var instead of guessing — the socket path and
/// `/ready` both follow this value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContainerEngine {
    #[default]
    Docker,
    Podman,
}

impl ContainerEngine {
    /// Render for `/ready` (`sandbox.engineName`) and logs: lowercase.
    pub fn as_str(self) -> &'static str {
        match self {
            ContainerEngine::Docker => "docker",
            ContainerEngine::Podman => "podman",
        }
    }

    /// Parse `NOITE_ENGINE`: `Ok` for unset/blank/`docker`/`podman`,
    /// `Err` naming the var otherwise.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).map(|v| v.to_ascii_lowercase()) {
            None => Ok(ContainerEngine::Docker),
            Some(v) if v.is_empty() || v == "docker" => Ok(ContainerEngine::Docker),
            Some(v) if v == "podman" => Ok(ContainerEngine::Podman),
            Some(v) => Err(format!(
                "NOITE_ENGINE={v:?}: want `docker` or `podman` (unset stays docker)"
            )),
        }
    }
}
/// Instance policy for Farol project sandboxes (stack spec §8.2): quotas and
/// reclamation for the opt-in container workspaces in `crate::sandbox::sandbox_mgr`.
/// Disabled by default (`NOITE_FAROL_SANDBOX_ENABLE`): opening a workspace
/// additionally needs the project's opt-in row and an explicit
/// `project:sandbox` grant. Unrelated to the Void in-fleet `getSandbox()`
/// plane (`void_sandbox_*` on [`Config`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Instance kill-switch. `false` (the default) refuses every open, exec,
    /// port grant, and file operation even for opted-in projects.
    pub enabled: bool,
    /// Live sandboxes one project may hold at once.
    pub max_per_project: u32,
    /// Live sandboxes the whole install may hold at once.
    pub max_total: u32,
    /// Seconds without exec/port/file activity before a live sandbox is
    /// reclaimed.
    pub idle_timeout_s: u64,
    /// Default lifetime of one sandbox since open; the open call may ask
    /// for less, never more than `max_lifetime_s`.
    pub ttl_s: u64,
    /// Absolute ceiling for any sandbox lifetime since open.
    pub max_lifetime_s: u64,
    /// Digest-pinned images a sandbox may start from
    /// (`name@sha256:<64 hex>`). Empty allows nothing: fail-closed.
    pub allowed_images: Vec<String>,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_per_project: 2,
            max_total: 4,
            idle_timeout_s: 1800,
            ttl_s: 86_400,
            max_lifetime_s: 604_800,
            allowed_images: Vec::new(),
        }
    }
}

impl SandboxPolicy {
    /// `true` when `image` is digest-pinned (`name@sha256:<64 hex>`) and on
    /// the allowlist. An empty allowlist allows nothing.
    pub fn image_allowed(&self, image: &str) -> bool {
        let image = image.trim();
        match image.split_once("@sha256:") {
            Some((_, digest)) => {
                digest.len() == 64
                    && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    && self.allowed_images.iter().any(|a| a.trim() == image)
            }
            None => false,
        }
    }

    pub(crate) fn from_env(problems: &mut Vec<String>) -> Self {
        let mut policy = Self::default();
        policy.enabled = env_flag("NOITE_FAROL_SANDBOX_ENABLE", problems);
        policy.max_per_project = env_num(
            "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT",
            policy.max_per_project,
            "a non-negative integer",
            problems,
        );
        policy.max_total = env_num(
            "NOITE_FAROL_SANDBOX_MAX_TOTAL",
            policy.max_total,
            "a non-negative integer",
            problems,
        );
        policy.idle_timeout_s = env_num(
            "NOITE_FAROL_SANDBOX_IDLE_S",
            policy.idle_timeout_s,
            "a non-negative integer",
            problems,
        );
        policy.ttl_s = env_num(
            "NOITE_FAROL_SANDBOX_TTL_S",
            policy.ttl_s,
            "a non-negative integer",
            problems,
        );
        policy.max_lifetime_s = env_num(
            "NOITE_FAROL_SANDBOX_MAX_LIFETIME_S",
            policy.max_lifetime_s,
            "a non-negative integer",
            problems,
        );
        let raw = env::var("NOITE_FAROL_SANDBOX_IMAGES").unwrap_or_default();
        for image in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match image.split_once("@sha256:") {
                Some((_, digest))
                    if digest.len() == 64
                        && digest.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    policy.allowed_images.push(image.to_string());
                }
                _ => problems.push(format!(
                    "NOITE_FAROL_SANDBOX_IMAGES entries must be `name@sha256:<64 hex>`, got {image:?}"
                )),
            }
        }
        policy
    }
}

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use crate::config::Config;
    /// The sandbox section defaults: cap 4, the image bundle path — and a
    /// configured cap parses, `0` included (admits nothing). Malformed
    /// refuses the boot naming the var.
    #[test]
    fn void_sandbox_config_defaults_and_validates() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset sandbox section must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 4);
            assert_eq!(cfg.void_sandbox_bundle_dir, "/opt/noite/void-sandbox");
        });
        with_env(
            &[
                ("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "8"),
                ("VOID_SANDBOX_BUNDLE_DIR", "/tmp/sb-dist"),
            ],
            || {
                let cfg = Config::from_env().expect("set sandbox section must boot");
                assert_eq!(cfg.void_sandbox_max_concurrent, 8);
                assert_eq!(cfg.void_sandbox_bundle_dir, "/tmp/sb-dist");
            },
        );
        with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "0")], || {
            let cfg = Config::from_env().expect("zero cap must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 0);
        });
        with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "  ")], || {
            let cfg = Config::from_env().expect("blank cap must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 4);
        });
        for bad in ["four", "-1", "4x"] {
            with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", bad)], || {
                let err = format!("{:#}", Config::from_env().unwrap_err());
                assert!(
                    err.contains("NOITE_VOID_SANDBOX_MAX_CONCURRENT"),
                    "{}: {}",
                    bad,
                    err
                );
            });
        }
    }

    /// The Farol policy refuses to boot on shared tenancies: project
    /// sandbox exec still runs as the runner, so multi and cloud must not
    /// enable it. Single boots with the same policy.
    #[test]
    fn farol_policy_refuses_shared_tenancies() {
        let enabled = [
            ("NOITE_FAROL_SANDBOX_ENABLE", "1"),
            (
                "NOITE_FAROL_SANDBOX_IMAGES",
                "registry/img@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        ];
        for tenancy in ["multi", "cloud"] {
            let vars: Vec<(&str, &str)> = enabled
                .iter()
                .copied()
                .chain([("NOITE_TENANCY", tenancy)])
                .collect();
            with_env(&vars, || {
                let err = format!("{:#}", Config::from_env().unwrap_err());
                assert!(
                    err.contains("NOITE_FAROL_SANDBOX_ENABLE") && err.contains("NOITE_TENANCY"),
                    "{tenancy}: {err}"
                );
            });
        }
        with_env(&enabled, || {
            Config::from_env().expect("single keeps the same policy");
        });
    }
}
