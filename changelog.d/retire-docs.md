### Removed

- Legacy control UI installer flow: `install.sh` no longer asks for or stores `NOITE_ADMIN_EMAIL`, generates no `CONTROL_SUBDOMAIN`/`BETTER_AUTH_*` settings, and prints `noite-runner admin init` plus the `https://app.noite.now` pairing steps instead of a setup code. The `--admin-email` flag is gone (only `--yes` remains); `install-sh.test.ts` pins the new behavior.
- Dead `NOITE_EMAIL_WEBHOOK_URL`/`NOITE_SMTP_FROM` passthrough in `docker/compose.yaml` (nothing reads them) and the retired `noite-runner setup-code` / top-level `noite-runner recover` commands from installer text (recovery is `noite-runner admin recover`).
- `self-hosting/accounts.mdx` and its nav entry: passkeys, invitations, the waitlist and the admin home no longer exist.

### Changed

- Website docs rewritten for the headless runner: operator identity is a server-minted grant (`admin init`/`grant create`/`recover`), the browser pairs at `app.noite.now` (`POST /v2/pairing/token`), Git uses a grant bearer with `project:read`/`project:deploy` (no push-to-create), the Void CLI logs in via the runner-owned `/auth/login` approval page, and the MCP reference lists the live `/v2/mcp` tools.
