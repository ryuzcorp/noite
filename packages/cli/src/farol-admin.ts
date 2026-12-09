/** `noite init`, `noite admin recover` and `noite grant ...` — the 0.3
 * front door over the runner's local admin socket (SPEC-V2 §4.2, §10).
 *
 * Every command here shells out to `noite-runner admin ...` with no shell and
 * no interpolation (`spawnSync` without a shell, via `proc.ts`), talking to
 * `<admin-dir>/admin.sock` (`NOITE_ADMIN_DIR`, default `/data/run`). The
 * socket is uid-gated 0600, so no bearer is needed and none is accepted: the
 * grant token the runner prints on success goes straight to stdout, never
 * through argv, env dumps or logs.
 *
 * Container installs have no local `noite-runner` binary and no shared
 * socket: run the same verb inside the runner container instead, e.g.
 * `docker compose exec noite noite-runner admin init`. */

import { Effect } from "effect";
import { Argument, Command, Flag } from "effect/cli";

import { print } from "./connect.js";
import { runProc } from "./proc.js";
import type { RunProc } from "./proc.js";

/** Where the runner listens: `<dir>/admin.sock`. Matches the runner's own
 * default (`NOITE_ADMIN_DIR`, `/data/run` in `apps/runner/src/main.rs`). */
export const DEFAULT_ADMIN_DIR = "/data/run";

/** The binary every command here execs, unless `NOITE_RUNNER_BIN` (or
 * `--runner-bin`) names another. */
export const DEFAULT_RUNNER_BIN = "noite-runner";

/** The runner's closed scope vocabulary (`Scope::ALL`). The runner stays the
 * final arbiter; this list only rejects typos before a socket round-trip. */
export const GRANT_SCOPES: readonly string[] = [
  "project:read",
  "project:preview",
  "project:replay",
  "project:deploy",
  "project:data:read",
  "project:data:write",
  "project:sandbox",
  "instance:admin",
  "instance:projects",
  "instance:limits",
  "instance:state",
  "instance:domains",
  "instance:usage",
  "instance:grants",
  "instance:audit",
];

/** `--admin-dir`, then `NOITE_ADMIN_DIR`, then the runner's default. */
export const resolveAdminDir = (
  flag: string,
  env: NodeJS.ProcessEnv = process.env
): string => (flag === "" ? (env.NOITE_ADMIN_DIR ?? DEFAULT_ADMIN_DIR) : flag);

/** `--runner-bin`, then `NOITE_RUNNER_BIN`, then `noite-runner` on `PATH`. */
export const resolveRunnerBin = (
  flag: string,
  env: NodeJS.ProcessEnv = process.env
): string =>
  flag === "" ? (env.NOITE_RUNNER_BIN ?? DEFAULT_RUNNER_BIN) : flag;

/** Split one `--scope` value the way the runner does: commas separate,
 * whitespace is ignored, empties are dropped. */
export const parseScopeList = (raw: string): string[] =>
  raw
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");

const checkScopes = (scopes: readonly string[]): void => {
  if (scopes.length === 0) {
    throw new Error(
      `at least one --scope is required (one of: ${GRANT_SCOPES.join(", ")})`
    );
  }

  for (const scope of scopes) {
    if (!GRANT_SCOPES.includes(scope)) {
      throw new Error(
        `unknown scope \`${scope}\` (one of: ${GRANT_SCOPES.join(", ")})`
      );
    }
  }
};

/** `admin init` argv after the binary. `display` falls back to the runner's
 * own default when empty. Init is operator-only: other kinds come from
 * `admin principal create`. */
export const initOpArgs = (flags: { readonly display: string }): string[] => {
  const args = ["init"];

  if (flags.display !== "") {
    args.push("--display", flags.display);
  }

  return args;
};

/** `admin principal create` argv after the binary. `kind` is one of the
 * runner's four principal kinds when given; the runner defaults it when
 * omitted. */
export const principalCreateOpArgs = (flags: {
  readonly display: string;
  readonly kind: string;
}): string[] => {
  if (
    flags.kind !== "" &&
    !["operator", "ci", "agent", "service"].includes(flags.kind)
  ) {
    throw new Error("--kind is one of operator|ci|agent|service");
  }

  const args = ["principal", "create"];

  if (flags.kind !== "") {
    args.push("--kind", flags.kind);
  }

  if (flags.display !== "") {
    args.push("--display", flags.display);
  }

  return args;
};

/** `admin recover` argv after the binary. */
export const recoverOpArgs = (flags: {
  readonly display: string;
  readonly principal: string;
}): string[] => {
  const args = ["recover"];

  if (flags.principal !== "") {
    args.push("--principal", flags.principal);
  }

  if (flags.display !== "") {
    args.push("--display", flags.display);
  }

  return args;
};

/** `admin reissue` argv after the binary. Takes no flags: it revokes sealed
 * rows that no longer open under the instance master key and reports what
 * it revoked. Fails closed without the key. */
export const reissueOpArgs = (): string[] => ["reissue"];

