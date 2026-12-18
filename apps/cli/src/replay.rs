//! Replay v1 enqueue/reads and fixture authoring over the runner's public
//! HTTP API (grant bearer from NOITE_GRANT).

use std::collections::BTreeMap;
use std::fs;

use serde_json::Value;

use crate::http::{
    encode_component, parse_args, print_json, v2_connection, v2_get, v2_post, ParsedArgs,
};

/// `POST /api/v1/replays`.
pub(crate) fn replay_run_path() -> &'static str {
    "/api/v1/replays"
}

/// `GET /api/v1/replays/{replay_id}`.
pub(crate) fn replay_path(id: &str) -> String {
    format!("/api/v1/replays/{}", encode_component(id))
}

/// `GET /api/v1/replays/{replay_id}/diff`.
pub(crate) fn replay_diff_path(id: &str) -> String {
    format!("{}/diff", replay_path(id))
}

/// `GET /api/v1/replays/{replay_id}/display`.
pub(crate) fn replay_display_path(id: &str) -> String {
    format!("{}/display", replay_path(id))
}

/// `GET /api/v1/projects/{project_id}/d1/schema`.
pub(crate) fn schema_dump_path(project: &str, database: &str) -> String {
    let base = format!("/api/v1/projects/{}/d1/schema", encode_component(project));
    if database.is_empty() {
        base
    } else {
        format!("{base}?database={}", encode_component(database))
    }
}

fn quoted(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// Split one `KEY=value` pair; `=` inside the value is kept.
pub(crate) fn split_pair(pair: &str, flag: &str) -> Result<(String, String), String> {
    let Some(at) = pair.find('=') else {
        return Err(format!("{flag} must be KEY=value, got {}", quoted(pair)));
    };
    if at == 0 {
        return Err(format!("{flag} must be KEY=value, got {}", quoted(pair)));
    }
    let key = &pair[..at];
    let value = &pair[at + 1..];
    if value.is_empty() {
        return Err(format!("{flag} must be KEY=value, got {}", quoted(pair)));
    }
    Ok((key.to_string(), value.to_string()))
}

/// Parse comma-separated `KEY=value` items into one map. Later items win;
/// empty items parse to `{}`.
pub(crate) fn parse_pairs(
    items: &[String],
    flag: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for item in items {
        for piece in item.split(',') {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (key, value) = split_pair(trimmed, flag)?;
            out.insert(key, value);
        }
    }
    Ok(out)
}

/// Parse comma-separated `BINDING=path` items into binding/path pairs.
pub(crate) fn parse_fixture_refs(items: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for item in items {
        for piece in item.split(',') {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            out.push(split_pair(trimmed, "--fixture")?);
        }
    }
    Ok(out)
}

/// Read one UTF-8 file for the request body.
fn read_text_file(path: &str, what: &str) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|cause| format!("cannot read {what} {}: {cause}", quoted(path)))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn require_project(project: &str) -> Result<String, String> {
    if project.is_empty() {
        Err("project required: --project <id>".into())
    } else {
        Ok(project.to_string())
    }
}

fn string_map_object(map: &BTreeMap<String, String>) -> Value {
    let mut obj = serde_json::Map::new();
    for (key, value) in map {
        obj.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(obj)
}

fn replay_payload(
    project: &str,
    base: &str,
    head: &str,
    scenario: &str,
    fixtures: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("projectId".into(), Value::String(project.to_string()));
    obj.insert("baseSha".into(), Value::String(base.to_string()));
    obj.insert("headSha".into(), Value::String(head.to_string()));
    obj.insert("scenario".into(), Value::String(scenario.to_string()));
    obj.insert("fixtures".into(), string_map_object(fixtures));
    obj.insert("env".into(), string_map_object(env));
    Value::Object(obj)
}

fn connect(parsed: &ParsedArgs) -> Result<crate::http::V2Connection, (u8, String)> {
    v2_connection(parsed.value("--runner-url")).map_err(|e| (1, e))
}

fn output(result: Result<Value, String>) -> Result<(), (u8, String)> {
    let data = result.map_err(|e| (1, e))?;
    print_json(&data)
}

fn replay_usage() -> String {
    "Usage: noite replay <run|status|diff|display> [options]".into()
}

pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err((2, replay_usage()));
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{}", replay_usage());
        return Ok(());
    }
    let rest = &args[1..];

    match sub {
        "run" => {
            let parsed = parse_args(
                rest,
                &[
                    "--project",
                    "--scenario-file",
                    "--fixture",
                    "--env",
                    "--runner-url",
                ],
                &[],
            )?;
            if parsed.help {
                println!("{}", replay_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["base", "head"])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;

            let scenario_file = parsed.value("--scenario-file");
            if scenario_file.is_empty() {
                return Err((
                    1,
                    "scenario required: --scenario-file <path to noite.replay.yaml>".into(),
                ));
            }

            let scenario = read_text_file(scenario_file, "scenario file").map_err(|e| (1, e))?;

            let fixture_arg = parsed.value("--fixture");
            let fixture_items: Vec<String> = if fixture_arg.is_empty() {
                Vec::new()
            } else {
                vec![fixture_arg.to_string()]
            };
            let refs = parse_fixture_refs(&fixture_items).map_err(|e| (1, e))?;

            let mut fixtures = BTreeMap::new();
            for (binding, path) in refs {
                let content =
                    read_text_file(&path, &format!("fixture {binding}")).map_err(|e| (1, e))?;
                fixtures.insert(binding, content);
            }

            let env_arg = parsed.value("--env");
            let env_items: Vec<String> = if env_arg.is_empty() {
                Vec::new()
            } else {
                vec![env_arg.to_string()]
            };
            let env = parse_pairs(&env_items, "--env").map_err(|e| (1, e))?;

            let payload = replay_payload(&project, &pos[0], &pos[1], &scenario, &fixtures, &env);
            output(v2_post(&conn, replay_run_path(), &payload))
        }
        "status" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", replay_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["replay"])?;
            let conn = connect(&parsed)?;
            output(v2_get(&conn, &replay_path(&pos[0])))
        }
        "diff" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", replay_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["replay"])?;
            let conn = connect(&parsed)?;
            output(v2_get(&conn, &replay_diff_path(&pos[0])))
        }
        "display" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", replay_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["replay"])?;
            let conn = connect(&parsed)?;
            output(v2_get(&conn, &replay_display_path(&pos[0])))
        }
        other => Err((
            2,
            format!("unknown replay command `{other}`\n{}", replay_usage()),
        )),
    }
}

