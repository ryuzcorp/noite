/** `noite project ...` — v2 project and deployment reads plus production
 * deploy, rollback and sync-status (SPEC-V2 §4, §10) over the runner's
 * public HTTP API.
 *
 * The grant bearer travels in exactly one place: the `Authorization` header,
 * read from `NOITE_GRANT` only (no legacy aliases). There is deliberately no
 * `--token`/`--grant` flag, so a bearer can never leak through argv, shell
 * history or process listings; failures never echo it either. The runner URL
 * is not secret: `--runner-url` or `NOITE_RUNNER_URL`. It must be https —
 * plain http is refused unless it is exactly loopback — and must carry no
 * credentials, query or fragment. Redirects are never followed, so the
 * bearer cannot leak onto another origin.
 *
 * Only routes the runner already serves are wired (`GET /api/v1/projects`,
 * `GET /api/v1/projects/{id}`, `GET .../deployments/{id}[/log]`,
 * `POST .../deployments`, `POST .../rollback`, `GET .../sync-status`);
 * there is no `project create` here because the v2 API has no such write. */

import { Effect } from "effect";
import { Argument, Command, Flag } from "effect/cli";
import * as Schema from "effect/Schema";

import { print } from "./connect.js";

/** How long one v2 read may take. The runner bounds request handling at 15 s,
 * so this fails well before a CI step's own patience runs out. */
export const V2_TIMEOUT_MS = 30_000;

/** One resolved v2 read: the runner origin plus the grant bearer. The bearer
 * never leaves this shape except into the `Authorization` header. */
export interface V2Connection {
  readonly grant: string;
  readonly runnerUrl: string;
}

/** `--runner-url`, then `NOITE_RUNNER_URL`. Trailing slashes are stripped so
 * path joins stay stable. */
export const resolveRunnerUrl = (
  flag: string,
  env: NodeJS.ProcessEnv = process.env
): string =>
  (flag === "" ? (env.NOITE_RUNNER_URL ?? "") : flag).replace(/\/+$/u, "");

/** The grant bearer: `NOITE_GRANT` only. Empty when unset. */
export const resolveGrant = (env: NodeJS.ProcessEnv = process.env): string =>
  env.NOITE_GRANT ?? "";

/** Hosts plain http is allowed on: the exact loopback names. */
const LOOPBACK_HOSTS = {
  "::1": true,
  "[::1]": true,
  "127.0.0.1": true,
  localhost: true,
} as const;

/** Why a runner URL is unusable, or `null` when it may carry a bearer. */
export const runnerUrlError = (runnerUrl: string): string | null => {
  let url: URL;

  try {
    url = new URL(runnerUrl);
  } catch {
    return `runner URL is malformed: ${runnerUrl}`;
  }

  if (url.username !== "" || url.password !== "") {
    return "runner URL must not contain credentials";
  }

  if (url.search !== "" || url.hash !== "") {
    return "runner URL must not contain a query or fragment";
  }

  const loopback = url.protocol === "http:" && url.hostname in LOOPBACK_HOSTS;

  if (url.protocol !== "https:" && !loopback) {
    return "runner URL must be https (plain http is loopback-only)";
  }

  return null;
};

/** Resolve `--runner-url`/`NOITE_RUNNER_URL` plus the grant bearer, or fail
 * with the message the user needs. */
export const v2Connection = (flags: {
  readonly runnerUrl: string;
}): Effect.Effect<V2Connection, string, never> =>
  Effect.gen(function* connect() {
    const runnerUrl = resolveRunnerUrl(flags.runnerUrl);

    if (runnerUrl === "") {
      return yield* Effect.fail(
        "runner URL required: --runner-url or NOITE_RUNNER_URL"
      );
    }

    const invalid = runnerUrlError(runnerUrl);

    if (invalid !== null) {
      return yield* Effect.fail(invalid);
    }

    const grant = resolveGrant();

    if (grant === "") {
      return yield* Effect.fail(
        "grant required: NOITE_GRANT (never as a flag)"
      );
    }

    return { grant, runnerUrl };
  });

/** `GET /api/v1/projects` with keyset pagination. `limit` is the raw flag: empty
 * omits it, otherwise it must be an integer clamped by the server to 1–100. */
export const projectsPath = (flags: {
  readonly cursor: string;
  readonly limit: string;
}): string => {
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

  return query === "" ? "/api/v1/projects" : `/api/v1/projects?${query}`;
};

