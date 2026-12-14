// Stream-reader hardening: a newline-free flood fails as `protocol_error`
// instead of growing the line buffer without bound, a reconnect starts with
// empty framing state, and aborting releases the reader.

import { afterEach, expect, test } from "vite-plus/test";

import { readStream, RunnerError, STREAM_MAX_LINE_BYTES } from "./runner.ts";
import { clearSession, setSession } from "./session.ts";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
  clearSession();
});

const pair = (): void => {
  setSession(
    {
      kind: "pairing",
      expiresAt: null,
      grantId: "grant-1",
      principalId: "agent",
      runnerUrl: "https://runner.example",
      scope: "project:read",
      scopes: ["project:read"],
      resource: null,
    },
    "secret-grant",
  );
};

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
  pair();
  globalThis.fetch = (async () =>
    sseResponse(["x".repeat(STREAM_MAX_LINE_BYTES + 1)])) as unknown as typeof fetch;
  const controller = new AbortController();
  const error = await (async () => {
    try {
      for await (const _frame of readStream("https://runner.example", "/api/v1/events/stream", {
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
  pair();
  let calls = 0;
  globalThis.fetch = (async () => {
    calls += 1;
    return calls === 1 ? sseResponse(["data: par"]) : sseResponse(["data: tial\n\n"]);
  }) as unknown as typeof fetch;
  const controller = new AbortController();
  const frames: Array<{ data: string; event: string }> = [];
  for await (const frame of readStream("https://runner.example", "/api/v1/events/stream", {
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
  pair();
  let cancelled = false;
  // The construction pull fires while the generator is still awaiting the
  // fetch, so the abort below always lands during connect — before the
  // abort listener below the reader even exists.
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
    for await (const _frame of readStream("https://runner.example", "/api/v1/events/stream", {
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
  pair();
  let cancelled = false;
  let pulls = 0;
  // The construction pull is pulls === 1; the read() pull is pulls === 2,
  // at which point the read is pending with no data queued.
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
    for await (const _frame of readStream("https://runner.example", "/api/v1/events/stream", {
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