fn fixture_usage() -> String {
    "Usage: noite fixture dump-schema --project <id> [--database DB] [--runner-url URL]".into()
}

pub fn run_fixture(args: &[String]) -> Result<(), (u8, String)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err((2, fixture_usage()));
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{}", fixture_usage());
        return Ok(());
    }
    let rest = &args[1..];

    match sub {
        "dump-schema" => {
            let parsed = parse_args(rest, &["--project", "--database", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", fixture_usage());
                return Ok(());
            }
            parsed.expect_positionals(&[])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let database = parsed.value("--database");
            output(v2_get(&conn, &schema_dump_path(&project, database)))
        }
        other => Err((
            2,
            format!("unknown fixture command `{other}`\n{}", fixture_usage()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn replay_paths_escape_ids_and_name_schema_dump() {
        assert_eq!(replay_run_path(), "/api/v1/replays");
        assert_eq!(replay_path("r/1"), "/api/v1/replays/r%2F1");
        assert_eq!(replay_diff_path("r/1"), "/api/v1/replays/r%2F1/diff");
        assert_eq!(replay_display_path("r/1"), "/api/v1/replays/r%2F1/display");
        assert_eq!(schema_dump_path("p1", ""), "/api/v1/projects/p1/d1/schema");
        assert_eq!(
            schema_dump_path("p1", "DB"),
            "/api/v1/projects/p1/d1/schema?database=DB"
        );
    }

    #[test]
    fn split_pair_keeps_equals_inside_value_and_refuses_bad_pairs() {
        assert_eq!(
            split_pair("a=b=c", "--env").unwrap(),
            ("a".into(), "b=c".into())
        );
        for bad in ["bare", "=v", "k="] {
            let err = split_pair(bad, "--env").unwrap_err();
            assert!(err.contains("KEY=value"), "{err}");
        }
    }

    #[test]
    fn parse_pairs_handles_empty_items_and_later_wins() {
        assert!(parse_pairs(&[], "--env").unwrap().is_empty());
        assert!(parse_pairs(&strings(&["  , "]), "--env")
            .unwrap()
            .is_empty());
        let parsed = parse_pairs(&strings(&["a=1,b=2", "a=3"]), "--env").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get("a").map(String::as_str), Some("3"));
        assert_eq!(parsed.get("b").map(String::as_str), Some("2"));
    }

    #[test]
    fn parse_fixture_refs_splits_bindings_and_paths() {
        assert!(parse_fixture_refs(&[]).unwrap().is_empty());
        assert_eq!(
            parse_fixture_refs(&strings(&["DB=a.sql,LOG=b.sql"])).unwrap(),
            vec![
                ("DB".to_string(), "a.sql".to_string()),
                ("LOG".to_string(), "b.sql".to_string()),
            ]
        );
        assert!(parse_fixture_refs(&strings(&["DB="])).is_err());
    }

    #[test]
    fn replay_payload_carries_scenario_fixtures_and_env() {
        let mut fixtures = BTreeMap::new();
        fixtures.insert("DB".to_string(), "create table t".to_string());
        let mut env = BTreeMap::new();
        env.insert("TOKEN".to_string(), "abc".to_string());

        let payload = replay_payload(
            "p1",
            "base-sha",
            "head-sha",
            "version: 1\n",
            &fixtures,
            &env,
        );
        assert_eq!(
            payload,
            json!({
                "projectId": "p1",
                "baseSha": "base-sha",
                "headSha": "head-sha",
                "scenario": "version: 1\n",
                "fixtures": {"DB": "create table t"},
                "env": {"TOKEN": "abc"}
            })
        );
    }

    #[test]
    fn read_text_file_names_the_missing_what_and_path() {
        let missing = "/nonexistent/noite-replay-file.yaml";
        let err = read_text_file(missing, "scenario file").unwrap_err();
        assert!(
            err.starts_with("cannot read scenario file \"/nonexistent/"),
            "{err}"
        );
        assert!(err.contains(missing), "{err}");
    }
}
