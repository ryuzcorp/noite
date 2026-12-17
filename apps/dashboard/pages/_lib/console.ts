// Console client state: the signed-in console user, owned instances, and
// the current instance (explicit ?i=<id> else most recently used, as
// selected by GET /api/me). The browser never holds runner tokens; every
// runner call goes through the same-origin proxy with the session cookie.
//
// `consoleFetch` is the single browser fetch wrapper: it adds the
// `x-noite-console` CSRF header and sends same-origin credentials.

import { atom, watch } from "ilha";

import { parseConsolePath } from "./route.ts";

export type InstanceKind = "connected" | "managed";
export type InstanceStatus = "ok" | "needs_reconnect" | "unreachable";

export interface InstanceSummary {
  id: string;
  kind: InstanceKind;
  signinEnabled: boolean;
  displayName: string;
  apiOrigin: string;
  issuer: string;
  scope: string;
  scopes: string[];
  status: InstanceStatus;
  statusMessage: string | null;
  createdAt: number;
  updatedAt: number;
  lastUsedAt: number | null;
}

export interface ConsoleUser {
  id: string;
  name: string;
  email: string | null;
}

export interface ConsoleState {
  status: "idle" | "loading" | "ready" | "error";
  user: ConsoleUser | null;
  instances: readonly InstanceSummary[];
  currentInstanceId: string | null;
  error: string | null;
}

export interface ConsoleSession {
  user: ConsoleUser;
  instance: InstanceSummary;
  instanceId: string;
  displayName: string;
  apiOrigin: string;
  /** Same-origin proxy base `/api/i/<id>` used by runner.ts. */
  runnerUrl: string;
  baseUrl: string;
  scope: string;
  scopes: readonly string[];
}

export const CONSOLE_HEADER = "x-noite-console";

/** The single client fetch wrapper: credentials + CSRF header on every call. */
export function consoleFetch(input: string, init: RequestInit = {}): Promise<Response> {
  const headers = new Headers(init.headers);
  headers.set(CONSOLE_HEADER, "1");
  return fetch(input, {
    ...init,
    headers,
    credentials: init.credentials ?? "same-origin",
    cache: init.cache ?? "no-store",
    redirect: init.redirect ?? "error",
  });
}

let state: ConsoleState = {
  status: "idle",
  user: null,
  instances: [],
  currentInstanceId: null,
  error: null,
};

const listeners = new Set<() => void>();
let inflight: Promise<void> | null = null;
let loadedExplicit: string | null = null;
let bumpers = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
  for (const bump of bumpers) {
    bump();
  }
}

function subscribe(): void {
  const tick = atom(0);
  watch.once(() => {
    const bump = (): void => {
      tick.update((count) => count + 1);
    };
    bumpers.add(bump);
    return () => {
      bumpers.delete(bump);
    };
  });
  tick();
}

/** The instance the URL addresses (`/i/<id>/…`), if any. */
function pathInstanceId(): string | null {
  if (typeof location === "undefined") {
    return null;
  }
  return parseConsolePath(location.pathname).instanceId;
}

/** Seed the browser store from the server's shared shell data (first paint,
 * no /api/me round trip). Browser only: module state on the server is shared
 * across requests and must never hold a user's data. No-op once loaded. */
export function seedConsole(
  shared: { user: ConsoleUser; instances: InstanceSummary[] } | null | undefined,
): void {
  if (typeof window === "undefined") {
    return;
  }
  if (shared === null || shared === undefined || state.status === "ready") {
    return;
  }
  const fallback =
    [...shared.instances].sort((a, b) => (b.lastUsedAt ?? 0) - (a.lastUsedAt ?? 0))[0]?.id ?? null;
  state = {
    status: "ready",
    user: shared.user,
    instances: shared.instances,
    currentInstanceId: fallback,
    error: null,
  };
}

