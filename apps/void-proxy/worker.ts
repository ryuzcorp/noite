/**
 * Noite Void-compatibility proxy worker (Cello `main` entry).
 *
 * One runner-owned script cohosted in each Void app's fleet (Cello `services`).
 * Serves `POST /revalidate`, `POST /email/send` and `POST /ai/*` to the tenant
 * app over its in-fleet `__VOID_PROXY` service binding. The proxy is never
 * publicly routable.
 *
 * Deploy: this file is the Cello `main` entry; Cello bundles the `.ts` entry
 * with esbuild at deploy, so no build step is needed. It imports `./src/*`,
 * which the runner copies alongside it verbatim and renders the `Env` vars
 * documented in SPEC.md ("Void platform proxy"). Tests and test helpers
 * never ship.
 *
 * This file is the router plus the default export; handlers live in `src/`.
 * Portions ported from the Void project (MIT License — see the attribution
 * note in SPEC.md "Void platform proxy") carry their attribution in the
 * module where they live.
 *
 * Routing is one state machine (`src/routes.ts`): a request is a `Route`
 * (health, revalidate, email send, one of the AI operations, or the removed
 * relay tombstone), a 405, or a 404 — decided before the body is read.
 *
 * Globals used: `fetch`, `crypto`, KV bindings, `cloudflare:sockets`, and
 * `caches.default` for the ISR edge purge (`CELLO_CACHE_SCOPE=deployment`
 * shares one cache across the fleet's deployment, like a Cloudflare zone, so
 * the proxy deletes the app's L1 entries alongside the KV keys). The proxy
 * only ever deletes edge entries — it never `put`s, `match`es or `open`s,
 * so it holds no cached state of its own.
 */

/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: every handler validates untrusted bodies field-by-field, so typeof-narrowing and open dictionaries are the job, not slop */

import { handleAiToMarkdown } from "./src/ai-markdown.ts";
import { handleAiModels } from "./src/ai-models.ts";
import { aiGate } from "./src/ai-utils.ts";
import { handleAiProvider, handleAiRun } from "./src/ai.ts";
import {
  asString,
  assertNever,
  isRecord,
  json,
  readRequestJson,
  RequestBodyError,
  requestBodyMaxBytes,
  timingSafeEqual,
} from "./src/auth.ts";
import type { ProxyConfig } from "./src/config.ts";
import { readProxyConfig } from "./src/config.ts";
import { handleCelloEmailSend, handleEmailSend } from "./src/email/send.ts";
import type { Env, ProxyDeps } from "./src/env.ts";
import { handleRevalidate } from "./src/revalidate.ts";
import { matchRoute } from "./src/routes.ts";
import type { ProxyRoute } from "./src/routes.ts";

const handleHealth = (config: ProxyConfig): Response =>
  json({
    bindings: {
      ai: config.ai._tag === "Ready",
      aiRun: config.ai._tag === "Ready",
      // Agrees with what the `/email/send` forwarding handler accepts: the
      // runner advertised email and the API origin is usable.
      email: config.email._tag === "Ready",
      isrCache: config.isr._tag === "Ready",
    },
    ok: true,
  });

/**
 * Service-binding auth only (the proxy is not publicly routable, so Void's
 * JWT/HTTPS path is dropped): per-fleet token equality plus a `projectId` pin
 * against the proxy's own configured id. The token is tenant-visible, which is
 * harmless — isolation comes from the transport (service bindings resolve only
 * within the fleet process), not from the token.
 *
 * The platform proxy (runner-supervised, serving every project over the
 * platform node's loopback listener) renders no `__PROJECT_ID`: with a token
 * but no project pin it runs in platform mode, where the runner's forward is
 * the trust root — any non-empty body `projectId` is accepted when `aiToken`
 * equals the platform token. The env-identity fallback below is fleet-only:
 * a credential-less body on the platform proxy answers 400.
 *
 * States: `Authed` (the project id), or one refusal response — 400 (missing
 * or non-string credentials), 500 (proxy not configured), 403 (mismatch).
 * Every refusal is terminal; nothing is cached.
 *
 * In-fleet AI routes accept the proxy's own rendered env identity when the
 * body carries neither credential: Cello's native `ai` binding sends
 * `projectId`/`aiToken` only when the app has those vars, and native apps
 * keep no `__VOID_PROXY_TOKEN`. Explicit body credentials still follow the
 * full check.
 */
/**
 * Platform-mode auth: the proxy renders a token with no project pin, so
 * the runner's forward is the trust root — any non-empty body `projectId`
 * is accepted when `aiToken` equals the platform token. The fleet
 * env-identity fallback never applies here: a credential-less body on the
 * platform proxy answers 400.
 */
const authenticatePlatformRequest = (
  expectedToken: string,
  projectId: string | undefined,
  aiToken: string | undefined
): { projectId: string } | { response: Response } => {
  if (!projectId || !aiToken) {
    return {
      response: json({ error: "projectId and aiToken required" }, 400),
    };
  }

  if (!timingSafeEqual(aiToken, expectedToken)) {
    return { response: json({ error: "invalid project token" }, 403) };
  }

  return { projectId };
};

