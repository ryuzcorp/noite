/** `noite sandbox {open,exec,ports,close}` — Farol project workspaces
 * (SPEC-V2 §8.2, §10) over the runner's public HTTP API.
 *
 * Opt-in, commit-bound container workspaces: open one at a pinned SHA,
 * run commands in it, expose revocable per-port grants, then close it.
 * Every call needs the exact `project:sandbox` scope (never implied by
 * `preview`, `replay`, or `deploy`); the instance policy and the project's
 * opt-in are server-side gates, so their failures arrive as 403s here.
 *
 * The grant bearer travels in exactly one place — the `Authorization`
 * header from `NOITE_GRANT` — and the runner URL resolves like every
 * other v2 command (`--runner-url` or `NOITE_RUNNER_URL`, https unless
 * loopback, no credentials/query/fragment, no redirects).
 *
 * There is no local validation of SHAs, images, or TTLs here beyond
 * shaping the request: the runner refuses bad inputs, and only the
 * runner knows the policy.
 */

import { Effect } from "effect";
import { Argument, Command, Flag } from "effect/cli";

import { print } from "./connect.js";
import { v2Connection, v2Delete, v2Get, v2Post } from "./farol-projects.js";
import type { JsonBody } from "./farol-projects.js";

/** `POST /api/v1/projects/{project_id}/sandboxes`. */
export const sandboxOpenPath = (project: string): string =>
  `/api/v1/projects/${encodeURIComponent(project)}/sandboxes`;

/** `GET /api/v1/projects/{project_id}/sandboxes/{sandbox_id}`. */
export const sandboxPath = (project: string, sandbox: string): string =>
  `${sandboxOpenPath(project)}/${encodeURIComponent(sandbox)}`;

/** `POST .../close`. */
export const sandboxClosePath = (project: string, sandbox: string): string =>
  `${sandboxPath(project, sandbox)}/close`;

/** `POST .../exec`. */
export const sandboxExecPath = (project: string, sandbox: string): string =>
  `${sandboxPath(project, sandbox)}/exec`;

/** `GET/POST .../execs/{exec_id}[/cancel]`. */
export const sandboxExecPollPath = (
  project: string,
  sandbox: string,
  exec: string
): string =>
  `${sandboxPath(project, sandbox)}/execs/${encodeURIComponent(exec)}`;

/** `POST/GET .../ports` and `DELETE .../ports/{port}`. */
export const sandboxPortsPath = (project: string, sandbox: string): string =>
  `${sandboxPath(project, sandbox)}/ports`;

/** `DELETE .../ports/{port}`. */
export const sandboxPortPath = (
  project: string,
  sandbox: string,
  port: string
): string =>
  `${sandboxPortsPath(project, sandbox)}/${encodeURIComponent(port)}`;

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

