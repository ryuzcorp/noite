import { afterEach, expect, test } from "vite-plus/test";
import { renderHtml, render } from "ilha/test";

import Instances from "../instances.tsx";
import Login from "../login.tsx";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
  window.history.replaceState({}, "", "/");
  window.localStorage.clear();
});

interface InstanceFixture {
  id: string;
  kind: "connected" | "managed";
  signinEnabled: boolean;
  displayName: string;
  apiOrigin: string;
  issuer: string;
  scope: string;
  scopes: string[];
  status: "ok" | "needs_reconnect" | "unreachable";
  statusMessage: string | null;
  createdAt: number;
  updatedAt: number;
  lastUsedAt: number | null;
}

function makeInstance(overrides: Partial<InstanceFixture> = {}): InstanceFixture {
  return {
    id: "i1",
    kind: "connected",
    signinEnabled: true,
    displayName: "Prod",
    apiOrigin: "https://api.noite.now",
    issuer: "https://api.noite.now",
    scope: "",
    scopes: [],
    status: "ok",
    statusMessage: null,
    createdAt: 1,
    updatedAt: 1,
    lastUsedAt: null,
    ...overrides,
  };
}

interface RecordedCall {
  url: string;
  method: string;
  body: unknown;
}

test("connect errors use fixed copy and ignore reflected query text", async () => {
  window.history.replaceState(
    {},
    "",
    "/instances?connect_error=state_mismatch&connect_message=%3Cimg%20src%3Dx%20onerror%3Dalert(1)%3E&retry_url=https%3A%2F%2Fevil.example&retry_name=Evil",
  );
  globalThis.fetch = (async () =>
    Response.json({
      user: { id: "u1", name: "Ada", email: "ada@example.com" },
      instances: [],
      currentInstanceId: null,
    })) as unknown as typeof fetch;
  const html = await renderHtml(() => <Instances />, { markers: false, snapshot: false });
  expect(html).toContain("This sign-in request did not match. Start again.");
  expect(html).not.toContain("onerror");
  expect(html).not.toContain("evil.example");
  expect(html).not.toContain("Evil");
});

test("connect dialog renders its own error, submits on Enter, and keeps plain copy", async () => {
  const calls: RecordedCall[] = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    if (method === "GET" && url.startsWith("/api/me")) {
      return Response.json({
        user: { id: "u1", name: "Ada", email: "ada@example.com" },
        instances: [makeInstance()],
        currentInstanceId: "i1",
      });
    }
    calls.push({
      url,
      method,
      body: init?.body === undefined ? null : JSON.parse(String(init.body)),
    });
    return Response.json(
      {
        code: "private_target",
        message: "That address is not reachable from the internet. Use a public instance address.",
      },
      { status: 400 },
    );
  }) as unknown as typeof fetch;

  const ui = render(() => <Instances />);
  try {
    await ui.settled();
    await ui.click("button");
    await ui.settled();
    expect(ui.query('[role="dialog"]')).not.toBeNull();
    const description = ui.query('[role="dialog"] p')?.textContent ?? "";
    expect(description).not.toContain("offline access");
    expect(description).not.toContain("OAuth");
    const urlInput = ui.query<HTMLInputElement>("#instance-url");
    expect(urlInput?.getAttribute("type")).toBe("text");
    expect(urlInput?.getAttribute("placeholder")).toBe("noite.example.com");

    await ui.input("#instance-url", "noite.example.com");
    await ui.submit("form");
    await ui.settled();

    const alerts = ui.queryAll('[role="alert"]');
    expect(alerts).toHaveLength(1);
    expect(ui.query('[role="dialog"] [role="alert"]')).not.toBeNull();
    expect(alerts[0]?.textContent).toContain(
      "That address is not reachable from the internet. Use a public instance address.",
    );
    expect(calls.some((call) => call.method === "POST" && call.url === "/api/instances")).toBe(
      true,
    );

    await ui.input("#instance-url", "other.example.com");
    await ui.settled();
    expect(ui.query('[role="dialog"] [role="alert"]')).toBeNull();
  } finally {
    ui.unmount();
  }
});

