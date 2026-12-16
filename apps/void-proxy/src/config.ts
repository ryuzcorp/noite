/**
 * Per-subsystem proxy configuration, derived from `Env` in one place so the
 * capability gate in `worker.ts`, `/health`, and every handler read the same
 * state.
 *
 * Each subsystem is one closed union with exactly three states:
 *
 * ```mermaid
 * stateDiagram-v2
 *     [*] --> Off: required var absent
 *     [*] --> Misconfigured: var set but unusable
 *     [*] --> Ready: all vars present and valid
 *     Misconfigured --> Ready: operator fixes the env
 *     Ready --> Misconfigured: operator breaks the env
 * ```
 *
 * | subsystem    | Off                          | Misconfigured                                  |
 * | ------------ | ---------------------------- | ---------------------------------------------- |
 * | `email`      | no `VOID_PROXY_SMTP_HOST`    | bad mode/port, plaintext without allowance     |
 * | `senderDomain` | no `__VOID_EMAIL_DOMAIN`   | —                                              |
 * | `isr`        | no `ISR_CACHE` binding       | —                                              |
 * | `mailKv`     | no `MAIL_IDEMPOTENCY` binding | —                                             |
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
import type { SmtpMode } from "./email/smtp.ts";
import { readSenderDomain } from "./email/validate.ts";
import type { Env, IsrKvNamespace, MailKvNamespace } from "./env.ts";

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

export interface SmtpConfig {
  readonly host: string;
  readonly port: number;
  readonly mode: SmtpMode;
  readonly username: string | null;
  readonly password: string;
}

export type EmailConfig = Subsystem<SmtpConfig>;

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
  readonly mailKv: Subsystem<MailKvNamespace>;
  readonly senderDomain: Subsystem<string>;
}

const isSmtpMode = (value: string): value is SmtpMode =>
  value === "starttls" || value === "implicit" || value === "plain";

const DEFAULT_SMTP_PORTS: Record<SmtpMode, number> = {
  implicit: 465,
  plain: 25,
  starttls: 587,
};

/**
 * Read the SMTP relay config. `Off` is the capability gate's 501; a
 * `Misconfigured` detail is surfaced verbatim as the existing 502 body.
 */
export const readSmtpConfig = (env: Env): EmailConfig => {
  const host = (env.VOID_PROXY_SMTP_HOST ?? "").trim();

  if (!host) {
    return { _tag: "Off" };
  }

  const modeRaw = (env.VOID_PROXY_SMTP_MODE ?? "starttls").trim().toLowerCase();

  if (!isSmtpMode(modeRaw)) {
    return {
      _tag: "Misconfigured",
      detail: `email smtp mode must be starttls, implicit or plain (got ${sanitizeForLog(modeRaw, 32)})`,
    };
  }

  const mode = modeRaw;

  if (mode === "plain" && env.VOID_PROXY_SMTP_ALLOW_PLAINTEXT !== "1") {
    return {
      _tag: "Misconfigured",
      detail:
        "email smtp plaintext mode requires the operator plaintext allowance",
    };
  }

  const portRaw = (env.VOID_PROXY_SMTP_PORT ?? "").trim();
  let port = DEFAULT_SMTP_PORTS[mode];

  if (portRaw !== "") {
    if (!/^\d+$/u.test(portRaw)) {
      return { _tag: "Misconfigured", detail: "email smtp port is invalid" };
    }

    port = Number(portRaw);

    if (!Number.isInteger(port) || port < 1 || port > 65_535) {
      return { _tag: "Misconfigured", detail: "email smtp port is invalid" };
    }
  }

  const usernameRaw = env.VOID_PROXY_SMTP_USERNAME;

  return {
    _tag: "Ready",
    value: {
      host,
      mode,
      password:
        typeof env.VOID_PROXY_SMTP_PASSWORD === "string"
          ? env.VOID_PROXY_SMTP_PASSWORD
          : "",
      port,
      username:
        typeof usernameRaw === "string" && usernameRaw.length > 0
          ? usernameRaw
          : null,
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

export const readProxyConfig = (env: Env): ProxyConfig => {
  const senderDomain = readSenderDomain(env);

  return {
    ai: readAiConfig(env),
    email: readSmtpConfig(env),
    isr: env.ISR_CACHE
      ? { _tag: "Ready", value: env.ISR_CACHE }
      : { _tag: "Off" },
    mailKv: env.MAIL_IDEMPOTENCY
      ? { _tag: "Ready", value: env.MAIL_IDEMPOTENCY }
      : { _tag: "Off" },
    senderDomain:
      senderDomain === null
        ? { _tag: "Off" }
        : { _tag: "Ready", value: senderDomain },
  };
};