const open = Command.make(
  "open",
  {
    project: projectFlag,
    sha: Flag.String("sha").pipe(
      Flag.withDescription("Pinned commit SHA (40 or 64 hex, never a branch)"),
      Flag.withDefault("")
    ),
    image: Flag.String("image").pipe(
      Flag.withDescription("Digest-pinned image (name@sha256:<64 hex>)"),
      Flag.withDefault("")
    ),
    ttl: Flag.String("ttl").pipe(
      Flag.withDescription("Lifetime in seconds (default: instance TTL)"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Post(
    (flags: { project: string }) => sandboxOpenPath(flags.project),
    (
      flags: Readonly<{
        project: string;
        sha: string;
        image: string;
        ttl: string;
      }>
    ) =>
      Effect.gen(function* build() {
        yield* requireProject(flags.project);

        if (flags.sha === "") {
          return yield* Effect.fail("sha required: --sha <pinned-sha>");
        }

        if (flags.image === "") {
          return yield* Effect.fail(
            "image required: --image <name@sha256:...>"
          );
        }

        const payload: JsonBody = { sha: flags.sha, image: flags.image };

        if (flags.ttl !== "") {
          payload["ttlSeconds"] = flags.ttl;
        }

        return payload;
      })
  )
).pipe(
  Command.withDescription(
    "Open a commit-bound workspace (needs opt-in + grant)"
  )
);

const exec = Command.make(
  "exec",
  {
    sandbox: Argument.String("sandbox"),
    project: projectFlag,
    command: Flag.String("command").pipe(
      Flag.withDescription("Shell line to run in the workspace"),
      Flag.withDefault("")
    ),
    pty: Flag.Boolean("pty").pipe(
      Flag.withDescription("Stream output as a PTY session"),
      Flag.withDefault(false)
    ),
    poll: Flag.String("poll").pipe(
      Flag.withDescription("Poll this exec id instead of starting"),
      Flag.withDefault("")
    ),
    cancel: Flag.String("cancel").pipe(
      Flag.withDescription("Cancel this exec id instead of starting"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  (
    flags: Readonly<{
      sandbox: string;
      project: string;
      command: string;
      pty: boolean;
      poll: string;
      cancel: string;
      runnerUrl: string;
    }>
  ) =>
    Effect.gen(function* run() {
      const project = yield* requireProject(flags.project);
      const connection = yield* v2Connection(flags);

      if (flags.poll !== "") {
        const data = yield* v2Get<unknown>(
          connection,
          sandboxExecPollPath(project, flags.sandbox, flags.poll)
        );

        yield* print(JSON.stringify(data, null, 2));

        return;
      }

      if (flags.cancel !== "") {
        const data = yield* v2Post<unknown>(
          connection,
          `${sandboxExecPollPath(project, flags.sandbox, flags.cancel)}/cancel`,
          {}
        );

        yield* print(JSON.stringify(data, null, 2));

        return;
      }

      if (flags.command === "") {
        return yield* Effect.fail(
          "command required: --command <shell line> (or --poll/--cancel <exec-id>)"
        );
      }

      const payload: JsonBody = { command: flags.command };

      if (flags.pty) {
        payload["pty"] = "true";
      }

      const data = yield* v2Post<unknown>(
        connection,
        sandboxExecPath(project, flags.sandbox),
        payload
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(Command.withDescription("Run a command, poll output, or cancel a run"));

const ports = Command.make(
  "ports",
  {
    sandbox: Argument.String("sandbox"),
    project: projectFlag,
    grant: Flag.String("grant").pipe(
      Flag.withDescription("Forward this port with a fresh bearer grant"),
      Flag.withDefault("")
    ),
    ttl: Flag.String("ttl").pipe(
      Flag.withDescription("Port grant lifetime in seconds"),
      Flag.withDefault("")
    ),
    list: Flag.Boolean("list").pipe(
      Flag.withDescription("List port grants (digests only, never bearers)"),
      Flag.withDefault(false)
    ),
    revoke: Flag.String("revoke").pipe(
      Flag.withDescription("Revoke this port's grant immediately"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  (
    flags: Readonly<{
      sandbox: string;
      project: string;
      grant: string;
      ttl: string;
      list: boolean;
      revoke: string;
      runnerUrl: string;
    }>
  ) =>
    Effect.gen(function* run() {
      const project = yield* requireProject(flags.project);
      const connection = yield* v2Connection(flags);

      if (flags.list) {
        const data = yield* v2Get<unknown>(
          connection,
          sandboxPortsPath(project, flags.sandbox)
        );

        yield* print(JSON.stringify(data, null, 2));

        return;
      }

      if (flags.revoke !== "") {
        const data = yield* v2Delete<unknown>(
          connection,
          sandboxPortPath(project, flags.sandbox, flags.revoke)
        );

        yield* print(JSON.stringify(data, null, 2));

        return;
      }

      if (flags.grant === "") {
        return yield* Effect.fail(
          "port required: --grant <port> (or --list, or --revoke <port>)"
        );
      }

      const payload: JsonBody = { port: flags.grant };

      if (flags.ttl !== "") {
        payload["ttlSeconds"] = flags.ttl;
      }

      const data = yield* v2Post<unknown>(
        connection,
        sandboxPortsPath(project, flags.sandbox),
        payload
      );

      yield* print(JSON.stringify(data, null, 2));
    })
).pipe(
  Command.withDescription("Grant, list, or revoke forwarded-port bearers")
);

const close = Command.make(
  "close",
  {
    sandbox: Argument.String("sandbox"),
    project: projectFlag,
    reason: Flag.String("reason").pipe(
      Flag.withDescription("Close reason (recorded on the row)"),
      Flag.withDefault("")
    ),
    runnerUrl: runnerUrlFlag,
  },
  runV2Post(
    (flags: { project: string; sandbox: string; reason: string }) =>
      sandboxClosePath(flags.project, flags.sandbox),
    (flags: Readonly<{ project: string; reason: string }>) =>
      Effect.gen(function* build() {
        yield* requireProject(flags.project);

        const payload: JsonBody = {};

        if (flags.reason !== "") {
          payload["reason"] = flags.reason;
        }

        return payload;
      })
  )
).pipe(Command.withDescription("Close a workspace and free its capacity"));

export const sandbox = Command.make("sandbox").pipe(
  Command.withDescription(
    "Opt-in commit-bound workspaces (grant bearer from NOITE_GRANT)"
  ),
  Command.withSubcommands([open, exec, ports, close])
);
