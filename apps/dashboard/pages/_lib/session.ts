// In-memory sign-in session. The bearer lives in this module's closure
// only: never localStorage, never sessionStorage (the OAuth round-trip
// helpers in `oauth.ts` assert the store holds no token-shaped value),
// never a cookie, never a URL. Reload = re-auth. Importing this module is
// the only way to read or replace the session, so no component can leak the
// bearer by accident (there is no getter for the raw token outside runner
// calls).

export type SessionKind = "oauth" | "pairing" | "operator-loopback";

export interface Session {
  runnerUrl: string;
  kind: SessionKind;
  /** Pairing grant id. OAuth access tokens are opaque (`nt_…` carries no id
   * on the wire), so OAuth sessions leave this empty. */
  grantId: string;
  /** Pairing principal id. Nothing on the OAuth wire names the principal,
   * so OAuth sessions leave this empty. */
  principalId: string;
  /** Space-split `scope` wire names for `project:deploy`-style checks. */
  scopes: readonly string[];
  scope: string;
  expiresAt: string | null;
  /** OAuth authorize resource (`noite:instance` | `noite:project:<id>`),
   * replayed verbatim on silent re-auth so stored consent keeps covering
   * the request. Pairing sessions leave this null. */
  resource: string | null;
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

/** Human-readable credential note for page headers: pairing shows the grant,
 * loopback operator shows the tunnel mode, OAuth shows the sign-in (its bearer
 * is opaque, no id on the wire). */
export function sessionGrantLabel(session: Session): string {
  if (session.kind === "operator-loopback") {
    return "operator loopback grant";
  }
  return session.kind === "pairing" && session.grantId !== ""
    ? `grant ${session.grantId}`
    : "OAuth sign-in";
}