/** `admin grant create` argv after the binary. The scope selector is
 * explicit: exactly one of `--instance` or `--project` (mutually exclusive),
 * so an omitted selector can never mint an instance-wide grant by accident.
 * `--target` needs `--project`; `--ttl-secs` must be a positive integer. */
export const grantCreateOpArgs = (flags: {
  readonly instance: boolean;
  readonly label: string;
  readonly principal: string;
  readonly project: string;
  readonly scope: string;
  readonly target: string;
  readonly ttlSecs: string;
}): string[] => {
  if (flags.principal === "") {
    throw new Error("grant create needs --principal");
  }

  const scopes = parseScopeList(flags.scope);

  checkScopes(scopes);

  const hasProject = flags.project !== "";

  if (flags.instance && hasProject) {
    throw new Error("--instance and --project are mutually exclusive");
  }

  if (!hasProject && flags.target !== "") {
    throw new Error("--target needs --project");
  }

  if (!flags.instance && !hasProject) {
    throw new Error("grant create needs --instance or --project <id>");
  }

  let ttl: number | null = null;

  if (flags.ttlSecs !== "") {
    ttl = Number(flags.ttlSecs);

    if (!Number.isInteger(ttl) || ttl <= 0) {
      throw new Error("--ttl-secs must be positive");
    }
  }

  const args = ["grant", "create", "--principal", flags.principal];

  for (const scope of scopes) {
    args.push("--scope", scope);
  }

  if (flags.instance) {
    args.push("--instance");
  }

  if (hasProject) {
    args.push("--project", flags.project);
  }

  if (flags.target !== "") {
    args.push("--target", flags.target);
  }

  if (ttl !== null) {
    args.push("--ttl-secs", String(ttl));
  }

  if (flags.label !== "") {
    args.push("--label", flags.label);
  }

  return args;
};

/** `admin grant list` argv after the binary. */
export const grantListOpArgs = (flags: {
  readonly principal: string;
}): string[] =>
  flags.principal === ""
    ? ["grant", "list"]
    : ["grant", "list", "--principal", flags.principal];

/** `admin grant revoke` argv after the binary. */
export const grantRevokeOpArgs = (flags: { readonly id: string }): string[] => {
  if (flags.id === "") {
    throw new Error("grant revoke needs a grant id");
  }

  return ["grant", "revoke", flags.id];
};

/** Run one admin op through the local binary (shell-free, no HTTP): the
 * socket dir travels in `NOITE_ADMIN_DIR`, never on argv. Resolves to the
 * runner's stdout (the JSON result, including any fresh bearer); a non-zero
 * exit rejects with the runner's own stderr. */
export const execAdmin = (
  opArgs: readonly string[],
  flags: { readonly adminDir: string; readonly runnerBin: string },
  run: RunProc = runProc,
  env: NodeJS.ProcessEnv = process.env
): Effect.Effect<string, Error> =>
  Effect.gen(function* runAdmin() {
    const dir = resolveAdminDir(flags.adminDir, env);
    const bin = resolveRunnerBin(flags.runnerBin, env);

    const result = yield* run(bin, ["admin", ...opArgs], undefined, {
      NOITE_ADMIN_DIR: dir,
    });

    if (result.code !== 0) {
      return yield* Effect.fail(
        new Error(
          result.stderr === ""
            ? `${bin} admin failed (exit ${result.code})`
            : result.stderr
        )
      );
    }

    return result.stdout;
  });

const adminDirFlag = Flag.String("admin-dir").pipe(
  Flag.withDescription(
    `Admin dir holding admin.sock (default: NOITE_ADMIN_DIR or ${DEFAULT_ADMIN_DIR})`
  ),
  Flag.withDefault("")
);

const runnerBinFlag = Flag.String("runner-bin").pipe(
  Flag.withDescription(
    `noite-runner binary (default: NOITE_RUNNER_BIN or ${DEFAULT_RUNNER_BIN}; container installs use \`docker compose exec noite noite-runner admin ...\` instead)`
  ),
  Flag.withDefault("")
);

const localFlags = {
  adminDir: adminDirFlag,
  runnerBin: runnerBinFlag,
};

const runLocal =
  <Flags extends { readonly adminDir: string; readonly runnerBin: string }>(
    opArgs: (flags: Flags) => string[]
  ): ((flags: Flags) => Effect.Effect<void, Error, never>) =>
  (flags) =>
    Effect.gen(function* run() {
      const out = yield* execAdmin(opArgs(flags), flags);

      if (out !== "") {
        yield* print(out);
      }
    });

export const init = Command.make(
  "init",
  {
    ...localFlags,
    display: Flag.String("display").pipe(
      Flag.withDescription("Operator display name (default: operator)"),
      Flag.withDefault("")
    ),
  },
  runLocal((flags) => initOpArgs(flags))
).pipe(
  Command.withDescription(
    "Bootstrap instance identity over the local admin socket (container installs: `docker compose exec noite noite-runner admin init`)"
  )
);

