### Added

- Preview lifecycle for non-GitHub (`native` git) projects, reusing the unified target path GitHub previews reconcile through:
  - `POST /v2/projects/{id}/previews` (`sourceRef`: `refs/heads/<branch>` or a bare branch name) get-or-creates the unified preview target for `(project_id, source_ref)` and queues a deploy of the ref's current tip from the local push mirror. Unknown/unpushed refs are 404; `production` is refused. Scope: `project:preview`.
  - `GET /v2/projects/{id}/previews/{targetId}` reads one preview target with its flat single-label hostnames (SPEC-V2 §5.3). Admits `project:read`, `project:preview`, or a target-scoped preview grant naming the target.
  - `DELETE /v2/projects/{id}/previews/{targetId}` tears the preview down (environment fleet and `envs/` storage first, then the target row and its attempts). Production targets are refused. Scope: `project:preview` on the project or the target.
  - MCP tools `list_previews` (previews only; needs `project:read`), `create_preview`, `delete_preview`, and `get_preview_url` (the detail read); `openapi/v2.json` regen.
- Guarded `delete_target` writer (attempts, then the target row) with scope-denial, idempotent-create, teardown, and cross-project table tests.
