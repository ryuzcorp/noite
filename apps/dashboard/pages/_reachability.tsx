// The runner-health banner: when the signed-in runner stops answering
// (refused connections, edge 502/504, timeouts — the nightly backup window
// stops the stack ~15 s), the session stays put and this banner shows
// "retrying" with backoff instead of kicking the user to sign-in. Only a 401
// (dead bearer, silent re-auth inapplicable) ends the session, and then the
// banner says so with a sign-in link into `/` (the remembered URL prefills
// there).
import { Link } from "@ilha/void";
import { watch } from "ilha";

import {
  currentDelayMs,
  noteRecovered,
  noteRefused,
  noteTransportDown,
  probeRunner,
  readReachability,
  snapshotReachability,
} from "./_lib/reachability.ts";
import { getSession } from "./_lib/session.ts";
import { readSession } from "./_lib/store.ts";
import { Note } from "./_ui.tsx";

let loopRunning = false;

/** Re-probe until the runner answers or the session ends. Idempotent: one
 * loop per tab no matter how often the banner re-renders. */
async function runProbeLoop(): Promise<void> {
  if (loopRunning) {
    return;
  }
  loopRunning = true;
  try {
    for (;;) {
      const session = getSession();
      if (session === null) {
        return;
      }
      if (snapshotReachability().health === "online") {
        return;
      }
      const { promise, resolve } = Promise.withResolvers<void>();
      setTimeout(resolve, currentDelayMs());
      await promise;
      const live = getSession();
      if (live === null) {
        return;
      }
      const outcome = await probeRunner(live.runnerUrl);
      if (getSession() === null) {
        return;
      }
      if (outcome === "refused") {
        noteRefused();
        return;
      }
      if (outcome === "down") {
        noteTransportDown();
        continue;
      }
      noteRecovered();
      return;
    }
  } finally {
    loopRunning = false;
  }
}

export function ReachabilityBanner() {
  const session = readSession();
  const status = readReachability();

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    const onOffline = (): void => {
      if (getSession() !== null) {
        noteTransportDown();
      }
    };
    const onOnline = (): void => {
      if (getSession() !== null && snapshotReachability().health === "unreachable") {
        void runProbeLoop();
      }
    };
    window.addEventListener("offline", onOffline);
    window.addEventListener("online", onOnline);
    return () => {
      window.removeEventListener("offline", onOffline);
      window.removeEventListener("online", onOnline);
    };
  });

  if (session === null) {
    // Signed out with no refusal note: every page already shows its own
    // sign-in guard — the banner stays out of the way.
    if (!status.refused) {
      return null;
    }
    return (
      <div role="status" aria-label="Session ended">
        <Note title="Session ended — sign in again">
          The token is gone (revoked or expired) and automatic sign-in did not apply. Sign in again
          — the runner URL is remembered, so it takes one click. <Link href="/">Sign in</Link>
        </Note>
      </div>
    );
  }

  if (status.health === "online") {
    return null;
  }

  // Kick the probe loop from render: the loop is idempotent, and render is
  // the only place that runs on every reachability bump.
  void runProbeLoop();

  return (
    <div role="status" aria-label="Runner unreachable">
      <Note title="Runner unreachable — retrying">
        The runner is not answering (outage or backup window). The session is kept — this page
        retries automatically and recovers on its own. Nothing to sign in to.
      </Note>
    </div>
  );
}
