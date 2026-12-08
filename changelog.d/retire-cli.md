### Removed

- Legacy `@noitenow/cli` commands backed by the deleted control UI's `/mcp` endpoint: `environments` (list/create/delete/deploy/public/vars), `pr` (list/view/create/merge), `logs`, `rollback`, and `deploy status` / `deploy wait`. Their Farol-native replacements are `project deploy-status` / `deploy-log` / `rollback` on the runner's `/v2` API, the Deployments tab for preview environments, and the `/v2/mcp` preview tools for agents.
- The CLI's `mcp.ts` transport (`callTool`, `PROTOCOL_VERSION`), the `runTool` helper and `--app-url`/`NOITE_APP_URL` flags, and `controlBase` from `config.ts`: connection resolution is now slug + grant bearer + git base only, and the missing-key refusal names the grant (`project:deploy`) instead of Account → API keys.
- `apps/website/docs/reference/api-keys.mdx` and its nav entry: account API keys died with the control UI; machine identity is a server-minted grant (`admin init` / `grant create`, `NOITE_GRANT` bearer).

### Changed

- `noite deploy` keeps its Git smart-HTTP push behaviour (plus `$GITHUB_OUTPUT` and the `gh` PR comment); its `--token` flag now reads as the grant bearer with `project:deploy`.
- Website `reference/cli.mdx` documents only the remaining commands (`deploy`, `project`, `sandbox`, `replay`/`fixture`, `ci`, `doctor`, `init`/`admin`/`grant`) with positional `<sha> <project>` usage, and `apps/environments.mdx` points at the dashboard and the `/v2/mcp` preview tools instead of the removed `noite environments` commands.
