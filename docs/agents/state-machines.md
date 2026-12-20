# State machines

Every lifecycle in the product is one closed type with one transition point (decision 2026-11-10, "One explicit state-machine pattern per layer"). Read before adding or changing one.

## Rules

- Never compare status strings or combine flags to infer a state. Read the type, branch with an exhaustive `match`/`switch` (`satisfies Record<Tag, …>` tables in TS), and add new states as variants.
- Adding a variant means updating its transition table/diagram in the module doc and its table test in the same change. Every machine module documents its states (mermaid `stateDiagram-v2` or a table) and has a `*.test.ts`/`#[test]` transition table.
- Persisted state keeps its wire/DB strings. Runner statuses are Rust enums (sqlx TEXT, surfaced over the API as documented in `apps/runner/openapi/v1.json`) written only by guarded `UPDATE … WHERE status IN (predecessors)` writers that report `Applied`/`Refused`, never by an unconditional `SET status`.
- A stale async answer is refused by a token, epoch or generation carried in the state (`pane-view.ts` token, `FleetEntry` epoch, sandbox lease generation, `swrEpoch`), never by a "still mounted" flag.

Runner paths are under `apps/runner/src/`; dashboard paths under `apps/dashboard/`.

## Where each pattern lives

| Layer | Pattern | Where |
| --- | --- | --- |
| Runner, persisted | enum + `predecessors()` + guarded writer | `models.rs` (`AppStatus`, `DeployStatus`, `DesiredState`, `EnvironmentKind`, `EnvSource`, `PrState`, `ReviewState`, `DomainStatus`, `IssueStatus`), `db/{apps,deploys,environments,prs,credentials}.rs` (domain verify outcome `VerifyOutcome` in `db/apps.rs`), `service/prs.rs` (`MergeState`) |
| Runner, folded from rows | enum + pure `step` folded over persisted rows; no column of its own | automatic-deploy budget `deploy/auto_deploy.rs` (`models.rs` `AutoDeploy`, per target, over its deploy rows) |
| Runner, in memory | `enum State` + one transition fn | deploy cancel `deploy/cancel.rs` (`RunState`); import/delete `transfer/import.rs`, `service/projects.rs` (`Deletion`); fleets `fleet/supervisor.rs` (`FleetState`, spawn epoch; crash/OOM hold `models.rs` `FleetHold`, served as `fleetHold`, never a column), `fleet/children.rs` (`ChildState`), `fleet/cgroups.rs` (`OomState`), `host/state.rs` (`SnapshotPhase`), `transfer/rehydrate.rs` (`MirrorState`), `host/isolation.rs` (`Capability`); edge route table pushes `edge/edge_table.rs` (`Pushed`); readiness `main.rs` (`Readiness`, `ReadyFailure`); telemetry/update/compaction/access log `telemetry/{telemetry_report,update_check,metrics/compact,accesslog}.rs`; SSE `api/sse.rs` (`StreamPhase`); git mirror `git/forge.rs` (`MirrorPhase`) |
| Edge (Go) | `Phase` constants under the mutex, lock-free published snapshot | `apps/edge/{edge,table,ready}.go` |
| CLI | Rust command modules (host lifecycle via Compose; runner `/api/v1` clients) | `apps/cli/src/{commands,deploy,project,sandbox,replay,ci}.rs` |
| Void proxy / sandbox | TaggedEnum (or `_tag`) + pure `step`; DO storage shapes unchanged | `apps/void-proxy/src/{ai,config,routes,revalidate,email/send,email/smtp}.ts`; `apps/void-sandbox/src/{lease,admission-entry,activity,bridge}.ts` |
