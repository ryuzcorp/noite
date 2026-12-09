### Added

- Project edge state (`PUT /v2/projects/{project_id}/state`, stack spec §4.5):
  `active | sleeping | held | suspended | expired` per project (new
  `project_state` table, absent = `active`). Non-active states are served
  as instance-branded pages by the edge under the reserved prefix
  (`NOITE_STATE_PATH_PREFIX`, default `/.noite`); an app can never serve
  that prefix. `sleeping` parks through the wake-on-request hop.
  Interim gate: `instance:admin` until the `instance:state` scope lands.
- Edge indexing and caps through the limits API (`PUT .../limits`,
  `PATCH .../settings`): per-project `indexPolicy` (`index | noindex`,
  `X-Robots-Tag` plus a denying `/robots.txt` that overrides the app) and
  `monthlyCap` (exact per-minute counts, enforcement lag ≤ one table push;
  counts persisted to the new `edge_minute` table for the usage feed).
- Cookie isolation on shared base domains (`NOITE_COOKIE_ISOLATION=1`,
  prefix `NOITE_COOKIE_PREFIX`, default `__Host-n.`): the edge host-locks
  app cookies on the way out, admits only the app's own prefixed cookies
  on the way in (platform `__Host-noite_session` stays reserved), and
  injects the `document.cookie`/`cookieStore` shim. Never applies to
  custom domains.
- External ingress (`NOITE_INGRESS=external`, stack spec §4.1): the edge
  serves the loopback bind only, no `cloudflared` is supervised, and no
  public site is rendered — platform API hosts stay off the public
  internet while the co-located product reaches the edge on loopback.
