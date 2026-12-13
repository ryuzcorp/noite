//! Safe `.env` reader/writer with newline-injection refusal and 0600 perms.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub fn validate_env_value(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("invalid .env key `{key}`"));
    }
    if value.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
        return Err(format!(
            "refusing .env value for `{key}`: control characters forbidden"
        ));
    }
    Ok(())
}

pub fn read_env_file(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    if !path.exists() {
        return Ok(map);
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                map.insert(key.into(), v.trim().trim_matches(['"', '\'']).into());
            }
        }
    }
    Ok(map)
}

pub fn generate_master_key_hex() -> Result<String, String> {
    let mut buf = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("NOITE_MASTER_KEY entropy error: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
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
    let mut lines: Vec<String> = existing
        .lines()
        .map(|l| match l.trim().split_once('=') {
            Some((k, _)) if pending.contains_key(k.trim()) => {
                let key = k.trim();
                format!("{key}={}", pending.remove(key).unwrap_or_default())
            }
            _ => l.into(),
        })
        .collect();
    lines.extend(pending.into_iter().map(|(k, v)| format!("{k}={v}")));
    let mut body = lines.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }

    let tmp = path.with_extension("env.tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(&tmp)
        .and_then(|mut fh| fh.write_all(body.as_bytes()).and_then(|()| fh.sync_all()))
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn refuses_newline_injection_and_sets_0600() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-env-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".env");
        assert!(upsert_env_file(&p, &[("BASE_DOMAIN", "a.com\nEVIL=1")]).is_err());
        assert!(!p.exists());
        upsert_env_file(
            &p,
            &[("BASE_DOMAIN", "localhost"), ("NOITE_TENANCY", "single")],
        )
        .unwrap();
        upsert_env_file(&p, &[("BASE_DOMAIN", "app.example.com")]).unwrap();
        let parsed = read_env_file(&p).unwrap();
        assert_eq!(
            parsed.get("BASE_DOMAIN").map(String::as_str),
            Some("app.example.com")
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(generate_master_key_hex().unwrap().len(), 64);
        let _ = fs::remove_dir_all(&dir);
    }
}
