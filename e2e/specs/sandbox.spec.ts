import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import {
  createApp,
  deleteApp,
  findAppId,
  grantToken,
  pushAppDir,
  runnerApi,
  waitForDeploy,
} from "./helpers";

const SANDBOX_SLUG = "e2e-sandbox";

// Sandbox conformance block (SPEC-V2 §14 slice 1): a Void app using
// `getSandbox` deployed via git push (the controller stages from the built
// `dist/ssr/wrangler.json`'s `containers[]` entry), asserting run/exec
// output, file write/read, startProcess + port fetch, PTY + resize, kill and
// abort settling fast, destroy, and the admission cap. Egress is opt-in
// per sandbox (`enableInternet: true`): the opted-in fetch must answer
// 200, and the same fetch without the opt-in must fail (offline by
// default). Kill, abort and the opted-in fetch are engine-limited and
// fail on Podman until Cello ships its fixes — those cases skip on
// Podman (// cello-podman-fixes) while everything else must pass on both
// engines. The offline-by-default case holds on every engine (a Podman
// cell cannot resolve either way) and never skips.
//
// The fixture (`e2e/sandbox/`) builds with zero deps (plain `bun build.mjs`
// writes Void's `dist/ssr/wrangler.json` shape) and talks to the managed
// controller through `env.__VOID_SANDBOX` directly, so no `void` npm
// version is pinned by the lane.
//
// Polling, not assert-once: `/ready` refreshes on a 30 s tick (a fast lane
// deploy can beat it), and the edge route for a fresh deploy propagates
// behind the deploy row. A still-missing route answers 404/503, which the
// op calls ride out; a real answer (200, or 500 with the fixture's error
// body) returns at once.

interface ReadyBody {
  sandbox?: {
    enabled?: boolean;
    engine?: boolean;
    engineName?: string;
    relay?: boolean;
    detail?: string;
  };
}

interface OpBody {
  ok?: boolean;
  error?: string;
  exitCode?: number;
  stdout?: string;
  stderr?: string;
  body?: string | null;
  before?: boolean;
  after?: boolean;
  isPty?: boolean;
  elapsedMs?: number;
  outcome?: string;
}

const edgeBase = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";

/** `/ready`'s sandbox plane, polled until the refresh tick reports it. */
const waitForPlane = async (
  request: APIRequestContext
): Promise<NonNullable<ReadyBody["sandbox"]>> => {
  let plane: NonNullable<ReadyBody["sandbox"]> = {};

  await expect
    .poll(
      async () => {
        const ready = await runnerApi<ReadyBody>(request, "/ready");

        plane = ready.sandbox ?? {};

        if (
          plane.enabled === true &&
          plane.relay === true &&
          plane.detail === "ok"
        ) {
          return "ready";
        }

        return `waiting:${plane.detail ?? "no-plane"}`;
      },
      { intervals: [2000], timeout: 120_000 }
    )
    .toBe("ready");

  return plane;
};

// Whether any op call has ever seen the route answer (200, or 500 with the
// fixture's body). Once true, a later op that only sees 404/503 is not
// riding out propagation — the app or its edge route went away mid-file
// (deleted app, dropped route). The per-call poll below fails that fast
// instead of burning its 180 s budget on 404s.
let routeAlive = false;

/** One fixture op, riding out transient edge 404/503s until the route and
 * fleet serve. A 500 carries the fixture's own error body and returns at
 * once, so a real sandbox failure fails fast with its message. */
const callOp = async (
  request: APIRequestContext,
  name: string
): Promise<OpBody> => {
  let lastStatus = 0;
  let lastText = "";
  const started = Date.now();

  await expect
    .poll(
      async () => {
        const res = await request.get(`${edgeBase}/?op=${name}`, {
          headers: { host: `${SANDBOX_SLUG}.noite.localhost` },
          timeout: 120_000,
        });

        lastStatus = res.status();

        if (lastStatus === 200 || lastStatus === 500) {
          routeAlive = true;
          lastText = await res.text();

          return "answered";
        }

        // The route answered before and now only 404/503s: the app is gone
        // (CI 2026-12-08: the sandbox app was deleted mid-file and tests 2-3
        // polled 404s for the full budget). Fail with the phase instead.
        if (routeAlive && Date.now() - started > 15_000) {
          throw new Error(
            `op ${name}: route vanished mid-file (answered before, now ${lastStatus} for 15 s — the app or its edge route is gone)`
          );
        }

        return `waiting:${lastStatus}`;
      },
      { intervals: [2000], timeout: 180_000 }
    )
    .toBe("answered");

  if (lastStatus !== 200) {
    throw new Error(
      `op ${name}: edge answered ${lastStatus}: ${lastText.slice(0, 500)}`
    );
  }

  // A 200 that is not the fixture's JSON (an asset page shadowing the
  // worker, a proxy error page) fails loudly with its head instead of a
  // bare SyntaxError.
  let parsed: unknown;

  try {
    parsed = JSON.parse(lastText);
  } catch {
    throw new Error(`op ${name}: non-JSON 200: ${lastText.slice(0, 200)}`);
  }

  // SAFETY: the fixture answers `{ok, ...}` JSON; unparsable bodies throw above.
  return parsed as OpBody;
};

