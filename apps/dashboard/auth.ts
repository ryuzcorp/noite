// Console authentication (Void's first-party Better Auth integration + the
// passkey plugin). Only passkeys sign in. The first passkey account is the
// bootstrap admin: it must use NOITE_ADMIN_EMAIL (plus CONSOLE_SETUP_TOKEN
// when configured) and closes setup after one atomic claim. Later accounts
// are created only from an admin invitation (/signup?invite=...) or while
// open registration is enabled (off by default). Console roles live in the
// Better Auth user `role` additional field ("admin" | "member").
//
// Sessions: HttpOnly / Secure / SameSite=Lax / host-only cookie, 7-day
// sliding expiry (refresh writes once an hour) and a 30-day absolute cap
// enforced by middleware/03.auth.ts. freshAge=300s makes a passkey
// assertion within the last five minutes the step-up requirement for
// destructive actions (requireFreshAuth).
import { passkey, type PasskeyOptions } from "@better-auth/passkey";
import { APIError } from "better-auth/api";
import { defineAuth } from "void/auth";

import brand from "./brand.json";
import { assertSignupAllowed, claimSignup } from "./pages/_lib/server/accounts.ts";
import {
  adminEmailConfigured,
  BootstrapRefused,
  checkBootstrapAllowed,
  claimBootstrapSlot,
  isBootstrapOpen,
  parseRegistrationContext,
  releaseBootstrapSlot,
  type RegistrationContext,
} from "./pages/_lib/server/bootstrap.ts";

const SEVEN_DAYS_SECONDS = 7 * 24 * 60 * 60;
const ONE_HOUR_SECONDS = 60 * 60;
const FRESH_AUTH_SECONDS = 5 * 60;

function isSecureRequest(request: Request): boolean {
  return new URL(request.url).protocol === "https:";
}

function refusedError(error: unknown): APIError {
  if (error instanceof BootstrapRefused) {
    return APIError.from("FORBIDDEN", { code: error.code, message: error.message });
  }
  return APIError.from("INTERNAL_SERVER_ERROR", {
    code: "SETUP_FAILED",
    message: "Setup could not be completed.",
  });
}

function invalidContextError(): APIError {
  return APIError.from("BAD_REQUEST", {
    code: "INVALID_SETUP_REQUEST",
    message: "Name and email are required.",
  });
}

/** Passkey plugin options (exported for tests that fake the WebAuthn
 * verification and exercise the bootstrap/signup gates without an
 * authenticator). */
export function consolePasskeyOptions(env: Record<string, unknown>): PasskeyOptions {
  const db = env["DB"] as D1Database | undefined;

  function wantsBootstrap(parsed: RegistrationContext, bootstrapOpen: boolean): boolean {
    if (bootstrapOpen) {
      return true;
    }
    if (parsed.mode === "bootstrap") {
      return true;
    }
    if (parsed.mode === "signup" || parsed.inviteToken !== "") {
      return false;
    }
    const adminEmail = adminEmailConfigured(env);
    return adminEmail !== null && parsed.email === adminEmail && parsed.setupToken !== "";
  }

  async function createPasskeyUser(
    ctx: {
      context: {
        internalAdapter: {
          createUser: (
            data: {
              email: string;
              emailVerified: boolean;
              name: string;
              role: "admin" | "member";
            },
            options: { method: string },
          ) => Promise<{ id: string }>;
        };
      };
    },
    parsed: NonNullable<ReturnType<typeof parseRegistrationContext>>,
    role: "admin" | "member",
  ): Promise<{ userId: string }> {
    const user = await ctx.context.internalAdapter.createUser(
      {
        email: parsed.email,
        emailVerified: true,
        name: parsed.name,
        role,
      },
      { method: "passkey" },
    );
    return { userId: user.id };
  }

  return {
    rpName: brand.name,
    registration: {
      // Bootstrap and invitation/open sign-up have no session yet; existing
      // users adding a second passkey are resolved from their session.
      requireSession: false,
      resolveUser: async ({ context }) => {
        const parsed = parseRegistrationContext(context);
        if (parsed === null) {
          throw invalidContextError();
        }
        if (!db) {
          throw APIError.from("INTERNAL_SERVER_ERROR", {
            code: "SETUP_UNAVAILABLE",
            message: "Setup is unavailable.",
          });
        }
        // Reject before issuing WebAuthn options; the atomic claims below
        // still decide between concurrent registrations/acceptances.
        try {
          const bootstrapOpen = await isBootstrapOpen(db);
          if (wantsBootstrap(parsed, bootstrapOpen)) {
            await checkBootstrapAllowed(db, env, parsed);
          } else {
            await assertSignupAllowed(db, parsed);
          }
        } catch (error) {
          throw refusedError(error);
        }
        return {
          id: crypto.randomUUID(),
          name: parsed.email,
          displayName: parsed.name,
        };
      },
      afterVerification: async ({ ctx, context }) => {
        const raw = typeof context === "string" ? context : null;
        if (raw === null || raw === "") {
          // Signed-in account adding another passkey (no signup context).
          return;
        }
        const parsed = parseRegistrationContext(raw);
        if (parsed === null) {
          throw invalidContextError();
        }
        if (!db) {
          throw APIError.from("INTERNAL_SERVER_ERROR", {
            code: "SETUP_UNAVAILABLE",
            message: "Setup is unavailable.",
          });
        }
        let release: (() => Promise<void>) | null = null;
        try {
          const bootstrapOpen = await isBootstrapOpen(db);
          if (wantsBootstrap(parsed, bootstrapOpen)) {
            await checkBootstrapAllowed(db, env, parsed);
            const claimed = await claimBootstrapSlot(db, parsed.email);
            if (!claimed) {
              throw new BootstrapRefused(
                "setup_closed",
                "Setup has already been completed. Sign in instead.",
              );
            }
            release = async () => {
              await releaseBootstrapSlot(db).catch(() => {});
            };
            return await createPasskeyUser(ctx as never, parsed, "admin");
          }
          // Bootstrap is closed and this is not a bootstrap attempt: sign-up.
          const claim = await claimSignup(db, parsed);
          release = claim.release;
          return await createPasskeyUser(ctx as never, parsed, claim.role);
        } catch (error) {
          if (release !== null) {
            await release();
          }
          throw refusedError(error);
        }
      },
    },
  };
}

export default defineAuth(({ defaults, env, request }) => ({
  ...defaults,
  appName: brand.name,
  // Passkeys only: never enable email/password sign-in or sign-up.
  emailAndPassword: { enabled: false },
  user: {
    ...defaults.user,
    additionalFields: {
      ...defaults.user?.additionalFields,
      role: {
        type: "string",
        required: true,
        defaultValue: "member",
        input: false,
      },
    },
  },
  session: {
    expiresIn: SEVEN_DAYS_SECONDS,
    updateAge: ONE_HOUR_SECONDS,
    freshAge: FRESH_AUTH_SECONDS,
  },
  advanced: {
    ...defaults.advanced,
    // Production (https) always gets Secure cookies; loopback http dev keeps
    // working locally. Defaults are HttpOnly, SameSite=Lax, host-only (no
    // Domain) — never enable crossSubDomainCookies.
    useSecureCookies: isSecureRequest(request),
    defaultCookieAttributes: {
      httpOnly: true,
      sameSite: "lax",
      path: "/",
    },
  },
  plugins: [...(defaults.plugins ?? []), passkey(consolePasskeyOptions(env))],
}));
