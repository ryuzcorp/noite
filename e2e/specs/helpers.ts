import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import nodePath from "node:path";

import { expect } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

// Headless suite (Farol, 0.3.0): there is no control UI, no passkey account
// and no API keys. Specs authenticate two ways — the lane's operator runner
// token (`E2E_RUNNER_TOKEN`, raw-port `/v1/*` on `:8080`) and the lane's
// scoped grant (`E2E_GRANT_TOKEN`, minted after boot by `docker/e2e-local.sh`
// through the runner's local admin socket: git smart-HTTP and `/api/v1/*`).

export const E2E_EMAIL = "e2e@noite.local";
export const E2E_NAME = "E2E";
export const E2E_SLUG = "e2e";

/** Bound for every synchronous child process in the suite (git CLI, the
 * packaged CLI under test, its build). A hung remote blocks the worker's
 * event loop, so no Playwright timeout can fire: merge-queue run 39785255412
 * held a `git clone` open for 35 silent minutes until the job cancelled
 * (job 119849702825 orphaned `git` + `git-remote-http`). The bound turns
 * that into a loud `ETIMEDOUT` naming the command. Localhost git ops finish
 * in ~1 s; only a wedge ever reaches this.
 */
export const CHILD_PROC_TIMEOUT_MS = 120_000;

/** Synchronous git with the suite's bound and no credential prompts (a
 * prompt on a headless worker would hang the same silent way). Throws the
 * command's stderr on a non-zero exit, `ETIMEDOUT` on a wedge.
 */
export const execGit = (
  args: string[],
  options: { cwd?: string; env?: Record<string, string> } = {}
): string =>
  execFileSync("git", args, {
    cwd: options.cwd,
    encoding: "utf-8",
    env: { ...process.env, GIT_TERMINAL_PROMPT: "0", ...options.env },
    killSignal: "SIGKILL",
    timeout: CHILD_PROC_TIMEOUT_MS,
  });

/** Redact embedded git credentials from text before it reaches logs or
 * errors: lane remotes carry the grant as userinfo
 * (`http://git:GRANT@host/slug`), and a failing command quotes the full argv.
 * Redacts every `scheme://userinfo@` occurrence; clean URLs pass through.
 */
export const redactGitSecrets = (text: string): string =>
  text.replaceAll(/:\/\/[^/\s@]+@/gu, "://***@");

/** `execGit` with embedded credentials redacted from failures: the remote
 * URL carries the grant, and the thrown error quotes the full argv, which
 * the lane prints and uploads. The redacted error keeps the command and
 * stderr, only the userinfo is masked.
 */
export const execGitRedacted = (
  args: string[],
  options: { cwd?: string; env?: Record<string, string> } = {}
): string => {
  try {
    return execGit(args, options);
  } catch (error) {
    // SAFETY: execFileSync only ever throws Error (message, status, output).
    const original = error as Error;

    // The remote URL carries the grant and the message quotes the full
    // argv: mask it in place and rethrow, keeping the type and stack.
    original.message = redactGitSecrets(original.message);
    throw original;
  }
};

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";
const gitBase = process.env.E2E_GIT_BASE ?? "http://localhost:8080/v1/git";

// Fleet listeners bind loopback inside the runner's netns, so no published
// fleet port reaches one. App traffic goes through the co-located edge,
// exactly like a visitor: the API request carries the tenant Host header to
// the lane's edge origin, and browser navigation uses the tenant hostname
// (`*.localhost` resolves to loopback in Chromium).
const edgeBaseUrl = new URL(
  process.env.E2E_BASE_URL ?? "http://noite.localhost:8090"
);

/** The tenant's DNS name under the lane's base domain. */
export const tenantHost = (slug: string): string =>
  `${slug}.${edgeBaseUrl.hostname}`;

/** `host:port` for `slug.<base>`, for URLs a browser or SDK builds. */
export const tenantAuthority = (slug: string): string =>
  `${tenantHost(slug)}${edgeBaseUrl.port === "" ? "" : `:${edgeBaseUrl.port}`}`;

/** Origin a browser navigates to for the app (`http://<slug>.<base>:<port>`). */
export const appOrigin = (slug: string): string =>
  `${edgeBaseUrl.protocol}//${tenantAuthority(slug)}`;

