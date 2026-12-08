### Removed

- Legacy control UI: `apps/noite/` is deleted (Void worker, passkeys, JSON actions, `runner-types/`, `bun.lock`). The browser-direct dashboard (`apps/dashboard`) and the runner `/v2` API replace it; the bare base and extra hosts fall through to the fallback page. `make dev` runs the runner only, and the `ui` CI job, `check-worker-rules`, `check-client-node-imports` and the `no-mock-module` test rule are gone with it.
