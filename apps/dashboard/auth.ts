// Console authentication (Void's first-party Better Auth integration + the
// passkey plugin). Only passkeys sign in; bootstrap sign-up is gated by the
// one-time CONSOLE_SETUP_TOKEN and closed once any user exists.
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
import {
  BootstrapRefused,
  checkBootstrapAllowed,
  claimBootstrapSlot,
  parseSetupContext,
  releaseBootstrapSlot,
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

/** Passkey plugin options (exported for tests that fake the WebAuthn
 * verification and exercise the bootstrap gate without an authenticator). */
export function consolePasskeyOptions(env: Record<string, unknown>): PasskeyOptions {
  const db = env["DB"] as D1Database | undefined;
  const setupToken = env["CONSOLE_SETUP_TOKEN"];

  return {
    rpName: brand.name,
    registration: {
      // Bootstrap sign-up has no session yet; existing users adding a
      // second passkey are resolved from their session.
      requireSession: false,
      resolveUser: async ({ context }) => {
        const parsed = parseSetupContext(context);
        if (parsed === null) {
          throw APIError.from("BAD_REQUEST", {
            code: "INVALID_SETUP_REQUEST",
            message: "Name, email, and setup token are required.",
          });
        }
        if (!db) {
          throw APIError.from("INTERNAL_SERVER_ERROR", {
            code: "SETUP_UNAVAILABLE",
            message: "Setup is unavailable.",
          });
        }
        // Reject before issuing WebAuthn options; the atomic claim below
        // still decides between concurrent first registrations.
        try {
          await checkBootstrapAllowed(db, setupToken, parsed);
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
          // Signed-in account adding another passkey (no bootstrap context).
          return;
        }
        const parsed = parseSetupContext(raw);
        if (parsed === null) {
          throw APIError.from("BAD_REQUEST", {
            code: "INVALID_SETUP_REQUEST",
            message: "Name, email, and setup token are required.",
          });
        }
        if (!db) {
          throw APIError.from("INTERNAL_SERVER_ERROR", {
            code: "SETUP_UNAVAILABLE",
            message: "Setup is unavailable.",
          });
        }
        let claimed = false;
        try {
          await checkBootstrapAllowed(db, setupToken, parsed);
          claimed = await claimBootstrapSlot(db, parsed.email);
          if (!claimed) {
            throw new BootstrapRefused(
              "setup_closed",
              "Setup has already been completed. Sign in instead.",
            );
          }
          const user = await ctx.context.internalAdapter.createUser(
            {
              email: parsed.email,
              emailVerified: true,
              name: parsed.name,
            },
            { method: "passkey" },
          );
          return { userId: user.id };
        } catch (error) {
          if (claimed) {
            await releaseBootstrapSlot(db).catch(() => {});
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
