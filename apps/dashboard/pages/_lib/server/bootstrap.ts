// Console bootstrap helpers: while no console user exists, a passkey sign-up
// requires the one-time setup token from CONSOLE_SETUP_TOKEN. The claim row
// in console_meta is the atomic cross-isolate gate; after the first account
// the setup flow is closed forever (invites come later).

export interface BootstrapContext {
  email: string;
  name: string;
  setupToken: string;
}

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/u;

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

export function parseSetupContext(raw: string | null | undefined): BootstrapContext | null {
  if (raw === null || raw === undefined || raw === "") {
    return null;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null) {
    return null;
  }
  const record = parsed as Record<string, unknown>;
  const email = typeof record["email"] === "string" ? record["email"].trim().toLowerCase() : "";
  const name = typeof record["name"] === "string" ? record["name"].trim() : "";
  const setupToken = typeof record["setupToken"] === "string" ? record["setupToken"].trim() : "";
  if (!email || !name || !setupToken || !EMAIL_RE.test(email)) {
    return null;
  }
  return { email, name, setupToken };
}

export class BootstrapRefused extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "BootstrapRefused";
    this.code = code;
  }
}

export function setupTokenConfigured(expected: unknown): string | null {
  if (typeof expected !== "string" || expected.trim() === "") {
    return null;
  }
  return expected.trim();
}

/** Validate the setup token without claiming: safe for issuing WebAuthn options. */
export async function checkBootstrapAllowed(
  db: D1Database,
  expectedToken: unknown,
  context: BootstrapContext | null,
): Promise<void> {
  const expected = setupTokenConfigured(expectedToken);
  if (expected === null) {
    throw new BootstrapRefused("setup_disabled", "Setup is not configured.");
  }
  if (context === null) {
    throw new BootstrapRefused(
      "invalid_setup_request",
      "Name, email, and setup token are required.",
    );
  }
  if (!timingSafeEqualText(context.setupToken, expected)) {
    throw new BootstrapRefused("invalid_setup_token", "The setup token is not valid.");
  }
  const claimed = await db
    .prepare("SELECT key FROM console_meta WHERE key = ? LIMIT 1")
    .bind("bootstrap_owner")
    .first<{ key: string }>();
  if (claimed !== null) {
    throw new BootstrapRefused(
      "setup_closed",
      "Setup has already been completed. Sign in instead.",
    );
  }
  const userCount = await countUsers(db);
  if (userCount > 0) {
    throw new BootstrapRefused(
      "setup_closed",
      "Setup has already been completed. Sign in instead.",
    );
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
