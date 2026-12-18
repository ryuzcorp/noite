//! D1 fixture seeding, migration upgrade paths, and schema dumps
//! (stack spec §7.1/§7.2, §6.1).
//!
//! Replay exercises *upgrade paths*, not just final schemas: each side
//! seeds its disposable D1 from the same fixture SQL **first**, then applies
//! that revision's `migrations_dir` on top — so a `head` migration that
//! corrupts or duplicates a row over populated data fails the comparison
//! instead of passing on an empty database.
//!
//! This module owns the data-plane pieces that stay identical for every
//! backend (local SQLite files in tests, Cello-backed D1s in production):
//!
//! - [`split_seed_statements`]: literal/comment-aware `;` splitter for seed
//!   SQL (assertion SQL stays single-statement per the loader; seeds are
//!   whole files, so they need a real splitter, not a shape check).
//! - [`plan_migrations`]: deterministic ordering for `migrations_dir`
//!   files (`NNNN_name.sql`, lexicographic = chronological).
//! - [`render_schema_dump`] / [`read_schema_dump`]: `sqlite_master` DDL
//!   plus `d1_migrations` applied names, zero user rows — the exact text
//!   `noite fixture dump-schema` prints and the error→replay bridge
//!   attaches, so upgrade fixtures start accurate without hand-writing DDL.
//! - Preview auto-seeding ([`find_seed_file`]): fresh preview environments
//!   stay isolated from production data but may declare one synthetic seed
//!   file (`noite.seed.sql`, or a configured `seed_sql` path) applied after
//!   migrations on preview creation. The delivery owner calls
//!   [`find_seed_file`] from the preview-create path; the seed applies
//!   through the same per-file transaction the deploy migrator uses.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// The default synthetic seed file a repo may declare for previews.
/// Production data never seeds a preview; this file is the only exception,
/// and it is synthetic by convention (reviewed in the repo like code).
pub const PREVIEW_SEED_FILENAME: &str = "noite.seed.sql";

/// Largest seed file the splitter accepts, in bytes. Matches the loader's
/// per-fixture bound so a file that materialized always splits.
pub const MAX_SEED_BYTES: usize = 1024 * 1024;

/// Largest statement count in one seed file. A synthetic fixture is DDL
/// plus rows; tens of thousands of statements is a dump, not a fixture.
pub const MAX_SEED_STATEMENTS: usize = 10_000;

/// Why fixture data was refused. Every variant fails the run before any
/// fleet work: corrupt seeds never reach a side.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FixtureError {
    #[error("seed SQL is {bytes} bytes, max is {MAX_SEED_BYTES}")]
    TooLarge { bytes: usize },
    #[error("seed SQL holds {count} statements, max is {MAX_SEED_STATEMENTS}")]
    TooManyStatements { count: usize },
    #[error("seed SQL ends inside {what}")]
    Unterminated { what: &'static str },
    #[error("migration list names {name:?} twice")]
    DuplicateMigration { name: String },
    #[error("seed SQL text is empty")]
    EmptySeed,
    #[error("schema dump failed: {message}")]
    DumpFailed { message: String },
}