/** Edge URL for the app's route path (Host routing selects the tenant). */
export const appUrl = (slug: string, path: string): string =>
  `${edgeBaseUrl.origin}${path}`;

/** The Host header that routes an edge request to `slug`'s app. */
export const appHeaders = (slug: string) => ({
  host: tenantHost(slug),
});

/** A normal proxied request to the app's edge route (Host-routed), the way a
 * visitor reaches a fleet; the fleet's own port is loopback-only. */
export const appGet = (
  request: APIRequestContext,
  slug: string,
  path: string,
  options?: Parameters<APIRequestContext["get"]>[1]
) =>
  request.get(appUrl(slug, path), {
    ...options,
    headers: { ...appHeaders(slug), ...options?.headers },
  });

const runnerToken = (): string => {
  const token = process.env.E2E_RUNNER_TOKEN ?? "";

  if (!token) {
    throw new Error("E2E_RUNNER_TOKEN is not set");
  }

  return token;
};

/** The lane's scoped grant (see the header): git push credential and the
 * `/api/v1/*` bearer. Minted once per lane boot, shared by every spec the way
 * the old suite shared the registered session.
 */
export const grantToken = (): string => {
  const token = process.env.E2E_GRANT_TOKEN ?? "";

  if (!token) {
    throw new Error("E2E_GRANT_TOKEN is not set");
  }

  return token;
};

interface RunnerApp {
  id: string;
  slug: string;
  status: string;
  /** The runner's automatic-deploy budget, derived from the deploy rows. */
  autoDeploy: {
    state: "eligible" | "failing" | "exhausted" | "stopped";
    sha?: string;
    failures?: number;
  };
}

interface RunnerDeploy {
  id: string;
  sha: string | null;
  status: string;
  log: string;
}

/** Authenticated runner call (raw-port lane: direct on :8080). The runner is
 * the platform's API, so feature checks that do not need a browser belong
 * here. */
export const runnerCall = async (
  request: APIRequestContext,
  path: string,
  init: {
    body?: unknown;
    method?: "GET" | "POST" | "PUT" | "DELETE" | "PATCH";
  } = {}
): Promise<{
  body: Record<string, never> | unknown[] | string | number | boolean | null;
  status: number;
}> => {
  const res = await request.fetch(`${apiBase}${path}`, {
    data: init.body,
    headers: { authorization: `Bearer ${runnerToken()}` },
    method: init.method ?? "GET",
  });

  // Success bodies are JSON, error bodies (and 204) are plain text: read the
  // text and parse what parses, so a caller asserting on an error message
  // reads the runner's words instead of a swallowed `null`.
  const text = await res.text();
  let parsed: unknown = text;

  try {
    parsed = JSON.parse(text);
  } catch {
    // Plain-text body: keep it as-is.
  }

  // SAFETY: the runner answers `{ body }`-less JSON on success and plain text
  // on 204/error; either value fits the union this helper advertises.
  return {
    body: parsed as
      | Record<string, never>
      | unknown[]
      | string
      | number
      | boolean
      | null,
    status: res.status(),
  };
};

/** Runner API call direct on :8080 (raw-port lane, no edge). */
export const runnerApi = async <T>(
  request: APIRequestContext,
  path: string
): Promise<T> => {
  const res = await request.get(`${apiBase}${path}`, {
    headers: { authorization: `Bearer ${runnerToken()}` },
  });

  if (!res.ok) {
    throw new Error(`runner ${path}: ${res.status()} ${await res.text()}`);
  }

  // SAFETY: the runner returns raw JSON objects matching the caller's shape (runnerFetch contract — never a { body } envelope).
  return (await res.json()) as T;
};

/** Authenticated versioned-API call with the lane grant bearer (`/api/v1/*` and
 * `/api/v1/mcp`). The runner is the platform's API here the same way `/v1/*`
 * is under the operator token above — except this credential is the scoped
 * grant, so these reads prove what a headless operator or agent may do. */
