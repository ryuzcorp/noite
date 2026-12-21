//! Local Unix admin channel (stack spec §4.2).
//!
//! The runner serves setup and break-glass recovery on a mode-0600 Unix
//! socket (`<work_dir>/admin.sock`): whoever can speak to it already owns
//! the host user — every connection's peer credential must match our own
//! euid, or the connection is refused. Two entry points share one op
//! parser and one executor:
//!
//! - [`run_admin`] — the socket *client* (`noite-runner admin …`). It never
//!   opens the database; with no daemon listening it fails instead.
//! - [`launch_admin_socket`] — the daemon side. Creates the work dir
//!   (0700, owned by us, never a symlink), refuses a live socket, removes
//!   only a stale one, binds and chmods 0600 synchronously so a bad setup
//!   fails the boot instead of a background task, then spawns the accept
//!   loop. `on_mutation` fires after every successful state-changing op so
//!   the parent can mark state sync dirty.
//!
//! Every mutating op runs under the in-process [`ADMIN_MUTATE`] fence in
//! one `BEGIN IMMEDIATE` transaction — principal, grant, and audit rows
//! commit together, so concurrent inits cannot double-bootstrap and a
//! crash cannot leave a grant without its audit row.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use super::approve::{
    create_approval_in, ConsumeError, NewApproval, DEFAULT_PAIRING_GRANT_TTL_SECS,
};
use super::operator::{self, NewInvitation, BOOTSTRAP_TTL_SECS, INVITATION_TTL_SECS};
use super::{
    begin_immediate, consume_approval, create_entitlement, create_grant_with_origin,
    create_principal, disable_principal, enable_principal, list_grants, revoke_grant_match,
    write_audit, AuditEntry, GrantMeta, NewEntitlement, NewGrant, Resource, RevokeResolution,
    Scope, ADMIN_MUTATE,
};
use crate::credentials::master_key::MasterKey;
use crate::models::new_id;
const USAGE: &str = "usage:
  admin init [--display <name>]
  admin principal create [--kind operator|ci|agent|service] [--display <name>]
  admin principal disable --principal <id>
  admin principal enable --principal <id>
  admin grant create --principal <id> --scope <scope> [--scope …] (--instance | --project <id> [--target <id>]) [--ttl-secs <n>] [--label <text>]
  admin grant list [--principal <id>]
  admin grant revoke <grant-id>
  admin invite --scope <scope> [--scope …] (--instance | --project <id> [--target <id>]) [--label <text>] [--display <name>] [--email <address>] [--ttl-secs <n>]
  admin link --principal <id>
  admin recover [--principal <id>] [--display <name>]
  admin oidc-trust add --repository <owner/repo> [--repository-id <n>] (--ref <pattern> | --job-workflow-ref <pattern>) [--environment <pattern>] --scope <scope> [--scope …] (--project <id> [--target <id>]) [--label <text>]
  admin oidc-trust list
  admin oidc-trust remove <policy-id>
  admin reissue
  admin approve create --principal <id> --scope <scope> [--scope …] (--instance | --project <id> [--target <id>]) [--ttl-secs <n>] --challenge <pkce-s256>
  admin source status
  admin source purge-legacy";

/// `<work_dir>/admin.sock` (stack spec §4.2 names `/data/run/admin.sock`,
/// which is `work_dir = /data/run` on a standard install).
pub fn admin_socket_path(work_dir: &Path) -> PathBuf {
    work_dir.join("admin.sock")
}

/// Ensure the socket directory exists, private and ours: created 0700 when
/// missing, never a symlink, never owned by another uid, never group/other
/// accessible (tightened when we own it, refused otherwise).
fn ensure_admin_dir(work_dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match std::fs::symlink_metadata(work_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(work_dir)
                .with_context(|| format!("create admin dir {}", work_dir.display()))?;
            std::fs::set_permissions(work_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e).with_context(|| format!("stat {}", work_dir.display())),
        Ok(_) => {}
    }
    let meta = std::fs::symlink_metadata(work_dir)
        .with_context(|| format!("stat {}", work_dir.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing symlinked admin dir {}", work_dir.display());
    }
    if !meta.file_type().is_dir() {
        bail!("admin path {} is not a directory", work_dir.display());
    }
    if meta.uid() != unsafe { libc::geteuid() } {
        bail!(
            "refusing admin dir {} owned by uid {}",
            work_dir.display(),
            meta.uid()
        );
    }
    if meta.mode() & 0o777 & 0o077 != 0 {
        std::fs::set_permissions(
            work_dir,
            std::fs::Permissions::from_mode(meta.mode() & 0o777 & !0o077),
        )?;
    }
    Ok(())
}

/// Remove a stale socket, refuse anything else. A connect that succeeds
/// means a live listener owns the path (never unlink it); a refused
/// connection on a socket file is the only removable case. Non-sockets and
/// symlinks are refused, never touched.
fn remove_stale_socket(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let meta = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        Ok(meta) => meta,
    };
    if meta.file_type().is_symlink() {
        bail!("refusing symlinked admin socket {}", path.display());
    }
    if !meta.file_type().is_socket() {
        bail!("admin socket path {} is not a socket", path.display());
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => bail!("admin socket {} is already live", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)
                .with_context(|| format!("remove stale admin socket {}", path.display()))?;
            Ok(())
        }
        Err(e) => bail!("probe admin socket {}: {e}", path.display()),
    }
}

fn bind_admin_socket(path: &Path) -> anyhow::Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !meta.file_type().is_socket()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o600
    {
        bail!(
            "admin socket {} failed ownership validation",
            path.display()
        );
    }
    Ok(listener)
}

/// Create the dir, bind, chmod 0600 and validate ownership synchronously —
/// a bad `work_dir` fails the boot — then spawn the accept loop.
/// `on_mutation` fires after every successful state-changing op.
/// `api_origin` is the public API origin (`https://api.<base>`): `init`
/// and `recover` print Noite ID links against it.
pub fn launch_admin_socket(
    pool: SqlitePool,
    work_dir: &Path,
    api_origin: String,
    on_mutation: impl Fn() + Send + Sync + 'static,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    ensure_admin_dir(work_dir)?;
    let path = admin_socket_path(work_dir);
    let listener = bind_admin_socket(&path)?;
    let on_mutation: Arc<dyn Fn() + Send + Sync> = Arc::new(on_mutation);
    Ok(tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::error!(%error, "local admin socket stopped accepting connections");
                    break;
                }
            };
            let pool = pool.clone();
            let on_mutation = on_mutation.clone();
            let api_origin = api_origin.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_admin_conn(&pool, stream, &on_mutation, &api_origin).await {
                    tracing::warn!(error = format!("{e:#}"), "admin socket request failed");
                }
            });
        }
    }))
}

/// One local-CLI invocation over the socket. Never opens the database.
pub async fn run_admin(work_dir: &Path, args: &[String]) -> anyhow::Result<()> {
    let op = parse_op(args)?;
    let mut stream = UnixStream::connect(admin_socket_path(work_dir))
        .await
        .with_context(|| "connect admin socket (is the runner running?)")?;
    stream
        .write_all(&serde_json::to_vec(&op.to_json())?)
        .await?;
    stream.shutdown().await?;
    let mut out = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        stream.read_to_end(&mut out),
    )
    .await
    .context("admin socket timed out")?
    .context("read admin response")?;
    let response: serde_json::Value = serde_json::from_slice(&out).context("admin response")?;
    if response.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let detail = response
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        bail!("{detail}");
    }
    let result = response.get("result").cloned().unwrap_or_default();
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn handle_admin_conn(
    pool: &SqlitePool,
    stream: UnixStream,
    on_mutation: &Arc<dyn Fn() + Send + Sync>,
    api_origin: &str,
) -> anyhow::Result<()> {
    // The 0600 socket plus the private dir are the authentication: only our
    // own uid may hold a connected fd. Anything else is refused outright.
    let cred = stream.peer_cred().context("admin peer credentials")?;
    if cred.uid() != unsafe { libc::geteuid() } {
        bail!("admin socket refused uid {}", cred.uid());
    }
    let (reader, mut writer) = stream.into_split();
    let mut buf = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        reader.take(65537).read_to_end(&mut buf),
    )
    .await
    .context("admin request timed out")?
    .context("read admin request")?;
    if buf.len() > 65536 {
        bail!("admin request exceeds 64 KiB");
    }
    let request: serde_json::Value = serde_json::from_slice(&buf).context("admin request")?;
    let reply = match Op::from_json(&request) {
        Ok(op) => {
            // The master key loads lazily and only for the op that needs
            // it: every other op works with no key on disk, and a key
            // that will not load fails the reissue closed here.
            let loaded;
            let master = if matches!(op, Op::Reissue) {
                match load_process_master_key() {
                    Ok(key) => {
                        loaded = key;
                        Some(&loaded)
                    }
                    Err(error) => {
                        let reply =
                            serde_json::json!({ "ok": false, "error": format!("{error:#}") });
                        writer.write_all(&serde_json::to_vec(&reply)?).await?;
                        return Ok(());
                    }
                }
            } else {
                None
            };
            match exec_op(pool, &op, "admin:socket", master, Some(api_origin)).await {
                Ok((result, mutated)) => {
                    if mutated {
                        on_mutation();
                    }
                    serde_json::json!({ "ok": true, "result": result })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
            }
        }
        Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
    };
    writer.write_all(&serde_json::to_vec(&reply)?).await?;
    Ok(())
}

/// Pairing-route entry for the OAuth follow-up: audited approval redemption.
/// Takes `Option<&str>` so route extractors pass their verifier straight
/// through — but S256 is mandatory at redemption, so a missing verifier is
/// refused outright, never a bare-code bypass.
pub async fn redeem_approval(
    pool: &SqlitePool,
    actor: &str,
    code: &str,
    verifier: Option<&str>,
) -> Result<(GrantMeta, String), ConsumeError> {
    match verifier {
        Some(verifier) => consume_approval(pool, actor, code, verifier).await,
        None => {
            super::approve::refused_audit(pool, actor).await;
            Err(ConsumeError::InvalidVerifier)
        }
    }
}

