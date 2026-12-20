// Stream-reader hardening through the console proxy: a newline-free flood
// fails as `protocol_error` instead of growing the line buffer without bound,
// a reconnect starts with empty framing state, and aborting releases the
// reader.

import { afterEach, expect, test } from "vite-plus/test";

import { readStream, STREAM_MAX_LINE_BYTES } from "./stream.ts";
import { RunnerError } from "./transport.ts";

const realFetch = globalThis.fetch;
const BASE = "/api/i/inst-1";

afterEach(() => {
  globalThis.fetch = realFetch;
});

const sseResponse = (chunks: Array<string>): Response =>
  new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        for (const chunk of chunks) {
          controller.enqueue(new TextEncoder().encode(chunk));
        }
        controller.close();
      },
    }),
    { headers: { "content-type": "text/event-stream" }, status: 200 },
  );

test("a newline-free flood fails as protocol_error", async () => {
  globalThis.fetch = (async () =>
    sseResponse(["x".repeat(STREAM_MAX_LINE_BYTES + 1)])) as unknown as typeof fetch;
  const controller = new AbortController();
  const error = await (async () => {
    try {
      for await (const _frame of readStream(BASE, "/api/v1/events/stream", {
        retries: 0,
        signal: controller.signal,
      })) {
        // No frame should arrive before the cap trips.
      }
      return null;
    } catch (error: unknown) {
      return error;
    }
  })();
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("protocol_error");
  }
});

test("a reconnect starts with empty framing state", async () => {
  let calls = 0;
  globalThis.fetch = (async () => {
    calls += 1;
    return calls === 1 ? sseResponse(["data: par"]) : sseResponse(["data: tial\n\n"]);
  }) as unknown as typeof fetch;
  const controller = new AbortController();
  const frames: Array<{ data: string; event: string }> = [];
  for await (const frame of readStream(BASE, "/api/v1/events/stream", {
    signal: controller.signal,
  })) {
    frames.push(frame);
    break;
  }
  controller.abort();
  expect(calls).toBe(2);
  expect(frames).toEqual([{ data: "tial", event: "message" }]);
});

test("aborting during connect drops the body and ends the stream", async () => {
  let cancelled = false;
  const { promise: constructed, resolve: markConstructed } = Promise.withResolvers<void>();
  globalThis.fetch = (async () =>
    new Response(
      new ReadableStream<Uint8Array>({
        pull() {
          markConstructed();
        },
        cancel() {
          cancelled = true;
        },
      }),
      { headers: { "content-type": "text/event-stream" }, status: 200 },
    )) as unknown as typeof fetch;
  const controller = new AbortController();
  const done = (async () => {
    for await (const _frame of readStream(BASE, "/api/v1/events/stream", {
      signal: controller.signal,
    })) {
      // A never-ending stream yields nothing before the abort.
    }
  })();
  await constructed;
  controller.abort();
  await done;
  expect(cancelled).toBe(true);
});

test("aborting a parked read cancels the reader and ends the stream", async () => {
  let cancelled = false;
  let pulls = 0;
  const { promise: parked, resolve: markParked } = Promise.withResolvers<void>();
  globalThis.fetch = (async () =>
    new Response(
      new ReadableStream<Uint8Array>({
        pull() {
          pulls += 1;
          if (pulls === 2) {
            markParked();
          }
        },
        cancel() {
          cancelled = true;
        },
      }),
      { headers: { "content-type": "text/event-stream" }, status: 200 },
    )) as unknown as typeof fetch;
  const controller = new AbortController();
  const done = (async () => {
    for await (const _frame of readStream(BASE, "/api/v1/events/stream", {
      signal: controller.signal,
    })) {
      // A never-ending stream yields nothing before the abort.
    }
  })();
  await parked;
  controller.abort();
  await done;
  expect(cancelled).toBe(true);
});

test("readStream sends the console CSRF header on its SSE request", async () => {
  const seen: { headers: Headers | null } = { headers: null };
  globalThis.fetch = (async (_url: string | URL | Request, init?: RequestInit) => {
    seen.headers = new Headers(init?.headers);
    return sseResponse(["data: hello\n\n"]);
  }) as unknown as typeof fetch;
  const controller = new AbortController();
  for await (const frame of readStream(BASE, "/api/v1/events/stream", {
    signal: controller.signal,
  })) {
    expect(frame.data).toBe("hello");
    break;
  }
  controller.abort();
  expect(seen.headers?.get("x-noite-console")).toBe("1");
  expect(seen.headers?.get("accept")).toBe("text/event-stream");
});
