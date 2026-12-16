/**
 * `POST /ai/*`: the provider envelope codec and path-traversal guard, ported
 * from Void, over a static native provider map (Noite has no AI gateway, so
 * calls go provider-native — marked inline where it replaces the gateway).
 *
 * Portions ported from the Void project (MIT License — see the attribution
 * note in SPEC.md "Void platform proxy").
 */

/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: every handler validates untrusted bodies field-by-field, so typeof-narrowing and open dictionaries are the job, not slop */
/* oxlint-disable anti-slop/no-shape-in-symbol-names -- Workers AI embeddings wire response field is literally `shape` */

import {
  fetchAiUpstream,
  filteredResponseHeaders,
  isEmbeddingInputs,
  isImageModel,
  isWorkersAiModel,
  readJsonBody,
  resolveModelName,
  transformOpenAiSseToWorkersAi,
  upstreamErrorResponse,
  upstreamHeaders,
  upstreamUrl,
  UpstreamRedirectError,
  usageLimitResponse,
  wrapSseWithTerminalError,
} from "./ai-utils.ts";
import { asRecord, asString, isRecord, json } from "./auth.ts";
import type { AiSettings } from "./config.ts";
import type { ProxyDeps } from "./env.ts";

/**
 * Native provider base URLs. Void resolves these through the Cloudflare AI
 * gateway (`AI.gateway(id).getUrl(provider)`); Noite has no gateway, so calls
 * go provider-native. Keys must stay identical to the runtime's
 * `PROVIDER_KEY_MAP` (the runtime rejects unknown providers before sending, so
 * the proxy's own check is defense in depth).
 */
export const PROVIDER_BASE_URLS: Record<string, string> = {
  anthropic: "https://api.anthropic.com/v1",
  // Baseten dedicated deployments live on model-specific subdomains; this is
  // the public OpenAI-compatible endpoint for catalog models.
  baseten: "https://inference.baseten.co/v1",
  cartesia: "https://api.cartesia.ai",
  cerebras: "https://api.cerebras.ai/v1",
  cohere: "https://api.cohere.com/v2",
  deepgram: "https://api.deepgram.com/v1",
  deepseek: "https://api.deepseek.com",
  elevenlabs: "https://api.elevenlabs.io/v1",
  fal: "https://fal.run",
  "google-ai-studio": "https://generativelanguage.googleapis.com/v1beta",
  grok: "https://api.x.ai/v1",
  groq: "https://api.groq.com/openai/v1",
  huggingface: "https://router.huggingface.co",
  ideogram: "https://api.ideogram.ai",
  mistral: "https://api.mistral.ai/v1",
  openai: "https://api.openai.com/v1",
  openrouter: "https://openrouter.ai/api/v1",
  parallel: "https://api.parallel.ai",
  perplexity: "https://api.perplexity.ai",
  replicate: "https://api.replicate.com/v1",
};

/**
 * Per-provider auth header/prefix — the runtime's direct-path table (the
 * provider-native conventions), NOT the proxy's single-entry table (Void's
 * proxy calls gateway URLs where Cloudflare normalizes auth). Providers not
 * listed here fall back to `Authorization: Bearer <key>`. A caller's
 * `apiKeyHeader`/`apiKeyPrefix` override still wins.
 */
export const PROVIDER_AUTH_DEFAULTS: Record<
  string,
  { header: string; prefix: string }
> = {
  anthropic: { header: "x-api-key", prefix: "" },
  baseten: { header: "authorization", prefix: "Api-Key " },
  cartesia: { header: "x-api-key", prefix: "" },
  deepgram: { header: "authorization", prefix: "Token " },
  elevenlabs: { header: "xi-api-key", prefix: "" },
  fal: { header: "authorization", prefix: "Key " },
  "google-ai-studio": { header: "x-goog-api-key", prefix: "" },
  ideogram: { header: "Api-Key", prefix: "" },
  parallel: { header: "x-api-key", prefix: "" },
};

