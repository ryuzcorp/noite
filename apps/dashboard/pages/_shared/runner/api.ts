// Hand-maintained TypeScript mirror of the runner's API DTOs.
//
// These types are checked against the committed OpenAPI snapshot
// (`apps/runner/openapi/v1.json`, dumped by the runner's
// `openapi_snapshot` test) by `api.test.ts`: every route this dashboard
// calls must exist in the snapshot, and every field read below must exist
// on the snapshot schema. When the runner changes a DTO, regenerate the
// snapshot (`cargo test -p noite-runner openapi_snapshot`) and update this
// file to match — the test fails otherwise.
//
// Why hand-maintained instead of openapi-typescript: the snapshot documents
// the exact contract (readable diffs in review), the generated output for
// utoipa's camelCase DTOs is noisier than the source, and the test pins the
// two together. Revisit if the API surface grows past ~30 DTOs.

/** `GET /api/v1/projects` page. `nextCursor` is absent on the last page. */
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
  /** Repository origin for Git-based projects. */
  gitUrl?: string;
  /** Source delivery mode; absent on older rows. */
  sourceMode?: "git" | "void" | "unlinked";
  createdAt: string;
  updatedAt: string;
}

/** Workload identity the served generation publishes (OIDC deployments). Either issuer is absent when the deployment declares only the other binding. */
export interface WorkloadIdentity {
  issuer?: string;
  federatedIssuer?: string;
  subject: string;
}

