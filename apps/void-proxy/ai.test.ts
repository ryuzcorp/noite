// /ai/*: provider envelope round-trips, auth defaults, path guard, error
// mapping, SSE passthrough, /ai/run model map, and the 501 shapes.
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-known-value-widening, anti-slop/require-safety-comment-for-type-assertion -- tests shuttle untyped JSON bodies and assert on parsed shapes */
/* oxlint-disable anti-slop/no-shape-in-symbol-names -- assertions name the Workers AI embeddings wire field `shape` */
import { createServer } from "node:http";

import { describe, expect, test } from "vite-plus/test";

import { PROVIDER_BASE_URLS, PROVIDER_AUTH_DEFAULTS } from "./src/ai.ts";
import type { Env, ProxyDeps } from "./src/env.ts";
import { makeEnv, post } from "./test-helpers.ts";
import { handleFetch } from "./worker.ts";

interface SeenRequest {
  url: string;
  method: string;
  headers: Record<string, string>;
  body: Uint8Array;
}

const startUpstream = async (
  handler: (req: Request, seen: SeenRequest) => Response | Promise<Response>
): Promise<{ url: string; requests: SeenRequest[]; close: () => void }> => {
  const requests: SeenRequest[] = [];

  const server = createServer(async (req, res) => {
    const collected = Promise.withResolvers<Buffer>();
    const chunks: Buffer[] = [];

    req.on("data", (chunk: Buffer) => {
      chunks.push(chunk);
    });
    req.on("end", () => collected.resolve(Buffer.concat(chunks)));
    req.on("error", collected.reject);

    const body = await collected.promise;
    const headers: Record<string, string> = {};

    for (const [key, value] of Object.entries(req.headers)) {
      if (value !== undefined) {
        headers[key] = Array.isArray(value) ? value.join(", ") : value;
      }
    }

    const url = `http://${req.headers.host ?? "127.0.0.1"}${req.url ?? "/"}`;

    const seen: SeenRequest = {
      body: new Uint8Array(body.buffer, body.byteOffset, body.byteLength),
      headers,
      method: req.method ?? "GET",
      url,
    };

    requests.push(seen);

    const requestInit: RequestInit = {
      headers,
      method: seen.method,
    };

    if (seen.body.byteLength > 0) {
      // SAFETY: the view keeps the recorded bytes; RequestInit only rejects
      // ArrayBufferLike-typed views at the type level.
      requestInit.body = new Uint8Array(
        seen.body.buffer as ArrayBuffer,
        seen.body.byteOffset,
        seen.body.byteLength
      );
    }

    const request = new Request(url, requestInit);

    const response = await handler(request, seen);

    res.statusCode = response.status;

    for (const [key, value] of response.headers) {
      res.setHeader(key, value);
    }

    res.end(Buffer.from(await response.arrayBuffer()));
  });

  const listening = Promise.withResolvers<undefined>();
  server.once("error", listening.reject);
  server.listen(0, "127.0.0.1", () => {
    server.off("error", listening.reject);
    listening.resolve(undefined);
  });
  await listening.promise;

  const address = server.address();

  if (address === null || typeof address === "string") {
    throw new Error("upstream server did not bind a TCP port");
  }

  return {
    close: () => {
      server.close();
      server.closeAllConnections();
    },
    requests,
    url: `http://127.0.0.1:${address.port}`,
  };
};

const onlyRequest = (requests: SeenRequest[]): SeenRequest => {
  const [seen] = requests;

  if (!seen) {
    throw new Error("expected one upstream request");
  }

  return seen;
};

/** Route the proxy's upstream fetch at the local fake, recording full URLs. */
const localFetch =
  (
    serverUrl: string,
    seenUrls: string[] = []
  ): ((url: string, init: RequestInit) => Promise<Response>) =>
  (url, init) => {
    seenUrls.push(url);
    const upstream = new URL(url);

    // Node's fetch adds a default `content-type` to primitive bodies; send
    // bytes instead so the fake upstream sees exactly the headers the proxy
    // set (Bun's fetch adds none).
    const body =
      init.body === null ||
      init.body === undefined ||
      typeof init.body === "object"
        ? init.body
        : new TextEncoder().encode(String(init.body));

    return fetch(`${serverUrl}${upstream.pathname}${upstream.search}`, {
      body: body as BodyInit | null | undefined,
      headers: init.headers,
      method: init.method ?? "GET",
    });
  };

const aiEnv = (overrides: Partial<Env> = {}): Env =>
  makeEnv({ NOITE_AI_BASE_URL: "https://ai.example.com/v1", ...overrides });

const providerBody = (
  overrides: Record<string, unknown> = {}
): Record<string, unknown> => ({
  body: { type: "json", value: { messages: [], model: "m" } },
  path: "chat/completions",
  provider: "openai",
  providerKey: "caller-key",
  ...overrides,
});

describe("ai capability gate", () => {
  test("/ai/* without an AI base URL is the platform capability refusal", async () => {
    for (const path of [
      "/ai/provider",
      "/ai/run",
      "/ai/models",
      "/ai/toMarkdown",
    ]) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- sequential cases, each asserted before the next
      const { status, json } = await post(path, providerBody(), makeEnv());
      expect(status).toBe(501);
      expect(json).toEqual({
        capability: "ai",
        error: "platform capability unavailable",
        message: "This Void platform does not enable Workers AI.",
      });
    }
  });

  test("an unusable alias map is a 502 detail", async () => {
    const { status, json } = await post(
      "/ai/run",
      { inputs: { prompt: "hi" }, model: "@cf/x" },
      aiEnv({ NOITE_AI_MODELS: "{nope" })
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "ai model aliases invalid" });
  });
});

