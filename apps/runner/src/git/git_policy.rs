//! Push-request parsing + per-role push policy (walgit-inspired).
//!
//! The runner shells out to `git receive-pack` for the actual pack work, but
//! it parses the request head itself first so policy can reject a push before
//! git mutates anything:
//! - `admin` may do anything (force-push, delete, move tags).
//! - `push` may create refs and fast-forward-update them; deletes and
//!   non-fast-forward updates are denied with the naming rule.
//!   Anything else is denied. A body we cannot parse fails open (warn + let git
//!   decide) — git itself re-validates old OIDs, so parsing is policy-only.

/// All-zero OID: ref deletion (`new`) or ref creation (`old`).
pub fn is_zero_oid(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'0')
}

/// One `<old> <new> <ref>` command from a receive-pack request.
pub struct PushCommand {
    pub old: String,
    pub new: String,
    pub refname: String,
}

/// Parse receive-pack command pkt-lines from a stateless-rpc body.
///
/// Reads `<old> <new> <ref>[\0caps]` lines until the flush packet; the pack
/// bytes that follow are left untouched. Errors on malformed input — callers
/// fail open (git is the final validator).
pub fn parse_receive_commands(body: &[u8]) -> anyhow::Result<Vec<PushCommand>> {
    let mut cmds = Vec::new();
    let mut i = 0;
    while i + 4 <= body.len() {
        let len_hex = std::str::from_utf8(&body[i..i + 4])
            .map_err(|_| anyhow::anyhow!("receive-pack: pkt length not utf8"))?;
        let len = usize::from_str_radix(len_hex.trim(), 16)
            .map_err(|_| anyhow::anyhow!("receive-pack: bad pkt length {len_hex:?}"))?;
        if len == 0 {
            break; // flush: commands done, pack bytes follow
        }
        if len < 4 || i + len > body.len() {
            anyhow::bail!("receive-pack: pkt length {len} out of bounds");
        }
        let payload = &body[i + 4..i + len];
        i += len;
        let line = payload.strip_suffix(b"\n").unwrap_or(payload);
        let cmd_part = match line.iter().position(|&c| c == 0) {
            Some(nul) => &line[..nul], // first line carries NUL + caps
            None => line,
        };
        let text = std::str::from_utf8(cmd_part)
            .map_err(|_| anyhow::anyhow!("receive-pack: command not utf8"))?;
        let mut parts = text.splitn(3, ' ');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(old), Some(new), Some(name)) if !name.is_empty() => {
                cmds.push(PushCommand {
                    old: old.to_string(),
                    new: new.to_string(),
                    refname: name.to_string(),
                });
            }
            _ => anyhow::bail!("receive-pack: malformed command line"),
        }
    }
    Ok(cmds)
}

/// Ref-namespace rules for the git protocol: Noite's own authz, evaluated
/// before a push is forwarded to the platform node. The retired preview
/// namespace stays closed to every role, the draft namespace moves only
/// through the commits API, and a branch literally named `refs/…` would
/// shadow the reserved namespaces. Below admin, the protocol stays inside
/// `refs/heads/*` and `refs/tags/*`. Fast-forward and delete rules are NOT
/// here — the platform node enforces those per the push-policy header.
/// `None` allows.
pub fn protocol_namespace_refusal(cmds: &[PushCommand], is_admin: bool) -> Option<String> {
    // The retired preview namespace stays closed to every role: nothing tracks
    // it any more, and a write there would reintroduce refs the storage layer
    // no longer snapshots.
    if cmds.iter().any(|cmd| {
        cmd.refname
            .starts_with(crate::git::git_http::PREVIEW_REF_PREFIX)
    }) {
        return Some("rule push-policy: refs/previews/* is retired and may not be written".into());
    }
    // The draft namespace moves only through the commits API
    // (compare-and-swap, idempotency, audit): a git-protocol write would
    // bypass all three, so every role is refused, admins included.
    if cmds.iter().any(|cmd| {
        cmd.refname
            .starts_with(crate::git::git_http::DRAFT_REF_PREFIX)
    }) {
        return Some(
            "rule push-policy: refs/drafts/* moves only through the /api/v1 commits API".into(),
        );
    }
    // The runner-owned hidden namespace (build pins, upload staging): only
    // server-side code writes here through the operator token, never a user
    // grant — every role is refused, admins included. Drafts are refused
    // by the rule above.
    if cmds
        .iter()
        .any(|cmd| cmd.refname.starts_with("refs/noite/"))
    {
        return Some("rule push-policy: refs/noite/* is runner-owned and may not be pushed".into());
    }
    // A branch literally named `refs/…` would land as `refs/heads/refs/…`,
    // shadowing the reserved namespaces the rule above protects: no role may
    // push one (branch create and the web commit refuse them the same way).
    if cmds
        .iter()
        .any(|cmd| cmd.refname.starts_with("refs/heads/refs/"))
    {
        return Some("rule push-policy: a branch name may not start with refs/".into());
    }
    if !is_admin {
        if let Some(cmd) = cmds.iter().find(|cmd| {
            !(cmd.refname.starts_with("refs/heads/") || cmd.refname.starts_with("refs/tags/"))
        }) {
            return Some(format!(
                "rule push-policy: 'push' may only update refs/heads/* and refs/tags/* (got {})",
                cmd.refname
            ));
        }
    }
    None
}