export const grantCall = async (
  request: APIRequestContext,
  path: string,
  init: {
    body?: unknown;
    method?: "GET" | "POST" | "PUT" | "DELETE" | "PATCH";
  } = {}
): Promise<{
  body: Record<never, never> | unknown[] | string | number | boolean | null;
  status: number;
}> => {
  const res = await request.fetch(`${apiBase}${path}`, {
    data: init.body,
    headers: { authorization: `Bearer ${grantToken()}` },
    method: init.method ?? "GET",
  });

  const text = await res.text();
  let parsed: unknown = text;

  try {
    parsed = JSON.parse(text);
  } catch {
    // Plain-text body: keep it as-is.
  }

  // SAFETY: same contract as `runnerCall` — JSON on success, text otherwise.
  return {
    body: parsed as
      | Record<never, never>
      | unknown[]
      | string
      | number
      | boolean
      | null,
    status: res.status(),
  };
};

/** Grant-authenticated JSON read: throws with the runner's words when the
 * status is not 200, so a scope or auth regression names itself. */
export const grantJson = async <T>(
  request: APIRequestContext,
  path: string
): Promise<T> => {
  const res = await request.get(`${apiBase}${path}`, {
    headers: { authorization: `Bearer ${grantToken()}` },
  });

  if (!res.ok) {
    throw new Error(`grant ${path}: ${res.status()} ${await res.text()}`);
  }

  // SAFETY: `/api/v1/*` answers raw JSON objects (OpenAPI DTOs, never an envelope).
  return (await res.json()) as T;
};

/** Create an app through the runner API under the lane's operator token. The
 * git push credential is the lane grant (`grantToken()`), not a minted key:
 * there are no account API keys since 0.3.
 */
export const createApp = async (
  request: APIRequestContext,
  app: { name: string; slug: string }
): Promise<{ appId: string }> => {
  const created = await runnerCall(request, "/v1/apps", {
    body: app,
    method: "POST",
  });

  expect([200, 201], `create ${app.slug}: ${String(created.body)}`).toContain(
    created.status
  );

  const appId = await findAppId(request, app.slug);

  if (appId === null) {
    throw new Error(`app ${app.slug} was not created`);
  }

  return { appId };
};

export const findAppId = async (
  request: APIRequestContext,
  slug: string
): Promise<string | null> => {
  const apps = await runnerApi<RunnerApp[]>(request, "/v1/apps");

  return apps.find((app) => app.slug === slug)?.id ?? null;
};

/** Delete an app by slug, waiting for the runner to drop it. Specs clean up
 * the apps they create: the account's app quota (10) is shared by a whole
 * lane run, and a leftover app also poisons the next run's create. */
export const deleteApp = async (
  request: APIRequestContext,
  slug: string
): Promise<void> => {
  const appId = await findAppId(request, slug);

  if (appId === null) {
    return;
  }

  await runnerCall(request, `/v1/apps/${appId}`, { method: "DELETE" });
};

/** Deploy status poll interval: the runner API is local and a status read is
 * one row, so a short interval only trims the wait after a deploy ends. */
export const DEPLOY_POLL_MS = 500;

/** Every status a deploy row can hold once it stopped moving: a success, a
 * failure, the operator's stop, or the sweep's timeout. */
export const TERMINAL_DEPLOY_STATUSES: ReadonlySet<string> = new Set([
  "success",
  "failed",
  "cancelled",
  "stalled",
]);

/** `expect.poll(...).toMatch` over [`TERMINAL_DEPLOY_STATUSES`]. */
export const TERMINAL_DEPLOY_PATTERN =
  /^(?<terminal>success|failed|cancelled|stalled)$/u;

/** Whether a deploy row is done, whatever ended it. */
export const isTerminalDeploy = (status: string): boolean =>
  TERMINAL_DEPLOY_STATUSES.has(status);

/** Poll deploys until the tip reaches a terminal status. Push fast-path
 * spawns within seconds; the reconcile tip poll is the fallback. `sha`
 * waits for that revision's own row: without it a second push (or a
 * rollback) would return the previous deploy's terminal row. The poll
 * reads the real deploy row (never a clock): `expect.poll` re-reads until
 * the row is terminal, and only its deadline can fail the wait. */
