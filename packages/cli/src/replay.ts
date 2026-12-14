/** `noite replay ...` and `noite fixture ...` — Replay v1 enqueue, reads and
 * fixture authoring (SPEC-V2 §7, §10) over the runner's public HTTP API.
 *
 * The grant bearer travels in exactly one place: the `Authorization` header,
 * read from `NOITE_GRANT` only (no legacy aliases). There is deliberately no
 * `--grant` flag, so a bearer can never leak through argv, shell history or
 * process listings; the runner URL is not secret: `--runner-url` or
 * `NOITE_RUNNER_URL`. It must be https — plain http is refused unless it is
 * exactly loopback — and must carry no credentials, query or fragment.
 * Redirects are never followed, so the bearer cannot leak onto another
 * origin.
 *
 * Only routes the runner already serves are wired (`POST /api/v1/replays`,
 * `GET /api/v1/replays/{id}[/diff]`, `GET /api/v1/projects/{id}/d1/schema`); there
 * is no local scenario validation here, the runner refuses bad inputs. */

import { readFile } from "node:fs/promises";

import { Effect } from "effect";
import { Argument, Command, Flag } from "effect/cli";

import { print } from "./connect.js";
import { runV2Get, v2Connection, v2Post } from "./farol-projects.js";
import type { JsonBody } from "./farol-projects.js";

/** `POST /api/v1/replays`. */
export const replayRunPath = (): string => "/api/v1/replays";

/** `GET /api/v1/replays/{replay_id}`. */
export const replayPath = (id: string): string =>
  `/api/v1/replays/${encodeURIComponent(id)}`;

/** `GET /api/v1/replays/{replay_id}/diff`. */
export const replayDiffPath = (id: string): string => `${replayPath(id)}/diff`;

/** `GET /api/v1/replays/{replay_id}/display` — v2.1 display document. */
export const replayDisplayPath = (id: string): string =>
  `${replayPath(id)}/display`;

/** `GET /api/v1/projects/{project_id}/d1/schema`. */
export const schemaDumpPath = (project: string, database: string): string => {
  const base = `/api/v1/projects/${encodeURIComponent(project)}/d1/schema`;

  if (database === "") {
    return base;
  }

  return `${base}?database=${encodeURIComponent(database)}`;
};

/** Split one `KEY=value` pair; `=` inside the value is kept. */
export const splitPair = (pair: string, flag: string): [string, string] => {
  const at = pair.indexOf("=");

  if (at <= 0) {
    throw new Error(`${flag} must be KEY=value, got ${JSON.stringify(pair)}`);
  }

  const key = pair.slice(0, at);
  const value = pair.slice(at + 1);

  if (value === "") {
    throw new Error(`${flag} must be KEY=value, got ${JSON.stringify(pair)}`);
  }

  return [key, value];
};

/** Parse comma-separated `KEY=value` items into one object. Later items win;
 * empty items parse to `{}`. */
export const parsePairs = (items: readonly string[], flag: string) => {
  const out: Record<string, string> = {};

  for (const item of items) {
    for (const piece of item.split(",")) {
      const trimmed = piece.trim();

      if (trimmed === "") {
        continue;
      }

      const [key, value] = splitPair(trimmed, flag);
      out[key] = value;
    }
  }

  return out;
};

/** Parse comma-separated `BINDING=path` items into binding/path pairs. */
export const parseFixtureRefs = (items: readonly string[]) => {
  const out: [string, string][] = [];

  for (const item of items) {
    for (const piece of item.split(",")) {
      const trimmed = piece.trim();

      if (trimmed === "") {
        continue;
      }

      out.push(splitPair(trimmed, "--fixture"));
    }
  }

  return out;
};

/** Read one UTF-8 file for the request body. */
const readTextFile = (
  path: string,
  what: string
): Effect.Effect<string, Error, never> =>
  Effect.tryPromise({
    try: () => readFile(path, "utf-8"),
    catch: (cause) =>
      new Error(
        `cannot read ${what} ${JSON.stringify(path)}: ${
          cause instanceof Error ? cause.message : String(cause)
        }`
      ),
  });

