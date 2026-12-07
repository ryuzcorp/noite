### Operator action required

- Preview databases created before this build re-seed on their next deploy: the `seeded_at` stamp is backfilled as empty, so the first post-upgrade preview deploy applies `noite.seed.sql` once and stamps the row. Redeploys after that skip it.

### Fixed

- Flat preview hostnames (`<slug-prefix>-p-<hash8>.<base>`, SPEC-V2 §5.3) resolve through the edge: the TLS ask gate, the access gate, the hand-back, wake, and the fallback page accept the exact hostname (never split on hyphens); unknown flat hosts 404 without a bounce. Private previews work on flat hosts via the runner-owned `/v2/preview-auth` → `/__noite/auth` cookie chain.
- Non-admin `git push` updates no longer always 403: fast-forward is evaluated against the received objects (thin pack indexed into a throwaway quarantine dir used as an alternate object store), not the bare mirror alone. Genuine child commits land; diverged tips are still refused per ref, and an unevaluable pack refuses (fail closed). The outage-mode `local/*` path runs the same probe.
- Preview auto-seed runs once per fresh preview database: redeploys skip `noite.seed.sql` while the environment row's `seeded_at` stamp stands, so fixed-PK seeds no longer break the second deploy. Only a fresh environment row (new storage) seeds again.
