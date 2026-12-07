// In-memory pairing session. The grant bearer lives in this module's
// closure only: never localStorage, never sessionStorage, never a cookie,
// never a URL. Reload = re-pair. Importing this module is the only way to
// read or replace the session, so no component can leak the bearer by
// accident (there is no getter for the raw token outside runner calls).

export interface Session {
  runnerUrl: string;
  grantId: string;
  principalId: string;
  scope: string;
  expiresAt: string | null;
  /** Space-split `scope` wire names for `project:deploy`-style checks. */
  scopes: readonly string[];
}

let current: { session: Session; grant: string } | null = null;

export function getSession(): Session | null {
  return current?.session ?? null;
}

/** The bearer for `Authorization` headers. Only the runner client calls this. */
export function getGrant(): string | null {
  return current?.grant ?? null;
}

export function setSession(session: Session, grant: string): void {
  current = { grant, session };
}

export function clearSession(): void {
  current = null;
}

/** Scope check for scope-aware UI: deploy/rollback hide without `project:deploy`. */
export function hasScope(scope: string): boolean {
  return current?.session.scopes.includes(scope) === true;
}
