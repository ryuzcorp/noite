// Outbound fetch helper for Worker code. Cloudflare Workers rejects
// `redirect: "error"` unless a compatibility flag is enabled, so server
// callers use `redirect: "manual"` and refuse any 3xx/opaque redirect
// themselves. Tokens and bearer headers must never follow a redirect to
// another origin.

export type FetchLike = typeof fetch;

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
