//! The control UI's environment access gate (`/api/env-auth`): the pure pieces
//! of the hand-off the runner's edge 302s a browser into. The edge sends
//! `<control>/api/env-auth?env=<envId>&app=<appId>&return=<absolute env URL>`;
//! this module decides where the browser goes next — and never trusts the
//! host inside `return` (each environment host is always rebuilt from the
//! runner's own data: the legacy `<label>.<slug>.<base>` host and the flat
//! `<slug-prefix>-p-<hash8>.<base>` host. The `return` host only selects
//! between those two rebuilt hosts, so a flat-host visitor lands back on the
//! flat host instead of the Universal-SSL-uncovered legacy one).
//!
//! Client-safe on purpose: `login-panel` reuses `sameOriginPath` to come back
//! to this route after sign-in.

/** Control characters (tab, newline, CR, NUL, DEL) anywhere in a URL: the
 * WHATWG parser strips several of them *before* parsing, which re-forms a
 * protocol-relative URL (`"/\n//evil.example"` becomes `https://evil.example/`). */
const hasControlCharacter = (value: string): boolean => {
  for (const char of value) {
    const code = char.codePointAt(0) ?? 0;

    if (code < 0x20 || code === 0x7f) {
      return true;
    }
  }

  return false;
};

/** A rooted, same-origin path from `raw`, or null when it is not one. A
 * protocol-relative value (`//host`) resolves to another origin, a backslash
 * is normalized to `/` by browsers, and control characters are stripped by
 * the URL parser — all three are refused. */
export const sameOriginPath = (raw: string): string | null => {
  const trimmed = raw.trim();

  if (
    !trimmed.startsWith("/") ||
    trimmed.startsWith("//") ||
    trimmed.includes("\\") ||
    hasControlCharacter(trimmed)
  ) {
    return null;
  }

  return trimmed;
};

/** The environment's own host: `<label>.<slug>.<base>`, with the dev port when
 * the base is a `*.localhost` name. */
export const environmentHost = (
  label: string,
  slug: string,
  base: string,
  port: string
): string => `${label}.${slug}.${base}${port === "" ? "" : `:${port}`}`;

/** Longest project-slug prefix in a flat preview hostname: 48 + `-p-` (3) +
 * 8-char hash = 59, inside the 63-char DNS label limit. Mirrors
 * `MAX_SLUG_PREFIX` in `apps/runner/src/host/preview_auth.rs`. */
export const MAX_SLUG_PREFIX = 48;

/** The slug as it appears in a flat preview hostname: lowercase alphanumerics
 * with runs of anything else as one `-`, no leading/trailing `-`, `preview`
 * when nothing survives. Mirrors `slug_prefix` in
 * `apps/runner/src/host/preview_auth.rs`: the test is ASCII-only (no `i`
 * flag — Unicode lookalikes such as Kelvin K or `ſ` are separators, exactly
 * as the runner's `is_ascii_alphanumeric` treats them) and the lowercase
 * folds ASCII A-Z only, so the two stay byte-identical.
 */
export const previewSlugPrefix = (slug: string): string => {
  let out = "";

  for (const char of slug) {
    if (/^[a-zA-Z0-9]$/u.test(char)) {
      out +=
        char >= "A" && char <= "Z"
          ? String.fromCodePoint((char.codePointAt(0) ?? 0) + 32)
          : char;
    } else if (out !== "" && !out.endsWith("-")) {
      out += "-";
    }

    if (out.length >= MAX_SLUG_PREFIX) {
      break;
    }
  }

  while (out.endsWith("-")) {
    out = out.slice(0, -1);
  }

  return out === "" ? "preview" : out;
};

/** 8 lowercase hex chars of SHA-256 over `projectId + "\n" + sourceRef`:
 * the flat hostname's disambiguator. Mirrors `preview_hash8` in
 * `apps/runner/src/host/preview_auth.rs`. Async because the only universal
 * hash (browser, workerd, Bun) is WebCrypto. */
export const previewHash8 = async (
  projectId: string,
  sourceRef: string
): Promise<string> => {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(`${projectId}\n${sourceRef}`)
  );

  return [...new Uint8Array(digest).subarray(0, 4)]
    .map((byte) => byte.toString(16).padStart(2, "0"))
    .join("");
};

/** The environment's own flat host: `<slug-prefix>-p-<hash8>.<base>`, with
 * the dev port when the base is a `*.localhost` name. Mirrors
 * `flat_preview_hostname` in `apps/runner/src/host/preview_auth.rs`. */
export const flatPreviewHost = (
  slug: string,
  hash8: string,
  base: string,
  port: string
): string =>
  `${previewSlugPrefix(slug)}-p-${hash8}.${base}${port === "" ? "" : `:${port}`}`.toLowerCase();

/** Which of the environment's own hosts the browser came from: the flat host
 * when `raw` is an absolute URL on it, else the legacy host. The `return`
 * host is only a selector between the two rebuilt hosts — a `return` naming
 * any other host lands back on the legacy host, never off the environment. */
export const environmentHostForReturn = (
  raw: string,
  legacyHost: string,
  flatHost: string
): string => {
  let host: string;

  try {
    host = new URL(raw).host.toLowerCase();
  } catch {
    return legacyHost;
  }

  return host === flatHost.toLowerCase() ? flatHost : legacyHost;
};

/** The path (+query) of `raw` when it is an absolute URL on `expectedHost`,
 * else `/`. The absolute-URL check is what makes the redirect closed: a
 * `return` naming another host never leaves this environment. */
export const environmentReturnPath = (
  raw: string,
  expectedHost: string
): string => {
  if (raw.trim() === "") {
    return "/";
  }

  let url: URL;

  try {
    url = new URL(raw);
  } catch {
    return "/";
  }

  if (url.host.toLowerCase() !== expectedHost.toLowerCase()) {
    return "/";
  }

  return `${url.pathname}${url.search}`;
};

/** Where the control UI sends the browser once it holds a grant: the
 * environment's own `/__noite/auth`, with the token and the path to resume. */
export const envAuthLocation = (
  origin: string,
  token: string,
  returnPath: string
): string =>
  `${origin}/__noite/auth?token=${encodeURIComponent(token)}&return=${encodeURIComponent(returnPath)}`;
