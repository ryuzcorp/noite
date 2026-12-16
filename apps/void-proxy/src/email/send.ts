/**
 * `POST /email/send`: the proxy forwards Void's runtime request body to the
 * runner's public API origin (`/void-proxy/email/send`). The runner owns
 * SMTP, destination verification, quotas, metadata logs and 30-day
 * idempotency; the same per-fleet token is verified again there and pinned
 * to the app/environment.
 *
 * The runtime's wire contract is unchanged: the runner answers the same
 * `{ok: true, ids, operationId}` / `{ok: false, deliveries|error,
 * operationId}` shapes the app's `void/email` parser expects.
 *
 * Portions ported from the Void project (MIT License — see SPEC.md "Void
 * platform proxy"). The SMTP transport and admission live in the runner.
 */

/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: every handler validates untrusted bodies field-by-field, so typeof-narrowing and open dictionaries are the job, not slop */

import { isRecord, json } from "../auth.ts";
import type { ProxyConfig } from "../config.ts";
import type { Env, ProxyDeps } from "../env.ts";

const MAX_FORWARD_RESPONSE_BYTES = 256 * 1024;
const FORWARD_TIMEOUT_MS = 55_000;

const outcomeUnknown = (): Response =>
  json(
    {
      error: {
        code: "OUTCOME_UNKNOWN",
        message:
          "email send outcome is unknown; inspect email logs before retrying",
      },
      ok: false,
    },
    502
  );

export const handleEmailSend = async (
  env: Env,
  config: ProxyConfig,
  body: Record<string, unknown>,
  _projectId: string,
  deps: ProxyDeps
): Promise<Response> => {
  const email = config.email;

  if (email._tag === "Off") {
    return json({ error: "email not configured" }, 501);
  }

  if (email._tag === "Misconfigured") {
    return json({ error: email.detail }, 502);
  }

  const { apiOrigin, environmentId } = email.value;
  const fetchImpl = deps.fetchUpstream ?? fetch;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), FORWARD_TIMEOUT_MS);
  let upstream: Response;

  try {
    upstream = await fetchImpl(`${apiOrigin}/void-proxy/email/send`, {
      body: JSON.stringify(body),
      headers: {
        "content-type": "application/json",
        ...(environmentId === null
          ? {}
          : { "x-noite-environment-id": environmentId }),
      },
      method: "POST",
      signal: controller.signal,
    });
  } catch {
    clearTimeout(timer);
    return outcomeUnknown();
  }

  let text: string;

  try {
    text = await upstream.text();
  } catch {
    clearTimeout(timer);
    return outcomeUnknown();
  } finally {
    clearTimeout(timer);
  }

  if (text.length > MAX_FORWARD_RESPONSE_BYTES) {
    return outcomeUnknown();
  }

  let parsed: unknown;

  try {
    parsed = JSON.parse(text);
  } catch {
    // Preserve Void's refusal shape for non-JSON upstream failures.
    const message = text.trim();
    return json(
      {
        error: {
          code: "UPSTREAM_ERROR",
          message: message.length > 0 ? message.slice(0, 200) : "runner returned a non-JSON response",
        },
        ok: false,
      },
      upstream.status === 200 ? 502 : upstream.status
    );
  }

  // Forward the runner's JSON body verbatim with its HTTP status: the
  // runtime parses both 2xx outcomes and nested error/delivery refusals.
  if (!isRecord(parsed)) {
    return outcomeUnknown();
  }

  return json(parsed, upstream.status);
};

// `env` is reserved for future proxy-side checks; keep the signature stable.
void (0 as unknown as Env);
