//! Hosted per-project uids as resolvable names in `/etc/passwd` and
//! `/etc/group`, before any tenant build or fleet starts (stack spec §4.4).
//!
//! The runner assigns tenant uids numerically and `setuid`/`setgid` need no
//! passwd entry. Node does: `os.userInfo()` throws for a uid with no entry,
//! which breaks every Node-based tenant build (VITE/VICE/Astro). The image
//! bakes only the shared build range (`docker/Dockerfile`); the hosted
//! per-project range is operator-configured (`RUNNER_APP_UID_BASE` +
//! `RUNNER_APP_UID_RANGE`) and is materialized here at boot.
//!
//! Entries are synthetic and non-login (`/data/runner`, `/bin/sh`), matching
//! the baked `noite-build-*` shape. Boots are idempotent: an existing uid or
//! gid is never rewritten, duplicated or reordered, so a restart converges.
//! Outside hosted tenancy, or without root (local dev, tests), this is a
//! documented no-op.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::Context;

use crate::config::{Config, APP_UID_MAX_END, APP_UID_MIN};

/// Where the image keeps local identity files.
const PASSWD_PATH: &str = "/etc/passwd";
const GROUP_PATH: &str = "/etc/group";

/// Name prefix for a hosted project uid, mirroring `noite-build-<uid>`.
fn name_for(uid: u32) -> String {
    format!("noite-hosted-{uid}")
}

/// Materialize the configured hosted range at boot. No-op outside hosted
/// tenancy and when not running as root; otherwise a failure refuses the
/// boot (a runner that serves with unresolvable tenant uids would fail every
/// Node build).
pub fn materialize_for_boot(config: &Config) -> anyhow::Result<()> {
    // SAFETY: `geteuid` is a getter with no failure mode.
    let euid = unsafe { libc::geteuid() };
    let added =
        materialize_for_boot_at(config, euid, Path::new(PASSWD_PATH), Path::new(GROUP_PATH))?;
    if added > 0 {
        tracing::info!(
            added,
            base = config.app_uid_base,
            range = config.app_uid_range,
            "materialized hosted project uids in /etc/passwd"
        );
    }
    Ok(())
}

/// [`materialize_for_boot`] with the effective uid and identity files
/// injectable, so tests prove the non-root no-op without touching `/etc`.
fn materialize_for_boot_at(
    config: &Config,
    euid: u32,
    passwd: &Path,
    group: &Path,
) -> anyhow::Result<usize> {
    if !config.tenancy.is_hosted() {
        return Ok(0);
    }
    let base = config.app_uid_base.ok_or_else(|| {
        anyhow::anyhow!(
            "NOITE_TENANCY=hosted needs RUNNER_APP_UID_BASE to make project uids resolvable"
        )
    })?;
    if euid != 0 {
        // Local dev and tests run unprivileged inside their own user; there is
        // no foreign uid to resolve and no right to edit `/etc`.
        tracing::debug!("not root: skipping hosted uid /etc/passwd materialization");
        return Ok(0);
    }
    materialize_range(passwd, group, base, config.app_uid_range).with_context(|| {
        format!(
            "materialize hosted uid range {base}..{} in {passwd:?} and {group:?}",
            base.saturating_add(config.app_uid_range)
        )
    })
}

/// Append a passwd and group entry for every uid in `[base, base + range)`
/// that is missing, leaving every existing line byte-for-byte intact.
/// Returns the number of passwd entries added (group entries mirror them, but
/// an existing passwd line with a missing group line is still completed).
///
/// The range is the one boot validation already allows: `>= APP_UID_MIN`,
/// ending at `<= APP_UID_MAX_END`, so the loop is bounded by config and an
/// absurd or overflowing range is refused rather than iterated.
pub fn materialize_range(passwd: &Path, group: &Path, base: u32, range: u32) -> io::Result<usize> {
    let end = checked_end(base, range)?;
    // Lock both files for the read-then-append window: two boots in the same
    // container must not append the same range twice. The order is always
    // passwd then group, so the pair cannot deadlock.
    let (mut passwd_file, passwd_text) = open_locked(passwd)?;
    let (mut group_file, group_text) = open_locked(group)?;

    let have_uids = ids_in(&passwd_text, 7);
    let have_gids = ids_in(&group_text, 4);
    let mut new_passwd = String::new();
    let mut new_group = String::new();
    let mut added = 0usize;
    for uid in base..end {
        if !have_uids.contains(&uid) {
            use std::fmt::Write as _;
            let _ = writeln!(
                new_passwd,
                "{}:x:{uid}:{uid}::/data/runner:/bin/sh",
                name_for(uid)
            );
            added += 1;
        }
        if !have_gids.contains(&uid) {
            use std::fmt::Write as _;
            let _ = writeln!(new_group, "{}:x:{uid}:", name_for(uid));
        }
    }
    append_lines(&mut passwd_file, &passwd_text, &new_passwd)?;
    append_lines(&mut group_file, &group_text, &new_group)?;
    Ok(added)
}

