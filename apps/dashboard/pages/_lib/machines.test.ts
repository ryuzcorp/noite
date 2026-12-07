// Table tests for the closed lifecycle machines: every row is one
// transition, so adding a variant updates its table here first.

import { describe, expect, test } from "bun:test";

import {
  Connection,
  connectionChallenged,
  connectionCodeSubmitted,
  connectionFailed,
  connectionRunnerChanged,
  connectionStart,
  connectionSucceeded,
  connectionUnpaired,
  deployCancelled,
  deployConfirmed,
  deployDismissed,
  deployFailed,
  deployStarted,
  deploySucceeded,
  streamClosed,
  streamDropped,
  streamForbidden,
  streamFrameReceived,
  StreamConnection,
} from "./machines.ts";

describe("connection", () => {
  test("pairing walks Disconnected → Challenged → Exchanging → Paired", () => {
    const start = connectionStart("https://runner.example");
    expect(start._tag).toBe("Disconnected");
    const challenged = connectionChallenged(start, "verifier", "challenge");
    expect(challenged._tag).toBe("Challenged");
    const exchanging = connectionCodeSubmitted(challenged);
    expect(exchanging._tag).toBe("Exchanging");
    expect(connectionSucceeded(exchanging)._tag).toBe("Paired");
  });

  test("a failed exchange keeps the runner URL for retry", () => {
    const exchanging = connectionCodeSubmitted(
      connectionChallenged(connectionStart("https://runner.example"), "v", "c"),
    );
    const failed = connectionFailed(exchanging, "invalid_grant");
    expect(failed._tag).toBe("Failed");
    if (failed._tag === "Failed") {
      expect(failed.runnerUrl).toBe("https://runner.example");
      expect(failed.error).toBe("invalid_grant");
    }
    const retry = connectionChallenged(failed, "v2", "c2");
    expect(retry._tag).toBe("Challenged");
  });

  test("success and failure are refused outside their states", () => {
    const start = connectionStart("https://runner.example");
    expect(connectionSucceeded(start)._tag).toBe("Disconnected");
    expect(connectionFailed(start, "x")._tag).toBe("Disconnected");
    expect(connectionCodeSubmitted(start)._tag).toBe("Disconnected");
    const paired = Connection.Paired({ runnerUrl: "https://runner.example" });
    expect(connectionChallenged(paired, "v", "c")._tag).toBe("Paired");
    expect(connectionRunnerChanged(paired, "https://other.example")._tag).toBe("Paired");
  });

  test("unpairing returns to Disconnected, keeping the URL for re-pair", () => {
    const paired = Connection.Paired({ runnerUrl: "https://runner.example" });
    const next = connectionUnpaired(paired);
    expect(next._tag).toBe("Disconnected");
    if (next._tag === "Disconnected") {
      expect(next.runnerUrl).toBe("https://runner.example");
    }
  });
});

describe("deploy request", () => {
  test("deploy walks Confirming → Sending → Done with one idempotency key", () => {
    const key = "key-1";
    const confirming = deployStarted("p1", "a".repeat(40), key, "deploy");
    expect(confirming._tag).toBe("Confirming");
    const sending = deployConfirmed(confirming);
    expect(sending._tag).toBe("Sending");
    const done = deploySucceeded(sending, "dep-1", "queued");
    expect(done._tag).toBe("Done");
    if (done._tag === "Done") {
      expect(done.deploymentId).toBe("dep-1");
    }
    expect(deployDismissed(done)._tag).toBe("Idle");
  });

  test("a failed send retries with the same key and kind", () => {
    const sending = deployConfirmed(deployStarted("p1", "b".repeat(40), "key-2", "rollback"));
    const failed = deployFailed(sending, "conflict");
    expect(failed._tag).toBe("Failed");
    const retry = deployConfirmed(failed);
    expect(retry._tag).toBe("Sending");
    if (retry._tag === "Sending") {
      expect(retry.idempotencyKey).toBe("key-2");
      expect(retry.kind).toBe("rollback");
    }
    expect(deployCancelled(failed)._tag).toBe("Idle");
  });

  test("stray events never move the machine", () => {
    const idle = deployStarted("p", "c".repeat(40), "k", "deploy");
    expect(deploySucceeded(idle, "d", "s")._tag).toBe("Confirming");
    expect(deployFailed(idle, "e")._tag).toBe("Confirming");
    expect(deployDismissed(idle)._tag).toBe("Confirming");
  });
});

describe("stream connection", () => {
  test("frames open the stream, drops back off, refusal is terminal", () => {
    let state: StreamConnection = StreamConnection.Cold();
    state = streamFrameReceived(state);
    expect(state._tag).toBe("Live");
    state = streamFrameReceived(state);
    if (state._tag === "Live") {
      expect(state.frames).toBe(2);
    }
    state = streamDropped(state);
    expect(state._tag).toBe("Reconnecting");
    state = streamForbidden(state, "forbidden");
    expect(state._tag).toBe("Refused");
    // Refused never resumes on its own: only close (grant repaired elsewhere).
    expect(streamFrameReceived(state)._tag).toBe("Refused");
    expect(streamClosed(state)._tag).toBe("Refused");
  });

  test("closing a live stream returns to Cold", () => {
    const live = streamFrameReceived(StreamConnection.Cold());
    expect(streamClosed(live)._tag).toBe("Cold");
    expect(streamClosed(StreamConnection.Cold())._tag).toBe("Cold");
  });
});