describe("/ai/provider validation", () => {
  test("missing fields are 400s with Void's messages", async () => {
    const env = aiEnv();

    for (const [body, error] of [
      [{ path: "x", providerKey: "k" }, "provider required"],
      [{ provider: "openai", providerKey: "k" }, "path required"],
      [{ path: "x", provider: "openai" }, "providerKey required"],
    ] as const) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- sequential cases, each asserted before the next
      const { status, json } = await post("/ai/provider", body, env);
      expect(status).toBe(400);
      expect(json).toEqual({ error });
    }
  });

  test("unknown provider is a 400 (defense in depth; the runtime rejects first)", async () => {
    const { status, json } = await post(
      "/ai/provider",
      providerBody({ provider: "skynet" }),
      aiEnv()
    );

    expect(status).toBe(400);
    expect(json).toEqual({ error: "unknown provider 'skynet'" });
  });

  test.each([
    "https://evil.example.com/x",
    "//evil.example.com/x",
    "ftp://evil.example.com/x",
    "..",
    "../x",
    "a/../../b",
    "a/%2e%2e/b",
    "a/%2E%2E/b",
    "%2e%2e",
    "a\\b",
    "a/%zz/b",
  ])("unsafe path %s is rejected", async (path) => {
    const { status, json } = await post(
      "/ai/provider",
      providerBody({ path }),
      aiEnv()
    );

    expect(status).toBe(400);
    expect(json).toEqual({ error: "path must be relative" });
  });

  test.each([
    "chat/completions",
    "/chat/completions",
    "x?next=..&y=1",
    "v1/files?q=a#b",
  ])("safe path %s passes the guard", async (path) => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const seenUrls: string[] = [];

      const { status } = await post(
        "/ai/provider",
        providerBody({ path }),
        aiEnv(),
        {
          fetchUpstream: localFetch(upstream.url, seenUrls),
        }
      );

      expect(status).toBe(200);
      expect(seenUrls).toHaveLength(1);
    } finally {
      upstream.close();
    }
  });

  test("base-URL map keys match the runtime PROVIDER_KEY_MAP exactly", () => {
    // Hard-coded from Void `packages/void/src/runtime/ai-types.ts`.
    const runtimeProviders = [
      "openai",
      "anthropic",
      "google-ai-studio",
      "groq",
      "mistral",
      "grok",
      "deepseek",
      "openrouter",
      "perplexity",
      "cohere",
      "cerebras",
      "huggingface",
      "replicate",
      "baseten",
      "cartesia",
      "deepgram",
      "elevenlabs",
      "fal",
      "ideogram",
      "parallel",
    ];

    expect(Object.keys(PROVIDER_BASE_URLS).toSorted()).toEqual(
      [...runtimeProviders].toSorted()
    );
  });

  test("auth default table matches the runtime direct-path table", () => {
    // Hard-coded from Void `packages/void/src/runtime/ai.ts`.
    expect(PROVIDER_AUTH_DEFAULTS).toEqual({
      anthropic: { header: "x-api-key", prefix: "" },
      baseten: { header: "authorization", prefix: "Api-Key " },
      cartesia: { header: "x-api-key", prefix: "" },
      deepgram: { header: "authorization", prefix: "Token " },
      elevenlabs: { header: "xi-api-key", prefix: "" },
      fal: { header: "authorization", prefix: "Key " },
      "google-ai-studio": { header: "x-goog-api-key", prefix: "" },
      ideogram: { header: "Api-Key", prefix: "" },
      parallel: { header: "x-api-key", prefix: "" },
    });
  });
});

