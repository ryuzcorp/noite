// Server secrets declared for Void's env validation and `void secret put`.
import { defineEnv, string } from "void/env";

export default defineEnv({
  CONSOLE_SETUP_TOKEN: string(),
  // Base64-encoded 32-byte AES-GCM key for the instance token vault.
  CONSOLE_VAULT_KEY: string(),
  // Optional in local dev (Void uses a fixed dev fallback). Void deploy
  // provisions and reuses this secret automatically; set it explicitly when
  // deploying without Void's auth provisioning.
  BETTER_AUTH_SECRET: string().optional(),
});
