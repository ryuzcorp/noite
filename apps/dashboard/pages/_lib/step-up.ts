// Client step-up for destructive runner calls: a 403 `fresh_auth_required`
// starts the instance flow with prompt=login&max_age=0 and navigates the whole
// page there. The user re-runs the action after returning with fresh auth.
import { consoleFetch, getSession } from "./console.ts";

export class StepUpRedirectError extends Error {
  readonly code = "fresh_auth_required";
  constructor() {
    super("Verify with your passkey on the instance, then try again.");
    this.name = "StepUpRedirectError";
  }
}

function isFreshAuthRequired(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    error.code === "fresh_auth_required"
  );
}

async function readStepUpError(response: Response): Promise<string> {
  let message = `Verification could not start (${response.status}).`;
  try {
    const body = (await response.json()) as { message?: unknown };
    if (typeof body.message === "string" && body.message !== "") {
      message = body.message;
    }
  } catch {
    // Keep the fallback for non-JSON errors.
  }
  return message;
}

/** Ask the console for a step-up authorize URL and navigate to it. */
export async function beginStepUp(
  options: { instanceId?: string; next?: string } = {},
): Promise<void> {
  const session = getSession();
  const instanceId = options.instanceId ?? session?.instanceId;
  const next =
    options.next ??
    (typeof location === "undefined"
      ? "/instances"
      : `${location.pathname}${location.search}${location.hash}`);
  const response = await consoleFetch("/api/auth/stepup", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      ...(instanceId === undefined || instanceId === "" ? {} : { instanceId }),
      next,
    }),
  });
  if (!response.ok) {
    throw new Error(await readStepUpError(response));
  }
  const data = (await response.json()) as { authorizeUrl?: unknown };
  if (typeof data.authorizeUrl !== "string" || data.authorizeUrl === "") {
    throw new Error("The console returned no verification URL.");
  }
  window.location.assign(data.authorizeUrl);
}

export async function withFreshAuth<T>(
  run: () => Promise<T>,
  options: { instanceId?: string } = {},
): Promise<T> {
  try {
    return await run();
  } catch (error) {
    if (!isFreshAuthRequired(error)) {
      throw error;
    }
    await beginStepUp(
      options.instanceId === undefined || options.instanceId === ""
        ? {}
        : { instanceId: options.instanceId },
    );
    throw new StepUpRedirectError();
  }
}