describe("/ai/provider envelopes", () => {
  test("json envelope round-trips with a json content-type", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const { status } = await post(
        "/ai/provider",
        providerBody({ body: { type: "json", value: { a: 1, b: [1, 2] } } }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(200);
      expect(upstream.requests).toHaveLength(1);
      const seen = onlyRequest(upstream.requests);
      expect(seen.headers["content-type"]).toBe("application/json");
      expect(new TextDecoder().decode(seen.body)).toBe(
        JSON.stringify({ a: 1, b: [1, 2] })
      );
    } finally {
      upstream.close();
    }
  });

  test("text envelope honors its content-type", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      await post(
        "/ai/provider",
        providerBody({
          body: {
            contentType: "application/x-www-form-urlencoded;charset=UTF-8",
            data: "a=1&b=2",
            type: "text",
          },
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );
      const seen = onlyRequest(upstream.requests);
      expect(seen.headers["content-type"]).toBe(
        "application/x-www-form-urlencoded;charset=UTF-8"
      );
      expect(new TextDecoder().decode(seen.body)).toBe("a=1&b=2");
    } finally {
      upstream.close();
    }
  });

  test("base64 envelope arrives as raw bytes", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const raw = new Uint8Array([0, 1, 2, 250, 255]);
      await post(
        "/ai/provider",
        providerBody({
          body: {
            contentType: "audio/wav",
            data: Buffer.from(raw).toString("base64"),
            type: "base64",
          },
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );
      const seen = onlyRequest(upstream.requests);
      expect(seen.headers["content-type"]).toBe("audio/wav");
      expect(seen.body).toEqual(raw);
    } finally {
      upstream.close();
    }
  });

  test("form envelope carries fields and files", async () => {
    const parsed: {
      fields: Record<string, string>;
      files: Record<string, { name: string; type: string; bytes: string }>;
    } = { fields: {}, files: {} };

    const upstream = await startUpstream(async (_req, seen) => {
      // The recorder already consumed the body; re-wrap the raw bytes.
      const clone = new Request("http://upstream.test/", {
        body: seen.body.buffer as ArrayBuffer,
        headers: { "content-type": seen.headers["content-type"] ?? "" },
        method: "POST",
      });

      const form = await clone.formData();
      // NOTE: bun-types declares entries() as string-only, so read by name.
      const note = form.get("note");
      const file = form.get("file");

      if (typeof note !== "string") {
        throw new TypeError("missing form field");
      }

      if (typeof file === "string" || file === null) {
        throw new Error("missing form file");
      }

      parsed.fields = { note };
      parsed.files = {
        file: {
          bytes: new TextDecoder().decode(
            new Uint8Array(await file.arrayBuffer())
          ),
          name: file.name,
          type: file.type,
        },
      };

      return Response.json({ ok: true });
    });

    try {
      const { status } = await post(
        "/ai/provider",
        providerBody({
          body: {
            entries: [
              { name: "note", value: "hi" },
              {
                name: "file",
                value: {
                  __voidFile: true,
                  data: Buffer.from("file-bytes").toString("base64"),
                  name: "n.bin",
                  type: "application/octet-stream",
                },
              },
            ],
            type: "form",
          },
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(200);
      expect(parsed).toEqual({
        fields: { note: "hi" },
        files: {
          file: {
            bytes: "file-bytes",
            name: "n.bin",
            type: "application/octet-stream",
          },
        },
      });
    } finally {
      upstream.close();
    }
  });

  test("none and unknown envelopes send no body", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const deps = { fetchUpstream: localFetch(upstream.url) };
      await post(
        "/ai/provider",
        providerBody({ body: { type: "none" } }),
        aiEnv(),
        deps
      );
      await post(
        "/ai/provider",
        providerBody({ body: { type: "bogus" } }),
        aiEnv(),
        deps
      );
      await post(
        "/ai/provider",
        providerBody({ body: undefined }),
        aiEnv(),
        deps
      );
      expect(upstream.requests).toHaveLength(3);

      for (const seen of upstream.requests) {
        expect(seen.body.byteLength).toBe(0);
      }
    } finally {
      upstream.close();
    }
  });

  test("text envelope keeps the old coercion for non-string fields", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const deps = { fetchUpstream: localFetch(upstream.url) };

      await post(
        "/ai/provider",
        providerBody({ body: { data: 5, type: "text" } }),
        aiEnv(),
        deps
      );
      await post(
        "/ai/provider",
        providerBody({ body: { data: null, type: "text" } }),
        aiEnv(),
        deps
      );
      await post(
        "/ai/provider",
        providerBody({
          body: { contentType: 5, data: "x", type: "text" },
        }),
        aiEnv(),
        deps
      );
      await post(
        "/ai/provider",
        providerBody({
          body: { contentType: false, data: "x", type: "text" },
        }),
        aiEnv(),
        deps
      );

      const [number, empty, header, falsyHeader] = upstream.requests;

      if (!number || !empty || !header || !falsyHeader) {
        throw new Error("expected four upstream requests");
      }

      expect(new TextDecoder().decode(number.body)).toBe("5");
      expect(number.headers["content-type"]).toBeUndefined();
      expect(empty.body.byteLength).toBe(0);
      expect(header.headers["content-type"]).toBe("5");
      expect(falsyHeader.headers["content-type"]).toBeUndefined();
    } finally {
      upstream.close();
    }
  });

  test("form envelope keeps the old coercion for non-string name and value", async () => {
    const received: { name: string; value: string }[] = [];

    const upstream = await startUpstream(async (_req, seen) => {
      const clone = new Request("http://upstream.test/", {
        body: seen.body.buffer as ArrayBuffer,
        headers: { "content-type": seen.headers["content-type"] ?? "" },
        method: "POST",
      });

      const form = await clone.formData();
      const value = form.get("5");

      received.push({
        name: "5",
        value: typeof value === "string" ? value : "",
      });

      return Response.json({ ok: true });
    });

    try {
      const { status } = await post(
        "/ai/provider",
        providerBody({
          body: { entries: [{ name: 5, value: 6 }], type: "form" },
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(200);
      expect(received).toEqual([{ name: "5", value: "6" }]);
    } finally {
      upstream.close();
    }
  });

  test("base64 envelope coerces a non-string payload through atob", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const { status } = await post(
        "/ai/provider",
        providerBody({ body: { data: 1234, type: "base64" } }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(200);

      const expected = Uint8Array.from(
        atob("1234"),
        (ch) => ch.codePointAt(0) ?? 0
      );

      expect(onlyRequest(upstream.requests).body).toEqual(expected);
    } finally {
      upstream.close();
    }
  });

  test("a non-iterable form entries value keeps the old 502", async () => {
    const { status, json } = await post(
      "/ai/provider",
      providerBody({ body: { entries: 5, type: "form" } }),
      aiEnv()
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "upstream error" });
  });

  test("a null form entry keeps the old 502", async () => {
    const { status, json } = await post(
      "/ai/provider",
      providerBody({ body: { entries: [null], type: "form" } }),
      aiEnv()
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "upstream error" });
  });

  test("invalid file base64 is a 400", async () => {
    // oxlint-disable-next-line eslint/no-await-in-loop -- sequential cases, each asserted before the next
    const { status, json } = await post(
      "/ai/provider",
      providerBody({
        body: {
          entries: [
            { name: "f", value: { __voidFile: true, data: "!!!", name: "n" } },
          ],
          type: "form",
        },
      }),
      aiEnv()
    );

    expect(status).toBe(400);
    expect(json).toEqual({ error: "invalid file data" });
  });

  test("method passes through (default POST)", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const deps = { fetchUpstream: localFetch(upstream.url) };
      await post("/ai/provider", providerBody({}), aiEnv(), deps);
      await post(
        "/ai/provider",
        providerBody({ body: { type: "none" }, method: "GET" }),
        aiEnv(),
        deps
      );
      expect(upstream.requests.map((r) => r.method)).toEqual(["POST", "GET"]);
    } finally {
      upstream.close();
    }
  });

  test("caller headers forward; content-type override wins", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      await post(
        "/ai/provider",
        providerBody({
          body: { type: "json", value: {} },
          headers: {
            "content-type": "application/vnd.custom+json",
            ignored: 42,
            "x-custom": "yes",
          },
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );
      const seen = onlyRequest(upstream.requests);
      expect(seen.headers["x-custom"]).toBe("yes");
      expect(seen.headers["content-type"]).toBe("application/vnd.custom+json");
      expect(seen.headers["ignored"]).toBeUndefined();
    } finally {
      upstream.close();
    }
  });
});

