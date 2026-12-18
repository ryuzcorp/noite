import { defineConfig } from "@playwright/test";

import { changedSpecPatterns } from "./specs/changed-specs";

// Headless lane (Farol, 0.3.0): the edge serves no control UI on the bare
// base, so specs drive the runner API direct on localhost:8080 (`/v1/*` with
// the lane's operator token), git smart-HTTP and `/api/v1/*` with the lane's
// scoped grant (`E2E_GRANT_TOKEN`), and tenant apps through the edge's Host
// routing. No Caddy site per app, no /etc/hosts entry: the lane's base is
// `*.localhost`, which the browser resolves to loopback (the resolver rule
// below makes that deterministic).
const baseURL = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";

// Spec files run in parallel across workers (E2E_WORKERS, default 3: the lane
// is deploy-bound, and each worker mostly idles while the runner builds).
// Tests within one file stay serial (fullyParallel: false): files own their
// slugs and cleanup arrays, and afterEach/afterAll hooks assume no in-flight
// sibling test. Every file is hermetic — its own apps, its own deploys —
// except the setup project below, so any file may run beside any other.
// Shared lane resources are bounded instead: the app quota is raised for the
// lane (compose.e2e.yaml). Runner capacity note: deploys have no global
// semaphore
// (per-app locks only), so concurrent deploys contend on CPU but proceed;
// each deploy keeps its 8-minute budget, and 3 workers leave headroom on a
// 4-vCPU GitHub runner.
// Sharding across CI jobs (E2E_SHARD="<current>/<total>", set by e2e.yml):
// a shard with tests still runs the setup dependency project in full beside
// its share of the bulk — but a shard Playwright assigns zero tests runs
// nothing at all, dependencies included (#359). The plan avoids
// scheduling such shards (one unsharded cell instead), and the lane fails
// loudly if one ever runs zero tests. Unset locally means today's
// behaviour: one unsharded run.
const shardValue = process.env.E2E_SHARD;
let shard: { current: number; total: number } | undefined;

if (shardValue !== undefined && shardValue !== "") {
  const match = /^(?<current>\d+)\/(?<total>\d+)$/u.exec(shardValue);
  const current = Number(match?.groups?.current);
  const total = Number(match?.groups?.total);

  if (match === null || total < 1 || current < 1 || current > total) {
    throw new Error(`E2E_SHARD must be "<current>/<total>", not ${shardValue}`);
  }

  shard = { current, total };
}

const workers = Number(process.env.E2E_WORKERS ?? 3);

// Two suites over the same specs (E2E_SUITE, set by docker/e2e-local.sh):
// `release` (the default) runs everything; `fast` is the pull-request gate,
// the tests tagged for this lane's tenancy — plus every spec file the PR
// rewrote in full (E2E_CHANGED_SPECS, from e2e.yml's plan job), so a
// rewritten spec first runs on the PR instead of in the merge queue.
// `@fast` marks the single lane's critical paths (push and deploy, error
// ingest, rollback, sleep/wake, delete/recreate, CLI and MCP surfaces);
// `@isolation` marks the multi and cloud lanes' set, the paths
// `NOITE_TENANCY=multi` and `cloud` change (the hostile tenant, a sandboxed
// deploy, domain verification). A
// tag is opt-in on purpose: a new test joins the release suite, and joining
// the gate every pull request waits on is a decision. The setup project runs
// in both suites (every other test needs the grant ceremony).
const SUITE_TAGS = {
  multi: /@isolation/u,
  // The cloud lane proves the same isolation set as multi, plus the
  // per-project uid guarantees: it runs the hostile-tenant specs.
  cloud: /@isolation/u,
  single: /@fast/u,
};

const suite = process.env.E2E_SUITE ?? "release";

if (suite !== "fast" && suite !== "release") {
  throw new Error(`E2E_SUITE must be fast or release, not ${suite}`);
}

const tenancy = process.env.E2E_TENANCY ?? "single";

if (tenancy !== "single" && tenancy !== "multi" && tenancy !== "cloud") {
  throw new Error(`E2E_TENANCY must be single, multi or cloud, not ${tenancy}`);
}

