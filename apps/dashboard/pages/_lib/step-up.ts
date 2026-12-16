// Client step-up wrapper for destructive runner calls: when a call answers
// 403 `fresh_auth_required`, run the better-auth passkey sign-in and retry
// the call once.
import { stepUpWithPasskey } from "./auth-client.ts";

function isFreshAuthRequired(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    error.code === "fresh_auth_required"
  );
}

export async function withFreshAuth<T>(run: () => Promise<T>): Promise<T> {
  try {
    return await run();
  } catch (error) {
    if (!isFreshAuthRequired(error)) {
      throw error;
    }
    const step = await stepUpWithPasskey();
    if (!step.ok) {
      throw new Error(step.message);
    }
    return run();
  }
}
