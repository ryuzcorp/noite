import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import nodePath from "node:path";
import { setTimeout as delay } from "node:timers/promises";

import { expect, test } from "@playwright/test";
import type { APIRequestContext, APIResponse } from "@playwright/test";

import {
  createApp,
  deleteApp,
  execGit,
  grantToken,
  pushAppDir,
  runnerApi,
  runnerCall,
  waitForDeploy,
} from "./helpers";

// Real edge-auth hook lane: `E2E_EDGE_AUTH=1 docker/e2e-local.sh` boots the
// hosted Compose stack with `docker/compose.edge-auth.yaml`, starts the
// fixture authority on a 0700 host directory bind-mounted at
// `/run/noite-auth`, and points the runner at its Unix socket. Every
// assertion below is a wire contract from `apps/website/docs/reference/
// edge-state.mdx`: signed identity, signed allow/challenge, preview
// surface, fail-closed wrong signer/missing socket, and no fleet wake on a
// refusal.
//
// The spec is untagged so the ordinary release suite skips it; only the
// hosted hook lane exports E2E_EDGE_AUTH=1.
const hookLane = process.env.E2E_EDGE_AUTH === "1";

test.skip(!hookLane, "edge-auth hook fixture lane only");

const SLUG = "hookauth";
const SAMPLE = new URL("../test", import.meta.url);
const edgeBase = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";
const controlBase = process.env.E2E_EDGE_AUTH_CONTROL_URL ?? "";
const reservedCookie = "__Host-e2e-edge-auth";
const appHost = `${SLUG}.noite.localhost`;
const previewHost = `feature.${SLUG}.noite.localhost`;

interface HookCapture {
  client_ip: string;
  cookies: Record<string, string>;
  escaped_path: string;
  form: string;
  header_version: string;
  host: string;
  method: string;
  path: string;
  project_id: string;
  query: string;
  signature_ok: boolean;
  surface: string;
  version: number;
}

interface AppState {
  listenPort: number | null;
  status: string;
}

test.describe.configure({ mode: "serial" });

let appId = "";

const control = async <T>(
  path: string,
  init: { body?: unknown; method?: "GET" | "POST" } = {}
): Promise<T> => {
  if (controlBase === "") {
    throw new Error("E2E_EDGE_AUTH_CONTROL_URL is not set");
  }

  const res = await fetch(`${controlBase}${path}`, {
    body: init.body === undefined ? undefined : JSON.stringify(init.body),
    headers:
      init.body === undefined
        ? undefined
        : { "content-type": "application/json" },
    method: init.method ?? "GET",
  });

  if (!res.ok) {
    throw new Error(`hook control ${path}: ${res.status} ${await res.text()}`);
  }

  // SAFETY: the fixture is the only writer and answers JSON for every route.
  return (await res.json()) as T;
};

const setMode = async (
  mode: "allow" | "bad-signature" | "challenge" | "deny"
): Promise<void> => {
  await control("/mode", { body: { mode }, method: "POST" });
};

const lastCapture = async (): Promise<HookCapture> => {
  const captured = await control<HookCapture | null>("/last");

  if (captured === null) {
    throw new Error("the edge-auth hook was not called");
  }

  return captured;
};

const edgeGet = (
  request: APIRequestContext,
  path: string,
  host: string,
  cookie?: string
): Promise<APIResponse> =>
  request.get(`${edgeBase}${path}`, {
    headers: cookie === undefined ? { host } : { cookie, host },
    maxRedirects: 0,
    timeout: 120_000,
  });

/** Push `source` as the `feature` branch (the main branch is pushed by the
 * helper), so the app has a preview environment host. */
const pushBranch = (grant: string, source: URL, slug: string): void => {
  const dir = mkdtempSync(nodePath.join(tmpdir(), `noite-${slug}-branch-`));

  try {
    cpSync(source, dir, { recursive: true });
    rmSync(nodePath.join(dir, ".git"), { force: true, recursive: true });

    const git = (args: string[]): string =>
      execGit(args, {
        cwd: dir,
        env: {
          GIT_AUTHOR_EMAIL: "e2e@noite.local",
          GIT_AUTHOR_NAME: "E2E",
          GIT_COMMITTER_EMAIL: "e2e@noite.local",
          GIT_COMMITTER_NAME: "E2E",
        },
      });

    git(["init", "-b", "main"]);
    git([
      "remote",
      "add",
      "origin",
      `http://git:${grant}@${(process.env.E2E_GIT_BASE ?? "http://localhost:8080/v1/git").replace(/^https?:\/\//u, "")}/${slug}`,
    ]);
    git(["add", "-A"]);
    git(["commit", "-m", `${slug} feature`]);
    git(["push", "origin", "main:refs/heads/feature"]);
  } finally {
    rmSync(dir, { force: true, recursive: true });
  }
};

test.beforeAll(async ({ request }) => {
  const grant = grantToken();

  ({ appId } = await createApp(request, {
    name: "Edge Auth Hook",
    slug: SLUG,
  }));
  const sha = pushAppDir(grant, SAMPLE, SLUG);
  const deploy = await waitForDeploy(request, appId, 8 * 60_000, sha);

  expect(deploy.status, deploy.log).toBe("success");
  await control("/reset", { method: "POST" });
});

test.afterAll(async ({ request }) => {
  await deleteApp(request, SLUG);
});

