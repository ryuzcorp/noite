import { Effect } from "effect";
import { describe, expect, test } from "vite-plus/test";

import {
  execAdmin,
  grantCreateOpArgs,
  grantListOpArgs,
  grantRevokeOpArgs,
  initOpArgs,
  parseScopeList,
  principalCreateOpArgs,
  recoverOpArgs,
  reissueOpArgs,
  resolveAdminDir,
  resolveRunnerBin,
} from "./farol-admin.js";
import type { ProcResult, RunProc } from "./proc.js";

describe("resolveAdminDir", () => {
  test("flag wins over the environment", () => {
    expect(resolveAdminDir("/tmp/run", { NOITE_ADMIN_DIR: "/env/run" })).toBe(
      "/tmp/run"
    );
  });

  test("falls back to NOITE_ADMIN_DIR then /data/run", () => {
    expect(resolveAdminDir("", { NOITE_ADMIN_DIR: "/env/run" })).toBe(
      "/env/run"
    );
    expect(resolveAdminDir("", {})).toBe("/data/run");
  });
});

describe("resolveRunnerBin", () => {
  test("flag wins over the environment", () => {
    expect(
      resolveRunnerBin("/opt/noite-runner", {
        NOITE_RUNNER_BIN: "/env/noite-runner",
      })
    ).toBe("/opt/noite-runner");
  });

  test("falls back to NOITE_RUNNER_BIN then PATH lookup", () => {
    expect(
      resolveRunnerBin("", { NOITE_RUNNER_BIN: "/env/noite-runner" })
    ).toBe("/env/noite-runner");
    expect(resolveRunnerBin("", {})).toBe("noite-runner");
  });
});

describe("parseScopeList", () => {
  test("splits commas and drops empties", () => {
    expect(parseScopeList("project:read, project:deploy ,,")).toEqual([
      "project:read",
      "project:deploy",
    ]);
  });
});

describe("initOpArgs", () => {
  test("init is operator-only: display passes through, no kind", () => {
    expect(initOpArgs({ display: "" })).toEqual(["init"]);
    expect(initOpArgs({ display: "ops" })).toEqual([
      "init",
      "--display",
      "ops",
    ]);
  });
});

describe("principalCreateOpArgs", () => {
  test("passes kind and display through, omitting an empty kind", () => {
    expect(principalCreateOpArgs({ display: "", kind: "" })).toEqual([
      "principal",
      "create",
    ]);
    expect(principalCreateOpArgs({ display: "", kind: "ci" })).toEqual([
      "principal",
      "create",
      "--kind",
      "ci",
    ]);
    expect(principalCreateOpArgs({ display: "bot", kind: "agent" })).toEqual([
      "principal",
      "create",
      "--kind",
      "agent",
      "--display",
      "bot",
    ]);
  });

  test("rejects an unknown kind", () => {
    expect(() => principalCreateOpArgs({ display: "", kind: "root" })).toThrow(
      "--kind is one of operator|ci|agent|service"
    );
  });

  test("creates the service principal Outer runs as", () => {
    expect(
      principalCreateOpArgs({ display: "outer", kind: "service" })
    ).toEqual([
      "principal",
      "create",
      "--kind",
      "service",
      "--display",
      "outer",
    ]);
  });
});

describe("recoverOpArgs", () => {
  test("passes principal and display only when set", () => {
    expect(recoverOpArgs({ display: "", principal: "" })).toEqual(["recover"]);
    expect(recoverOpArgs({ display: "ops", principal: "p1" })).toEqual([
      "recover",
      "--principal",
      "p1",
      "--display",
      "ops",
    ]);
  });
});

