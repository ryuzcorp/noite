use super::*;

#[cfg(unix)]
#[test]
fn deploy_root_must_stay_in_the_worktree() {
    use std::os::unix::fs::symlink;
    let base = std::env::temp_dir().join(format!("noite-deploy-root-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (src, outside) = (base.join("src"), base.join("outside"));
    std::fs::create_dir_all(src.join("dist")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("wrangler.json"), "{}").unwrap();
    let src = src.canonicalize().unwrap();

    assert_eq!(
        contained_deploy_root(&src, &src.join("dist")).unwrap(),
        src.join("dist")
    );
    symlink(&outside, src.join("evil")).unwrap();
    assert!(contained_deploy_root(&src, &src.join("evil")).is_err());
    symlink(
        outside.join("wrangler.json"),
        src.join("dist/wrangler.json"),
    )
    .unwrap();
    assert!(contained_deploy_root(&src, &src.join("dist")).is_err());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn runner_keys_are_stripped_and_other_keys_survive() {
    let jsonc = "{\n  // tenant comment\n  \"name\": \"a\",\n  \"release\": \"bun run migrate\",\n  \"build\": { \"command\": \"make\" },\n  \"main\": \"index.js\"\n}";
    let (out, dropped, _) = translate_wrangler_config(jsonc)
        .unwrap()
        .expect("rewritten");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("release").is_none());
    assert!(v.get("build").is_none());
    assert_eq!(v["name"], "a");
    assert_eq!(v["main"], "index.js");
    assert!(
        dropped.is_empty(),
        "runner keys are not reported: {dropped:?}"
    );
    // No keys to strip, but the missing default rules still rewrite it.
    let (out, _, _) = translate_wrangler_config("{\"name\": \"a\"}")
        .unwrap()
        .expect("rewritten for the missing rules");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["rules"].is_array());
}

#[test]
fn cloudflare_only_keys_are_translated_away_before_cello_deploy() {
    // Ember's shape: deployment-target metadata plus bindings Noite does
    // not provide. Cello refuses those, so the runner translates them
    // away and the deploy succeeds with `env.IMAGES` missing; `send_email`
    // is now honoured as Cello's native binding through the cohosted
    // proxy.
    let jsonc = "{\n  \"name\": \"ember\",\n  \"main\": \"apps/worker/src/index.ts\",\n  \"compatibility_flags\": [\"nodejs_compat\"],\n  \"observability\": { \"enabled\": true },\n  \"upload_source_maps\": true,\n  \"workers_dev\": true,\n  \"preview_urls\": false,\n  \"previews\": {},\n  \"images\": { \"binding\": \"IMAGES\" },\n  \"send_email\": [{ \"name\": \"EMAIL\" }],\n  \"vars\": { \"STORAGE_BACKEND\": \"do-sqlite\" },\n  \"d1_databases\": [{ \"binding\": \"DB\" }]\n}";
    let (out, mut dropped, _) = translate_wrangler_config(jsonc)
        .unwrap()
        .expect("rewritten");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    dropped.sort();
    assert_eq!(
        dropped,
        [
            "images",
            "observability",
            "preview_urls",
            "previews",
            "upload_source_maps",
            "workers_dev",
        ]
    );
    for key in dropped.iter() {
        assert!(v.get(key).is_none(), "{key} survives");
    }
    assert_eq!(
        v["send_email"],
        json!([{"name": "EMAIL", "service": "noite-void-proxy"}])
    );
    assert_eq!(v["name"], "ember");
    assert_eq!(v["main"], "apps/worker/src/index.ts");
    assert_eq!(v["vars"]["STORAGE_BACKEND"], "do-sqlite");
    assert_eq!(v["d1_databases"][0]["binding"], "DB");
}

#[test]
fn native_bindings_map_to_cello_and_placement_is_validated() {
    let config = "{\n  \"name\": \"native\",\n  \"main\": \"worker.js\",\n  \"ai\": {\"binding\": \"AI\"},\n  \"send_email\": [{\"name\": \"EMAIL\", \"allowed_sender_addresses\": [\"a@example.com\"]}, {\"name\": \"EMAIL2\", \"destination_address\": \"b@example.com\"}],\n  \"placement\": {\"mode\": \"smart\", \"hint\": \"wnam\"},\n  \"limits\": {\"cpu_ms\": 100, \"subrequests\": 10},\n  \"version_metadata\": {\"binding\": \"VERSION\"}\n}";
    let (out, dropped, _) = translate_wrangler_config(config)
        .unwrap()
        .expect("rewritten");
    assert!(dropped.is_empty(), "{dropped:?}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["ai"],
        json!({"binding": "AI", "service": "noite-void-proxy"})
    );
    assert_eq!(
        v["send_email"],
        json!([
            {"name": "EMAIL", "service": "noite-void-proxy", "allowed_sender_addresses": ["a@example.com"]},
            {"name": "EMAIL2", "service": "noite-void-proxy", "destination_address": "b@example.com"}
        ])
    );
    assert!(v.get("placement").is_none(), "single-host no-op");
    assert_eq!(v["limits"], json!({"cpu_ms": 100, "subrequests": 10}));
    assert_eq!(v["version_metadata"], json!({"binding": "VERSION"}));
    // A different delivery/AI service is platform-owned, and a malformed
    // placement is refused with Void's exact shape message.
    for bad in [
        "{\"name\":\"x\",\"send_email\":[{\"name\":\"EMAIL\",\"service\":\"other\"}]}",
        "{\"name\":\"x\",\"send_email\":[{\"name\":\"__VOID_PROXY\"}]}",
        "{\"name\":\"x\",\"send_email\":[{\"name\":\"ASSETS\"}]}",
        "{\"name\":\"x\",\"send_email\":[{\"name\":\"USAGE_EVENTS_QUEUE\"}]}",
        "{\"name\":\"x\",\"send_email\":[{\"name\":\" EMAIL \"}]}",
        "{\"name\":\"x\",\"ai\":{\"binding\":\"AI\",\"service\":\"other\"}}",
        "{\"name\":\"x\",\"ai\":{\"binding\":\"__VOID_PROXY\"}}",
        "{\"name\":\"x\",\"ai\":{\"binding\":\"ASSETS\"}}",
        "{\"name\":\"x\",\"ai\":{\"binding\":\" AI \"}}",
        "{\"name\":\"x\",\"placement\":{\"mode\":\"maybe\"}}",
        "{\"name\":\"x\",\"placement\":{\"mode\":\"off\",\"extra\":1}}",
    ] {
        assert!(translate_wrangler_config(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn native_proxy_apps_keep_their_config_and_get_no_identity_vars() {
    let tree = crate::testutil::TempDir::new("noite-native-proxy");
    let path = tree.path().join("wrangler.json");
    let original = r#"{
  "name": "native",
  "main": "worker.js",
  "ai": {"binding": "AI", "service": "noite-void-proxy"},
  "send_email": [{"name": "EMAIL", "service": "noite-void-proxy"}],
  "kv_namespaces": [{"binding": "ISR_CACHE", "id": "my-own-cache"}]
}"#;
    std::fs::write(&path, original).unwrap();
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "native",
            slug: "native",
            user_id: "local",
            subdomain: "native.localhost",
            listen: 31010,
            internal: 31011,
        },
    )
    .await
    .unwrap();
    let (token, log) = super::prepare_proxy_runtime(
        &pool,
        &app,
        None,
        None,
        tree.path(),
        &[],
        None,
        "Settings",
        false,
        false,
        true,
    )
    .await
    .unwrap();
    assert!(token.is_some(), "proxy script still gets its token");
    assert!(log.unwrap().contains("__VOID_PROXY_TOKEN"));
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, original, "native config must not gain runner vars");
    assert!(!after.contains("__VOID_PROXY_TOKEN"));
    assert!(!after.contains("__VOID_ACCESS_IDENTITY"));
    assert!(!after.contains("__PROJECT_ID"));
    assert!(
        !after.contains("\"__VOID_PROXY\""),
        "no __VOID_PROXY service added"
    );
    assert!(after.contains("\"binding\": \"ISR_CACHE\", \"id\": \"my-own-cache\""));
}

#[test]
fn version_metadata_fills_from_the_deployment_identity() {
    let tree = crate::testutil::TempDir::new("noite-version-meta");
    std::fs::write(
        tree.path().join("wrangler.json"),
        r#"{"name":"v","main":"w.js","version_metadata":{"binding":"VERSION","tag":"v1"}}"#,
    )
    .unwrap();
    assert!(
        super::fill_version_metadata(tree.path(), "dep-42", "2026-12-17T12:00:00.000Z").unwrap()
    );
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tree.path().join("wrangler.json")).unwrap())
            .unwrap();
    assert_eq!(
        value["version_metadata"],
        json!({
            "binding": "VERSION",
            "id": "dep-42",
            "tag": "v1",
            "timestamp": "2026-12-17T12:00:00.000Z",
        })
    );
    // Configs without the binding are left alone.
    let plain = crate::testutil::TempDir::new("noite-version-plain");
    std::fs::write(plain.path().join("wrangler.json"), r#"{"name":"v"}"#).unwrap();
    assert!(
        !super::fill_version_metadata(plain.path(), "dep-42", "2026-12-17T12:00:00.000Z").unwrap()
    );
}

