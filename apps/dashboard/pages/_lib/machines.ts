// Closed lifecycle machines: pairing/connection, deploy request, ops
// confirm, stream connection, and the data flows (R2 upload, D1 row edit).
// Each lifecycle is one `Data.TaggedEnum` with guarded transitions as pure
// functions — never parallel flags, never raw status string compares in
// components. Transitions are table-tested in `machines.test.ts`; adding a
// variant updates its table there first.

import { Data } from "effect";

// --- Pairing / connection ------------------------------------------------------
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Disconnected
//   Disconnected --> Challenged: ChallengeReady
//   Challenged --> Exchanging: CodeSubmitted
//   Challenged --> Disconnected: RunnerChanged
//   Exchanging --> Paired: ExchangeSucceeded
//   Exchanging --> Failed: ExchangeFailed
//   Challenged --> Failed: ChallengeFailed
//   Failed --> Challenged: ChallengeReady
//   Failed --> Disconnected: RunnerChanged
//   Paired --> Disconnected: Unpaired
// ```

export type Connection = Data.TaggedEnum<{
  Disconnected: { readonly runnerUrl: string | null; readonly error: string | null };
  Challenged: { readonly runnerUrl: string; readonly verifier: string; readonly challenge: string };
  Exchanging: { readonly runnerUrl: string; readonly verifier: string };
  Paired: { readonly runnerUrl: string };
  Failed: { readonly runnerUrl: string | null; readonly error: string };
}>;

export const Connection = Data.taggedEnum<Connection>();

export function connectionStart(runnerUrl: string): Connection {
  return Connection.Disconnected({ error: null, runnerUrl });
}

export function connectionChallenged(
  state: Connection,
  verifier: string,
  challenge: string,
): Connection {
  if (state._tag !== "Disconnected" && state._tag !== "Failed") {
    return state;
  }
  if (state.runnerUrl === null) {
    return Connection.Failed({ error: "Set the runner URL first.", runnerUrl: null });
  }
  return Connection.Challenged({ challenge, runnerUrl: state.runnerUrl, verifier });
}

export function connectionCodeSubmitted(state: Connection): Connection {
  if (state._tag !== "Challenged") {
    return state;
  }
  return Connection.Exchanging({ runnerUrl: state.runnerUrl, verifier: state.verifier });
}

export function connectionSucceeded(state: Connection): Connection {
  if (state._tag !== "Exchanging") {
    return state;
  }
  return Connection.Paired({ runnerUrl: state.runnerUrl });
}

export function connectionFailed(state: Connection, error: string): Connection {
  if (state._tag !== "Exchanging" && state._tag !== "Challenged") {
    return state;
  }
  return Connection.Failed({ error, runnerUrl: state.runnerUrl });
}

export function connectionUnpaired(state: Connection): Connection {
  return Connection.Disconnected({ error: null, runnerUrl: state.runnerUrl });
}

export function connectionRunnerChanged(state: Connection, runnerUrl: string): Connection {
  if (state._tag === "Paired" || state._tag === "Exchanging") {
    return state;
  }
  return Connection.Disconnected({ error: null, runnerUrl });
}

// --- Deploy request ------------------------------------------------------------
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Idle
//   Idle --> Confirming: DeployStarted
//   Confirming --> Sending: Confirmed
//   Confirming --> Idle: Cancelled
//   Sending --> Done: SendSucceeded
//   Sending --> Failed: SendFailed
//   Failed --> Sending: Confirmed
//   Failed --> Idle: Cancelled
//   Done --> Idle: Dismissed
// ```
export type DeployRequest = Data.TaggedEnum<{
  Idle: Record<never, never>;
  Confirming: {
    readonly projectId: string;
    readonly sha: string;
    readonly idempotencyKey: string;
    readonly kind: "deploy" | "rollback";
  };
  Sending: {
    readonly projectId: string;
    readonly sha: string;
    readonly idempotencyKey: string;
    readonly kind: "deploy" | "rollback";
  };
  Done: { readonly deploymentId: string; readonly status: string };
  Failed: {
    readonly projectId: string;
    readonly sha: string;
    readonly idempotencyKey: string;
    readonly kind: "deploy" | "rollback";
    readonly error: string;
  };
}>;

export const DeployRequest = Data.taggedEnum<DeployRequest>();

export function deployStarted(
  projectId: string,
  sha: string,
  idempotencyKey: string,
  kind: "deploy" | "rollback",
): DeployRequest {
  return DeployRequest.Confirming({ idempotencyKey, kind, projectId, sha });
}

export function deployConfirmed(state: DeployRequest): DeployRequest {
  if (state._tag !== "Confirming" && state._tag !== "Failed") {
    return state;
  }
  return DeployRequest.Sending({
    idempotencyKey: state.idempotencyKey,
    kind: state.kind,
    projectId: state.projectId,
    sha: state.sha,
  });
}