/// One admin verb with its arguments, shared by the local executor and the
/// socket client/server so the two can never drift apart.
enum Op {
    Init {
        display: String,
    },
    PrincipalCreate {
        kind: String,
        display: String,
    },
    PrincipalDisable {
        principal: String,
    },
    PrincipalEnable {
        principal: String,
    },
    GrantCreate(Box<NewGrantOp>),
    GrantList {
        principal: Option<String>,
    },
    GrantRevoke {
        id: String,
    },
    Invite(Box<NewInviteOp>),
    Link {
        principal: String,
    },
    Recover {
        principal: Option<String>,
        display: String,
    },
    OidcTrustAdd(Box<NewTrustOp>),
    OidcTrustList,
    OidcTrustRemove {
        id: String,
    },
    ApproveCreate(Box<NewApprovalOp>),
    Reissue,
    SourceStatus,
    SourcePurgeLegacy,
}

struct NewGrantOp {
    principal: String,
    scopes: Vec<Scope>,
    resource: Resource,
    ttl_secs: Option<i64>,
    label: String,
}

struct NewInviteOp {
    scopes: Vec<Scope>,
    resource: Resource,
    ttl_secs: i64,
    label: String,
    display: String,
    email: String,
}

/// A parsed `oidc-trust add`: the repository binding plus the grant shape.
/// Validation lives in [`super::oidc::validate_new_policy`]; parsing here
/// only shapes the words.
struct NewTrustOp {
    repository: String,
    repository_id: Option<i64>,
    ref_pattern: Option<String>,
    environment_pattern: Option<String>,
    job_workflow_ref_pattern: Option<String>,
    scopes: Vec<Scope>,
    resource: Resource,
    label: String,
}

struct NewApprovalOp {
    principal: String,
    scopes: Vec<Scope>,
    resource: Resource,
    ttl_secs: i64,
    grant_ttl_secs: i64,
    challenge: String,
}

/// Parsed CLI words: valued flags, valueless flags, and positionals.
struct CliArgs {
    values: std::collections::HashMap<String, Vec<String>>,
    present: std::collections::HashSet<String>,
    positional: Vec<String>,
}

/// Split one op's words strictly. Unknown `--flags` are refused outright —
/// a typo must never silently widen a grant — valued singletons reject
/// duplicates, and ops that take no positionals refuse them.
fn split_args(
    rest: &[String],
    valued: &[&str],
    valueless: &[&str],
    repeatable: &[&str],
    allow_positional: bool,
) -> anyhow::Result<CliArgs> {
    let mut values = std::collections::HashMap::new();
    let mut present = std::collections::HashSet::new();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if let Some(name) = token.strip_prefix("--") {
            if valueless.contains(&name) {
                if !present.insert(name.to_string()) {
                    bail!("duplicate flag --{name}");
                }
                i += 1;
                continue;
            }
            if !valued.contains(&name) {
                bail!("unknown flag --{name}");
            }
            i += 1;
            let value = rest
                .get(i)
                .with_context(|| format!("--{name} needs a value"))?
                .clone();
            let entry: &mut Vec<String> = values.entry(name.to_string()).or_default();
            if !entry.is_empty() && !repeatable.contains(&name) {
                bail!("duplicate flag --{name}");
            }
            entry.push(value);
            i += 1;
            continue;
        }
        if !allow_positional {
            bail!("unexpected argument `{token}`");
        }
        positional.push(token.clone());
        i += 1;
    }
    Ok(CliArgs {
        values,
        present,
        positional,
    })
}

fn one(args: &CliArgs, name: &str) -> Option<String> {
    args.values.get(name).and_then(|v| v.first()).cloned()
}

fn many(args: &CliArgs, name: &str) -> Vec<String> {
    args.values.get(name).cloned().unwrap_or_default()
}

fn has(args: &CliArgs, name: &str) -> bool {
    args.present.contains(name)
}

fn parse_scopes(values: &[String]) -> anyhow::Result<Vec<Scope>> {
    let mut scopes = Vec::new();
    for value in values {
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            scopes.push(Scope::parse(part).with_context(|| {
                format!("unknown scope `{part}` (one of: {})", Scope::ALL.join(", "))
            })?);
        }
    }
    if scopes.is_empty() {
        bail!(
            "at least one --scope is required (one of: {})",
            Scope::ALL.join(", ")
        );
    }
    Ok(scopes)
}

/// The granted resource, always explicit: `--instance` for the whole
/// instance, or `--project <id>` (plus optional `--target <id>`). There is
/// no default — a missing selector fails instead of silently widening a
/// project grant into an instance one.
fn parse_resource(args: &CliArgs) -> anyhow::Result<Resource> {
    let instance = has(args, "instance");
    let project = one(args, "project");
    let target = one(args, "target");
    match (instance, project, target) {
        (true, None, None) => Ok(Resource::Instance),
        (false, Some(project_id), None) => Ok(Resource::Project { project_id }),
        (false, Some(project_id), Some(target_id)) => Ok(Resource::Target {
            project_id,
            target_id,
        }),
        (false, None, Some(_)) => bail!("--target needs --project"),
        (false, None, None) => {
            bail!("grant scope is required: --instance or --project <id> [--target <id>]")
        }
        (true, _, _) => bail!("--instance conflicts with --project/--target"),
    }
}

fn parse_ttl(args: &CliArgs, default: Option<i64>) -> anyhow::Result<Option<i64>> {
    match one(args, "ttl-secs") {
        None => Ok(default),
        Some(raw) => {
            let secs: i64 = raw.parse().with_context(|| "--ttl-secs needs an integer")?;
            if secs <= 0 {
                bail!("--ttl-secs must be positive");
            }
            Ok(Some(secs))
        }
    }
}

fn expires_at(ttl_secs: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(ttl_secs))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_op(args: &[String]) -> anyhow::Result<Op> {
    let (head, rest) = args.split_first().context(USAGE)?;
    match head.as_str() {
        "init" => {
            // Bootstrap is operator-only: anything else is created after
            // bootstrap with `principal create`. `--kind` is gone entirely —
            // the strict parser rejects it as unknown.
            let parsed = split_args(rest, &["display"], &[], &[], false)?;
            Ok(Op::Init {
                display: one(&parsed, "display").unwrap_or_else(|| "operator".to_string()),
            })
        }
        "principal" => {
            let (sub, rest) = rest.split_first().context(USAGE)?;
            match sub.as_str() {
                "create" => {
                    let parsed = split_args(rest, &["kind", "display"], &[], &[], false)?;
                    let kind = one(&parsed, "kind").unwrap_or_else(|| "operator".to_string());
                    let display = one(&parsed, "display").unwrap_or(kind.clone());
                    Ok(Op::PrincipalCreate { kind, display })
                }
                "disable" => {
                    let parsed = split_args(rest, &["principal"], &[], &[], false)?;
                    Ok(Op::PrincipalDisable {
                        principal: one(&parsed, "principal")
                            .context("principal disable needs --principal")?,
                    })
                }
                "enable" => {
                    let parsed = split_args(rest, &["principal"], &[], &[], false)?;
                    Ok(Op::PrincipalEnable {
                        principal: one(&parsed, "principal")
                            .context("principal enable needs --principal")?,
                    })
                }
                _ => bail!("{USAGE}"),
            }
        }
        "grant" => {
            let (sub, rest) = rest.split_first().context(USAGE)?;
            match sub.as_str() {
                "create" => {
                    let parsed = split_args(
                        rest,
                        &[
                            "principal",
                            "scope",
                            "project",
                            "target",
                            "ttl-secs",
                            "label",
                        ],
                        &["instance"],
                        &["scope"],
                        false,
                    )?;
                    Ok(Op::GrantCreate(Box::new(NewGrantOp {
                        principal: one(&parsed, "principal")
                            .context("grant create needs --principal")?,
                        scopes: parse_scopes(&many(&parsed, "scope"))?,
                        resource: parse_resource(&parsed)?,
                        ttl_secs: parse_ttl(&parsed, None)?,
                        label: one(&parsed, "label").unwrap_or_default(),
                    })))
                }
                "list" => {
                    let parsed = split_args(rest, &["principal"], &[], &[], false)?;
                    Ok(Op::GrantList {
                        principal: one(&parsed, "principal"),
                    })
                }
                "revoke" => {
                    let parsed = split_args(rest, &["id"], &[], &[], true)?;
                    let from_flag = one(&parsed, "id");
                    let id = parsed
                        .positional
                        .first()
                        .or(from_flag.as_ref())
                        .context("grant revoke needs a grant id")?
                        .clone();
                    Ok(Op::GrantRevoke { id })
                }
                _ => bail!("{USAGE}"),
            }
        }
        "invite" => {
            let parsed = split_args(
                rest,
                &[
                    "scope", "project", "target", "ttl-secs", "label", "display", "email",
                ],
                &["instance"],
                &["scope"],
                false,
            )?;
            let ttl_secs =
                parse_ttl(&parsed, Some(INVITATION_TTL_SECS))?.unwrap_or(INVITATION_TTL_SECS);
            Ok(Op::Invite(Box::new(NewInviteOp {
                scopes: parse_scopes(&many(&parsed, "scope"))?,
                resource: parse_resource(&parsed)?,
                ttl_secs,
                label: one(&parsed, "label").unwrap_or_default(),
                display: one(&parsed, "display").unwrap_or_default(),
                email: one(&parsed, "email").unwrap_or_default(),
            })))
        }
        "link" => {
            let parsed = split_args(rest, &["principal"], &[], &[], true)?;
            Ok(Op::Link {
                principal: one(&parsed, "principal").context("link needs --principal")?,
            })
        }
        "recover" => {
            let parsed = split_args(rest, &["principal", "display"], &[], &[], false)?;
            Ok(Op::Recover {
                principal: one(&parsed, "principal"),
                display: one(&parsed, "display")
                    .unwrap_or_else(|| "recovered-operator".to_string()),
            })
        }
        "reissue" => {
            let parsed = split_args(rest, &[], &[], &[], false)?;
            if !parsed.positional.is_empty() {
                bail!("{USAGE}");
            }
            Ok(Op::Reissue)
        }
        "source" => {
            let (sub, rest) = rest.split_first().context(USAGE)?;
            match sub.as_str() {
                "status" => {
                    let parsed = split_args(rest, &[], &[], &[], false)?;
                    if !parsed.positional.is_empty() {
                        bail!("{USAGE}");
                    }
                    Ok(Op::SourceStatus)
                }
                "purge-legacy" => {
                    let parsed = split_args(rest, &[], &[], &[], false)?;
                    if !parsed.positional.is_empty() {
                        bail!("{USAGE}");
                    }
                    Ok(Op::SourcePurgeLegacy)
                }
                _ => bail!("{USAGE}"),
            }
        }
        "approve" => {
            let (sub, rest) = rest.split_first().context(USAGE)?;
            match sub.as_str() {
                "create" => {
                    let parsed = split_args(
                        rest,
                        &[
                            "principal",
                            "scope",
                            "project",
                            "target",
                            "ttl-secs",
                            "challenge",
                        ],
                        &["instance"],
                        &["scope"],
                        false,
                    )?;
                    // `--ttl-secs` bounds the minted grant (stack spec §4.4:
                    // 24 h by default); the code itself never outlives 10 min.
                    let grant_ttl_secs = parse_ttl(&parsed, Some(DEFAULT_PAIRING_GRANT_TTL_SECS))?
                        .unwrap_or(DEFAULT_PAIRING_GRANT_TTL_SECS);
                    Ok(Op::ApproveCreate(Box::new(NewApprovalOp {
                        principal: one(&parsed, "principal")
                            .context("approve create needs --principal")?,
                        scopes: parse_scopes(&many(&parsed, "scope"))?,
                        resource: parse_resource(&parsed)?,
                        ttl_secs: grant_ttl_secs.min(600),
                        grant_ttl_secs,
                        challenge: one(&parsed, "challenge")
                            .context("approve create needs --challenge (S256 PKCE challenge)")?,
                    })))
                }
                _ => bail!("{USAGE}"),
            }
        }
        "oidc-trust" => {
            let (sub, rest) = rest.split_first().context(USAGE)?;
            match sub.as_str() {
                "add" => {
                    let parsed = split_args(
                        rest,
                        &[
                            "repository",
                            "repository-id",
                            "ref",
                            "environment",
                            "job-workflow-ref",
                            "scope",
                            "project",
                            "target",
                            "label",
                        ],
                        &["instance"],
                        &["scope"],
                        false,
                    )?;
                    let repository_id =
                        match one(&parsed, "repository-id") {
                            None => None,
                            Some(raw) => Some(raw.parse::<i64>().ok().filter(|n| *n > 0).context(
                                "oidc-trust add needs --repository-id <positive integer>",
                            )?),
                        };
                    Ok(Op::OidcTrustAdd(Box::new(NewTrustOp {
                        repository: one(&parsed, "repository")
                            .context("oidc-trust add needs --repository <owner/repo>")?,
                        repository_id,
                        ref_pattern: one(&parsed, "ref"),
                        environment_pattern: one(&parsed, "environment"),
                        job_workflow_ref_pattern: one(&parsed, "job-workflow-ref"),
                        scopes: parse_scopes(&many(&parsed, "scope"))?,
                        resource: parse_resource(&parsed)?,
                        label: one(&parsed, "label").unwrap_or_default(),
                    })))
                }
                "list" => {
                    let parsed = split_args(rest, &[], &[], &[], false)?;
                    if !parsed.positional.is_empty() {
                        bail!("{USAGE}");
                    }
                    Ok(Op::OidcTrustList)
                }
                "remove" => {
                    let parsed = split_args(rest, &["id"], &[], &[], true)?;
                    let id = parsed
                        .positional
                        .first()
                        .or(parsed.values.get("id").and_then(|v| v.first()))
                        .context("oidc-trust remove needs a policy id")?
                        .clone();
                    Ok(Op::OidcTrustRemove { id })
                }
                _ => bail!("{USAGE}"),
            }
        }
        _ => bail!("{USAGE}"),
    }
}

