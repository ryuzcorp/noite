//! Storage inventory over the deployed wrangler config, plus the shared
//! wrangler parsing. Backends live in `d1` / `durable` / `r2`.
use anyhow::Context;
use serde::Serialize;
use serde_json::Value;

use crate::config::Config;
use crate::credentials::Scope;
use crate::models::{App, Environment};
use crate::{deploy::source, git::forge};

pub mod d1;
pub mod durable;
pub mod kv;
pub mod r2;

pub use d1::{
    d1_delete_rows, d1_exec_batch_raw, d1_exec_sql_raw, d1_export_dump, d1_query_raw,
    d1_query_raw_unwrapped, d1_restore_dump_file, d1_rows, d1_schema, d1_tables, d1_write,
    tenant_sql_message, RAW_QUERY_MAX_ROWS,
};
pub use durable::do_instances;
pub use r2::{r2_delete_many, r2_get, r2_get_stream, r2_list, r2_put, r2_raw, R2Stream};
/// Where one storage call reads or writes: production (the app's own fleet
/// bucket) or one preview environment (its own `envs/<slug>/<label>` bucket
/// prefix, stack spec §4.2). [`TargetStore::scope`] names the credential scope
/// for the call; the CLI env is built scoped to that prefix by
/// [`crate::host::s3::cello_cli_env_scoped`] (same issuance as the release
/// command), so a preview call carries keys that cannot name the
/// production prefix even with a crafted bucket — on installs with scoped
/// credential providers (the bundled RustFS or MinIO). Root-key installs
/// (single-tenant on root credentials, or `Auto` resolving to AWS/R2) mint
/// no scoped keys and fall back to root keys (see
/// [`crate::host::s3::cello_cli_env_scoped`]), exactly like the release
/// command. The Durable Object probe
/// ports and the token it presents come from the same side, so a preview
/// inspection can never touch the production fleet. `Copy` so call sites
/// and tests pass it by value.
#[derive(Debug, Clone, Copy)]
pub struct TargetStore<'a> {
    pub app: &'a App,
    pub env: Option<&'a Environment>,
}

impl<'a> TargetStore<'a> {
    /// The fleet bucket the call addresses.
    pub fn bucket(self) -> &'a str {
        match self.env {
            Some(env) => env.fleet_bucket.as_str(),
            None => self.app.fleet_bucket.as_str(),
        }
    }

    /// The credential scope for the call: [`Scope::environment`] for a
    /// preview (keys minted for the preview's own prefix only, never
    /// production's), [`Scope::app`] for production.
    pub fn scope(self) -> Scope {
        match self.env {
            Some(env) => Scope::environment(env),
            None => Scope::app(self.app),
        }
    }

    /// The internal port the Durable Object probe dials: the preview
    /// fleet's own listener when one is addressed.
    pub fn internal_port(self) -> Option<i64> {
        match self.env {
            Some(env) => env.internal_port,
            None => self.app.internal_port,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageItem {
    pub app_id: String,
    pub app_slug: String,
    pub app_name: String,
    pub kind: String, // "d1" | "do" | "r2"
    pub id: String,   // unique across kinds: "{kind}:{name}"
    pub name: String, // d1 database_name, do class_name, or r2 bucket_name
}

pub(crate) fn parse_wrangler(text: &str) -> anyhow::Result<serde_json::Value> {
    // wrangler.jsonc is JSONC (comments/trailing commas); serde_json is strict.
    // Comments go first, so a comma followed by a comment and then `}` is
    // still seen as trailing.
    let uncommented = strip_jsonc_comments(text);
    serde_json::from_str(&strip_trailing_commas(&uncommented)).context("parse wrangler config")
}

/// `//` and `/* */` comments removed outside strings (line breaks kept).
fn strip_jsonc_comments(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_string = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_line_comment {
            if c == '\n' {
                in_line_comment = false;
                clean.push(c);
            }
        } else if in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                in_block_comment = false;
                chars.next();
            }
        } else if in_string {
            clean.push(c);
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    clean.push(esc);
                }
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '/' && chars.peek() == Some(&'/') {
            in_line_comment = true;
            chars.next();
        } else if c == '/' && chars.peek() == Some(&'*') {
            in_block_comment = true;
            chars.next();
        } else {
            in_string = c == '"';
            clean.push(c);
        }
    }
    clean
}