const VOID_FILE_MARKER = "__voidFile";

type SerializedFileInput = Readonly<{
  [VOID_FILE_MARKER]: true;
  data: string;
  name?: string;
  type?: string;
}>;

/**
 * The serializer's envelope, tagged by `type`. Payload fields stay `unknown`:
 * the pre-machine code forwarded them straight to `fetch`/`Headers`/`FormData`,
 * whose WebIDL conversion is the coercion contract, so decoding must not
 * pre-coerce or reject them.
 */
type SerializedProviderBody = Readonly<
  | { type: "none" }
  | { type: "json"; value: unknown }
  | { type: "text"; data: unknown; contentType?: unknown }
  | { type: "base64"; data: unknown; contentType?: unknown }
  | { type: "form"; entries: unknown }
>;

class BadRequestError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BadRequestError";
  }
}

const isSerializedFileInput = (
  value: unknown
): value is SerializedFileInput => {
  if (!isRecord(value)) {
    return false;
  }

  const marker = value[VOID_FILE_MARKER];
  const { data, name, type } = value;

  return (
    marker === true &&
    typeof data === "string" &&
    (name === undefined || typeof name === "string") &&
    (type === undefined || typeof type === "string")
  );
};

const base64ToBytes = (base64: unknown): Uint8Array => {
  let binary: string;

  try {
    // SAFETY: `atob` applies the same WebIDL string coercion the old cast
    // relied on; an unusable value still becomes BadRequestError below.
    binary = atob(base64 as string);
  } catch {
    throw new BadRequestError("invalid file data");
  }

  const bytes = new Uint8Array(binary.length);
  let offset = 0;

  for (const ch of binary) {
    bytes[offset] = ch.codePointAt(0) ?? 0;
    offset += 1;
  }

  return bytes;
};

const providerEndpointUrl = (baseUrl: string, endpoint: string): string => {
  const normalizedBase = baseUrl.endsWith("/") ? baseUrl.slice(0, -1) : baseUrl;

  const normalizedEndpoint = endpoint.startsWith("/")
    ? endpoint.slice(1)
    : endpoint;

  return `${normalizedBase}/${normalizedEndpoint}`;
};

