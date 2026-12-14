// The reachability banner: an outage shows "retrying" and keeps the
// grant; only a 401 ends the session. The loop test below takes ~1 s of
// real backoff — it is the one place the retry delay is observed live.

import { afterEach, expect, test } from "vite-plus/test";
import { render } from "ilha/test";

import {
  notePaired,
  noteRecovered,
  noteRefused,
  noteTransportDown,
  probeRunner,
  snapshotReachability,
} from "./_lib/reachability.ts";
import { clearSession, setSession, type Session } from "./_lib/session.ts";
import { ReachabilityBanner } from "./_reachability.tsx";

const SESSION: Session = {
  kind: "pairing",
  expiresAt: null,
  grantId: "grant-1",
  principalId: "principal-1",
  runnerUrl: "http://api.noite.localhost:9080",
  scope: "project:read",
  scopes: ["project:read"],
  resource: null,
};

let realFetch: typeof fetch | undefined;

function stubFetch(handler: (url: string) => Response | Promise<Response>): void {
  realFetch = globalThis.fetch;
  globalThis.fetch = (async (input: unknown) => handler(String(input))) as typeof fetch;
}

function reset(): void {
  clearSession();
  noteRecovered();
  notePaired();
  if (realFetch !== undefined) {
    globalThis.fetch = realFetch;
    realFetch = undefined;
  }
}

afterEach(reset);

test("online with a session renders nothing", async () => {
  reset();
  setSession(SESSION, "bearer-1");
  const ui = render(ReachabilityBanner);
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.html()).toBe("");
  ui.unmount();
});

test("an outage renders the retrying banner and keeps the session", async () => {
  reset();
  stubFetch(() => {
    throw new Error("connection refused");
  });
  setSession(SESSION, "bearer-1");
  noteTransportDown();
  const ui = render(ReachabilityBanner);
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.text()).toContain("Runner unreachable — retrying");
  expect(ui.text()).toContain("kept");
  ui.unmount();
});

test("a refusal ends the session and offers sign-in", async () => {
  reset();
  setSession(SESSION, "bearer-1");
  const ui = render(ReachabilityBanner);
  await ui.settled();
  noteRefused();
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.text()).toContain("Session ended");
  expect(ui.text()).toContain("Sign in");
  ui.unmount();
});

test("the probe loop recovers the banner when the runner answers", async () => {
  reset();
  stubFetch(() => new Response(JSON.stringify({ projects: [] }), { status: 200 }));
  setSession(SESSION, "bearer-1");
  noteTransportDown();
  const ui = render(ReachabilityBanner);
  await ui.settled();
  expect(ui.text()).toContain("Runner unreachable");
  for (let i = 0; i < 30 && ui.html() !== ""; i++) {
    await new Promise((resolve) => setTimeout(resolve, 200));
    await ui.settled();
  }
  expect(ui.html()).toBe("");
  expect(snapshotReachability().health).toBe("online");
  ui.unmount();
});

test("probeRunner classifies answers without touching the session", async () => {
  reset();
  setSession(SESSION, "bearer-1");
  stubFetch((url) => {
    if (url.includes("down")) {
      throw new Error("connection refused");
    }
    if (url.includes("refused")) {
      return new Response("{}", { status: 401 });
    }
    if (url.includes("edge")) {
      return new Response("<html>proxy error</html>", { status: 504 });
    }
    if (url.includes("denied")) {
      return new Response(JSON.stringify({ code: "forbidden", message: "no" }), {
        status: 403,
      });
    }
    return new Response(JSON.stringify({ projects: [] }), { status: 200 });
  });
  const base = "http://api.noite.localhost:9080";
  // The probe takes full URLs in production; here the path selects the stub.
  await expect(probeRunner(`${base}/down`)).resolves.toBe("down");
  await expect(probeRunner(`${base}/refused`)).resolves.toBe("refused");
  await expect(probeRunner(`${base}/edge`)).resolves.toBe("down");
  await expect(probeRunner(`${base}/denied`)).resolves.toBe("up");
  await expect(probeRunner(`${base}/api/v1/projects?limit=1`)).resolves.toBe("up");
  // Classification alone never ends the session.
  expect(snapshotReachability().refused).toBe(false);
});