#[test]
fn wrangler_default_module_rules_are_added_when_absent() {
    // Wrangler bundles Text (.txt, .html, .sql), Data (.bin) and
    // CompiledWasm (.wasm) without a `rules` key; Cello only honors
    // declared rules, so the runner injects the same defaults instead of
    // failing the build on the first text import.
    let (out, _, rules_added) = translate_wrangler_config("{\"name\": \"a\", \"main\": \"w.ts\"}")
        .unwrap()
        .expect("rewritten for the missing rules");
    assert!(rules_added, "the log line needs the flag");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let rules = v["rules"].as_array().expect("rules injected");
    let text = rules
        .iter()
        .find(|r| r["type"] == "Text")
        .expect("a Text rule");
    for glob in ["**/*.txt", "**/*.html", "**/*.sql"] {
        assert!(
            text["globs"]
                .as_array()
                .is_some_and(|g| g.contains(&json!(glob))),
            "{glob} covered"
        );
    }
    // A config that names its own rules is left alone: the author took
    // control of loaders, so there is nothing to translate.
    let untouched =
        "{\"name\": \"a\", \"rules\": [{\"type\": \"Text\", \"globs\": [\"**/*.md\"]}]}";
    assert!(translate_wrangler_config(untouched).unwrap().is_none());
}