const isUnsafeProviderPath = (path: string): boolean => {
  if (/^(?:[a-z][a-z0-9+.-]*:)?\/\//iu.test(path) || path.includes("\\")) {
    return true;
  }

  const pathname = path.split(/[?#]/u, 1)[0] ?? "";

  for (const segment of pathname.split("/")) {
    try {
      if (decodeURIComponent(segment) === "..") {
        return true;
      }
    } catch {
      return true;
    }
  }

  return false;
};

/**
 * Provider envelope states, decoded from the runtime's serializer output:
 * `none` / `json` / `text` / `base64` / `form`, with an unknown tag degrading
 * to `none` (the historical, wire-stable behavior: it sends no body).
 *
 * ```mermaid
 * stateDiagram-v2
 *     [*] --> None: missing tag / unknown tag
 *     [*] --> Json: type=json
 *     [*] --> Text: type=text
 *     [*] --> Base64: type=base64
 *     [*] --> Form: type=form
 * ```
 *
 * Payload fields are forwarded unchanged and coerced by the same sinks as
 * before (`fetch` body, `Headers.set`, `FormData.append`), so every input
 * produces the old upstream request: `{type:"text",data:5}` still sends "5",
 * a truthy non-string `contentType` is stringified, and form `name`/`value`
 * are coerced. A non-iterable `entries` or a null entry still throws here
 * (mapped to 502), and bad file data stays the 400 it always was.
 */
const providerBody = (value: unknown): SerializedProviderBody => {
  const record = asRecord(value);

  switch (asString(record.type)) {
    case "base64": {
      return {
        contentType: record.contentType,
        data: record.data,
        type: "base64",
      };
    }

    case "form": {
      return { entries: record.entries, type: "form" };
    }

    case "json": {
      return { type: "json", value: record.value };
    }

    case "text": {
      return {
        contentType: record.contentType,
        data: record.data,
        type: "text",
      };
    }

    default: {
      return { type: "none" };
    }
  }
};

const appendSerializedFormValue = (
  form: FormData,
  name: unknown,
  value: unknown
): void => {
  if (isSerializedFileInput(value)) {
    const bytes = base64ToBytes(value.data);

    // SAFETY: exact-length fresh allocation, so `.buffer` holds exactly the file bytes.
    const blob = new Blob([bytes.buffer as ArrayBuffer], {
      type: value.type ?? "application/octet-stream",
    });

    // SAFETY: `FormData.append` applies the same WebIDL string coercion to the
    // field name and filename that the old raw cast relied on.
    form.append(name as string, blob, (value.name ?? name) as string);

    return;
  }

  // SAFETY: `FormData.append` coerces name and value to strings, as before.
  form.append(name as string, value as string);
};

const providerRequestBody = (
  body: SerializedProviderBody
): {
  body?: BodyInit | null;
  contentType?: unknown;
} => {
  if (body.type === "none") {
    return {};
  }

  if (body.type === "json") {
    return {
      body: JSON.stringify(body.value),
      contentType: "application/json",
    };
  }

  if (body.type === "text") {
    // SAFETY: `fetch` coerces the body exactly as the old cast did (String for
    // primitives, no body for null/undefined).
    return {
      body: body.data as BodyInit | null | undefined,
      contentType: body.contentType,
    };
  }

  if (body.type === "base64") {
    const raw = base64ToBytes(body.data);

    // SAFETY: exact-length fresh allocation, so `.buffer` holds exactly the payload bytes.
    return { body: raw.buffer as ArrayBuffer, contentType: body.contentType };
  }

  const form = new FormData();

  // SAFETY: `entries` is the serializer's array; a non-iterable value throws
  // here exactly as the old `for…of` did (the handler maps that to 502).
  for (const entry of body.entries as readonly unknown[]) {
    // SAFETY: raw property access reproduces the old coercion: a primitive
    // entry yields undefined fields, null/undefined entries throw (502).
    const { name, value } = entry as { name?: unknown; value?: unknown };

    appendSerializedFormValue(form, name, value);
  }

  return { body: form };
};

const headersFromRecord = (value: unknown): Headers => {
  const headers = new Headers();

  for (const [key, headerValue] of Object.entries(asRecord(value))) {
    if (typeof headerValue === "string") {
      headers.set(key, headerValue);
    }
  }

  return headers;
};

const providerAuthDefaults = (
  provider: string
): {
  header: string;
  prefix: string;
} =>
  PROVIDER_AUTH_DEFAULTS[provider] ?? {
    header: "authorization",
    prefix: "Bearer ",
  };

const applyProviderHeaders = ({
  headers,
  provider,
  providerKey,
  apiKeyHeader,
  apiKeyPrefix,
  contentType,
}: {
  headers: Headers;
  provider: string;
  providerKey: string;
  apiKeyHeader?: string | null;
  apiKeyPrefix?: string | null;
  contentType?: unknown;
}): Headers => {
  const defaults = providerAuthDefaults(provider);
  const keyHeader = apiKeyHeader ?? defaults.header;
  const keyPrefix = apiKeyPrefix ?? defaults.prefix;

  headers.set(keyHeader, `${keyPrefix}${providerKey}`);

  if (contentType && !headers.has("content-type")) {
    // SAFETY: `Headers.set` applies the same WebIDL string coercion the old
    // raw `contentType` relied on.
    headers.set("content-type", contentType as string);
  }

  return headers;
};

const providerErrorResponse = async (
  response: Response
): Promise<{ error: string; status: number }> => {
  const text = await response.text();
  let error: string;

  try {
    const parsed: unknown = JSON.parse(text);
    error =
      isRecord(parsed) &&
      isRecord(parsed.error) &&
      typeof parsed.error.message === "string"
        ? parsed.error.message
        : text;
  } catch {
    error = text;
  }

  const status =
    Number.isInteger(response.status) &&
    response.status >= 400 &&
    response.status <= 599
      ? response.status
      : 502;

  return { error, status };
};

export const handleAiProvider = async (
  body: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const provider = asString(body.provider);
  const path = asString(body.path);
  const method = asString(body.method) ?? "POST";
  const providerKey = asString(body.providerKey);
  const apiKeyHeader = asString(body.apiKeyHeader);
  const apiKeyPrefix = asString(body.apiKeyPrefix);

  if (!provider) {
    return json({ error: "provider required" }, 400);
  }

  if (!path) {
    return json({ error: "path required" }, 400);
  }

  if (!providerKey) {
    return json({ error: "providerKey required" }, 400);
  }

  const baseUrl = PROVIDER_BASE_URLS[provider];

  if (!baseUrl) {
    return json({ error: `unknown provider '${provider}'` }, 400);
  }

  if (isUnsafeProviderPath(path)) {
    return json({ error: "path must be relative" }, 400);
  }

  try {
    const requestBody = providerRequestBody(providerBody(body.body));

    const headers = applyProviderHeaders({
      apiKeyHeader,
      apiKeyPrefix,
      contentType: requestBody.contentType,
      headers: headersFromRecord(body.headers),
      provider,
      providerKey,
    });

    const upstream = deps.fetchUpstream ?? fetch;

    const response = await fetchAiUpstream(
      upstream,
      providerEndpointUrl(baseUrl, path),
      {
        body: requestBody.body,
        headers,
        method,
      }
    );

    if (response.status === 429) {
      return usageLimitResponse(response.headers.get("retry-after"));
    }

    if (!response.ok) {
      const { error, status } = await providerErrorResponse(response);

      return json({ error }, status);
    }

    // Byte passthrough (streams SSE frames untouched).
    return new Response(response.body, {
      headers: filteredResponseHeaders(response),
      status: response.status,
    });
  } catch (error) {
    if (error instanceof BadRequestError) {
      return json({ error: error.message }, 400);
    }

    if (error instanceof UpstreamRedirectError) {
      return error.toResponse();
    }

    const message = error instanceof Error ? error.message : String(error);
    console.error("AI provider error:", message);

    return json({ error: "upstream error" }, 502);
  }
};

const CHAT_PASSTHROUGH_FIELDS = [
  "max_tokens",
  "max_completion_tokens",
  "temperature",
  "top_p",
  "n",
  "stop",
  "frequency_penalty",
  "presence_penalty",
  "logit_bias",
  "user",
  "seed",
  "response_format",
  "parallel_tool_calls",
  "stream",
  "stream_options",
  "service_tier",
  "reasoning_effort",
  "verbosity",
  "store",
  "metadata",
  "modalities",
  "prediction",
  "web_search_options",
] as const;

const IMAGE_REQUEST_FIELDS = [
  "n",
  "size",
  "quality",
  "style",
  "user",
  "seed",
  "background",
  "output_format",
  "output_compression",
  "moderation",
  "response_format",
] as const;

const decodeBase64Bytes = (value: string): Uint8Array => {
  let binary: string;

  try {
    binary = atob(value);
  } catch {
    throw new Error("invalid base64 image data");
  }

  const bytes = new Uint8Array(binary.length);

  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.codePointAt(index) ?? 0;
  }

  return bytes;
};

const normalizeChatMessages = (raw: unknown): unknown[] => {
  if (!Array.isArray(raw)) {
    return [];
  }

  return raw.map((message) => {
    if (!isRecord(message) || !Array.isArray(message.content)) {
      return message;
    }

    return {
      ...message,
      content: message.content.map((part) => {
        if (
          isRecord(part) &&
          part.type === undefined &&
          typeof part.text === "string"
        ) {
          return { ...part, type: "text" };
        }

        return part;
      }),
    };
  });
};

/** Workers AI accepts legacy `{name, description, parameters}` tools; OpenAI requires the `function` wrapper. */
const normalizeChatTools = (raw: unknown[]): unknown[] =>
  raw.map((tool) => {
    if (!isRecord(tool) || isRecord(tool.function)) {
      return tool;
    }

    if (typeof tool.name !== "string") {
      return tool;
    }

    const fn: Record<string, unknown> = { name: tool.name };

    if (typeof tool.description === "string") {
      fn.description = tool.description;
    }

    if (tool.parameters !== undefined) {
      fn.parameters = tool.parameters;
    }

    return { function: fn, type: "function" };
  });

const normalizeToolChoice = (choice: unknown): unknown => {
  if (
    isRecord(choice) &&
    typeof choice.name === "string" &&
    choice.type === undefined
  ) {
    return { function: { name: choice.name }, type: "function" };
  }

  return choice;
};

const contentText = (value: unknown): string => {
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

const toolCallsFromOpenAi = (raw: unknown): unknown[] | null => {
  if (!Array.isArray(raw)) {
    return null;
  }

  const calls: Record<string, unknown>[] = [];

  for (const item of raw) {
    if (!isRecord(item)) {
      continue;
    }

    const fn = isRecord(item.function) ? item.function : item;
    const name = typeof fn.name === "string" ? fn.name : null;

    if (!name) {
      continue;
    }

    let args: unknown = fn.arguments;

    if (typeof args === "string") {
      try {
        args = JSON.parse(args);
      } catch {
        // Keep the raw string when the upstream did not send JSON arguments.
      }
    }

    calls.push(args === undefined ? { name } : { arguments: args, name });
  }

  return calls.length > 0 ? calls : null;
};

/**
 * Translate an OpenAI chat-completion response into the Workers AI result
 * shape `void/ai` exposes for `@cf/...` models:
 * `{ response, tool_calls?, usage? }`.
 */
const mapWorkersAiChatResult = (data: unknown): Record<string, unknown> => {
  const record = isRecord(data) ? data : {};
  const choices = Array.isArray(record.choices) ? record.choices : [];

  if (choices.length === 0 && typeof record.response === "string") {
    return record;
  }

  const first = isRecord(choices[0]) ? choices[0] : {};
  const message = isRecord(first.message) ? first.message : {};
  const toolSource = message.tool_calls ?? message.function_call;
  const toolCalls = toolCallsFromOpenAi(toolSource);

  const result: Record<string, unknown> = {
    response: contentText(message.content) || contentText(first.text),
  };

  if (toolCalls) {
    result.tool_calls = toolCalls;
  }

  if (isRecord(record.usage)) {
    result.usage = record.usage;
  }

  return result;
};

const buildChatBody = (
  resolved: string,
  inputs: Record<string, unknown>
): Record<string, unknown> | Response => {
  let messages: unknown[];

  if (inputs.messages !== undefined) {
    if (!Array.isArray(inputs.messages)) {
      return json({ error: "messages must be an array" }, 400);
    }

    messages = normalizeChatMessages(inputs.messages);
  } else if (typeof inputs.prompt === "string") {
    messages = [{ content: inputs.prompt, role: "user" }];
  } else if (inputs.prompt === undefined) {
    return json(
      {
        error: "model input not supported",
        message:
          'Noite /ai/run expects chat inputs ({ messages: [...] }) or { prompt: "..." }.',
      },
      400
    );
  } else {
    return json({ error: "prompt must be a string" }, 400);
  }

  if (inputs.tools !== undefined && !Array.isArray(inputs.tools)) {
    return json({ error: "tools must be an array" }, 400);
  }

  const body: Record<string, unknown> = { messages, model: resolved };

  for (const field of CHAT_PASSTHROUGH_FIELDS) {
    if (inputs[field] !== undefined) {
      body[field] = inputs[field];
    }
  }

  if (Array.isArray(inputs.tools)) {
    body.tools = normalizeChatTools(inputs.tools);
  }

  if (inputs.tool_choice !== undefined) {
    body.tool_choice = normalizeToolChoice(inputs.tool_choice);
  }

  return body;
};

const handleChatRun = async (
  ai: AiSettings,
  resolved: string,
  inputs: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const stream = inputs.stream === true;
  const openAiBody = buildChatBody(resolved, inputs);

  if (openAiBody instanceof Response) {
    return openAiBody;
  }

  const upstream = deps.fetchUpstream ?? fetch;

  const response = await fetchAiUpstream(
    upstream,
    upstreamUrl(ai.baseUrl, "chat/completions"),
    {
      body: JSON.stringify(openAiBody),
      headers: upstreamHeaders(ai.apiKey),
      method: "POST",
    }
  );

  if (!response.ok) {
    return upstreamErrorResponse(response);
  }

  const contentType = response.headers.get("content-type")?.toLowerCase() ?? "";

  if (stream && contentType.includes("text/event-stream") && response.body) {
    const transformed = isWorkersAiModel(resolved)
      ? transformOpenAiSseToWorkersAi(response.body)
      : wrapSseWithTerminalError(response.body);

    return new Response(transformed, {
      headers: {
        "cache-control": "no-cache",
        "content-type": "text/event-stream",
      },
    });
  }

  if (isWorkersAiModel(resolved)) {
    const data = await readJsonBody(response);

    if (data === null) {
      return json({ error: "invalid upstream response" }, 502);
    }

    return json(mapWorkersAiChatResult(data));
  }

  return new Response(response.body, {
    headers: filteredResponseHeaders(response),
    status: response.status,
  });
};

const embeddingVectors = (entries: unknown[]): number[][] => {
  const ordered = entries
    .map((entry, index) => ({ entry, index }))
    .toSorted((left, right) => {
      const leftIndex =
        isRecord(left.entry) && typeof left.entry.index === "number"
          ? left.entry.index
          : left.index;

      const rightIndex =
        isRecord(right.entry) && typeof right.entry.index === "number"
          ? right.entry.index
          : right.index;

      return leftIndex - rightIndex;
    })
    .map(({ entry }) => entry);

  const vectors: number[][] = [];

  for (const entry of ordered) {
    if (Array.isArray(entry) && entry.every((v) => typeof v === "number")) {
      // SAFETY: the guard above checked every element is a number.
      vectors.push(entry as number[]);
    } else if (
      isRecord(entry) &&
      Array.isArray(entry.embedding) &&
      entry.embedding.every((v) => typeof v === "number")
    ) {
      // SAFETY: the guard above checked every element is a number.
      vectors.push(entry.embedding as number[]);
    }
  }

  return vectors;
};

const handleEmbeddingRun = async (
  ai: AiSettings,
  resolved: string,
  inputs: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const openAiBody: Record<string, unknown> = {
    input: inputs.text,
    model: resolved,
  };

  for (const field of ["encoding_format", "dimensions", "user"] as const) {
    if (inputs[field] !== undefined) {
      openAiBody[field] = inputs[field];
    }
  }

  const upstream = deps.fetchUpstream ?? fetch;

  const response = await fetchAiUpstream(
    upstream,
    upstreamUrl(ai.baseUrl, "embeddings"),
    {
      body: JSON.stringify(openAiBody),
      headers: upstreamHeaders(ai.apiKey),
      method: "POST",
    }
  );

  if (!response.ok) {
    return upstreamErrorResponse(response);
  }

  const data = await readJsonBody(response);
  const entries = isRecord(data) && Array.isArray(data.data) ? data.data : null;

  if (!entries) {
    return json({ error: "invalid upstream response" }, 502);
  }

  const vectors = embeddingVectors(entries);

  if (vectors.length === 0) {
    return json({ error: "invalid upstream response" }, 502);
  }

  return json({
    data: vectors,
    shape: [vectors.length, vectors[0]?.length ?? 0],
  });
};

const buildImageBody = (
  resolved: string,
  inputs: Record<string, unknown>
): Record<string, unknown> | Response => {
  if (typeof inputs.prompt !== "string" || inputs.prompt.length === 0) {
    return json({ error: "prompt required" }, 400);
  }

  const body: Record<string, unknown> = {
    model: resolved,
    prompt: inputs.prompt,
  };

  for (const field of IMAGE_REQUEST_FIELDS) {
    if (inputs[field] !== undefined) {
      body[field] = inputs[field];
    }
  }

  if (body.response_format === undefined) {
    body.response_format = "b64_json";
  }

  if (
    body.size === undefined &&
    typeof inputs.width === "number" &&
    typeof inputs.height === "number"
  ) {
    body.size = `${inputs.width}x${inputs.height}`;
  }

  return body;
};

const imageResultResponse = (data: unknown): Response => {
  const first =
    isRecord(data) && Array.isArray(data.data) && isRecord(data.data[0])
      ? data.data[0]
      : null;

  const encoded =
    first && typeof first.b64_json === "string" ? first.b64_json : null;

  if (!encoded) {
    return json({ error: "image response missing base64 data" }, 502);
  }

  let bytes: Uint8Array;

  try {
    bytes = decodeBase64Bytes(encoded);
  } catch {
    return json({ error: "invalid base64 image data" }, 502);
  }

  const mimeType =
    first && typeof first.mime_type === "string"
      ? first.mime_type
      : "image/png";

  // SAFETY: decodeBase64Bytes allocates a fresh Uint8Array, whose buffer is a plain ArrayBuffer.
  return new Response(bytes.buffer as ArrayBuffer, {
    headers: {
      "cache-control": "no-store",
      "content-type": mimeType,
    },
    status: 200,
  });
};

const handleImageRun = async (
  ai: AiSettings,
  resolved: string,
  inputs: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const openAiBody = buildImageBody(resolved, inputs);

  if (openAiBody instanceof Response) {
    return openAiBody;
  }

  const upstream = deps.fetchUpstream ?? fetch;

  const response = await fetchAiUpstream(
    upstream,
    upstreamUrl(ai.baseUrl, "images/generations"),
    {
      body: JSON.stringify(openAiBody),
      headers: upstreamHeaders(ai.apiKey),
      method: "POST",
    }
  );

  if (!response.ok) {
    return upstreamErrorResponse(response);
  }

  const contentType = response.headers.get("content-type")?.toLowerCase() ?? "";

  if (contentType.includes("json")) {
    return imageResultResponse(await readJsonBody(response));
  }

  return new Response(response.body, {
    headers: filteredResponseHeaders(response),
    status: response.status,
  });
};

export const handleAiRun = async (
  ai: AiSettings,
  body: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const requested = asString(body.model);

  if (!requested) {
    return json({ error: "model required" }, 400);
  }

  const inputs = asRecord(body.inputs);
  const resolved = resolveModelName(ai.aliases, requested);

  try {
    if (isEmbeddingInputs(inputs)) {
      return await handleEmbeddingRun(ai, resolved, inputs, deps);
    }

    if (isImageModel(resolved, inputs)) {
      return await handleImageRun(ai, resolved, inputs, deps);
    }

    return await handleChatRun(ai, resolved, inputs, deps);
  } catch (error) {
    if (error instanceof UpstreamRedirectError) {
      return error.toResponse();
    }

    const message = error instanceof Error ? error.message : String(error);
    console.error("AI run error:", message);

    return json({ error: "upstream error" }, 502);
  }
};