/** `GET /api/v1/projects/{project_id}`. */
export const projectPath = (id: string): string =>
  `/api/v1/projects/${encodeURIComponent(id)}`;

/** `GET /api/v1/projects/{project_id}/deployments/{deployment_id}`. */
export const deploymentPath = (project: string, deployment: string): string =>
  `${projectPath(project)}/deployments/${encodeURIComponent(deployment)}`;

/** `GET .../deployments/{deployment_id}/log`. */
export const deploymentLogPath = (
  project: string,
  deployment: string
): string => `${deploymentPath(project, deployment)}/log`;

/** `POST /api/v1/projects/{project_id}/deployments`. */
export const deployTriggerPath = (project: string): string =>
  `${projectPath(project)}/deployments`;

/** `POST /api/v1/projects/{project_id}/rollback`. */
export const rollbackPath = (project: string): string =>
  `${projectPath(project)}/rollback`;

/** `GET /api/v1/projects/{project_id}/sync-status`. */
export const syncStatusPath = (project: string): string =>
  `${projectPath(project)}/sync-status`;

export type FetchFn = (
  input: string,
  init?: {
    headers?: Record<string, string>;
    redirect?: "manual";
    signal?: AbortSignal;
    method?: string;
    body?: string;
  }
) => Promise<Response>;

/** The runner's error shape (`ErrorBody` in `apps/runner/src/api/farol.rs`):
 * a short machine code plus the human message the CLI prints. */
const RunnerErrorBody = Schema.Struct({
  message: Schema.optional(Schema.String),
});

/** One bounded v2 request as the grant bearer. Redirects are never followed
 * (`redirect: "manual"`), so the bearer cannot leak onto another origin.
 * Rejects with the runner's own message (or the status line); the bearer is
 * never part of a message, a URL or a log. */