describe("/ai/provider auth headers", () => {
  const cases: [string, string, string][] = [
    ["openai", "authorization", "Bearer caller-key"],
    ["anthropic", "x-api-key", "caller-key"],
    ["google-ai-studio", "x-goog-api-key", "caller-key"],
    ["deepgram", "authorization", "Token caller-key"],
    ["fal", "authorization", "Key caller-key"],
    ["cartesia", "x-api-key", "caller-key"],
    ["baseten", "authorization", "Api-Key caller-key"],
    ["ideogram", "api-key", "caller-key"],
    ["parallel", "x-api-key", "caller-key"],
    ["elevenlabs", "xi-api-key", "caller-key"],
    ["groq", "authorization", "Bearer caller-key"],
  ];

  for (const [provider, header, value] of cases) {
    test(`${provider} defaults to ${header}`, async () => {
      const upstream = await startUpstream(() => Response.json({ ok: true }));

      try {
        await post("/ai/provider", providerBody({ provider }), aiEnv(), {
          fetchUpstream: localFetch(upstream.url),
        });
        expect(onlyRequest(upstream.requests).headers[header]).toBe(value);
      } finally {
        upstream.close();
      }
    });
  }

  test("caller apiKeyHeader/apiKeyPrefix overrides win", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      await post(
        "/ai/provider",
        providerBody({
          apiKeyHeader: "x-mine",
          apiKeyPrefix: "Mine ",
          provider: "anthropic",
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );
      const { headers } = onlyRequest(upstream.requests);
      expect(headers["x-mine"]).toBe("Mine caller-key");
      expect(headers["x-api-key"]).toBeUndefined();
    } finally {
      upstream.close();
    }
  });

  test("requests hit the native base URL for the provider", async () => {
    const upstream = await startUpstream(() => Response.json({ ok: true }));

    try {
      const seenUrls: string[] = [];
      await post(
        "/ai/provider",
        providerBody({ path: "/messages", provider: "anthropic" }),
        aiEnv(),
        {
          fetchUpstream: localFetch(upstream.url, seenUrls),
        }
      );
      expect(seenUrls).toEqual(["https://api.anthropic.com/v1/messages"]);
    } finally {
      upstream.close();
    }
  });
});