fn scopes_wire(scopes: &[Scope]) -> Vec<&str> {
    scopes.iter().map(|scope| scope.as_str()).collect()
}

fn resource_wire(resource: &Resource) -> serde_json::Value {
    let (resource_type, project_id, target_id) = resource.parts();
    serde_json::json!({
        "type": resource_type,
        "project_id": project_id,
        "target_id": target_id,
    })
}

fn resource_from_json(value: &serde_json::Value) -> anyhow::Result<Resource> {
    let resource_type = value
        .get("type")
        .and_then(|v| v.as_str())
        .context("resource type")?;
    let project = value
        .get("project_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let target = value
        .get("target_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Resource::read(resource_type, project, target).context("resource")
}

fn scopes_from_json(value: &serde_json::Value) -> anyhow::Result<Vec<Scope>> {
    let names = value
        .as_array()
        .context("scopes")?
        .iter()
        .map(|v| v.as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>();
    parse_scopes(&names)
}

impl Op {
    fn name(&self) -> &'static str {
        match self {
            Self::Init { .. } => "init",
            Self::PrincipalCreate { .. } => "principal-create",
            Self::PrincipalDisable { .. } => "principal-disable",
            Self::PrincipalEnable { .. } => "principal-enable",
            Self::GrantCreate(_) => "grant-create",
            Self::GrantList { .. } => "grant-list",
            Self::GrantRevoke { .. } => "grant-revoke",
            Self::Invite(_) => "invite",
            Self::Link { .. } => "link",
            Self::Recover { .. } => "recover",
            Self::OidcTrustAdd(_) => "oidc-trust-add",
            Self::OidcTrustList => "oidc-trust-list",
            Self::OidcTrustRemove { .. } => "oidc-trust-remove",
            Self::ApproveCreate(_) => "approve-create",
            Self::Reissue => "reissue",
            Self::SourceStatus => "source-status",
            Self::SourcePurgeLegacy => "source-purge-legacy",
        }
    }

    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Init { display } => {
                serde_json::json!({ "op": self.name(), "display": display })
            }
            Self::PrincipalCreate { kind, display } => {
                serde_json::json!({ "op": self.name(), "kind": kind, "display": display })
            }
            Self::PrincipalDisable { principal } => {
                serde_json::json!({ "op": self.name(), "principal": principal })
            }
            Self::PrincipalEnable { principal } => {
                serde_json::json!({ "op": self.name(), "principal": principal })
            }
            Self::GrantCreate(g) => serde_json::json!({
                "op": self.name(),
                "principal": g.principal,
                "scopes": scopes_wire(&g.scopes),
                "resource": resource_wire(&g.resource),
                "ttl_secs": g.ttl_secs,
                "label": g.label,
            }),
            Self::GrantList { principal } => {
                serde_json::json!({ "op": self.name(), "principal": principal })
            }
            Self::GrantRevoke { id } => serde_json::json!({ "op": self.name(), "id": id }),
            Self::Invite(i) => serde_json::json!({
                "op": self.name(),
                "scopes": scopes_wire(&i.scopes),
                "resource": resource_wire(&i.resource),
                "ttl_secs": i.ttl_secs,
                "label": i.label,
                "display": i.display,
                "email": i.email,
            }),
            Self::Link { principal } => {
                serde_json::json!({ "op": self.name(), "principal": principal })
            }
            Self::Recover { principal, display } => {
                serde_json::json!({ "op": self.name(), "principal": principal, "display": display })
            }
            Self::ApproveCreate(a) => serde_json::json!({
                "op": self.name(),
                "principal": a.principal,
                "scopes": scopes_wire(&a.scopes),
                "resource": resource_wire(&a.resource),
                "ttl_secs": a.ttl_secs,
                "grant_ttl_secs": a.grant_ttl_secs,
                "challenge": a.challenge,
            }),
            Self::Reissue => serde_json::json!({ "op": self.name() }),
            Self::SourceStatus => serde_json::json!({ "op": self.name() }),
            Self::SourcePurgeLegacy => serde_json::json!({ "op": self.name() }),
            Self::OidcTrustAdd(t) => serde_json::json!({
                "op": self.name(),
                "repository": t.repository,
                "repository_id": t.repository_id,
                "ref_pattern": t.ref_pattern,
                "environment_pattern": t.environment_pattern,
                "job_workflow_ref_pattern": t.job_workflow_ref_pattern,
                "scopes": scopes_wire(&t.scopes),
                "resource": resource_wire(&t.resource),
                "label": t.label,
            }),
            Self::OidcTrustList => serde_json::json!({ "op": self.name() }),
            Self::OidcTrustRemove { id } => serde_json::json!({ "op": self.name(), "id": id }),
        }
    }

    fn from_json(value: &serde_json::Value) -> anyhow::Result<Self> {
        let op = value.get("op").and_then(|v| v.as_str()).context(USAGE)?;
        let str_field = |name: &str| -> anyhow::Result<String> {
            value
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .context(USAGE)
        };
        let opt_str = |name: &str| -> Option<String> {
            value.get(name).and_then(|v| v.as_str()).map(str::to_string)
        };
        match op {
            "init" => Ok(Self::Init {
                display: opt_str("display").unwrap_or_else(|| "operator".to_string()),
            }),
            "principal-create" => Ok(Self::PrincipalCreate {
                kind: opt_str("kind").unwrap_or_else(|| "operator".to_string()),
                display: opt_str("display").unwrap_or_else(|| "operator".to_string()),
            }),
            "principal-disable" => Ok(Self::PrincipalDisable {
                principal: str_field("principal")?,
            }),
            "principal-enable" => Ok(Self::PrincipalEnable {
                principal: str_field("principal")?,
            }),
            "grant-create" => Ok(Self::GrantCreate(Box::new(NewGrantOp {
                principal: str_field("principal")?,
                scopes: scopes_from_json(value.get("scopes").context(USAGE)?)?,
                resource: resource_from_json(value.get("resource").context(USAGE)?)?,
                ttl_secs: value.get("ttl_secs").and_then(|v| v.as_i64()),
                label: opt_str("label").unwrap_or_default(),
            }))),
            "grant-list" => Ok(Self::GrantList {
                principal: opt_str("principal"),
            }),
            "grant-revoke" => Ok(Self::GrantRevoke {
                id: str_field("id")?,
            }),
            "invite" => Ok(Self::Invite(Box::new(NewInviteOp {
                scopes: scopes_from_json(value.get("scopes").context(USAGE)?)?,
                resource: resource_from_json(value.get("resource").context(USAGE)?)?,
                ttl_secs: value
                    .get("ttl_secs")
                    .and_then(|v| v.as_i64())
                    .filter(|n| *n > 0)
                    .unwrap_or(INVITATION_TTL_SECS),
                label: opt_str("label").unwrap_or_default(),
                display: opt_str("display").unwrap_or_default(),
                email: opt_str("email").unwrap_or_default(),
            }))),
            "link" => Ok(Self::Link {
                principal: str_field("principal")?,
            }),
            "recover" => Ok(Self::Recover {
                principal: opt_str("principal"),
                display: opt_str("display").unwrap_or_else(|| "recovered-operator".to_string()),
            }),
            "approve-create" => Ok(Self::ApproveCreate(Box::new(NewApprovalOp {
                principal: str_field("principal")?,
                scopes: scopes_from_json(value.get("scopes").context(USAGE)?)?,
                resource: resource_from_json(value.get("resource").context(USAGE)?)?,
                ttl_secs: value
                    .get("ttl_secs")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(600),
                grant_ttl_secs: value
                    .get("grant_ttl_secs")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(DEFAULT_PAIRING_GRANT_TTL_SECS),
                challenge: str_field("challenge")?,
            }))),
            "oidc-trust-add" => Ok(Self::OidcTrustAdd(Box::new(NewTrustOp {
                repository: str_field("repository")?,
                repository_id: value.get("repository_id").and_then(|v| v.as_i64()),
                ref_pattern: opt_str("ref_pattern"),
                environment_pattern: opt_str("environment_pattern"),
                job_workflow_ref_pattern: opt_str("job_workflow_ref_pattern"),
                scopes: scopes_from_json(value.get("scopes").context(USAGE)?)?,
                resource: resource_from_json(value.get("resource").context(USAGE)?)?,
                label: opt_str("label").unwrap_or_default(),
            }))),
            "oidc-trust-list" => Ok(Self::OidcTrustList),
            "oidc-trust-remove" => Ok(Self::OidcTrustRemove {
                id: str_field("id")?,
            }),
            "reissue" => Ok(Self::Reissue),
            "source-status" => Ok(Self::SourceStatus),
            "source-purge-legacy" => Ok(Self::SourcePurgeLegacy),
            _ => bail!("{USAGE}"),
        }
    }
}

