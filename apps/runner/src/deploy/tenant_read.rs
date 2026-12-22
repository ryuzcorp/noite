//! Read tenant-controlled files as the runner: never across a symlink, never
//! blocking, never past a cap, never echoing bytes into the error.
//!
//! The runner acts on files a tenant controls (committed symlinks count:
//! the checkout recreates them, and a build step can plant fifos or swap
//! entries). Every read here therefore opens relative to a trusted
//! directory without following symlinks in ANY component below it —
//! `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` where the kernel
//! allows it, a component-wise `O_NOFOLLOW` walk where it does not — with
//! `O_NONBLOCK | O_CLOEXEC`, an `fstat` regular-file check on the open
//! descriptor, and a bounded read. A fifo can neither block the shared
//! worker nor feed runner-readable bytes anywhere; a symlink can neither
//! escape the tree nor be read through, even an in-tree one: supported
//! layouts never symlink these files (a symlinked Wrangler config is
//! refused outright at admission), so strictness changes nothing legitimate.

use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Config-shaped reads (Wrangler configs, the deploy redirect,
/// `package.json`): real ones are kilobytes; anything past this is hostile
/// or broken.
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// `.assetsignore` names plain files, one per line; Cloudflare writes a
/// handful. Past this the file is hostile, not a real ignore list.
pub const MAX_ASSETSIGNORE_BYTES: usize = 64 * 1024;

/// Reading a tenant-controlled file failed. The name travels into deploy
/// logs; file bytes never do.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TenantReadError {
    /// Nothing at the path (or nothing the runner may name).
    #[error("{name} is missing")]
    Missing { name: String },
    /// A symlink anywhere below the root, or a `..` escaping it. Even an
    /// in-tree link is refused: supported layouts never symlink these
    /// files, so a link is hostile or broken, never legitimate.
    #[error("{name} is a symlink; refusing to read it")]
    Symlink { name: String },
    /// Not a regular file: directory, fifo, socket, device.
    #[error("{name} is not a regular file")]
    NotRegularFile { name: String },
    /// Past the byte cap (checked on the open descriptor, so a stream that
    /// never ends stops one byte past it).
    #[error("{name} is over the {limit} byte cap")]
    TooLarge { name: String, limit: usize },
    /// Bytes past the cap are dropped before decoding, so this never
    /// carries file content either.
    #[error("{name} is not valid UTF-8")]
    InvalidUtf8 { name: String },
    /// A `..` component escaping the trusted root.
    #[error("{name} escapes the project")]
    EscapesProject { name: String },
    /// The file could not be opened or read for a reason that is none of
    /// the above (permissions, I/O error): fail closed, never silently.
    #[error("{name} unreadable")]
    Unreadable { name: String },
}

/// The file's bytes, capped. See the module docs for the guarantees.
pub fn read_tenant_bytes(root: &Path, rel: &str, cap: usize) -> Result<Vec<u8>, TenantReadError> {
    use std::io::Read as _;
    let file = open_tenant_file(root, rel)?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| TenantReadError::Unreadable {
            name: rel.to_string(),
        })?;
    if bytes.len() > cap {
        return Err(TenantReadError::TooLarge {
            name: rel.to_string(),
            limit: cap,
        });
    }
    Ok(bytes)
}

/// The file's text, capped. Content never reaches the error.
pub fn read_tenant_str(root: &Path, rel: &str, cap: usize) -> Result<String, TenantReadError> {
    let bytes = read_tenant_bytes(root, rel, cap)?;
    String::from_utf8(bytes).map_err(|_| TenantReadError::InvalidUtf8 {
        name: rel.to_string(),
    })
}

