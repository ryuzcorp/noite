import { afterEach, expect, test } from "vite-plus/test";

import {
  analyticsQuery,
  getAnalytics,
  listLogEntries,
  listRequests,
  logEntriesQuery,
  logRangeMs,
  metricsHoursForRange,
  putAnalyticsSettings,
  requestsQuery,
} from "./api-observe.ts";
import { RunnerError } from "../_shared/runner/transport.ts";

const realFetch = globalThis.fetch;

interface Seen {
  url: string;
  init: RequestInit;
}

let seen: Seen[] = [];
let nextStatus = 200;
let nextBody: unknown = {};

function stubFetch(url: string | URL | Request, init?: RequestInit): Promise<Response> {
  seen.push({ init: init ?? {}, url: String(url) });
  return Promise.resolve(
    new Response(JSON.stringify(nextBody), {
      headers: { "content-type": "application/json" },
      status: nextStatus,
    }),
  );
}

afterEach(() => {
  globalThis.fetch = realFetch;
  seen = [];
  nextStatus = 200;
  nextBody = {};
});

test("analyticsQuery sets range and optional host and traffic", () => {
  expect(analyticsQuery({ range: "7d" })).toBe("?range=7d");
  expect(analyticsQuery({ range: "24h", host: " app.example.com ", traffic: "human" })).toBe(
    "?range=24h&host=app.example.com&traffic=human",
  );
  expect(analyticsQuery({ host: "  ", range: "90d", traffic: "all" })).toBe(
    "?range=90d&traffic=all",
  );
});

test("requestsQuery builds filters, range, limit and cursor", () => {
  expect(requestsQuery({ range: "1h" })).toBe("?range=1h");
  expect(
    requestsQuery({
      cursor: "next-page",
      limit: 100,
      path: " /api/payments ",
      range: "24h",
      status: "4xx",
    }),
  ).toBe("?range=24h&status=4xx&path=%2Fapi%2Fpayments&limit=100&cursor=next-page");
  expect(requestsQuery({ cursor: "", path: "   ", range: "7d" })).toBe("?range=7d");
});

test("logEntriesQuery carries cursors, text/level/stream filters and time bounds", () => {
  expect(logEntriesQuery({})).toBe("?");
  expect(
    logEntriesQuery({
      beforeSeq: 20,
      fromMs: 1_700_000_000_000,
      level: "error",
      limit: 500,
      q: " websocket ",
      sinceSeq: 10,
      stream: "stderr",
      toMs: 1_700_000_100_000,
    }),
  ).toBe(
    "?sinceSeq=10&beforeSeq=20&q=websocket&stream=stderr&level=error&fromMs=1700000000000&toMs=1700000100000&limit=500",
  );
});

test("range helpers map UI ranges to lookback ms and hourly metrics windows", () => {
  expect(logRangeMs("1h")).toBe(3_600_000);
  expect(logRangeMs("24h")).toBe(86_400_000);
  expect(logRangeMs("7d")).toBe(604_800_000);
  expect(metricsHoursForRange("24h")).toBe(24);
  expect(metricsHoursForRange("7d")).toBe(168);
  expect(metricsHoursForRange("30d")).toBe(720);
  expect(metricsHoursForRange("90d")).toBe(2160);
});

test("observe calls go same-origin through the proxy with the console CSRF header", async () => {
  globalThis.fetch = stubFetch as unknown as typeof fetch;
  nextBody = {
    range: "7d",
    recording: true,
    series: [],
    top: { browsers: [], countries: [], devices: [], pages: [], referrers: [] },
    totals: { bots: 0, humans: 0, views: 0 },
  };
  await getAnalytics("/api/i/inst-1", "proj/1", { host: "app.example.com", range: "7d" });
  expect(seen[0]?.url).toBe(
    "/api/i/inst-1/projects/proj%2F1/analytics?range=7d&host=app.example.com",
  );
  const headers = new Headers(seen[0]?.init.headers);
  expect(headers.get("x-noite-console")).toBe("1");
  expect(seen[0]?.init.credentials).toBe("same-origin");
  expect(seen[0]?.init.redirect).toBe("error");
});

test("settings write is a PUT with the recording boolean body", async () => {
  globalThis.fetch = stubFetch as unknown as typeof fetch;
  nextBody = { recording: false };
  const result = await putAnalyticsSettings("/api/i/inst-1", "p1", { recording: false });
  expect(result.recording).toBe(false);
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/analytics/settings");
  expect(seen[0]?.init.method).toBe("PUT");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ recording: false }));
  expect(new Headers(seen[0]?.init.headers).get("content-type")).toBe("application/json");
});

test("requests and log entries hit their observe endpoints", async () => {
  globalThis.fetch = stubFetch as unknown as typeof fetch;
  nextBody = { requests: [], nextCursor: "c2" };
  const page = await listRequests("/api/i/inst-1", "p1", {
    range: "24h",
    status: "5xx",
    path: "/api",
    limit: 50,
  });
  expect(page.nextCursor).toBe("c2");
  expect(seen[0]?.url).toBe(
    "/api/i/inst-1/projects/p1/requests?range=24h&status=5xx&path=%2Fapi&limit=50",
  );
  nextBody = [{ body: "hello", seq: 1, stream: "stdout", tsUs: 1000 }];
  const entries = await listLogEntries("/api/i/inst-1", "p1", {
    fromMs: 100,
    limit: 500,
  });
  expect(entries).toHaveLength(1);
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/logs/entries?fromMs=100&limit=500");
});

test("a 404 maps to a not_found RunnerError so pages can name the missing endpoint", async () => {
  globalThis.fetch = stubFetch as unknown as typeof fetch;
  nextStatus = 404;
  nextBody = { code: "not_found", message: "analytics endpoint absent" };
  const error = await getAnalytics("/api/i/inst-1", "p1", { range: "24h" }).catch(
    (caught: unknown) => caught,
  );
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.status).toBe(404);
    expect(error.code).toBe("not_found");
    expect(error.message).toBe("analytics endpoint absent");
  }
});