fn grant_wire(meta: &GrantMeta) -> serde_json::Value {
    let (resource_type, project_id, target_id) = meta.resource.parts();
    serde_json::json!({
        "id": meta.id,
        "principal_id": meta.principal_id,
        "label": meta.label,
        "scopes": scopes_wire(&meta.scopes),
        "resource_type": resource_type,
        "project_id": project_id,
        "target_id": target_id,
        "expires_at": meta.expires_at,
        "revoked_at": meta.revoked_at,
        "created_at": meta.created_at,
        "kind": meta.kind.as_str(),
    })
}

/// One trust policy without secrets (policies hold none — the secret is the
/// GitHub-issued ID token, verified per exchange).
fn policy_wire(policy: &super::oidc::TrustPolicy) -> serde_json::Value {
    let (resource_type, project_id, target_id) = policy.resource.parts();
    serde_json::json!({
        "id": policy.id,
        "principal_id": policy.principal_id,
        "label": policy.label,
        "repository": policy.repository,
        "repository_id": policy.repository_id,
        "ref_pattern": policy.ref_pattern,
        "environment_pattern": policy.environment_pattern,
        "job_workflow_ref_pattern": policy.job_workflow_ref_pattern,
        "scopes": scopes_wire(&policy.scopes),
        "resource_type": resource_type,
        "project_id": project_id,
        "target_id": target_id,
        "created_at": policy.created_at,
    })
}

/// Execute one op. Reads run on the pool; every mutation runs under the
/// [`ADMIN_MUTATE`] fence in one `BEGIN IMMEDIATE` transaction, so the
/// check and its writes are atomic. Returns the response payload plus
/// whether state mutated (the socket server fires `on_mutation` on `true`).
/// `api_origin` is `Some` on the socket path (the daemon knows it) and
/// `None` in tests: `init` and `recover` still mint their token, they just
/// omit the full URL.
async fn exec_op(
    pool: &SqlitePool,
    op: &Op,
    actor: &str,
    master: Option<&MasterKey>,
    api_origin: Option<&str>,
) -> anyhow::Result<(serde_json::Value, bool)> {
    if let Op::OidcTrustList = op {
        let policies = super::oidc::list_policies(pool).await?;
        return Ok((
            serde_json::json!({ "policies": policies.iter().map(policy_wire).collect::<Vec<_>>() }),
            false,
        ));
    }
    if let Op::GrantList { principal } = op {
        let grants = list_grants(pool, principal.as_deref()).await?;
        return Ok((
            serde_json::json!({ "grants": grants.iter().map(grant_wire).collect::<Vec<_>>() }),
            false,
        ));
    }
    // Reissue owns its own [`db::mutate_fence`] inside
    // [`crate::credentials::reissue_undecryptable`], so it runs
    // outside the [`ADMIN_MUTATE`] transaction below — nesting the two
    // fences could deadlock. Like every other mutation it reports `true`
    // so the socket server marks state sync dirty.
    if let Op::Reissue = op {
        return Ok((exec_reissue(pool, master).await?, true));
    }
    // The legacy migration read: per-project import state. Read-only, like
    // the grant list above.
    if let Op::SourceStatus = op {
        let rows = crate::source::import::list_rows(pool).await?;
        return Ok((
            serde_json::json!({
                "projects": rows
                    .iter()
                    .map(|row| serde_json::json!({
                        "app_id": row.app_id,
                        "slug": row.slug,
                        "state": row.state.as_str(),
                        "detail": row.detail,
                        "updated_at": row.updated_at,
                    }))
                    .collect::<Vec<_>>(),
            }),
            false,
        ));
    }
    // The legacy prefix purge mutates the bucket, not the database, so it
    // runs outside the transaction — but under the mutate fence, so two
    // operators cannot wipe the same prefix concurrently.
    if let Op::SourcePurgeLegacy = op {
        let _guard = ADMIN_MUTATE.lock().await;
        return Ok((exec_source_purge(pool).await?, true));
    }
    let _guard = ADMIN_MUTATE.lock().await;
    let mut tx = begin_immediate(pool).await.context("admin db")?;
    // The guard drops on every path below: success commits explicitly,
    // anything else rolls back when the transaction drops — a cancelled
    // task can never hand an open transaction back to the pool.
    let value = mutate_in(&mut tx, op, actor, api_origin).await?;
    tx.commit().await.context("admin db")?;
    Ok((value, true))
}

/// Explicit operator reissue of sealed rows that no longer open under the
/// loaded instance master key (a KEK change, or rows sealed before the
/// master-key migration). Fails closed without a master key: `None`
/// refuses instead of minting or touching anything.
async fn exec_reissue(
    pool: &SqlitePool,
    master: Option<&MasterKey>,
) -> anyhow::Result<serde_json::Value> {
    let master =
        master.context("instance master key is not loaded; refusing sealed-credential reissue")?;
    let mut cfg = crate::config::Config::from_env().context("process config")?;
    cfg.master_key = Some(master.clone());
    let report = crate::credentials::reissue_undecryptable(pool, &cfg).await?;
    Ok(serde_json::json!({
        "scoped_marked_revoking": report.scoped_marked_revoking,
        "operator_tokens_dropped": report.operator_tokens_dropped,
    }))
}

/// Delete the legacy `git/<slug>/` prefixes after a verified migration.
/// Builds the daemon process config the way the boot does (environment plus
/// the instance master key): the purge needs sealed platform credentials
/// (operator token, bucket keys), and the socket daemon holds no `Config`.
async fn exec_source_purge(pool: &SqlitePool) -> anyhow::Result<serde_json::Value> {
    use crate::credentials::master_key::{load_or_init, PriorState};
    let mut cfg = crate::config::Config::from_env().context("process config")?;
    let db_file = cfg
        .database_url
        .strip_prefix("sqlite:")
        .and_then(|s| s.split('?').next())
        .unwrap_or("");
    let db_path = Path::new(db_file);
    let data_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&cfg.work_dir));
    let fresh = std::fs::metadata(db_path)
        .map(|m| m.len() == 0)
        .unwrap_or(true);
    let prior = if fresh {
        PriorState::Fresh
    } else {
        PriorState::HasEncryptedData
    };
    cfg.master_key = Some(load_or_init(&data_dir, prior)?.key);
    let purged = crate::source::import::purge_legacy(pool, &cfg).await?;
    Ok(serde_json::json!({
        "purged": purged
            .iter()
            .map(|p| serde_json::json!({ "app_id": p.app_id, "slug": p.slug }))
            .collect::<Vec<_>>(),
        "count": purged.len(),
    }))
}

/// Load the instance master key the same way the daemon boot does
/// (`NOITE_MASTER_KEY` or the generated `<db-dir>/master.key`, via
/// [`crate::credentials::master_key::load_or_init`]): the admin socket server
/// holds no `Config`, so the reissue op re-derives it from process config
/// per connection. Any failure (missing or rotated key while sealed data
/// exists) fails the reissue closed.
fn load_process_master_key() -> anyhow::Result<MasterKey> {
    use crate::credentials::master_key::{load_or_init, PriorState};
    let cfg = crate::config::Config::from_env().context("process config")?;
    let db_file = cfg
        .database_url
        .strip_prefix("sqlite:")
        .and_then(|s| s.split('?').next())
        .unwrap_or("");
    let db_path = Path::new(db_file);
    let data_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&cfg.work_dir));
    let fresh = std::fs::metadata(db_path)
        .map(|m| m.len() == 0)
        .unwrap_or(true);
    let prior = if fresh {
        PriorState::Fresh
    } else {
        PriorState::HasEncryptedData
    };
    Ok(load_or_init(&data_dir, prior)?.key)
}

/// Derive the Noite ID origin from the API origin (`api.<base>` →
/// `id.<base>`), so admin links print against the identity host.
fn identity_origin_from_api(api_origin: Option<&str>) -> Option<String> {
    let url = reqwest::Url::parse(api_origin?).ok()?;
    let host = url.host_str()?;
    let rest = host.strip_prefix("api.")?;
    let id_host = format!("id.{rest}");
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{id_host}{port}", url.scheme()))
}

