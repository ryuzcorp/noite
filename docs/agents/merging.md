# Merging and review flow

Mechanics behind the merging rules in `AGENTS.md`. Read before pushing to `main` or opening a PR.

## Direct commits to `main`

- Maintainers push small, dependency-ordered commits directly to `main`; no PR or merge queue is required. Keep `.husky/pre-commit` enabled: it runs the read-only staged-candidate gates (lint/format, changelog, test hygiene, Rust fmt/tests) without rewriting the worktree, and `ci.yml` runs the full GitHub-hosted gate on every push to `main`.
- Review changes to credentials, network fencing, isolation and state transitions independently before pushing. `.github/security-paths.yml` lists change-sensitive paths (auth, isolation, secrets, the image, the gates): on a PR, `security-gate` fails until a reviewer — never the author — adds `security-reviewed` (each push strips it; labelling re-runs only `security-gate`). On a direct push, the same independent review is still required.
- Never force-push shared `main`; fix forward with a new commit. A red `main` run is stop-the-line: fix it before landing anything else.

## Pull requests

Use a PR for outside contributions and larger or riskier changes where independent review is useful.

- **One push per review round.** Each push restarts CI (~5 min) and strips `security-reviewed`; collect every finding first (CI, CodeRabbit threads, security review), fix them all, then push once. CodeRabbit reviews once when the PR is ready and does not re-review later pushes; ask for another pass with `@coderabbitai review` only after a substantial change. It is advisory — the free tier regularly hits "Review limit reached", so do not wait for it.
- Open PRs as drafts; mark ready only when the report is written. Merge only on green: `main` requires `ci-ok` and `security-gate` on PRs and merges through a squash merge queue. Never start the security review against a red or still-moving PR.
- **~800 changed lines per PR**, excluding lockfiles and `changelog.d/` fragments. Split a bigger item: dependent layers as a GitHub stack (`gh stack init|add|submit|sync|rebase|merge`; every PR in a stack is still evaluated against `main`), independent items as parallel PRs.
- Local e2e is for reproducing a failure, not for pre-flighting a PR: runtime-code PRs run the fast suite on both lanes (`@fast` on single, `@isolation` on multi, plus the PR's rewritten specs in full) in ~5 min, and the merge queue follows with the full `release` suite on both lanes before landing. The `e2e` label upgrades the next PR run to that `release` suite — labels never start CI by themselves, so push (an empty commit if the branch is otherwise done), close/reopen, or dispatch after labeling. Bring the stack up only to reproduce a failure, narrowed (`E2E_SPECS="e2e/prs.spec.ts" make e2e`). The one local run CI cannot replace is a release-image smoke test (`TAG=<short-sha> make e2e`), which belongs to cutting a release.
- If a push starts no `pull_request` run at all within two minutes, that is GitHub's (see the note in `ci.yml`; nothing in this repo filters or skips it): close/reopen the PR, or `gh workflow run ci.yml --ref <branch> -f suite=release`.
- In the queue, `merge_group` runs never skip by paths and never cancel each other or a PR's run.
- `.github/security-paths.yml` on PRs: touching a sensitive path fails `security-gate` until a reviewer other than the author reads the diff and adds `security-reviewed`. Every push strips it again, a rebase included; after a pure rebase or stack retarget, the reviewer relabels once `git range-diff <old-base>..<old-head> <new-base>..<new-head>` shows no change in the PR's own commits. A retarget onto a different base also needs that base's new content reviewed.

## Stacks

A dependent item over the size cap goes up as a GitHub stack (`gh stack init|add|submit|sync|rebase|merge`; one layer per concern, each green and reviewed on its own), then merges atomically with `gh stack merge <stack> --yes`: it queues all layers together, so no retarget re-strips labels. Never stack unrelated items: one failing layer blocks everything above it.
