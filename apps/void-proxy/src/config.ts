/**
 * Per-subsystem proxy configuration, derived from `Env` in one place so the
 * capability gate in `worker.ts`, `/health`, and every handler read the same
 * state.
 *
 * Each subsystem is one closed union with exactly three states:
 *
 * | subsystem | Off                       | Misconfigured                     |
 * | --------- | ------------------------- | --------------------------------- |
 * | `email`   | no `__VOID_EMAIL_ENABLED` | missing/invalid `__VOID_API_ORIGIN` |
 * | `isr`     | no `ISR_CACHE` binding    | —                                 |
 *
 * Email forwarding carries no SMTP credentials or recipient state: the
 * runner owns both, and the proxy only forwards `/email/send` to the public
 * API origin with the fleet token.
 */

import { isRecord, sanitizeForLog } from "./auth.ts";
import type { Env, IsrKvNamespace } from "./env.ts";

/* oxlint-disable anti-slop/no-runtime-typeof -- Env values are plain-text vars rendered by the runner, so typeof narrows the untyped boundary before use */

/**
 * `Off` means the operator never configured the subsystem (answer 501);
 * `Misconfigured` means a value is present but unusable (answer 502 with the
 * detail); `Ready` is the only state a handler may act on.
 */
export type Subsystem<T> =
  | { readonly _tag: "Off" }
  | { readonly _tag: "Ready"; readonly value: T }
  | { readonly _tag: "Misconfigured"; readonly detail: string };

export interface EmailForwardConfig {
  readonly apiOrigin: string;
  readonly environmentId: string | null;
}

export type EmailConfig = Subsystem<EmailForwardConfig>;

export interface AiModelMapping {
  readonly endpoint: string;
  readonly model: string;
}

export type AiModelsConfig =
  | {
      readonly _tag: "Ready";
      readonly models: Readonly<Record<string, AiModelMapping>>;
    }
  | { readonly _tag: "Misconfigured"; readonly detail: string };

export interface AiConfig {
  /** `VOID_PROXY_AI_ENABLED === "1"`: the `/ai/*` capability gate. */
  readonly enabled: boolean;
  readonly models: AiModelsConfig;
}

export interface ProxyConfig {
  readonly ai: AiConfig;
  readonly email: EmailConfig;
  readonly isr: Subsystem<IsrKvNamespace>;
}

const readEmailConfig = (env: Env): EmailConfig => {
  if (env.__VOID_EMAIL_ENABLED !== "1") {
    return { _tag: "Off" };
  }

  const raw = (env.__VOID_API_ORIGIN ?? "").trim();

  if (!raw) {
    return {
      _tag: "Misconfigured",
      detail: "email api origin is not configured",
    };
  }

  let url: URL;

  try {
    url = new URL(raw);
  } catch {
    return {
      _tag: "Misconfigured",
      detail: `email api origin is invalid (got ${sanitizeForLog(raw, 64)})`,
    };
  }

  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return {
      _tag: "Misconfigured",
      detail: "email api origin must be an http(s) URL",
    };
  }

  const environmentId = (env.__VOID_ENVIRONMENT_ID ?? "").trim();

  return {
    _tag: "Ready",
    value: {
      apiOrigin: raw.replace(/\/+$/u, ""),
      environmentId: environmentId.length > 0 ? environmentId : null,
    },
  };
};

const readAiModels = (env: Env): AiModelsConfig => {
  const raw = (env.VOID_PROXY_AI_MODELS ?? "").trim();

  if (!raw) {
    return { _tag: "Ready", models: {} };
  }

  let parsed: unknown;

  try {
    parsed = JSON.parse(raw);
  } catch {
    return { _tag: "Misconfigured", detail: "ai model map invalid" };
  }

  if (!isRecord(parsed)) {
    return { _tag: "Misconfigured", detail: "ai model map invalid" };
  }

  const models: Record<string, AiModelMapping> = {};

  for (const [key, value] of Object.entries(parsed)) {
    if (
      isRecord(value) &&
      typeof value.endpoint === "string" &&
      typeof value.model === "string"
    ) {
      models[key] = { endpoint: value.endpoint, model: value.model };
    }
  }

  return { _tag: "Ready", models };
};

export const readProxyConfig = (env: Env): ProxyConfig => ({
  ai: {
    enabled: env.VOID_PROXY_AI_ENABLED === "1",
    models: readAiModels(env),
  },
  email: readEmailConfig(env),
  isr: env.ISR_CACHE
    ? { _tag: "Ready", value: env.ISR_CACHE }
    : { _tag: "Off" },
});
