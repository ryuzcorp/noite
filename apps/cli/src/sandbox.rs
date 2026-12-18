//! Opt-in commit-bound sandbox workspace commands (grant bearer from
//! NOITE_GRANT).

use serde_json::Value;

use crate::http::{
    encode_component, parse_args, print_json, v2_connection, v2_delete, v2_get, v2_post, ParsedArgs,
};

/// `POST /api/v1/projects/{project_id}/sandboxes`.
pub(crate) fn sandbox_open_path(project: &str) -> String {
    format!("/api/v1/projects/{}/sandboxes", encode_component(project))
}

/// `GET /api/v1/projects/{project_id}/sandboxes/{sandbox_id}`.
pub(crate) fn sandbox_path(project: &str, sandbox: &str) -> String {
    format!(
        "{}/{}",
        sandbox_open_path(project),
        encode_component(sandbox)
    )
}

/// `POST .../close`.
pub(crate) fn sandbox_close_path(project: &str, sandbox: &str) -> String {
    format!("{}/close", sandbox_path(project, sandbox))
}

/// `POST .../exec`.
pub(crate) fn sandbox_exec_path(project: &str, sandbox: &str) -> String {
    format!("{}/exec", sandbox_path(project, sandbox))
}

/// `GET/POST .../execs/{exec_id}[/cancel]`.
pub(crate) fn sandbox_exec_poll_path(project: &str, sandbox: &str, exec: &str) -> String {
    format!(
        "{}/execs/{}",
        sandbox_path(project, sandbox),
        encode_component(exec)
    )
}

/// `POST/GET .../ports`.
pub(crate) fn sandbox_ports_path(project: &str, sandbox: &str) -> String {
    format!("{}/ports", sandbox_path(project, sandbox))
}

/// `DELETE .../ports/{port}`.
pub(crate) fn sandbox_port_path(project: &str, sandbox: &str, port: &str) -> String {
    format!(
        "{}/{}",
        sandbox_ports_path(project, sandbox),
        encode_component(port)
    )
}

fn require_project(project: &str) -> Result<String, String> {
    if project.is_empty() {
        Err("project required: --project <id>".into())
    } else {
        Ok(project.to_string())
    }
}

fn connect(parsed: &ParsedArgs) -> Result<crate::http::V2Connection, (u8, String)> {
    v2_connection(parsed.value("--runner-url")).map_err(|e| (1, e))
}

fn output(result: Result<Value, String>) -> Result<(), (u8, String)> {
    let data = result.map_err(|e| (1, e))?;
    print_json(&data)
}

fn build_open_payload(sha: &str, image: &str, ttl: &str) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("sha".into(), Value::String(sha.to_string()));
    obj.insert("image".into(), Value::String(image.to_string()));
    if !ttl.is_empty() {
        obj.insert("ttlSeconds".into(), Value::String(ttl.to_string()));
    }
    Value::Object(obj)
}

fn build_exec_payload(command: &str, pty: bool) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("command".into(), Value::String(command.to_string()));
    if pty {
        obj.insert("pty".into(), Value::String("true".into()));
    }
    Value::Object(obj)
}

fn build_ports_payload(grant: &str, ttl: &str) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("port".into(), Value::String(grant.to_string()));
    if !ttl.is_empty() {
        obj.insert("ttlSeconds".into(), Value::String(ttl.to_string()));
    }
    Value::Object(obj)
}

fn build_close_payload(reason: &str) -> Value {
    let mut obj = serde_json::Map::new();
    if !reason.is_empty() {
        obj.insert("reason".into(), Value::String(reason.to_string()));
    }
    Value::Object(obj)
}

fn usage() -> String {
    "Usage: noite sandbox <open|exec|ports|close> [options]".into()
}

pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err((2, usage()));
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{}", usage());
        return Ok(());
    }
    let rest = &args[1..];

    match sub {
        "open" => {
            let parsed = parse_args(
                rest,
                &["--project", "--sha", "--image", "--ttl", "--runner-url"],
                &[],
            )?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            parsed.expect_positionals(&[])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let sha = parsed.value("--sha");
            if sha.is_empty() {
                return Err((1, "sha required: --sha <pinned-sha>".into()));
            }
            let image = parsed.value("--image");
            if image.is_empty() {
                return Err((1, "image required: --image <name@sha256:...>".into()));
            }
            let payload = build_open_payload(sha, image, parsed.value("--ttl"));
            output(v2_post(&conn, &sandbox_open_path(&project), &payload))
        }
        "exec" => {
            let parsed = parse_args(
                rest,
                &[
                    "--project",
                    "--command",
                    "--poll",
                    "--cancel",
                    "--runner-url",
                ],
                &["--pty"],
            )?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["sandbox"])?;
            let sandbox = &pos[0];
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let conn = connect(&parsed)?;

            let poll = parsed.value("--poll");
            if !poll.is_empty() {
                return output(v2_get(
                    &conn,
                    &sandbox_exec_poll_path(&project, sandbox, poll),
                ));
            }

            let cancel = parsed.value("--cancel");
            if !cancel.is_empty() {
                let path = format!(
                    "{}/cancel",
                    sandbox_exec_poll_path(&project, sandbox, cancel)
                );
                return output(v2_post(&conn, &path, &Value::Object(Default::default())));
            }

            let command = parsed.value("--command");
            if command.is_empty() {
                return Err((
                    1,
                    "command required: --command <shell line> (or --poll/--cancel <exec-id>)"
                        .into(),
                ));
            }

            let payload = build_exec_payload(command, parsed.flag("--pty"));
            output(v2_post(
                &conn,
                &sandbox_exec_path(&project, sandbox),
                &payload,
            ))
        }
        "ports" => {
            let parsed = parse_args(
                rest,
                &["--project", "--grant", "--ttl", "--revoke", "--runner-url"],
                &["--list"],
            )?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["sandbox"])?;
            let sandbox = &pos[0];
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let conn = connect(&parsed)?;

            if parsed.flag("--list") {
                return output(v2_get(&conn, &sandbox_ports_path(&project, sandbox)));
            }

            let revoke = parsed.value("--revoke");
            if !revoke.is_empty() {
                return output(v2_delete(
                    &conn,
                    &sandbox_port_path(&project, sandbox, revoke),
                ));
            }

            let grant = parsed.value("--grant");
            if grant.is_empty() {
                return Err((
                    1,
                    "port required: --grant <port> (or --list, or --revoke <port>)".into(),
                ));
            }

            let payload = build_ports_payload(grant, parsed.value("--ttl"));
            output(v2_post(
                &conn,
                &sandbox_ports_path(&project, sandbox),
                &payload,
            ))
        }
        "close" => {
            let parsed = parse_args(rest, &["--project", "--reason", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["sandbox"])?;
            let sandbox = &pos[0];
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let payload = build_close_payload(parsed.value("--reason"));
            output(v2_post(
                &conn,
                &sandbox_close_path(&project, sandbox),
                &payload,
            ))
        }
        other => Err((2, format!("unknown sandbox command `{other}`\n{}", usage()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sandbox_paths_escape_ids_and_nest_resources() {
        assert_eq!(sandbox_open_path("p1"), "/api/v1/projects/p1/sandboxes");
        assert_eq!(
            sandbox_path("p/1", "s/2"),
            "/api/v1/projects/p%2F1/sandboxes/s%2F2"
        );
        assert_eq!(
            sandbox_close_path("p/1", "s/2"),
            "/api/v1/projects/p%2F1/sandboxes/s%2F2/close"
        );
        assert_eq!(
            sandbox_exec_path("p/1", "s/2"),
            "/api/v1/projects/p%2F1/sandboxes/s%2F2/exec"
        );
        assert_eq!(
            sandbox_exec_poll_path("p1", "s1", "e/1"),
            "/api/v1/projects/p1/sandboxes/s1/execs/e%2F1"
        );
        assert_eq!(
            sandbox_ports_path("p1", "s1"),
            "/api/v1/projects/p1/sandboxes/s1/ports"
        );
        assert_eq!(
            sandbox_port_path("p1", "s1", "3000"),
            "/api/v1/projects/p1/sandboxes/s1/ports/3000"
        );
    }

    #[test]
    fn sandbox_payloads_match_reference_shapes() {
        assert_eq!(
            build_open_payload("a".repeat(40).as_str(), "img@sha256:abc", ""),
            json!({"sha": "a".repeat(40), "image": "img@sha256:abc"})
        );
        assert_eq!(
            build_open_payload("sha", "img", "60"),
            json!({"sha": "sha", "image": "img", "ttlSeconds": "60"})
        );
        assert_eq!(build_exec_payload("ls", false), json!({"command": "ls"}));
        assert_eq!(
            build_exec_payload("ls", true),
            json!({"command": "ls", "pty": "true"})
        );
        assert_eq!(build_ports_payload("3000", ""), json!({"port": "3000"}));
        assert_eq!(
            build_ports_payload("3000", "30"),
            json!({"port": "3000", "ttlSeconds": "30"})
        );
        assert_eq!(build_close_payload(""), json!({}));
        assert_eq!(build_close_payload("done"), json!({"reason": "done"}));
    }
}
