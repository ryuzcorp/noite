/**
 * Shared `/ai/*` plumbing for the Void-compatibility proxy: capability gate,
 * model-family rules, upstream auth/errors (including the `UsageLimit` 429
 * envelope), and the SSE wrappers that emit Void's terminal `void:error`
 * event on a mid-stream upstream failure.
 */
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: payloads come from untrusted JSON and upstream bodies */
import { isRecord, json } from "./auth.ts";
import type { AiConfig } from "./config.ts";

/** The canonical platform capability refusal (501) for a disabled AI. */
export const AI_CAPABILITY_UNAVAILABLE = {
  capability: "ai",
  error: "platform capability unavailable",
  message: "This Void platform does not enable Workers AI.",
} as const;

export const aiUnavailable = (): Response =>
  json(AI_CAPABILITY_UNAVAILABLE, 501);

/**
 * Per-request capability gate: `null` means ready, otherwise the refusal
 * response the worker returns before any handler runs.
 */
export const aiGate = (config: AiConfig): Response | null => {
  if (config._tag === "Off") {
    return aiUnavailable();
  }

  if (config._tag === "Misconfigured") {
    return json({ error: config.detail }, 502);
  }

  return null;
};

/** The alias-resolved upstream model name; unmapped names pass through. */
export const resolveModelName = (
  aliases: Readonly<Record<string, string>>,
  requested: string
): string => aliases[requested] ?? requested;

/**
 * Model-family rules, decided from the alias-resolved model name (§ "AI
 * models and families" in the Void AI docs):
 *
 * - Workers-AI-style names start with `@cf/` or `@hf/`; they return Workers AI
 *   shapes and Workers AI SSE. Everything else is gateway/OpenAI-style and
 *   keeps the upstream OpenAI shape.
 * - Image models match a known image-family fragment (`dall-e`, `gpt-image`,
 *   `imagen`, `flux`, `stable-diffusion`, `stable-image`, `dreamshaper`,
 *   `sdxl`, `text-to-image`) or carry `image` in the name alongside a prompt.
 * - Embedding requests are recognized from the input shape
 *   (`{ text: string | string[] }`), independent of the name.
 */
const IMAGE_MODEL_MARKERS = [
  "dall-e",
  "gpt-image",
  "imagen",
  "flux",
  "stable-diffusion",
  "stable-image",
  "dreamshaper",
  "sdxl",
  "text-to-image",
] as const;

const EMBEDDING_MODEL_MARKERS = [
  "embed",
  "bge-",
  "nomic-embed",
  "mxbai-embed",
] as const;

export const isWorkersAiModel = (model: string): boolean =>
  model.startsWith("@cf/") || model.startsWith("@hf/");

export const isImageModelName = (model: string): boolean => {
  const lower = model.toLowerCase();

  return IMAGE_MODEL_MARKERS.some((marker) => lower.includes(marker));
};

export const isImageModel = (
  model: string,
  inputs: Record<string, unknown>
): boolean => {
  if (isImageModelName(model)) {
    return true;
  }

  return (
    typeof inputs.prompt === "string" &&
    inputs.prompt.length > 0 &&
    model.toLowerCase().includes("image")
  );
};

export const isEmbeddingModelName = (model: string): boolean => {
  const lower = model.toLowerCase();

  if (lower.includes("rerank")) {
    return false;
  }

  return EMBEDDING_MODEL_MARKERS.some((marker) => lower.includes(marker));
};

export const isEmbeddingInputs = (inputs: Record<string, unknown>): boolean => {
  if (typeof inputs.text === "string") {
    return true;
  }

  return (
    Array.isArray(inputs.text) &&
    inputs.text.every((item) => typeof item === "string")
  );
};

/** Join a configured base URL with a relative upstream path. */
export const upstreamUrl = (baseUrl: string, path: string): string => {
  const base = baseUrl.endsWith("/") ? baseUrl.slice(0, -1) : baseUrl;
  const relative = path.startsWith("/") ? path.slice(1) : path;

  return `${base}/${relative}`;
};

/** An upstream `3xx`; never followed, so operator/provider credentials stay on the configured endpoint. */
export class UpstreamRedirectError extends Error {
  readonly status: number;

  constructor(status: number) {
    super(
      `Upstream AI endpoint responded with HTTP ${status} redirect; redirects are refused to keep credentials on the configured endpoint.`
    );
    this.name = "UpstreamRedirectError";
    this.status = status;
  }

  toResponse(): Response {
    return json(
      { error: "upstream redirect refused", message: this.message },
      502
    );
  }
}

type UpstreamFetcher =
  | ((url: string, init: RequestInit) => Promise<Response>)
  | undefined;

/**
 * Every upstream AI request goes through here: `redirect: "manual"` so fetch
 * never follows a redirect with the operator key, and any `3xx` answers a
 * clear JSON refusal instead of being treated as a response.
 */
