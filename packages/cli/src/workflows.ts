/** `noite ci ...` and `noite doctor` — standalone workflow runs, required
 * checks, and outage cutover preflight (SPEC-V2 §8.1, §6.2, §10) over the
 * runner's public HTTP API.
 *
 * Standalone runs execute the repo's `noite.ci.yaml` at a pinned SHA against
 * the shared heavy-job pool (preview lane: production always preempts), with
 * no `dist/` required and no production secrets. Only the runner's recorded
 * pass for the exact SHA under the current required-check policy satisfies
 * the deploy gate — the YAML can produce check results but never the policy.
 *
 * The grant bearer travels in exactly one place — the `Authorization` header
 * from `NOITE_GRANT` — and the runner URL resolves like every other v2
 * command (`--runner-url` or `NOITE_RUNNER_URL`, https unless loopback, no
 * credentials/query/fragment, no redirects).
 *
 * There is no local validation of SHAs or triggers here beyond shaping the
 * request: the runner refuses bad inputs, and only the runner knows the
 * policy.
 */

import { readFile } from "node:fs/promises";

import { Effect } from "effect";
import { Argument, Command, Flag } from "effect/cli";

import { print } from "./connect.js";
import {
  projectsPath,
  syncStatusPath,
  v2Connection,
  v2Get,
  v2Post,
} from "./farol-projects.js";
import type { FetchFn, JsonBody, V2Connection } from "./farol-projects.js";

/** `POST /api/v1/projects/{project_id}/ci/runs`. */
export const ciRunsPath = (project: string): string =>
  `/api/v1/projects/${encodeURIComponent(project)}/ci/runs`;

/** `GET /api/v1/projects/{project_id}/ci/runs` with keyset pagination. */
export const ciRunsPagePath = (
  project: string,
  flags: { readonly cursor: string; readonly limit: string }
): string => {
  const params = new URLSearchParams();

  if (flags.cursor !== "") {
    params.set("cursor", flags.cursor);
  }

  if (flags.limit !== "") {
    const limit = Number(flags.limit);

    if (!Number.isInteger(limit) || limit < 1 || limit > 100) {
      throw new Error("--limit must be an integer 1-100");
    }

    params.set("limit", String(limit));
  }

  const query = params.toString();
  const base = ciRunsPath(project);

  return query === "" ? base : `${base}?${query}`;
};

/** `GET /api/v1/projects/{project_id}/ci/runs/{run_id}`. */
export const ciRunPath = (project: string, run: string): string =>
  `${ciRunsPath(project)}/${encodeURIComponent(run)}`;

/** `GET .../log`. */
export const ciRunLogPath = (project: string, run: string): string =>
  `${ciRunPath(project, run)}/log`;

/** `POST .../rerun`. */
export const ciRerunPath = (project: string, run: string): string =>
  `${ciRunPath(project, run)}/rerun`;

/** `POST .../cancel`. */
export const ciCancelPath = (project: string, run: string): string =>
  `${ciRunPath(project, run)}/cancel`;

/** `GET .../statuses` — derived commit-status payloads for the pinned SHA. */
export const ciRunStatusesPath = (project: string, run: string): string =>
  `${ciRunPath(project, run)}/statuses`;

/** `GET/POST /api/v1/projects/{project_id}/ci/required-checks`. */
export const ciChecksPath = (project: string): string =>
  `/api/v1/projects/${encodeURIComponent(project)}/ci/required-checks`;

/** `POST /api/v1/projects/{project_id}/ci/migrate`. */
export const ciMigratePath = (project: string): string =>
  `/api/v1/projects/${encodeURIComponent(project)}/ci/migrate`;

/** Queue body: the SHA is pinned, the trigger names how it was observed. */
export interface CiQueuePayload {
  readonly sha: string;
  readonly trigger?: string;
  readonly prNumber?: number;
  readonly idempotencyKey?: string;
}

export const ciQueuePayload = (flags: {
  readonly sha: string;
  readonly trigger: string;
  readonly prNumber: string;
  readonly idempotencyKey: string;
}): CiQueuePayload => {
  if (flags.sha === "") {
    throw new Error("sha required: --sha <40-char commit>");
  }

  let prNumber: number | undefined;

  if (flags.prNumber !== "") {
    prNumber = Number(flags.prNumber);

    if (!Number.isInteger(prNumber) || prNumber < 1) {
      throw new Error("--pr-number must be a positive integer");
    }
  }

  let payload: CiQueuePayload = { sha: flags.sha };

  if (flags.trigger !== "") {
    payload = { ...payload, trigger: flags.trigger };
  }

  if (prNumber !== undefined) {
    payload = { ...payload, prNumber };
  }

  if (flags.idempotencyKey !== "") {
    payload = { ...payload, idempotencyKey: flags.idempotencyKey };
  }

  return payload;
};

/** Parse comma-separated check names; empty items parse to `[]`. */
export const parseCheckNames = (csv: string): string[] =>
  csv
    .split(",")
    .map((name) => name.trim())
    .filter((name) => name !== "");

