### Operator action required

- New supervised child: the platform source node (one always-on Cello on loopback). New knobs `NOITE_SOURCE_LISTEN_PORT` (default `18901`), `NOITE_SOURCE_INTERNAL_PORT` (default `18902`) and `NOITE_SOURCE_MAX_PUSH_BYTES` (default 32 MiB, valid 1 MiB–1 GiB); no action needed unless the ports collide.
- `/ready` now fails while the platform node is unreachable, and the git smart-HTTP surface answers 502 until it is back.
- Legacy `git/` bucket data migrates automatically at boot (import → verify → cutover, per project; the importer is deleted in a later release). After upgrading, run `noite admin source status` and confirm every project reads `verified`, then delete the old prefixes with `noite admin source purge-legacy` (refuses unless every project verified). A project stuck in `failed` refuses its git routes with the recorded detail until it resolves.

### Changed

- Project source lives on the platform node (Cello Artifacts) instead of the runner's S3 tip-bundle prefix: pushes proxy through `git.<base>` with per-request push policy (plain pushes stay fast-forward-only, instance admins may force-push and delete), push notifications travel over the node's webhook, and deploys fetch the SHA by hash into the deploy mirror — rollbacks of any reachable SHA work.
- The reconcile fallback sweep reads the platform node's refs and heals a missing repo for live projects.
- Branch environments need no separate migration: they track refs in the same project repo, so migrating every ref of every project repo carries them along.
