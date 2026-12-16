// /api/i/:instanceId/* — authenticated proxy to the instance's /api/v1 API.
// Streaming (SSE) responses pass through unbuffered; request bodies stream
// unless small enough to replay after a 401 refresh.
import { defineHandler } from "void";

import { consoleOriginFor } from "../../../../pages/_lib/server/console-origin.ts";
import { ConsoleError, errorResponse } from "../../../../pages/_lib/server/errors.ts";
import { handleProxyRequest } from "../../../../pages/_lib/server/proxy.ts";
import { dbFromContext, vaultKeyFromContext } from "../../../../pages/_lib/server/runtime.ts";
import { currentConsoleSession } from "../../../../pages/_lib/server/session.ts";

function suffixFromUrl(pathname: string): string {
  const rest = pathname.startsWith("/api/i/") ? pathname.slice("/api/i/".length) : "";
  const slash = rest.indexOf("/");
  return slash === -1 ? "" : rest.slice(slash + 1);
}

const handler = defineHandler(async (c) => {
  try {
    const session = currentConsoleSession();
    if (session === null) {
      throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
    }
    const db = dbFromContext(c);
    const vaultKey = await vaultKeyFromContext(c);
    const request = c.req.raw;
    const instanceId = c.req.param("instanceId") ?? "";
    return await handleProxyRequest(
      { db, vaultKey },
      {
        userId: session.user.id,
        instanceId,
        request,
        suffix: suffixFromUrl(new URL(request.url).pathname),
        consoleOrigin: consoleOriginFor(request, c.env),
      },
    );
  } catch (error) {
    return errorResponse(error);
  }
});

export const GET = handler;
export const POST = handler;
export const PUT = handler;
export const PATCH = handler;
export const DELETE = handler;
export const OPTIONS = handler;