/** JSON bodies the CLI posts: flat string/number/boolean maps, never nested.
 * Numbers stay numbers on the wire (`prNumber`); `undefined` fields are
 * dropped by `JSON.stringify`, so optional flags simply vanish. */
export type JsonRecord = Record<
  string,
  string | number | boolean | null | undefined
>;

/** One bounded v2 POST with a JSON body. Same bearer/timeout contract
 * as `v2Post`. */
export const v2PostJson = <T>(
  connection: V2Connection,
  path: string,
  payload: JsonRecord,
  // SAFETY: tests inject a narrower stub; the default is the real fetch,
  // whose (input, init) call shape matches FetchFn exactly.
  fetchFn: FetchFn = globalThis.fetch as FetchFn,
  timeoutMs = 30_000
): Effect.Effect<T, Error> =>
  Effect.gen(function* send() {
    const url = `${connection.runnerUrl}${path}`;

    const response = yield* Effect.tryPromise({
      try: () =>
        fetchFn(url, {
          method: "POST",
          headers: {
            authorization: `Bearer ${connection.grant}`,
            "content-type": "application/json",
          },
          redirect: "manual",
          body: JSON.stringify(payload),
          signal: AbortSignal.timeout(timeoutMs),
        }),
      catch: (cause) =>
        new Error(
          `request to ${connection.runnerUrl} failed: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    });

    if (response.status === 401) {
      return yield* Effect.fail(
        new Error("runner refused the grant (401): check NOITE_GRANT")
      );
    }

    if (!response.ok) {
      const text = yield* Effect.tryPromise({
        try: () => response.text(),
        catch: () => new Error("could not read the error body"),
      });

      return yield* Effect.fail(
        new Error(`runner answered ${response.status}: ${text.slice(0, 300)}`)
      );
    }

    // SAFETY: the caller pins T at its own boundary (status, log, and
    // run shapes); the runner refuses anything outside its DTOs. Covers the
    // Promise<T> decode and the T return below.
    return (yield* Effect.tryPromise({
      try: () => response.json() as Promise<T>,
      catch: (cause) =>
        new Error(
          `runner answered unreadable JSON: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    })) as T;
  });

const runnerUrlFlag = Flag.String("runner-url").pipe(
  Flag.withDescription("Runner origin (default: NOITE_RUNNER_URL)"),
  Flag.withDefault("")
);

const projectFlag = Flag.String("project").pipe(
  Flag.withDescription("Project id"),
  Flag.withDefault("")
);

const requireProject = (project: string): string => {
  if (project === "") {
    throw new Error("project required: --project <id>");
  }

  return project;
};