/// The file's text, or `None` when it is missing. Any other refusal
/// (symlink, non-regular, oversize, non-UTF-8) still fails: callers that
/// want skip-on-hostile spell that out at their own site.
pub fn read_tenant_opt_str(
    root: &Path,
    rel: &str,
    cap: usize,
) -> Result<Option<String>, TenantReadError> {
    match read_tenant_str(root, rel, cap) {
        Ok(text) => Ok(Some(text)),
        Err(TenantReadError::Missing { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The file's first `n` bytes, or `None` when it is missing: lockfile sniffing
/// only needs the format marker, never the whole file. Never fails for size.
pub fn read_tenant_prefix(
    root: &Path,
    rel: &str,
    n: usize,
) -> Result<Option<Vec<u8>>, TenantReadError> {
    use std::io::Read as _;
    let file = match open_tenant_file(root, rel) {
        Ok(file) => file,
        Err(TenantReadError::Missing { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(n as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| TenantReadError::Unreadable {
            name: rel.to_string(),
        })?;
    Ok(Some(bytes))
}

/// Whether `root/rel` is a regular file, following nothing: lockfile
/// presence probes must not see through a planted link to an outside file.
pub fn regular_file_exists(root: &Path, rel: &str) -> bool {
    open_tenant_file(root, rel).is_ok()
}

/// Open `root/rel` for reading without following symlinks in any component
/// below `root`, without blocking, positioned for an `fstat` + bounded read
/// on the returned descriptor.
fn open_tenant_file(root: &Path, rel: &str) -> Result<std::fs::File, TenantReadError> {
    let components = split_rel(root, rel)?;
    let root_file = open_root(root, rel)?;
    // `openat2` confines the whole relative path at once; the fallback
    // below walks it one `O_NOFOLLOW` component at a time.
    match open_at2(&root_file, &components, rel) {
        Ok(file) => return Ok(file),
        Err(Fallback::Yes) => {}
        Err(Fallback::No(e)) => return Err(e),
    }
    open_component_wise(&root_file, &components, rel)
}

/// `Err(Fallback::Yes)` when `openat2` itself is unavailable (old kernel or
/// a seccomp filter): the caller walks the path component-wise instead.
/// Any other failure already answers the read.
enum Fallback {
    Yes,
    No(TenantReadError),
}

/// Split `rel` into path components, refusing anything that is not a plain
/// relative path below the root.
fn split_rel<'a>(root: &Path, rel: &'a str) -> Result<Vec<&'a str>, TenantReadError> {
    let _ = root;
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        return Err(TenantReadError::Missing {
            name: rel.to_string(),
        });
    }
    let mut components = Vec::new();
    let mut depth = 0usize;
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err(TenantReadError::EscapesProject {
                        name: rel.to_string(),
                    });
                }
                depth -= 1;
                components.pop();
            }
            normal => {
                depth += 1;
                components.push(normal);
            }
        }
    }
    if components.is_empty() {
        return Err(TenantReadError::Missing {
            name: rel.to_string(),
        });
    }
    Ok(components)
}

/// The trusted directory itself, held open for the `openat2`/`openat` calls
/// below. The kernel resolves this prefix normally (it is runner-owned); the
/// strictness applies to everything below it. Only a missing root reads as
/// missing — any other failure (not a directory, permissions, I/O) fails
/// closed instead of looking like an absent file.
fn open_root(root: &Path, rel: &str) -> Result<std::fs::File, TenantReadError> {
    use std::ffi::CString;
    let path = CString::new(root.as_os_str().as_bytes()).map_err(|_| TenantReadError::Missing {
        name: rel.to_string(),
    })?;
    // SAFETY: `path` is a valid NUL-terminated C string; the returned fd is
    // owned by the File below and closed on drop.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(code) if code == libc::ENOENT => TenantReadError::Missing {
                name: rel.to_string(),
            },
            _ => TenantReadError::Unreadable {
                name: rel.to_string(),
            },
        });
    }
    // SAFETY: `fd` is a fresh, owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`: one call confines