describe("/ai/provider responses", () => {
  test("upstream 429 becomes the UsageLimit wire shape", async () => {
    const upstream = await startUpstream(() =>
      Response.json(
        { error: { message: "slow down" } },
        { headers: { "retry-after": "30" }, status: 429 }
      )
    );

    try {
      const res = await handleFetch(
        new Request("https://proxy/ai/provider", {
          body: JSON.stringify({
            aiToken: "test-token-0123456789abcdef",
            projectId: "proj_test123",
            ...providerBody(),
          }),
          headers: { "content-type": "application/json" },
          method: "POST",
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(res.status).toBe(429);
      expect(res.headers.get("cache-control")).toBe("no-store");
      expect(res.headers.get("retry-after")).toBe("30");
      expect(await res.json()).toMatchObject({
        code: "usage_limit",
        message: "AI usage limit exceeded.",
        reason: "rate_limit",
        resource: "ai",
      });
    } finally {
      upstream.close();
    }
  });

  test("upstream text errors pass through as {error}", async () => {
    const upstream = await startUpstream(
      () => new Response("boom", { status: 500 })
    );

    try {
      const { status, json } = await post(
        "/ai/provider",
        providerBody({}),
        aiEnv(),
        {
          fetchUpstream: localFetch(upstream.url),
        }
      );

      expect(status).toBe(500);
      expect(json).toEqual({ error: "boom" });
    } finally {
      upstream.close();
    }
  });

  test("success keeps status plus content-type/cache-control only", async () => {
    const upstream = await startUpstream(() =>
      Response.json(
        { hello: "world" },
        {
          headers: { "cache-control": "max-age=60", "x-custom": "drop-me" },
          status: 201,
        }
      )
    );

    try {
      const { status, json } = await post(
        "/ai/provider",
        providerBody({}),
        aiEnv(),
        {
          fetchUpstream: localFetch(upstream.url),
        }
      );

      expect(status).toBe(201);
      expect(json).toEqual({ hello: "world" });
    } finally {
      upstream.close();
    }
  });

  test("SSE bytes stream through untouched", async () => {
    const frames = [
      'data: {"a":1}\n\n',
      'data: {"b":2}\n\n',
      "data: [DONE]\n\n",
    ];

    const upstream = await startUpstream(
      () =>
        new Response(
          new ReadableStream({
            start(controller) {
              for (const frame of frames) {
                controller.enqueue(new TextEncoder().encode(frame));
              }

              controller.close();
            },
          }),
          { headers: { "content-type": "text/event-stream" } }
        )
    );

    try {
      const deps = { fetchUpstream: localFetch(upstream.url) };

      const req = new Request("https://proxy/ai/provider", {
        body: JSON.stringify({
          aiToken: "test-token-0123456789abcdef",
          projectId: "proj_test123",
          ...providerBody({}),
        }),
        headers: { "content-type": "application/json" },
        method: "POST",
      });

      const res = await handleFetch(req, aiEnv(), deps);
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe("text/event-stream");
      expect(await res.text()).toBe(frames.join(""));
    } finally {
      upstream.close();
    }
  });

  test("upstream transport failure is a 502", async () => {
    const { status, json } = await post(
      "/ai/provider",
      providerBody({}),
      aiEnv(),
      {
        fetchUpstream: () => Promise.reject(new Error("dial failed")),
      }
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "upstream error" });
  });
});

const WORKERS_CHAT = "@cf/meta/llama-3.3-70b-instruct-fp8-fast";
const GATEWAY_CHAT = "openai/gpt-4.1-mini";

const sseFetch = (frames: readonly string[]) => (): Promise<Response> =>
  Promise.resolve(
    new Response(
      new ReadableStream({
        start(controller) {
          for (const frame of frames) {
            controller.enqueue(new TextEncoder().encode(frame));
          }

          controller.close();
        },
      }),
      { headers: { "content-type": "text/event-stream" } }
    )
  );

const failingSseFetch = (firstFrame: string) => (): Promise<Response> => {
  let pulls = 0;

  return Promise.resolve(
    new Response(
      new ReadableStream({
        pull(controller) {
          if (pulls === 0) {
            pulls += 1;
            controller.enqueue(new TextEncoder().encode(firstFrame));

            return;
          }

          controller.error(new Error("upstream reset"));
        },
      }),
      { headers: { "content-type": "text/event-stream" } }
    )
  );
};

const postRun = (
  env: Env,
  body: Record<string, unknown>,
  deps: ProxyDeps = {}
): Promise<Response> =>
  handleFetch(
    new Request("https://proxy/ai/run", {
      body: JSON.stringify({
        aiToken: "test-token-0123456789abcdef",
        projectId: "proj_test123",
        ...body,
      }),
      headers: { "content-type": "application/json" },
      method: "POST",
    }),
    env,
    deps
  );

describe("/ai/run", () => {
  test("missing model is a 400", async () => {
    const { status, json } = await post("/ai/run", { inputs: {} }, aiEnv());
    expect(status).toBe(400);
    expect(json).toEqual({ error: "model required" });
  });

  test("in-fleet callers without body credentials use the proxy env identity", async () => {
    const upstream = await startUpstream(() =>
      Response.json({
        choices: [{ message: { content: "pong", role: "assistant" } }],
      })
    );

    try {
      const response = await handleFetch(
        new Request("https://proxy/ai/run", {
          body: JSON.stringify({
            inputs: { prompt: "ping" },
            model: WORKERS_CHAT,
          }),
          headers: { "content-type": "application/json" },
          method: "POST",
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(response.status).toBe(200);
      expect(await response.json()).toEqual({ response: "pong" });
    } finally {
      upstream.close();
    }
  });

  test("Workers AI chat maps the OpenAI response and forwards tools/JSON mode", async () => {
    const upstream = await startUpstream(() =>
      Response.json({
        choices: [
          {
            message: {
              content: '{"ok":true}',
              role: "assistant",
              tool_calls: [
                {
                  function: { arguments: '{"q":"x"}', name: "lookup" },
                  id: "call_1",
                  type: "function",
                },
              ],
            },
          },
        ],
        usage: { completion_tokens: 2, prompt_tokens: 1, total_tokens: 3 },
      })
    );

    try {
      const seenUrls: string[] = [];

      const { status, json } = await post(
        "/ai/run",
        {
          inputs: {
            max_tokens: 50,
            messages: [{ content: "hi", role: "user" }],
            response_format: { type: "json_object" },
            temperature: 0.2,
            tool_choice: { name: "lookup" },
            tools: [
              {
                description: "Look up",
                name: "lookup",
                parameters: {
                  properties: { q: { type: "string" } },
                  type: "object",
                },
              },
            ],
          },
          model: WORKERS_CHAT,
        },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url, seenUrls) }
      );

      expect(status).toBe(200);
      expect(json).toEqual({
        response: '{"ok":true}',
        tool_calls: [{ arguments: { q: "x" }, name: "lookup" }],
        usage: { completion_tokens: 2, prompt_tokens: 1, total_tokens: 3 },
      });
      expect(seenUrls).toEqual(["https://ai.example.com/v1/chat/completions"]);
      const seen = onlyRequest(upstream.requests);
      expect(JSON.parse(new TextDecoder().decode(seen.body))).toEqual({
        max_tokens: 50,
        messages: [{ content: "hi", role: "user" }],
        model: WORKERS_CHAT,
        response_format: { type: "json_object" },
        temperature: 0.2,
        tool_choice: { function: { name: "lookup" }, type: "function" },
        tools: [
          {
            function: {
              description: "Look up",
              name: "lookup",
              parameters: {
                properties: { q: { type: "string" } },
                type: "object",
              },
            },
            type: "function",
          },
        ],
      });
    } finally {
      upstream.close();
    }
  });

  test("gateway chat wraps prompt and returns the OpenAI shape unchanged", async () => {
    const openAiResponse = {
      choices: [{ index: 0, message: { content: "Hello", role: "assistant" } }],
      created: 123,
      id: "chatcmpl-1",
      model: GATEWAY_CHAT,
      object: "chat.completion",
      usage: { completion_tokens: 1, prompt_tokens: 1, total_tokens: 2 },
    };

    const upstream = await startUpstream(() => Response.json(openAiResponse));

    try {
      const { status, json } = await post(
        "/ai/run",
        { inputs: { prompt: "Hello" }, model: GATEWAY_CHAT },
        aiEnv({ NOITE_AI_API_KEY: "operator-secret" }),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(200);
      expect(json).toEqual(openAiResponse);
      const seen = onlyRequest(upstream.requests);
      expect(seen.headers.authorization).toBe("Bearer operator-secret");
      expect(JSON.parse(new TextDecoder().decode(seen.body))).toEqual({
        messages: [{ content: "Hello", role: "user" }],
        model: GATEWAY_CHAT,
      });
    } finally {
      upstream.close();
    }
  });

  test("alias-resolved names decide the family and upstream model", async () => {
    const upstream = await startUpstream(() =>
      Response.json({
        choices: [{ message: { content: "aliased", role: "assistant" } }],
      })
    );

    try {
      const env = aiEnv({
        NOITE_AI_MODELS: JSON.stringify({
          "@cf/alias-to-gateway": GATEWAY_CHAT,
          "custom/alias-to-worker": "@cf/resolved-worker",
        }),
      });

      const gateway = await post(
        "/ai/run",
        {
          inputs: { messages: [{ content: "hi", role: "user" }] },
          model: "@cf/alias-to-gateway",
        },
        env,
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(gateway.status).toBe(200);
      expect(gateway.json).toEqual({
        choices: [{ message: { content: "aliased", role: "assistant" } }],
      });

      const worker = await post(
        "/ai/run",
        {
          inputs: { messages: [{ content: "hi", role: "user" }] },
          model: "custom/alias-to-worker",
        },
        env,
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(worker.status).toBe(200);
      expect(worker.json).toEqual({ response: "aliased" });

      const models = upstream.requests.map((request) => {
        const body = JSON.parse(new TextDecoder().decode(request.body)) as {
          model: string;
        };

        return body.model;
      });

      expect(models).toEqual([GATEWAY_CHAT, "@cf/resolved-worker"]);
    } finally {
      upstream.close();
    }
  });

  test("Workers AI streaming emits Workers AI SSE", async () => {
    const env = aiEnv();

    const res = await postRun(
      env,
      {
        inputs: { messages: [{ content: "hi", role: "user" }], stream: true },
        model: WORKERS_CHAT,
      },
      {
        fetchUpstream: sseFetch([
          'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n',
          'data: {"choices":[{"delta":{"content":"lo"}}]}\n\n',
          "data: [DONE]\n\n",
        ]),
      }
    );

    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("text/event-stream");
    expect(await res.text()).toBe(
      'data: {"response":"Hel"}\n\n' +
        'data: {"response":"lo"}\n\n' +
        "data: [DONE]\n\n"
    );
  });

  test("gateway streaming keeps OpenAI SSE bytes unchanged", async () => {
    const frames = [
      'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n',
      'data: {"choices":[{"delta":{"content":"lo"}}]}\n\n',
      "data: [DONE]\n\n",
    ];

    const res = await postRun(
      aiEnv(),
      {
        inputs: { messages: [{ content: "hi", role: "user" }], stream: true },
        model: GATEWAY_CHAT,
      },
      { fetchUpstream: sseFetch(frames) }
    );

    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("text/event-stream");
    expect(await res.text()).toBe(frames.join(""));
  });

  test("unterminated Workers SSE line over 1 MiB emits void:error and cancels upstream", async () => {
    const huge = `data: ${"x".repeat(1_048_576)}`;
    let cancelled = false;

    const res = await postRun(
      aiEnv(),
      {
        inputs: { messages: [{ content: "hi", role: "user" }], stream: true },
        model: WORKERS_CHAT,
      },
      {
        fetchUpstream: () =>
          Promise.resolve(
            new Response(
              new ReadableStream({
                cancel() {
                  cancelled = true;
                },
                start(controller) {
                  controller.enqueue(new TextEncoder().encode(huge));
                },
              }),
              { headers: { "content-type": "text/event-stream" } }
            )
          ),
      }
    );

    expect(res.status).toBe(200);
    expect(await res.text()).toBe(
      'event: void:error\ndata: {"message":"Generation was interrupted. Please try again."}\n\n'
    );
    expect(cancelled).toBe(true);
  });

  test.each([
    [WORKERS_CHAT, 'data: {"response":"Hel"}\n\n'],
    [GATEWAY_CHAT, 'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'],
  ])(
    "mid-stream failure on %s ends with the terminal void:error event",
    async (model, firstFrame) => {
      const res = await postRun(
        aiEnv(),
        {
          inputs: { messages: [{ content: "hi", role: "user" }], stream: true },
          model,
        },
        {
          fetchUpstream: failingSseFetch(
            'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'
          ),
        }
      );

      expect(res.status).toBe(200);
      const text = await res.text();
      expect(text).toContain(firstFrame);
      expect(
        text.endsWith(
          'event: void:error\ndata: {"message":"Generation was interrupted. Please try again."}\n\n'
        )
      ).toBe(true);
      expect(text).not.toContain("data: [DONE]");
    }
  );

  test("upstream 429 becomes the UsageLimit wire shape", async () => {
    const upstream = await startUpstream(() =>
      Response.json(
        { error: { message: "quota" } },
        { headers: { "retry-after": "30" }, status: 429 }
      )
    );

    try {
      const res = await handleFetch(
        new Request("https://proxy/ai/run", {
          body: JSON.stringify({
            aiToken: "test-token-0123456789abcdef",
            inputs: { messages: [] },
            model: GATEWAY_CHAT,
            projectId: "proj_test123",
          }),
          headers: { "content-type": "application/json" },
          method: "POST",
        }),
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(res.status).toBe(429);
      expect(res.headers.get("cache-control")).toBe("no-store");
      expect(await res.json()).toMatchObject({
        code: "usage_limit",
        message: "AI usage limit exceeded.",
        reason: "rate_limit",
        resource: "ai",
      });
      expect(res.headers.get("retry-after")).toBe("30");
    } finally {
      upstream.close();
    }
  });

  test("embedding inputs call /embeddings and return {shape,data}", async () => {
    const upstream = await startUpstream(() =>
      Response.json({
        data: [
          { embedding: [4, 5, 6], index: 1, object: "embedding" },
          { embedding: [1, 2, 3], index: 0, object: "embedding" },
        ],
        model: "@cf/baai/bge-base-en-v1.5",
        object: "list",
      })
    );

    try {
      const seenUrls: string[] = [];

      const { status, json } = await post(
        "/ai/run",
        {
          inputs: { text: ["a", "b"] },
          model: "@cf/baai/bge-base-en-v1.5",
        },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url, seenUrls) }
      );

      expect(status).toBe(200);
      expect(json).toEqual({
        data: [
          [1, 2, 3],
          [4, 5, 6],
        ],
        shape: [2, 3],
      });
      expect(seenUrls).toEqual(["https://ai.example.com/v1/embeddings"]);
      expect(
        JSON.parse(
          new TextDecoder().decode(onlyRequest(upstream.requests).body)
        )
      ).toEqual({
        input: ["a", "b"],
        model: "@cf/baai/bge-base-en-v1.5",
      });
    } finally {
      upstream.close();
    }
  });

  test("image models call /images/generations and return image bytes", async () => {
    const imageBytes = new TextEncoder().encode("PNGDATA");

    const upstream = await startUpstream(() =>
      Response.json({
        data: [{ b64_json: Buffer.from(imageBytes).toString("base64") }],
      })
    );

    try {
      const seenUrls: string[] = [];

      const res = await postRun(
        aiEnv(),
        {
          inputs: { prompt: "a cat", size: "512x512" },
          model: "openai/dall-e-3",
        },
        { fetchUpstream: localFetch(upstream.url, seenUrls) }
      );

      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toBe("image/png");
      expect(new Uint8Array(await res.arrayBuffer())).toEqual(imageBytes);
      expect(seenUrls).toEqual([
        "https://ai.example.com/v1/images/generations",
      ]);
      expect(
        JSON.parse(
          new TextDecoder().decode(onlyRequest(upstream.requests).body)
        )
      ).toEqual({
        model: "openai/dall-e-3",
        prompt: "a cat",
        response_format: "b64_json",
        size: "512x512",
      });
    } finally {
      upstream.close();
    }
  });

  test("upstream non-429 errors pass through", async () => {
    const upstream = await startUpstream(() =>
      Response.json(
        { error: { message: "bad key", type: "auth" } },
        { status: 401 }
      )
    );

    try {
      const { status, json } = await post(
        "/ai/run",
        { inputs: { messages: [] }, model: WORKERS_CHAT },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(401);
      expect(json).toEqual({ error: { message: "bad key", type: "auth" } });
    } finally {
      upstream.close();
    }
  });

  test("upstream transport failure is a 502", async () => {
    const { status, json } = await post(
      "/ai/run",
      { inputs: { messages: [] }, model: WORKERS_CHAT },
      aiEnv(),
      { fetchUpstream: () => Promise.reject(new Error("dial failed")) }
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "upstream error" });
  });
});

describe("/ai/models", () => {
  const modelList = {
    data: [
      { id: "gpt-4o", name: "GPT-4o", owned_by: "openai" },
      { id: "text-embedding-3-small" },
      { id: "openai/dall-e-3" },
    ],
  };

  test("maps GET /models to the Cloudflare model list shape and honors task", async () => {
    const upstream = await startUpstream(() => Response.json(modelList));

    try {
      const seenUrls: string[] = [];

      const all = await post(
        "/ai/models",
        { inputs: {} },
        aiEnv({ NOITE_AI_API_KEY: "operator-secret" }),
        { fetchUpstream: localFetch(upstream.url, seenUrls) }
      );

      expect(all.status).toBe(200);
      expect(seenUrls).toEqual(["https://ai.example.com/v1/models"]);
      expect(onlyRequest(upstream.requests).method).toBe("GET");
      expect(onlyRequest(upstream.requests).headers.authorization).toBe(
        "Bearer operator-secret"
      );
      expect(all.json).toEqual([
        {
          description: "",
          id: "gpt-4o",
          name: "GPT-4o",
          properties: [],
          source: 1,
          tags: [],
          task: {
            description: "Generates text from prompts and conversations.",
            id: "text-generation",
            name: "Text Generation",
          },
        },
        {
          description: "",
          id: "text-embedding-3-small",
          name: "text-embedding-3-small",
          properties: [],
          source: 1,
          tags: [],
          task: {
            description: "Generates vector embeddings from text.",
            id: "text-embeddings",
            name: "Text Embeddings",
          },
        },
        {
          description: "",
          id: "openai/dall-e-3",
          name: "openai/dall-e-3",
          properties: [],
          source: 1,
          tags: [],
          task: {
            description: "Generates images from text prompts.",
            id: "text-to-image",
            name: "Text-to-Image",
          },
        },
      ]);

      const textOnly = await post(
        "/ai/models",
        { inputs: { task: "Text Generation" } },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(textOnly.status).toBe(200);
      expect(textOnly.json).toEqual([
        expect.objectContaining({ id: "gpt-4o" }),
      ]);

      const imageOnly = await post(
        "/ai/models",
        { inputs: { task: "text-to-image" } },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(imageOnly.status).toBe(200);
      expect(imageOnly.json).toEqual([
        expect.objectContaining({ id: "openai/dall-e-3" }),
      ]);
    } finally {
      upstream.close();
    }
  });

  test("upstream 429 becomes UsageLimit", async () => {
    const upstream = await startUpstream(() =>
      Response.json({}, { status: 429 })
    );

    try {
      const { status, json } = await post(
        "/ai/models",
        { inputs: {} },
        aiEnv(),
        { fetchUpstream: localFetch(upstream.url) }
      );

      expect(status).toBe(429);
      expect(json).toMatchObject({
        code: "usage_limit",
        resource: "ai",
      });
    } finally {
      upstream.close();
    }
  });
});

describe("/ai/toMarkdown", () => {
  test("converts text, markdown, HTML, CSV and JSON locally", async () => {
    const { status, json } = await post(
      "/ai/toMarkdown",
      {
        inputs: [
          { blob: "plain text", name: "a.txt" },
          { blob: "# Heading", name: "b.md" },
          {
            blob: '<h1>Title</h1><p>Hello <strong>world</strong> <a href="https://example.com">link</a></p>',
            name: "c.html",
          },
          { blob: "name,age\nAlice,30\nBob,40", name: "d.csv" },
          { blob: '{"a":1}', name: "e.json", mimeType: "application/json" },
        ],
      },
      aiEnv()
    );

    expect(status).toBe(200);
    expect(json).toEqual([
      expect.objectContaining({
        data: "plain text",
        format: "markdown",
        mimeType: "text/plain",
        name: "a.txt",
      }),
      expect.objectContaining({ data: "# Heading", mimeType: "text/markdown" }),
      expect.objectContaining({
        data: "# Title\n\nHello **world** [link](https://example.com)",
        mimeType: "text/html",
      }),
      expect.objectContaining({
        data: "| name | age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 40 |\n",
        mimeType: "text/csv",
      }),
      expect.objectContaining({
        data: '```json\n{\n  "a": 1\n}\n```',
        mimeType: "application/json",
      }),
    ]);
  });

  test("accepts a single document and data URL/base64 blobs", async () => {
    const { status, json } = await post(
      "/ai/toMarkdown",
      {
        inputs: {
          blob: `data:text/csv;base64,${Buffer.from("a,b\n1,2").toString("base64")}`,
          name: "sheet.csv",
        },
      },
      aiEnv()
    );

    expect(status).toBe(200);
    expect(json).toEqual(
      expect.objectContaining({
        data: "| a | b |\n| --- | --- |\n| 1 | 2 |\n",
      })
    );
  });

  test("refuses unsupported documents with a clear JSON error", async () => {
    const { status, json } = await post(
      "/ai/toMarkdown",
      {
        inputs: [
          {
            blob: "%PDF-1.7",
            mimeType: "application/pdf",
            name: "report.pdf",
          },
        ],
      },
      aiEnv()
    );

    expect(status).toBe(415);
    expect(json).toEqual({
      error: "unsupported file type",
      message:
        "toMarkdown supports text, Markdown, HTML, CSV and JSON only; cannot convert application/pdf (report.pdf)",
    });
  });

  test("refuses invalid JSON and unserializable blobs", async () => {
    const badJson = await post(
      "/ai/toMarkdown",
      { inputs: [{ blob: "{nope", name: "bad.json" }] },
      aiEnv()
    );

    expect(badJson.status).toBe(400);
    expect(badJson.json).toEqual({
      error: "invalid toMarkdown input",
      message: "toMarkdown cannot parse JSON document bad.json",
    });

    const emptyBlob = await post(
      "/ai/toMarkdown",
      { inputs: [{ blob: {}, name: "x.txt" }] },
      aiEnv()
    );

    expect(emptyBlob.status).toBe(400);
    expect(emptyBlob.json).toEqual({
      error: "invalid toMarkdown input",
      message:
        "toMarkdown input x.txt has no readable text; send the document as a string, data URL or base64 payload",
    });
  });
});

describe("AI upstream redirects", () => {
  test.each([
    ["chat run", "/ai/run", { inputs: { messages: [] }, model: WORKERS_CHAT }],
    [
      "embeddings run",
      "/ai/run",
      { inputs: { text: "hi" }, model: "text-embedding-3-small" },
    ],
    [
      "image run",
      "/ai/run",
      { inputs: { prompt: "a cat" }, model: "openai/dall-e-3" },
    ],
    ["models", "/ai/models", { inputs: {} }],
    ["provider", "/ai/provider", providerBody()],
  ])(
    "%s refuses 3xx with a clear JSON error and manual redirect",
    async (_name, path, body) => {
      let redirect: RequestRedirect | undefined;

      const { status, json } = await post(
        path,
        body,
        aiEnv({ NOITE_AI_API_KEY: "operator-secret" }),
        {
          fetchUpstream: (_url, { redirect: value }) => {
            redirect = value;

            return Promise.resolve(
              new Response(null, {
                headers: { location: "https://attacker.example/steal" },
                status: 302,
              })
            );
          },
        }
      );

      expect(redirect).toBe("manual");
      expect(status).toBe(502);
      expect(json).toEqual({
        error: "upstream redirect refused",
        message: expect.stringContaining("HTTP 302"),
      });
    }
  );
});
