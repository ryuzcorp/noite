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
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  RowEdit,
  rowEditCancelled,
  rowEditConfirmed,
  rowEditDismissed,
  rowEditFailed,
  rowEditStarted,
  rowEditSucceeded,
  streamClosed,
  streamDropped,
  streamForbidden,
  streamFrameReceived,
  StreamConnection,
  UploadFlow,
  uploadDismissed,
  uploadFailed,
  uploadProgressed,
  uploadStarted,
  uploadSucceeded,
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

describe("ops confirm", () => {
  test("env delete walks Confirming → Sending → Done without the value", () => {
    const confirming = opsStarted("env.delete", "Delete FOO from p1");
    expect(confirming._tag).toBe("Confirming");
    const sending = opsConfirmed(confirming);
    expect(sending._tag).toBe("Sending");
    const done = opsSucceeded(sending);
    expect(done._tag).toBe("Done");
    if (done._tag === "Done") {
      expect(done.action).toBe("env.delete");
      expect(done.summary).not.toContain("s3cr3t");
    }
    expect(opsDismissed(done)._tag).toBe("Idle");
  });

  test("a failed triage retries the same action, then cancels", () => {
    const sending = opsConfirmed(opsStarted("error.triage", "Resolve abc in p1"));
    const failed = opsFailed(sending, "forbidden");
    expect(failed._tag).toBe("Failed");
    const retry = opsConfirmed(failed);
    expect(retry._tag).toBe("Sending");
    if (retry._tag === "Sending") {
      expect(retry.action).toBe("error.triage");
    }
    expect(opsCancelled(failed)._tag).toBe("Idle");
  });

  test("stray events never move the machine", () => {
    const idle = opsStarted("domain.add", "Claim example.com on p1");
    expect(opsSucceeded(idle)._tag).toBe("Confirming");
    expect(opsFailed(idle, "e")._tag).toBe("Confirming");
    expect(opsDismissed(idle)._tag).toBe("Confirming");
    expect(opsConfirmed(opsSucceeded(opsConfirmed(idle)))._tag).toBe("Done");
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

describe("r2 upload", () => {
  test("a file walks Idle → Uploading → Done with its confirmed bytes", () => {
    const uploading = uploadStarted("a/b.png", 1024);
    expect(uploading._tag).toBe("Uploading");
    const moved = uploadProgressed(uploading, 512);
    expect(moved._tag).toBe("Uploading");
    if (moved._tag === "Uploading") {
      expect(moved.loaded).toBe(512);
      expect(moved.total).toBe(1024);
    }
    const done = uploadSucceeded(moved, 1024);
    expect(done._tag).toBe("Done");
    if (done._tag === "Done") {
      expect(done.key).toBe("a/b.png");
      expect(done.bytes).toBe(1024);
    }
    expect(uploadDismissed(done)._tag).toBe("Idle");
  });

  test("a failed upload retries the same key, then dismisses", () => {
    const failed = uploadFailed(uploadStarted("a/b.png", 100), "body_too_large: cap");
    expect(failed._tag).toBe("Failed");
    const retry = uploadStarted("a/b.png", 100);
    expect(retry._tag).toBe("Uploading");
    expect(uploadDismissed(failed)._tag).toBe("Idle");
  });

  test("progress and terminal events are refused outside Uploading", () => {
    const cold = UploadFlow.Idle();
    expect(uploadProgressed(cold, 5)._tag).toBe("Idle");
    expect(uploadSucceeded(cold, 1)._tag).toBe("Idle");
    expect(uploadFailed(cold, "e")._tag).toBe("Idle");
    expect(uploadDismissed(cold)._tag).toBe("Idle");
  });
});

describe("d1 row edit", () => {
  test("an update walks Editing → Saving → Done", () => {
    const editing = rowEditStarted("users", "update");
    expect(editing._tag).toBe("Editing");
    const saving = rowEditConfirmed(editing);
    expect(saving._tag).toBe("Saving");
    const done = rowEditSucceeded(saving);
    expect(done._tag).toBe("Done");
    if (done._tag === "Done") {
      expect(done.table).toBe("users");
      expect(done.op).toBe("update");
    }
    expect(rowEditDismissed(done)._tag).toBe("Idle");
  });

  test("a failed insert retries, then cancels", () => {
    const failed = rowEditFailed(rowEditConfirmed(rowEditStarted("users", "insert")), "forbidden");
    expect(failed._tag).toBe("Failed");
    expect(rowEditConfirmed(failed)._tag).toBe("Saving");
    expect(rowEditCancelled(failed)._tag).toBe("Idle");
  });

  test("stray events never move the machine", () => {
    const editing = rowEditStarted("users", "insert");
    expect(rowEditSucceeded(editing)._tag).toBe("Editing");
    expect(rowEditFailed(editing, "e")._tag).toBe("Editing");
    expect(rowEditDismissed(editing)._tag).toBe("Editing");
  });
});

describe("data deletes reuse the ops confirm machine", () => {
  test("d1 and r2 deletes confirm through the shared actions", () => {
    for (const action of ["d1.delete", "d1.deleteRows", "r2.delete", "r2.deleteMany"]) {
      const done = opsSucceeded(opsConfirmed(opsStarted(action, `${action} on p1`)));
      expect(done._tag).toBe("Done");
      if (done._tag === "Done") {
        expect(done.action).toBe(action);
      }
    }
  });
});
