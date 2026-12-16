// Shared fakes for the void-proxy tests: in-memory KV, edge cache, and the
// fixed request/auth envelope helpers.
/* oxlint-disable eslint/require-await -- test doubles mirror async platform interfaces */
/* oxlint-disable eslint/max-classes-per-file -- in-memory KV and edge-cache test doubles live together */
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-known-value-widening -- test fakes shuttle untyped JSON bodies */
import type { EdgeCache, Env, IsrKvNamespace, ProxyDeps } from "./src/env.ts";
import { handleFetch } from "./worker.ts";

export const TEST_PROJECT_ID = "proj_test123";
export const TEST_TOKEN = "test-token-0123456789abcdef";
export const TEST_SLUG = "myapp";
export const TEST_DOMAIN = "mail.example.com";
export const TEST_FROM = `${TEST_SLUG}+noreply@${TEST_DOMAIN}`;

export const makeEnv = (overrides: Partial<Env> = {}): Env => ({
  __PROJECT_ID: TEST_PROJECT_ID,
  __VOID_EMAIL_DOMAIN: TEST_DOMAIN,
  __VOID_PROJECT_SLUG: TEST_SLUG,
  __VOID_PROXY_TOKEN: TEST_TOKEN,
  ...overrides,
});

/** POST a JSON body (with valid auth unless overridden) and parse the reply. */
export const post = async (
  path: string,
  body: Record<string, unknown>,
  env: Env,
  deps: ProxyDeps = {}
): Promise<{ status: number; json: unknown }> => {
  const request = new Request(`https://proxy${path}`, {
    body: JSON.stringify({
      aiToken: TEST_TOKEN,
      projectId: TEST_PROJECT_ID,
      ...body,
    }),
    headers: { "content-type": "application/json" },
    method: "POST",
  });

  const response = await handleFetch(request, env, deps);

  return { json: await response.json(), status: response.status };
};

/** In-memory KV implementing the proxy's ISR purge surface. */
export class FakeKv implements IsrKvNamespace {
  readonly store = new Map<string, string>();
  readonly deletes: string[] = [];
  fail: { list?: boolean; delete?: boolean } = {};

  async delete(key: string): Promise<void> {
    if (this.fail.delete) {
      throw new Error("kv boom");
    }

    this.store.delete(key);
    this.deletes.push(key);
  }

  async list(options: {
    prefix?: string;
    cursor?: string;
    limit?: number;
  }): Promise<{
    keys: { name: string }[];
    list_complete: boolean;
    cursor?: string;
  }> {
    if (this.fail.list) {
      throw new Error("kv boom");
    }

    const prefix = options.prefix ?? "";
    const limit = options.limit ?? 1000;

    const names = [...this.store.keys()]
      .filter((k) => k.startsWith(prefix))
      .toSorted();

    const decoded: unknown = options.cursor
      ? JSON.parse(Buffer.from(options.cursor, "base64").toString())
      : "";

    const after = typeof decoded === "string" ? decoded : "";

    const start = names.findIndex((n) => n > after);
    const rest = start === -1 ? [] : names.slice(start, start + limit);
    const done = start === -1 || start + rest.length >= names.length;

    return {
      cursor: done
        ? undefined
        : Buffer.from(JSON.stringify(rest.at(-1))).toString("base64"),
      keys: rest.map((name) => ({ name })),
      list_complete: done,
    };
  }
}

/** In-memory edge cache recording every deleted URL, with failing modes. */
export class FakeCache implements EdgeCache {
  readonly deletes: string[] = [];
  failDelete = false;
  failUrl: ((url: string) => boolean) | null = null;

  async delete(url: string): Promise<boolean> {
    if (this.failDelete || this.failUrl?.(url)) {
      throw new Error("cache boom");
    }

    this.deletes.push(url);

    return true;
  }
}

/** Build a minimal MIME message (CRLF) with a matching `From:` header. */
export const buildMime = (
  from: string,
  extraHeaders: string[] = [],
  body = "hello"
): string => {
  const lines = [
    `From: ${from}`,
    "To: someone@example.org",
    "Subject: test message",
    "Message-ID: <test-1@example.org>",
    "Content-Type: text/plain; charset=utf-8",
    ...extraHeaders,
    "",
    body,
    "",
  ];

  return lines.join("\r\n");
};

export const mimeBase64 = (mime: string): string =>
  Buffer.from(mime, "utf-8").toString("base64");
