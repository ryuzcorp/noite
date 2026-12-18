//! Volatility normalization (stack spec §7.1).
//!
//! Before comparison, the executor normalizes both sides identically:
//! - [`mask_json_paths`]: replace declared volatile JSON fields
//!   (`normalize.json_fields`, e.g. `$.requestId`) with [`NORMALIZED_TOKEN`].
//! - [`mask_captured_values`]: replace string leaves equal to a captured
//!   runtime value with `[captured:{name}]`, so IDs minted during the run
//!   (order IDs, tokens) never diff.
//! - [`normalize_table`]: drop ignored SQL columns, mask captured values in
//!   the remaining cells, and emit sorted canonical row JSON so row order
//!   never diffs.
//!
//! Absent paths are skipped, never error: a field missing on one side only
//! still diffs structurally (one side keeps the value, the other has none).

use std::collections::{BTreeMap, BTreeSet};

/// Replacement for masked JSON fields.
pub const NORMALIZED_TOKEN: &str = "[normalized]";
/// Longest JSON path expression accepted, in bytes.
pub const MAX_JSON_PATH_LEN: usize = 256;
/// Deepest JSON path accepted, in segments.
pub const MAX_JSON_PATH_SEGMENTS: usize = 16;

/// One segment of the strict path subset: object fields, `[*]` wildcards
/// and `[N]` indices. Shared by `capture` expressions (loader) and
/// `normalize.json_fields` (comparator), so every declared path is
/// evaluable by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Field(String),
    AnyIndex,
    Index(usize),
}

/// A parsed strict JSON path (`$.a.b`, `$.items[*].id`, `$.items[0].id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonPath {
    segments: Vec<Segment>,
}

/// Why a JSON path expression was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NormalizeError {
    #[error("empty JSON path")]
    Empty,
    #[error("bad JSON path {path:?}: {reason}")]
    BadSyntax { path: String, reason: String },
}

impl JsonPath {
    /// Parse the strict subset. Bare `$` (whole-document mask) is refused:
    /// masking everything would hide the regressions Replay exists to find.
    pub fn parse(raw: &str) -> Result<Self, NormalizeError> {
        if raw.is_empty() {
            return Err(NormalizeError::Empty);
        }
        let bad = |reason: &str| NormalizeError::BadSyntax {
            path: raw.to_string(),
            reason: reason.to_string(),
        };
        if raw.len() > MAX_JSON_PATH_LEN {
            return Err(bad("too long"));
        }
        if raw.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(bad("must not contain whitespace"));
        }
        let Some(mut rest) = raw.strip_prefix('$') else {
            return Err(bad("must start with '$'"));
        };
        let mut segments = Vec::new();
        while !rest.is_empty() {
            if segments.len() >= MAX_JSON_PATH_SEGMENTS {
                return Err(bad("too deep"));
            }
            if let Some(after_dot) = rest.strip_prefix('.') {
                let end = after_dot.find(['.', '[']).unwrap_or(after_dot.len());
                let field = &after_dot[..end];
                if !is_field(field) {
                    return Err(bad("bad field name (expected [A-Za-z_][A-Za-z0-9_]*)"));
                }
                segments.push(Segment::Field(field.to_string()));
                rest = &after_dot[end..];
            } else if rest.starts_with('[') {
                let Some(close) = rest.find(']') else {
                    return Err(bad("unclosed '['"));
                };
                let inner = &rest[1..close];
                if inner == "*" {
                    segments.push(Segment::AnyIndex);
                } else if !inner.is_empty()
                    && inner.len() <= 6
                    && inner.bytes().all(|b| b.is_ascii_digit())
                {
                    let index: usize = inner.parse().map_err(|_| bad("bad array index"))?;
                    segments.push(Segment::Index(index));
                } else {
                    return Err(bad("bad index (expected '*' or digits)"));
                }
                rest = &rest[close + 1..];
            } else {
                return Err(bad("expected '.' or '['"));
            }
        }
        if segments.is_empty() {
            return Err(bad(
                "requires at least one segment (bare '$' masks everything)",
            ));
        }
        Ok(Self { segments })
    }
}