/// Non-create, non-delete updates: (refname, old, new). The outage gate
/// reads these to constrain non-admin pushes to `local/*` refs.
pub fn updates_needing_ff(cmds: &[PushCommand]) -> Vec<(&str, &str, &str)> {
    cmds.iter()
        .filter(|c| !is_zero_oid(&c.old) && !is_zero_oid(&c.new))
        .map(|c| (c.refname.as_str(), c.old.as_str(), c.new.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(payload: &[u8]) -> Vec<u8> {
        let total = payload.len() + 4;
        let mut out = format!("{total:04x}").into_bytes();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_commands_with_caps_and_flush() {
        let old = "a".repeat(40);
        let new = "b".repeat(40);
        let mut body =
            pkt(format!("{old} {new} refs/heads/main\0report-status side-band-64k\n").as_bytes());
        body.extend_from_slice(&pkt(format!(
            "{} {} refs/heads/other\n",
            "c".repeat(40),
            "d".repeat(40)
        )
        .as_bytes()));
        body.extend_from_slice(b"0000");
        body.extend_from_slice(b"PACKExtraBytesIgnored");
        let Ok(cmds) = parse_receive_commands(&body) else {
            panic!("test body must parse");
        };
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].refname, "refs/heads/main");
        assert_eq!(cmds[0].old, old);
        assert_eq!(cmds[1].refname, "refs/heads/other");
    }

    #[test]
    fn rejects_malformed_command() {
        let body = pkt(b"not-a-command\n");
        assert!(parse_receive_commands(&body).is_err());
    }

    #[test]
    fn namespaces_allow_heads_and_tags_creates() {
        let cmds = vec![
            PushCommand {
                old: "a".repeat(40),
                new: "b".repeat(40),
                refname: "refs/heads/main".into(),
            },
            PushCommand {
                old: "0".repeat(40),
                new: "b".repeat(40),
                refname: "refs/tags/v1".into(),
            },
        ];
        assert_eq!(protocol_namespace_refusal(&cmds, false), None);
        assert_eq!(protocol_namespace_refusal(&cmds, true), None);
    }

    #[test]
    fn namespaces_deny_the_runner_owned_noite_namespace_to_every_role() {
        for refname in ["refs/noite/builds/pin-1", "refs/noite/uploads/deadbeef"] {
            let cmds = vec![PushCommand {
                old: "0".repeat(40),
                new: "b".repeat(40),
                refname: refname.into(),
            }];
            for is_admin in [false, true] {
                match protocol_namespace_refusal(&cmds, is_admin) {
                    Some(msg) => assert!(msg.contains("runner-owned"), "{msg}"),
                    None => panic!("{refname} allowed for admin={is_admin}"),
                }
            }
        }
    }

    #[test]
    fn namespaces_deny_the_retired_preview_namespace() {
        let cmds = vec![PushCommand {
            old: "0".repeat(40),
            new: "b".repeat(40),
            refname: "refs/previews/user/feat".into(),
        }];
        for is_admin in [false, true] {
            match protocol_namespace_refusal(&cmds, is_admin) {
                Some(msg) => assert!(msg.contains("retired"), "{msg}"),
                None => panic!("preview ref allowed for admin={is_admin}"),
            }
        }
    }

    #[test]
    fn namespaces_deny_a_refs_shaped_branch_name() {
        // A branch literally named `refs/…` would land as
        // `refs/heads/refs/…`: no role may push one.
        let cmds = vec![PushCommand {
            old: "0".repeat(40),
            new: "b".repeat(40),
            refname: "refs/heads/refs/previews/x".into(),
        }];
        for is_admin in [false, true] {
            match protocol_namespace_refusal(&cmds, is_admin) {
                Some(msg) => assert!(msg.contains("refs/"), "{msg}"),
                None => panic!("refs-shaped branch allowed for admin={is_admin}"),
            }
        }
    }

    #[test]
    fn namespaces_keep_push_inside_heads_and_tags() {
        let cmds = vec![PushCommand {
            old: "a".repeat(40),
            new: "b".repeat(40),
            refname: "refs/notes/review".into(),
        }];
        match protocol_namespace_refusal(&cmds, false) {
            Some(msg) => assert!(msg.contains("refs/heads"), "{msg}"),
            None => panic!("notes ref allowed for push"),
        }
        assert_eq!(protocol_namespace_refusal(&cmds, true), None);
    }

    #[test]
    fn ff_filter_skips_creates_and_deletes() {
        let cmds = vec![
            PushCommand {
                old: "0".repeat(40),
                new: "b".repeat(40),
                refname: "refs/heads/new".into(),
            },
            PushCommand {
                old: "a".repeat(40),
                new: "b".repeat(40),
                refname: "refs/heads/main".into(),
            },
            PushCommand {
                old: "a".repeat(40),
                new: "0".repeat(40),
                refname: "refs/heads/gone".into(),
            },
        ];
        let ff = updates_needing_ff(&cmds);
        assert_eq!(ff.len(), 1);
        assert_eq!(ff[0].0, "refs/heads/main");
    }
}
