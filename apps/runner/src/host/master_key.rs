//! Runner master key: persistence and KEK primitives (SPEC-V2 §2, §4.2).
//!
//! The instance master key is **not** a bearer token. It is the key-encryption
//! key (KEK) root for service credentials (GitHub App PEM, webhook secrets,
//! …). Either the operator sets `NOITE_MASTER_KEY` (strict 32-byte
//! base64url, no padding) or the runner generates a cryptographically random
//! key on first boot and persists it under the durable data dir
//! (`<data_dir>/master.key`, mode `0600`). Restarts reuse the file.
//!
//! Loss semantics: when the caller reports [`PriorState::HasEncryptedData`]
//! but no key material exists (no env, no file), loading fails with
//! [`MasterKeyError::MissingKey`] instead of silently generating a fresh key
//! that would strand every sealed row. Likewise an env/file mismatch under
//! prior data fails with [`MasterKeyError::KeyChanged`]; rotation is an
//! explicit operator flow owned by the parent, never a silent replace.
//!
//! Secrets never reach logs: [`MasterKey`] and [`Sealed`] debug-redact, and
//! every error message is key-material-free.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hkdf::Hkdf;
use sha2::Sha256;

/// Env var carrying the master key. Strict 32-byte base64url (no padding).
pub const MASTER_KEY_ENV: &str = "NOITE_MASTER_KEY";

/// File holding the generated key under the durable data dir. Same encoding
/// as the env var, exact bytes, no trailing newline.
pub const MASTER_KEY_FILE: &str = "master.key";

/// HKDF salt domain-separating the runner KEK tree from any other use.
const KEK_SALT: &[u8] = b"noite-master-kek-v1";

/// Whether sealed data from a prior instance may exist. The caller (boot)
/// knows this from the database; the key module must not guess, because
/// guessing wrong silently strands credentials.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PriorState {
    /// Fresh install: no database rows can reference a previous key, so
    /// generating or adopting a key is safe.
    Fresh,
    /// A prior instance left sealed rows behind: a missing or changed key is
    /// a hard error, never a silent replacement.
    HasEncryptedData,
}

impl PriorState {
    fn has_data(self) -> bool {
        matches!(self, Self::HasEncryptedData)
    }
}

/// Outcome of [`load_or_init`].
#[derive(Clone, Debug)]
pub struct LoadedKey {
    pub key: MasterKey,
    /// True when this call generated and published the file.
    pub created: bool,
    /// True when the key came from `NOITE_MASTER_KEY`.
    pub from_env: bool,
}

/// The 32-byte instance master key. Debug-redacted; dropped zeroed.
#[derive(Clone)]
pub struct MasterKey([u8; 32]);

impl PartialEq for MasterKey {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq::constant_time_eq(&self.0, &other.0)
    }
}
impl Eq for MasterKey {}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterKey([redacted])")
    }
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            // Volatile so the wipe survives optimization.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

impl MasterKey {
    /// Fresh cryptographically random key.
    pub fn generate() -> Self {
        let bytes: [u8; 32] = rand::random();
        Self(bytes)
    }

