// The runner URL (and only the URL) survives a reload: it lives in
// `localStorage` under a fixed key, never the grant — the bearer stays in
// `session.ts` memory only. Storage access is guarded: private mode and
// disabled cookies must read as "nothing remembered", never throw.

export const REMEMBERED_RUNNER_KEY = "noite.runner-url";
export const REMEMBERED_SCOPES_KEY = "noite.runner-scopes";
export const REMEMBERED_RESOURCE_KEY = "noite.oauth-resource";

/** Whether this browser ever completed a sign-in. A plain boolean, not a
 * credential: it tells a fresh profile (show the Sign-in button) apart
 * from a returning one (one silent re-auth attempt on load). */
export const WAS_SIGNED_IN_KEY = "noite.was-signed-in";

type StorageLike = Pick<Storage, "getItem" | "removeItem" | "setItem">;

function storage(): StorageLike | null {
  try {
    const candidate = globalThis.localStorage;
    if (candidate === undefined || candidate === null) {
      return null;
    }
    return candidate;
  } catch {
    return null;
  }
}

/** The last paired runner origin, or `null` when nothing was remembered. */
export function loadRememberedRunner(store: StorageLike | null = storage()): string | null {
  if (store === null) {
    return null;
  }
  try {
    const raw = store.getItem(REMEMBERED_RUNNER_KEY);
    if (raw === null || raw.trim() === "") {
      return null;
    }
    return raw;
  } catch {
    return null;
  }
}

/** The scopes checked for the last pairing (convenience only, not a credential). */
export function loadRememberedScopes(store: StorageLike | null = storage()): string[] {
  if (store === null) {
    return [];
  }
  try {
    const raw = store.getItem(REMEMBERED_SCOPES_KEY);
    if (raw === null || raw.trim() === "") {
      return [];
    }
    return raw
      .split(" ")
      .map((scope) => scope.trim())
      .filter((scope) => scope !== "");
  } catch {
    return [];
  }
}

/** Remember a pairing's origin (and checked scopes) for one-click re-pair.
 * The authorize `resource` rides along when given (silent re-auth replays
 * it verbatim); it is not a credential. */
export function rememberPairing(
  runnerUrl: string,
  scopes: readonly string[],
  resource?: string,
  store: StorageLike | null = storage(),
): void {
  if (store === null) {
    return;
  }
  try {
    store.setItem(REMEMBERED_RUNNER_KEY, runnerUrl);
    store.setItem(REMEMBERED_SCOPES_KEY, scopes.join(" "));
    if (resource !== undefined) {
      store.setItem(REMEMBERED_RESOURCE_KEY, resource);
    }
  } catch {
    // Private mode and quota errors must never break pairing.
  }
}

/** The authorize resource of the last sign-in (silent re-auth replays it).
 * Defaults to the instance resource. */
export function loadRememberedResource(store: StorageLike | null = storage()): string {
  if (store === null) {
    return "noite:instance";
  }
  try {
    const raw = store.getItem(REMEMBERED_RESOURCE_KEY);
    if (raw === null || raw.trim() === "") {
      return "noite:instance";
    }
    return raw;
  } catch {
    return "noite:instance";
  }
}

/** Drop the remembered origin (the pairing page offers this next to Unpair). */
export function forgetRunner(store: StorageLike | null = storage()): void {
  if (store === null) {
    return;
  }
  try {
    store.removeItem(REMEMBERED_RUNNER_KEY);
    store.removeItem(REMEMBERED_SCOPES_KEY);
    store.removeItem(REMEMBERED_RESOURCE_KEY);
  } catch {
    // Best effort: a stuck key is harmless, the grant is what matters.
  }
}

/** This browser completed a sign-in before (returning profile). */
export function loadWasSignedIn(store: StorageLike | null = storage()): boolean {
  if (store === null) {
    return false;
  }
  try {
    return store.getItem(WAS_SIGNED_IN_KEY) === "1";
  } catch {
    return false;
  }
}

/** Mark the profile returning (set once a sign-in completes). */
export function rememberSignedIn(store: StorageLike | null = storage()): void {
  if (store === null) {
    return;
  }
  try {
    store.setItem(WAS_SIGNED_IN_KEY, "1");
  } catch {
    // Private mode must never break sign-in.
  }
}

/** Back to a fresh profile: no silent attempt, show the Sign-in button. */
export function forgetSignedIn(store: StorageLike | null = storage()): void {
  if (store === null) {
    return;
  }
  try {
    store.removeItem(WAS_SIGNED_IN_KEY);
  } catch {
    // Best effort.
  }
}
