# Ubiquitous language

One term per concept. Use these words in code you touch, docs, and UI text. Parenthesized names survive on the wire or in storage and must NOT be renamed for aesthetics (routes, columns, env vars, bucket prefixes, scopes, cookie names, D1 columns, CLI flags — see SPEC.md locked decisions).

- **instance** — one Noite install (runner + its bucket). Never "server" or "host" for this.
- **project** — a tenant deployable keyed by `slug`. The user-visible term in CLI/docs/UI. (`app` survives only where persisted or on the wire: DB `apps` tables/columns, REST paths like `/v1/apps`, the `APP_UID` env family — converge wording first, code incrementally, never rename a route or column.)
- **fleet** — the Cello process(es) running one project (never "tenant runtime" or bare "Cello" for this).
- **deployment** — one deploy of a commit. `deploy` is the verb. (`deploys` table/columns stay.)
- **environment** — where a deployment runs; `production` is the default environment. **preview** is an environment _kind_, never a standalone noun. (`envs/` bucket prefix stays.)
- **grant** — a stored scoped capability. **token** — its serialized bearer string. **API key** — the user-facing name of a profile token. (`RUNNER_TOKEN`, scope strings, cookie names stay.)
- **operator** — the instance admin principal. **user** — a Noite ID end user.
- **tenancy** — one of `single`, `multi`, `cloud`. Never `hosted`: the retired `hosted` profile name is rejected, not aliased (`NOITE_TENANCY=hosted` fails). The English verb ("hosted at …", "self-hosted", "GitHub-hosted CI") is fine and unrelated.
- **workload identity** — a Cello worker's OIDC identity: the fleet's account issuer, the federated issuer, and the `worker:<id>` subject the fleet mints tokens for. Recorded on the successful deploy row (`workload_issuer`, `workload_federated_issuer`, `workload_subject`); a **workload policy** (`workload-trust`, one per project, default absent) lets those tokens exchange for project-scoped grants. Never "service identity" or "worker credentials" for this.
