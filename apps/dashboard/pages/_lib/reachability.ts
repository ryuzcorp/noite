// Transport health for the signed-in runner. Consecutive network failures
// (refused connections, DNS, timeouts — the nightly backup window stops the
// stack ~15 s) mark the runner unreachable: the banner shows "retrying" with
// backoff instead of dropping the session. Any HTTP answer — even a refusal —
// proves the runner is up. Only 401 ends the session (a dead bearer the
// silent re-auth could not renew); 403 is a scope denial the pages render,
// never a session-ender; anything else keeps the in-memory token exactly
// where it is.

import { atom, watch } from "ilha";

import { clearSession, getGrant, getSession } from "./session.ts";
import { bumpSession } from "./store.ts";

// --- Pure core (table-tested, no DOM, no fetch) -----------------------------

export type Health = "online" | "unreachable";

/** Consecutive-failure count; the banner's backoff derives from it. */
export function nextAttempt(attempt: number): number {
  return attempt + 1;
}

/** Backoff between re-probes: 1 s doubling to a 15 s cap (the backup
 * window), so a short blip recovers fast and a long outage polls gently. */
export function retryDelayMs(attempt: number): number {
  const shift = Math.min(Math.max(attempt - 1, 0), 4);
  return Math.min(1000 * 2 ** shift, 15_000);
}

/** Statuses that prove the runner is up even though the call failed: the
 * runner sheds load with 503 (`transfer_busy`), and scope denials (403)
 * answer from a live runner. Every 5xx reads as down: the runner's own
 * errors (500), its shed-load refusal (503), and the tunnel/edge failures
 * in between (502/504, Cloudflare 520–527/530) all mean the request never
 * reached a healthy runner. */

export type ProbeOutcome = "up" | "down" | "refused";

/** Classify one probe/fetch ending: `refused` only for 401 (dead bearer). */
export function classifyStatus(status: number): ProbeOutcome {
  if (status === 401) {
    return "refused";
  }
  return status >= 500 && status <= 599 ? "down" : "up";
}
// --- Live wiring (module state + subscriber bumps, mirroring store.ts) ------

let health: Health = "online";
let attempt = 0;
/** The last 401 named a dead bearer: the session is gone, sign in again. */
let refused = false;

const bumps = new Set<() => void>();

function bump(): void {
  for (const bump of bumps) {
    bump();
  }
}

/** Read transport health in a component (top level only, like readSession). */
export function readReachability(): { health: Health; attempt: number; refused: boolean } {
  const tick = atom(0);
  watch.once(() => {
    const bumpFn = (): void => {
      tick.update((count) => count + 1);
    };
    bumps.add(bumpFn);
    return () => {
      bumps.delete(bumpFn);
    };
  });
  tick();
  return { attempt, health, refused };
}

/** Any HTTP answer marks the runner up (reachability is not authorization). */
export function noteHttpResponse(status: number): void {
  const outcome = classifyStatus(status);
  if (outcome === "up") {
    if (health !== "online" || attempt !== 0) {
      health = "online";
      attempt = 0;
      bump();
    }
    return;
  }
  if (outcome === "down") {
    noteTransportDown();
  }
  // "refused" flows through noteRefused at the call site (it ends the session).
}

/** A failed fetch with no HTTP answer: the runner (or the way there) is down. */
export function noteTransportDown(): void {
  health = "unreachable";
  attempt = nextAttempt(attempt);
  bump();
}

/** A 401 from the runner: the bearer is dead, so the session ends here —
 * and only here. The remembered URL survives for one-click sign-in. */
export function noteRefused(): void {
  if (getSession() === null && refused) {
    return;
  }
  clearSession();
  health = "online";
  attempt = 0;
  refused = true;
  bump();
  bumpSession();
}

/** A fresh sign-in clears the refusal note: this session is alive. */
export function notePaired(): void {
  if (!refused && health === "online" && attempt === 0) {
    return;
  }
  health = "online";
  attempt = 0;
  refused = false;
  bump();
}

/** How long the banner waits before its next probe. */
export function currentDelayMs(): number {
  return retryDelayMs(Math.max(attempt, 1));
}

// --- The banner's probe ------------------------------------------------------

/** One lightweight liveness check against the paired runner. */
export async function probeRunner(runnerUrl: string): Promise<ProbeOutcome> {
  const grant = getGrant();
  if (grant === null || grant === "") {
    return "refused";
  }
  let res: Response;
  try {
    res = await fetch(`${runnerUrl}/api/v1/projects?limit=1`, {
      headers: { authorization: `Bearer ${grant}` },
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(10_000),
    });
  } catch {
    return "down";
  }
  return classifyStatus(res.status);
}

/** Non-reactive snapshot for loops and probes (components use `readReachability`). */
export function snapshotReachability(): {
  health: Health;
  attempt: number;
  refused: boolean;
} {
  return { attempt, health, refused };
}

/** A re-probe answered: the outage is over, back to online. */
export function noteRecovered(): void {
  if (health === "online" && attempt === 0) {
    return;
  }
  health = "online";
  attempt = 0;
  bump();
}
