//! Mandatory egress fence for Replay fleets (stack spec §7.2).
//!
//! Replay runs user code at two revisions against synthetic fixtures. If
//! the host cannot block non-loopback outbound traffic from a side fleet,
//! the run must not start: a replayed Worker with a live network can exfiltrate,
//! charge, or corrupt through real webhooks, Stripe, or Resend. This module
//! owns that fail-closed gate and nothing else:
//!
//! - [`select_kind`] is the pure probe policy: `nft` packet filtering wins
//!   when present and an unshared network namespace is reported as the
//!   probe fallback. The replay provisioner only installs nftables
//!   (`crate::replay::nft_egress`) and refuses a netns receipt. Neither available
//!   is an explicit [`EgressError::NoFenceAvailable`] refusal — never a
//!   silent downgrade to unfenced execution.
//! - [`check_host_capability`] probes the real host without side effects
//!   (file checks only, no `nft` rules installed, no namespaces created).
//! - The [`FenceReceipt`] the probe returns travels with the run: the
//!   executor records which fence each side ran behind, and a side that
//!   cannot produce one never provisions.
//!
//! This module is only the host capability probe and the pure kind policy.
//! The real per-side fence is installed by the provisioner in
//! [`crate::replay::side_provisioner`] through
//! [`crate::replay::nft_egress`]: a dedicated `inet noite_replay` nftables
//! table keyed by the side's cgroup v2 id that accepts only loopback, the
//! configured object store, and DNS to the configured nameservers, and drops
//! everything else. Provisioning requires a cgroup leaf and a successful
//! `nft` install in every tenancy — only [`FenceKind::Nftables`] receipts
//! are accepted; a netns receipt is never recorded as an installed fence.
//! Enforcement is verified from inside the provisioned side's cgroup (a
//! spawned probe child dials a public canary), not only from the runner:
//! any outbound success or probe failure aborts provisioning as
//! [`super::run::SideError`] with stage `egress-fence`.

use std::fmt::Write as _;

/// Which fence a side fleet runs behind. Ordered by preference: the
/// executor takes the first available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceKind {
    /// Host `nftables`: drop all non-loopback egress for the side's cgroup.
    Nftables,
    /// Unshared network namespace: the side has loopback only, no veth.
    Netns,
}

impl FenceKind {
    /// Stable wire name recorded on the run row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nftables => "nftables",
            Self::Netns => "netns",
        }
    }

    /// Parse a stored wire name. Unknown names are refused, never defaulted.
    #[cfg(test)]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "nftables" => Some(Self::Nftables),
            "netns" => Some(Self::Netns),
            _ => None,
        }
    }
}

/// Proof a side ran behind a fence: which kind plus one short,
/// application-data-free detail line (binary path, kernel flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceReceipt {
    pub kind: FenceKind,
    pub detail: String,
}

/// Why a Replay run was refused before any fleet work.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EgressError {
    /// No fence primitive on this host. Carries what was checked so the
    /// operator knows whether to install `nftables` or enable unprivileged
    /// user namespaces — never a bypass.
    #[error("no egress fence available (checked nft binary at {nft_path}, unprivileged_userns_clone={userns}): install nftables or enable user namespaces, refusing unfenced replay")]
    NoFenceAvailable { nft_path: String, userns: String },
}

/// Pure policy: prefer `nftables`, accept a netns fallback, refuse when
/// neither exists. The executor never downgrades to unfenced execution.
pub fn select_kind(nft_available: bool, netns_available: bool) -> Result<FenceKind, EgressError> {
    if nft_available {
        Ok(FenceKind::Nftables)
    } else if netns_available {
        Ok(FenceKind::Netns)
    } else {
        Err(EgressError::NoFenceAvailable {
            nft_path: String::new(),
            userns: String::new(),
        })
    }
}

/// Probe the real host without side effects: a `PATH` scan for the `nft`
/// binary (never executed here) and the unprivileged-userns knob plus euid
/// for the netns fallback (no namespace is created by probing).
pub fn check_host_capability() -> Result<FenceReceipt, EgressError> {
    let nft_path = find_nft();
    let userns = read_userns_clone();
    let netns_available = userns.as_deref() == Some("1") || is_root();
    match select_kind(nft_path.is_some(), netns_available) {
        Ok(FenceKind::Nftables) => {
            let path = nft_path.expect("selected nftables without a binary");
            let mut detail = String::from("nft=");
            detail.push_str(&path);
            Ok(FenceReceipt {
                kind: FenceKind::Nftables,
                detail,
            })
        }
        Ok(FenceKind::Netns) => {
            let mut detail = String::from("unprivileged_userns_clone=");
            detail.push_str(userns.as_deref().unwrap_or("unknown"));
            if is_root() {
                let _ = write!(detail, " euid=0");
            }
            Ok(FenceReceipt {
                kind: FenceKind::Netns,
                detail,
            })
        }
        Err(_) => Err(EgressError::NoFenceAvailable {
            nft_path: nft_path.unwrap_or_default(),
            userns: userns.unwrap_or_default(),
        }),
    }
}

/// `PATH` scan for an executable `nft` binary. Returns the first hit.
fn find_nft() -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join("nft");
        if is_executable_file(&candidate) {
            return candidate.to_str().map(str::to_string);
        }
    }
    // Fixed fallback locations when `PATH` is minimal (cron, containers).
    for fixed in ["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft"] {
        if is_executable_file(std::path::Path::new(fixed)) {
            return Some(fixed.to_string());
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.is_file()
        && path
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// The `kernel.unprivileged_userns_clone` knob, when the proc file exists.
fn read_userns_clone() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|trimmed| !trimmed.is_empty())
}

#[cfg(unix)]
fn is_root() -> bool {
    libc_euid() == 0
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

#[cfg(unix)]
fn libc_euid() -> u32 {
    // SAFETY: `geteuid` is an async-signal-safe getter with no failure
    // mode; no invariants to uphold across the call.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_nft_over_netns() {
        assert_eq!(
            select_kind(true, true),
            Ok(FenceKind::Nftables),
            "nftables wins when both exist"
        );
    }

    #[test]
    fn falls_back_to_netns() {
        assert_eq!(
            select_kind(false, true),
            Ok(FenceKind::Netns),
            "netns carries the run when nft is missing"
        );
    }

    #[test]
    fn refuses_without_any_fence() {
        let err = select_kind(false, false).expect_err("no fence must refuse");
        assert!(
            matches!(err, EgressError::NoFenceAvailable { .. }),
            "refusal names the missing capability, got {err:?}"
        );
    }

    #[test]
    fn wire_names_round_trip() {
        for kind in [FenceKind::Nftables, FenceKind::Netns] {
            assert_eq!(FenceKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(FenceKind::parse("iptables"), None);
        assert_eq!(FenceKind::parse(""), None);
    }

    #[test]
    fn host_probe_agrees_with_pure_policy() {
        // The probe may succeed or refuse depending on the machine, but it
        // must never report a fence the pure policy would refuse.
        match check_host_capability() {
            Ok(receipt) => assert!(
                !receipt.detail.is_empty(),
                "a granted receipt says how it was fenced"
            ),
            Err(EgressError::NoFenceAvailable { .. }) => {}
        }
    }
}
