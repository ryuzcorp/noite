// Server secrets declared for Void's env validation and `void secret put`.
import { defineEnv, string } from "void/env";

export default defineEnv({
  // Bootstrap identity: the first passkey account must use this email and
  // becomes the console admin.
  NOITE_ADMIN_EMAIL: string(),
  // Optional extra bootstrap gate. When set, /setup must also present it.
  CONSOLE_SETUP_TOKEN: string().optional(),
  // Base64-encoded 32-byte AES-GCM key for the instance token vault.
  CONSOLE_VAULT_KEY: string(),
  // Optional in local dev (Void uses a fixed dev fallback). Void deploy
  // provisions and reuses this secret automatically; set it explicitly when
  // deploying without Void's auth provisioning.
  BETTER_AUTH_SECRET: string().optional(),
  // Optional pinned public console origin; CSRF checks and OAuth redirect
  // URIs use it instead of the request URL when set.
  CONSOLE_ORIGIN: string().optional(),
  // Set to "1" only in local development to allow loopback instance targets.
  CONSOLE_DEV: string().optional(),
});