const recover = Command.make(
  "recover",
  {
    ...localFlags,
    display: Flag.String("display").pipe(
      Flag.withDescription("Display name for the recovery principal"),
      Flag.withDefault("")
    ),
    principal: Flag.String("principal").pipe(
      Flag.withDescription(
        "Existing principal to mint for (default: a fresh recovery operator)"
      ),
      Flag.withDefault("")
    ),
  },
  runLocal((flags) => recoverOpArgs(flags))
).pipe(
  Command.withDescription(
    "Break-glass recovery over the local admin socket (container installs: `docker compose exec noite noite-runner admin recover`)"
  )
);

const reissue = Command.make(
  "reissue",
  {
    ...localFlags,
  },
  runLocal(() => reissueOpArgs())
).pipe(
  Command.withDescription(
    "Revoke sealed rows that no longer open under the instance master key (fail-closed without it)"
  )
);

const principalCreate = Command.make(
  "create",
  {
    ...localFlags,
    display: Flag.String("display").pipe(
      Flag.withDescription("Human display name for the principal"),
      Flag.withDefault("")
    ),
    kind: Flag.String("kind").pipe(
      Flag.withDescription("Principal kind: operator, ci, agent or service"),
      Flag.withDefault("")
    ),
  },
  (flags) =>
    Effect.gen(function* run() {
      let args: string[];

      try {
        args = principalCreateOpArgs(flags);
      } catch (error) {
        return yield* Effect.fail(
          error instanceof Error ? error : new Error(String(error))
        );
      }

      const out = yield* execAdmin(args, flags);

      if (out !== "") {
        yield* print(out);
      }
    })
).pipe(
  Command.withDescription("Create a principal (mint grants for it separately)")
);

const principal = Command.make("principal").pipe(
  Command.withDescription(
    "Principals: runner-owned identity for operators, CI keys and agents"
  ),
  Command.withSubcommands([principalCreate])
);

export const admin = Command.make("admin").pipe(
  Command.withDescription(
    "Local runner administration over the Unix admin socket (no HTTP, no bearer)"
  ),
  Command.withSubcommands([recover, principal, reissue])
);

const grantCreate = Command.make(
  "create",
  {
    ...localFlags,
    instance: Flag.Boolean("instance").pipe(
      Flag.withDescription(
        "Scope the grant to the whole instance (mutually exclusive with --project)"
      ),
      Flag.withDefault(false)
    ),
    label: Flag.String("label").pipe(
      Flag.withDescription("Human label stored on the grant"),
      Flag.withDefault("")
    ),
    principal: Flag.String("principal").pipe(
      Flag.withDescription("Principal id to mint the grant for"),
      Flag.withDefault("")
    ),
    project: Flag.String("project").pipe(
      Flag.withDescription(
        "Scope the grant to one project id (mutually exclusive with --instance)"
      ),
      Flag.withDefault("")
    ),
    scope: Flag.String("scope").pipe(
      Flag.withDescription(
        `Comma-separated scopes (one of: ${GRANT_SCOPES.join(", ")})`
      ),
      Flag.withDefault("")
    ),
    target: Flag.String("target").pipe(
      Flag.withDescription(
        "Scope the grant to one target id (needs --project)"
      ),
      Flag.withDefault("")
    ),
    ttlSecs: Flag.String("ttl-secs").pipe(
      Flag.withDescription("Grant lifetime in seconds (default: no expiry)"),
      Flag.withDefault("")
    ),
  },
  (flags) =>
    Effect.gen(function* run() {
      let args: string[];

      try {
        args = grantCreateOpArgs(flags);
      } catch (error) {
        return yield* Effect.fail(
          error instanceof Error ? error : new Error(String(error))
        );
      }

      const out = yield* execAdmin(args, flags);

      if (out !== "") {
        yield* print(out);
      }
    })
).pipe(
  Command.withDescription("Mint a scoped grant (bearer prints to stdout)")
);

const grantList = Command.make(
  "list",
  {
    ...localFlags,
    principal: Flag.String("principal").pipe(
      Flag.withDescription("Only grants of this principal"),
      Flag.withDefault("")
    ),
  },
  runLocal((flags) => grantListOpArgs(flags))
).pipe(Command.withDescription("List grants (never prints bearers)"));

const grantRevoke = Command.make(
  "revoke",
  {
    ...localFlags,
    id: Argument.String("grant"),
  },
  (flags) =>
    Effect.gen(function* run() {
      let args: string[];

      try {
        args = grantRevokeOpArgs(flags);
      } catch (error) {
        return yield* Effect.fail(
          error instanceof Error ? error : new Error(String(error))
        );
      }

      const out = yield* execAdmin(args, flags);

      if (out !== "") {
        yield* print(out);
      }
    })
).pipe(
  Command.withDescription("Revoke a grant by id (takes effect immediately)")
);

export const grant = Command.make("grant").pipe(
  Command.withDescription(
    "Scoped grants over the local admin socket (container installs: `docker compose exec noite noite-runner admin grant ...`)"
  ),
  Command.withSubcommands([grantCreate, grantList, grantRevoke])
);