    /// Strict parse: base64url, no padding, exactly 32 bytes. Surrounding
    /// ASCII whitespace is tolerated (editors add newlines); anything else is
    /// [`MasterKeyError::InvalidFormat`].
    pub fn parse(raw: &str) -> Result<Self, MasterKeyError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|_| MasterKeyError::InvalidFormat)?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| MasterKeyError::InvalidFormat)?;
        Ok(Self(arr))
    }

    /// Canonical env/file encoding: 43 base64url chars, no padding.
    pub fn to_env_string(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Sealed service credential: random 96-bit nonce plus AES-GCM ciphertext.
/// Debug-redacted like the key itself.
///
/// The credential migration (RUNNER_TOKEN KEK → master-key subkeys) is the
/// first caller; until it lands the seal/open pair below has no production
/// use, hence the allowance instead of a second KEK convention.
#[allow(dead_code)]
pub struct Sealed {
    pub nonce: [u8; 12],
    pub ciphertext: Vec<u8>,
}

impl std::fmt::Debug for Sealed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealed")
            .field("nonce_len", &self.nonce.len())
            .field("ciphertext_len", &self.ciphertext.len())
            .field("ciphertext", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MasterKeyError {
    #[error("master key is not 32-byte base64url")]
    InvalidFormat,
    #[error("master key file is a symlink")]
    IsSymlink,
    #[error("master key file is group/world-accessible")]
    InsecurePermissions,
    #[error("master key changed while sealed data exists")]
    KeyChanged,
    #[error("no master key but sealed data exists")]
    MissingKey,
    #[error("seal context must not be empty")]
    EmptyContext,
    #[error("seal operation failed")]
    CryptoFailure,
    #[error("master key io: {0}")]
    Io(#[from] std::io::Error),
}

/// `<data_dir>/master.key`.
pub fn master_key_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MASTER_KEY_FILE)
}

/// Load from `NOITE_MASTER_KEY` (unset-or-empty counts as unset) or
/// `<data_dir>/master.key`, generating on fresh installs. See the module docs
/// for the loss semantics driven by `prior`.
pub fn load_or_init(data_dir: &Path, prior: PriorState) -> Result<LoadedKey, MasterKeyError> {
    let env = std::env::var(MASTER_KEY_ENV).ok().filter(|s| !s.is_empty());
    load_or_init_with_env(data_dir, env.as_deref(), prior)
}

/// Testable core of [`load_or_init`] with the env value injected, so tests
/// never mutate process env.
pub fn load_or_init_with_env(
    data_dir: &Path,
    env_raw: Option<&str>,
    prior: PriorState,
) -> Result<LoadedKey, MasterKeyError> {
    let path = master_key_path(data_dir);
    if let Some(raw) = env_raw {
        let key = MasterKey::parse(raw)?;
        match try_read_file(&path)? {
            Some(existing) if existing == key => Ok(LoadedKey {
                key,
                created: false,
                from_env: true,
            }),
            Some(_) if prior.has_data() => Err(MasterKeyError::KeyChanged),
            Some(_) => {
                // Fresh install re-pointed at a new env key: no sealed rows
                // can exist, so adopting the explicit operator value is safe.
                replace_file(&path, key.to_env_string().as_bytes())?;
                Ok(LoadedKey {
                    key,
                    created: false,
                    from_env: true,
                })
            }
            None => {
                // Explicit operator key on a volume without the file (restored
                // DB, lost dir): adopt it rather than generating a stranger.
                // A lost race just re-reads the winner below.
                if publish_no_clobber(&path, key.to_env_string().as_bytes())? {
                    Ok(LoadedKey {
                        key,
                        created: true,
                        from_env: true,
                    })
                } else {
                    match try_read_file(&path)? {
                        Some(existing) if existing == key => Ok(LoadedKey {
                            key,
                            created: false,
                            from_env: true,
                        }),
                        Some(_) if prior.has_data() => Err(MasterKeyError::KeyChanged),
                        Some(_) => {
                            replace_file(&path, key.to_env_string().as_bytes())?;
                            Ok(LoadedKey {
                                key,
                                created: false,
                                from_env: true,
                            })
                        }
                        None => Err(MasterKeyError::MissingKey),
                    }
                }
            }
        }
    } else {
        match try_read_file(&path)? {
            Some(key) => Ok(LoadedKey {
                key,
                created: false,
                from_env: false,
            }),
            None if prior.has_data() => Err(MasterKeyError::MissingKey),
            None => {
                // Fresh install: publish a random key without ever clobbering
                // a concurrent winner; on a lost race reuse the winner.
                loop {
                    let key = MasterKey::generate();
                    if publish_no_clobber(&path, key.to_env_string().as_bytes())? {
                        return Ok(LoadedKey {
                            key,
                            created: true,
                            from_env: false,
                        });
                    }
                    if let Some(winner) = try_read_file(&path)? {
                        return Ok(LoadedKey {
                            key: winner,
                            created: false,
                            from_env: false,
                        });
                    }
                }
            }
        }
    }
}

/// Read and validate the key file. `Ok(None)` iff absent.
fn try_read_file(path: &Path) -> Result<Option<MasterKey>, MasterKeyError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(MasterKeyError::Io(e)),
    };
    if meta.file_type().is_symlink() {
        return Err(MasterKeyError::IsSymlink);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(MasterKeyError::InsecurePermissions);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                MasterKeyError::IsSymlink
            } else {
                MasterKeyError::Io(e)
            }
        })?;
    let mut raw = String::new();
    file.read_to_string(&mut raw).map_err(MasterKeyError::Io)?;
    MasterKey::parse(&raw).map(Some)
}

