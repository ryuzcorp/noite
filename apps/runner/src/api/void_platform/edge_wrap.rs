//! Per-deploy edge dispatch wrapper (slice C follow-up).
//!
//! The stock CLI leaves redirect/header/fallback rules in the deploy manifest
//! for the *platform dispatch* to enforce — the uploaded worker bundle does
//! not (proven against 1.13.1: no rule text in the bundle, only
//! `redirectToHttps`). Cello has no dispatch layer, so the runner stages a
//! generated `__noite_edge.js` entry module and names it Cello `main`. It
//! imports the uploaded entry, applies the rules in dispatch order around
//! `fetch`, and re-exports everything else untouched (named Durable Object
//! classes via `export *`, `scheduled`/`queue`/tail handlers rebound from
//! the entry itself). Only `fetch` is wrapped.
//!
//! The matching engine ports Void's `@void/edge` (`pattern.ts`,
//! `routing-rules.ts`, `headers.ts`, `https.ts`, `runtime.ts`, plus the two
//! page-action helpers; MIT, attribution in SPEC.md "Void platform proxy")
//! token-for-token into the generated JS: no `RegExp` is ever built from
//! pattern text, so a tenant pattern cannot backtrack or blow engine size
//! limits, later `*` captures are non-capturing exactly like upstream, and
//! malformed (duplicate or digit-leading) capture names skip the rule.
//! `cookieIsolation` is `'origin'` exactly like the static runtime (each app
//! owns its hostname). `alwaysUseHttps` is enforced by the public edge
//! (Caddy automatic HTTPS / tunnel) on installs that have it, so the
//! wrapper's upgrade never fires there; plain-HTTP installs refuse the
//! manifest at deploy instead of shipping a redirect loop.
//!
//! Reserved platform paths (`/__void/*`) bypass every rule: the runner's
//! own migration endpoints must answer from the worker itself, never
//! through an https upgrade, redirect, rewrite, or header rule — otherwise
//! a catch-all tenant rule turns the migration probe into a 3xx or a page
//! and the deploy would go green with migrations silently skipped.

use serde_json::Value;

/// Staged entry wrapper filename. Reserved: an upload naming it fails the
/// deploy (it would replace the generated dispatch).
pub const WRAPPER_FILE: &str = "__noite_edge.js";

/// Whether the deploy needs the wrapper: any rule the asset layer cannot
/// serve (the worker bundle does not enforce them).
pub fn needs_wrapper(manifest: &Value) -> bool {
    ["redirectRules", "headerRules", "fallbackRules"]
        .iter()
        .any(|key| {
            manifest
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|rules| !rules.is_empty())
        })
        || super::manifest::workers_ai_binding(manifest).is_some()
}

/// The rules JSON embedded in the wrapper: only the fields the dispatcher
/// reads (host lowercased, exactly like the platform, which compares against
/// the lowercase `url.hostname`).
fn rules_json(manifest: &Value) -> Value {
    let take = |key: &str| {
        manifest
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|rule| {
                let obj = rule.as_object()?;
                let mut out = serde_json::Map::new();
                for field in ["source", "pattern", "destination", "status", "headers"] {
                    if let Some(value) = obj.get(field) {
                        out.insert(field.to_string(), value.clone());
                    }
                }
                if let Some(host) = obj.get("host").and_then(Value::as_str) {
                    out.insert("host".into(), Value::from(host.to_lowercase()));
                }
                Some(Value::Object(out))
            })
            .collect::<Vec<_>>()
    };
    serde_json::json!({
        "https": manifest.get("alwaysUseHttps") == Some(&Value::Bool(true)),
        "redirectRules": take("redirectRules"),
        "fallbackRules": take("fallbackRules"),
        "headerRules": take("headerRules"),
    })
}