/// The range bound boot validation enforces, re-checked here because the
/// function is public and an overflowing `base + range` must never loop.
fn checked_end(base: u32, range: u32) -> io::Result<u32> {
    let invalid = |detail: String| io::Error::new(io::ErrorKind::InvalidInput, detail);
    if range == 0 {
        return Err(invalid("hosted uid range is empty".into()));
    }
    let end = base
        .checked_add(range)
        .ok_or_else(|| invalid(format!("hosted uid range {base}+{range} overflows")))?;
    if base < APP_UID_MIN {
        return Err(invalid(format!(
            "hosted uid base {base} is below the reserved floor {APP_UID_MIN}"
        )));
    }
    if end > APP_UID_MAX_END {
        return Err(invalid(format!(
            "hosted uid range {base}..{end} passes the reserved ceiling {APP_UID_MAX_END}"
        )));
    }
    Ok(end)
}

/// Open for reading and appending, then take an exclusive lock so the text we
/// read is the text the append extends.
fn open_locked(path: &Path) -> io::Result<(File, String)> {
    let file = OpenOptions::new().read(true).append(true).open(path)?;
    lock_exclusive(&file)?;
    let mut text = String::new();
    (&file).read_to_string(&mut text)?;
    Ok((file, text))
}

fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `flock` only reads the valid descriptor the `File` keeps open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Append `lines`, adding the separating newline a hand-edited file may lack.
fn append_lines(file: &mut File, existing: &str, lines: &str) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    file.write_all(lines.as_bytes())?;
    file.sync_all()
}

