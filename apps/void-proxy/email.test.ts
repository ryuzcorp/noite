// /email/send: the proxy forwards the Void runtime request to the runner's
// token-authenticated public email endpoint and preserves its wire response.
/* oxlint-disable anti-slop/no-unsafe-dictionary-type, anti-slop/no-known-value-widening, anti-slop/require-safety-comment-for-type-assertion -- tests shuttle untyped JSON bodies and assert on parsed shapes */
import { describe, expect, test } from "vite-plus/test";

import type { Env, ProxyDeps } from "./src/env.ts";
import {
  buildMime,
  makeEnv,
  mimeBase64,
  post,
  TEST_FROM,
  TEST_PROJECT_ID,
  TEST_TOKEN,
} from "./test-helpers.ts";
import { handleFetch } from "./worker.ts";

const emailEnv = (overrides: Partial<Env> = {}): Env =>
  makeEnv({
    __VOID_API_ORIGIN: "https://api.example.test",
    __VOID_EMAIL_ENABLED: "1",
    ...overrides,
  });

const emailBody = (
  overrides: Record<string, unknown> = {}
): Record<string, unknown> => ({
  from: TEST_FROM,
  idempotencyKey: "idem-1",
  mimeBase64: mimeBase64(buildMime(TEST_FROM)),
  recipients: ["a@example.org"],
  requestId: "req_test_1",
  ...overrides,
});

interface SeenForward {
  url: string;
  init: RequestInit;
}

const fakeRunner = (
  response: Response,
  seen: SeenForward[] = []
): ProxyDeps => ({
  fetchUpstream: (url, init) => {
    seen.push({ url, init });

    return Promise.resolve(response);
  },
});

const celloBody = (
  overrides: Record<string, unknown> = {}
): Record<string, unknown> => ({
  from: TEST_FROM,
  raw: mimeBase64(buildMime(TEST_FROM)),
  to: ["a@example.org"],
  ...overrides,
});

describe("email forwarding", () => {
  test("forwards the exact runtime body and pins the app token headers", async () => {
    const seen: SeenForward[] = [];

    const response = Response.json(
      {
        ok: true,
        ids: [
          {
            recipient: "a@example.org",
            messageId: "m1",
            state: "provider_accepted",
          },
        ],
        operationId: "op-1",
      },
      { headers: { "content-type": "application/json" }, status: 200 }
    );

    const body = emailBody();

    const { status, json } = await post(
      "/email/send",
      body,
      emailEnv({
        __VOID_API_ORIGIN: "https://api.example.test/",
        __VOID_ENVIRONMENT_ID: "env-1",
      }),
      fakeRunner(response, seen)
    );

    expect(status).toBe(200);
    expect(json).toEqual({
      ok: true,
      ids: [
        {
          recipient: "a@example.org",
          messageId: "m1",
          state: "provider_accepted",
        },
      ],
      operationId: "op-1",
    });
    expect(seen).toHaveLength(1);
    expect(seen[0]?.url).toBe("https://api.example.test/void-proxy/email/send");
    expect(seen[0]?.init.method).toBe("POST");
    const headers = seen[0]?.init.headers as Record<string, string>;
    expect(headers["content-type"]).toBe("application/json");
    expect(headers["x-noite-environment-id"]).toBe("env-1");

    const sent = JSON.parse(String(seen[0]?.init.body)) as Record<
      string,
      unknown
    >;

    expect(sent).toMatchObject({
      from: TEST_FROM,
      idempotencyKey: "idem-1",
      projectId: TEST_PROJECT_ID,
      recipients: ["a@example.org"],
      requestId: "req_test_1",
    });
  });

  test("omits the environment header for production fleets", async () => {
    const seen: SeenForward[] = [];
    await post(
      "/email/send",
      emailBody(),
      emailEnv(),
      fakeRunner(new Response("{}", { status: 200 }), seen)
    );
    const headers = seen[0]?.init.headers as Record<string, string>;
    expect("x-noite-environment-id" in headers).toBe(false);
  });

  test("preserves the runner's refusal status and JSON error code", async () => {
    const response = Response.json(
      {
        ok: false,
        error: {
          code: "QUOTA_EXCEEDED",
          message: "email recipient attempt quota exceeded",
        },
        operationId: "op-q",
      },
      { headers: { "content-type": "application/json" }, status: 429 }
    );

    const { status, json } = await post(
      "/email/send",
      emailBody(),
      emailEnv(),
      fakeRunner(response)
    );

    expect(status).toBe(429);
    expect(json).toEqual({
      ok: false,
      error: {
        code: "QUOTA_EXCEEDED",
        message: "email recipient attempt quota exceeded",
      },
      operationId: "op-q",
    });
  });

  test("preserves partial delivery shapes with operationId", async () => {
    const response = Response.json(
      {
        ok: false,
        deliveries: [
          {
            recipient: "a@example.org",
            ok: true,
            messageId: "m1",
            state: "provider_accepted",
          },
          {
            recipient: "b@example.org",
            ok: false,
            error: { code: "UNVERIFIED_DESTINATION", message: "not verified" },
            state: "rejected",
          },
        ],
        operationId: "op-p",
      },
      { headers: { "content-type": "application/json" }, status: 200 }
    );

    const { status, json } = await post(
      "/email/send",
      emailBody({ recipients: ["a@example.org", "b@example.org"] }),
      emailEnv(),
      fakeRunner(response)
    );

    expect(status).toBe(200);
    expect(json).toMatchObject({ ok: false, operationId: "op-p" });
  });

  test("a transport failure answers OUTCOME_UNKNOWN instead of retrying blindly", async () => {
    const deps: ProxyDeps = {
      fetchUpstream: () => Promise.reject(new Error("network down")),
    };

    const { status, json } = await post(
      "/email/send",
      emailBody(),
      emailEnv(),
      deps
    );

    expect(status).toBe(502);
    expect(json).toMatchObject({
      ok: false,
      error: { code: "OUTCOME_UNKNOWN" },
    });
  });

  test("a non-JSON upstream failure becomes UPSTREAM_ERROR", async () => {
    const response = new Response("runner exploded", { status: 500 });

    const { status, json } = await post(
      "/email/send",
      emailBody(),
      emailEnv(),
      fakeRunner(response)
    );

    expect(status).toBe(500);
    expect(json).toMatchObject({
      ok: false,
      error: { code: "UPSTREAM_ERROR", message: "runner exploded" },
    });
  });

  test("email off answers 501 before any forward", async () => {
    let called = false;

    const deps: ProxyDeps = {
      fetchUpstream: () => {
        called = true;

        return Promise.resolve(new Response("{}"));
      },
    };

    const { status, json } = await post(
      "/email/send",
      emailBody(),
      makeEnv(),
      deps
    );

    expect(status).toBe(501);
    expect(json).toEqual({ error: "email not configured" });
    expect(called).toBe(false);
  });

  test("email enabled without an API origin is a 502 misconfiguration", async () => {
    const { status, json } = await post(
      "/email/send",
      emailBody(),
      emailEnv({ __VOID_API_ORIGIN: "" })
    );

    expect(status).toBe(502);
    expect(json).toEqual({ error: "email api origin is not configured" });
  });

  test("still enforces service-binding auth before forwarding", async () => {
    let called = false;

    const deps: ProxyDeps = {
      fetchUpstream: () => {
        called = true;

        return Promise.resolve(new Response("{}"));
      },
    };

    const res = await handleFetch(
      new Request("https://proxy/email/send", {
        body: JSON.stringify({
          aiToken: "wrong",
          projectId: TEST_PROJECT_ID,
          ...emailBody(),
        }),
        headers: { "content-type": "application/json" },
        method: "POST",
      }),
      emailEnv(),
      deps
    );

    expect(res.status).toBe(403);
    expect(await res.json()).toEqual({ error: "invalid project token" });
    expect(called).toBe(false);
  });
});