export function deployCancelled(state: DeployRequest): DeployRequest {
  if (state._tag !== "Confirming" && state._tag !== "Failed") {
    return state;
  }
  return DeployRequest.Idle();
}

export function deploySucceeded(
  state: DeployRequest,
  deploymentId: string,
  status: string,
): DeployRequest {
  if (state._tag !== "Sending") {
    return state;
  }
  return DeployRequest.Done({ deploymentId, status });
}

export function deployFailed(state: DeployRequest, error: string): DeployRequest {
  if (state._tag !== "Sending") {
    return state;
  }
  return DeployRequest.Failed({
    error,
    idempotencyKey: state.idempotencyKey,
    kind: state.kind,
    projectId: state.projectId,
    sha: state.sha,
  });
}

export function deployDismissed(state: DeployRequest): DeployRequest {
  if (state._tag !== "Done") {
    return state;
  }
  return DeployRequest.Idle();
}

// --- Ops confirm ---------------------------------------------------------------
//
// One shared confirm → send → done/failed machine for every ops mutation
// (env set/delete, error triage, domain claim/verify/remove, limits and
// settings writes). The `action` names the mutation (`env.delete`,
// `error.triage`, …) and `summary` is the human line shown in the confirm
// note — the value being written never lands here, so a secret can never
// reach the machine state.
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Idle
//   Idle --> Confirming: Started
//   Confirming --> Sending: Confirmed
//   Confirming --> Idle: Cancelled
//   Sending --> Done: Succeeded
//   Sending --> Failed: Failed
//   Failed --> Sending: Confirmed
//   Failed --> Idle: Cancelled
//   Done --> Idle: Dismissed
// ```
export type OpsConfirm = Data.TaggedEnum<{
  Idle: Record<never, never>;
  Confirming: {
    readonly action: string;
    readonly summary: string;
  };
  Sending: {
    readonly action: string;
    readonly summary: string;
  };
  Done: {
    readonly action: string;
    readonly summary: string;
  };
  Failed: {
    readonly action: string;
    readonly summary: string;
    readonly error: string;
  };
}>;

export const OpsConfirm = Data.taggedEnum<OpsConfirm>();

export function opsStarted(action: string, summary: string): OpsConfirm {
  return OpsConfirm.Confirming({ action, summary });
}

export function opsConfirmed(state: OpsConfirm): OpsConfirm {
  if (state._tag !== "Confirming" && state._tag !== "Failed") {
    return state;
  }
  return OpsConfirm.Sending({ action: state.action, summary: state.summary });
}

export function opsCancelled(state: OpsConfirm): OpsConfirm {
  if (state._tag !== "Confirming" && state._tag !== "Failed") {
    return state;
  }
  return OpsConfirm.Idle();
}

export function opsSucceeded(state: OpsConfirm): OpsConfirm {
  if (state._tag !== "Sending") {
    return state;
  }
  return OpsConfirm.Done({ action: state.action, summary: state.summary });
}

export function opsFailed(state: OpsConfirm, error: string): OpsConfirm {
  if (state._tag !== "Sending") {
    return state;
  }
  return OpsConfirm.Failed({ action: state.action, error, summary: state.summary });
}

export function opsDismissed(state: OpsConfirm): OpsConfirm {
  if (state._tag !== "Done") {
    return state;
  }
  return OpsConfirm.Idle();
}

// --- Stream connection -----------------------------------------------------------
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Cold
//   Cold --> Live: Opened
//   Cold --> Live: CachedSnapshot
//   Live --> Reconnecting: Dropped
//   Reconnecting --> Live: Opened
//   Reconnecting --> Refused: Forbidden
//   Live --> Refused: Forbidden
//   Refused --> Cold: Closed
//   Reconnecting --> Cold: Closed
//   Live --> Cold: Closed
// ```
//
// `Refused` is terminal until the operator repairs the grant: a 401/403
// means the grant is gone and reconnecting would only repeat the refusal.
// `Closed` is the unmount path — the caller aborts the fetch.

export type StreamConnection = Data.TaggedEnum<{
  Cold: Record<never, never>;
  Live: { readonly frames: number };
  Reconnecting: { readonly attempt: number; readonly frames: number };
  Refused: { readonly code: string; readonly frames: number };
}>;

export const StreamConnection = Data.taggedEnum<StreamConnection>();

export function streamFrameReceived(state: StreamConnection): StreamConnection {
  if (state._tag === "Cold") {
    return StreamConnection.Live({ frames: 1 });
  }
  if (state._tag === "Live") {
    return StreamConnection.Live({ frames: state.frames + 1 });
  }
  if (state._tag === "Reconnecting") {
    return StreamConnection.Live({ frames: state.frames + 1 });
  }
  return state;
}

export function streamDropped(state: StreamConnection): StreamConnection {
  if (state._tag === "Live") {
    return StreamConnection.Reconnecting({ attempt: 1, frames: state.frames });
  }
  if (state._tag === "Reconnecting") {
    return StreamConnection.Reconnecting({ attempt: state.attempt + 1, frames: state.frames });
  }
  return state;
}

