//! Operational command handlers for the `noite` host CLI.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::compose::{
    compose_argv, compose_dir, detect_engine, resolve_tenancy, validate_project_name,
    validate_version_tag, Engine, Tenancy,
};
use crate::envfile::{read_env_file, upsert_env_file, validate_domain};

pub const VERSION: &str = match option_env!("NOITE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// App-workflow commands owned by the Void CLI (`https://void.cloud/reference/cli`).
pub const VOID_CLI_COMMANDS: &[&str] = &[
    "init", "migrate", "info", "deploy", "connect", "db", "project", "projects", "github",
    "secrets", "env",
];

#[derive(Debug, Clone)]
pub struct GlobalOpts {
    pub dir: PathBuf,
    pub project: String,
    pub dry_run: bool,
}

impl Default for GlobalOpts {
    fn default() -> Self {
        Self {
            dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project: std::env::var("PROJECT").unwrap_or_else(|_| "noite".into()),
            dry_run: false,
        }
    }
}

pub fn void_redirect(cmd: &str) -> Option<String> {
    VOID_CLI_COMMANDS.contains(&cmd).then(|| {
        format!(
            "`noite` owns host operations only; use `void {cmd}`: https://void.cloud/reference/cli"
        )
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn engine_for(dry_run: bool) -> Result<Engine, String> {
    if dry_run {
        Ok(detect_engine().unwrap_or(Engine::Docker))
    } else {
        detect_engine()
    }
}

fn exec_checked(
    bin: &str,
    dir: &Path,
    args: &[String],
    env: &[(&str, &str)],
    dry_run: bool,
) -> Result<(), String> {
    if dry_run {
        println!("[dry-run] (cd {}) {bin} {}", dir.display(), args.join(" "));
        return Ok(());
    }
    let st = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .envs(env.iter().copied())
        .status()
        .map_err(|e| format!("failed to run {bin}: {e}"))?;
    st.success()
        .then_some(())
        .ok_or_else(|| format!("{bin} exited with {st}"))
}

fn run_compose(opts: &GlobalOpts, tenancy: Tenancy, sub: &[&str]) -> Result<(), String> {
    let args = compose_argv(&opts.dir, &opts.project, tenancy, sub)?;
    exec_checked(
        engine_for(opts.dry_run)?.bin(),
        &opts.dir,
        &args,
        &[],
        opts.dry_run,
    )
}

pub fn run_ops_script(
    opts: &GlobalOpts,
    shell: &str,
    name: &str,
    args: &[String],
    extra_env: &[(&str, &str)],
) -> Result<(), String> {
    let script = ["ops", "docker"]
        .iter()
        .map(|d| opts.dir.join(d).join(name))
        .find(|p| p.exists())
        .ok_or_else(|| format!("script not found (ops/{name} or docker/{name})"))?;
    let mut full = vec![script.to_string_lossy().into_owned()];
    full.extend_from_slice(args);
    let mut env = vec![("PROJECT", opts.project.as_str())];
    env.extend_from_slice(extra_env);
    exec_checked(shell, &opts.dir, &full, &env, opts.dry_run)
}

pub fn cmd_start(
    opts: &GlobalOpts,
    domain: Option<&str>,
    tenancy_flag: Option<&str>,
) -> Result<(), String> {
    validate_project_name(&opts.project)?;
    let env_path = opts.dir.join(".env");
    let mut env_map = read_env_file(&env_path)?;
    let mut updates: Vec<(&str, String)> = Vec::new();
    if let Some(d) = domain {
        let clean = validate_domain(d)?;
        updates.push(("BASE_DOMAIN", clean.clone()));
        env_map.insert("BASE_DOMAIN".into(), clean);
    } else if !env_map.contains_key("BASE_DOMAIN") {
        updates.push(("BASE_DOMAIN", "localhost".into()));
        env_map.insert("BASE_DOMAIN".into(), "localhost".into());
    }
    let tenancy = resolve_tenancy(tenancy_flag, &env_map)?;
    if tenancy_flag.is_some() {
        updates.push(("NOITE_TENANCY", tenancy.as_str().into()));
    }
    if !updates.is_empty() && !opts.dry_run {
        let pairs: Vec<(&str, &str)> = updates.iter().map(|(k, v)| (*k, v.as_str())).collect();
        upsert_env_file(&env_path, &pairs)?;
    }
    run_compose(opts, tenancy, &["up", "-d"])?;
    println!(
        "noite: started (project={}, tenancy={})",
        opts.project,
        tenancy.as_str()
    );
    Ok(())
}

pub fn cmd_compose(opts: &GlobalOpts, sub: &[&str]) -> Result<(), String> {
    let env_map = read_env_file(&opts.dir.join(".env"))?;
    run_compose(opts, resolve_tenancy(None, &env_map)?, sub)
}

pub fn cmd_update(
    opts: &GlobalOpts,
    version: Option<&str>,
    skip_backup: bool,
) -> Result<(), String> {
    if let Some(v) = version {
        validate_version_tag(v)?;
    }
    let env_path = opts.dir.join(".env");
    let env_map = read_env_file(&env_path)?;
    let tenancy = resolve_tenancy(None, &env_map)?;
    if !skip_backup && env_map.contains_key("NOITE_BACKUP_RECIPIENT") {
        run_ops_script(opts, "sh", "backup.sh", &[], &[])?;
    }
    if let Some(v) = version {
        let image = format!("ghcr.io/ryuzcorp/noite:{v}");
        if opts.dry_run {
            println!("[dry-run] set NOITE_IMAGE={image}");
        } else {
            upsert_env_file(&env_path, &[("NOITE_IMAGE", &image)])?;
        }
    }
    run_compose(opts, tenancy, &["pull"])?;
    run_compose(opts, tenancy, &["up", "-d"])?;
    if ["ops/doctor.sh", "docker/doctor.sh"]
        .iter()
        .any(|p| opts.dir.join(p).exists())
    {
        run_ops_script(opts, "sh", "doctor.sh", &[], &[])?;
    }
    println!("noite: update complete (project={})", opts.project);
    Ok(())
}

pub fn cmd_status(opts: &GlobalOpts, as_json: bool) -> Result<(), String> {
    let env_map = read_env_file(&opts.dir.join(".env"))?;
    let tenancy = resolve_tenancy(None, &env_map)?;
    let domain = env_map
        .get("BASE_DOMAIN")
        .map_or("localhost", String::as_str);
    let image = env_map
        .get("NOITE_IMAGE")
        .map_or("(compose default)", String::as_str);
    let engine = detect_engine().ok();
    let eng_s = engine.map_or("none", Engine::bin);
    if as_json {
        println!(
            "{{\"cli_version\":\"{}\",\"project\":\"{}\",\"engine\":\"{eng_s}\",\"tenancy\":\"{}\",\"base_domain\":\"{}\",\"image\":\"{}\"}}",
            json_escape(VERSION), json_escape(&opts.project), tenancy.as_str(),
            json_escape(domain), json_escape(image),
        );
    } else {
        println!("Noite CLI v{VERSION} (project={}, engine={eng_s}, tenancy={}, domain={domain}, image={image})", opts.project, tenancy.as_str());
        if let Some(eng) = engine.filter(|_| compose_dir(&opts.dir).join("compose.yaml").exists()) {
            let args = compose_argv(&opts.dir, &opts.project, tenancy, &["ps"])?;
            let _ = exec_checked(eng.bin(), &opts.dir, &args, &[], opts.dry_run);
        }
    }
    Ok(())
}