describe("Cello send_email /send", () => {
  test("maps the Cello shape onto the runner policy path using the proxy's env identity", async () => {
    const seen: SeenForward[] = [];

    const deps = fakeRunner(
      Response.json(
        {
          ids: [
            {
              messageId: "m1",
              recipient: "a@example.org",
              state: "provider_accepted",
            },
          ],
          ok: true,
          operationId: "op-1",
        },
        { headers: { "content-type": "application/json" }, status: 200 }
      ),
      seen
    );

    const body = celloBody();

    const res = await handleFetch(
      new Request("https://proxy/send", {
        body: JSON.stringify(body),
        headers: { "content-type": "application/json" },
        method: "POST",
      }),
      emailEnv(),
      deps
    );

    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({
      ids: [
        {
          messageId: "m1",
          recipient: "a@example.org",
          state: "provider_accepted",
        },
      ],
      ok: true,
      operationId: "op-1",
    });
    expect(seen).toHaveLength(1);
    expect(seen[0]?.url).toBe("https://api.example.test/void-proxy/email/send");

    const sent = JSON.parse(String(seen[0]?.init.body)) as Record<
      string,
      unknown
    >;

    expect(sent).toEqual({
      aiToken: TEST_TOKEN,
      from: TEST_FROM,
      mimeBase64: body.raw,
      projectId: TEST_PROJECT_ID,
      recipients: ["a@example.org"],
    });
  });

  test("flattens a refused sender into {error, message}", async () => {
    const { status, json } = await post(
      "/send",
      celloBody(),
      emailEnv(),
      fakeRunner(
        Response.json(
          {
            error: { code: "INVALID_FROM", message: "sender not allowed" },
            ok: false,
            operationId: "op-from",
          },
          { headers: { "content-type": "application/json" }, status: 403 }
        )
      )
    );

    expect(status).toBe(403);
    expect(json).toEqual({
      error: "INVALID_FROM",
      message: "sender not allowed",
      operationId: "op-from",
    });
  });

  test("flattens an unverified recipient refusal inside a 200 delivery result", async () => {
    const { status, json } = await post(
      "/send",
      celloBody({ to: ["b@example.org"] }),
      emailEnv(),
      fakeRunner(
        Response.json(
          {
            deliveries: [
              {
                error: {
                  code: "UNVERIFIED_DESTINATION",
                  message: "recipient is not verified",
                },
                ok: false,
                recipient: "b@example.org",
                state: "rejected",
              },
            ],
            ok: false,
            operationId: "op-to",
          },
          { headers: { "content-type": "application/json" }, status: 200 }
        )
      )
    );

    expect(status).toBe(403);
    expect(json).toEqual({
      error: "UNVERIFIED_DESTINATION",
      message: "recipient is not verified",
      operationId: "op-to",
    });
  });

  test("preserves a quota refusal as a non-2xx Cello error", async () => {
    const { status, json } = await post(
      "/send",
      celloBody(),
      emailEnv(),
      fakeRunner(
        Response.json(
          {
            error: {
              code: "QUOTA_EXCEEDED",
              message: "email attempt quota exceeded",
            },
            ok: false,
            operationId: "op-q",
          },
          { headers: { "content-type": "application/json" }, status: 429 }
        )
      )
    );

    expect(status).toBe(429);
    expect(json).toEqual({
      error: "QUOTA_EXCEEDED",
      message: "email attempt quota exceeded",
      operationId: "op-q",
    });
  });

  test("preserves an oversize MIME refusal", async () => {
    const { status, json } = await post(
      "/send",
      celloBody(),
      emailEnv(),
      fakeRunner(
        Response.json(
          {
            error: {
              code: "MIME_TOO_LARGE",
              message: "raw MIME exceeds the 5 MiB limit",
            },
            ok: false,
            operationId: "op-size",
          },
          { headers: { "content-type": "application/json" }, status: 413 }
        )
      )
    );

    expect(status).toBe(413);
    expect(json).toEqual({
      error: "MIME_TOO_LARGE",
      message: "raw MIME exceeds the 5 MiB limit",
      operationId: "op-size",
    });
  });

  test("rejects a malformed Cello body before forwarding", async () => {
    let called = false;

    const deps: ProxyDeps = {
      fetchUpstream: () => {
        called = true;

        return Promise.resolve(new Response("{}"));
      },
    };

    const responses = await Promise.all(
      [
        { from: "", raw: "AAAA", to: ["a@example.org"] },
        { from: TEST_FROM, raw: "", to: ["a@example.org"] },
        { from: TEST_FROM, raw: "AAAA", to: [] },
        { from: TEST_FROM, raw: "AAAA", to: "a@example.org" },
      ].map((body) => post("/send", body, emailEnv(), deps))
    );

    for (const { status, json } of responses) {
      expect(status).toBe(400);
      expect(json).toMatchObject({ error: "invalid_request" });
    }

    expect(called).toBe(false);
  });

  test("requires the proxy's env identity before forwarding", async () => {
    let called = false;

    const deps: ProxyDeps = {
      fetchUpstream: () => {
        called = true;

        return Promise.resolve(new Response("{}"));
      },
    };

    const { status, json } = await post(
      "/send",
      celloBody(),
      emailEnv({ __PROJECT_ID: "", __VOID_PROXY_TOKEN: "" }),
      deps
    );

    expect(status).toBe(500);
    expect(json).toMatchObject({ error: "proxy_not_configured" });
    expect(called).toBe(false);
  });

  test("email off answers 501 on /send before any forward", async () => {
    let called = false;

    const deps: ProxyDeps = {
      fetchUpstream: () => {
        called = true;

        return Promise.resolve(new Response("{}"));
      },
    };

    const { status, json } = await post("/send", celloBody(), makeEnv(), deps);

    expect(status).toBe(501);
    expect(json).toMatchObject({ error: "email_not_configured" });
    expect(called).toBe(false);
  });

  test("a transport failure answers a non-2xx OUTCOME_UNKNOWN", async () => {
    const { status, json } = await post("/send", celloBody(), emailEnv(), {
      fetchUpstream: () => Promise.reject(new Error("network down")),
    });

    expect(status).toBe(502);
    expect(json).toMatchObject({ error: "OUTCOME_UNKNOWN" });
  });

  test("keeps the runner operationId on an OUTCOME_UNKNOWN refusal", async () => {
    const { status, json } = await post(
      "/send",
      celloBody(),
      emailEnv(),
      fakeRunner(
        Response.json(
          {
            error: {
              code: "OUTCOME_UNKNOWN",
              message: "email send outcome is unknown; inspect logs",
            },
            ok: false,
            operationId: "op-unknown",
          },
          { headers: { "content-type": "application/json" }, status: 502 }
        )
      )
    );

    expect(status).toBe(502);
    expect(json).toEqual({
      error: "OUTCOME_UNKNOWN",
      message: "email send outcome is unknown; inspect logs",
      operationId: "op-unknown",
    });
  });
});
