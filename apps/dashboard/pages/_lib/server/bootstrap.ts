// Console bootstrap and registration-context helpers. While no console user
// exists, a passkey sign-up must use NOITE_ADMIN_EMAIL (the first account
// becomes the console admin) and, when CONSOLE_SETUP_TOKEN is set, its
// optional setup token. The console_meta `bootstrap_owner` claim is the
// atomic cross-isolate gate that admits one first registration.

export interface RegistrationContext {
  email: string;
  name: string;
  setupToken: string;
  inviteToken: string;
  /** Explicit page flow; empty for contexts that do not state one. */
  mode: "bootstrap" | "signup" | "";
}

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/u;

/** Trim, lowercase, and validate an email address; null when invalid. */
export function normalizeEmail(raw: unknown): string | null {
  if (typeof raw !== "string") {
    return null;
  }
  const email = raw.trim().toLowerCase();
  return EMAIL_RE.test(email) ? email : null;
}

/** Constant-time UTF-8 comparison for short secrets. */
export function timingSafeEqualText(left: string, right: string): boolean {
  const a = new TextEncoder().encode(left);
  const b = new TextEncoder().encode(right);
  let diff = a.length ^ b.length;
  const length = Math.max(a.length, b.length);
  for (let index = 0; index < length; index++) {
    diff |= (a[index] ?? 0) ^ (b[index] ?? 0);
  }
  return diff === 0;
}

/**
 * Parse the passkey registration context carried through the passkey plugin.
 * Name and a valid email are required; setupToken and inviteToken are
 * optional and validated server-side at their respective gates.
 */
export function parseRegistrationContext(
  raw: string | null | undefined,
): RegistrationContext | null {
  if (raw === null || raw === undefined || raw === "") {
    return null;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return null;
  }
  const record = parsed as Record<string, unknown>;
  const email = normalizeEmail(record["email"]);
  const name = typeof record["name"] === "string" ? record["name"].trim() : "";
  const setupToken = typeof record["setupToken"] === "string" ? record["setupToken"].trim() : "";
  const inviteToken = typeof record["inviteToken"] === "string" ? record["inviteToken"].trim() : "";
  const rawMode = record["mode"];
  const mode = rawMode === "bootstrap" || rawMode === "signup" ? rawMode : "";
  if (email === null || !name) {
    return null;
  }
  return { email, name, setupToken, inviteToken, mode };
}

export class BootstrapRefused extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "BootstrapRefused";
    this.code = code;
  }
}

/** The normalized NOITE_ADMIN_EMAIL, or null when unset/invalid. */
export function adminEmailConfigured(env: unknown): string | null {
  const record = (env ?? {}) as Record<string, unknown>;
  return normalizeEmail(record["NOITE_ADMIN_EMAIL"]);
}

export function setupTokenConfigured(expected: unknown): string | null {
  if (typeof expected !== "string" || expected.trim() === "") {
    return null;
  }
  return expected.trim();
}

function closedState(claimed: boolean, userCount: number): BootstrapRefused | null {
  if (claimed || userCount > 0) {
    return new BootstrapRefused(
      "setup_closed",
      "Setup has already been completed. Sign in instead.",
    );
  }
  return null;
}

/** True while no bootstrap claim or console user exists yet. */
export async function isBootstrapOpen(db: D1Database): Promise<boolean> {
  if (await hasBootstrapClaim(db)) {
    return false;
  }
  return (await countUsers(db)) === 0;
}

async function hasBootstrapClaim(db: D1Database): Promise<boolean> {
  const claimed = await db
    .prepare("SELECT key FROM console_meta WHERE key = ? LIMIT 1")
    .bind("bootstrap_owner")
    .first<{ key: string }>();
  return claimed !== null;
}

/**
 * Validate bootstrap identity and the optional setup token without claiming:
 * safe for issuing WebAuthn options. The atomic claim still decides between
 * concurrent first registrations.
 */
export async function checkBootstrapAllowed(
  db: D1Database,
  env: unknown,
  context: RegistrationContext | null,
): Promise<void> {
  const adminEmail = adminEmailConfigured(env);
  if (adminEmail === null) {
    throw new BootstrapRefused(
      "setup_disabled",
      "Setup is not configured. Set NOITE_ADMIN_EMAIL to the console admin email.",
    );
  }
  if (context === null) {
    throw new BootstrapRefused("invalid_setup_request", "Name and email are required.");
  }
  if (context.email !== adminEmail) {
    throw new BootstrapRefused(
      "admin_email_mismatch",
      "Setup must use the configured admin email.",
    );
  }
  const record = (env ?? {}) as Record<string, unknown>;
  const expectedToken = setupTokenConfigured(record["CONSOLE_SETUP_TOKEN"]);
  if (expectedToken !== null && !timingSafeEqualText(context.setupToken, expectedToken)) {
    throw new BootstrapRefused("invalid_setup_token", "The setup token is not valid.");
  }
  const closed = closedState(await hasBootstrapClaim(db), await countUsers(db));
  if (closed !== null) {
    throw closed;
  }
}

/** Atomically claim the single bootstrap slot. Returns false if claimed already. */
export async function claimBootstrapSlot(db: D1Database, ownerEmail: string): Promise<boolean> {
  const result = await db
    .prepare("INSERT INTO console_meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO NOTHING")
    .bind("bootstrap_owner", ownerEmail)
    .run();
  return (result.meta.changes ?? 0) === 1;
}

export async function releaseBootstrapSlot(db: D1Database): Promise<void> {
  await db.prepare("DELETE FROM console_meta WHERE key = ?").bind("bootstrap_owner").run();
}

async function countUsers(db: D1Database): Promise<number> {
  const row = await db.prepare('SELECT COUNT(*) AS count FROM "user"').first<{ count: number }>();
  return Number(row?.count ?? 0);
}
