// Hand-maintained TypeScript mirror of the runner's v2 DTOs.
//
// These types are checked against the committed OpenAPI snapshot
// (`apps/runner/openapi/v2.json`, dumped by the runner's
// `openapi_snapshot` test) by `v2.test.ts`: every route this dashboard
// calls must exist in the snapshot, and every field read below must exist
// on the snapshot schema. When the runner changes a DTO, regenerate the
// snapshot (`cargo test -p noite-runner openapi_snapshot`) and update this
// file to match — the test fails otherwise.
//
// Why hand-maintained instead of openapi-typescript: the snapshot documents
// the exact contract (readable diffs in review), the generated output for
// utoipa's camelCase DTOs is noisier than the source, and the test pins the
// two together. Revisit if the v2 surface grows past ~30 DTOs.

/** `GET /v2/projects` page. `nextCursor` is absent on the last page. */
export interface ProjectPage {
  projects: Project[];
  nextCursor?: string;
}

export interface Project {
  id: string;
  slug: string;
  name: string;
  /** Observed lifecycle: pending | provisioned | importing | error | building | deploying | running | sleeping | stopped | failed. */
  status: string;
  /** Operator intent: running | stopped. */
  desiredState: string;
  /** SHA the production target serves; absent before the first deploy and while stopped. */
  servingSha?: string;
  createdAt: string;
  updatedAt: string;
}

/** One unified-target deployment attempt. */
export interface TargetAttempt {
  id: string;
  projectId: string;
  targetId: string;
  /** `production`, or `refs/heads/<branch>` for a preview. */
  sourceRef: string;
  generation: number;
  sha: string;
  intent: string;
  /** queued | building | checking | staging | migrating | activating | serving | superseded | failed | cancelled | stopped. */
  status: string;
  error?: string;
  createdAt: string;
  updatedAt: string;
}

/** `GET .../deployments/{id}/log`: the attempt's one-line close reason. */
export interface DeploymentLog {
  projectId: string;
  deploymentId: string;
  status: string;
  log: string;
}

/** `POST .../deployments` body. */
export interface TriggerDeploymentBody {
  /** Full 40-char lowercase hex commit SHA. */
  sha: string;
  intent?: string;
  /** Retry with the same key to get the same attempt back. */
  idempotencyKey?: string;
}

/** `POST .../rollback` body. */
export interface TriggerRollbackBody {
  sha: string;
}

/** `GET .../sync-status`: the GitHub observe loop's own read surface. */
export interface ProjectSyncStatus {
  projectId: string;
  lastObservedAt?: string;
  lastTipSha?: string;
  mirrorLagS: number;
  blockingError?: string;
  pendingDeliveries: number;
  desiredSha?: string;
  servingSha?: string;
  currentGeneration: number;
}

/** `POST /v2/pairing/token` success body. The bearer appears here once. */
export interface TokenResponse {
  access_token: string;
  token_type: string;
  /** Space-joined scope wire names (`project:read …`). */
  scope: string;
  grant_id: string;
  principal_id: string;
  expires_at?: string;
}

/** Standardized OAuth 2.0 error body (RFC 6749 §5.2). */
export interface OAuthError {
  error: string;
  error_description: string;
}

/** `POST /v2/replays` body. */
export interface StartReplayBody {
  projectId: string;
  baseSha: string;
  headSha: string;
  scenario: string;
  fixtures?: Record<string, string>;
  env?: Record<string, string>;
}

export interface StartReplayResult {
  replayId: string;
  status: string;
}

/** One Replay run: pins, lifecycle, and failure cause when terminal-through-error. */
export interface ReplayRunSummary {
  replayId: string;
  projectId: string;
  baseSha: string;
  headSha: string;
  status: string;
  inputFingerprint: string;
  scenarioDigest: string;
  fence: string;
  baseArtifact?: string;
  headArtifact?: string;
  sideError?: { side?: string; stage: string; message: string };
  reportId?: string;
  createdAt: string;
  updatedAt: string;
}

/** The immutable redacted comparison. */
export interface ReplayDiff {
  replayId: string;
  verdict: string;
  matched: boolean;
  stepDiffs: ReplayStepDiff[];
  tableDiffs: ReplayTableDiff[];
  truncated: boolean;
  baseSchema: string;
  headSchema: string;
  schemasTruncated: boolean;
}

export interface ReplayStepDiff {
  index: number;
  kind: string;
  name: string;
}

/** NOTE: `TableDiff` is snake_case on the wire (unlike the rest of v2). */
export interface ReplayTableDiff {
  name: string;
  binding: string;
  added: number;
  removed: number;
  head_rows: number;
  base_rows: number;
  changed_columns: string[];
}

/** `GET /v2/replays/{id}/display`. */
export interface ReplayDisplay {
  replayId: string;
  status: string;
  verdict?: string;
  matched?: boolean;
  /** `run` (fresh execution) or `observe` (retained summary). */
  mode: string;
  reviewedAgainstProd: boolean;
  banners: Array<{ kind: string; message: string }>;
  stubs: Array<{ method: string; name: string; url: string }>;
  truncated: boolean;
  sideEffects: {
    added: number;
    removed: number;
    unchanged: number;
    recorded: number;
    applied: boolean;
  };
}
export interface SchemaDump {
  projectId: string;
  database: string;
  tables: number;
  migrationsApplied: number;
  schema: string;
}

/** `POST .../ci/runs` body. */
export interface QueueCiRunBody {
  /** 40-char lowercase hex commit SHA to run at (pinned, never a branch). */
  sha: string;
  trigger?: string;
  prNumber?: number;
  idempotencyKey?: string;
}

/** One CI run. */
export interface CiRun {
  runId: string;
  projectId: string;
  sha: string;
  trigger: string;
  prNumber?: number;
  commitSha: string;
  workflowName?: string;
  jobs: string[];
  status: string;
  conclusion?: string;
  createdAt: string;
  updatedAt: string;
}

export interface CiRunPage {
  runs: CiRun[];
  nextCursor?: string;
}

export interface CiRunLog {
  runId: string;
  status: string;
  log: string;
}

/** The runner's `{code, message}` error envelope (farol response policy). */
export interface RunnerErrorBody {
  code: string;
  message: string;
}
