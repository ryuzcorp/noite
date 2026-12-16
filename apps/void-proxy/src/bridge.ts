import { handleAiToMarkdown } from "./ai-markdown.ts";
import { handleAiModels } from "./ai-models.ts";
import { aiGate } from "./ai-utils.ts";
/**
 * Local HTTP bridge for `void dev` on a linked project (`runner-side
 * /ai/*`). The runner launches this file with Bun, bound to loopback with a
 * per-request token, and forwards the authenticated `/ai/*` request to the
 * same handlers the deployed proxy worker uses. Never deployed as a Worker
 * (nothing imports it from `worker.ts`; the runner embeds it beside the
 * proxy sources).
 */
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: request bodies are untrusted JSON */
import { handleAiProvider, handleAiRun } from "./ai.ts";
import { isRecord, json, timingSafeEqual } from "./auth.ts";
import { readProxyConfig } from "./config.ts";
import type { Env } from "./env.ts";

const bridgeToken = process.env.NOITE_AI_BRIDGE_TOKEN ?? "";
const bridgePort = Number(process.env.NOITE_AI_BRIDGE_PORT ?? "0");

const env: Env = {
  __PROJECT_ID: process.env.__PROJECT_ID,
  __VOID_PROXY_TOKEN: process.env.__VOID_PROXY_TOKEN,
  __VOID_PROJECT_SLUG: process.env.__VOID_PROJECT_SLUG,
  __VOID_EMAIL_DOMAIN: process.env.__VOID_EMAIL_DOMAIN,
  NOITE_AI_BASE_URL: process.env.NOITE_AI_BASE_URL,
  NOITE_AI_API_KEY: process.env.NOITE_AI_API_KEY,
  NOITE_AI_MODELS: process.env.NOITE_AI_MODELS,
  VOID_PROXY_EMAIL_ALLOWLIST: process.env.VOID_PROXY_EMAIL_ALLOWLIST,
  VOID_PROXY_SMTP_ALLOW_PLAINTEXT: process.env.VOID_PROXY_SMTP_ALLOW_PLAINTEXT,
  VOID_PROXY_SMTP_HOST: process.env.VOID_PROXY_SMTP_HOST,
  VOID_PROXY_SMTP_MODE: process.env.VOID_PROXY_SMTP_MODE,
  VOID_PROXY_SMTP_PASSWORD: process.env.VOID_PROXY_SMTP_PASSWORD,
  VOID_PROXY_SMTP_PORT: process.env.VOID_PROXY_SMTP_PORT,
  VOID_PROXY_SMTP_USERNAME: process.env.VOID_PROXY_SMTP_USERNAME,
};

const config = readProxyConfig(env);

const authorized = (request: Request): boolean => {
  const supplied = request.headers.get("x-noite-ai-bridge");

  return (
    bridgeToken.length > 0 &&
    supplied !== null &&
    timingSafeEqual(supplied, bridgeToken)
  );
};

const handler = async (request: Request): Promise<Response> => {
  if (!authorized(request)) {
    return json({ error: "unauthorized" }, 401);
  }

  const url = new URL(request.url);

  if (request.method !== "POST") {
    return json({ error: "method not allowed" }, 405);
  }

  let parsed: unknown;

  try {
    parsed = await request.json();
  } catch {
    return json({ error: "invalid JSON body" }, 400);
  }

  if (!isRecord(parsed)) {
    return json({ error: "invalid JSON body" }, 400);
  }

  const refusal = aiGate(config.ai);

  if (refusal) {
    return refusal;
  }

  if (config.ai._tag !== "Ready") {
    return json({ error: "ai misconfigured" }, 502);
  }

  switch (url.pathname) {
    case "/ai/run": {
      return handleAiRun(config.ai.value, parsed, {});
    }

    case "/ai/models": {
      return handleAiModels(config.ai.value, parsed, {});
    }

    case "/ai/toMarkdown": {
      return handleAiToMarkdown(parsed);
    }

    case "/ai/provider": {
      return handleAiProvider(parsed, {});
    }

    default: {
      return json({ error: "not found" }, 404);
    }
  }
};

const server = Bun.serve({
  fetch: handler,
  hostname: "127.0.0.1",
  port: Number.isInteger(bridgePort) && bridgePort >= 0 ? bridgePort : 0,
});

console.log(`NOITE_AI_BRIDGE_PORT=${server.port}`);
