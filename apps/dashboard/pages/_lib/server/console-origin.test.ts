import { expect, test } from "vite-plus/test";

import csrfMiddleware from "../../../middleware/02.csrf.ts";
import {
  allowsLoopbackTargets,
  configuredConsoleOrigin,
  consoleOriginFor,
} from "./console-origin.ts";

const REQUEST = new Request("https://internal-proxy.invalid/api/instances", {
  method: "POST",
});

test("CONSOLE_ORIGIN pins the origin used for CSRF and redirect URIs", () => {
  expect(configuredConsoleOrigin({})).toBeNull();
  expect(configuredConsoleOrigin({ CONSOLE_ORIGIN: "  " })).toBeNull();
  expect(configuredConsoleOrigin({ CONSOLE_ORIGIN: "https://app.noite.now/" })).toBe(
    "https://app.noite.now",
  );
  expect(consoleOriginFor(REQUEST, { CONSOLE_ORIGIN: "https://app.noite.now" })).toBe(
    "https://app.noite.now",
  );
  expect(consoleOriginFor(REQUEST, {})).toBe(new URL(REQUEST.url).origin);
});

test("loopback instance targets are allowed only with CONSOLE_DEV=1", () => {
  expect(allowsLoopbackTargets("http://localhost:5173", {})).toBe(false);
  expect(allowsLoopbackTargets("http://localhost:5173", { CONSOLE_DEV: "1" })).toBe(true);
  expect(allowsLoopbackTargets("https://app.noite.now", { CONSOLE_DEV: "1" })).toBe(false);
});

function requestWithOrigin(url: string, origin: string): Request {
  const request = new Request(url, { method: "POST" });
  const headers = new Headers(request.headers);
  headers.set("origin", origin);
  headers.set("x-noite-console", "1");
  return new Proxy(request, {
    get(target, property) {
      if (property === "headers") {
        return headers;
      }
      const value = Reflect.get(target, property, target) as unknown;
      return typeof value === "function"
        ? (value as (...args: unknown[]) => unknown).bind(target)
        : value;
    },
  });
}

test("CSRF middleware accepts the pinned origin instead of the request URL origin", async () => {
  const pinned = "https://app.noite.now";
  const request = requestWithOrigin(REQUEST.url, pinned);
  let nextCalled = false;
  const context = {
    req: { url: request.url, method: request.method, raw: request },
    env: { CONSOLE_ORIGIN: pinned },
    res: new Response(),
  };
  await csrfMiddleware(context as never, async () => {
    nextCalled = true;
  });
  expect(nextCalled).toBe(true);

  const wrong = requestWithOrigin(REQUEST.url, "https://internal-proxy.invalid");
  const rejectedContext = {
    req: { url: wrong.url, method: wrong.method, raw: wrong },
    env: { CONSOLE_ORIGIN: pinned },
    res: new Response(),
  };
  let rejectedNext = false;
  const response = await csrfMiddleware(rejectedContext as never, async () => {
    rejectedNext = true;
  });
  expect(rejectedNext).toBe(false);
  expect(response).toBeInstanceOf(Response);
  if (response instanceof Response) {
    expect(response.status).toBe(403);
  }
});
