// Console instance-registry client: the browser talks to the same-origin
// console API (`consoleFetch` carries the session cookie + CSRF header).
// Runner tokens never reach this module.
import { consoleFetch } from "./console.ts";
import { beginStepUp } from "./step-up.ts";

export interface ConsoleFailure {
  code: string;
  message: string;
}

export async function consoleFailure(response: Response): Promise<ConsoleFailure> {
  let body: { code?: unknown; message?: unknown } = {};
  try {
    body = (await response.json()) as { code?: unknown; message?: unknown };
  } catch {
    // Non-JSON error body.
  }
  return {
    code: typeof body.code === "string" && body.code !== "" ? body.code : "request_failed",
    message:
      typeof body.message === "string" && body.message !== ""
        ? body.message
        : `Request answered ${response.status}.`,
  };
}

/** POST a connect/reconnect endpoint and return the runner authorize URL. */
export async function requestAuthorizeUrl(
  path: string,
  body?: unknown,
): Promise<{ ok: true; authorizeUrl: string } | { ok: false; failure: ConsoleFailure }> {
  try {
    const response = await consoleFetch(path, {
      method: "POST",
      ...(body === undefined
        ? {}
        : { headers: { "content-type": "application/json" }, body: JSON.stringify(body) }),
    });
    if (!response.ok) {
      return { ok: false, failure: await consoleFailure(response) };
    }
    const data = (await response.json()) as { authorizeUrl?: unknown };
    if (typeof data.authorizeUrl !== "string" || data.authorizeUrl === "") {
      return {
        ok: false,
        failure: { code: "no_authorize_url", message: "The console returned no authorize URL." },
      };
    }
    return { ok: true, authorizeUrl: data.authorizeUrl };
  } catch (error) {
    return {
      ok: false,
      failure: {
        code: "network_error",
        message: error instanceof Error ? error.message : "Connection failed.",
      },
    };
  }
}

/** DELETE an instance connection; a fresh-auth refusal redirects to the
 * instance's passkey verification before returning to re-run the action. */
export async function disconnectConsoleInstance(
  instanceId: string,
): Promise<{ ok: true; signedOut: boolean } | { ok: false; failure: ConsoleFailure }> {
  const url = `/api/instances/${encodeURIComponent(instanceId)}`;
  try {
    const response = await consoleFetch(url, { method: "DELETE" });
    if (response.status === 403) {
      const failure = await consoleFailure(response);
      if (failure.code !== "fresh_auth_required") {
        return { ok: false, failure };
      }
      try {
        await beginStepUp({ instanceId });
      } catch (error) {
        return {
          ok: false,
          failure: {
            code: "fresh_auth_required",
            message: error instanceof Error ? error.message : failure.message,
          },
        };
      }
      return {
        ok: false,
        failure: {
          code: "fresh_auth_required",
          message: "Verify with your passkey on the instance, then disconnect again.",
        },
      };
    }
    if (!response.ok) {
      return { ok: false, failure: await consoleFailure(response) };
    }
    const data = (await response.json()) as { signedOut?: unknown };
    return { ok: true, signedOut: data.signedOut === true };
  } catch (error) {
    return {
      ok: false,
      failure: {
        code: "network_error",
        message: error instanceof Error ? error.message : "Disconnect failed.",
      },
    };
  }
}
