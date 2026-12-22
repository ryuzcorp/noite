# Runner (`apps/runner`)

Read before changing Rust code or the runner↔UI boundary.

## ryu dialect and the build

**Runner is the "ryu" dialect** — proc-macro Rust (`impl`, `let … else`, `anyhow::`, `tracing!`, `format!`, `pub async fn`). The lens ryu analyzer accepts a **superset** of what cargo compiles — several builds shipped broken despite "Rust clean". After any change under `apps/runner/src/` run: `cd apps/runner && ~/.cargo/bin/cargo fmt && ~/.cargo/bin/cargo build --release` (cargo lives there, **not** on PATH). The crate is rustfmt-clean and CI's `rust` job runs `cargo fmt --check`, so run `cargo fmt` on the whole crate. Zero errors/warnings = done.

## Style

- Positional `format!("...{}")`; prefer `let … else` over `?` in expressions; untyped closures in iterator chains (`.filter(|a| …)`; serde `rename_all = "camelCase"` for JSON.

## Runner REST responses (the `runnerFetch` contract)

The runner returns **raw JSON objects, never a `{ body }` envelope**. `GET /v1/apps/{id}` → `{"id":…,"slug":…}`; `git-remote`, `{tree,blob,diff}`, `metrics|spans` all follow the same direct shape. Do not unwrap `.body` — that yields `undefined`, and the calling action throws an unmapped error the client shows as the generic "Internal error" (a classic silent regression when refactoring for lint). `runnerFetch<T>` casts the parsed JSON straight to `T`.

## Non-serving build checks

`POST /api/v1/projects/{id}/builds` (`deploy::builds`, `api::v1::builds`) builds a named draft without deploying it. Two invariants: the accepted source is **pinned at admission** into `build-checks/<slug>/<build-id>.bundle` under the app's WAL lock (the worker never re-resolves the ref; a missing pin is a typed `stale`), and the worker runs only `deploy::run_build_stage` — never the release command, D1 migration, publish gate, `cello deploy` or activation — plus, when the admission asked for one, the named check script through the pinned source and the same guards as the build steps (tenant-read manifest, contained step cwd, per-app uid, build cgroup, step timeout, work quota). Every check holds a shared heavy-job permit (the same pool deploys/CI/Replay use) before it claims, so checks cannot exceed the real concurrency bound. Terminal receipts are bounded (64 KiB log, 24 h read horizon, `410 build_receipt_expired` on GETs and replays) and meter as `build_ms`; `GET /api/v1/usage` reports the persisted `build_stage_ms` as the optional `builderMs` on that record (feed v3), separate from the admission-to-terminal `value`. A missing/undownloadable pin is `stale`, never `failed`; rename marks queued checks stale and rewrites every remaining `input_key` to the moved prefix (running checks retry the committed key and finish). Keep normal deploys and previews identical: the shared stage is called from both paths, so a change to build semantics belongs in `run_build_stage`, never a fork in `builds`.

## Schema

Its SQLite shape lives in two idempotent files — `apps/runner/schema.sql` (main DB) and `apps/runner/schema.metrics.sql` (the `ATTACH`ed metrics DB). `schema_version.rs` refuses pre-Farol databases; Noite 0.3.0 requires a fresh install. Do not reintroduce `apps/runner/migrations/` or `sqlx::migrate!`.
