/** Proxy input contract (rendered by the runner; see SPEC.md "Void platform proxy") plus the minimal platform surfaces the proxy needs. */

/** Minimal KV surface the proxy needs for ISR purge. Real `KVNamespace` satisfies this. */
export interface IsrKvNamespace {
  list: (options: {
    prefix?: string;
    cursor?: string;
    limit?: number;
  }) => Promise<{
    keys: { name: string }[];
    list_complete: boolean;
    cursor?: string;
  }>;
  delete: (key: string) => Promise<void>;
}

/** Minimal `Cache` surface the proxy needs for the ISR edge purge. Real `Cache` satisfies this. */
export interface EdgeCache {
  delete: (url: string) => Promise<boolean>;
}

/**
 * Proxy environment. Every field arrives as a plain-text var or a binding the
 * runner renders per fleet. Email is forwarded to the runner's public API
 * origin with the fleet's own token; SMTP credentials never enter the proxy.
 *
 * Security rule: proxy vars hold no operator-wide secret (no shared SMTP
 * password, no shared AI gateway key), only the per-fleet proxy token and
 * per-app endpoint keys.
 */
export interface Env {
  /** Noite app id. `projectId` in every request body is pinned to this. */
  readonly __PROJECT_ID?: string;
  /** Per-fleet random token. Compared in constant time and forwarded to the API. */
  readonly __VOID_PROXY_TOKEN?: string;
  /** App slug. `/email/send` runtime default-from pin. */
  readonly __VOID_PROJECT_SLUG?: string;
  /** Operator mail domain. `/email/send` runtime default-from pin. */
  readonly __VOID_EMAIL_DOMAIN?: string;
  /** Public runner API origin (`https://api.<base>`; loopback in dev). */
  readonly __VOID_API_ORIGIN?: string;
  /** Preview environment id, when this fleet is a preview. */
  readonly __VOID_ENVIRONMENT_ID?: string;
  /** `1` when the runner configured SMTP; `/email/send` answers 501 otherwise. */
  readonly __VOID_EMAIL_ENABLED?: string;
  /** Same KV namespace id the app uses for ISR. Required for `/revalidate`. */
  readonly ISR_CACHE?: IsrKvNamespace;
  /** `/ai/*` answers 501 unless this is exactly `1`. */
  readonly VOID_PROXY_AI_ENABLED?: string;
  /** JSON model map for `/ai/run`: `{ "<model>": { "endpoint", "model" } }`. */
  readonly VOID_PROXY_AI_MODELS?: string;
  /** Per-app key for the operator AI endpoint (absent = keyless endpoint). */
  readonly VOID_PROXY_AI_API_KEY?: string;
}

/** Test seams. Production callers omit this and get the platform defaults. */
export interface ProxyDeps {
  readonly edgeCache?: EdgeCache;
  readonly fetchUpstream?: (
    url: string,
    init: RequestInit
  ) => Promise<Response>;
}
