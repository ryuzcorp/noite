import { expect, test } from "@playwright/test";

import { grantToken } from "./helpers";

// Headless lane (Farol): no control UI behind the edge — the bare base
// serves nothing, the runner API/git live on the raw API port, tenant
// fleets on their own ports. These tests pin the transport contract: what
// is public, what needs the operator token, what needs a grant, and the
// edge's own pages. `Server: noite` on every edge answer proves the
// request went through Caddy's route table, never an upstream.
const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";
const edgeBase = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";

test("runner health and readiness are public", async ({ request }) => {
  const health = await request.get(`${apiBase}/health`);
  expect(health.ok()).toBe(true);

  const ready = await request.get(`${apiBase}/ready`);
  expect(ready.ok()).toBe(true);
  expect(await ready.json()).toMatchObject({
    ok: true,
    service: "noite-runner",
  });
});

test("runner api requires a token", { tag: "@fast" }, async ({ request }) => {
  const res = await request.get(`${apiBase}/v1/apps`);
  expect(res.status()).toBe(401);

  const wrong = await request.get(`${apiBase}/v1/apps`, {
    headers: { authorization: "Bearer noite_not-the-token" },
  });

  expect(wrong.status()).toBe(401);
});

test(
  "git smart-http is gated, not missing",
  { tag: "@fast" },
  async ({ request }) => {
    // ?service= routes past the "service required" 403 into the auth gate.
    const res = await request.get(
      `${apiBase}/v1/git/e2e/info/refs?service=git-upload-pack`
    );

    expect(res.status()).toBe(401);
  }
);

test("versioned api requires a grant", async ({ request }) => {
  const anonymous = await request.get(`${apiBase}/api/v1/projects`);
  expect(anonymous.status()).toBe(401);
  expect(anonymous.headers()["www-authenticate"]).toContain("Bearer");

  const granted = await request.get(`${apiBase}/api/v1/projects`, {
    headers: { authorization: `Bearer ${grantToken()}` },
  });

  expect(granted.status()).toBe(200);

  // The contract itself is public (third-party clients read it before
  // pairing). It names the versioned routes the specs use (the MCP transport
  // itself is not annotated, so only its REST backing is pinned).
  const contract = await request.get(`${apiBase}/api/v1/openapi.json`);
  expect(contract.status()).toBe(200);

  const openapi = await contract.text();
  expect(openapi).toContain('"/api/v1/projects/{project_id}"');
  expect(openapi).toContain('"/api/v1/projects/{project_id}/deployments"');
});

test(
  "every edge response carries Server: noite",
  { tag: "@fast" },
  async ({ request }) => {
    // Edge-rendered 404 for an unknown host: the route table answers, no
    // upstream is ever dialed, so this proves the edge's own pages too.
    const unknown = await request.get(`${edgeBase}/`, {
      headers: { host: "nope.noite.localhost" },
    });

    expect(unknown.status()).toBe(404);
    expect(unknown.headers()["server"]).toBe("noite");
  }
);