// Parallel lanes (E2E_SLOT, set by docker/e2e-local.sh) keep their Playwright
// state apart: report and test-results dirs are per-slot (slot 0 keeps
// today's paths). There is no cookie jar anymore: with no control UI, specs
// carry bearer credentials per request, never a stored session.

const suiteGrep = suite === "fast" ? SUITE_TAGS[tenancy] : undefined;

// Spec files the PR rewrote (E2E_CHANGED_SPECS, set by e2e.yml's plan job
// from the PR diff): they run in full on the PR, not just their tagged
// tests. The `e2e` project above already runs those files' tagged tests, so
// `e2e-changed` runs the rest (the suite tag inverted); together they are
// the whole file, with no double-run. Only in the fast suite with a
// non-empty list — the release suite already runs everything, and an empty
// list keeps today's plan identical. Sharding still balances: `--shard`
// splits the run's full test list across every project. Patterns anchor on
// a path boundary (`changedSpecPatterns`), so `deploy.spec.ts` never
// selects another file again (#359).
const changedSpecs = changedSpecPatterns(
  (process.env.E2E_CHANGED_SPECS ?? "")
    .split(/\s+/u)
    .filter((entry) => entry.length > 0)
);

export default defineConfig({
  expect: { timeout: 30_000 },
  fullyParallel: false,
  // A stuck worker (a synchronously-blocked event loop — a hung `git` child
  // froze its worker in merge-queue run 39785255412, so no per-test or hook
  // timeout could fire) defeats every in-worker timeout. This parent-side
  // bound trips instead: release shard 2 measured ~5 min wall on 2026-10-22,
  // an unsharded local release run is ~2x that, and 25 min trips 15 min
  // before the 40-minute CI job cancel — naming the still-running test
  // instead of hanging silently. It never makes a test pass.
  globalTimeout: 25 * 60_000,
  outputDir: process.env.E2E_TEST_DIR ?? "test-results",
  projects: [
    // No retries: a flaky setup must fail loudly (the lane's first project),
    // never pass on a second attempt with the same grant.
    { name: "setup", testMatch: /grant\.setup\.ts/u },
    {
      dependencies: ["setup"],
      grep: suiteGrep,
      name: "e2e",
      testIgnore: [/grant\.setup\.ts/u],
      testMatch: /.*\.spec\.ts/u,
    },
    // The PR's rewritten specs, minus their tagged tests (those ran in `e2e`
    // above). Absent outside the fast suite with changed specs.
    ...(suite === "fast" && changedSpecs.length > 0
      ? [
          {
            dependencies: ["setup"],
            grepInvert: suiteGrep,
            name: "e2e-changed",
            testIgnore: [/grant\.setup\.ts/u],
            testMatch: changedSpecs,
          },
        ]
      : []),
  ],
  reporter: [
    ["list"],
    [
      "html",
      {
        open: "never",
        outputFolder: process.env.E2E_REPORT_DIR ?? "playwright-report",
      },
    ],
    // Machine-readable results for the nightly flake hunt (e2e.yml's flakes
    // job reads this from the uploaded report). Local runs write it too,
    // next to the html report (the slot's own report dir on a parallel
    // lane); both are gitignored.
    [
      "json",
      {
        outputFile: `${process.env.E2E_REPORT_DIR ?? "playwright-report"}/e2e-results.json`,
      },
    ],
  ],
  shard,
  testDir: "./specs",
  // Deploys (bun install + cello deploy + fleet boot) take minutes.
  timeout: 10 * 60_000,
  use: {
    // Bounded, so a missing element fails at its locator instead of waiting
    // out the 10-minute test deadline.
    actionTimeout: 30_000,
    baseURL,
    // Tenant origins are `<slug>.<base>`; map the lane's base to loopback so
    // browser navigation never depends on the host resolver's `*.localhost`
    // handling (the edge is the only listener for those hosts).
    launchOptions: {
      args: ["--host-resolver-rules=MAP *.noite.localhost 127.0.0.1"],
    },
    navigationTimeout: 30_000,
    screenshot: "only-on-failure",
    trace: "retain-on-failure",
  },
  workers,
});