/// Commas directly before `}` or `]` (whitespace between) removed outside
/// strings. Expects comment-free input.
fn strip_trailing_commas(text: &str) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let mut clean = String::with_capacity(text.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            clean.push(c);
            if c == '\\' {
                if let Some(&esc) = chars.get(i + 1) {
                    clean.push(esc);
                    i += 1;
                }
            } else if c == '"' {
                in_string = false;
            }
        } else if c == ',' {
            let following = chars[i + 1..].iter().find(|x| !x.is_whitespace());
            if !matches!(following, Some('}' | ']')) {
                clean.push(c);
            }
        } else {
            in_string = c == '"';
            clean.push(c);
        }
        i += 1;
    }
    clean
}

/// The deployed wrangler config, or `None` when there is none to read yet
/// (nothing pushed, or no wrangler.json(c)): such an app has no storage.
pub async fn deployed_wrangler(
    cfg: &Config,
    app: &App,
) -> anyhow::Result<Option<serde_json::Value>> {
    // What the last deploy uploaded; covers configs the source does not hold
    // (cloudflare.config.ts, a built dist/wrangler.json).
    if let Some(json) = app.deployed_config.as_deref() {
        return Ok(Some(serde_json::from_str(json)?));
    }
    let bare = forge::read_mirror_cfg(cfg, &app.slug).await?;
    let Some(rev) = forge::read_rev(&bare, app, None).await? else {
        return Ok(None);
    };
    for candidate in ["wrangler.jsonc", "wrangler.json", "wrangler.toml"] {
        if let Ok(blob) = source::read_blob(&bare, &rev, candidate).await {
            if blob.text.trim().is_empty() || blob.binary {
                continue;
            }
            if candidate.ends_with(".toml") {
                // TOML is out of scope for now (jsonc/json only).
                continue;
            }
            return parse_wrangler(&blob.text).map(Some);
        }
    }
    Ok(None)
}

pub async fn list_storage(
    cfg: &Config,
    app: &App,
    env: Option<&Environment>,
) -> anyhow::Result<Vec<StorageItem>> {
    let cfg_v = match env {
        // A preview's bindings come from its own environment row
        // (`environment.deployed_config`, written by its last deploy). A
        // preview deployed before config recording has no row yet and falls
        // back to the app's config; the next preview deploy repairs it.
        Some(env) => match env.deployed_config.as_deref() {
            Some(text) => serde_json::from_str(text)?,
            None => match deployed_wrangler(cfg, app).await? {
                Some(value) => value,
                None => return Ok(Vec::new()),
            },
        },
        None => match deployed_wrangler(cfg, app).await? {
            Some(value) => value,
            None => return Ok(Vec::new()),
        },
    };
    let mut items = Vec::new();
    if let Some(Value::Array(dbs)) = cfg_v.get("d1_databases") {
        for db in dbs {
            let name = db
                .get("database_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if name.is_empty() {
                continue;
            }
            items.push(StorageItem {
                app_id: app.id.clone(),
                app_slug: app.slug.clone(),
                app_name: app.name.clone(),
                kind: "d1".into(),
                id: format!("d1:{name}"),
                name: name.to_string(),
            });
        }
    }
    if let Some(Value::Array(buckets)) = cfg_v.get("r2_buckets") {
        for b in buckets {
            let name = b.get("bucket_name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            items.push(StorageItem {
                app_id: app.id.clone(),
                app_slug: app.slug.clone(),
                app_name: app.name.clone(),
                kind: "r2".into(),
                id: format!("r2:{name}"),
                name: name.to_string(),
            });
        }
    }
    if let Some(Value::Object(dos)) = cfg_v.get("durable_objects") {
        if let Some(Value::Array(bindings)) = dos.get("bindings") {
            for b in bindings {
                let cls = b.get("class_name").and_then(|v| v.as_str()).unwrap_or("");
                let binding = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if cls.is_empty() {
                    continue;
                }
                items.push(StorageItem {
                    app_id: app.id.clone(),
                    app_slug: app.slug.clone(),
                    app_name: app.name.clone(),
                    kind: "do".into(),
                    id: format!("do:{binding}:{cls}"),
                    name: cls.to_string(),
                });
            }
        }
    }
    Ok(items)
}
/// The deployed config's `(binding, database_name)` pairs for D1, in
/// declaration order: the Void remote plane names bindings (what the app
/// code binds as), while `cello d1` addresses `database_name`. Reads the
/// same recorded config [`list_storage`] does (the environment's own row
/// for a preview, the app's production config otherwise). Entries with an
/// empty `binding` or `database_name` are skipped, like the nameless items
/// above.
pub async fn d1_binding_map(
    cfg: &Config,
    app: &App,
    env: Option<&Environment>,
) -> anyhow::Result<Vec<(String, String)>> {
    let cfg_v = match env {
        Some(env) => match env.deployed_config.as_deref() {
            Some(text) => serde_json::from_str(text)?,
            None => match deployed_wrangler(cfg, app).await? {
                Some(value) => value,
                None => return Ok(Vec::new()),
            },
        },
        None => match deployed_wrangler(cfg, app).await? {
            Some(value) => value,
            None => return Ok(Vec::new()),
        },
    };
    let mut out = Vec::new();
    if let Some(Value::Array(dbs)) = cfg_v.get("d1_databases") {
        for db in dbs {
            let binding = db.get("binding").and_then(|v| v.as_str()).unwrap_or("");
            let name = db
                .get("database_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if binding.is_empty() || name.is_empty() {
                continue;
            }
            out.push((binding.to_string(), name.to_string()));
        }
    }
    Ok(out)
}