impl JsonPath {
    /// Evaluate the path against `value`, collecting every match in
    /// document order (`[*]` expands in array order). Used by the executor
    /// to resolve `capture` expressions against step response bodies; the
    /// sibling [`mask_json_paths`] keeps the masking twin on the same
    /// segment semantics, so a declared path means the same thing in both.
    pub fn select<'v>(&self, value: &'v serde_json::Value) -> Vec<&'v serde_json::Value> {
        let mut current = vec![value];
        for segment in &self.segments {
            let mut next = Vec::new();
            for node in current {
                match segment {
                    Segment::Field(field) => {
                        if let Some(child) = node.as_object().and_then(|map| map.get(field)) {
                            next.push(child);
                        }
                    }
                    Segment::Index(index) => {
                        if let Some(child) = node.as_array().and_then(|items| items.get(*index)) {
                            next.push(child);
                        }
                    }
                    Segment::AnyIndex => {
                        if let Some(items) = node.as_array() {
                            next.extend(items.iter());
                        }
                    }
                }
            }
            current = next;
            if current.is_empty() {
                break;
            }
        }
        current
    }
}

fn is_field(field: &str) -> bool {
    if field.is_empty() || field.len() > 128 {
        return false;
    }
    let mut bytes = field.bytes();
    let first = bytes.next().expect("non-empty checked above");
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Replacement token for a captured runtime value.
pub fn captured_token(name: &str) -> String {
    format!("[captured:{name}]")
}

/// Replace every declared volatile field in `value` with
/// [`NORMALIZED_TOKEN`], in place.
pub fn mask_json_paths(value: &mut serde_json::Value, paths: &[JsonPath]) {
    for path in paths {
        mask_at(value, &path.segments);
    }
}

fn mask_at(value: &mut serde_json::Value, segments: &[Segment]) {
    let Some((head, tail)) = segments.split_first() else {
        *value = serde_json::Value::String(NORMALIZED_TOKEN.to_string());
        return;
    };
    match (value, head) {
        (serde_json::Value::Object(map), Segment::Field(field)) => {
            if let Some(child) = map.get_mut(field) {
                mask_at(child, tail);
            }
        }
        (serde_json::Value::Array(items), Segment::AnyIndex) => {
            for item in items {
                mask_at(item, tail);
            }
        }
        (serde_json::Value::Array(items), Segment::Index(index)) => {
            if let Some(child) = items.get_mut(*index) {
                mask_at(child, tail);
            }
        }
        _ => {}
    }
}

/// Replace leaves equal to a captured runtime value with
/// `[captured:{name}]`. Names iterate in sorted order, so overlapping
/// captures resolve deterministically. Strings match exactly; numbers and
/// booleans match when their canonical rendering equals the capture, so a
/// runtime id stays masked whether SQLite hands it back as `7`, `7.0`, or
/// `"7"`. Empty captures never match; other leaves are untouched.
pub fn mask_captured_values(value: &mut serde_json::Value, captures: &BTreeMap<String, String>) {
    match value {
        serde_json::Value::String(s) => {
            for (name, captured) in captures {
                if !captured.is_empty() && s == captured {
                    *s = captured_token(name);
                    break;
                }
            }
        }
        serde_json::Value::Number(number) => {
            let rendered = number.to_string();
            for (name, captured) in captures {
                if !captured.is_empty()
                    && (captured == &rendered || captures_equal_number(captured, &rendered))
                {
                    *value = serde_json::Value::String(captured_token(name));
                    break;
                }
            }
        }
        serde_json::Value::Bool(flag) => {
            let rendered = flag.to_string();
            for (name, captured) in captures {
                if !captured.is_empty() && captured == &rendered {
                    *value = serde_json::Value::String(captured_token(name));
                    break;
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                mask_captured_values(item, captures);
            }
        }
        serde_json::Value::Object(map) => {
            for child in map.values_mut() {
                mask_captured_values(child, captures);
            }
        }
        _ => {}
    }
}

/// Numeric fallback for capture masking: `2` masks `2.0` and vice versa.
/// Non-numeric captures never match a number leaf.
fn captures_equal_number(captured: &str, rendered: &str) -> bool {
    match (captured.parse::<f64>(), rendered.parse::<f64>()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Normalize one assertion's rows for comparison: drop ignored columns,
/// mask captured values in the remaining cells, and return canonical row
/// JSON sorted so row order never diffs. The executor builds `rows` from
/// the read-only assertion connection; column order in the input maps is
/// irrelevant (canonical JSON sorts keys).
pub fn normalize_table(
    rows: Vec<BTreeMap<String, serde_json::Value>>,
    ignored_columns: &BTreeSet<String>,
    captures: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        row.retain(|column, _| !ignored_columns.contains(column));
        let mut value = serde_json::Value::Object(row.into_iter().collect());
        mask_captured_values(&mut value, captures);
        out.push(serde_json::to_string(&value).expect("table row serializes"));
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(paths: &[&str]) -> Vec<JsonPath> {
        paths
            .iter()
            .map(|p| JsonPath::parse(p).expect("test path parses"))
            .collect()
    }

    #[test]
    fn masks_fields_objects_and_wildcards() {
        let mut body: serde_json::Value = serde_json::json!({
            "id": 7,
            "requestId": "req-1",
            "createdAt": "2026-12-04T00:00:00Z",
            "items": [{ "sku": "a", "requestId": "req-2" }, { "sku": "b" }],
            "first": { "id": 1 }
        });
        mask_json_paths(
            &mut body,
            &parsed(&["$.requestId", "$.items[*].requestId", "$.missing.deep.path"]),
        );
        assert_eq!(body["requestId"], serde_json::json!("[normalized]"));
        assert_eq!(
            body["items"][0]["requestId"],
            serde_json::json!("[normalized]")
        );
        assert_eq!(body["items"][0]["sku"], serde_json::json!("a"));
        assert_eq!(body["id"], serde_json::json!(7));
    }

    #[test]
    fn masks_indexed_paths() {
        let mut body: serde_json::Value =
            serde_json::json!({ "items": [{ "id": 1 }, { "id": 2 }] });
        mask_json_paths(&mut body, &parsed(&["$.items[1].id"]));
        assert_eq!(body["items"][0]["id"], serde_json::json!(1));
        assert_eq!(body["items"][1]["id"], serde_json::json!("[normalized]"));
    }

    #[test]
    fn masks_captured_values_deterministically() {
        let mut body: serde_json::Value =
            serde_json::json!({ "order": "ord_7", "other": "ord_7", "n": 7 });
        let mut captures = BTreeMap::new();
        captures.insert("order_id".to_string(), "ord_7".to_string());
        mask_captured_values(&mut body, &captures);
        assert_eq!(body["order"], serde_json::json!("[captured:order_id]"));
        assert_eq!(body["other"], serde_json::json!("[captured:order_id]"));
        assert_eq!(body["n"], serde_json::json!(7));
    }

    #[test]
    fn normalizes_tables_by_dropping_ignored_and_sorting_rows() {
        let rows = vec![
            [
                ("sku".to_string(), serde_json::json!("b")),
                ("created_at".to_string(), serde_json::json!("t2")),
                ("id".to_string(), serde_json::json!(2)),
            ]
            .into_iter()
            .collect::<BTreeMap<_, _>>(),
            [
                ("sku".to_string(), serde_json::json!("a")),
                ("created_at".to_string(), serde_json::json!("t1")),
                ("id".to_string(), serde_json::json!(1)),
            ]
            .into_iter()
            .collect::<BTreeMap<_, _>>(),
        ];
        let ignored: BTreeSet<String> = ["created_at".to_string(), "id".to_string()]
            .into_iter()
            .collect();
        let normalized = normalize_table(rows, &ignored, &BTreeMap::new());
        assert_eq!(normalized, vec![r#"{"sku":"a"}"#, r#"{"sku":"b"}"#]);
    }

    #[test]
    fn rejects_bad_paths() {
        for bad in [
            "",
            "$",
            "id",
            "$.",
            "$.9lives",
            "$.a[",
            "$.a[]",
            "$.a[x]",
            "$.a b",
            "$[99999999]",
        ] {
            assert!(JsonPath::parse(bad).is_err(), "{bad:?}");
        }
        assert!(JsonPath::parse("$.a.b[0].c").is_ok());
    }
}