export function streamForbidden(state: StreamConnection, code: string): StreamConnection {
  if (state._tag === "Live" || state._tag === "Reconnecting") {
    return StreamConnection.Refused({ code, frames: state.frames });
  }
  return state;
}

export function streamClosed(state: StreamConnection): StreamConnection {
  if (state._tag === "Refused" || state._tag === "Cold") {
    return state;
  }
  return StreamConnection.Cold();
}
// --- R2 upload -------------------------------------------------------------------
//
// One file's streaming PUT: progress events only move the bar, they never
// change the lifecycle. `Failed` keeps the key for retry; `Done` carries
// the stored bytes the runner confirmed.
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Idle
//   Idle --> Uploading: Started
//   Uploading --> Uploading: Progressed
//   Uploading --> Done: Succeeded
//   Uploading --> Failed: Failed
//   Failed --> Uploading: Started
//   Failed --> Idle: Dismissed
//   Done --> Idle: Dismissed
// ```
export type UploadFlow = Data.TaggedEnum<{
  Idle: Record<never, never>;
  Uploading: {
    readonly key: string;
    readonly loaded: number;
    readonly total: number;
  };
  Done: {
    readonly key: string;
    readonly bytes: number;
  };
  Failed: {
    readonly key: string;
    readonly error: string;
  };
}>;

export const UploadFlow = Data.taggedEnum<UploadFlow>();

export function uploadStarted(key: string, total: number): UploadFlow {
  return UploadFlow.Uploading({ key, loaded: 0, total });
}

export function uploadProgressed(state: UploadFlow, loaded: number): UploadFlow {
  if (state._tag !== "Uploading") {
    return state;
  }
  return UploadFlow.Uploading({ key: state.key, loaded, total: state.total });
}

export function uploadSucceeded(state: UploadFlow, bytes: number): UploadFlow {
  if (state._tag !== "Uploading") {
    return state;
  }
  return UploadFlow.Done({ key: state.key, bytes });
}

export function uploadFailed(state: UploadFlow, error: string): UploadFlow {
  if (state._tag !== "Uploading") {
    return state;
  }
  return UploadFlow.Failed({ key: state.key, error });
}

export function uploadDismissed(state: UploadFlow): UploadFlow {
  if (state._tag !== "Done" && state._tag !== "Failed") {
    return state;
  }
  return UploadFlow.Idle();
}

// --- D1 row edit -----------------------------------------------------------------
//
// One curated row write (insert or update): the editor drafts values in
// component atoms, then this machine guards the send. Deletes run through
// the shared `OpsConfirm` machine (`d1.delete`, `r2.delete`,
// `r2.deleteMany` actions) — one confirm shape for every destructive call.
//
// ```mermaid
// stateDiagram-v2
//   [*] --> Idle
//   Idle --> Editing: Started
//   Editing --> Saving: Confirmed
//   Editing --> Idle: Cancelled
//   Saving --> Done: Succeeded
//   Saving --> Failed: Failed
//   Failed --> Saving: Confirmed
//   Failed --> Idle: Cancelled
//   Done --> Idle: Dismissed
// ```
export type RowEdit = Data.TaggedEnum<{
  Idle: Record<never, never>;
  Editing: {
    readonly table: string;
    readonly op: "insert" | "update";
  };
  Saving: {
    readonly table: string;
    readonly op: "insert" | "update";
  };
  Done: {
    readonly table: string;
    readonly op: "insert" | "update";
  };
  Failed: {
    readonly table: string;
    readonly op: "insert" | "update";
    readonly error: string;
  };
}>;

export const RowEdit = Data.taggedEnum<RowEdit>();

export function rowEditStarted(table: string, op: "insert" | "update"): RowEdit {
  return RowEdit.Editing({ table, op });
}

export function rowEditConfirmed(state: RowEdit): RowEdit {
  if (state._tag !== "Editing" && state._tag !== "Failed") {
    return state;
  }
  return RowEdit.Saving({ table: state.table, op: state.op });
}

export function rowEditCancelled(state: RowEdit): RowEdit {
  if (state._tag !== "Editing" && state._tag !== "Failed") {
    return state;
  }
  return RowEdit.Idle();
}

export function rowEditSucceeded(state: RowEdit): RowEdit {
  if (state._tag !== "Saving") {
    return state;
  }
  return RowEdit.Done({ table: state.table, op: state.op });
}

export function rowEditFailed(state: RowEdit, error: string): RowEdit {
  if (state._tag !== "Saving") {
    return state;
  }
  return RowEdit.Failed({ table: state.table, op: state.op, error });
}

export function rowEditDismissed(state: RowEdit): RowEdit {
  if (state._tag !== "Done") {
    return state;
  }
  return RowEdit.Idle();
}