export const fetchAiUpstream = async (
  fetcher: UpstreamFetcher,
  url: string,
  init: RequestInit = {}
): Promise<Response> => {
  const response = await (fetcher ?? fetch)(url, {
    ...init,
    redirect: "manual",
  });

  if (response.status >= 300 && response.status < 400) {
    throw new UpstreamRedirectError(response.status);
  }

  return response;
};

export const upstreamHeaders = (
  apiKey: string | null,
  withJsonBody = true
): Headers => {
  const headers = new Headers();

  if (withJsonBody) {
    headers.set("content-type", "application/json");
  }

  if (apiKey && apiKey.length > 0) {
    headers.set("authorization", `Bearer ${apiKey}`);
  }

  return headers;
};

export const filteredResponseHeaders = (response: Response): Headers => {
  const headers = new Headers();
  const contentType = response.headers.get("content-type");
  const cacheControl = response.headers.get("cache-control");

  if (contentType) {
    headers.set("content-type", contentType);
  }

  if (cacheControl) {
    headers.set("cache-control", cacheControl);
  }

  return headers;
};

export const upstreamError = (response: Response): Response =>
  new Response(response.body, {
    headers: filteredResponseHeaders(response),
    status: response.status,
  });

const retryAtFromHeader = (retryAfter: string | null): string | null => {
  if (!retryAfter) {
    return null;
  }

  const trimmed = retryAfter.trim();

  if (/^\d+$/u.test(trimmed)) {
    return new Date(Date.now() + Number(trimmed) * 1000).toISOString();
  }

  const parsed = Date.parse(trimmed);

  return Number.isFinite(parsed) ? new Date(parsed).toISOString() : null;
};

/**
 * The `UsageLimit` wire shape Void's `limitFromResponse` recognizes:
 * `{ code: "usage_limit", resource: "ai", reason: "rate_limit", message,
 * retryAt? }` at HTTP 429 with `Cache-Control: no-store`.
 */
export const usageLimitResponse = (
  retryAfter: string | null = null
): Response => {
  const retryAt = retryAtFromHeader(retryAfter);

  const body: Record<string, unknown> = {
    code: "usage_limit",
    message: "AI usage limit exceeded.",
    reason: "rate_limit",
    resource: "ai",
  };

  if (retryAt) {
    body.retryAt = retryAt;
  }

  const headers = new Headers({
    "cache-control": "no-store",
    "content-type": "application/json",
  });

  if (retryAt) {
    headers.set(
      "retry-after",
      String(Math.max(0, Math.ceil((Date.parse(retryAt) - Date.now()) / 1000)))
    );
  }

  return Response.json(body, { headers, status: 429 });
};

/** `429` from an upstream becomes Void's UsageLimit; every other error passes through unchanged. */
export const upstreamErrorResponse = (response: Response): Response => {
  if (response.status === 429) {
    return usageLimitResponse(response.headers.get("retry-after"));
  }

  return upstreamError(response);
};

/** Reads an upstream JSON error/body without letting a parse failure escape. */
export const readJsonBody = async (response: Response): Promise<unknown> => {
  try {
    return await response.json();
  } catch {
    return null;
  }
};

export const encoder = new TextEncoder();

/** Matches the runtime stream boundary limit (`maxPendingBytes`). */
export const MAX_SSE_BUFFER_BYTES = 1_048_576;

/** The terminal SSE event Void's client/runtime expects for an interrupted stream. */
export const TERMINAL_ERROR_MESSAGE =
  "Generation was interrupted. Please try again.";

export const terminalErrorEvent = (
  message = TERMINAL_ERROR_MESSAGE
): Uint8Array =>
  encoder.encode(`event: void:error\ndata: ${JSON.stringify({ message })}\n\n`);

export const workersAiDoneEvent = (): Uint8Array =>
  encoder.encode("data: [DONE]\n\n");

export const workersAiDeltaEvent = (response: string): Uint8Array =>
  encoder.encode(`data: ${JSON.stringify({ response })}\n\n`);

const toIoError = (error: unknown): Error =>
  error instanceof Error ? error : new Error(String(error));

/**
 * Gateway-style streaming passthrough: every upstream byte is forwarded
 * unchanged on success; a mid-stream read failure ends the stream with the
 * terminal `void:error` event instead of dropping the connection.
 */
export const wrapSseWithTerminalError = (
  body: ReadableStream<Uint8Array>
): ReadableStream<Uint8Array> => {
  const reader = body.getReader();
  let finished = false;

  return new ReadableStream<Uint8Array>({
    async cancel(reason) {
      await reader.cancel(reason).catch(() => null);
    },
    async pull(controller) {
      if (finished) {
        return;
      }

      try {
        // oxlint-disable-next-line eslint/no-await-in-loop -- pull handles one upstream chunk per read
        const { done, value } = await reader.read();

        if (done) {
          finished = true;
          controller.close();

          return;
        }

        controller.enqueue(value);
      } catch {
        finished = true;
        controller.enqueue(terminalErrorEvent());
        controller.close();
      }
    },
  });
};

