// The runner URL (and only the URL) survives a reload: it lives in
// `localStorage` under a fixed key, never the grant — the bearer stays in
// `session.ts` memory only. Storage access is guarded: private mode and
// disabled cookies must read as "nothing remembered", never throw.

export const REMEMBERED_RUNNER_KEY = "noite.runner-url";
export const REMEMBERED_SCOPES_KEY = "noite.runner-scopes";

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

/** Remember a pairing's origin (and checked scopes) for one-click re-pair. */
export function rememberPairing(
  runnerUrl: string,
  scopes: readonly string[],
  store: StorageLike | null = storage(),
): void {
  if (store === null) {
    return;
  }
  try {
    store.setItem(REMEMBERED_RUNNER_KEY, runnerUrl);
    store.setItem(REMEMBERED_SCOPES_KEY, scopes.join(" "));
  } catch {
    // Private mode and quota errors must never break pairing.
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
  } catch {
    // Best effort: a stuck key is harmless, the grant is what matters.
  }
}