const runnerUrlFlag = Flag.String("runner-url").pipe(
  Flag.withDescription("Runner origin (default: NOITE_RUNNER_URL)"),
  Flag.withDefault("")
);

const projectFlag = Flag.String("project").pipe(
  Flag.withDescription("Project id"),
  Flag.withDefault("")
);

const requireProject = (
  project: string
): Effect.Effect<string, string, never> =>
  project === ""
    ? Effect.fail("project required: --project <id>")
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

const run = Command.make(
  "run",
  {
    base: Argument.String("base"),
    head: Argument.String("head"),
    project: projectFlag,
    scenarioFile: Flag.String("scenario-file").pipe(
      Flag.withDescription("Path to noite.replay.yaml (or inline JSON twin)"),
      Flag.withDefault("")
    ),
    fixture: Flag.String("fixture").pipe(
      Flag.withDescription(
        "Fixture seed: BINDING=path to seed SQL (repeatable, comma-separated)"
      ),
      Flag.withDefault("")
    ),
    env: Flag.String("env").pipe(
      Flag.withDescription(
        "Synthetic env: KEY=value (repeatable, comma-separated)"
      ),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Post(
    () => replayRunPath(),
    (
      flags: Readonly<{
        base: string;
        head: string;
        project: string;
        scenarioFile: string;
        fixture: string;
        env: string;
      }>
    ) =>
      Effect.gen(function* build() {
        const project = yield* requireProject(flags.project);

        if (flags.scenarioFile === "") {
          return yield* Effect.fail(
            "scenario required: --scenario-file <path to noite.replay.yaml>"
          );
        }

        const scenario = yield* readTextFile(
          flags.scenarioFile,
          "scenario file"
        );

        const refs = parseFixtureRefs(
          flags.fixture === "" ? [] : [flags.fixture]
        );

        const fixtures: Record<string, string> = {};

        for (const [binding, path] of refs) {
          fixtures[binding] = yield* readTextFile(path, `fixture ${binding}`);
        }

        return {
          projectId: project,
          baseSha: flags.base,
          headSha: flags.head,
          scenario,
          fixtures,
          env: parsePairs(flags.env === "" ? [] : [flags.env], "--env"),
        };
      })
  )
).pipe(Command.withDescription("Queue a Replay comparison of two pinned SHAs"));

const status = Command.make(
  "status",
  {
    replay: Argument.String("replay"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { replay: string }) => replayPath(flags.replay))
).pipe(Command.withDescription("One Replay run's lifecycle and pins"));

const diff = Command.make(
  "diff",
  {
    replay: Argument.String("replay"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { replay: string }) => replayDiffPath(flags.replay))
).pipe(Command.withDescription("One Replay run's redacted semantic diff"));

const dumpSchema = Command.make(
  "dump-schema",
  {
    project: projectFlag,
    database: Flag.String("database").pipe(
      Flag.withDescription("D1 binding name (default: DB)"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { project: string; database: string }) => {
    if (flags.project === "") {
      throw new Error("project required: --project <id>");
    }

    return schemaDumpPath(flags.project, flags.database);
  })
).pipe(
  Command.withDescription(
    "Export a project's live D1 schema (DDL plus migrations, zero rows)"
  )
);

const display = Command.make(
  "display",
  {
    replay: Argument.String("replay"),
    runnerUrl: runnerUrlFlag,
  },
  runV2Get((flags: { replay: string }) => replayDisplayPath(flags.replay))
).pipe(
  Command.withDescription(
    "One Replay run's v2.1 display: banners, stubs, side-effect diffs"
  )
);

export const replay = Command.make("replay").pipe(
  Command.withDescription(
    "Queue and read Replay comparisons (grant bearer from NOITE_GRANT)"
  ),
  Command.withSubcommands([run, status, diff, display])
);

export const fixture = Command.make("fixture").pipe(
  Command.withDescription(
    "Replay fixture authoring helpers (grant bearer from NOITE_GRANT)"
  ),
  Command.withSubcommands([dumpSchema])
);