/// Publish `contents` only if `path` does not exist yet: write a
/// `0600` `O_NOFOLLOW` temp file in the same directory, then hard-link it to
/// the final name. `link(2)` fails with `EEXIST` instead of clobbering, so
/// concurrent initializers converge on one winner. Returns true when this
/// call published the file.
fn publish_no_clobber(path: &Path, contents: &[u8]) -> Result<bool, MasterKeyError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{}",
        MASTER_KEY_FILE,
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_file(&tmp);
    let written = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(MasterKeyError::Io(e));
    }
    match std::fs::hard_link(&tmp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            Ok(false)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(MasterKeyError::Io(e))
        }
    }
}

/// Atomic replace via temp file + rename. Only for the fresh-install env
/// adoption path, where no sealed rows can reference the old bytes.
fn replace_file(path: &Path, contents: &[u8]) -> Result<(), MasterKeyError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.replace-{}-{}",
        MASTER_KEY_FILE,
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_file(&tmp);
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(MasterKeyError::Io)
}

/// HKDF subkey for one service context. Contexts never share key material.
fn subkey(master: &MasterKey, context: &str) -> Result<[u8; 32], MasterKeyError> {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(KEK_SALT), master.as_bytes())
        .expand(context.as_bytes(), &mut out)
        .map_err(|_| MasterKeyError::CryptoFailure)?;
    Ok(out)
}

/// GCM AAD binding both the service context and the caller-supplied
/// association data, so neither can be swapped between rows.
fn wire_aad(context: &str, aad: &str) -> Vec<u8> {
    let mut wire = Vec::with_capacity(context.len() + 1 + aad.len());
    wire.extend_from_slice(context.as_bytes());
    wire.push(0);
    wire.extend_from_slice(aad.as_bytes());
    wire
}

/// Seal `plaintext` under a context-separated subkey. `context` names the
/// service (e.g. `"github-app-pem"`); `aad` binds the row identity (e.g.
/// installation id). Either must match exactly on open.
#[allow(dead_code)]
pub fn seal(
    master: &MasterKey,
    context: &str,
    aad: &str,
    plaintext: &[u8],
) -> Result<Sealed, MasterKeyError> {
    if context.is_empty() {
        return Err(MasterKeyError::EmptyContext);
    }
    let cipher = Aes256Gcm::new_from_slice(&subkey(master, context)?)
        .map_err(|_| MasterKeyError::CryptoFailure)?;
    // Random 96-bit nonce per seal: GCM breaks outright on a repeated
    // (key, nonce) pair, and every seal under one context shares a subkey.
    let nonce_bytes: [u8; 12] = rand::random();
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce_bytes),
            Payload {
                aad: &wire_aad(context, aad),
                msg: plaintext,
            },
        )
        .map_err(|_| MasterKeyError::CryptoFailure)?;
    Ok(Sealed {
        nonce: nonce_bytes,
        ciphertext,
    })
}

