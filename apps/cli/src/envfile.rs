//! Safe `.env` reader/writer with shell/make injection refusal and atomic 0600 perms.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const FORBIDDEN_CHARS: &[u8] = b"\n\r\0$`'\"\\;#&|<>() \t";

pub fn validate_env_value(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("invalid .env key `{key}`"));
    }
    if value
        .bytes()
        .any(|b| FORBIDDEN_CHARS.contains(&b) || b < 0x20 || b == 0x7f)
    {
        return Err(format!(
            "refusing .env value for `{key}`: shell/make metacharacters forbidden"
        ));
    }
    Ok(())
}

pub fn validate_domain(raw: &str) -> Result<String, String> {
    let d = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if d == "localhost" {
        return Ok(d);
    }
    let labels: Vec<&str> = d.split('.').collect();
    let ok = labels.len() >= 2
        && d.len() <= 253
        && labels.iter().all(|l| {
            let b = l.as_bytes();
            !b.is_empty()
                && b.len() <= 63
                && b[0].is_ascii_alphanumeric()
                && b[b.len() - 1].is_ascii_alphanumeric()
                && b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        });
    ok.then_some(d)
        .ok_or_else(|| format!("invalid --domain `{raw}`"))
}

pub fn read_env_file(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    if !path.exists() {
        return Ok(map);
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    for raw in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let line = raw.strip_prefix("export ").map_or(raw, str::trim_start);
        if let Some((k, v)) = line.split_once('=') {
            if !k.trim().is_empty() {
                map.insert(k.trim().into(), v.trim().trim_matches(['"', '\'']).into());
            }
        }
    }
    Ok(map)
}

pub fn upsert_env_file(path: &Path, updates: &[(&str, &str)]) -> Result<(), String> {
    for (k, v) in updates {
        validate_env_value(k, v)?;
    }
    let existing = if path.exists() {
        fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?
    } else {
        String::new()
    };
    let mut pending: BTreeMap<&str, &str> = updates.iter().copied().collect();
    let mut lines: Vec<String> = Vec::new();
    for raw in existing.lines() {
        let t = raw.trim().strip_prefix("export ").unwrap_or(raw.trim());
        if let Some((k, _)) = t.split_once('=') {
            let key = k.trim();
            if updates.iter().any(|(uk, _)| *uk == key) {
                if let Some(val) = pending.remove(key) {
                    lines.push(format!("{key}={val}"));
                }
                continue;
            }
        }
        lines.push(raw.into());
    }
    lines.extend(pending.into_iter().map(|(k, v)| format!("{k}={v}")));
    let body = format!("{}\n", lines.join("\n"));

    let mut rand = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut rand))
        .map_err(|e| format!("entropy: {e}"))?;
    let suffix: String = rand.iter().map(|b| format!("{b:02x}")).collect();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".noite-env-{suffix}"));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(&tmp)
        .and_then(|mut fh| fh.write_all(body.as_bytes()).and_then(|()| fh.sync_all()))
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))?;
    let _ = fs::File::open(parent).and_then(|df| df.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn refuses_shell_make_injection_collapses_dups_and_sets_0600() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-env-{ns}"));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".env");
        for bad in [
            "a.com\nEVIL=1",
            "x.com$(touch /tmp/p)",
            "a`id`b",
            "a;b",
            "a b",
            "\"x\"",
        ] {
            assert!(upsert_env_file(&p, &[("BASE_DOMAIN", bad)]).is_err());
            assert!(validate_domain(bad).is_err());
        }
        assert_eq!(validate_domain("LocalHost.").unwrap(), "localhost");
        assert_eq!(
            validate_domain("App.Example.COM").unwrap(),
            "app.example.com"
        );
        fs::write(&p, "NOITE_IMAGE=old1\nNOITE_IMAGE=old2\n").unwrap();
        upsert_env_file(
            &p,
            &[("NOITE_IMAGE", "ghcr.io/ryuzcorp/noite:0.3.0-beta.3")],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&p)
                .unwrap()
                .matches("NOITE_IMAGE=")
                .count(),
            1
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