/// A source config that is a symlink is refused, not rewritten through:
/// the default-rule injection makes nearly every config need a rewrite,
/// and the write runs as the runner.
#[tokio::test]
async fn a_symlinked_source_config_is_refused_not_rewritten() {
    let tree = crate::testutil::TempDir::new("noite-strip-symlink");
    let outside = crate::testutil::TempDir::new("noite-strip-outside");
    let target = outside.path().join("victim.json");
    let original = "{\"name\": \"victim\"}";
    std::fs::write(&target, original).unwrap();
    std::os::unix::fs::symlink(&target, tree.path().join("wrangler.json")).unwrap();
    let err = super::strip_runner_keys(tree.path())
        .await
        .expect_err("a symlinked config is refused");
    assert!(err.to_string().contains("symlink"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
}

/// Cello refuses the whole deploy on one rule glob it cannot read as an
/// extension match (`rule_extension` in Cello's `deploy.rs`: `**/*.`
/// then a name with none of `* ? . / \ [ {`). The injected defaults land
/// in every rule-less config, so one bad glob fails every such deploy.
#[test]
fn injected_module_rule_globs_are_cello_extension_matches() {
    let rules = super::wrangler_default_module_rules();
    let globs: Vec<&str> = rules
        .as_array()
        .expect("rules")
        .iter()
        .flat_map(|rule| rule["globs"].as_array().expect("globs"))
        .map(|glob| glob.as_str().expect("glob string"))
        .collect();
    assert!(!globs.is_empty());
    for glob in globs {
        let ext = glob.strip_prefix("**/*.").unwrap_or_else(|| {
            panic!("{glob:?} is not of the form **/*.ext");
        });
        assert!(
            !ext.is_empty() && !ext.contains(['*', '?', '.', '/', '\\', '[', '{']),
            "cello refuses {glob:?}"
        );
    }
}

/// Cello refuses `rules` next to `no_bundle`, so a no-bundle config gets
/// none injected (and is not rewritten for them).
#[test]
fn no_bundle_configs_get_no_injected_rules() {
    let config = "{\"name\": \"a\", \"main\": \"w.js\", \"no_bundle\": true}";
    assert!(translate_wrangler_config(config).unwrap().is_none());
    let with_cf_key =
        "{\"name\": \"a\", \"main\": \"w.js\", \"no_bundle\": true, \"workers_dev\": true}";
    let (out, dropped, rules_added) = translate_wrangler_config(with_cf_key)
        .unwrap()
        .expect("rewritten for the Cloudflare-only key");
    assert_eq!(dropped, vec!["workers_dev".to_string()]);
    assert!(!rules_added);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("rules").is_none(), "{out}");
}

#[test]
fn build_script_is_read_from_scripts_only() {
    assert!(has_build_script(
        &json!({ "scripts": { "build": "vite build" } })
    ));
    assert!(!has_build_script(&json!({ "scripts": { "build": " " } })));
    // A dependency named "build" used to count as a build script.
    assert!(!has_build_script(
        &json!({ "dependencies": { "build": "1.0.0" } })
    ));
    assert!(!has_build_script(&json!({ "name": "x" })));
}

#[test]
fn wrangler_build_command_and_cwd() {
    let b =
        parse_wrangler_build(&json!({ "build": { "command": " npm run build ", "cwd": "web" } }))
            .unwrap()
            .unwrap();
    assert_eq!(b.command, "npm run build");
    assert_eq!(b.cwd, std::path::PathBuf::from("web"));
    assert!(parse_wrangler_build(&json!({ "build": { "command": "" } }))
        .unwrap()
        .is_none());
    assert!(parse_wrangler_build(&json!({ "name": "x" }))
        .unwrap()
        .is_none());
    assert!(parse_wrangler_build(&json!({ "build": { "command": "x", "cwd": "../up" } })).is_err());
    assert!(parse_wrangler_build(&json!({ "build": { "command": "x", "cwd": "/etc" } })).is_err());
}

#[test]
fn failure_summary_finds_the_error_line() {
    // Vite: a heading, then the message on the next line.
    let vite = "bun [\"run\", \"build\"] exit Some(1)\nvite v7.3.6 building...\nerror during build:\n[vite]: Rollup failed to resolve import \"x\" from \"src/index.ts\".\nerror: script \"build\" exited with code 1";
    assert_eq!(
        failure_summary("build", vite),
        "build failed: [vite]: Rollup failed to resolve import \"x\" from \"src/index.ts\"."
    );
    // No error line: the error's own first line.
    assert_eq!(
        failure_summary("deploy", "cello deploy timed out\nsomething"),
        "deploy failed: cello deploy timed out"
    );
}

#[test]
fn container_platform_follows_the_nodes_arch() {
    assert_eq!(go_arch("x86_64"), "amd64");
    assert_eq!(go_arch("aarch64"), "arm64");
    assert_eq!(go_arch("riscv64"), "riscv64");
}