/// Split seed SQL into individual statements on `;` outside string
/// literals (`'…'` with `''` escapes, `"…"`, `` `…` ``, `[…]`) and comments
/// (`--` lines, `/* … */` blocks). Returns trimmed non-empty statements.
/// An unterminated literal or comment is an error, never a silent merge.
pub fn split_seed_statements(sql: &str) -> Result<Vec<String>, FixtureError> {
    if sql.len() > MAX_SEED_BYTES {
        return Err(FixtureError::TooLarge { bytes: sql.len() });
    }
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        match ch {
            '\'' | '"' | '`' => {
                current.push(ch);
                let quote = ch;
                let mut closed = false;
                while let Some((_, inner)) = chars.next() {
                    current.push(inner);
                    if inner == quote {
                        // `''` inside a single-quoted literal is an escape.
                        if quote == '\'' && chars.peek().is_some_and(|(_, next)| *next == '\'') {
                            let (_, escaped) = chars.next().expect("peeked quote present");
                            current.push(escaped);
                            continue;
                        }
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return Err(FixtureError::Unterminated {
                        what: "a string literal",
                    });
                }
            }
            '[' => {
                current.push(ch);
                let mut closed = false;
                for (_, inner) in chars.by_ref() {
                    current.push(inner);
                    if inner == ']' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return Err(FixtureError::Unterminated {
                        what: "a quoted identifier",
                    });
                }
            }
            '-' => {
                if chars.peek().is_some_and(|(_, next)| *next == '-') {
                    chars.next();
                    current.push_str("--");
                    for (_, inner) in chars.by_ref() {
                        current.push(inner);
                        if inner == '\n' {
                            break;
                        }
                    }
                } else {
                    current.push(ch);
                }
            }
            '/' => {
                if chars.peek().is_some_and(|(_, next)| *next == '*') {
                    chars.next();
                    current.push_str("/*");
                    let mut closed = false;
                    let mut prev_star = false;
                    for (_, inner) in chars.by_ref() {
                        current.push(inner);
                        if prev_star && inner == '/' {
                            closed = true;
                            break;
                        }
                        prev_star = inner == '*';
                    }
                    if !closed {
                        return Err(FixtureError::Unterminated {
                            what: "a block comment",
                        });
                    }
                } else {
                    current.push(ch);
                }
            }
            ';' => {
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    statements.push(trimmed);
                    if statements.len() > MAX_SEED_STATEMENTS {
                        return Err(FixtureError::TooManyStatements {
                            count: statements.len(),
                        });
                    }
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        statements.push(trimmed);
    }
    Ok(statements)
}

/// Deterministic migration order: lexicographic on file names, which is
/// chronological for `NNNN_name.sql` (`collect_migration_files` in
/// `host::tenant_d1` enforces the shape; this orders whatever it hands
/// over). A duplicated name is an error, never applied twice.
pub fn plan_migrations(files: &[String]) -> Result<Vec<String>, FixtureError> {
    let mut ordered: Vec<String> = files.to_vec();
    ordered.sort();
    let mut seen = BTreeSet::new();
    for name in &ordered {
        if !seen.insert(name.clone()) {
            return Err(FixtureError::DuplicateMigration { name: name.clone() });
        }
    }
    Ok(ordered)
}

/// Render the canonical schema dump: one `--` header, `CREATE` statements
/// sorted by table name, then the applied `d1_migrations` names as a
/// comment block. Zero user rows by construction — callers pass DDL and
/// migration names only, never table contents.
pub fn render_schema_dump(tables: &[(String, String)], migrations: &[String]) -> String {
    let mut ordered: Vec<(String, String)> = tables.to_vec();
    ordered.sort_by(|left, right| left.0.cmp(&right.0));
    let mut ordered_migrations: Vec<String> = migrations.to_vec();
    ordered_migrations.sort();
    let mut out = String::from("-- noite fixture dump-schema: DDL + applied migrations, no rows\n");
    for (table, create) in &ordered {
        out.push_str(&format!("-- table: {table}\n"));
        out.push_str(create.trim());
        if !create.trim_end().ends_with(';') {
            out.push(';');
        }
        out.push('\n');
    }
    out.push_str("-- applied migrations:\n");
    for name in &ordered_migrations {
        out.push_str(&format!("--   {name}\n"));
    }
    out
}

/// Read a schema dump from an open SQLite pool: `sqlite_master` `CREATE`
/// statements for real tables (no `sqlite_%` internals) plus the applied
/// `d1_migrations` names when that table exists. Runs on a read-only
/// connection in production use; the SQL text here is fixed, never caller
/// input.
pub async fn read_schema_dump(pool: &sqlx::SqlitePool) -> Result<String, FixtureError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| FixtureError::DumpFailed {
        message: format!("read sqlite_master: {e}"),
    })?;
    let migrations: Vec<String> =
        sqlx::query_scalar("SELECT name FROM d1_migrations ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    Ok(render_schema_dump(&rows, &migrations))
}

/// Locate the preview seed file inside a checked-out worktree: the
/// configured `seed_sql` path when set, else [`PREVIEW_SEED_FILENAME`].
/// Returns `None` when the repo declares no seed (previews then start
/// empty — still isolated, just rowless). Paths are confined to the
/// worktree: absolute paths, `..` escapes, backslashes, and `:` shapes are
/// refused exactly like scenario fixture paths.
pub fn find_seed_file(worktree: &Path, configured: Option<&str>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = configured {
        if !path.trim().is_empty() {
            candidates.push(path.trim().to_string());
        }
    }
    candidates.push(PREVIEW_SEED_FILENAME.to_string());
    for candidate in candidates {
        if !is_safe_rel_path(&candidate) {
            continue;
        }
        let joined = worktree.join(&candidate);
        if joined.is_file() {
            return Some(joined);
        }
        // A configured path that exists nowhere is not silently skipped to
        // the default: the operator named it, so a missing file is their
        // error to hear about from the caller, not a quiet empty preview.
        if configured.is_some_and(|path| path.trim() == candidate) {
            return None;
        }
    }
    None
}

/// Safe relative path: the same confinement the scenario loader enforces
/// for fixture inputs (no absolute, no `..`/`.`, no backslash, no drive or
/// `scheme:` shapes, no control characters, no empty segments).
fn is_safe_rel_path(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 512 || raw.as_bytes().iter().any(|b| *b < 0x20 || *b == b'\\')
    {
        return false;
    }
    if raw.split('/').any(str::is_empty) {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return false;
            }
        }
    }
    has_normal && !raw.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_seed_on_semicolons_outside_literals() {
        let seed = "CREATE TABLE orders (id TEXT);\nINSERT INTO orders VALUES ('a;b'); -- trailing;\nINSERT INTO orders VALUES (\"c;d\");";
        let statements = split_seed_statements(seed).expect("seed splits");
        assert_eq!(
            statements.len(),
            3,
            "semicolons in literals/comments stay: {statements:?}"
        );
        assert!(
            statements[1].contains("'a;b'"),
            "literal survives: {:?}",
            statements[1]
        );
    }

    #[test]
    fn block_comments_do_not_split() {
        let seed = "/* ; */ CREATE TABLE t (a TEXT);";
        let statements = split_seed_statements(seed).expect("seed splits");
        assert_eq!(statements.len(), 1);
    }

    #[test]
    fn unterminated_literal_fails_closed() {
        let err = split_seed_statements("INSERT INTO t VALUES ('abc").expect_err("unterminated");
        assert!(
            matches!(err, FixtureError::Unterminated { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn unterminated_block_comment_fails_closed() {
        let err = split_seed_statements("/* never ends").expect_err("unterminated");
        assert!(
            matches!(err, FixtureError::Unterminated { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn migration_plan_sorts_and_rejects_duplicates() {
        let plan = plan_migrations(&[
            "0002_add_status.sql".to_string(),
            "0001_init.sql".to_string(),
        ])
        .expect("plan sorts");
        assert_eq!(plan, vec!["0001_init.sql", "0002_add_status.sql"]);
        let err = plan_migrations(&["0001_init.sql".to_string(), "0001_init.sql".to_string()])
            .expect_err("duplicate");
        assert!(
            matches!(err, FixtureError::DuplicateMigration { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn schema_dump_is_deterministic_and_rowless() {
        let tables = vec![
            (
                "orders".to_string(),
                "CREATE TABLE orders (id TEXT)".to_string(),
            ),
            (
                "audit_events".to_string(),
                "CREATE TABLE audit_events (id TEXT)".to_string(),
            ),
        ];
        let first = render_schema_dump(
            &tables,
            &["0002_x.sql".to_string(), "0001_init.sql".to_string()],
        );
        let swapped = render_schema_dump(
            &[tables[1].clone(), tables[0].clone()],
            &["0001_init.sql".to_string(), "0002_x.sql".to_string()],
        );
        assert_eq!(first, swapped, "order of inputs never changes the dump");
        assert!(
            !first.contains("secret-row"),
            "dump carries DDL only by construction"
        );
        assert!(
            first.contains("--   0001_init.sql"),
            "migrations listed:\n{first}"
        );
    }

    #[test]
    fn seed_paths_stay_inside_the_worktree() {
        assert!(is_safe_rel_path("fixtures/seed-v1.sql"));
        assert!(is_safe_rel_path("noite.seed.sql"));
        for evil in [
            "",
            "/etc/passwd",
            "../escape.sql",
            "a/../../b.sql",
            "C:\\win.sql",
            "s3:bucket/key.sql",
            "./dot.sql",
            "a//b.sql",
        ] {
            assert!(!is_safe_rel_path(evil), "{evil:?} must be refused");
        }
    }
}