/// Open a value sealed with [`seal`]. Wrong key, context, AAD, nonce, or any
/// tampered byte fails with [`MasterKeyError::CryptoFailure`].
#[allow(dead_code)]
pub fn open(
    master: &MasterKey,
    context: &str,
    aad: &str,
    sealed: &Sealed,
) -> Result<Vec<u8>, MasterKeyError> {
    if context.is_empty() {
        return Err(MasterKeyError::EmptyContext);
    }
    let cipher = Aes256Gcm::new_from_slice(&subkey(master, context)?)
        .map_err(|_| MasterKeyError::CryptoFailure)?;
    cipher
        .decrypt(
            &Nonce::from(sealed.nonce),
            Payload {
                aad: &wire_aad(context, aad),
                msg: sealed.ciphertext.as_slice(),
            },
        )
        .map_err(|_| MasterKeyError::CryptoFailure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "noite-masterkey-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    fn file_bytes(dir: &Path) -> Vec<u8> {
        std::fs::read(master_key_path(dir)).expect("key file")
    }

    #[test]
    fn strict_format_accepts_32_bytes_only() {
        let key = MasterKey::generate();
        let env = key.to_env_string();
        assert_eq!(env.len(), 43, "32 bytes encode to 43 base64url chars");
        assert_eq!(MasterKey::parse(&env).unwrap(), key);
        // Trailing newline (file editors) is tolerated.
        assert_eq!(MasterKey::parse(&format!("{env}\n")).unwrap(), key);
        for bad in [
            "",
            "abc",
            "!!!not-base64!!!",
            &"A".repeat(42),
            &"A".repeat(44),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", // padded
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA+/",
        ] {
            assert!(MasterKey::parse(bad).is_err(), "must reject {bad:?}");
        }
        // 31 and 33 bytes decode but are the wrong length.
        assert!(MasterKey::parse(&URL_SAFE_NO_PAD.encode([7u8; 31])).is_err());
        assert!(MasterKey::parse(&URL_SAFE_NO_PAD.encode([7u8; 33])).is_err());
    }

    #[test]
    fn fresh_generates_restrictive_file_and_restart_reuses() {
        let dir = fresh_dir("reuse");
        let first = load_or_init_with_env(&dir, None, PriorState::Fresh).expect("init");
        assert!(first.created);
        assert!(!first.from_env);
        let path = master_key_path(&dir);
        assert_eq!(path.symlink_metadata().unwrap().mode() & 0o077, 0);
        assert_eq!(file_bytes(&dir), first.key.to_env_string().as_bytes());
        let second = load_or_init_with_env(&dir, None, PriorState::Fresh).expect("restart");
        assert!(!second.created);
        assert_eq!(second.key, first.key);
        assert_eq!(file_bytes(&dir), first.key.to_env_string().as_bytes());
    }

    #[test]
    fn concurrent_init_converges_on_one_key() {
        let dir = fresh_dir("race");
        let keys: Vec<MasterKey> = std::thread::scope(|s| {
            (0..8)
                .map(|_| {
                    s.spawn(|| {
                        load_or_init_with_env(&dir, None, PriorState::Fresh)
                            .expect("concurrent init")
                            .key
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().expect("thread"))
                .collect()
        });
        for k in &keys {
            assert_eq!(*k, keys[0], "all racers share the winner");
        }
        assert_eq!(file_bytes(&dir), keys[0].to_env_string().as_bytes());
    }

    #[test]
    fn existing_file_is_never_overwritten() {
        let dir = fresh_dir("no-overwrite");
        let first = load_or_init_with_env(&dir, None, PriorState::Fresh).expect("init");
        let before = file_bytes(&dir);
        // Different env on a non-fresh instance: refused, file untouched.
        let other = MasterKey::generate().to_env_string();
        assert_ne!(other.as_bytes(), before.as_slice());
        let err = load_or_init_with_env(&dir, Some(&other), PriorState::HasEncryptedData)
            .expect_err("rotation must be refused");
        assert!(matches!(err, MasterKeyError::KeyChanged));
        assert_eq!(file_bytes(&dir), before);
        // Plain restart still yields the original.
        let again = load_or_init_with_env(&dir, None, PriorState::HasEncryptedData).expect("reuse");
        assert_eq!(again.key, first.key);
    }

    #[test]
    fn insecure_mode_and_symlink_are_rejected() {
        let dir = fresh_dir("perms");
        load_or_init_with_env(&dir, None, PriorState::Fresh).expect("init");
        let path = master_key_path(&dir);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let err = load_or_init_with_env(&dir, None, PriorState::Fresh).expect_err("0644");
        assert!(matches!(err, MasterKeyError::InsecurePermissions));

        let dir2 = fresh_dir("symlink");
        let target = dir2.join("real.key");
        let key = MasterKey::generate();
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)
                .unwrap();
            f.write_all(key.to_env_string().as_bytes()).unwrap();
        }
        std::os::unix::fs::symlink(&target, master_key_path(&dir2)).expect("symlink");
        let err = load_or_init_with_env(&dir2, None, PriorState::Fresh).expect_err("symlink");
        assert!(matches!(err, MasterKeyError::IsSymlink));
    }

    #[test]
    fn missing_key_with_prior_data_refuses_to_generate() {
        let dir = fresh_dir("missing");
        let err = load_or_init_with_env(&dir, None, PriorState::HasEncryptedData)
            .expect_err("must not generate over sealed rows");
        assert!(matches!(err, MasterKeyError::MissingKey));
        assert!(
            !master_key_path(&dir).exists(),
            "no stranger file left behind"
        );
        // Same state on a genuinely fresh install generates fine.
        assert!(
            load_or_init_with_env(&dir, None, PriorState::Fresh)
                .expect("fresh init")
                .created
        );
    }

    #[test]
    fn seal_binds_key_context_aad_and_bytes() {
        let key = MasterKey::generate();
        let sealed = seal(&key, "github-app-pem", "install-42", b"pem-bytes").expect("seal");
        assert_eq!(
            open(&key, "github-app-pem", "install-42", &sealed).unwrap(),
            b"pem-bytes"
        );

        // Wrong key fails.
        let wrong = MasterKey::generate();
        assert!(open(&wrong, "github-app-pem", "install-42", &sealed).is_err());
        // Wrong context fails (and contexts never share subkeys: a value
        // sealed under one context is opaque under another).
        assert!(open(&key, "webhook-secret", "install-42", &sealed).is_err());
        let other = seal(&key, "webhook-secret", "install-42", b"pem-bytes").expect("seal");
        assert!(open(&key, "github-app-pem", "install-42", &other).is_err());
        // Wrong AAD fails.
        assert!(open(&key, "github-app-pem", "install-43", &sealed).is_err());
        // Tampered nonce or ciphertext fails.
        let mut bad_nonce = Sealed {
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext.clone(),
        };
        bad_nonce.nonce[0] ^= 1;
        assert!(open(&key, "github-app-pem", "install-42", &bad_nonce).is_err());
        let mut bad_ct = Sealed {
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext.clone(),
        };
        bad_ct.ciphertext[0] ^= 1;
        assert!(open(&key, "github-app-pem", "install-42", &bad_ct).is_err());
        // Empty context is refused rather than sharing one subkey.
        assert!(seal(&key, "", "install-42", b"x").is_err());
        assert!(open(
            &key,
            "",
            "install-42",
            &Sealed {
                nonce: [0u8; 12],
                ciphertext: vec![],
            }
        )
        .is_err());
    }

    #[test]
    fn debug_never_carries_key_material() {
        let key = MasterKey::generate();
        let env = key.to_env_string();
        assert!(!format!("{key:?}").contains(&env[..10]));
        let sealed = seal(&key, "ctx", "aad", b"secret-plaintext").expect("seal");
        let dbg = format!("{sealed:?}");
        assert!(!dbg.contains("secret-plaintext"));
    }
}