describe("grantCreateOpArgs", () => {
  test("builds an explicit instance grant", () => {
    expect(
      grantCreateOpArgs({
        instance: true,
        label: "",
        principal: "p1",
        project: "",
        scope: "instance:admin",
        target: "",
        ttlSecs: "",
      })
    ).toEqual([
      "grant",
      "create",
      "--principal",
      "p1",
      "--scope",
      "instance:admin",
      "--instance",
    ]);
  });

  test("builds the service principal's instance grant", () => {
    expect(
      grantCreateOpArgs({
        instance: true,
        label: "outer",
        principal: "svc",
        project: "",
        scope:
          "instance:projects,instance:limits,instance:state,instance:domains,instance:usage,instance:grants,instance:audit",
        target: "",
        ttlSecs: "",
      })
    ).toEqual([
      "grant",
      "create",
      "--principal",
      "svc",
      "--scope",
      "instance:projects",
      "--scope",
      "instance:limits",
      "--scope",
      "instance:state",
      "--scope",
      "instance:domains",
      "--scope",
      "instance:usage",
      "--scope",
      "instance:grants",
      "--scope",
      "instance:audit",
      "--instance",
      "--label",
      "outer",
    ]);
  });

  test("splits comma scopes and carries resource, ttl and label", () => {
    expect(
      grantCreateOpArgs({
        instance: false,
        label: "ci",
        principal: "p1",
        project: "proj",
        scope: "project:read,project:preview",
        target: "t1",
        ttlSecs: "3600",
      })
    ).toEqual([
      "grant",
      "create",
      "--principal",
      "p1",
      "--scope",
      "project:read",
      "--scope",
      "project:preview",
      "--project",
      "proj",
      "--target",
      "t1",
      "--ttl-secs",
      "3600",
      "--label",
      "ci",
    ]);
  });

  test("refuses a missing principal, bad scope, dangling target and bad ttl", () => {
    const base = {
      instance: false,
      label: "",
      principal: "p1",
      project: "proj",
      scope: "project:read",
      target: "",
      ttlSecs: "",
    };

    expect(() => grantCreateOpArgs({ ...base, principal: "" })).toThrow(
      "grant create needs --principal"
    );
    expect(() => grantCreateOpArgs({ ...base, scope: "" })).toThrow(
      "at least one --scope is required"
    );
    expect(() => grantCreateOpArgs({ ...base, scope: "bogus" })).toThrow(
      "unknown scope `bogus`"
    );
    expect(() =>
      grantCreateOpArgs({ ...base, scope: "project:read,bogus", target: "" })
    ).toThrow("unknown scope `bogus`");
    expect(() =>
      grantCreateOpArgs({ ...base, project: "", target: "t1" })
    ).toThrow("--target needs --project");
    expect(() => grantCreateOpArgs({ ...base, ttlSecs: "0" })).toThrow(
      "--ttl-secs must be positive"
    );
    expect(() => grantCreateOpArgs({ ...base, ttlSecs: "soon" })).toThrow(
      "--ttl-secs must be positive"
    );
  });

  test("needs exactly one of --instance or --project", () => {
    const base = {
      instance: false,
      label: "",
      principal: "p1",
      project: "",
      scope: "project:read",
      target: "",
      ttlSecs: "",
    };

    expect(() => grantCreateOpArgs(base)).toThrow(
      "grant create needs --instance or --project <id>"
    );
    expect(() =>
      grantCreateOpArgs({ ...base, instance: true, project: "proj" })
    ).toThrow("--instance and --project are mutually exclusive");
    expect(() =>
      grantCreateOpArgs({ ...base, instance: true, target: "t1" })
    ).toThrow("--target needs --project");
  });
});

describe("grantListOpArgs", () => {
  test("omits the principal filter when empty", () => {
    expect(grantListOpArgs({ principal: "" })).toEqual(["grant", "list"]);
    expect(grantListOpArgs({ principal: "p1" })).toEqual([
      "grant",
      "list",
      "--principal",
      "p1",
    ]);
  });
});

describe("grantRevokeOpArgs", () => {
  test("needs a grant id", () => {
    expect(grantRevokeOpArgs({ id: "g1" })).toEqual(["grant", "revoke", "g1"]);
    expect(() => grantRevokeOpArgs({ id: "" })).toThrow(
      "grant revoke needs a grant id"
    );
  });
});

describe("reissueOpArgs", () => {
  test("takes no flags", () => {
    expect(reissueOpArgs()).toEqual(["reissue"]);
  });
});

/** One captured `noite-runner admin` invocation, for the no-shell tests. */
interface SeenAdminCall {
  readonly args: readonly string[];
  readonly command: string;
  readonly env?: NodeJS.ProcessEnv;
}

/** Mutable capture cell the stub writes into and the test reads. */
interface AdminCallCapture {
  current: SeenAdminCall | null;
}

const okResult = (stdout: string): ProcResult => ({
  code: 0,
  stderr: "",
  stdout,
});

const stubRun =
  (result: ProcResult, seen: AdminCallCapture): RunProc =>
  (command, args, _cwd?, env?) => {
    seen.current = { args, command, env };

    return Effect.succeed(result);
  };

describe("execAdmin", () => {
  test("execs without a shell and pins the socket dir in the environment", async () => {
    const seen: AdminCallCapture = { current: null };
    const run = stubRun(okResult('{"ok":true}'), seen);

    const out = await Effect.runPromise(
      execAdmin(
        ["grant", "list"],
        { adminDir: "/data/run", runnerBin: "noite-runner" },
        run,
        {}
      )
    );

    expect(out).toBe('{"ok":true}');
    expect(seen.current?.command).toBe("noite-runner");
    expect(seen.current?.args).toEqual(["admin", "grant", "list"]);
    expect(seen.current?.env?.NOITE_ADMIN_DIR).toBe("/data/run");
  });

  test("a non-zero exit rejects with the runner's stderr", async () => {
    const run = stubRun(
      { code: 1, stderr: "unknown or disabled principal `p9`", stdout: "" },
      { current: null }
    );

    const failure = await Effect.runPromise(
      execAdmin(
        ["grant", "create"],
        { adminDir: "", runnerBin: "" },
        run,
        {}
      ).pipe(Effect.flip)
    );

    expect(failure.message).toBe("unknown or disabled principal `p9`");
  });
});