async function fetchConsoleState(force: boolean): Promise<void> {
  if (inflight !== null) {
    await inflight;
    return;
  }
  const explicit = pathInstanceId();
  const explicitKey = explicit !== null && explicit !== "" ? explicit : null;
  if (!force && state.status === "ready" && explicitKey === loadedExplicit) {
    return;
  }
  const url = explicitKey !== null ? `/api/me?i=${encodeURIComponent(explicitKey)}` : "/api/me";
  state = { ...state, status: "loading", error: null };
  emit();
  inflight = (async () => {
    try {
      const response = await consoleFetch(url, { method: "GET" });
      if (response.status === 401) {
        state = {
          status: "error",
          user: null,
          instances: [],
          currentInstanceId: null,
          error: "unauthenticated",
        };
        emit();
        if (typeof window !== "undefined" && !location.pathname.startsWith("/login")) {
          window.location.assign(
            `/login?next=${encodeURIComponent(`${location.pathname}${location.search}`)}`,
          );
        }
        return;
      }
      if (!response.ok) {
        throw new Error(`Console answered ${response.status}.`);
      }
      const data = (await response.json()) as {
        user: ConsoleUser;
        instances: InstanceSummary[];
        currentInstanceId: string | null;
      };
      state = {
        status: "ready",
        user: data.user,
        instances: Array.isArray(data.instances) ? data.instances : [],
        currentInstanceId: data.currentInstanceId ?? null,
        error: null,
      };
      loadedExplicit = explicitKey;
      emit();
    } catch (error) {
      state = {
        ...state,
        status: "error",
        error: error instanceof Error ? error.message : "Cannot load the console.",
      };
      emit();
    } finally {
      inflight = null;
    }
  })();
  await inflight;
}

export async function signOutConsole(): Promise<void> {
  const response = await consoleFetch("/api/auth/signout", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  });
  if (!response.ok) {
    let message = `Sign-out answered ${response.status}.`;
    try {
      const body = (await response.json()) as { message?: unknown };
      if (typeof body.message === "string" && body.message !== "") {
        message = body.message;
      }
    } catch {
      // Keep the fallback message for non-JSON errors.
    }
    throw new Error(message);
  }
  state = {
    status: "idle",
    user: null,
    instances: [],
    currentInstanceId: null,
    error: null,
  };
  loadedExplicit = null;
  emit();
}

export async function loadConsole(force = false): Promise<ConsoleState> {
  await fetchConsoleState(force);
  return state;
}

export function onConsoleChange(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Reactive read: subscribes the calling component. Call only while a
 * component renders (top level, same order every render). */
export function readConsoleState(): ConsoleState {
  subscribe();
  return state;
}

/** Non-reactive read for listeners, effects and async callbacks. */
export function getConsoleState(): ConsoleState {
  return state;
}

function sessionFor(current: ConsoleState): ConsoleSession | null {
  if (current.status !== "ready" || current.user === null) {
    return null;
  }
  const fromPath = pathInstanceId();
  const wanted = fromPath ?? current.currentInstanceId;
  const instance = current.instances.find((item) => item.id === wanted) ?? null;
  if (instance === null) {
    return null;
  }
  const baseUrl = `/api/i/${instance.id}`;
  return {
    user: current.user,
    instance,
    instanceId: instance.id,
    displayName: instance.displayName,
    apiOrigin: instance.apiOrigin,
    runnerUrl: baseUrl,
    baseUrl,
    scope: instance.scope,
    scopes: instance.scopes,
  };
}

/** Reactive session view for the current instance (null while loading or when
 * no instance is selected). */
export function readSession(): ConsoleSession | null {
  return sessionFor(readConsoleState());
}

/** Non-reactive current session for listeners, effects and async callbacks. */
export function getSession(): ConsoleSession | null {
  return sessionFor(state);
}

export function hasScope(scope: string): boolean {
  const current = sessionFor(state);
  return current?.scopes.includes(scope) === true;
}

export function sessionGrantLabel(session: ConsoleSession): string {
  return session.scope === "" ? "no scopes" : session.scope;
}

export async function renameInstance(id: string, displayName: string): Promise<InstanceSummary> {
  const response = await consoleFetch(`/api/instances/${encodeURIComponent(id)}`, {
    method: "PATCH",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ displayName }),
  });
  if (!response.ok) {
    let message = `Rename answered ${response.status}.`;
    try {
      const body = (await response.json()) as { message?: unknown };
      if (typeof body.message === "string" && body.message !== "") {
        message = body.message;
      }
    } catch {
      // Keep the fallback message for non-JSON errors.
    }
    throw new Error(message);
  }
  const data = (await response.json()) as { instance: InstanceSummary };
  return data.instance;
}