const extractContentText = (value: unknown): string => {
  if (typeof value === "string") {
    return value;
  }

  if (!Array.isArray(value)) {
    return "";
  }

  return value
    .map((part) =>
      isRecord(part) && typeof part.text === "string" ? part.text : ""
    )
    .join("");
};

/**
 * Workers-AI-style streaming: read OpenAI chat-completion SSE and emit
 * Workers AI frames (`data: {"response":"..."}`) ending with
 * `data: [DONE]`. A malformed/errored upstream event or a read failure ends
 * with the terminal `void:error` event and no trailing `[DONE]`.
 */
export const transformOpenAiSseToWorkersAi = (
  body: ReadableStream<Uint8Array>
): ReadableStream<Uint8Array> => {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  let bufferedBytes = 0;
  let finished = false;
  let sawDone = false;

  const cancelUpstream = async (): Promise<void> => {
    await reader.cancel().catch(() => null);
  };

  const processLine = (
    rawLine: string,
    controller: ReadableStreamDefaultController<Uint8Array>
  ): "done" | "emit" | "error" | "none" => {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;

    if (!line.startsWith("data:")) {
      return "none";
    }

    const payloadText = (
      line[5] === " " ? line.slice(6) : line.slice(5)
    ).trim();

    if (!payloadText) {
      return "none";
    }

    if (payloadText === "[DONE]") {
      sawDone = true;
      controller.enqueue(workersAiDoneEvent());

      return "done";
    }

    let parsed: unknown;

    try {
      parsed = JSON.parse(payloadText);
    } catch {
      return "none";
    }

    if (isRecord(parsed) && parsed.error !== undefined) {
      controller.enqueue(terminalErrorEvent());

      return "error";
    }

    if (!isRecord(parsed) || !Array.isArray(parsed.choices)) {
      return "none";
    }

    let emitted = false;

    for (const choice of parsed.choices) {
      if (!isRecord(choice)) {
        continue;
      }

      const delta = isRecord(choice.delta) ? choice.delta : null;
      const text = extractContentText(delta ? delta.content : choice.text);

      if (text.length > 0) {
        controller.enqueue(workersAiDeltaEvent(text));
        emitted = true;
      }
    }

    return emitted ? "emit" : "none";
  };

  return new ReadableStream<Uint8Array>({
    async cancel(reason) {
      await reader.cancel(reason).catch(() => null);
    },
    async pull(controller) {
      if (finished) {
        return;
      }

      try {
        for (;;) {
          // Drain complete lines already buffered first.
          let newline = buffer.indexOf("\n");

          if (newline >= 0) {
            let emittedAny = false;

            while (newline >= 0) {
              const lineBytes = encoder.encode(
                buffer.slice(0, newline + 1)
              ).length;

              const line = buffer.slice(0, newline);
              buffer = buffer.slice(newline + 1);
              bufferedBytes = Math.max(0, bufferedBytes - lineBytes);
              const outcome = processLine(line, controller);

              if (outcome === "error" || outcome === "done") {
                finished = true;
                const cancelled = cancelUpstream();
                controller.close();

                return cancelled;
              }

              if (outcome === "emit") {
                emittedAny = true;
              }

              newline = buffer.indexOf("\n");
            }

            if (emittedAny) {
              return;
            }

            continue;
          }

          if (bufferedBytes > MAX_SSE_BUFFER_BYTES) {
            finished = true;
            controller.enqueue(terminalErrorEvent());
            controller.close();

            return cancelUpstream();
          }

          // oxlint-disable-next-line eslint/no-await-in-loop -- one SSE event may span chunks and lines until an emit
          const { done, value } = await reader.read();

          if (done) {
            const tail = decoder.decode();
            buffer += tail;
            bufferedBytes += encoder.encode(tail).length;

            if (bufferedBytes > MAX_SSE_BUFFER_BYTES) {
              finished = true;
              controller.enqueue(terminalErrorEvent());
              controller.close();

              return cancelUpstream();
            }

            if (buffer.length > 0) {
              const outcome = processLine(buffer, controller);
              buffer = "";
              bufferedBytes = 0;

              if (outcome === "error") {
                finished = true;
                controller.close();

                return;
              }
            }

            if (!sawDone) {
              controller.enqueue(workersAiDoneEvent());
            }

            finished = true;
            controller.close();

            return;
          }

          const decoded = decoder.decode(value, { stream: true });
          buffer += decoded;
          bufferedBytes += encoder.encode(decoded).length;
        }
      } catch (error) {
        if (finished) {
          return;
        }

        finished = true;
        console.error("AI stream error:", toIoError(error).message);
        controller.enqueue(terminalErrorEvent());
        controller.close();
      }
    },
  });
};
