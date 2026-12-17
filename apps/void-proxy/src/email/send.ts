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
 * `POST /send` is Cello's `send_email` binding wire: `{from, to: [string],
 * raw: base64 MIME}`. It has no caller-supplied project credentials, so the
 * proxy uses the fleet identity it was rendered with (`__PROJECT_ID` and
 * `__VOID_PROXY_TOKEN`) — the same identity every other route pins to — and
 * translates the call onto the same runner policy path. Cello's `send()`
 * resolves on 2xx and rejects with the body's `error`/`message` on non-2xx,
 * so a runner refusal (including a 200 `{ok: false}`) is flattened into that
 * shape.
 *
 * Portions ported from the Void project (MIT License — see SPEC.md "Void
 * platform proxy"). The SMTP transport and admission live in the runner.
 */

/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: every handler validates untrusted bodies field-by-field, so typeof-narrowing and open dictionaries are the job, not slop */

import { asString, isRecord, json } from "../auth.ts";
import type { EmailForwardConfig, ProxyConfig } from "../config.ts";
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

type Forwarded =
  | { readonly kind: "json"; readonly status: number; readonly value: unknown }
  | { readonly kind: "nonjson"; readonly status: number; readonly text: string }
  | { readonly kind: "unknown" };

const forwardEmail = async (
  email: EmailForwardConfig,
  body: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Forwarded> => {
  const { apiOrigin, environmentId } = email;
  const fetchImpl = deps.fetchUpstream ?? fetch;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), FORWARD_TIMEOUT_MS);

  const headers: Record<string, string> = {
    "content-type": "application/json",
  };

  if (environmentId !== null) {
    headers["x-noite-environment-id"] = environmentId;
  }

  let upstream: Response;

  try {
    upstream = await fetchImpl(`${apiOrigin}/void-proxy/email/send`, {
      body: JSON.stringify(body),
      headers,
      method: "POST",
      signal: controller.signal,
    });
  } catch {
    clearTimeout(timer);

    return { kind: "unknown" };
  }

  let text: string;

  try {
    text = await upstream.text();
  } catch {
    clearTimeout(timer);

    return { kind: "unknown" };
  } finally {
    clearTimeout(timer);
  }

  if (text.length > MAX_FORWARD_RESPONSE_BYTES) {
    return { kind: "unknown" };
  }

  try {
    return { kind: "json", status: upstream.status, value: JSON.parse(text) };
  } catch {
    return { kind: "nonjson", status: upstream.status, text };
  }
};

export const handleEmailSend = async (
  _env: Env,
  config: ProxyConfig,
  body: Record<string, unknown>,
  _projectId: string,
  deps: ProxyDeps
): Promise<Response> => {
  const { email } = config;

  if (email._tag === "Off") {
    return json({ error: "email not configured" }, 501);
  }

  if (email._tag === "Misconfigured") {
    return json({ error: email.detail }, 502);
  }

  const forwarded = await forwardEmail(email.value, body, deps);

  if (forwarded.kind === "unknown") {
    return outcomeUnknown();
  }

  if (forwarded.kind === "nonjson") {
    // Preserve Void's refusal shape for non-JSON upstream failures.
    const message = forwarded.text.trim();

    return json(
      {
        error: {
          code: "UPSTREAM_ERROR",
          message:
            message.length > 0
              ? message.slice(0, 200)
              : "runner returned a non-JSON response",
        },
        ok: false,
      },
      forwarded.status === 200 ? 502 : forwarded.status
    );
  }

  // Forward the runner's JSON body verbatim with its HTTP status: the
  // runtime parses both 2xx outcomes and nested error/delivery refusals.
  if (!isRecord(forwarded.value)) {
    return outcomeUnknown();
  }

  return json(forwarded.value, forwarded.status);
};

const extractFailure = (
  value: Record<string, unknown>
): { readonly code: string; readonly message: string } | null => {
  const error = value.error;

  if (isRecord(error)) {
    return {
      code: asString(error.code) ?? "UPSTREAM_ERROR",
      message: asString(error.message) ?? "email send failed",
    };
  }

  if (typeof error === "string") {
    return {
      code: error,
      message: asString(value.message) ?? error,
    };
  }

  if (Array.isArray(value.deliveries)) {
    for (const delivery of value.deliveries) {
      if (!isRecord(delivery) || delivery.ok !== false) {
        continue;
      }

      const nested = isRecord(delivery.error) ? delivery.error : {};

      return {
        code: asString(nested.code) ?? "UPSTREAM_ERROR",
        message: asString(nested.message) ?? "email delivery rejected",
      };
    }
  }

  return null;
};

const failureStatus = (code: string, upstreamStatus: number): number => {
  if (upstreamStatus >= 400) {
    return upstreamStatus;
  }

  switch (code) {
    case "QUOTA_EXCEEDED": {
      return 429;
    }

    case "INVALID_FROM":
    case "UNVERIFIED_DESTINATION": {
      return 403;
    }

    case "IDEMPOTENCY_CONFLICT": {
      return 409;
    }

    case "OUTCOME_UNKNOWN": {
      return 502;
    }

    default: {
      return 400;
    }
  }
};

/**
 * Cello's `send_email` backend (`POST /send`). Identity comes from the fleet
 * proxy's own rendered env, exactly like every other route pins the caller's
 * projectId/token against these values; Cello's service-binding call carries
 * no body credentials.
 */
export const handleCelloEmailSend = async (
  env: Env,
  config: ProxyConfig,
  body: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const projectId = env.__PROJECT_ID;
  const aiToken = env.__VOID_PROXY_TOKEN;

  if (!projectId || !aiToken) {
    return json(
      { error: "proxy_not_configured", message: "proxy not configured" },
      500
    );
  }

  const { email } = config;

  if (email._tag === "Off") {
    return json(
      { error: "email_not_configured", message: "email not configured" },
      501
    );
  }

  if (email._tag === "Misconfigured") {
    return json({ error: "email_misconfigured", message: email.detail }, 502);
  }

  const from = asString(body.from);
  const raw = asString(body.raw);
  const idempotencyKey = asString(body.idempotencyKey);
  const to = body.to;
  const validTo =
    Array.isArray(to) &&
    to.length > 0 &&
    to.every((entry) => typeof entry === "string" && entry.trim().length > 0);

  if (!from?.trim() || !raw || !validTo) {
    return json(
      {
        error: "invalid_request",
        message: "send requires from, a non-empty to array and raw base64 MIME",
      },
      400
    );
  }

  const forwarded = await forwardEmail(
    email.value,
    {
      aiToken,
      from,
      mimeBase64: raw,
      projectId,
      recipients: to,
      ...(idempotencyKey ? { idempotencyKey } : {}),
    },
    deps
  );

  if (forwarded.kind === "unknown") {
    return json(
      {
        error: "OUTCOME_UNKNOWN",
        message:
          "email send outcome is unknown; inspect email logs before retrying",
      },
      502
    );
  }

  if (forwarded.kind === "nonjson") {
    const message = forwarded.text.trim();

    return json(
      {
        error: "UPSTREAM_ERROR",
        message:
          message.length > 0
            ? message.slice(0, 200)
            : "runner returned a non-JSON response",
      },
      forwarded.status === 200 ? 502 : forwarded.status
    );
  }

  const value = forwarded.value;
  const is2xx = forwarded.status >= 200 && forwarded.status < 300;

  if (is2xx && isRecord(value) && value.ok === true) {
    return json(value, forwarded.status);
  }

  if (is2xx && isRecord(value)) {
    const failure = extractFailure(value) ?? {
      code: "EMAIL_FAILED",
      message: "email send rejected",
    };

    return json(
      { error: failure.code, message: failure.message },
      failureStatus(failure.code, forwarded.status)
    );
  }

  const failure = isRecord(value)
    ? (extractFailure(value) ?? {
        code: "UPSTREAM_ERROR",
        message: `email send failed with status ${forwarded.status}`,
      })
    : {
        code: "UPSTREAM_ERROR",
        message: `email send failed with status ${forwarded.status}`,
      };

  return json(
    { error: failure.code, message: failure.message },
    failureStatus(failure.code, forwarded.status)
  );
};