const v2Send = <T>(
  connection: V2Connection,
  path: string,
  init: {
    method?: string;
    body?: string;
  },
  // SAFETY: tests inject a narrower stub; the default is the real fetch,
  // whose (input, init) call shape matches FetchFn exactly.
  fetchFn: FetchFn = globalThis.fetch as FetchFn,
  timeoutMs: number = V2_TIMEOUT_MS
): Effect.Effect<T, Error> =>
  Effect.gen(function* send() {
    const url = `${connection.runnerUrl}${path}`;

    const response = yield* Effect.tryPromise({
      try: () =>
        fetchFn(url, {
          headers: { authorization: `Bearer ${connection.grant}` },
          redirect: "manual",
          signal: AbortSignal.timeout(timeoutMs),
          ...init,
        }),
      catch: (cause) =>
        new Error(
          `request to ${connection.runnerUrl} failed: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    });

    const body = yield* Effect.tryPromise({
      try: () => response.text(),
      catch: (cause) =>
        new Error(
          `request to ${connection.runnerUrl} failed: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    });

    if (response.status >= 300 && response.status < 400) {
      return yield* Effect.fail(
        new Error(
          `runner redirected (${response.status}): refusing to follow a redirect with a bearer`
        )
      );
    }

    if (!response.ok) {
      let reason = body.slice(0, 200);

      try {
        const parsed = Schema.decodeUnknownSync(RunnerErrorBody)(
          JSON.parse(body)
        );

        if (parsed.message !== undefined && parsed.message !== "") {
          reason = parsed.message;
        }
      } catch {
        // Not JSON or not the error shape: the sliced body is the reason.
      }

      if (response.status === 401) {
        return yield* Effect.fail(
          new Error(`grant refused by the runner (401): ${reason}`)
        );
      }

      if (response.status === 404) {
        return yield* Effect.fail(new Error(`not found: ${reason}`));
      }

      return yield* Effect.fail(
        new Error(`runner answered ${response.status}: ${reason}`)
      );
    }

    // SAFETY: the Effect.try wrapper turns a JSON.parse throw into an
    // explicit failure, so the cast only ever names successfully parsed
    // JSON under the caller's route contract (each command pins T to its DTO).
    return yield* Effect.try({
      try: (): T => JSON.parse(body) as T,
      catch: () => new Error(`runner answered non-JSON on ${path}`),
    });
  });

/** One bounded v2 GET as the grant bearer. */
export const v2Get = <T>(
  connection: V2Connection,
  path: string,
  // SAFETY: tests inject a narrower stub; the default is the real fetch,
  // whose (input, init) call shape matches FetchFn exactly.
  fetchFn: FetchFn = globalThis.fetch as FetchFn,
  timeoutMs: number = V2_TIMEOUT_MS
): Effect.Effect<T, Error> => v2Send(connection, path, {}, fetchFn, timeoutMs);

/** One JSON request body: named fields of strings or string maps. Callers
 * pin the exact DTO at their own boundary (the runner refuses the rest). */
export type JsonBody = Record<string, string | Record<string, string>>;

/** One bounded v2 POST with a JSON body as the grant bearer. */
export const v2Post = <T>(
  connection: V2Connection,
  path: string,
  payload: JsonBody,
  // SAFETY: tests inject a narrower stub; the default is the real fetch,
  // whose (input, init) call shape matches FetchFn exactly.
  fetchFn: FetchFn = globalThis.fetch as FetchFn,
  timeoutMs: number = V2_TIMEOUT_MS
): Effect.Effect<T, Error> =>
  v2Send(
    connection,
    path,
    {
      method: "POST",
      body: JSON.stringify(payload),
    },
    (input, init) =>
      fetchFn(input, {
        ...init,
        headers: { ...init?.headers, "content-type": "application/json" },
      }),
    timeoutMs
  );

/** One bounded v2 DELETE as the grant bearer. Hoisted from `sandbox.ts`
 * next to `v2Get`/`v2Post`: same contract — bearer header only, redirects
 * refused, bounded by `AbortSignal.timeout`. */
export const v2Delete = <T>(
  connection: V2Connection,
  path: string,
  // SAFETY: tests inject a narrower stub; the default is the real fetch,
  // whose (input, init) call shape matches FetchFn exactly.
  fetchFn: FetchFn = globalThis.fetch as FetchFn,
  timeoutMs: number = V2_TIMEOUT_MS
): Effect.Effect<T, Error> =>
  Effect.gen(function* send() {
    const url = `${connection.runnerUrl}${path}`;

    const response = yield* Effect.tryPromise({
      try: () =>
        fetchFn(url, {
          method: "DELETE",
          headers: { authorization: `Bearer ${connection.grant}` },
          redirect: "manual",
          signal: AbortSignal.timeout(timeoutMs),
        }),
      catch: (cause) =>
        new Error(
          `request to ${connection.runnerUrl} failed: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    });

    const body = yield* Effect.tryPromise({
      try: () => response.text(),
      catch: (cause) =>
        new Error(
          `request to ${connection.runnerUrl} failed: ${
            cause instanceof Error ? cause.message : String(cause)
          }`
        ),
    });

    if (response.status >= 300 && response.status < 400) {
      return yield* Effect.fail(
        new Error(
          `runner redirected (${response.status}): refusing to follow a redirect with a bearer`
        )
      );
    }

    if (!response.ok) {
      return yield* Effect.fail(
        new Error(`runner answered ${response.status}: ${body.slice(0, 200)}`)
      );
    }

    // SAFETY: the Effect.try wrapper turns a JSON.parse throw into an
    // explicit failure, so the cast only ever names successfully parsed
    // JSON under the caller's route contract (each command pins T to its DTO).
    return yield* Effect.try({
      try: (): T => JSON.parse(body) as T,
      catch: () => new Error(`runner answered non-JSON on ${path}`),
    });
  });

const runnerUrlFlag = Flag.String("runner-url").pipe(
  Flag.withDescription("Runner origin (default: NOITE_RUNNER_URL)"),
  Flag.withDefault("")
);

/** Run one v2 GET and print the JSON answer. The bearer comes from the
 * environment only — there is no flag that could leak it into argv. */
export const runV2Get =
  <Extra extends object>(
    pathOf: (flags: Extra) => string
  ): ((
    flags: Extra & { readonly runnerUrl: string }
  ) => Effect.Effect<void, Error | string, never>) =>
  (flags) =>
    Effect.gen(function* run() {
      const connection = yield* v2Connection(flags);
      let path: string;

      try {
        path = pathOf(flags);
      } catch (error) {
        return yield* Effect.fail(
          error instanceof Error ? error : new Error(String(error))
        );
      }

      const data = yield* v2Get<unknown>(connection, path);

      yield* print(JSON.stringify(data, null, 2));
    });

const requireProject = (
  project: string
): Effect.Effect<string, string, never> =>
  project === ""
    ? Effect.fail("project required: positional <project>")
    : Effect.succeed(project);

/** Run one v2 POST and print the JSON answer. The bearer comes from the
 * environment only — there is no flag that could leak it into argv. */
const runV2Post =
  <Extra extends object>(
    pathOf: (flags: Extra) => string,
    payloadOf: (flags: Extra) => Effect.Effect<JsonBody, Error | string, never>
  ): ((
    flags: Extra & { readonly runnerUrl: string }
  ) => Effect.Effect<void, Error | string, never>) =>
  (flags) =>
    Effect.gen(function* run() {
      const connection = yield* v2Connection(flags);
      let path: string;
      let payload: JsonBody;

      try {
        path = pathOf(flags);
        payload = yield* payloadOf(flags);
      } catch (error) {
        return yield* Effect.fail(
          error instanceof Error ? error : new Error(String(error))
        );
      }

      const data = yield* v2Post<unknown>(connection, path, payload);

      yield* print(JSON.stringify(data, null, 2));
    });

const list = Command.make(
  "list",
  {
    cursor: Flag.String("cursor").pipe(
      Flag.withDescription("Next page cursor (from the previous next_cursor)"),
      Flag.withDefault("")
    ),
    limit: Flag.String("limit").pipe(
      Flag.withDescription("Max projects per page (1-100, default 50)"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { cursor: string; limit: string }) => projectsPath(flags))
).pipe(Command.withDescription("List the projects this grant may see"));

const get = Command.make(
  "get",
  {
    id: Argument.String("project"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { id: string }) => projectPath(flags.id))
).pipe(Command.withDescription("One project by id"));

const deployStatus = Command.make(
  "deploy-status",
  {
    deployment: Argument.String("deployment"),
    project: Argument.String("project"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { deployment: string; project: string }) =>
    deploymentPath(flags.project, flags.deployment)
  )
).pipe(
  Command.withDescription("One target deployment attempt's persisted status")
);

const deployLog = Command.make(
  "deploy-log",
  {
    deployment: Argument.String("deployment"),
    project: Argument.String("project"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { deployment: string; project: string }) =>
    deploymentLogPath(flags.project, flags.deployment)
  )
).pipe(Command.withDescription("One target deployment attempt's outcome line"));

const deploy = Command.make(
  "deploy",
  {
    sha: Argument.String("sha"),
    project: Argument.String("project"),
    idempotencyKey: Flag.String("idempotency-key").pipe(
      Flag.withDescription(
        "Idempotency key: retrying with the same key returns the same attempt"
      ),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Post(
    (flags: { project: string }) => deployTriggerPath(flags.project),
    (
      flags: Readonly<{
        project: string;
        sha: string;
        idempotencyKey: string;
      }>
    ) =>
      Effect.gen(function* build() {
        yield* requireProject(flags.project);
        const sha = flags.sha.trim();

        if (sha === "") {
          return yield* Effect.fail("sha required: positional <sha>");
        }

        const payload = { sha } satisfies JsonBody;

        if (flags.idempotencyKey !== "") {
          return { ...payload, idempotencyKey: flags.idempotencyKey };
        }

        return payload;
      })
  )
).pipe(
  Command.withDescription(
    "Queue one production deployment attempt for a pinned SHA"
  )
);

const rollback = Command.make(
  "rollback",
  {
    sha: Argument.String("sha"),
    project: Argument.String("project"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Post(
    (flags: { project: string }) => rollbackPath(flags.project),
    (
      flags: Readonly<{
        project: string;
        sha: string;
      }>
    ) =>
      Effect.gen(function* build() {
        yield* requireProject(flags.project);
        const sha = flags.sha.trim();

        if (sha === "") {
          return yield* Effect.fail("sha required: positional <sha>");
        }

        return { sha };
      })
  )
).pipe(
  Command.withDescription(
    "Roll the production target back to a SHA, pinning the rejected tip"
  )
);

const syncStatus = Command.make(
  "sync-status",
  {
    project: Argument.String("project"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { project: string }) => syncStatusPath(flags.project))
).pipe(
  Command.withDescription(
    "The GitHub observe loop status and production target pointers"
  )
);

export const project = Command.make("project").pipe(
  Command.withDescription(
    "V2 project reads, production deploy/rollback and sync status (grant bearer from NOITE_GRANT)"
  ),
  Command.withSubcommands([
    list,
    get,
    deployStatus,
    deployLog,
    deploy,
    rollback,
    syncStatus,
  ])
);