/// the whole path below the root and follows no symlink in it.
fn open_at2(
    root: &std::fs::File,
    components: &[&str],
    rel: &str,
) -> Result<std::fs::File, Fallback> {
    use std::ffi::CString;

    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    // linux/openat2.h: resolve flags.
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;

    let path = components.join("/");
    let path = CString::new(path).map_err(|_| {
        Fallback::No(TenantReadError::Missing {
            name: rel.to_string(),
        })
    })?;
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    // SAFETY: `root` holds an open directory descriptor, `path` is a valid
    // relative NUL-terminated C string, and `how` is a valid `open_how`.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd >= 0 {
        // SAFETY: `fd` is a fresh, owned descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(fd as i32) };
        return check_regular(file, rel).map_err(Fallback::No);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        // No `openat2` here (old kernel, seccomp): walk component-wise.
        Some(code)
            if code == libc::ENOSYS
                || code == libc::EPERM
                || code == libc::EOPNOTSUPP
                || code == libc::EINVAL =>
        {
            Err(Fallback::Yes)
        }
        Some(code) if code == libc::ENOENT => Err(Fallback::No(TenantReadError::Missing {
            name: rel.to_string(),
        })),
        Some(code) if code == libc::ELOOP => Err(Fallback::No(TenantReadError::Symlink {
            name: rel.to_string(),
        })),
        Some(code) if code == libc::EXDEV => Err(Fallback::No(TenantReadError::EscapesProject {
            name: rel.to_string(),
        })),
        Some(code) if code == libc::ENOTDIR => Err(Fallback::No(TenantReadError::NotRegularFile {
            name: rel.to_string(),
        })),
        _ => Err(Fallback::No(TenantReadError::Unreadable {
            name: rel.to_string(),
        })),
    }
}

/// Map one `openat` failure onto the typed error: only a missing entry
/// reads as missing, a link as a link; anything else fails closed.
fn open_error(err: std::io::Error, rel: &str) -> TenantReadError {
    match err.raw_os_error() {
        Some(code) if code == libc::ENOENT => TenantReadError::Missing {
            name: rel.to_string(),
        },
        Some(code) if code == libc::ELOOP => TenantReadError::Symlink {
            name: rel.to_string(),
        },
        Some(code) if code == libc::ENOTDIR => TenantReadError::NotRegularFile {
            name: rel.to_string(),
        },
        _ => TenantReadError::Unreadable {
            name: rel.to_string(),
        },
    }
}

/// The parent directory of `rel` below `root`, held open: one `O_NOFOLLOW`
/// step per component, so a link in any parent refuses with [`TenantReadError::Symlink`]. When
/// `create_dirs`, missing parents are created (`mkdirat` never follows its
/// target, and a link squatting the name fails the no-follow open right
/// after). Correct wherever `openat2` is missing, and race-free against a
/// live swap: every step below is relative to a held descriptor.
fn open_parent_fd(
    root: &std::fs::File,
    parent: &[&str],
    rel: &str,
    create_dirs: bool,
) -> Result<std::fs::File, TenantReadError> {
    use std::ffi::CString;
    // SAFETY: `held` always holds an open directory descriptor and `name`
    // is a single valid NUL-terminated C path component.
    let mut held: Option<std::fs::File> = None;
    for part in parent {
        let name = CString::new(*part).map_err(|_| TenantReadError::Missing {
            name: rel.to_string(),
        })?;
        let dir_fd = held
            .as_ref()
            .map(|f| f.as_raw_fd())
            .unwrap_or(root.as_raw_fd());
        if create_dirs {
            let rc = unsafe { libc::mkdirat(dir_fd, name.as_ptr(), 0o777) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(open_error(err, rel));
                }
            }
            // A squatter the `mkdirat` did not create (a planted link, a
            // file) fails the no-follow open right below.
        }
        let fd = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(open_error(std::io::Error::last_os_error(), rel));
        }
        // SAFETY: `fd` is a fresh, owned descriptor.
        held = Some(unsafe { std::fs::File::from_raw_fd(fd) });
    }
    held.map(Ok).unwrap_or_else(|| {
        root.try_clone().map_err(|_| TenantReadError::Unreadable {
            name: rel.to_string(),
        })
    })
}