/// One KV namespace bound in the deployed config: the app-facing binding
/// name and the Cello namespace id `cello kv` addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KvBinding {
    pub binding: String,
    pub namespace_id: String,
}

/// KV namespaces bound in the deployed config, in declaration order. Reads
/// the same recorded config [`list_storage`] does (a preview's own row when
/// one is addressed, the app's production config otherwise).
pub async fn kv_bindings(
    cfg: &Config,
    app: &App,
    env: Option<&Environment>,
) -> anyhow::Result<Vec<KvBinding>> {
    let cfg_v = match env {
        Some(env) => match env.deployed_config.as_deref() {
            Some(text) => serde_json::from_str(text)?,
            None => match deployed_wrangler(cfg, app).await? {
                Some(value) => value,
                None => return Ok(Vec::new()),
            },
        },
        None => match deployed_wrangler(cfg, app).await? {
            Some(value) => value,
            None => return Ok(Vec::new()),
        },
    };
    let mut out = Vec::new();
    if let Some(Value::Array(namespaces)) = cfg_v.get("kv_namespaces") {
        for entry in namespaces {
            let binding = entry.get("binding").and_then(Value::as_str).unwrap_or("");
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            if binding.is_empty() || id.is_empty() {
                continue;
            }
            out.push(KvBinding {
                binding: binding.to_string(),
                namespace_id: id.to_string(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::parse_wrangler;

    #[test]
    fn jsonc_comments_and_trailing_commas_are_accepted() {
        // A trailing comma followed by a comment used to survive comment
        // stripping and fail the deploy ("trailing comma at line N").
        let text = r#"{
  "name": "a", // the worker
  "assets": { "directory": "./dist/" /* built */, },
  "vars": { "URL": "https://x.dev/a//b", "Q": "say \"hi\", }" },
  "flags": ["nodejs_compat", /* more later */ ],
  // trailing
}"#;
        let value = parse_wrangler(text).expect("valid JSONC");
        assert_eq!(value["name"], "a");
        assert_eq!(value["assets"]["directory"], "./dist/");
        assert_eq!(value["vars"]["URL"], "https://x.dev/a//b");
        assert_eq!(value["vars"]["Q"], "say \"hi\", }");
        assert_eq!(value["flags"], serde_json::json!(["nodejs_compat"]));
    }

    #[test]
    fn a_comma_between_members_is_kept() {
        assert!(parse_wrangler(r#"{"a": 1 /* x */, "b": 2}"#).is_ok());
        assert!(parse_wrangler(r#"{"a": 1 "b": 2}"#).is_err());
    }
}