export const waitForDeploy = async (
  request: APIRequestContext,
  appId: string,
  timeoutMs = 8 * 60_000,
  sha?: string
): Promise<RunnerDeploy> => {
  let latest: RunnerDeploy | undefined;

  await expect
    .poll(
      async () => {
        const deploys = await runnerApi<RunnerDeploy[]>(
          request,
          `/v1/apps/${appId}/deploys`
        );

        [latest] = deploys;

        if (
          latest &&
          TERMINAL_DEPLOY_STATUSES.has(latest.status) &&
          (sha === undefined || latest.sha === sha)
        ) {
          return latest.status;
        }

        return `waiting:${latest?.status ?? "no-row"}`;
      },
      { intervals: [DEPLOY_POLL_MS], timeout: timeoutMs }
    )
    .toMatch(TERMINAL_DEPLOY_PATTERN);

  if (latest === undefined) {
    throw new Error(`deploy for ${appId} did not finish in ${timeoutMs}ms`);
  }

  return latest;
};

/** Push a sample directory as a fresh one-commit repo to `slug` via stock
 * git CLI, authenticating with the lane grant (`user git`, grant password).
 * Copies to a temp dir so the checkout's nested sample repo stays clean;
 * the sample's own .gitignore keeps node_modules and build output out.
 * `mutate` edits the copy before the commit, so a spec can push a second
 * revision of the same app. Every call answers a new SHA: the commit message
 * carries a nonce, because an orphan commit of the same tree, author and
 * second would otherwise hash identically and name the previous push's
 * deploy row (stop.spec's third push found its stopped second one). */
export const pushAppDir = (
  grant: string,
  source: URL,
  slug: string,
  mutate?: (dir: string) => void
): string => {
  const dir = mkdtempSync(nodePath.join(tmpdir(), `noite-${slug}-`));

  try {
    cpSync(source, dir, { recursive: true });
    mutate?.(dir);
    // The sample checkout is itself a repo — drop its history so the push
    // is a fresh repo + fresh commit (new deploy), like deploy.sh re-init.
    rmSync(nodePath.join(dir, ".git"), { force: true, recursive: true });

    const git = (
      args: string[],
      extraEnv: Record<string, string> = {}
    ): string => execGitRedacted(args, { cwd: dir, env: extraEnv });

    git(["init", "-b", "main"]);
    git([
      "remote",
      "add",
      "origin",
      `http://git:${grant}@${gitBase.replace(/^https?:\/\//u, "")}/${slug}`,
    ]);
    git(["add", "-A"]);
    git(["commit", "-m", `${slug} deploy ${randomUUID()}`], {
      GIT_AUTHOR_EMAIL: E2E_EMAIL,
      GIT_AUTHOR_NAME: E2E_NAME,
      GIT_COMMITTER_EMAIL: E2E_EMAIL,
      GIT_COMMITTER_NAME: E2E_NAME,
    });
    git(["push", "-uf", "origin", "main"]);

    return git(["rev-parse", "HEAD"]).trim();
  } finally {
    rmSync(dir, { force: true, recursive: true });
  }
};

/** Push the sample app (e2e/test) to the e2e slug. */
export const pushSampleApp = (grant: string): string =>
  pushAppDir(grant, new URL("../test", import.meta.url), E2E_SLUG);

/** The refs a git credential can still read: a pre-upgrade API key proves
 * the credential store and the git mirror survived when it lists the seed
 * push's commit after the restart. Read-only; `ls-remote` writes nothing.
 * Failures are redacted: the remote URL carries the key.
 */
export const gitRefs = (grant: string, slug: string): string =>
  execGitRedacted([
    "ls-remote",
    `http://git:${grant}@${gitBase.replace(/^https?:\/\//u, "")}/${slug}`,
  ]);

/** Read-only probe of the deployed sample (counter `?read=1` never advances). */
export const readSampleApp = async (
  request: APIRequestContext,
  slug: string
): Promise<{ n: number }> => {
  const res = await appGet(request, slug, "/?read=1");

  if (!res.ok()) {
    throw new Error(`tenant ${res.status()} ${await res.text()}`);
  }

  // SAFETY: the sample counter answers { n } on ?read=1 (test/index.js probe).
  return (await res.json()) as { n: number };
};