/// One mutating op inside the caller's `BEGIN IMMEDIATE` transaction:
/// principal, grant, and audit rows commit together or not at all.
/// `api_origin` feeds the Noite ID links `init` and `recover` print.
async fn mutate_in(
    conn: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    op: &Op,
    actor: &str,
    api_origin: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    match op {
        // Reissue never reaches the transaction: `exec_op` runs it outside
        // the [`ADMIN_MUTATE`] fence, next to its own `db::mutate_fence`.
        Op::Reissue => bail!("reissue runs outside the admin transaction"),
        Op::OidcTrustList => bail!("oidc-trust list is not a mutation"),
        Op::SourceStatus | Op::SourcePurgeLegacy => {
            bail!("source status/purge-legacy run outside the admin transaction")
        }
        Op::Init { display } => {
            // Bootstrap is operator-only by construction: other kinds are
            // created after bootstrap with `principal create`.
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
                .fetch_one(&mut **conn)
                .await?;
            if count > 0 {
                bail!("already initialized: principals exist; use `grant create` or `recover`");
            }
            let principal_id = new_id();
            create_principal(&mut **conn, &principal_id, "operator", display).await?;
            // Standing first: the entitlement records what the operator
            // holds. The bearer below is the headless bootstrap only.
            create_entitlement(
                &mut **conn,
                &NewEntitlement {
                    principal_id: principal_id.clone(),
                    label: "bootstrap".to_string(),
                    scopes: vec![Scope::InstanceAdmin],
                    resource: Resource::Instance,
                },
            )
            .await?;
            let (meta, bearer) = create_grant_with_origin(
                &mut **conn,
                &NewGrant {
                    principal_id: principal_id.clone(),
                    label: "bootstrap".to_string(),
                    scopes: vec![Scope::InstanceAdmin],
                    resource: Resource::Instance,
                    expires_at: None,
                },
                "manual",
            )
            .await?;
            // The bearer keeps headless use working; the Noite ID link
            // creates or claims the operator's identity account.
            let invitation = operator::create_invitation(
                conn,
                NewInvitation {
                    principal_id: Some(&principal_id),
                    display,
                    scopes: &[],
                    resource: &Resource::Instance,
                    label: "bootstrap",
                    email: "",
                    name: display,
                    groups: &[],
                    ttl_secs: BOOTSTRAP_TTL_SECS,
                },
            )
            .await?;
            let invite_origin = identity_origin_from_api(api_origin);
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: meta.id.clone(),
                    action: "auth.init".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: vec![Scope::InstanceAdmin],
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({
                "principal_id": principal_id,
                "grant_id": meta.id,
                "bearer": bearer,
                "invitation_id": invitation.id,
                "invite_path": format!("/signup#{}", invitation.token),
                "invite_url": invite_origin.map(|o| format!("{o}/signup#{}", invitation.token)),
                "expires_at": invitation.expires_at,
            }))
        }
        Op::PrincipalCreate { kind, display } => {
            if !matches!(kind.as_str(), "operator" | "ci" | "agent" | "service") {
                bail!("--kind is one of operator|ci|agent|service");
            }
            let principal_id = new_id();
            create_principal(&mut **conn, &principal_id, kind, display).await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "principal.create".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: Vec::new(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "principal_id": principal_id }))
        }
        Op::PrincipalDisable { principal } => {
            // Bearer grants die in the same transaction (see
            // `disable_principal`); entitlements stay.
            if !disable_principal(&mut *conn, actor, principal).await? {
                bail!("unknown principal `{principal}`");
            }
            Ok(serde_json::json!({ "disabled": principal }))
        }
        Op::PrincipalEnable { principal } => {
            if !enable_principal(&mut *conn, actor, principal).await? {
                bail!("unknown principal `{principal}`");
            }
            Ok(serde_json::json!({ "enabled": principal }))
        }
        Op::GrantCreate(g) => {
            let kind: Option<String> = sqlx::query_scalar(
                "SELECT kind FROM principal WHERE id = ? AND disabled_at IS NULL",
            )
            .bind(&g.principal)
            .fetch_optional(&mut **conn)
            .await?;
            let kind = match kind.as_deref() {
                Some(kind) => kind,
                None => bail!("unknown or disabled principal `{}`", g.principal),
            };
            // `instance:admin` is the operator's break-glass scope: CI/agent
            // keys can hold project/target grants, never instance admin.
            if g.scopes.contains(&Scope::InstanceAdmin) && kind != "operator" {
                bail!("instance:admin requires an operator principal");
            }
            // A `service` principal holds exactly one shape: an instance
            // grant over the closed service set (stack spec §4.3). It never
            // holds `instance:admin` (refused above), never `project:sandbox`,
            // and never a project/target grant from this channel — those are
            // minted by itself through `POST /api/v1/grants`, scoped to the call.
            if kind == "service" {
                if g.scopes.contains(&Scope::ProjectSandbox) {
                    bail!("project:sandbox is never granted to a service principal");
                }
                if g.resource != Resource::Instance {
                    bail!(
                        "service principals hold instance grants; project grants are minted \
                         via POST /api/v1/grants"
                    );
                }
                for scope in &g.scopes {
                    if !Scope::SERVICE_INSTANCE_SCOPES.contains(scope) {
                        bail!(
                            "scope `{}` is outside the service closed set (one of: {})",
                            scope.as_str(),
                            Scope::SERVICE_INSTANCE_SCOPES
                                .iter()
                                .map(|scope| scope.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                }
            }
            // `instance:*` scopes live on instance grants only (for every
            // principal kind, not just `service`): a project/target grant
            // carrying one would authorize nothing through `allows`, so
            // refuse it here instead of storing a dead privilege.
            if g.resource != Resource::Instance && g.scopes.iter().any(Scope::is_instance) {
                bail!(
                    "instance:* scopes require --instance; project/target grants never carry them"
                );
            }
            let (meta, bearer) = create_grant_with_origin(
                &mut **conn,
                &NewGrant {
                    principal_id: g.principal.clone(),
                    label: g.label.clone(),
                    scopes: g.scopes.clone(),
                    resource: g.resource.clone(),
                    expires_at: g.ttl_secs.map(expires_at),
                },
                "manual",
            )
            .await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: meta.id.clone(),
                    action: "grant.create".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: g.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "grant_id": meta.id, "bearer": bearer }))
        }
        Op::GrantList { .. } => {
            // Handled in exec_op without a transaction; unreachable here.
            bail!("grant list is not a mutation")
        }
        Op::GrantRevoke { id } => {
            // Prefixes resolve to one grant; ambiguity, a repeat, and a miss
            // each refuse with their own sentence, so the operator never
            // wonders whether the grant is gone.
            let full = match revoke_grant_match(&mut *conn, id).await? {
                RevokeResolution::Revoked(full) => full,
                RevokeResolution::AlreadyRevoked(full) => {
                    bail!("grant `{full}` is already revoked");
                }
                RevokeResolution::Unknown => {
                    bail!("unknown grant `{id}`");
                }
                RevokeResolution::Ambiguous(hits) => {
                    bail!(
                        "ambiguous grant `{id}`: matches {}; repeat with more characters",
                        hits.iter()
                            .map(|hit| format!("`{hit}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            };
            // Capture the revoked grant's scopes while still in-tx: the audit
            // row names what was taken away, not just that something was.
            let scopes: Option<String> =
                sqlx::query_scalar("SELECT scopes FROM grant WHERE id = ?")
                    .bind(&full)
                    .fetch_optional(&mut **conn)
                    .await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: full.clone(),
                    action: "grant.revoke".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: scopes.map(|s| super::parse_scopes(&s)).unwrap_or_default(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "revoked": full }))
        }
        Op::Invite(i) => {
            let (_, project_id, _) = i.resource.parts();
            if i.resource != Resource::Instance && i.scopes.iter().any(Scope::is_instance) {
                bail!(
                    "instance:* scopes require --instance; project/target grants never carry them"
                );
            }
            if !(60..=30 * 86400).contains(&i.ttl_secs) {
                bail!("--ttl-secs must be between 60 and 30 days");
            }
            if i.label.len() > 128 {
                bail!("--label must be 128 characters or fewer");
            }
            if i.email.len() > 254 {
                bail!("--email must be 254 characters or fewer");
            }
            let display = if !i.display.is_empty() {
                i.display.as_str()
            } else if !i.label.is_empty() {
                i.label.as_str()
            } else {
                "invited-operator"
            };
            let invitation = operator::create_invitation(
                conn,
                NewInvitation {
                    principal_id: None,
                    display,
                    scopes: &i.scopes,
                    resource: &i.resource,
                    label: &i.label,
                    email: &i.email,
                    name: display,
                    groups: &[],
                    ttl_secs: i.ttl_secs,
                },
            )
            .await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "invite.create".to_string(),
                    project_id: project_id.map(str::to_owned),
                    target_id: Some(invitation.id.clone()),
                    sha: None,
                    scopes: i.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            let invite_origin = identity_origin_from_api(api_origin);
            Ok(serde_json::json!({
                "principal_id": invitation.principal_id,
                "invitation_id": invitation.id,
                "invite_path": format!("/signup#{}", invitation.token),
                "invite_url": invite_origin.map(|o| format!("{o}/signup#{}", invitation.token)),
                "expires_at": invitation.expires_at,
            }))
        }
        Op::Link { principal } => {
            let display: Option<(String,)> = sqlx::query_as(
                "SELECT display FROM principal WHERE id = ? AND kind = 'operator' AND disabled_at IS NULL",
            )
            .bind(principal)
            .fetch_optional(&mut **conn)
            .await?;
            let Some((display,)) = display else {
                bail!("unknown or disabled operator principal `{principal}`");
            };
            let linked: Option<(i64,)> =
                sqlx::query_as("SELECT 1 FROM principal_identity WHERE principal_id = ?")
                    .bind(principal)
                    .fetch_optional(&mut **conn)
                    .await?;
            if linked.is_some() {
                bail!("principal `{principal}` is already linked to a Noite ID user");
            }
            let invitation = operator::create_invitation(
                conn,
                NewInvitation {
                    principal_id: Some(principal),
                    display: &display,
                    scopes: &[],
                    resource: &Resource::Instance,
                    label: "link",
                    email: "",
                    name: &display,
                    groups: &[],
                    ttl_secs: BOOTSTRAP_TTL_SECS,
                },
            )
            .await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "auth.link".to_string(),
                    project_id: None,
                    target_id: Some(principal.clone()),
                    sha: None,
                    scopes: Vec::new(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            let invite_origin = identity_origin_from_api(api_origin);
            Ok(serde_json::json!({
                "principal_id": invitation.principal_id,
                "invitation_id": invitation.id,
                "invite_path": format!("/signup#{}", invitation.token),
                "invite_url": invite_origin.map(|o| format!("{o}/signup#{}", invitation.token)),
                "expires_at": invitation.expires_at,
            }))
        }
        Op::Recover {
            principal,
            display: _,
        } => {
            let principal_id = match principal {
                Some(id) => {
                    let kind: Option<String> = sqlx::query_scalar(
                        "SELECT kind FROM principal WHERE id = ? AND disabled_at IS NULL",
                    )
                    .bind(id)
                    .fetch_optional(&mut **conn)
                    .await?;
                    match kind.as_deref() {
                        Some("operator") => id.clone(),
                        Some(_) => bail!("principal `{id}` is not an operator"),
                        None => bail!("unknown or disabled principal `{id}`"),
                    }
                }
                None => {
                    let oldest: Option<String> = sqlx::query_scalar(
                        "SELECT id FROM principal WHERE kind = 'operator' AND disabled_at IS NULL \
                         ORDER BY created_at ASC LIMIT 1",
                    )
                    .fetch_optional(&mut **conn)
                    .await?;
                    match oldest {
                        Some(id) => id,
                        None => bail!("no operator principal exists; run `admin init` first"),
                    }
                }
            };
            let linked: Option<(String,)> = sqlx::query_as(
                "SELECT identity_user_id FROM principal_identity WHERE principal_id = ?",
            )
            .bind(&principal_id)
            .fetch_optional(&mut **conn)
            .await?;
            let Some((identity_user_id,)) = linked else {
                bail!("principal `{principal_id}` is not linked to a Noite ID user");
            };
            let identity_active: Option<(Option<String>,)> =
                sqlx::query_as("SELECT disabled_at FROM identity_user WHERE id = ?")
                    .bind(&identity_user_id)
                    .fetch_optional(&mut **conn)
                    .await?;
            match identity_active {
                Some((None,)) => {}
                Some(_) => bail!("linked Noite ID user is disabled"),
                None => bail!("linked Noite ID user no longer exists"),
            }
            let (recovery_id, recovery_token, expires_at) =
                operator::create_recovery(conn, &principal_id, &identity_user_id).await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "auth.recover".to_string(),
                    project_id: None,
                    target_id: Some(principal_id.clone()),
                    sha: None,
                    scopes: Vec::new(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            let recovery_origin = identity_origin_from_api(api_origin);
            Ok(serde_json::json!({
                "principal_id": principal_id,
                "identity_user_id": identity_user_id,
                "recovery_id": recovery_id,
                "link_path": format!("/recover#{recovery_token}"),
                "link_url": recovery_origin.map(|o| format!("{o}/recover#{recovery_token}")),
                "expires_at": expires_at,
            }))
        }
        Op::ApproveCreate(a) => {
            let code = create_approval_in(
                conn,
                &NewApproval {
                    principal_id: a.principal.clone(),
                    scopes: a.scopes.clone(),
                    resource: a.resource.clone(),
                    ttl_secs: a.ttl_secs,
                    grant_ttl_secs: a.grant_ttl_secs,
                },
                &a.challenge,
            )
            .await?;
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "approval.create".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: a.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "code": code }))
        }
        Op::OidcTrustAdd(t) => {
            // Host-trust path (mode-0600 socket, euid-checked): shape rules
            // apply, but no held-access ceiling — like `grant create`, the
            // operator owns the host. The API layer adds the ceiling.
            let candidate = super::oidc::NewTrustPolicy {
                principal_id: String::new(),
                label: t.label.clone(),
                repository: t.repository.clone(),
                repository_id: t.repository_id,
                ref_pattern: t.ref_pattern.clone(),
                environment_pattern: t.environment_pattern.clone(),
                job_workflow_ref_pattern: t.job_workflow_ref_pattern.clone(),
                scopes: t.scopes.clone(),
                resource: t.resource.clone(),
            };
            super::oidc::validate_new_policy(&candidate).map_err(|e| anyhow::anyhow!(e))?;
            let principal_id = super::oidc::ensure_ci_principal(&mut *conn, &t.repository).await?;
            let created = super::oidc::create_policy(
                &mut *conn,
                &super::oidc::NewTrustPolicy {
                    principal_id,
                    ..candidate
                },
            )
            .await?;
            let (_, project_id, target_id) = created.resource.parts();
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "oidc-trust.create".to_string(),
                    project_id: project_id.map(str::to_owned),
                    target_id: target_id.map(str::to_owned),
                    sha: None,
                    scopes: created.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "policy": policy_wire(&created) }))
        }
        Op::OidcTrustRemove { id } => {
            if !super::oidc::delete_policy(&mut *conn, id).await? {
                bail!("unknown policy `{id}`");
            }
            write_audit(
                &mut **conn,
                &AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: String::new(),
                    action: "oidc-trust.remove".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: Vec::new(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            Ok(serde_json::json!({ "removed": id }))
        }
    }
}

