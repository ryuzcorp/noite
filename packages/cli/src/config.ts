/** Shared resolution for the git-push deploy's connection flags: the app slug,
 * the grant bearer and the public git base. Each flag falls back to its
 * environment variable, exactly as the reference documents them.
 *
 * Connection resolution is one pure function (`resolveConnection`) over one
 * closed result type:
 *
 * ```mermaid
 * stateDiagram-v2
 *   [*] --> Checking: flags + env + GITHUB_REPOSITORY
 *   Checking --> Refused: MissingSlug | MissingKey | MalformedBase
 *   Checking --> Resolved: slug + token + git base
 * ```
 *
 * Farol-native commands (`project`, `sandbox`, `replay`, `ci`, `grant`) do
 * not use this: they resolve `--runner-url`/`NOITE_RUNNER_URL` plus the
 * `NOITE_GRANT` bearer through `v2Connection` in `farol-projects.ts`. */
import { Data, Effect } from "effect";

/** Lowercase slug-safe. Mirrors the server's naming rule loosely; the
 * runner is the final arbiter (unknown slugs 404 at auth). */
export const sanitizeSlug = (raw: string): string =>
  raw
    .toLowerCase()
    .replaceAll(/[^a-z0-9-]+/gu, "-")
    .replaceAll(/^-+|-+$/gu, "")
    .slice(0, 63);

/** The app slug: `--slug`, then `NOITE_SLUG`, then the Actions repo name. */
export const resolveSlug = (
  flag: string,
  repo: string | null,
  env: NodeJS.ProcessEnv = process.env
): string => {
  const direct = sanitizeSlug(flag === "" ? (env.NOITE_SLUG ?? "") : flag);

  if (direct !== "") {
    return direct;
  }

  if (repo === null) {
    return "";
  }

  return sanitizeSlug(repo.split("/")[1] ?? "");
};

/** Everything the git-push deploy needs, resolved and validated. */
export interface Connection {
  readonly gitBase: string;
  readonly slug: string;
  readonly token: string;
}

/** Why a connection could not be resolved. The CLI prints these through
 * `connectionErrorMessage`, which keeps the wording stable. */
export type ConnectionError = Data.TaggedEnum<{
  MalformedBase: { readonly gitBase: string };
  MissingKey: Record<never, never>;
  MissingSlug: Record<never, never>;
}>;

const { MalformedBase, MissingKey, MissingSlug } =
  Data.taggedEnum<ConnectionError>();

/** Exactly one message per refusal: the user-facing string every command has
 * always printed. */
export const connectionErrorMessage = (error: ConnectionError): string => {
  switch (error._tag) {
    case "MalformedBase": {
      return `git base URL is malformed: ${error.gitBase}`;
    }

    case "MissingKey": {
      return "grant required: --token, NOITE_API_KEY or NOITE_GIT_TOKEN (a grant carrying project:deploy)";
    }

    case "MissingSlug": {
      return "slug required: --slug, NOITE_SLUG, or GITHUB_REPOSITORY";
    }

    default: {
      const unhandled: never = error;

      return unhandled;
    }
  }
};

/** The resolved-or-refused outcome of one connection attempt. */
export type Resolution = Data.TaggedEnum<{
  Refused: { readonly error: ConnectionError };
  Resolved: { readonly connection: Connection };
}>;

const { Refused, Resolved } = Data.taggedEnum<Resolution>();

/** Resolve every flag in one place: slug, then token, then the git base.
 * Order is the refusal precedence the CLI documents. */
export const resolveConnection = (
  flags: {
    readonly slug: string;
    readonly token: string;
    readonly url: string;
  },
  repo: string | null,
  env: NodeJS.ProcessEnv = process.env
): Resolution => {
  const slug = resolveSlug(flags.slug, repo, env);

  if (slug === "") {
    return Refused({ error: MissingSlug() });
  }

  const token =
    flags.token === ""
      ? (env.NOITE_API_KEY ?? env.NOITE_GIT_TOKEN ?? "")
      : flags.token;

  if (token === "") {
    return Refused({ error: MissingKey() });
  }

  const gitBase = (
    flags.url === ""
      ? (env.GIT_PUBLIC_BASE ??
        env.NOITE_BASE ??
        "http://git.noite.localhost:9080")
      : flags.url
  ).replace(/\/+$/u, "");

  if (!URL.canParse(gitBase)) {
    return Refused({
      error: MalformedBase({ gitBase }),
    });
  }

  return Resolved({
    connection: { gitBase, slug, token },
  });
};

/** Resolve the connection flags, or fail with the message the user needs. */
export const connection = (
  flags: {
    readonly slug: string;
    readonly token: string;
    readonly url: string;
  },
  repo: string | null
): Effect.Effect<Connection, string, never> =>
  Effect.gen(function* run() {
    const resolution = resolveConnection(flags, repo);

    if (resolution._tag === "Refused") {
      return yield* Effect.fail(connectionErrorMessage(resolution.error));
    }

    return resolution.connection;
  });
