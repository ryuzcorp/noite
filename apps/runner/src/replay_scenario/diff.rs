//! Semantic comparison (stack spec §7.2).
//!
//! Compares normalized base/head outcomes and records an immutable,
//! redacted report:
//! - HTTP steps pair positionally (both sides run the same scenario, so a
//!   name mismatch is itself a diff, not a re-alignment).
//! - Tables compare as multisets of canonical rows ([`normalize_table`]
//!   output), with added/removed rows and changed columns.
//! - Every recorded detail is redacted and capped: synthetic seed data is
//!   still data, so raw values never leave storage unbounded. [`DiffReport`]
//!   verdicts come from the full normalized data; `truncated` only marks
//!   that recorded *detail* hit a cap.
//! - The comparator never reports `Errored`: operational failures (timeout,
//!   OOM, egress violation, fleet crash, missing side/stage) belong to the
//!   executor's `ReplayRun` state machine, which names the failing side and
//!   stage. [`DiffReport::matched`] is true only on zero semantic diffs.
//!
//! [`normalize_table`]: super::normalize::normalize_table

use std::collections::{BTreeMap, HashMap, HashSet};

/// Longest recorded cell / redacted string, in chars.
pub const MAX_CELL_CHARS: usize = 256;
/// Longest recorded canonical row, in chars.
pub const MAX_ROW_CHARS: usize = 2048;
/// Longest recorded step body, in chars.
pub const MAX_STEP_BODY_CHARS: usize = 4096;
/// Most added/removed rows recorded per table (counts are always exact).
pub const MAX_RECORDED_ROWS_PER_TABLE: usize = 50;

/// One executed step outcome, already normalized
/// ([`super::normalize`] applied to the body on both sides identically).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct StepResult {
    pub name: String,
    pub status: u16,
    pub body: serde_json::Value,
}

/// One step-level semantic difference.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct StepDiff {
    pub index: usize,
    pub name: String,
    pub kind: StepDiffKind,
}

/// The shape of one step-level difference.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub enum StepDiffKind {
    /// Same index, different step (scenario drift or executor bug).
    Name {
        base: String,
        head: String,
    },
    Status {
        base: u16,
        head: u16,
    },
    /// Redacted, capped canonical bodies.
    Body {
        base: String,
        head: String,
    },
    /// One side ran more steps than the other. `only_in` is `"base"` or
    /// `"head"`, naming the side that HAS the extra step.
    Missing {
        only_in: String,
    },
}

/// One table-level semantic difference. `added`/`removed` hold redacted,
/// capped canonical rows (at most [`MAX_RECORDED_ROWS_PER_TABLE`] each);
/// the counts are always exact.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct TableDiff {
    pub binding: String,
    pub name: String,
    pub base_rows: usize,
    pub head_rows: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Sorted columns whose value-multisets differ between sides.
    pub changed_columns: Vec<String>,
}

/// The immutable comparison outcome. `matched` is true only when both diff
/// lists are empty; `truncated` marks capped recorded detail (verdicts are
/// computed on full data, so truncation never flips a verdict).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct DiffReport {
    pub matched: bool,
    pub step_diffs: Vec<StepDiff>,
    pub table_diffs: Vec<TableDiff>,
    pub truncated: bool,
}

/// One assertion table's normalized rows (see
/// [`super::normalize::normalize_table`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TableInput<'a> {
    pub binding: &'a str,
    pub name: &'a str,
    pub base: Vec<String>,
    pub head: Vec<String>,
}

