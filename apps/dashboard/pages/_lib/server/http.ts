// Outbound fetch helper for Worker code. Cloudflare Workers rejects
// `redirect: "error"` unless a compatibility flag is enabled, so server
// callers use `redirect: "manual"` and refuse any 3xx/opaque redirect
// themselves. Tokens and bearer headers must never follow a redirect to
// another origin.

export type FetchLike = typeof fetch;

/** Cap on OAuth discovery/token JSON responses. */
export const MAX_OAUTH_JSON_BYTES = 64 * 1024;

export async function fetchNoRedirect(
  fetchImpl: FetchLike,
  input: string | URL | Request,
  init: RequestInit = {},
): Promise<Response> {
  const response = await fetchImpl(input, { ...init, redirect: "manual" });
  if (response.type === "opaqueredirect" || (response.status >= 300 && response.status <= 399)) {
    throw new Error(`Redirect refused (${response.status}).`);
  }
  return response;
}

/** Read a JSON response body with a hard byte cap (no unbounded buffering). */
export async function readJsonLimited(
  response: Response,
  maxBytes = MAX_OAUTH_JSON_BYTES,
): Promise<unknown> {
  const lengthHeader = response.headers.get("content-length");
  if (lengthHeader !== null && /^\d+$/u.test(lengthHeader.trim())) {
    if (Number(lengthHeader.trim()) > maxBytes) {
      await response.body?.cancel().catch(() => {});
      throw new Error("Response body is too large.");
    }
  }
  if (response.body === null) {
    const text = await response.text();
    if (new TextEncoder().encode(text).byteLength > maxBytes) {
      throw new Error("Response body is too large.");
    }
    return JSON.parse(text) as unknown;
  }
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    if (value !== undefined && value.byteLength > 0) {
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        throw new Error("Response body is too large.");
      }
      chunks.push(value);
    }
  }
  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return JSON.parse(new TextDecoder().decode(combined)) as unknown;
}