/// One `O_NOFOLLOW` step per component: intermediates must be real
/// directories, the final one is opened `O_NONBLOCK` and checked with
/// `fstat` by the caller. Correct wherever `openat2` is missing.
fn open_component_wise(
    root: &std::fs::File,
    components: &[&str],
    rel: &str,
) -> Result<std::fs::File, TenantReadError> {
    use std::ffi::CString;
    let (parent, final_) = components.split_at(components.len().saturating_sub(1));
    let parent_fd = open_parent_fd(root, parent, rel, false)?;
    let [final_] = final_ else {
        return Err(TenantReadError::Missing {
            name: rel.to_string(),
        });
    };
    let name = CString::new(*final_).map_err(|_| TenantReadError::Missing {
        name: rel.to_string(),
    })?;
    // SAFETY: `parent_fd` holds an open directory descriptor and `name`
    // is a single valid NUL-terminated C path component.
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(open_error(std::io::Error::last_os_error(), rel));
    }
    // SAFETY: `fd` is a fresh, owned descriptor.
    check_regular(unsafe { std::fs::File::from_raw_fd(fd) }, rel)
}

/// The component-wise path with no `openat2` involved, for tests: proves
/// the fallback enforces the same refusals on kernels (or seccomp) without
/// it.
#[cfg(test)]
pub(crate) fn open_tenant_file_fallback(
    root: &Path,
    rel: &str,
) -> Result<std::fs::File, TenantReadError> {
    let components = split_rel(root, rel)?;
    let root_file = open_root(root, rel)?;
    open_component_wise(&root_file, &components, rel)
}

/// The open descriptor must be a regular file: whatever the path looked
/// like at lookup time, a fifo, socket, device or directory is refused
/// here, where no swap can intervene.
fn check_regular(file: std::fs::File, rel: &str) -> Result<std::fs::File, TenantReadError> {
    let meta = file
        .metadata()
        .map_err(|_| TenantReadError::NotRegularFile {
            name: rel.to_string(),
        })?;
    if !meta.file_type().is_file() {
        return Err(TenantReadError::NotRegularFile {
            name: rel.to_string(),
        });
    }
    Ok(file)
}