const authenticateProxyRequest = (
  env: Env,
  body: Record<string, unknown>,
  allowEnvIdentity = false
): { projectId: string } | { response: Response } => {
  const projectId = asString(body.projectId);
  const aiToken = asString(body.aiToken);
  const expectedProjectId = env.__PROJECT_ID;
  const expectedToken = env.__VOID_PROXY_TOKEN;

  if ((expectedProjectId ?? "") === "" && (expectedToken ?? "") !== "") {
    return authenticatePlatformRequest(expectedToken ?? "", projectId, aiToken);
  }

  if (
    allowEnvIdentity &&
    body.projectId === undefined &&
    body.aiToken === undefined
  ) {
    if (!expectedProjectId || !expectedToken) {
      return { response: json({ error: "proxy not configured" }, 500) };
    }

    return { projectId: expectedProjectId };
  }

  if (!projectId || !aiToken) {
    return { response: json({ error: "projectId and aiToken required" }, 400) };
  }

  if (!expectedProjectId || !expectedToken) {
    return { response: json({ error: "proxy not configured" }, 500) };
  }

  if (
    projectId !== expectedProjectId ||
    !timingSafeEqual(aiToken, expectedToken)
  ) {
    return { response: json({ error: "invalid project token" }, 403) };
  }

  return { projectId };
};

type RoutedRoute = Exclude<ProxyRoute, { _tag: "Send" }>;

const handleRoute = (
  route: RoutedRoute,
  env: Env,
  config: ProxyConfig,
  body: Record<string, unknown>,
  projectId: string,
  deps: ProxyDeps
): Response | Promise<Response> => {
  switch (route._tag) {
    case "Health": {
      return handleHealth(config);
    }

    case "Removed": {
      return json({ error: "not found" }, 404);
    }

    case "EmailSend": {
      if (config.email._tag === "Off") {
        return json({ error: "email not configured" }, 501);
      }

      if (config.email._tag === "Misconfigured") {
        return json({ error: config.email.detail }, 502);
      }

      return handleEmailSend(env, config, body, projectId, deps);
    }

    case "AiProvider": {
      const refusal = aiGate(config.ai);

      if (refusal) {
        return refusal;
      }

      return handleAiProvider(body, deps);
    }

    case "AiRun": {
      const refusal = aiGate(config.ai);

      if (refusal || config.ai._tag !== "Ready") {
        return refusal ?? json({ error: "ai misconfigured" }, 502);
      }

      return handleAiRun(config.ai.value, body, deps);
    }

    case "AiModels": {
      const refusal = aiGate(config.ai);

      if (refusal || config.ai._tag !== "Ready") {
        return refusal ?? json({ error: "ai misconfigured" }, 502);
      }

      return handleAiModels(config.ai.value, body, deps);
    }

    case "AiToMarkdown": {
      const refusal = aiGate(config.ai);

      if (refusal) {
        return refusal;
      }

      return handleAiToMarkdown(body);
    }

    case "Revalidate": {
      return handleRevalidate(config.isr, body, deps);
    }

    default: {
      return assertNever(route);
    }
  }
};

/**
 * Proxy entry point. `deps` injects the platform edges (sockets, upstream
 * fetch, timeouts) for tests; production passes none.
 *
 * Order is the security contract: route decision → tombstone → bounded body
 * parse → auth → per-group capability gate → handler. `/email/relay` and any
 * other unknown path answer before auth so an untrusted payload is never
 * buffered.
 */
export const handleFetch = async (
  request: Request,
  env: Env,
  deps: ProxyDeps = {}
): Promise<Response> => {
  const url = new URL(request.url);
  const decision = matchRoute(url.pathname, request.method);

  if (decision._tag !== "Route") {
    return decision._tag === "MethodNotAllowed"
      ? json({ error: "method not allowed" }, 405)
      : json({ error: "not found" }, 404);
  }

  const { route } = decision;
  const config = readProxyConfig(env);

  if (route._tag === "Health") {
    return handleHealth(config);
  }

  if (route._tag === "Removed") {
    return json({ error: "not found" }, 404);
  }

  let parsed: unknown;

  try {
    parsed = await readRequestJson(request, requestBodyMaxBytes(url.pathname));
  } catch (error) {
    if (error instanceof RequestBodyError) {
      return json({ error: error.message }, error.status);
    }

    return json({ error: "invalid JSON body" }, 400);
  }

  if (!isRecord(parsed)) {
    return json({ error: "invalid JSON body" }, 400);
  }

  const body = parsed;

  // Cello's send_email binding calls the cohosted service binding with no
  // body credentials; identity is the fleet proxy's own rendered env, the
  // same values authenticateProxyRequest pins every other route against. The
  // platform proxy renders no fleet identity, so Cello's send_email wire has
  // nothing to pin to there: runner-originated mail enters through
  // `/email/send` like every other project send.
  if (route._tag === "Send") {
    if (
      (env.__PROJECT_ID ?? "") === "" &&
      (env.__VOID_PROXY_TOKEN ?? "") !== ""
    ) {
      return json({ error: "not available on the platform proxy" }, 403);
    }

    return handleCelloEmailSend(env, config, body, deps);
  }

  const auth = authenticateProxyRequest(
    env,
    body,
    route._tag === "AiProvider" ||
      route._tag === "AiModels" ||
      route._tag === "AiRun" ||
      route._tag === "AiToMarkdown"
  );

  if ("response" in auth) {
    return auth.response;
  }

  const { projectId } = auth;

  return handleRoute(route, env, config, body, projectId, deps);
};

export default {
  fetch(request: Request, env: Env): Promise<Response> {
    return handleFetch(request, env);
  },
};
