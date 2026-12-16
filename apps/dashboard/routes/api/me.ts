// GET /api/me — the signed-in console user, session metadata, owned instances
// (public fields only, never tokens), and the current instance: explicit
// ?i=<id> when it is owned, else the most recently used instance.
import { defineHandler } from "void";

import { errorResponse } from "../../pages/_lib/server/errors.ts";
import { dbFromContext } from "../../pages/_lib/server/runtime.ts";
import { requireConsoleSession } from "../../pages/_lib/server/session.ts";
import {
  getOwnedInstance,
  listInstances,
  mostRecentlyUsedInstance,
  toPublicInstance,
  type InstanceRow,
} from "../../pages/_lib/server/store.ts";

export const GET = defineHandler(async (c) => {
  try {
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const requested = new URL(c.req.raw.url).searchParams.get("i");
    let current: InstanceRow | null = null;
    if (requested !== null && requested !== "") {
      current = await getOwnedInstance(db, requested, session.user.id);
    }
    if (current === null) {
      current = await mostRecentlyUsedInstance(db, session.user.id);
    }
    const instances = await listInstances(db, session.user.id);
    return c.json(
      {
        user: session.user,
        session: session.session,
        instances: instances.map(toPublicInstance),
        currentInstanceId: current?.id ?? null,
      },
      200,
      { "cache-control": "no-store" },
    );
  } catch (error) {
    return errorResponse(error);
  }
});