/// Compare full outcomes into a verdict report.
pub fn compare_report(
    base_steps: &[StepResult],
    head_steps: &[StepResult],
    tables: &[TableInput<'_>],
) -> DiffReport {
    let (step_diffs, steps_truncated) = compare_steps(base_steps, head_steps);
    let mut table_diffs = Vec::new();
    let mut truncated = steps_truncated;
    for table in tables {
        if let Some((diff, table_truncated)) =
            compare_table(table.binding, table.name, &table.base, &table.head)
        {
            truncated = truncated || table_truncated;
            table_diffs.push(diff);
        }
    }
    let matched = step_diffs.is_empty() && table_diffs.is_empty();
    DiffReport {
        matched,
        step_diffs,
        table_diffs,
        truncated,
    }
}

/// Compare step outcomes positionally. Bodies compare semantically
/// (`serde_json::Value` equality ignores object key order).
pub fn compare_steps(base: &[StepResult], head: &[StepResult]) -> (Vec<StepDiff>, bool) {
    let mut diffs = Vec::new();
    let mut truncated = false;
    for (index, pair) in base.iter().zip(head.iter()).enumerate() {
        let (b, h) = pair;
        if b.name != h.name {
            diffs.push(StepDiff {
                index,
                name: b.name.clone(),
                kind: StepDiffKind::Name {
                    base: b.name.clone(),
                    head: h.name.clone(),
                },
            });
            continue;
        }
        if b.status != h.status {
            diffs.push(StepDiff {
                index,
                name: b.name.clone(),
                kind: StepDiffKind::Status {
                    base: b.status,
                    head: h.status,
                },
            });
        }
        if b.body != h.body {
            let (base_body, base_cut) = redact_json(&b.body, MAX_STEP_BODY_CHARS);
            let (head_body, head_cut) = redact_json(&h.body, MAX_STEP_BODY_CHARS);
            truncated = truncated || base_cut || head_cut;
            diffs.push(StepDiff {
                index,
                name: b.name.clone(),
                kind: StepDiffKind::Body {
                    base: base_body,
                    head: head_body,
                },
            });
        }
    }
    for (offset, extra) in base.iter().skip(head.len()).enumerate() {
        diffs.push(StepDiff {
            index: head.len() + offset,
            name: extra.name.clone(),
            kind: StepDiffKind::Missing {
                only_in: "base".to_string(),
            },
        });
    }
    for (offset, extra) in head.iter().skip(base.len()).enumerate() {
        diffs.push(StepDiff {
            index: base.len() + offset,
            name: extra.name.clone(),
            kind: StepDiffKind::Missing {
                only_in: "head".to_string(),
            },
        });
    }
    (diffs, truncated)
}

/// Compare one table's sorted canonical rows as a multiset. Returns `None`
/// on exact multiset equality (a `Matched` table records nothing).
pub fn compare_table(
    binding: &str,
    name: &str,
    base: &[String],
    head: &[String],
) -> Option<(TableDiff, bool)> {
    if base == head {
        return None;
    }
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
    for row in base {
        counts.entry(row.as_str()).or_default().0 += 1;
    }
    for row in head {
        counts.entry(row.as_str()).or_default().1 += 1;
    }
    let mut added_all: Vec<&str> = Vec::new();
    let mut removed_all: Vec<&str> = Vec::new();
    for (row, pair) in &counts {
        let (base_n, head_n) = *pair;
        for _ in base_n..head_n {
            added_all.push(*row);
        }
        for _ in head_n..base_n {
            removed_all.push(*row);
        }
    }
    added_all.sort();
    removed_all.sort();
    let mut truncated = false;
    let added = added_all
        .iter()
        .take(MAX_RECORDED_ROWS_PER_TABLE)
        .map(|row| {
            let (text, cut) = redact_row(row);
            truncated = truncated || cut;
            text
        })
        .collect();
    let removed = removed_all
        .iter()
        .take(MAX_RECORDED_ROWS_PER_TABLE)
        .map(|row| {
            let (text, cut) = redact_row(row);
            truncated = truncated || cut;
            text
        })
        .collect();
    if added_all.len() > MAX_RECORDED_ROWS_PER_TABLE
        || removed_all.len() > MAX_RECORDED_ROWS_PER_TABLE
    {
        truncated = true;
    }
    let changed_columns = diff_columns(base, head);
    Some((
        TableDiff {
            binding: binding.to_string(),
            name: name.to_string(),
            base_rows: base.len(),
            head_rows: head.len(),
            added,
            removed,
            changed_columns,
        },
        truncated,
    ))
}

/// Sorted columns whose value-multisets differ. Best-effort detail for the
/// report: rows that fail to parse as objects are skipped (the added/removed
/// rows above still carry the verdict-relevant evidence).
fn diff_columns(base: &[String], head: &[String]) -> Vec<String> {
    let parse = |rows: &[String]| {
        rows.iter()
            .filter_map(|row| serde_json::from_str::<BTreeMap<String, serde_json::Value>>(row).ok())
            .collect::<Vec<_>>()
    };
    let base_rows = parse(base);
    let head_rows = parse(head);
    if base_rows.is_empty() && head_rows.is_empty() {
        return Vec::new();
    }
    let mut columns: HashSet<&str> = HashSet::new();
    for row in base_rows.iter().chain(&head_rows) {
        columns.extend(row.keys().map(String::as_str));
    }
    let mut changed = Vec::new();
    for column in columns {
        let mut base_values: Vec<String> = base_rows
            .iter()
            .filter_map(|row| row.get(column))
            .map(cell_key)
            .collect();
        let mut head_values: Vec<String> = head_rows
            .iter()
            .filter_map(|row| row.get(column))
            .map(cell_key)
            .collect();
        base_values.sort();
        head_values.sort();
        if base_values != head_values {
            changed.push(column.to_string());
        }
    }
    changed.sort();
    changed
}

fn cell_key(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[unrepresentable]".to_string())
}

/// Render one canonical row redacted and capped. Never emits raw unbounded
/// synthetic data: long strings truncate inside cells first, then the whole
/// row caps at [`MAX_ROW_CHARS`].
fn redact_row(canonical: &str) -> (String, bool) {
    match serde_json::from_str::<BTreeMap<String, serde_json::Value>>(canonical) {
        Ok(mut map) => {
            let mut cell_cut = false;
            for value in map.values_mut() {
                cell_cut |= redact_value(value, 0);
            }
            let text =
                serde_json::to_string(&map).unwrap_or_else(|_| "[unrepresentable]".to_string());
            let (capped, cut) = cap_chars(&text, MAX_ROW_CHARS);
            (capped, cell_cut || cut)
        }
        Err(_) => cap_chars(canonical, MAX_ROW_CHARS),
    }
}

fn redact_json(value: &serde_json::Value, max: usize) -> (String, bool) {
    let mut owned = value.clone();
    let cell_cut = redact_value(&mut owned, 0);
    let text = serde_json::to_string(&owned).unwrap_or_else(|_| "[unrepresentable]".to_string());
    let (capped, cut) = cap_chars(&text, max);
    (capped, cell_cut || cut)
}

fn redact_value(value: &mut serde_json::Value, depth: usize) -> bool {
    if depth > 8 {
        *value = serde_json::Value::String("…".to_string());
        return true;
    }
    match value {
        serde_json::Value::String(s) => {
            let (capped, cut) = cap_chars(s, MAX_CELL_CHARS);
            *s = capped;
            cut
        }
        serde_json::Value::Array(items) => {
            let mut cut = false;
            for item in items {
                cut |= redact_value(item, depth + 1);
            }
            cut
        }
        serde_json::Value::Object(map) => {
            let mut cut = false;
            for child in map.values_mut() {
                cut |= redact_value(child, depth + 1);
            }
            cut
        }
        _ => false,
    }
}

/// Cut `text` to `max` chars (char boundary, bounded walk). Returns the
/// possibly-marked text and whether it was cut.
fn cap_chars(text: &str, max: usize) -> (String, bool) {
    let Some((cut, _)) = text.char_indices().nth(max) else {
        return (text.to_string(), false);
    };
    (format!("{}…[truncated]", &text[..cut]), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, status: u16, body: serde_json::Value) -> StepResult {
        StepResult {
            name: name.to_string(),
            status,
            body,
        }
    }

    #[test]
    fn matched_on_key_reorder_and_ignores_nothing_else() {
        let base = vec![step(
            "create-order",
            201,
            serde_json::json!({"id": "a", "qty": 2}),
        )];
        let head = vec![step(
            "create-order",
            201,
            serde_json::json!({"qty": 2, "id": "a"}),
        )];
        let report = compare_report(&base, &head, &[]);
        assert!(report.matched);
        assert!(report.step_diffs.is_empty());
        assert!(!report.truncated);
    }

    #[test]
    fn records_status_and_body_diffs() {
        let base = vec![step("create-order", 201, serde_json::json!({"qty": 2}))];
        let head = vec![step("create-order", 500, serde_json::json!({"qty": 3}))];
        let report = compare_report(&base, &head, &[]);
        assert!(!report.matched);
        assert_eq!(report.step_diffs.len(), 2);
        assert!(matches!(
            report.step_diffs[0].kind,
            StepDiffKind::Status {
                base: 201,
                head: 500
            }
        ));
        assert!(matches!(
            report.step_diffs[1].kind,
            StepDiffKind::Body { .. }
        ));
    }

    #[test]
    fn records_name_and_missing_steps() {
        let base = vec![step("a", 200, serde_json::json!(null))];
        let head = vec![
            step("b", 200, serde_json::json!(null)),
            step("c", 200, serde_json::json!(null)),
        ];
        let (diffs, _) = compare_steps(&base, &head);
        assert_eq!(diffs.len(), 2);
        assert!(matches!(diffs[0].kind, StepDiffKind::Name { .. }));
        assert_eq!(
            diffs[1].kind,
            StepDiffKind::Missing {
                only_in: "head".to_string()
            }
        );
    }

    #[test]
    fn redacts_long_bodies_and_flags_truncation() {
        let big = "x".repeat(MAX_STEP_BODY_CHARS * 2);
        let base = vec![step("a", 200, serde_json::json!({ "blob": big }))];
        let head = vec![step("a", 200, serde_json::json!({ "blob": "short" }))];
        let report = compare_report(&base, &head, &[]);
        assert!(!report.matched);
        assert!(report.truncated);
        let StepDiffKind::Body { base: redacted, .. } = &report.step_diffs[0].kind else {
            panic!("expected a body diff");
        };
        assert!(redacted.contains("…[truncated]"));
        assert!(redacted.len() < big.len());
    }

    #[test]
    fn table_multiset_compare_reports_added_removed_and_columns() {
        let base = vec![r#"{"sku":"a"}"#.to_string(), r#"{"sku":"b"}"#.to_string()];
        let head = vec![r#"{"sku":"a"}"#.to_string(), r#"{"sku":"c"}"#.to_string()];
        let table = TableInput {
            binding: "DB",
            name: "orders-state",
            base,
            head,
        };
        let report = compare_report(&[], &[], &[table]);
        assert!(!report.matched);
        assert_eq!(report.table_diffs.len(), 1);
        let diff = &report.table_diffs[0];
        assert_eq!(diff.base_rows, 2);
        assert_eq!(diff.head_rows, 2);
        assert_eq!(diff.added, vec![r#"{"sku":"c"}"#.to_string()]);
        assert_eq!(diff.removed, vec![r#"{"sku":"b"}"#.to_string()]);
        assert_eq!(diff.changed_columns, vec!["sku".to_string()]);
        assert!(!report.truncated);
    }

    #[test]
    fn identical_tables_record_nothing() {
        let rows = vec![r#"{"sku":"a"}"#.to_string()];
        let table = TableInput {
            binding: "DB",
            name: "orders-state",
            base: rows.clone(),
            head: rows,
        };
        let report = compare_report(&[], &[], &[table]);
        assert!(report.matched);
        assert!(report.table_diffs.is_empty());
    }

    #[test]
    fn table_detail_caps_at_recorded_limit_with_exact_counts() {
        let base: Vec<String> = (0..(MAX_RECORDED_ROWS_PER_TABLE + 5))
            .map(|i| format!(r#"{{"sku":"b{i}"}}"#))
            .collect();
        let report = compare_report(
            &[],
            &[],
            &[TableInput {
                binding: "DB",
                name: "orders-state",
                base: base.clone(),
                head: Vec::new(),
            }],
        );
        assert!(!report.matched);
        assert!(report.truncated);
        let diff = &report.table_diffs[0];
        assert_eq!(diff.base_rows, MAX_RECORDED_ROWS_PER_TABLE + 5);
        assert_eq!(diff.removed.len(), MAX_RECORDED_ROWS_PER_TABLE);
        assert!(diff.added.is_empty());
    }
}