// The deployment belongs to the file, not to any one test: create, push,
// deploy and prove the plane once up front, so a failing test can never
// strand (or be blamed for) the deployment the later tests share. Cleanup
// stays in afterAll.
test.beforeAll(async ({ request }) => {
  const grant = grantToken();

  const { appId } = await createApp(request, {
    name: "E2E Sandbox",
    slug: SANDBOX_SLUG,
  });

  pushAppDir(grant, new URL("../sandbox", import.meta.url), SANDBOX_SLUG);
  // The first deploy builds the sandbox image server-side (node + shim
  // pulls), so it gets the full budget.
  const deploy = await waitForDeploy(request, appId, 10 * 60_000);
  expect(deploy.status).toBe("success");

  const plane = await waitForPlane(request);
  expect(plane.engineName).toBe(process.env.E2E_ENGINE ?? "docker");
});

test.afterAll(async ({ request }) => {
  await deleteApp(request, SANDBOX_SLUG);
});

test("sandbox conformance: run/files/serve/pty/destroy/limits", async ({
  request,
}) => {
  // run/exec output.
  const run = await callOp(request, "run");
  expect(run.ok, `run: ${run.error}`).toBe(true);
  expect(run.exitCode).toBe(0);
  expect(String(run.stdout)).toMatch(/^v\d+\./u);

  // File write/read roundtrip.
  const write = await callOp(request, "write");
  expect(write.ok, `write: ${write.error}`).toBe(true);
  expect(write.body).toBe("hello-sandbox");

  // startProcess + port fetch.
  const serve = await callOp(request, "serve");
  expect(serve.ok, `serve: ${serve.error}`).toBe(true);
  expect(serve.body).toBe("served-from-sandbox");

  // PTY exec + resize.
  const pty = await callOp(request, "pty");
  expect(pty.ok, `pty: ${pty.error}`).toBe(true);
  expect(pty.isPty).toBe(true);
  expect(pty.exitCode).toBe(0);
  expect(String(pty.stdout)).toContain("pty-ok");

  // destroy flips running back to false.
  const destroy = await callOp(request, "destroy");
  expect(destroy.ok, `destroy: ${destroy.error}`).toBe(true);
  expect(destroy.before).toBe(true);
  expect(destroy.after).toBe(false);

  // Admission cap: over-capacity creates must refuse (any admission
  // flavor — contained fleets surface resource-shaped refusals). Triage
  // pointer for a red multi lane: flake #418.
  const limits = await callOp(request, "limits");
  expect(limits.ok, `limits: ${limits.error}`).toBe(true);
});

// Kill and abort settle fast (SIGKILL through the exec kill path). Engine-
// limited: Cello's environ-scan kill needs PID tracking on Podman.
// cello-podman-fixes
test("sandbox conformance: kill and abort settle under 10 s", async ({
  request,
}) => {
  // Tripwire for the 2026-12-08 CI mystery (app deleted mid-file between
  // tests 1 and 2): fail here with the phase instead of polling 404s.
  expect(
    await findAppId(request, SANDBOX_SLUG),
    "sandbox app vanished before the kill test (deleted mid-file)"
  ).not.toBeNull();

  const plane = await waitForPlane(request);
  test.skip(
    plane.engineName === "podman",
    "kill/abort hang on Podman until the Cello fixes land"
  );

  const kill = await callOp(request, "kill");
  expect(kill.ok, `kill: ${kill.error}`).toBe(true);
  expect(Number(kill.elapsedMs)).toBeLessThan(10_000);

  const abort = await callOp(request, "abort");
  expect(abort.ok, `abort: ${abort.error}`).toBe(true);
  expect(Number(abort.elapsedMs)).toBeLessThan(10_000);
});

// DNS resolution + one external HTTPS fetch from inside a sandbox whose
// app opted in to egress: the runner attaches the opted-in cell to the
// open bridge. Skips on Podman until the Cello fixes land.
// cello-podman-fixes
test("sandbox conformance: DNS + external HTTPS fetch", async ({ request }) => {
  expect(
    await findAppId(request, SANDBOX_SLUG),
    "sandbox app vanished before the egress test (deleted mid-file)"
  ).not.toBeNull();

  const plane = await waitForPlane(request);
  test.skip(
    plane.engineName === "podman",
    "sandbox DNS/egress is dead on Podman until the Cello fixes land"
  );
  const egress = await callOp(request, "egress");

  expect(egress.ok, `egress: ${egress.error}`).toBe(true);
  expect(
    egress.exitCode,
    `egress stdout: ${egress.stdout} stderr: ${egress.stderr}`
  ).toBe(0);
  expect(String(egress.stdout)).toContain("STATUS:200");
});

// Offline by default: the same fetch without the opt-in must fail.
// This pins the Void opt-in contract (no `enableInternet` key means no
// egress) and holds on every engine — a Podman cell cannot resolve
// either way — so it never skips.
test("sandbox conformance: no egress without opt-in", async ({ request }) => {
  expect(
    await findAppId(request, SANDBOX_SLUG),
    "sandbox app vanished before the no-egress test (deleted mid-file)"
  ).not.toBeNull();

  const offline = await callOp(request, "noegress");
  expect(offline.ok, `noegress: ${offline.error}`).toBe(true);
  expect(
    offline.exitCode,
    `noegress stdout: ${offline.stdout} stderr: ${offline.stderr}`
  ).not.toBe(0);
  expect(String(offline.stdout)).not.toContain("STATUS:200");
});