/// Write `bytes` to `root/rel`, creating missing parents: the parents open
/// strictly (no links, created where missing), and the final component
/// opens `O_CREAT | O_NONBLOCK | O_NOFOLLOW` with no `O_TRUNC` — a planted
/// link is refused, never followed, a fifo at the target cannot block the
/// shared worker, and the truncation below runs only once the open
/// descriptor proves regular. Over the cap fails before touching disk.
pub fn write_tenant_file(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    cap: usize,
) -> Result<(), TenantReadError> {
    use std::ffi::CString;
    use std::io::Write as _;
    if bytes.len() > cap {
        return Err(TenantReadError::TooLarge {
            name: rel.to_string(),
            limit: cap,
        });
    }
    let components = split_rel(root, rel)?;
    let root_file = open_root(root, rel)?;
    let (parent, final_) = components.split_at(components.len().saturating_sub(1));
    let [final_] = final_ else {
        return Err(TenantReadError::Missing {
            name: rel.to_string(),
        });
    };
    let parent_fd = open_parent_fd(&root_file, parent, rel, true)?;
    let name = CString::new(*final_).map_err(|_| TenantReadError::Missing {
        name: rel.to_string(),
    })?;
    // SAFETY: `parent_fd` holds an open directory descriptor and `name`
    // is a single valid NUL-terminated C path component. No `O_TRUNC`: the
    // type check below runs before any truncation. `O_RDWR` (not `O_WRONLY`):
    // a fifo with no reader refuses `O_WRONLY` with `ENXIO`, while `O_RDWR`
    // opens it so the `fstat` below classifies it — either way the worker
    // never blocks (`O_NONBLOCK`).
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o666,
        )
    };
    if fd < 0 {
        return Err(open_error(std::io::Error::last_os_error(), rel));
    }
    // SAFETY: `fd` is a fresh, owned descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    // A fifo at the target met `O_NONBLOCK`, so the open above never hung
    // the worker: refuse everything but a regular file before truncating
    // or writing, so neither a fifo nor a device ever takes the bytes.
    let meta = file.metadata().map_err(|_| TenantReadError::Unreadable {
        name: rel.to_string(),
    })?;
    if !meta.is_file() {
        return Err(TenantReadError::NotRegularFile {
            name: rel.to_string(),
        });
    }
    // SAFETY: `ftruncate` on the checked regular-file descriptor.
    if unsafe { libc::ftruncate(file.as_raw_fd(), 0) } != 0 {
        return Err(TenantReadError::Unreadable {
            name: rel.to_string(),
        });
    }
    let mut file = file;
    file.write_all(bytes)
        .map_err(|_| TenantReadError::Unreadable {
            name: rel.to_string(),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> crate::testutil::TempDir {
        crate::testutil::TempDir::new(&format!("noite-tenant-read-{name}"))
    }

    fn read_on_thread(root: &Path, rel: &str, cap: usize) -> Result<String, String> {
        let root = root.to_path_buf();
        let rel = rel.to_string();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(read_tenant_str(&root, &rel, cap));
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| "tenant read blocked past 10s".to_string())?
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_plain_file_reads() {
        let guard = scratch("plain");
        let root = guard.path();
        std::fs::write(root.join("wrangler.json"), r#"{"name":"app"}"#).unwrap();
        assert_eq!(
            read_tenant_str(root, "wrangler.json", MAX_CONFIG_BYTES).unwrap(),
            r#"{"name":"app"}"#
        );
        assert!(regular_file_exists(root, "wrangler.json"));
        assert!(!regular_file_exists(root, "missing.json"));
    }

    #[test]
    fn nested_paths_read_through_real_dirs() {
        let guard = scratch("nested");
        let root = guard.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("dist").join("app")).unwrap();
        std::fs::write(root.join("dist/app/wrangler.json"), "{}").unwrap();
        assert_eq!(
            read_tenant_str(&root, "dist/app/wrangler.json", MAX_CONFIG_BYTES).unwrap(),
            "{}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_refused_everywhere() {
        use std::os::unix::fs::symlink;
        let guard_outside = scratch("outside");
        let outside = guard_outside.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret"), "runner-only").unwrap();

        let guard = scratch("links");
        let root = guard.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/wrangler.json"), "{}").unwrap();
        // A final-component link out, a final-component link in, and a
        // parent-component link out: all refused, none read through.
        symlink(outside.join("secret"), root.join("linked.json")).unwrap();
        symlink(root.join("real/wrangler.json"), root.join("inner.json")).unwrap();
        symlink(&outside, root.join("linked-dir")).unwrap();
        std::fs::write(outside.join("wrangler.json"), r#"{"name":"stolen"}"#).unwrap();
        for rel in ["linked.json", "inner.json", "linked-dir/wrangler.json"] {
            let err = read_tenant_str(&root, rel, MAX_CONFIG_BYTES).unwrap_err();
            assert!(
                matches!(err, TenantReadError::Symlink { .. }),
                "{rel}: {err}"
            );
            assert!(!regular_file_exists(&root, rel), "{rel}");
            assert!(!err.to_string().contains("runner-only"), "{rel}: {err}");
            assert!(!err.to_string().contains("stolen"), "{rel}: {err}");
        }
        // The untouched original still reads.
        assert_eq!(
            read_tenant_str(&root, "real/wrangler.json", MAX_CONFIG_BYTES).unwrap(),
            "{}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_never_blocks() {
        let guard = scratch("fifo");
        let root = guard.path().canonicalize().unwrap();
        let fifo = root.join("wrangler.json");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let err = read_on_thread(&root, "wrangler.json", MAX_CONFIG_BYTES).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(!regular_file_exists(&root, "wrangler.json"));
    }

    #[test]
    fn oversize_is_refused_without_reading_it_all() {
        let guard = scratch("big");
        let root = guard.path().canonicalize().unwrap();
        std::fs::write(root.join("big.json"), vec![b'x'; 1024]).unwrap();
        let err = read_tenant_str(&root, "big.json", 16).unwrap_err();
        assert_eq!(
            err,
            TenantReadError::TooLarge {
                name: "big.json".into(),
                limit: 16
            }
        );
        assert!(!err.to_string().contains('x'));
    }

    #[test]
    fn non_utf8_is_refused_without_echo() {
        let guard = scratch("binary");
        let root = guard.path().canonicalize().unwrap();
        std::fs::write(root.join("data.json"), [0xff, 0xfe, 0x00]).unwrap();
        let err = read_tenant_str(&root, "data.json", MAX_CONFIG_BYTES).unwrap_err();
        assert!(matches!(err, TenantReadError::InvalidUtf8 { .. }), "{err}");
    }

    #[test]
    fn dotdot_stays_inside_or_fails() {
        let guard = scratch("dotdot");
        let root = guard.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::write(root.join("wrangler.json"), "{}").unwrap();
        // Inside the root: fine.
        assert_eq!(
            read_tenant_str(&root, "dist/../wrangler.json", MAX_CONFIG_BYTES).unwrap(),
            "{}"
        );
        // Above the root: refused, never read.
        let err = read_tenant_str(&root, "../wrangler.json", MAX_CONFIG_BYTES).unwrap_err();
        assert!(
            matches!(err, TenantReadError::EscapesProject { .. }),
            "{err}"
        );
        let err = read_tenant_str(&root, "/etc/hostname", MAX_CONFIG_BYTES).unwrap_err();
        assert!(matches!(err, TenantReadError::Missing { .. }), "{err}");
    }

    #[test]
    fn missing_is_none_for_opt() {
        let guard = scratch("opt");
        let root = guard.path();
        assert_eq!(read_tenant_opt_str(root, "nope.json", 64).unwrap(), None);
        std::fs::write(root.join("yes.json"), "{}").unwrap();
        assert_eq!(
            read_tenant_opt_str(root, "yes.json", 64).unwrap(),
            Some("{}".into())
        );
    }

    #[test]
    fn prefix_reads_only_the_head() {
        let guard = scratch("prefix");
        let root = guard.path().canonicalize().unwrap();
        std::fs::write(
            root.join("pnpm-lock.yaml"),
            format!("lockfileVersion: '9.0'\n{}", "x".repeat(9000)),
        )
        .unwrap();
        let head = read_tenant_prefix(&root, "pnpm-lock.yaml", 512)
            .unwrap()
            .unwrap();
        assert!(head.starts_with(b"lockfileVersion: '9.0'\n"));
        assert!(head.len() <= 512);
        assert_eq!(
            read_tenant_prefix(&root, "missing.lock", 512).unwrap(),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn writes_create_strictly_and_never_follow() {
        use std::os::unix::fs::symlink;
        let guard_outside = scratch("write-outside");
        let outside = guard_outside.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret"), "runner-only").unwrap();
        let guard = scratch("write");
        let root = guard.path().canonicalize().unwrap();
        // New files, created parents, overwrite: all regular behavior.
        write_tenant_file(&root, "a/b/c.txt", b"hello", 1024).unwrap();
        assert_eq!(std::fs::read(root.join("a/b/c.txt")).unwrap(), b"hello");
        write_tenant_file(&root, "a/b/c.txt", b"bye", 1024).unwrap();
        assert_eq!(std::fs::read(root.join("a/b/c.txt")).unwrap(), b"bye");
        // A planted link at the target, in a parent, or as the root's own
        // child: refused, never followed — the victim keeps its bytes.
        symlink(outside.join("secret"), root.join("link.txt")).unwrap();
        std::fs::create_dir_all(root.join("real")).unwrap();
        symlink(&outside, root.join("redir")).unwrap();
        for rel in ["link.txt", "redir/secret", "redir/new.txt"] {
            let err = write_tenant_file(&root, rel, b"x", 1024).unwrap_err();
            assert!(
                matches!(
                    err,
                    TenantReadError::Symlink { .. } | TenantReadError::NotRegularFile { .. }
                ),
                "{rel}: {err}"
            );
            assert!(!err.to_string().contains("runner-only"), "{rel}: {err}");
        }
        assert_eq!(
            std::fs::read(outside.join("secret")).unwrap(),
            b"runner-only"
        );
        // Over the cap fails before touching disk.
        let err = write_tenant_file(&root, "big.txt", b"0123456789", 4).unwrap_err();
        assert!(matches!(err, TenantReadError::TooLarge { .. }), "{err}");
        assert!(!root.join("big.txt").exists());
    }
    #[test]
    #[cfg(unix)]
    fn a_fifo_at_the_target_fails_instead_of_blocking() {
        let guard = scratch("write-fifo");
        let root = guard.path().canonicalize().unwrap();
        let fifo = root.join("pipe.txt");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        // On a thread with a deadline: without `O_NONBLOCK` the open would
        // hang the worker past it instead of failing.
        let done = std::sync::mpsc::channel();
        let root_thread = root.clone();
        std::thread::spawn(move || {
            let _ = done
                .0
                .send(write_tenant_file(&root_thread, "pipe.txt", b"x", 1024));
        });
        let err = done
            .1
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("write to a fifo must not block")
            .unwrap_err();
        assert!(
            matches!(err, TenantReadError::NotRegularFile { .. }),
            "{err}"
        );
        assert!(fifo.exists());
    }

    #[test]
    #[cfg(unix)]
    fn the_fallback_enforces_the_same_refusals() {
        use std::io::Read as _;
        use std::os::unix::fs::symlink;
        let guard_outside = scratch("fallback-outside");
        let outside = guard_outside.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret"), "runner-only").unwrap();
        let guard = scratch("fallback");
        let root = guard.path().canonicalize().unwrap();
        std::fs::write(root.join("real.json"), "{}").unwrap();
        symlink(outside.join("secret"), root.join("link.json")).unwrap();
        symlink(&outside, root.join("redir")).unwrap();
        let fifo = root.join("fifo.json");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        // Plain and nested reads work.
        let mut buf = String::new();
        open_tenant_file_fallback(&root, "real.json")
            .unwrap()
            .take(64)
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, "{}");
        // Links (final or parent) and fifos refuse without blocking or
        // leaking; the error names the file, never its target's bytes.
        for rel in ["link.json", "redir/secret", "fifo.json"] {
            let err = open_tenant_file_fallback(&root, rel).unwrap_err();
            assert!(
                matches!(
                    err,
                    TenantReadError::Symlink { .. } | TenantReadError::NotRegularFile { .. }
                ),
                "{rel}: {err}"
            );
            assert!(!err.to_string().contains("runner-only"), "{rel}: {err}");
        }
        assert!(matches!(
            open_tenant_file_fallback(&root, "missing.json").unwrap_err(),
            TenantReadError::Missing { .. }
        ));
    }

    #[test]
    #[cfg(unix)]
    fn only_a_missing_root_reads_as_missing() {
        let guard = scratch("root-map");
        let root = guard.path().canonicalize().unwrap();
        // Missing root: missing.
        assert!(matches!(
            read_tenant_str(&root.join("nope"), "a.json", 64).unwrap_err(),
            TenantReadError::Missing { .. }
        ));
        // A root that is a file, not a directory: closed, never "missing".
        std::fs::write(root.join("file-root"), "{}").unwrap();
        assert!(matches!(
            read_tenant_str(&root.join("file-root"), "a.json", 64).unwrap_err(),
            TenantReadError::Unreadable { .. }
        ));
    }
}