/// Test-only entry point: parse and execute one admin CLI word list.
#[cfg(test)]
pub(crate) async fn exec_admin_for_test(
    pool: &SqlitePool,
    argv: &[&str],
    api_origin: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let words: Vec<String> = argv.iter().map(|w| w.to_string()).collect();
    let op = parse_op(&words)?;
    let (value, _) = exec_op(pool, &op, "admin:test", None, api_origin).await?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::authority::authenticate;
    use crate::authority::create_grant;
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-admin");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }
    async fn fresh_pool(name: &str) -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new(name);
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    async fn seed_principal(pool: &SqlitePool, id: &str, kind: &str) {
        create_principal(pool, id, kind, id)
            .await
            .expect("seed principal");
    }

    async fn seed_identity_user(pool: &SqlitePool, id: &str) {
        let now = crate::models::now_iso();
        sqlx::query(
            "INSERT INTO identity_user (id, email, email_verified, username, name, created_at, updated_at) \
             VALUES (?, ?, 1, '', ?, ?, ?)",
        )
        .bind(id)
        .bind(format!("{id}@example.com"))
        .bind(id)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .expect("seed identity user");
    }

    async fn link_principal_to_identity(pool: &SqlitePool, principal_id: &str) {
        let user_id = format!("id-{principal_id}");
        seed_identity_user(pool, &user_id).await;
        let mut conn = pool.acquire().await.expect("conn");
        crate::authority::operator::link_identity(&mut conn, principal_id, &user_id)
            .await
            .expect("link");
    }

    #[tokio::test]
    async fn init_is_one_time_and_recover_mints_noite_id_links() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["init"])).expect("parse");
        let (first, mutated) = exec_op(&pool, &op, "t", None, None).await.expect("init");
        assert!(mutated);
        assert!(first.get("bearer").and_then(|v| v.as_str()).is_some());
        let path = first
            .get("invite_path")
            .and_then(|v| v.as_str())
            .expect("invite path");
        assert!(path.starts_with("/signup#nio_"), "{path}");
        assert!(first.get("invite_url").and_then(|v| v.as_str()).is_none());
        assert!(exec_op(&pool, &op, "t", None, None).await.is_err());
        // With an origin, init prints the full Noite ID URL.
        let (pool2, _guard2) = fresh_pool("noite-authority-admin-url").await;
        let op = parse_op(&args(&["init"])).expect("parse");
        let (full, _) = exec_op(&pool2, &op, "t", None, Some("https://api.noite.now"))
            .await
            .expect("init");
        let url = full
            .get("invite_url")
            .and_then(|v| v.as_str())
            .expect("url");
        assert!(url.starts_with("https://id.noite.now/signup#nio_"), "{url}");
        // Recovery needs a linked Noite ID user.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&["recover"])).expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .is_err());
        let principal_id = first["principal_id"]
            .as_str()
            .expect("principal")
            .to_string();
        link_principal_to_identity(&pool, &principal_id).await;
        let (rec, _) = exec_op(
            &pool,
            &parse_op(&args(&["recover"])).expect("parse"),
            "t",
            None,
            Some("https://api.noite.now"),
        )
        .await
        .expect("recover");
        let path = rec.get("link_path").and_then(|v| v.as_str()).expect("link");
        assert!(path.starts_with("/recover#nor_"), "{path}");
        assert_eq!(
            rec.get("link_url").and_then(|v| v.as_str()),
            Some(format!("https://id.noite.now{path}").as_str())
        );
        assert!(
            rec.get("bearer").is_none(),
            "recover mints a link, not a bearer"
        );
        // The link redeems: consume the token straight from the store.
        let token = path.strip_prefix("/recover#").expect("fragment");
        let mut conn = pool.acquire().await.expect("conn");
        let view = crate::authority::operator::consume_recovery(&mut conn, token)
            .await
            .expect("redeemable")
            .expect("present");
        assert_eq!(
            Some(view.principal_id.as_str()),
            rec.get("principal_id").and_then(|v| v.as_str())
        );
    }

    #[tokio::test]
    async fn invite_creates_linked_noite_id_invitation() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&[
            "invite",
            "--scope",
            "project:read",
            "--scope",
            "project:preview",
            "--project",
            "p",
            "--label",
            "reviewer",
            "--email",
            "rev@example.com",
        ]))
        .expect("parse");
        let (created, mutated) = exec_op(&pool, &op, "t", None, Some("https://api.noite.now"))
            .await
            .expect("invite");
        assert!(mutated);
        let principal_id = created["principal_id"].as_str().expect("principal");
        let invite_url = created["invite_url"].as_str().expect("url");
        assert!(
            invite_url.starts_with("https://id.noite.now/signup#nio_"),
            "{invite_url}"
        );
        let token = invite_url.rsplit('#').next().expect("token");
        let invitation = crate::authority::operator::peek_invitation(&pool, token)
            .await
            .expect("peek")
            .expect("invitation");
        assert_eq!(invitation.principal_id, principal_id);
        assert_eq!(invitation.email, "rev@example.com");
        let standing = crate::authority::grants::entitlements_for_principal(&pool, principal_id)
            .await
            .expect("db");
        assert_eq!(standing.len(), 1);
        assert_eq!(
            standing[0].scopes,
            vec![Scope::ProjectRead, Scope::ProjectPreview]
        );
        assert_eq!(
            standing[0].resource,
            Resource::Project {
                project_id: "p".to_string()
            }
        );
    }

    #[tokio::test]
    async fn init_mints_entitlement_plus_headless_bearer() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["init"])).expect("parse");
        let (first, _) = exec_op(&pool, &op, "t", None, None).await.expect("init");
        let principal_id = first
            .get("principal_id")
            .and_then(|v| v.as_str())
            .expect("principal");
        let bearer = first
            .get("bearer")
            .and_then(|v| v.as_str())
            .expect("bearer")
            .to_string();
        // The headless bearer authenticates.
        assert!(crate::authority::authenticate(&pool, &bearer)
            .await
            .expect("auth")
            .is_some());
        // Standing lives in the entitlement table, not in another grant.
        let standing = crate::authority::grants::entitlements_for_principal(&pool, principal_id)
            .await
            .expect("db");
        assert_eq!(standing.len(), 1);
        assert_eq!(
            standing[0].scopes,
            vec![crate::authority::Scope::InstanceAdmin]
        );
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grant")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(grants, 1, "exactly the headless bearer");
    }

    #[tokio::test]
    async fn link_mints_invitation_for_existing_principal_and_keeps_grants() {
        let (pool, _guard) = pool().await;
        let principal = "op-link-existing";
        create_principal(&pool, principal, "operator", "Existing")
            .await
            .expect("principal");
        create_entitlement(
            &pool,
            &NewEntitlement {
                principal_id: principal.to_string(),
                label: "standing".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_grant, bearer) = create_grant(
            &pool,
            &NewGrant {
                principal_id: principal.to_string(),
                label: "manual".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let op = parse_op(&args(&["link", "--principal", principal])).expect("parse link");
        let (created, mutated) = exec_op(&pool, &op, "t", None, Some("https://api.noite.now"))
            .await
            .expect("link");
        assert!(mutated);
        assert_eq!(created["principal_id"], principal);
        let invite_url = created["invite_url"].as_str().expect("invite url");
        assert!(
            invite_url.starts_with("https://id.noite.now/signup#nio_"),
            "{invite_url}"
        );
        let token = invite_url.rsplit('#').next().expect("token");
        let invitation = crate::authority::operator::peek_invitation(&pool, token)
            .await
            .expect("peek")
            .expect("invitation");
        assert_eq!(invitation.principal_id, principal);
        let standing = crate::authority::grants::entitlements_for_principal(&pool, principal)
            .await
            .expect("standing");
        assert_eq!(standing.len(), 1);
        assert!(crate::authority::authenticate(&pool, &bearer)
            .await
            .expect("auth")
            .is_some());

        // Once linked, the principal cannot be linked again.
        let user = crate::identity::store::create_user(&pool, "", true, "", "user")
            .await
            .expect("identity user");
        let mut conn = pool.acquire().await.expect("conn");
        crate::authority::operator::link_identity(&mut conn, principal, &user.id)
            .await
            .expect("link");
        drop(conn);
        assert!(
            exec_op(&pool, &op, "t", None, Some("https://api.noite.now"))
                .await
                .is_err()
        );

        // Unknown/non-operator principals refuse before minting anything.
        let missing = parse_op(&args(&["link", "--principal", "missing"])).expect("parse");
        assert!(exec_op(&pool, &missing, "t", None, None).await.is_err());
    }

    #[tokio::test]
    async fn recover_keeps_standing_and_mints_replacement_link() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["init"])).expect("parse");
        let (first, _) = exec_op(&pool, &op, "t", None, None).await.expect("init");
        let principal_id = first
            .get("principal_id")
            .and_then(|v| v.as_str())
            .expect("principal")
            .to_string();
        link_principal_to_identity(&pool, &principal_id).await;
        let op = parse_op(&args(&["recover", "--principal", &principal_id])).expect("parse");
        let (rec, _) = exec_op(&pool, &op, "t", None, None).await.expect("recover");
        assert_eq!(
            rec.get("principal_id").and_then(|v| v.as_str()),
            Some(principal_id.as_str())
        );
        assert!(rec.get("link_path").and_then(|v| v.as_str()).is_some());
        // Standing survives: the recovered human keeps working.
        assert_eq!(
            crate::authority::grants::entitlements_for_principal(&pool, &principal_id)
                .await
                .expect("db")
                .len(),
            1
        );
        let outcome: String = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'auth.recover' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("audit");
        assert!(outcome.contains("ok"), "{outcome}");
    }

    #[tokio::test]
    async fn concurrent_init_wins_exactly_once() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["init"])).expect("parse");
        let (a, b) = tokio::join!(
            exec_op(&pool, &op, "t", None, None),
            exec_op(&pool, &op, "t", None, None)
        );
        assert!(a.is_ok() ^ b.is_ok(), "exactly one init wins");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn grant_create_needs_a_live_principal() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "ghost",
            "--scope",
            "project:read",
            "--instance",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &op, "t", None, None).await.is_err());
    }

    #[tokio::test]
    async fn grant_create_rejects_unknown_and_duplicate_flags() {
        // A typo must never silently widen a grant: unknown flags fail.
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--instance",
            "--bogus",
            "x",
        ]))
        .is_err());
        // Singleton flags repeat-reject; only --scope repeats.
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--principal",
            "p2",
            "--scope",
            "project:read",
            "--instance",
        ]))
        .is_err());
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--scope",
            "project:preview",
            "--instance",
        ]))
        .is_ok());
    }

    #[tokio::test]
    async fn grant_create_requires_an_explicit_scope() {
        // No default: a missing selector fails instead of minting an
        // instance-wide grant by accident.
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
        ]))
        .is_err());
        // --instance and --project conflict.
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--instance",
            "--project",
            "proj-a",
        ]))
        .is_err());
        // A typo'd project flag is unknown, not an instance grant.
        assert!(parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--projct",
            "proj-a",
        ]))
        .is_err());
    }

    #[tokio::test]
    async fn explicit_instance_grant_authorizes_everywhere() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "op-1", "operator").await;
        let op = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "op-1",
            "--scope",
            "project:read",
            "--instance",
        ]))
        .expect("parse");
        let (grant, _) = exec_op(&pool, &op, "t", None, None).await.expect("grant");
        let bearer = grant
            .get("bearer")
            .and_then(|v| v.as_str())
            .expect("bearer");
        let access = authenticate(&pool, bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectRead, Some("proj-a"), None));
        assert!(access.allows(Scope::ProjectRead, Some("proj-b"), None));
    }

    #[tokio::test]
    async fn recover_refuses_non_operator_principals() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "ci-1", "ci").await;
        let op = parse_op(&args(&["recover", "--principal", "ci-1"])).expect("parse");
        assert!(exec_op(&pool, &op, "t", None, None).await.is_err());
    }

    #[tokio::test]
    async fn ci_principal_gets_scoped_grants_but_never_instance_admin() {
        let (pool, _guard) = pool().await;
        let (created, mutated) = exec_op(
            &pool,
            &parse_op(&args(&[
                "principal",
                "create",
                "--kind",
                "ci",
                "--display",
                "ci-1",
            ]))
            .expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .expect("principal create");
        assert!(mutated);
        let principal_id = created
            .get("principal_id")
            .and_then(|v| v.as_str())
            .expect("principal id");
        let kind: String = sqlx::query_scalar("SELECT kind FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_one(&pool)
            .await
            .expect("kind");
        assert_eq!(kind, "ci");
        // Principal creation is audited in the same transaction.
        let audit: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = 'principal.create'")
                .fetch_one(&pool)
                .await
                .expect("audit");
        assert_eq!(audit, 1);
        // A scoped read grant works and authorizes inside its project.
        let scoped = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "project:read",
            "--project",
            "proj-a",
        ]))
        .expect("parse");
        let (grant, _) = exec_op(&pool, &scoped, "t", None, None)
            .await
            .expect("scoped grant");
        let bearer = grant
            .get("bearer")
            .and_then(|v| v.as_str())
            .expect("bearer");
        let access = authenticate(&pool, bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectRead, Some("proj-a"), Some("t")));
        assert!(!access.allows(Scope::ProjectRead, Some("proj-b"), Some("t")));
        // Instance admin for a CI principal is refused, not minted.
        let admin = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "instance:admin",
            "--instance",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &admin, "t", None, None).await.is_err());
    }

    #[tokio::test]
    async fn service_principal_holds_only_the_closed_instance_set() {
        let (pool, _guard) = pool().await;
        let (created, _) = exec_op(
            &pool,
            &parse_op(&args(&[
                "principal",
                "create",
                "--kind",
                "service",
                "--display",
                "outer",
            ]))
            .expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .expect("principal create");
        let principal_id = created
            .get("principal_id")
            .and_then(|v| v.as_str())
            .expect("principal id");
        let kind: String = sqlx::query_scalar("SELECT kind FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_one(&pool)
            .await
            .expect("kind");
        assert_eq!(kind, "service");
        // The closed set mints and authorizes as an instance grant.
        let closed = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "instance:projects,instance:grants,instance:audit",
            "--instance",
        ]))
        .expect("parse");
        let (grant, _) = exec_op(&pool, &closed, "t", None, None)
            .await
            .expect("closed grant");
        let bearer = grant
            .get("bearer")
            .and_then(|v| v.as_str())
            .expect("bearer");
        let access = authenticate(&pool, bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::InstanceProjects, None, None));
        assert!(access.allows(Scope::InstanceGrants, Some("proj-a"), None));
        assert!(!access.allows(Scope::InstanceLimits, None, None));
        // `instance:admin` is refused, never minted.
        let admin = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "instance:admin",
            "--instance",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &admin, "t", None, None).await.is_err());
        // `project:sandbox` is refused, never minted.
        let sandbox = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "project:sandbox",
            "--project",
            "proj-a",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &sandbox, "t", None, None).await.is_err());
        // A project-scoped grant is refused even with an inoffensive scope:
        // service project grants come from `POST /api/v1/grants`, not the admin
        // channel.
        let scoped = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "project:read",
            "--project",
            "proj-a",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &scoped, "t", None, None).await.is_err());
        // A project scope on an instance grant is outside the closed set.
        let wide = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "project:read",
            "--instance",
        ]))
        .expect("parse");
        assert!(exec_op(&pool, &wide, "t", None, None).await.is_err());
    }

    /// `instance:*` scopes need `--instance`, for every principal kind: a
    /// project/target grant carrying one would authorize nothing, so the
    /// admin channel refuses to store the dead privilege.
    #[tokio::test]
    async fn instance_scopes_need_an_instance_grant() {
        let (pool, _guard) = pool().await;
        let (created, _) = exec_op(
            &pool,
            &parse_op(&args(&["principal", "create", "--kind", "operator"])).expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .expect("principal create");
        let principal_id = created
            .get("principal_id")
            .and_then(|v| v.as_str())
            .expect("principal id");
        for extra in [
            vec!["--project", "proj-a"],
            vec!["--project", "proj-a", "--target", "t-1"],
        ] {
            let mut words = vec![
                "grant",
                "create",
                "--principal",
                principal_id,
                "--scope",
                "instance:projects",
            ];
            words.extend(extra);
            let op = parse_op(&args(&words)).expect("parse");
            let err = exec_op(&pool, &op, "t", None, None)
                .await
                .expect_err("instance scope on a scoped grant");
            assert!(
                err.to_string().contains("instance:*"),
                "refusal names the invariant, got: {err:#}"
            );
        }
        // The same scope on an instance grant mints fine.
        let op = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            principal_id,
            "--scope",
            "instance:projects",
            "--instance",
        ]))
        .expect("parse");
        exec_op(&pool, &op, "t", None, None)
            .await
            .expect("instance grant");
    }

    #[tokio::test]
    async fn approve_create_needs_a_challenge() {
        assert!(parse_op(&args(&[
            "approve",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--instance",
        ]))
        .is_err());
    }

    #[tokio::test]
    async fn socket_file_is_owner_only() {
        let guard = crate::testutil::TempDir::new("noite-admin-sock");
        let dir = guard.path().join("run");
        ensure_admin_dir(&dir).expect("dir");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let path = admin_socket_path(&dir);
        let _listener = bind_admin_socket(&path).expect("bind");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn live_socket_is_never_unlinked() {
        let guard = crate::testutil::TempDir::new("noite-admin-live");
        let dir = guard.path().join("run");
        ensure_admin_dir(&dir).expect("dir");
        let path = admin_socket_path(&dir);
        let _live = bind_admin_socket(&path).expect("first bind");
        assert!(bind_admin_socket(&path).is_err());
    }

    #[tokio::test]
    async fn socket_round_trip_mints_grant_and_fires_mutation() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1", "operator").await;
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = fired.clone();
        let on_mutation: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            fired_clone.store(true, Ordering::SeqCst);
        });
        let (client, server) = UnixStream::pair().expect("pair");
        let task_pool = pool.clone();
        let serve = tokio::spawn(async move {
            handle_admin_conn(&task_pool, server, &on_mutation, "https://api.noite.now")
                .await
                .expect("handle");
        });
        let op = parse_op(&args(&[
            "grant",
            "create",
            "--principal",
            "p1",
            "--scope",
            "project:read",
            "--project",
            "proj-a",
        ]))
        .expect("parse");
        let mut client = client;
        client
            .write_all(&serde_json::to_vec(&op.to_json()).expect("json"))
            .await
            .expect("write");
        client.shutdown().await.expect("shutdown");
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.expect("read");
        serve.await.expect("serve");
        let reply: serde_json::Value = serde_json::from_slice(&out).expect("reply");
        assert_eq!(reply.get("ok").and_then(|v| v.as_bool()), Some(true));
        let bearer = reply
            .get("result")
            .and_then(|r| r.get("bearer"))
            .and_then(|v| v.as_str())
            .expect("bearer");
        let access = authenticate(&pool, bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectRead, Some("proj-a"), Some("t1")));
        assert!(fired.load(Ordering::SeqCst), "mutation callback fired");
    }

    #[tokio::test]
    async fn source_status_parses_and_reports_rows() {
        for words in [vec!["source", "status"], vec!["source", "purge-legacy"]] {
            let op = parse_op(&args(&words)).expect("parse");
            let wire = op.to_json();
            let back = Op::from_json(&wire).expect("round trip");
            assert_eq!(wire, back.to_json());
        }
        assert!(parse_op(&args(&["source"])).is_err());
        assert!(parse_op(&args(&["source", "wipe"])).is_err());
        assert!(parse_op(&args(&["source", "status", "extra"])).is_err());
        assert!(parse_op(&args(&["source", "status", "--force"])).is_err());
        let (pool, _guard) = pool().await;
        crate::source::import::ensure_schema(&pool)
            .await
            .expect("schema");
        // Empty table: no projects, nothing to purge.
        let op = parse_op(&args(&["source", "status"])).expect("parse");
        let (result, mutated) = exec_op(&pool, &op, "t", None, None).await.expect("status");
        assert!(!mutated, "status is a read");
        assert_eq!(
            result
                .get("projects")
                .and_then(|v| v.as_array())
                .map(Vec::len),
            Some(0)
        );
    }

    #[tokio::test]
    async fn source_status_lists_pending_and_failed_rows() {
        let (pool, _guard) = pool().await;
        crate::source::import::ensure_schema(&pool)
            .await
            .expect("schema");
        sqlx::query(
            "INSERT INTO source_import (app_id, slug, state, detail, updated_at) VALUES \
             ('a1', 'demo', 'failed', 'boom', 't'), ('a2', 'other', 'pending', '', 't')",
        )
        .execute(&pool)
        .await
        .expect("seed rows");
        let op = parse_op(&args(&["source", "status"])).expect("parse");
        let (result, _) = exec_op(&pool, &op, "t", None, None).await.expect("status");
        let projects = result
            .get("projects")
            .and_then(|v| v.as_array())
            .expect("projects");
        assert_eq!(projects.len(), 2);
        let failed = projects
            .iter()
            .find(|p| p.get("app_id").and_then(|v| v.as_str()) == Some("a1"))
            .expect("a1");
        assert_eq!(failed.get("state").and_then(|v| v.as_str()), Some("failed"));
        assert_eq!(failed.get("detail").and_then(|v| v.as_str()), Some("boom"));
    }

    #[tokio::test]
    async fn socket_client_never_opens_the_database() {
        // No daemon, no database: the client must fail on connect, not by
        // creating or touching any SQLite file.
        let guard = crate::testutil::TempDir::new("noite-admin-nodaemon");
        let before: Vec<_> = std::fs::read_dir(guard.path()).expect("ls").collect();
        assert!(before.is_empty());
        let err = run_admin(guard.path(), &args(&["grant", "list"]))
            .await
            .expect_err("no daemon");
        assert!(format!("{err:#}").contains("is the runner running?"));
        let after: Vec<_> = std::fs::read_dir(guard.path()).expect("ls").collect();
        assert!(after.is_empty(), "client opened no database file");
    }
    #[tokio::test]
    async fn reissue_takes_no_arguments() {
        assert!(parse_op(&args(&["reissue"])).is_ok());
        assert!(parse_op(&args(&["reissue", "extra"])).is_err());
        assert!(parse_op(&args(&["reissue", "--instance"])).is_err());
        let op = parse_op(&args(&["reissue"])).expect("parse");
        assert_eq!(
            op.to_json().get("op").and_then(|v| v.as_str()),
            Some("reissue")
        );
        assert!(matches!(
            Op::from_json(&op.to_json()).expect("round trip"),
            Op::Reissue
        ));
    }

    #[tokio::test]
    async fn reissue_fails_closed_without_master_key() {
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["reissue"])).expect("parse");
        let err = exec_op(&pool, &op, "t", None, None)
            .await
            .expect_err("no key");
        assert!(format!("{err:#}").contains("master key"));
    }

    #[tokio::test]
    // `ENV_LOCK` is a leaf test-only lock (never acquired under another
    // lock), so holding it across the reissue awaits cannot deadlock; it
    // just keeps a parallel `with_env` mutation out of this `from_env`.
    #[allow(clippy::await_holding_lock)]
    async fn reissue_reports_an_empty_store_with_key() {
        // `exec_reissue` reads process config like the daemon boot, so hold
        // the env lock like every other `Config::from_env` reader.
        let _env = crate::config::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (pool, _guard) = pool().await;
        let op = parse_op(&args(&["reissue"])).expect("parse");
        let key = crate::credentials::master_key::test_key();
        let (report, mutated) = exec_op(&pool, &op, "t", Some(&key), None)
            .await
            .expect("reissue");
        assert!(mutated);
        assert_eq!(
            report
                .get("scoped_marked_revoking")
                .and_then(|v| v.as_u64()),
            Some(0)
        );
        assert_eq!(
            report
                .get("operator_tokens_dropped")
                .and_then(|v| v.as_u64()),
            Some(0)
        );
    }

    #[tokio::test]
    async fn oidc_trust_add_list_remove_round_trip() {
        let (pool, _guard) = pool().await;
        let add = parse_op(&args(&[
            "oidc-trust",
            "add",
            "--repository",
            "ryuzcorp/noite",
            "--repository-id",
            "123",
            "--ref",
            "refs/heads/*",
            "--scope",
            "project:deploy",
            "--project",
            "app",
            "--label",
            "ci",
        ]))
        .expect("parse add");
        let (created, mutated) = exec_op(&pool, &add, "t", None, None).await.expect("add");
        assert!(mutated);
        let policy = created.get("policy").expect("policy");
        assert_eq!(
            policy.get("repository").and_then(|v| v.as_str()),
            Some("ryuzcorp/noite")
        );
        assert_eq!(
            policy.get("repository_id").and_then(|v| v.as_i64()),
            Some(123)
        );
        let id = policy
            .get("id")
            .and_then(|v| v.as_str())
            .expect("id")
            .to_string();
        let (listed, mutated) = exec_op(
            &pool,
            &parse_op(&args(&["oidc-trust", "list"])).expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .expect("list");
        assert!(!mutated);
        assert_eq!(
            listed
                .get("policies")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1)
        );
        let (removed, mutated) = exec_op(
            &pool,
            &parse_op(&args(&["oidc-trust", "remove", &id])).expect("parse"),
            "t",
            None,
            None,
        )
        .await
        .expect("remove");
        assert!(mutated);
        assert_eq!(
            removed.get("removed").and_then(|v| v.as_str()),
            Some(id.as_str())
        );
        // Repeat removal refuses: no silent double-delete.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&["oidc-trust", "remove", &id])).expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn oidc_trust_add_refuses_bad_shapes() {
        let (pool, _guard) = pool().await;
        // Non-exact repository.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&[
                "oidc-trust",
                "add",
                "--repository",
                "not-a-repo",
                "--scope",
                "project:deploy",
                "--project",
                "app"
            ]))
            .expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
        // Fork-pattern repository.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&[
                "oidc-trust",
                "add",
                "--repository",
                "o/*",
                "--scope",
                "project:deploy",
                "--project",
                "app"
            ]))
            .expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
        // instance:admin can never ride a CI policy.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&[
                "oidc-trust",
                "add",
                "--repository",
                "o/r",
                "--ref",
                "refs/heads/main",
                "--scope",
                "instance:admin",
                "--project",
                "app"
            ]))
            .expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
        // The instance is not a valid exchange target.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&[
                "oidc-trust",
                "add",
                "--repository",
                "o/r",
                "--ref",
                "refs/heads/main",
                "--scope",
                "project:deploy",
                "--instance"
            ]))
            .expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
        // Neither --ref nor --job-workflow-ref: a bare repository binding.
        assert!(exec_op(
            &pool,
            &parse_op(&args(&[
                "oidc-trust",
                "add",
                "--repository",
                "o/r",
                "--scope",
                "project:deploy",
                "--project",
                "app"
            ]))
            .expect("parse"),
            "t",
            None,
            None
        )
        .await
        .is_err());
    }
}