test("signed allow mints the v2 identity and forwards the app", async ({
  request,
}) => {
  await setMode("allow");

  const res = await edgeGet(
    request,
    "/?read=1",
    appHost,
    `${reservedCookie}=attested; ordinary=1`
  );

  expect(res.status()).toBe(200);
  expect(await res.text()).toContain('"n"');
  expect(res.headers()["server"]).toBe("noite");
  expect(res.headers()["cache-control"]).toBe("private, no-store");

  const captured = await lastCapture();

  expect(captured.version).toBe(2);
  expect(captured.header_version).toBe("2");
  expect(captured.signature_ok).toBe(true);
  expect(captured.method).toBe("GET");
  expect(captured.host).toBe(appHost);
  expect(captured.project_id).toBe(appId);
  expect(captured.surface).toBe("live");
  expect(captured.path).toBe("/");
  expect(captured.escaped_path).toBe("/");
  expect(captured.query).toBe("read=1");
  expect(captured.client_ip).not.toBe("");
  // Only the operator-reserved cookie crosses the boundary; the app's own
  // jar never reaches the authority.
  expect(captured.cookies).toEqual({ [reservedCookie]: "attested" });
  expect(captured.form).toBe("");
});

test("challenge is signed, bounded and never wakes a sleeping fleet", async ({
  request,
}) => {
  await setMode("challenge");

  const slept = await runnerCall(request, `/v1/apps/${appId}/sleep`, {
    method: "POST",
  });

  expect(slept.status).toBe(200);

  await expect
    .poll(
      async () => {
        const app = await runnerApi<AppState>(request, `/v1/apps/${appId}`);

        return app.status;
      },
      { timeout: 30_000 }
    )
    .toBe("sleeping");

  const challenged = await edgeGet(request, "/.noite/auth", appHost);

  expect(challenged.status()).toBe(302);
  expect(challenged.headers()["location"]).toBe("/auth/continue");
  expect(challenged.headers()["content-type"]).toContain("text/plain");
  const cookies = challenged.headersArray();

  const setCookie = cookies.find(
    (header) => header.name.toLowerCase() === "set-cookie"
  )?.value;

  expect(setCookie).toContain(`${reservedCookie}=challenge`);
  expect(setCookie).toContain("Path=/");
  expect(setCookie).toContain("Secure");
  expect(setCookie).toContain("HttpOnly");
  expect(await challenged.text()).toBe("challenge");

  const captured = await lastCapture();

  expect(captured.version).toBe(2);
  expect(captured.signature_ok).toBe(true);
  expect(captured.path).toBe("/.noite/auth");
  expect(captured.surface).toBe("live");

  // The challenge POST forwards its bounded form only because the hook owns
  // the path; ordinary app requests carry no body.
  const formBody = "email=e2e%40noite.local";

  const posted = await request.post(`${edgeBase}/.noite/auth`, {
    data: formBody,
    headers: {
      "content-type": "application/x-www-form-urlencoded",
      host: appHost,
    },
    maxRedirects: 0,
    timeout: 60_000,
  });

  expect(posted.status()).toBe(302);
  const postedCapture = await lastCapture();

  expect(postedCapture.form).toBe(Buffer.from(formBody).toString("base64"));

  await delay(1500);

  const stillAsleep = await runnerApi<AppState>(request, `/v1/apps/${appId}`);
  expect(stillAsleep.status).toBe("sleeping");
  expect(stillAsleep.listenPort).toBeNull();
});

test("allow after a refusal is the only path that wakes the fleet", async ({
  request,
}) => {
  await setMode("allow");

  const res = await edgeGet(request, "/?read=1", appHost);

  expect(res.status()).toBe(200);
  expect(await res.text()).toContain('"n"');
  expect(res.headers()["cache-control"]).toBe("private, no-store");
});

test("preview surface reaches the hook and is challengeable", async ({
  request,
}) => {
  const grant = grantToken();

  pushBranch(grant, SAMPLE, SLUG);

  const created = await runnerCall(request, `/v1/apps/${appId}/environments`, {
    body: { branch: "feature", role: "push" },
    method: "POST",
  });

  expect(created.status, JSON.stringify(created.body)).toBe(200);

  await control("/reset", { method: "POST" });

  // The preview route appears when the environment deploy lands; poll the
  // real edge and require the hook to have seen the preview surface. A
  // wildcard fallback page (no hook) must not satisfy this wait.
  await expect
    .poll(
      async () => {
        const res = await edgeGet(request, "/?read=1", previewHost);

        if (res.status() !== 200) {
          return false;
        }

        const captured = await control<HookCapture | null>("/last");

        return captured?.host === previewHost && captured.surface === "preview";
      },
      { intervals: [1000], timeout: 8 * 60_000 }
    )
    .toBe(true);

  const allowed = await lastCapture();

  expect(allowed.version).toBe(2);
  expect(allowed.signature_ok).toBe(true);
  expect(allowed.host).toBe(previewHost);
  expect(allowed.surface).toBe("preview");
  expect(allowed.project_id).toBe(appId);

  await setMode("challenge");

  const challenged = await edgeGet(request, "/?read=1", previewHost);

  expect(challenged.status()).toBe(302);
  const previewCapture = await lastCapture();

  expect(previewCapture.surface).toBe("preview");

  await setMode("allow");
});

test("a wrong signer and a missing socket both fail closed", async ({
  request,
}) => {
  await setMode("bad-signature");

  const forged = await edgeGet(request, "/?read=1", appHost);

  expect(forged.status()).toBe(503);
  expect(await forged.text()).toBe("authorization unavailable\n");

  await setMode("allow");

  await control("/hide", { method: "POST" });

  const missing = await edgeGet(request, "/?read=1", appHost);

  expect(missing.status()).toBe(503);
  expect(await missing.text()).toBe("authorization unavailable\n");

  await control("/show", { method: "POST" });

  const recovered = await edgeGet(request, "/?read=1", appHost);

  expect(recovered.status()).toBe(200);
  expect(await recovered.text()).toContain('"n"');
});