/// The wrapper source for `entry` (e.g. `index.js`, relative to the same
/// directory the wrapper is staged in).
pub fn wrapper_source(entry: &str, manifest: &Value) -> String {
    let rules = serde_json::to_string(&rules_json(manifest)).unwrap_or_else(|_| "{}".into());
    // The entry name rides as JSON, never spliced as code: a module name
    // may legally contain quotes or semicolons.
    let entry_spec =
        serde_json::to_string(&format!("./{entry}")).unwrap_or_else(|_| "\"./index.js\"".into());
    let workers_ai = super::manifest::workers_ai_binding(manifest);
    let ai_binding_name = serde_json::to_string(&workers_ai).unwrap_or_else(|_| "null".into());
    let ai_helpers = if workers_ai.is_some() {
        r##"const __aiBindingName = __AI_BINDING_NAME__;
function __createAiBinding(env) {
  const proxy = env.__VOID_PROXY;
  if (!proxy || typeof proxy.fetch !== "function") {
    throw new Error("AI binding is unavailable: platform proxy is missing.");
  }
  const send = (action, payload, signal) =>
    proxy.fetch(`https://ai-proxy/ai/${action}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        action,
        ...payload,
        projectId: env.__PROJECT_ID,
        aiToken: env.__VOID_PROXY_TOKEN,
      }),
      ...(signal ? { signal } : {}),
    });
  const limitError = async (response) => {
    let body = null;
    try {
      body = await response.clone().json();
    } catch {}
    const error = new Error(
      (body && typeof body.message === "string" && body.message) ||
        "AI usage limit exceeded",
    );
    error.name = "UsageLimit";
    error.code = "usage_limit";
    error.status = 429;
    if (body && typeof body === "object") {
      if (body.resource !== undefined) error.resource = body.resource;
      if (body.reason !== undefined) error.reason = body.reason;
      if (body.retryAt !== undefined) error.retryAt = body.retryAt;
    }
    return error;
  };
  const readResult = async (response) => {
    const type = (response.headers.get("content-type") || "").toLowerCase();
    if (type.includes("json")) return response.json();
    return response.blob();
  };
  const run = async (model, inputs, options = {}) => {
    const { returnRawResponse = false, signal, ...rest } = options || {};
    const response = await send("run", { model, inputs, options: rest }, signal);
    if (returnRawResponse) return response;
    if (response.status === 429) throw await limitError(response);
    if (!response.ok) {
      throw new Error(`AI binding request failed with ${response.status}: ${await response.text()}`);
    }
    if (inputs && typeof inputs === "object" && inputs.stream === true) {
      return response.body;
    }
    return readResult(response);
  };
  const models = async (params) => {
    const response = await send("models", { inputs: params });
    if (response.status === 429) throw await limitError(response);
    if (!response.ok) {
      throw new Error(`AI binding models failed with ${response.status}: ${await response.text()}`);
    }
    return response.json();
  };
  const convert = async (files, options) => {
    const response = await send("toMarkdown", { inputs: files, options });
    if (response.status === 429) throw await limitError(response);
    if (!response.ok) {
      throw new Error(`AI binding toMarkdown failed with ${response.status}: ${await response.text()}`);
    }
    return response.json();
  };
  function toMarkdown(files, options) {
    if (arguments.length === 0) {
      return {
        transform: (docs, opts) => convert(docs, opts),
        supported: async () => [],
      };
    }
    return convert(files, options);
  }
  return {
    run,
    models,
    toMarkdown,
    gateway() {
      throw new Error("AI binding gateway() is not supported on this platform.");
    },
    autorag() {
      throw new Error("AI binding autorag() is not supported on this platform.");
    },
  };
}
function __resolveEnv(env) {
  if (!__aiBindingName || !env) return env;
  if (env[__aiBindingName]) return env;
  const binding = __createAiBinding(env);
  return new Proxy(env, {
    get(target, property, receiver) {
      if (property === __aiBindingName) return binding;
      return Reflect.get(target, property, receiver);
    },
    has(target, property) {
      return property === __aiBindingName || Reflect.has(target, property);
    },
  });
}
"##
        .replace("__AI_BINDING_NAME__", &ai_binding_name)
    } else {
        String::new()
    };
    let fetch_env = if workers_ai.is_some() {
        "__resolveEnv(env)"
    } else {
        "env"
    };
    let class_env = if workers_ai.is_some() {
        "__resolveEnv(env ?? this.env)"
    } else {
        "env ?? this.env"
    };
    format!(
        r##"// Generated by the Noite runner (Void platform spike): per-deploy edge
// dispatch. Ports Void @void/edge routing + headers + https upgrade
// (MIT; see SPEC.md "Void platform proxy"). Only fetch is wrapped; every
// other export passes through untouched.
import * as __upstream from {entry_spec};
const __def = __upstream.default ?? {{}};
const __cfg = {rules};
{ai_helpers}

const __redirects = __cfg.redirectRules ?? [];
const __fallbacks = __cfg.fallbackRules ?? [];
const __headers = __cfg.headerRules ?? [];

// --- pattern.ts (verbatim port of @void/edge 1.13.1; MIT) ---
// Each pattern is parsed once into tokens, and matching walks those tokens
// over the pathname. No RegExp is built from pattern text, so a pattern
// cannot hit engine size limits or backtrack: a match costs at most
// (steps) x (path length - pattern minimum + 1).
const __MAX_CACHE = 256;
function __lruGet(cache, key) {{
  const value = cache.get(key);
  if (value !== undefined) {{
    cache.delete(key);
    cache.set(key, value);
  }}
  return value;
}}
function __lruSet(cache, key, value) {{
  if (cache.size >= __MAX_CACHE) {{
    const first = cache.keys().next();
    if (!first.done) cache.delete(first.value);
  }}
  cache.set(key, value);
}}
const __isNameCharCode = (code) =>
  (code >= 48 && code <= 57) ||
  (code >= 65 && code <= 90) ||
  (code >= 97 && code <= 122) ||
  code === 95;
function __pushText(tokens, text) {{
  if (!text) return;
  const last = tokens.at(-1);
  if (last?.kind === "text") last.text += text;
  else tokens.push({{ kind: "text", text }});
}}
function __parseCapture(source) {{
  const tokens = [];
  const paramNames = [];
  let splatTaken = false;
  let index = 0;
  while (index < source.length) {{
    const character = source[index];
    if (character === ":") {{
      let end = index + 1;
      while (end < source.length && __isNameCharCode(source.charCodeAt(end))) end++;
      if (end === index + 1) {{
        __pushText(tokens, ":");
        index++;
        continue;
      }}
      const name = source.slice(index + 1, end);
      paramNames.push(name);
      const rest = source[end] === "*";
      tokens.push({{ kind: rest ? "any" : "seg", name }});
      index = rest ? end + 1 : end;
    }} else if (character === "*") {{
      // Later wildcards are non-capturing: the first takes every unit the
      // pair could take, so the second always matches ''.
      if (splatTaken) tokens.push({{ kind: "any" }});
      else {{
        paramNames.push("splat");
        tokens.push({{ kind: "any", name: "splat" }});
        splatTaken = true;
      }}
      index++;
    }} else {{
      let end = index + 1;
      while (end < source.length && source[end] !== ":" && source[end] !== "*") end++;
      __pushText(tokens, source.slice(index, end));
      index = end;
    }}
  }}
  return {{ tokens, paramNames }};
}}
function __parseStars(tokens, text) {{
  const parts = text.split("*");
  __pushText(tokens, parts[0]);
  for (let k = 1; k < parts.length; k++) {{
    tokens.push({{ kind: "any" }});
    __pushText(tokens, parts[k]);
  }}
}}
// Drop an `any` that directly follows another `any`: the first takes every
// unit the pair could take, so the second always matches ''. Every other
// step needs at least one unit, so a path of length m faces at most 2m + 1
// steps.
function __prepare(tokens) {{
  const steps = [];
  for (const token of tokens) {{
    if (!(token.kind === "any" && steps.at(-1)?.kind === "any")) steps.push(token);
  }}
  const starts = new Int32Array(steps.length + 1);
  steps.forEach((step, i) => {{
    const shortest = step.kind === "text" ? step.text.length : step.kind === "any" ? 0 : 1;
    starts[i + 1] = starts[i] + shortest;
  }});
  return {{ steps, starts, minLength: starts[steps.length] }};
}}
function __accepts(kind, code) {{
  if (kind === "seg") return code !== 47;
  return code !== 10 && code !== 13 && code !== 8232 && code !== 8233;
}}
function __stepBack(step, path, start, next, row) {{
  let found = 0;
  if (step.kind === "text") {{
    for (let d = row.length - 1; d >= 0; d--) {{
      const value = next[d] === 1 && path.startsWith(step.text, start + d) ? 1 : 0;
      row[d] = value;
      found |= value;
    }}
    return found === 1;
  }}
  const kind = step.kind;
  let after = 0;
  for (let d = row.length - 1; d >= 0; d--) {{
    after =
      (kind === "any"
        ? next[d] === 1 || (after === 1 && __accepts(kind, path.charCodeAt(start + d)))
        : (next[d] === 1 || after === 1) && __accepts(kind, path.charCodeAt(start + d)))
        ? 1
        : 0;
    row[d] = after;
    found |= after;
  }}
  return found === 1;
}}
function __endRow(width) {{
  const row = new Uint8Array(width);
  row[width - 1] = 1;
  return row;
}}
function __quickReject({{ steps, minLength }}, path) {{
  const first = steps[0];
  const last = steps.at(-1);
  return (
    path.length < minLength ||
    (first?.kind === "text" && !path.startsWith(first.text)) ||
    (last?.kind === "text" && !path.endsWith(last.text))
  );
}}
function __matches(prepared, path) {{
  if (__quickReject(prepared, path)) return false;
  const {{ steps, starts, minLength }} = prepared;
  let next = __endRow(path.length - minLength + 1);
  let row = new Uint8Array(next.length);
  const first = steps[0]?.kind === "text" ? 1 : 0;
  for (let i = steps.length - 1; i >= first; i--) {{
    if (!__stepBack(steps[i], path, starts[i], next, row)) return false;
    const done = next;
    next = row;
    row = done;
  }}
  return next[0] === 1;
}}
function __greedyEnd(step, path, p, d, next) {{
  if (step.kind === "text") return p + step.text.length;
  const shortest = step.kind === "any" ? 0 : 1;
  const longest = next.length - 1 - d + shortest;
  let k = 0;
  while (k < longest && __accepts(step.kind, path.charCodeAt(p + k))) k++;
  while (k > shortest && next[d + k - shortest] !== 1) k--;
  return p + k;
}}
function __greedyEnds(prepared, path, upTo) {{
  if (__quickReject(prepared, path)) return null;
  const {{ steps, starts, minLength }} = prepared;
  const n = steps.length;
  const width = path.length - minLength + 1;
  const size = n * width <= 65536 ? 1 : Math.ceil(Math.sqrt(n));
  const saved = new Map([[n, __endRow(width)]]);
  let next = __endRow(width);
  let row = new Uint8Array(width);
  const first = steps[0]?.kind === "text" ? 1 : 0;
  for (let i = n - 1; i >= first; i--) {{
    if (!__stepBack(steps[i], path, starts[i], next, row)) return null;
    if (i % size === 0) saved.set(i, row.slice());
    const done = next;
    next = row;
    row = done;
  }}
  if (next[0] !== 1) return null;
  const pool = Array.from({{ length: size }}, () => new Uint8Array(width));
  let top = 0;
  const rowAt = (r) => (r === top ? saved.get(r) : pool[r % size]);
  const ends = new Int32Array(upTo + 1);
  let p = 0;
  for (let i = 0; i <= upTo; i++) {{
    if (i + 1 > top) {{
      top = Math.min(n, Math.ceil((i + 1) / size) * size);
      for (let r = top - 1; r > i; r--) __stepBack(steps[r], path, starts[r], rowAt(r + 1), pool[r % size]);
    }}
    p = __greedyEnd(steps[i], path, p, p - starts[i], rowAt(i + 1));
    ends[i] = p;
  }}
  return ends;
}}
const __compileCache = new Map();
function __compile(source) {{
  const cached = __lruGet(__compileCache, source);
  if (cached) return cached;
  const {{ tokens, paramNames }} = __parseCapture(source);
  let error;
  const seen = new Set();
  for (const name of paramNames) {{
    if (seen.has(name)) error ??= `Duplicate capture group name "${{name}}"`;
    else if (name.charCodeAt(0) >= 48 && name.charCodeAt(0) <= 57)
      error ??= `Invalid capture group name "${{name}}"`;
    seen.add(name);
  }}
  const prepared = __prepare(tokens);
  let lastNamed = -1;
  prepared.steps.forEach((step, i) => {{
    if (step.kind !== "text" && step.name) lastNamed = i;
  }});
  const compiled = {{ ...prepared, paramNames, error, lastNamed }};
  __lruSet(__compileCache, source, compiled);
  return compiled;
}}
function __matchPatternCaptures(pattern, pathname) {{
  const compiled = __compile(pattern);
  if (compiled.error) return null;
  const {{ steps, lastNamed }} = compiled;
  const ends = lastNamed === -1 ? undefined : __greedyEnds(compiled, pathname, lastNamed);
  if (ends === null || (ends === undefined && !__matches(compiled, pathname))) return null;
  const params = {{}};
  Object.setPrototypeOf(params, null);
  for (const name of compiled.paramNames) params[name] = "";
  for (let i = 0; ends && i <= lastNamed; i++) {{
    const step = steps[i];
    if (step.kind !== "text" && step.name)
      params[step.name] = pathname.slice(i === 0 ? 0 : ends[i - 1], ends[i]);
  }}
  return params;
}}
const __literalCache = new Map();
function __matchLiteralPattern(pattern, pathname) {{
  let prepared = __lruGet(__literalCache, pattern);
  if (!prepared) {{
    const tokens = [];
    __parseStars(tokens, pattern);
    prepared = __prepare(tokens);
    __lruSet(__literalCache, pattern, prepared);
  }}
  return __matches(prepared, pathname);
}}
function __substituteParams(destination, params) {{
  const result = destination.replaceAll(/:([A-Za-z0-9_]+)\*?/g, (whole, name) => params[name] ?? whole);
  if (/^[/\\]{{2}}/.test(result) && !/^[/\\]{{2}}/.test(destination)) {{
    return "/" + result.replace(/^[/\\]+/, "");
  }}
  return result;
}}

// --- routing-rules.ts ---
function __applyRouting(pathname, rules, requestHost) {{
  if (!rules?.length) return null;
  for (const rule of rules) {{
    if (rule.host && rule.host !== requestHost) continue;
    try {{
      const compiled = __compile(rule.source);
      if (compiled.error) throw new SyntaxError(compiled.error);
    }} catch (err) {{
      console.warn(
        `[dispatch] skipping routing rule with invalid source ${{JSON.stringify(rule.source)}}: ${{err instanceof Error ? err.message : String(err)}}`,
      );
      continue;
    }}
    const params = __matchPatternCaptures(rule.source, pathname);
    if (!params) continue;
    const destination = __substituteParams(rule.destination, params);
    if (rule.status === 200) return {{ type: "rewrite", destination }};
    return {{ type: "redirect", destination, status: rule.status }};
  }}
  return null;
}}
function __mergeQuery(destination, requestSearch) {{
  if (!requestSearch || requestSearch === "?") return destination;
  const fragIdx = destination.indexOf("#");
  const base = fragIdx === -1 ? destination : destination.slice(0, fragIdx);
  const fragment = fragIdx === -1 ? "" : destination.slice(fragIdx);
  const destQueryIdx = base.indexOf("?");
  if (destQueryIdx === -1) return base + requestSearch + fragment;
  if (destQueryIdx === base.length - 1) return base.slice(0, destQueryIdx) + fragment;
  const reqParams = new URLSearchParams(requestSearch);
  const destParams = new URLSearchParams(base.slice(destQueryIdx + 1));
  for (const [key, value] of reqParams) {{
    if (!destParams.has(key)) destParams.append(key, value);
  }}
  return base.slice(0, destQueryIdx) + "?" + destParams.toString() + fragment;
}}

// --- https.ts ---
function __redirectToHttps(request) {{
  const url = new URL(request.url);
  const host = url.hostname;
  const ipv4Loopback =
    host.split(".").length === 4 &&
    host.split(".")[0] === "127" &&
    host.split(".").every((p) => p !== "" && /^[0-9]+$/.test(p));
  if (
    url.protocol !== "http:" ||
    host === "localhost" ||
    host.endsWith(".localhost") ||
    ipv4Loopback ||
    host === "[::1]" ||
    url.pathname.startsWith("/.well-known/acme-challenge/") ||
    url.pathname.startsWith("/.well-known/pki-validation/")
  ) {{
    return undefined;
  }}
  url.protocol = "https:";
  url.port = "";
  return Response.redirect(url.href, 308);
}}

// --- pages-protocol.ts (result-cache protection only) ---
const __ACTION_RESULT_TYPE = "application/vnd.void.action-result+json";
function __isActionResult(headers) {{
  return (headers.get("Content-Type") ?? "").split(";", 1)[0]?.trim().toLowerCase() === __ACTION_RESULT_TYPE;
}}
function __hasProtectedContentType(response) {{
  const {{ headers, status }} = response;
  return (
    __isActionResult(headers) ||
    (status === 422 &&
      headers.get("X-VoidPages-Action-Validation") === "true" &&
      headers.get("Content-Type") === "application/json")
  );
}}
function __protectActionCache(headers, original = headers) {{
  if (
    !original.has("X-VoidPages-Action-Result") &&
    original.get("X-VoidPages-Action-Validation") !== "true" &&
    !__isActionResult(original)
  ) {{
    return;
  }}
  headers.set("Cache-Control", "no-store");
  headers.delete("CDN-Cache-Control");
  headers.delete("Cloudflare-CDN-Cache-Control");
  headers.delete("Surrogate-Control");
}}

// --- headers.ts (cookieIsolation 'origin', like the static runtime) ---
function __applyHeaders(response, pathname, rules) {{
  if (!rules || rules.length === 0) return response;
  // A 101 (or any upgrade response) is a live socket, not an HTTP body:
  // rebuilding it as a plain Response would drop the peer.
  const __upgrade = response.headers.get("upgrade");
  if (
    response.status === 101 ||
    response.webSocket ||
    (__upgrade && __upgrade.toLowerCase() === "websocket")
  )
    return response;
  const matched = [];
  for (const rule of rules) {{
    if (__matchLiteralPattern(rule.pattern, pathname)) matched.push(...rule.headers);
  }}
  if (matched.length === 0) return response;
  const out = new Response(response.body, response);
  for (const [name, value] of matched) {{
    if (name.toLowerCase() === "content-type" && __hasProtectedContentType(response)) continue;
    out.headers.set(name, value);
  }}
  __protectActionCache(out.headers, response.headers);
  return out;
}}

// --- runtime.ts (dispatch order) ---
function __rewriteUrl(url, destination) {{
  const rewritten = new URL(url);
  const dest = new URL(destination, url);
  rewritten.pathname = dest.pathname;
  rewritten.search = dest.search || url.search;
  return rewritten;
}}
async function __dispatchFetch(request, env, ctx, callUpstream) {{
  const originalUrl = new URL(request.url);
  // Reserved platform paths bypass everything below: the runner stages
  // and probes the worker's own `/__void/*` endpoints, so no https
  // upgrade, redirect, rewrite, fallback, or header rule may touch them.
  // (A catch-all tenant rule would otherwise turn the migration probe
  // into a 3xx or a page and the deploy would go green with migrations
  // silently skipped.)
  if (originalUrl.pathname === "/__void" || originalUrl.pathname.startsWith("/__void/")) {{
    return callUpstream(request, env, ctx);
  }}
  if (__cfg.https) {{
    const upgrade = __redirectToHttps(request);
    if (upgrade) return upgrade;
  }}
  let effectiveUrl = new URL(originalUrl);
  let effectiveRequest = request;
  const route = __applyRouting(effectiveUrl.pathname, __redirects, effectiveUrl.hostname);
  if (route?.type === "redirect") {{
    return __applyHeaders(
      new Response(null, {{
        status: route.status,
        headers: {{ location: __mergeQuery(route.destination, effectiveUrl.search) }},
      }}),
      effectiveUrl.pathname,
      __headers,
    );
  }}
  if (route?.type === "rewrite") {{
    effectiveUrl = __rewriteUrl(effectiveUrl, route.destination);
    effectiveRequest = new Request(effectiveUrl.toString(), request);
    effectiveRequest.headers.set("X-Void-Original-URL", originalUrl.toString());
  }}
  let response = await callUpstream(effectiveRequest, env, ctx);
  if (response.status === 404) {{
    const fallback = __applyRouting(effectiveUrl.pathname, __fallbacks, effectiveUrl.hostname);
    if (fallback?.type === "rewrite") {{
      effectiveUrl = __rewriteUrl(effectiveUrl, fallback.destination);
      effectiveRequest = new Request(effectiveUrl.toString(), request);
      effectiveRequest.headers.set("X-Void-Original-URL", originalUrl.toString());
      response = await callUpstream(effectiveRequest, env, ctx);
    }}
  }}
  return __applyHeaders(response, effectiveUrl.pathname, __headers);
}}

// The stock platform build exports its entrypoint as a class
// (`export default entry_default`: a WorkerEntrypoint-style handler the
// platform constructs), as a `{{ fetch }}` object, or as a bare fetch
// function. A class cannot be called — subclass it and override fetch;
// other shapes wrap in an object. Anything without fetch at all
// (workerless static entry) falls back to the asset tree the generated
// config declares. Non-fetch handlers (scheduled, queue, tail, RPC
// methods) pass through untouched either way.
const __isClass = (fn) =>
  typeof fn === "function" && /^class[\s{{]/.test(Function.prototype.toString.call(fn));
const __plainUpstream =
  typeof __def.fetch === "function"
    ? __def.fetch.bind(__def)
    : typeof __def === "function" && !__isClass(__def)
      ? __def
      : null;
const __assetFallback = (request, env) => env.ASSETS.fetch(request);
const __dispatchDefault = {{
  ...__def,
  fetch: (request, env, ctx) => {{
    const __env = {fetch_env};
    return __dispatchFetch(
      request,
      __env,
      ctx,
      __plainUpstream ?? ((r, e) => __assetFallback(r, e)),
    );
  }},
}};
// The spread above only copies own enumerable properties: handlers living
// on the prototype (e.g. `export default new Handler()` with scheduled /
// queue / tail methods) would be silently dropped and cron would stop
// firing. Rebind any the instance answers but the copy lacks.
for (const __k of ["scheduled", "queue", "tail"]) {{
  if (typeof __dispatchDefault[__k] !== "function" && typeof __def[__k] === "function") {{
    __dispatchDefault[__k] = __def[__k].bind(__def);
  }}
}}
export default __isClass(__def)
  ? class extends __def {{
      fetch(request, env, ctx) {{
        // Cello invokes the entry method with the request alone: fall back
        // to the constructed instance's own env/ctx when args are missing.
        const e = {class_env};
        const c = ctx ?? this.ctx;
        const up = super.fetch ? super.fetch.bind(this) : (r) => __assetFallback(r, e);
        return __dispatchFetch(request, e, c, up);
      }}
    }}
  : __dispatchDefault;
export * from {entry_spec};
"##,
        ai_helpers = ai_helpers,
        class_env = class_env,
        entry_spec = entry_spec,
        fetch_env = fetch_env,
        rules = rules,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wrapper_embeds_rules_and_entry() {
        let manifest = json!({
            "version": 7,
            "redirectRules": [{"source": "/old/:name", "destination": "/new/:name", "status": 308, "host": "WWW.EXAMPLE.COM"}],
            "headerRules": [{"pattern": "/assets/*", "headers": [["cache-control", "public"]]}],
        });
        assert!(needs_wrapper(&manifest));
        let source = wrapper_source("index.js", &manifest);
        assert!(source.contains(r#"from "./index.js""#), "imports the entry");
        assert!(
            source.contains(r#""host":"www.example.com""#),
            "host lowercased"
        );
        assert!(source.contains(r#""status":308"#));
        assert!(source.contains("export default"), "wraps fetch");
        assert!(
            source.contains(r#"export * from "./index.js""#),
            "re-exports named"
        );
        assert!(!needs_wrapper(&json!({"version": 7})));
    }

    #[test]
    fn nested_entry_imports_relatively() {
        let source = wrapper_source(
            "sub/worker.js",
            &json!({
                "version": 7,
                "redirectRules": [{"source": "/o", "destination": "/n", "status": 302}],
            }),
        );
        assert!(source.contains(r#"from "./sub/worker.js""#));
        assert!(source.contains(r#"export * from "./sub/worker.js""#));
    }

    #[test]
    fn entry_name_rides_as_json_not_code() {
        // A module name may legally contain quotes/semicolons; it must land
        // in the bundle as a string, never spliced as code.
        let source = wrapper_source(
            "x\";globalThis.pwned=1;//y.js",
            &json!({
                "version": 7,
                "redirectRules": [{"source": "/o", "destination": "/n", "status": 302}],
            }),
        );
        let encoded = serde_json::to_string("./x\";globalThis.pwned=1;//y.js").unwrap();
        assert!(
            source.contains(&format!("from {encoded}")),
            "import is a JSON string"
        );
        assert!(
            source.contains(&format!("export * from {encoded}")),
            "re-export is a JSON string"
        );
        assert!(
            !source.contains("x\";globalThis"),
            "no raw splice: the quote is JSON-escaped"
        );
    }

    #[test]
    fn reserved_paths_bypass_every_rule() {
        // alwaysUseHttps plus a catch-all redirect is exactly the shape that
        // used to turn the migration probe into a 3xx: the /__void bypass
        // must run before the https upgrade and any routing.
        let source = wrapper_source(
            "index.js",
            &json!({
                "version": 7,
                "alwaysUseHttps": true,
                "redirectRules": [{"source": "/*", "destination": "https://new.example/:splat", "status": 301}],
                "headerRules": [{"pattern": "/*", "headers": [["x-tenant", "yes"]]}],
            }),
        );
        let bypass = source
            .find(r#"startsWith("/__void/")"#)
            .expect("bypass emitted");
        let https = source.find("if (__cfg.https)").expect("https gate emitted");
        let routing = source
            .find("__applyRouting(effectiveUrl.pathname")
            .expect("routing call emitted");
        assert!(bypass < https && bypass < routing, "bypass runs first");
        assert!(
            source.contains(r#"originalUrl.pathname === "/__void""#),
            "bare /__void covered too"
        );
    }

    #[test]
    fn later_splats_do_not_capture() {
        // Upstream semantics: the first `*` captures as `splat`, later
        // wildcards are non-capturing — so `/*/*/:id` binds :id to the
        // third segment, not the second splat.
        let source = wrapper_source("index.js", &json!({"version": 7}));
        assert!(
            source.contains("if (splatTaken) tokens.push({ kind: \"any\" });"),
            "later wildcards are anonymous"
        );
    }

    #[test]
    fn malformed_patterns_skip_the_rule() {
        let source = wrapper_source("index.js", &json!({"version": 7}));
        assert!(
            source.contains("Duplicate capture group name"),
            "duplicate params rejected like upstream"
        );
        assert!(
            source.contains("skipping routing rule with invalid source"),
            "bad rule skips instead of 500ing every request"
        );
        // Header rules stay literal-only: no capture machinery on the
        // hot path of every request.
        assert!(
            source.contains("function __matchLiteralPattern"),
            "headers use the literal matcher"
        );
    }

    #[test]
    fn websocket_responses_pass_through_headers_untouched() {
        let source = wrapper_source(
            "index.js",
            &json!({
                "version": 7,
                "headerRules": [{"pattern": "/*", "headers": [["x-tenant", "yes"]]}],
            }),
        );
        let guard = source
            .find("response.status === 101")
            .expect("101 guard emitted");
        let rebuild = source
            .find("new Response(response.body, response)")
            .expect("rebuild kept");
        assert!(guard < rebuild, "upgrade check runs before any rebuild");
    }

    #[test]
    fn class_fallback_uses_instance_env_and_prototype_handlers_survive() {
        let source = wrapper_source(
            "index.js",
            &json!({
                "version": 7,
                "redirectRules": [{"source": "/o", "destination": "/n", "status": 302}],
            }),
        );
        assert!(
            source.contains("const e = env ?? this.env;"),
            "class branch falls back to the instance env"
        );
        assert!(
            source.contains("const c = ctx ?? this.ctx;"),
            "class branch falls back to the instance ctx"
        );
        assert!(
            source.contains(r#"for (const __k of ["scheduled", "queue", "tail"])"#),
            "prototype handlers are rebound onto the object branch"
        );
    }

    #[test]
    fn class_shaped_entries_subclass_and_detect() {
        let source = wrapper_source(
            "index.js",
            &json!({
                "version": 7,
                "redirectRules": [{"source": "/o", "destination": "/n", "status": 302}],
            }),
        );
        assert!(
            source.contains("class extends __def"),
            "class-shaped entries stay classes (subclass overriding fetch)"
        );
        // The shipped `__isClass` predicate must recognise the shapes the
        // stock platform build emits: a regression here (e.g. an
        // over-escaped `\s`) silently routes classes into the object branch,
        // which then calls the entry class as a function and every probe
        // fails with "cannot be invoked without 'new'".
        let line = source
            .lines()
            .find(|l| l.contains("Function.prototype.toString.call(fn)"))
            .expect("classifier emitted");
        let body = &line[line.find('/').expect("regex opens") + 1..];
        let pattern = &body[..body.find('/').expect("regex closes")];
        let re = regex::Regex::new(pattern).expect("valid regex");
        for class_like in [
            "class entry_default extends WorkerEntrypoint {",
            "class Foo extends Bar {",
            "class Min{",
        ] {
            assert!(re.is_match(class_like), "detects {class_like:?}");
        }
        for callable in [
            "function fetch(request) {}",
            "async function fetch(request) {}",
            "() => fetch(request)",
            "function() {}",
        ] {
            assert!(!re.is_match(callable), "rejects {callable:?}");
        }
    }
}