/** One unified-target deployment attempt. */
export interface TargetAttempt {
  id: string;
  projectId: string;
  /** Owning target row id; absent when a v1 row has no production target at all. */
  targetId?: string;
  /** `production`, or `refs/heads/<branch>` for a preview. */
  sourceRef: string;
  workloadIdentity?: WorkloadIdentity;
  generation: number;
  sha: string;
  intent: string;
  /** queued | building | checking | staging | migrating | activating | serving | superseded | failed | cancelled | stopped. */
  status: string;
  error?: string;
  createdAt: string;
  updatedAt: string;
  /** Run-start time (RFC 3339 UTC); absent while the attempt is still queued. */
  startedAt?: string;
  /** Close time of a terminal attempt; absent while in flight. */
  finishedAt?: string;
  /** Queue-to-close duration in milliseconds; absent while in flight. */
  durationMs?: number;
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

/** `POST /api/v1/pairing/token` success body. The bearer appears here once. */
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

/** `POST /oauth/token` success body (RFC 6749 §5.1). The bearer is opaque
 * (`nt_…`) and carries no id: the dashboard shows no grant or principal. */
export interface OAuthTokenResponse {
  access_token: string;
  token_type: string;
  expires_in: number;
  scope: string;
  refresh_token?: string;
}

/** `POST /api/v1/invites` body. The resource pins exactly what the invite may
 * mint: `instance` takes no ids, `project` takes `project_id`, `target`
 * takes both. `ttl_secs` defaults to 7 days (60..2592000). */
export interface InviteRequest {
  scopes: string[];
  resource: {
    type: string;
    project_id?: string;
    target_id?: string;
  };
  label?: string;
  ttl_secs?: number;
}

/** `POST /api/v1/invites` success body. The token-bearing URL shows once here —
 * the list endpoint never returns it. */
export interface InviteResponse {
  id: string;
  invite_path: string;
  invite_url: string;
  expires_at: string;
}

/** `GET /api/v1/invites` row: digests and labels only, never token values. */
export interface InviteSummary {
  id: string;
  label: string;
  scopes: string[];
  resource: unknown;
  created_at: string;
  expires_at: string;
  consumed_at: string | null;
}

/** `POST /api/v1/replays` body. */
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

/** NOTE: `TableDiff` is snake_case on the wire (unlike the rest of the API). */
export interface ReplayTableDiff {
  name: string;
  binding: string;
  added: number;
  removed: number;
  head_rows: number;
  base_rows: number;
  changed_columns: string[];
}

/** `GET /api/v1/replays/{id}/display`. */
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

/** `GET .../deployments`: keyset page, newest first. */
export interface DeploymentPage {
  deployments: TargetAttempt[];
  nextCursor?: string;
}

/** One routable target: committed pointers plus the newest attempt's outcome. */
export interface TargetSummary {
  id: string;
  projectId: string;
  /** `production` or `preview`. */
  kind: string;
  /** `production`, or `refs/heads/<branch>` for a preview. */
  sourceRef: string;
  desiredSha?: string;
  servingSha?: string;
  servingDeploymentId?: string;
  currentGeneration: number;
  pinnedSha?: string;
  pinnedReason?: string;
  lastStatus?: string;
  lastDeploymentId?: string;
  createdAt: string;
  updatedAt: string;
}

/** One hourly counter row (`GET .../metrics` returns an array of these). */
export interface AppMetric {
  appId: string;
  bucketTs: string;
  requests: number;
  errors: number;
  p50Ms: number;
  p95Ms: number;
  memoryMaxBytes: number;
  memoryAvgBytes: number;
  cpuMs: number;
}

export interface BreakdownEntry {
  value: string;
  requests: number;
}

/** `GET .../metrics/breakdown`: per-kind top values over one window. */
export interface MetricsBreakdown {
  browsers: BreakdownEntry[];
  os: BreakdownEntry[];
  paths: BreakdownEntry[];
  referrers: BreakdownEntry[];
}

/** `GET .../metrics/version`: the window-query polling version. */
export interface MetricsVersion {
  version: number;
}

/** Per-status issue counts (`errors.list` result). */
export interface ErrorCounts {
  open: number;
  resolved: number;
  ignored: number;
}

/** One grouped error issue. Wire field names mirror the runner's camelCase. */
export interface ErrorIssue {
  fingerprint: string;
  kind: string;
  message: string;
  culprit: string;
  handler: string;
  source: string;
  count: number;
  firstSeenUs: number;
  lastSeenUs: number;
  firstSha?: string;
  lastSha?: string;
  status: string;
  regressed: boolean;
  statusAtUs?: number;
}

/** One issue plus its 24-hour series. */
export interface ErrorIssueView {
  fingerprint: string;
  kind: string;
  message: string;
  culprit: string;
  handler: string;
  source: string;
  count: number;
  firstSeenUs: number;
  lastSeenUs: number;
  firstSha?: string;
  lastSha?: string;
  status: string;
  regressed: boolean;
  statusAtUs?: number;
  hourly: number[];
}

/** `GET .../errors`: one status's issues with counts. */
export interface ErrorIssueList {
  issues: ErrorIssueView[];
  counts: ErrorCounts;
}

/** One stored error occurrence with parsed frames and logs. */
export interface ErrorEventView {
  tsUs: number;
  traceId: string;
  source: string;
  handler: string;
  cell: string;
  kind: string;
  message: string;
  context: string;
  frames: Array<{ file: string; line: number; column: number; function?: string }>;
  logs: string[];
  method: string;
  path: string;
  httpStatus: number;
  browser: string;
  os: string;
  sha: string;
  url: string;
  release: string;
  environment: string;
}

/** `GET .../errors/{fingerprint}`: the issue plus its recent occurrences. */
export interface ErrorIssueDetail {
  issue: ErrorIssueView;
  events: ErrorEventView[];
}

/** `PATCH .../errors/{fingerprint}` body: triage one issue. */
export interface TriageErrorBody {
  status: string;
}

/** One env row: the value travels only for non-secret (`FLAG_*` 1/0) rows. */
export interface EnvVarView {
  name: string;
  value: string;
  secret: boolean;
  updatedAt: string;
}

/** `POST .../env` body: which variable to write. */
export interface SetEnvBody {
  name: string;
  value: string;
}

/** One custom domain claim. `verificationToken` rides only on `pending`
 * claims to grants that can manage domains (`instance:domains`;
 * `instance:admin` on an instance grant allows everything, so it qualifies
 * too); verified rows and readers never carry it. */
export interface SettingsDomain {
  hostname: string;
  status: string;
  verifiedAt?: string | null;
  /** Present only on `pending` claims for domain managers: the TXT value. */
  verificationToken?: string | null;
  /** The exact TXT name verification looks up (`_noite-challenge.<hostname>`). */
  challengeName: string;
  /** Configured `NOITE_CF_FALLBACK_HOST`; absent when unset. */
  cnameTarget?: string | null;
}

// --- Farol data (D1 / Durable Objects / R2) ---------------------------------
//
// Every data route takes an optional `?target=` naming a
// `deployment_target` row (absent = production): each target addresses its
// own isolated storage, and a target-scoped grant may address only its own
// target. Reads need `project:data:read`; every mutation — including every
// raw query, which has no per-statement engine time limit — needs
// `project:data:write`.

/** `GET .../data/d1`: D1 database names bound in the deployed config. */
export interface D1Databases {
  databases: string[];
}

/** `GET .../data/do`: Durable Object class names bound in the deployed config. */
export interface DoClasses {
  classes: string[];
}

/** `GET .../data/r2`: R2 bucket names bound in the deployed config. */
export interface R2Buckets {
  buckets: string[];
}

/** One D1 table with its row count. */
export interface D1TableInfo {
  name: string;
  rowCount: number;
}

/** `GET .../data/d1/{database}/tables`. */
export interface D1Tables {
  databaseId: string;
  tables: D1TableInfo[];
}

/** One D1 column. `pk` is 0 when outside the key, else its 1-based slot. */
export interface D1Column {
  name: string;
  type: string;
  notNull: boolean;
  pk: number;
  defaultValue?: string | null;
}

/** One foreign key out of a D1 table. */
export interface D1ForeignKey {
  from: string;
  table: string;
  to: string;
}

/** One index on a D1 table. */
export interface D1Index {
  name: string;
  unique: boolean;
  columns: string[];
}

/** `GET .../data/d1/{database}/tables/{table}/schema`. */
export interface D1TableSchema {
  table: string;
  columns: D1Column[];
  foreignKeys: D1ForeignKey[];
  indexes: D1Index[];
  sql?: string | null;
}

/** One page of D1 rows: `columns` names the order of every row's cells. */
export interface D1Rows {
  table: string;
  columns: string[];
  rows: (string | null)[][];
  total: number;
  page: number;
  pageSize: number;
}

/** Filter ops the rows endpoint accepts (`is_null`/`not_null` ignore value). */
export type D1FilterOp =
  | "eq"
  | "neq"
  | "lt"
  | "lte"
  | "gt"
  | "gte"
  | "like"
  | "is_null"
  | "not_null";

/** One column predicate on `POST .../tables/{table}/rows`. */
export interface D1Filter {
  column: string;
  op: D1FilterOp;
  value?: string;
}

/** Sort order on `POST .../tables/{table}/rows`. */
export interface D1Sort {
  column: string;
  desc?: boolean;
}

/** `POST .../data/d1/{database}/tables/{table}/rows` body. */
export interface D1RowsBody {
  page?: number;
  pageSize?: number;
  sort?: D1Sort | null;
  filters?: D1Filter[];
  search?: string;
}

/** Curated write op: `insert`, `update`, or `delete`. */
export type D1WriteOp = "insert" | "update" | "delete";

/** `POST .../data/d1/{database}/write` body (`null` = SQL NULL). */
export interface D1WriteBody {
  op: D1WriteOp;
  table: string;
  key?: Record<string, string | null>;
  values?: Record<string, string | null>;
}

/** `POST .../data/d1/{database}/delete-rows` body: up to one page of keys. */
export interface D1DeleteRowsBody {
  table: string;
  keys: Record<string, string | null>[];
}

/** `POST .../data/d1/{database}/query` body: one SQL statement. */
export interface D1QueryBody {
  sql: string;
  maxRows?: number | null;
}

/** One raw statement's capped rows. `truncated` means the cap cut the tail. */
export interface RawQueryResult {
  columns: string[];
  rows: (string | null)[][];
  truncated: boolean;
}

/** One curated D1 write or R2 delete-many outcome. */
export interface MutationResult {
  ok: boolean;
  deleted: number;
}

/** One Durable Object instance: `preview` is the app's own `?read=1` JSON. */
export interface DoInstance {
  id: string;
  scope: string;
  preview?: string | null;
}

/** `GET .../data/do/{class}`: read-only inspection, capped before probing. */
export interface DoInspect {
  className: string;
  instances: DoInstance[];
  truncated: boolean;
}

/** One R2 folder: `prefix` is the key prefix including its trailing `/`. */
export interface R2Folder {
  name: string;
  prefix: string;
}

/** One R2 object row. */
export interface R2Object {
  key: string;
  name: string;
  size: number;
  lastModified: string;
  contentType?: string | null;
  etag?: string | null;
}

/** `GET .../data/r2/{bucket}`: one folder page (`nextCursor` ends the pages). */
export interface R2Preview {
  appId: string;
  appSlug: string;
  bucket: string;
  prefix: string;
  folders: R2Folder[];
  objects: R2Object[];
  nextCursor?: string | null;
}

/** `GET .../data/r2/{bucket}/object`: bounded text preview of one object. */
export interface R2File {
  key: string;
  size: number;
  truncated: boolean;
  contentType?: string | null;
  /** UTF-8 body up to the preview cap; `null` for binary objects. */
  text?: string | null;
}

/** `POST .../data/r2/{bucket}/delete` body: up to 100 keys in one call. */
export interface R2DeleteManyBody {
  keys: string[];
}

/** `PUT .../data/r2/{bucket}/object` outcome. */
export interface UploadResult {
  ok: boolean;
  key: string;
  bytes: number;
}

/** The app's limit overrides (`null` = platform default). */
export interface SettingsLimits {
  clientRpm?: number | null;
  appRpm?: number | null;
  memoryMb?: number | null;
  cpuMaxPercent?: number | null;
  pidsMax?: number | null;
  sleepAfterS?: number | null;
  monthlyCap?: number | null;
  indexPolicy?: string | null;
  logRetentionDays?: number | null;
  backupsKeep?: number | null;
}

/** `GET .../settings`: safe identity fields plus domains and limits. */
export interface ProjectSettings {
  project: Project;
  domains: SettingsDomain[];
  limits: SettingsLimits;
}

/** `PATCH .../settings` body: every field optional, only present fields apply. */
export interface PatchSettingsBody {
  desiredState?: string;
  clientRpm?: number | null;
  appRpm?: number | null;
  memoryMb?: number | null;
  cpuMaxPercent?: number | null;
  pidsMax?: number | null;
  sleepAfterS?: number | null;
  monthlyCap?: number | null;
  indexPolicy?: string | null;
  logRetentionDays?: number | null;
  backupsKeep?: number | null;
}

/** `POST .../domains` body: which hostname to claim. */
export interface AddDomainBody {
  hostname: string;
}

/** `POST .../domains/verify` body: which claim to prove. */
export interface VerifyDomainBody {
  hostname: string;
}
/** `PUT .../limits` body: per-app overrides, `null` clears to default. */
export interface PutLimitsBody {
  clientRpm?: number | null;
  appRpm?: number | null;
  memoryMb?: number | null;
  cpuMaxPercent?: number | null;
  pidsMax?: number | null;
  sleepAfterS?: number | null;
  monthlyCap?: number | null;
  indexPolicy?: string | null;
  logRetentionDays?: number | null;
  backupsKeep?: number | null;
}