const runCommand = Command.make(
  "run",
  {
    project: projectFlag,
    sha: Flag.String("sha").pipe(
      Flag.withDescription("Pinned 40-char commit SHA to run at"),
      Flag.withDefault("")
    ),
    trigger: Flag.String("trigger").pipe(
      Flag.withDescription("push, local, manual, or pull_request"),
      Flag.withDefault("")
    ),
    prNumber: Flag.String("pr-number").pipe(
      Flag.withDescription("PR number (required for pull_request runs)"),
      Flag.withDefault("")
    ),
    idempotencyKey: Flag.String("idempotency-key").pipe(
      Flag.withDescription("Retry key: same key returns the same run"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* queue() {
      const connection = yield* v2Connection(flags);
      const payload = ciQueuePayload(flags);

      const data = yield* v2PostJson<unknown>(
        connection,
        ciRunsPath(requireProject(flags.project)),
        { ...payload }
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(
  Command.withDescription(
    "Queue a standalone `noite.ci.yaml` run at a pinned SHA"
  )
);

const isTerminalRun = (status: string): boolean =>
  status === "passed" || status === "failed" || status === "cancelled";

const watchCommand = Command.make(
  "watch",
  {
    project: projectFlag,
    run: Argument.String("run"),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* watch() {
      const connection = yield* v2Connection(flags);
      const path = ciRunPath(requireProject(flags.project), flags.run);

      for (let attempt = 0; attempt < 150; attempt += 1) {
        const data = yield* v2Get<{ status: string }>(connection, path);

        if (isTerminalRun(data.status)) {
          yield* print(JSON.stringify(data, null, 2));

          if (data.status !== "passed") {
            return yield* Effect.fail(
              new Error(`run ${data.status}: see logs for details`)
            );
          }

          return;
        }

        yield* Effect.sleep("2 seconds");
      }

      return yield* Effect.fail(
        new Error("timed out waiting for the run (5 minutes)")
      );
    })
).pipe(
  Command.withDescription("Follow one run until it reaches a terminal state")
);

const logsCommand = Command.make(
  "logs",
  {
    project: projectFlag,
    run: Argument.String("run"),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* logs() {
      const connection = yield* v2Connection(flags);

      const data = yield* v2Get<unknown>(
        connection,
        ciRunLogPath(requireProject(flags.project), flags.run)
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(Command.withDescription("One run's bounded log tail"));

const rerunCommand = Command.make(
  "rerun",
  {
    project: projectFlag,
    run: Argument.String("run"),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* rerun() {
      const connection = yield* v2Connection(flags);

      const data = yield* v2PostJson<unknown>(
        connection,
        ciRerunPath(requireProject(flags.project), flags.run),
        {}
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(
  Command.withDescription(
    "Queue a fresh attempt with the same inputs (history is append-only)"
  )
);

const migrateCommand = Command.make(
  "migrate",
  {
    project: projectFlag,
    file: Flag.String("file").pipe(
      Flag.withDescription("GitHub Actions workflow file to translate"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* migrate() {
      const connection = yield* v2Connection(flags);

      if (flags.file === "") {
        return yield* Effect.fail("file required: --file <workflow.yml>");
      }

      const workflow = yield* Effect.tryPromise({
        try: () => readFile(flags.file, "utf-8"),
        catch: (cause) =>
          new Error(
            `could not read ${flags.file}: ${
              cause instanceof Error ? cause.message : String(cause)
            }`
          ),
      });

      const payload: JsonBody = { workflow };

      const data = yield* v2Post<unknown>(
        connection,
        ciMigratePath(requireProject(flags.project)),
        payload
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(
  Command.withDescription(
    "Translate a GitHub Actions workflow to `noite.ci.yaml` (refuses incomplete conversions)"
  )
);

export const ci = Command.make("ci").pipe(
  Command.withDescription(
    "Standalone `noite.ci.yaml` runs and required checks (grant bearer from NOITE_GRANT)"
  ),
  Command.withSubcommands([
    runCommand,
    watchCommand,
    logsCommand,
    rerunCommand,
    migrateCommand,
  ])
);

/** One doctor probe result, as the cutover gate reads it. */
export interface DoctorProbe {
  readonly reachable: boolean;
  readonly blockingError?: string;
  readonly mirrorLagS?: number;
  readonly pendingDeliveries?: number;
  readonly requiredChecks?: number;
}

/** The cutover preflight verdict: 0 ready, 1 not-ready (act on `failures`),
 * 2 the probe itself failed (transport/auth, not the cutover). */
export interface DoctorVerdict {
  readonly code: 0 | 1 | 2;
  readonly failures: readonly string[];
}

/** Pure cutover evaluation: unreachable runners and GitHub outages fail the
 * preflight with actionable lines; a clean sync passes. Deterministic and
 * total — the CLI prints `failures` and exits with `code`. */
export const evaluateDoctor = (probe: DoctorProbe): DoctorVerdict => {
  if (!probe.reachable) {
    return {
      code: 2,
      failures: ["runner unreachable: check --runner-url and NOITE_GRANT"],
    };
  }

  const failures: string[] = [];

  if (
    probe.blockingError !== undefined &&
    probe.blockingError !== null &&
    probe.blockingError !== ""
  ) {
    failures.push(`github sync blocked: ${probe.blockingError}`);
  }

  if ((probe.pendingDeliveries ?? 0) > 0) {
    failures.push(
      `${probe.pendingDeliveries} deliveries still owed reconciliation`
    );
  }

  if ((probe.mirrorLagS ?? 0) > 300) {
    failures.push(`mirror lag ${probe.mirrorLagS}s exceeds 300s`);
  }

  return failures.length === 0
    ? { code: 0, failures: [] }
    : { code: 1, failures };
};

const doctorCommand = Command.make(
  "doctor",
  {
    project: Flag.String("project").pipe(
      Flag.withDescription("Project id (checks its GitHub sync state too)"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  (flags) =>
    Effect.gen(function* doctor() {
      const connection = yield* v2Connection(flags);
      let probe: DoctorProbe;

      try {
        // Reachability + auth in one cheap read.
        yield* v2Get<unknown>(
          connection,
          projectsPath({ cursor: "", limit: "1" })
        );
        probe = { reachable: true };

        if (flags.project !== "") {
          const sync = yield* v2Get<{
            blockingError?: string;
            mirrorLagS: number;
            pendingDeliveries: number;
          }>(connection, syncStatusPath(flags.project));

          const checks = yield* v2Get<{ checks: string[] }>(
            connection,
            ciChecksPath(flags.project)
          );

          probe = {
            reachable: true,
            blockingError: sync.blockingError,
            mirrorLagS: sync.mirrorLagS,
            pendingDeliveries: sync.pendingDeliveries,
            requiredChecks: checks.checks.length,
          };
        }
      } catch (error) {
        probe = { reachable: false };
        void error;
      }

      const verdict = evaluateDoctor(probe);

      for (const line of verdict.failures) {
        yield* print(line);
      }

      if (verdict.code === 0) {
        const suffix =
          probe.requiredChecks === undefined
            ? ""
            : ` (${probe.requiredChecks} required checks)`;

        yield* print(`ready${suffix}`);
      }

      process.exitCode = verdict.code;
    })
).pipe(
  Command.withDescription(
    "Cutover preflight: runner reachability plus GitHub sync state (exit 0 ready, 1 not-ready, 2 probe failed)"
  )
);

export const doctor = doctorCommand;
