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
 *
 * The AI subsystem is one `Subsystem<AiSettings>`: `NOITE_AI_BASE_URL`
 * enables it (`Off` when absent), the optional key and alias map parse into
 * `Ready`, and an unusable base URL/alias map is `Misconfigured` (502 with
 * the detail). `/health` reports whether it is ready.
 *
 * Transitions happen only when the operator changes the environment; nothing
 * here is cached across requests, so every request sees one consistent
 * snapshot.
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

export interface AiSettings {
  /** Normalized OpenAI-compatible upstream base URL (no trailing slash). */
  readonly baseUrl: string;
  /** Optional upstream bearer key; proxy-only, never an app Worker var. */
  readonly apiKey: string | null;
  /** Void model name -> upstream model; unmapped names pass through. */
  readonly aliases: Readonly<Record<string, string>>;
}

export type AiConfig = Subsystem<AiSettings>;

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

const readAiAliases = (
  raw: string
):
  | { readonly aliases: Record<string, string> }
  | { readonly detail: string } => {
  if (!raw) {
    return { aliases: {} };
  }

  let parsed: unknown;

  try {
    parsed = JSON.parse(raw);
  } catch {
    return { detail: "ai model aliases invalid" };
  }

  if (!isRecord(parsed)) {
    return { detail: "ai model aliases invalid" };
  }

  const aliases: Record<string, string> = {};

  for (const [key, value] of Object.entries(parsed)) {
    if (typeof value !== "string" || value.trim().length === 0) {
      return { detail: "ai model aliases invalid" };
    }

    aliases[key] = value.trim();
  }

  return { aliases };
};

const readAiConfig = (env: Env): AiConfig => {
  const baseRaw = (env.NOITE_AI_BASE_URL ?? "").trim();

  if (!baseRaw) {
    return { _tag: "Off" };
  }

  let baseUrl: string;

  try {
    const parsed = new URL(baseRaw);

    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return { _tag: "Misconfigured", detail: "ai base url must be http(s)" };
    }

    baseUrl = baseRaw.replace(/\/+$/u, "");
  } catch {
    return { _tag: "Misconfigured", detail: "ai base url invalid" };
  }

  const aliasResult = readAiAliases((env.NOITE_AI_MODELS ?? "").trim());

  if ("detail" in aliasResult) {
    return { _tag: "Misconfigured", detail: aliasResult.detail };
  }

  const apiKey = (env.NOITE_AI_API_KEY ?? "").trim();

  return {
    _tag: "Ready",
    value: {
      aliases: aliasResult.aliases,
      apiKey: apiKey.length > 0 ? apiKey : null,
      baseUrl,
    },
  };
};

export const readProxyConfig = (env: Env): ProxyConfig => ({
  ai: readAiConfig(env),
  email: readEmailConfig(env),
  isr: env.ISR_CACHE
    ? { _tag: "Ready", value: env.ISR_CACHE }
    : { _tag: "Off" },
});
