import { afterEach, beforeEach, expect, test, vi } from "vite-plus/test";

import { createInvite } from "../_identity/client.ts";
import { beginStepUp, StepUpRedirectError, withFreshAuth } from "./step-up.ts";

const realFetch = globalThis.fetch;
let assign: ReturnType<typeof vi.fn>;

beforeEach(() => {
  assign = vi.fn();
  const location = {
    pathname: "/i/inst-1/p/p1/env",
    search: "?view=1",
    hash: "",
    assign,
  };
  vi.stubGlobal("location", location);
  vi.stubGlobal("window", { location });
});

afterEach(() => {
  globalThis.fetch = realFetch;
  vi.unstubAllGlobals();
});

test("a fresh_auth_required runner call navigates to the instance step-up flow and does not retry", async () => {
  const fetchMock = vi.fn(async (input: string | URL | Request, _init?: RequestInit) => {
    const url = String(input);
    if (url === "/api/auth/stepup") {
      return Response.json({
        authorizeUrl: "https://api.example.com/oauth/authorize?prompt=login&max_age=0",
        expiresAt: 123,
      });
    }
    return Response.json({ code: "fresh_auth_required", message: "Verify." }, { status: 403 });
  });
  vi.stubGlobal("fetch", fetchMock as unknown as typeof fetch);

  await expect(createInvite("/api/i/inst", { scopes: [] } as never)).rejects.toBeInstanceOf(
    StepUpRedirectError,
  );
  expect(assign).toHaveBeenCalledWith(
    "https://api.example.com/oauth/authorize?prompt=login&max_age=0",
  );
  expect(fetchMock).toHaveBeenCalledTimes(2);
  expect(String(fetchMock.mock.calls[1]?.[0])).toBe("/api/auth/stepup");
  const init = fetchMock.mock.calls[1]?.[1];
  expect(JSON.parse(String(init?.body))).toEqual({
    instanceId: "inst",
    next: "/i/inst-1/p/p1/env?view=1",
  });
});

test("beginStepUp sends the explicit instanceId and next", async () => {
  const fetchMock = vi.fn(async (_input: string | URL | Request, _init?: RequestInit) =>
    Response.json({ authorizeUrl: "https://api.example.com/oauth/authorize" }),
  );
  vi.stubGlobal("fetch", fetchMock as unknown as typeof fetch);
  await beginStepUp({ instanceId: "inst-1", next: "/instances" });
  const call = fetchMock.mock.calls[0];
  if (call === undefined) throw new Error("step-up request missing");
  expect(JSON.parse(String(call[1]?.body))).toEqual({
    instanceId: "inst-1",
    next: "/instances",
  });
  expect(assign).toHaveBeenCalledWith("https://api.example.com/oauth/authorize");
});

test("a failed step-up request surfaces the console message without navigating", async () => {
  vi.stubGlobal("fetch", (async () =>
    Response.json(
      { code: "instance_not_found", message: "Connect an instance first." },
      { status: 404 },
    )) as unknown as typeof fetch);
  await expect(beginStepUp()).rejects.toThrow("Connect an instance first.");
  expect(assign).not.toHaveBeenCalled();
});

test("withFreshAuth runs once when the call succeeds", async () => {
  const run = vi.fn(async () => "ok");
  await expect(withFreshAuth(run)).resolves.toBe("ok");
  expect(run).toHaveBeenCalledTimes(1);
});

test("withFreshAuth propagates non-fresh errors without a step-up", async () => {
  const run = vi.fn(async () => {
    throw Object.assign(new Error("forbidden"), { code: "forbidden" });
  });
  await expect(withFreshAuth(run)).rejects.toMatchObject({ code: "forbidden" });
  expect(run).toHaveBeenCalledTimes(1);
});