test("cards rename inline with client validation and PATCH displayName", async () => {
  let state: { instances: InstanceFixture[] } = { instances: [makeInstance()] };
  const calls: RecordedCall[] = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    let body: unknown = null;
    if (typeof init?.body === "string") {
      try {
        body = JSON.parse(init.body);
      } catch {
        body = init.body;
      }
    }
    const call = { url, method, body };
    calls.push(call);
    if (method === "GET" && url.startsWith("/api/me")) {
      return Response.json({
        user: { id: "u1", name: "Ada", email: "ada@example.com" },
        instances: state.instances,
        currentInstanceId: "i1",
      });
    }
    if (method === "PATCH" && url === "/api/instances/i1") {
      const rawName =
        typeof body === "object" && body !== null && "displayName" in body
          ? body.displayName
          : "Prod";
      const displayName = typeof rawName === "string" ? rawName : "Prod";
      state = {
        instances: state.instances.map((item) =>
          item.id === "i1" ? { ...item, displayName } : item,
        ),
      };
      return Response.json({ instance: state.instances[0] });
    }
    return Response.json({ code: "not_found" }, { status: 404 });
  }) as unknown as typeof fetch;

  const ui = render(() => <Instances />);
  try {
    await ui.settled();
    await ui.click('button[aria-label="Rename Prod"]');
    await ui.settled();
    expect(ui.query("#instance-name-i1")).not.toBeNull();

    await ui.input("#instance-name-i1", "   ");
    await ui.submit("form");
    await ui.settled();
    expect(ui.text()).toContain("Enter a display name between 1 and 80 characters.");
    expect(calls.some((call) => call.method === "PATCH")).toBe(false);

    await ui.input("#instance-name-i1", "  Staging  ");
    await ui.submit("form");
    await ui.settled();

    const patch = calls.find((call) => call.method === "PATCH");
    expect(patch?.url).toBe("/api/instances/i1");
    expect(patch?.body).toEqual({ displayName: "Staging" });
    expect(ui.text()).toContain("Staging");
    expect(ui.query("#instance-name-i1")).toBeNull();
  } finally {
    ui.unmount();
  }
});

test("cards show sign-in badge and toggle hits the existing PATCH endpoint", async () => {
  let state = {
    instances: [
      makeInstance({ id: "a", displayName: "Alpha", signinEnabled: true }),
      makeInstance({ id: "b", displayName: "Beta", signinEnabled: false }),
    ],
  };
  const calls: RecordedCall[] = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    let body: unknown = null;
    if (typeof init?.body === "string") {
      try {
        body = JSON.parse(init.body);
      } catch {
        body = init.body;
      }
    }
    const call = { url, method, body };
    calls.push(call);
    if (method === "GET" && url.startsWith("/api/me")) {
      return Response.json({
        user: { id: "u1", name: "Ada", email: "ada@example.com" },
        instances: state.instances,
        currentInstanceId: "a",
      });
    }
    if (method === "PATCH" && url === "/api/instances/b") {
      state = {
        instances: state.instances.map((item) =>
          item.id === "b" ? { ...item, signinEnabled: true } : item,
        ),
      };
      return Response.json({ instance: state.instances[1] });
    }
    return Response.json({ code: "not_found" }, { status: 404 });
  }) as unknown as typeof fetch;

  const ui = render(() => <Instances />);
  try {
    await ui.settled();
    expect(ui.text()).toContain("Sign-in enabled");
    await ui.click('button[aria-label="Enable sign-in on Beta"]');
    await ui.settled();

    const patch = calls.find((call) => call.method === "PATCH");
    expect(patch?.url).toBe("/api/instances/b");
    expect(patch?.body).toEqual({ signinEnabled: true });
    expect(ui.query('button[aria-label="Disable sign-in on Beta"]')).not.toBeNull();
  } finally {
    ui.unmount();
  }
});

test("login shows the three steps and defaults the return destination to /", async () => {
  const html = await renderHtml(() => <Login />, { markers: false, snapshot: false });
  expect(html).toContain("Enter your instance domain");
  expect(html).toContain("Approve with your passkey");
  expect(html).toContain("Deploy with Git or Void CLI");

  window.history.replaceState({}, "", "/login");
  let posted: unknown = null;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url === "/api/auth/signin" && init?.method === "POST") {
      posted = JSON.parse(String(init.body));
    }
    return Response.json({ code: "invalid_instance_url" }, { status: 400 });
  }) as unknown as typeof fetch;

  const ui = render(() => <Login />);
  try {
    await ui.settled();
    await ui.input("#instance", "noite.example.com");
    await ui.click("button");
    await ui.settled();
    expect(posted).toEqual({ instanceUrl: "noite.example.com", next: "/" });
  } finally {
    ui.unmount();
  }
});