/// Numeric ids in column 3 of complete passwd (7 fields) or group (4 fields)
/// lines. A torn trailing line from a crashed append is not a record: treating
/// it as present would skip the uid forever, so it is ignored (and then
/// terminated by the newline before the complete record is appended).
fn ids_in(text: &str, expected_fields: usize) -> HashSet<u32> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() != expected_fields {
                return None;
            }
            fields[2].trim().parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tenancy;

    fn temp_dir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("noite-hosted-uids-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn hosted_cfg(base: Option<u32>, range: u32) -> Config {
        let mut cfg = crate::config::config_for_tests();
        cfg.tenancy = Tenancy::Hosted;
        cfg.app_uid_base = base;
        cfg.app_uid_range = range;
        cfg
    }

    const BASE: u32 = 300_000;

    #[test]
    fn adds_missing_entries_and_preserves_existing_bytes() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        let original_passwd = concat!(
            "root:x:0:0:root:/root:/bin/bash\n",
            "fleet:x:10020:10020::/data/runner:/bin/sh\n",
            "noite-build-10030:x:10030:10030::/data/runner:/bin/sh\n",
            "noite-hosted-300003:x:300003:300003::/data/runner:/bin/sh\n",
            "real:x:4242:4242::/home/real:/bin/bash\n",
        );
        let original_group = concat!(
            "root:x:0:\n",
            "fleet:x:10020:\n",
            "noite-hosted-300003:x:300003:\n",
        );
        std::fs::write(&passwd, original_passwd).unwrap();
        std::fs::write(&group, original_group).unwrap();

        let added = materialize_range(&passwd, &group, BASE, 4).expect("materialize");
        // 300003 already existed in both files; the other three are new.
        assert_eq!(added, 3);

        let passwd_text = std::fs::read_to_string(&passwd).unwrap();
        let group_text = std::fs::read_to_string(&group).unwrap();
        assert!(
            passwd_text.starts_with(original_passwd),
            "existing passwd bytes must be untouched"
        );
        assert!(
            group_text.starts_with(original_group),
            "existing group bytes must be untouched"
        );
        let expected_passwd = concat!(
            "noite-hosted-300000:x:300000:300000::/data/runner:/bin/sh\n",
            "noite-hosted-300001:x:300001:300001::/data/runner:/bin/sh\n",
            "noite-hosted-300002:x:300002:300002::/data/runner:/bin/sh\n",
        );
        let expected_group = concat!(
            "noite-hosted-300000:x:300000:\n",
            "noite-hosted-300001:x:300001:\n",
            "noite-hosted-300002:x:300002:\n",
        );
        assert!(passwd_text.ends_with(expected_passwd));
        assert!(group_text.ends_with(expected_group));
        assert_eq!(
            passwd_text.matches("noite-hosted-300003:").count(),
            1,
            "present uid is neither duplicated nor rewritten"
        );
        assert_eq!(group_text.matches("noite-hosted-300003:").count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn second_run_is_a_no_op() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        std::fs::write(&group, "root:x:0:\n").unwrap();

        assert_eq!(
            materialize_range(&passwd, &group, BASE, 8).expect("first"),
            8
        );
        let passwd_after = std::fs::read(&passwd).unwrap();
        let group_after = std::fs::read(&group).unwrap();
        assert_eq!(
            materialize_range(&passwd, &group, BASE, 8).expect("second"),
            0
        );
        assert_eq!(std::fs::read(&passwd).unwrap(), passwd_after);
        assert_eq!(std::fs::read(&group).unwrap(), group_after);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn appends_after_a_missing_final_newline() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/bash").unwrap();
        std::fs::write(&group, "root:x:0:").unwrap();

        materialize_range(&passwd, &group, BASE, 1).expect("materialize");
        assert_eq!(
            std::fs::read_to_string(&passwd).unwrap(),
            concat!(
                "root:x:0:0:root:/root:/bin/bash\n",
                "noite-hosted-300000:x:300000:300000::/data/runner:/bin/sh\n",
            )
        );
        assert_eq!(
            std::fs::read_to_string(&group).unwrap(),
            "root:x:0:\nnoite-hosted-300000:x:300000:\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn completes_a_torn_passwd_fragment_instead_of_trusting_it() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        // A crash mid-append left the last passwd record unterminated and
        // short; it is not a usable record, so the uid must still be added.
        let torn = concat!(
            "root:x:0:0:root:/root:/bin/bash\n",
            "noite-hosted-300001:x:300001:",
        );
        std::fs::write(&passwd, torn).unwrap();
        // The group record is complete (4 fields), so it is not re-added;
        // only the missing second uid is appended there.
        std::fs::write(&group, "root:x:0:\nnoite-hosted-300001:x:300001:\n").unwrap();

        let added = materialize_range(&passwd, &group, BASE + 1, 2).expect("materialize");
        assert_eq!(added, 2, "torn fragment does not count as present");
        assert_eq!(
            std::fs::read_to_string(&passwd).unwrap(),
            concat!(
                "root:x:0:0:root:/root:/bin/bash\n",
                "noite-hosted-300001:x:300001:\n",
                "noite-hosted-300001:x:300001:300001::/data/runner:/bin/sh\n",
                "noite-hosted-300002:x:300002:300002::/data/runner:/bin/sh\n",
            )
        );
        let group_text = std::fs::read_to_string(&group).unwrap();
        assert_eq!(
            group_text.matches("noite-hosted-300001:").count(),
            1,
            "the complete group record is not duplicated"
        );
        assert!(group_text.ends_with("noite-hosted-300002:x:300002:\n"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_an_unbounded_range() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "").unwrap();
        std::fs::write(&group, "").unwrap();

        assert!(materialize_range(&passwd, &group, BASE, 0).is_err());
        assert!(materialize_range(&passwd, &group, 100, 4).is_err());
        assert!(materialize_range(&passwd, &group, APP_UID_MAX_END, 1).is_err());
        assert!(materialize_range(&passwd, &group, u32::MAX, 1).is_err());
        assert!(std::fs::read(&passwd).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_root_boot_path_does_not_write() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        std::fs::write(&group, "root:x:0:\n").unwrap();

        let cfg = hosted_cfg(Some(BASE), 4);
        let added =
            materialize_for_boot_at(&cfg, 1000, &passwd, &group).expect("non-root is a no-op");
        assert_eq!(added, 0);
        assert_eq!(
            std::fs::read_to_string(&passwd).unwrap(),
            "root:x:0:0:root:/root:/bin/bash\n"
        );
        assert_eq!(std::fs::read_to_string(&group).unwrap(), "root:x:0:\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn root_boot_path_materializes_the_configured_range() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "").unwrap();
        std::fs::write(&group, "").unwrap();

        let cfg = hosted_cfg(Some(BASE), 3);
        assert_eq!(
            materialize_for_boot_at(&cfg, 0, &passwd, &group).expect("root materializes"),
            3
        );
        assert!(std::fs::read_to_string(&passwd)
            .unwrap()
            .contains("noite-hosted-300002:x:300002:300002::/data/runner:/bin/sh"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_hosted_boot_path_is_a_no_op() {
        let dir = temp_dir();
        let passwd = dir.join("passwd");
        let group = dir.join("group");
        std::fs::write(&passwd, "").unwrap();
        std::fs::write(&group, "").unwrap();

        let mut cfg = hosted_cfg(Some(BASE), 3);
        cfg.tenancy = Tenancy::Multi;
        assert_eq!(
            materialize_for_boot_at(&cfg, 0, &passwd, &group).expect("multi is a no-op"),
            0
        );
        assert!(std::fs::read(&passwd).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
