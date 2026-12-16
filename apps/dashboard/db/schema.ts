// Console database schema (Drizzle, generated migrations under db/migrations).
// Better Auth's user/session/account/verification/passkey tables are emitted
// by Void alongside these tables when `void db generate` runs.
import { index, integer, sqliteTable, text } from "void/schema-d1";

/** Small key/value facts that must be claimable atomically across isolates. */
export const consoleMeta = sqliteTable("console_meta", {
  key: text("key").primaryKey(),
  value: text("value").notNull(),
});

/** One connected (or future managed) Noite instance owned by a console user. */
export const instance = sqliteTable(
  "instance",
  {
    id: text("id").primaryKey(),
    ownerUserId: text("owner_user_id").notNull(),
    /** connected | managed */
    kind: text("kind").notNull().default("connected"),
    displayName: text("display_name").notNull(),
    apiOrigin: text("api_origin").notNull(),
    issuer: text("issuer").notNull(),
    authorizationEndpoint: text("authorization_endpoint").notNull(),
    tokenEndpoint: text("token_endpoint").notNull(),
    revocationEndpoint: text("revocation_endpoint").notNull(),
    /** Public OAuth client id used for token exchange and refresh. */
    clientId: text("client_id").notNull(),
    /** Space-joined granted scope set returned by the runner. */
    scope: text("scope").notNull().default(""),
    /** ok | needs_reconnect | unreachable */
    status: text("status").notNull().default("ok"),
    statusMessage: text("status_message"),
    /** AES-GCM blobs (`v1.<iv>.<ciphertext>`), AAD = instance id. */
    accessTokenEnc: text("access_token_enc"),
    accessExpiresAt: integer("access_expires_at"),
    refreshTokenEnc: text("refresh_token_enc"),
    /** D1 compare-and-swap lease so only one isolate rotates a refresh token. */
    refreshLeaseUntil: integer("refresh_lease_until"),
    refreshLeaseOwner: text("refresh_lease_owner"),
    createdAt: integer("created_at").notNull(),
    updatedAt: integer("updated_at").notNull(),
    lastUsedAt: integer("last_used_at"),
  },
  (table) => [
    index("instance_owner_idx").on(table.ownerUserId),
    index("instance_last_used_idx").on(table.lastUsedAt),
  ],
);

/** Server-side OAuth authorize round-trip (never sent to the browser). */
export const oauthPending = sqliteTable(
  "oauth_pending",
  {
    state: text("state").primaryKey(),
    ownerUserId: text("owner_user_id").notNull(),
    /** Existing instance id when reconnecting; null for a new connection. */
    instanceId: text("instance_id"),
    apiOrigin: text("api_origin").notNull(),
    issuer: text("issuer").notNull(),
    authorizationEndpoint: text("authorization_endpoint").notNull(),
    tokenEndpoint: text("token_endpoint").notNull(),
    revocationEndpoint: text("revocation_endpoint").notNull(),
    displayName: text("display_name").notNull(),
    kind: text("kind").notNull().default("connected"),
    /** Browser-binding nonce, mirrored in an HttpOnly cookie. */
    nonce: text("nonce").notNull(),
    codeVerifier: text("code_verifier").notNull(),
    redirectUri: text("redirect_uri").notNull(),
    clientId: text("client_id").notNull(),
    scope: text("scope").notNull(),
    createdAt: integer("created_at").notNull(),
    expiresAt: integer("expires_at").notNull(),
  },
  (table) => [index("oauth_pending_expires_idx").on(table.expiresAt)],
);

/** Console-account invitation; only the SHA-256 token hash is stored. */
export const consoleInvitation = sqliteTable(
  "console_invitation",
  {
    id: text("id").primaryKey(),
    email: text("email").notNull(),
    /** admin | member */
    role: text("role").notNull().default("member"),
    tokenHash: text("token_hash").notNull(),
    invitedByUserId: text("invited_by_user_id").notNull(),
    createdAt: integer("created_at").notNull(),
    expiresAt: integer("expires_at").notNull(),
    acceptedAt: integer("accepted_at"),
  },
  (table) => [
    index("console_invitation_email_idx").on(table.email),
    index("console_invitation_token_hash_idx").on(table.tokenHash),
    index("console_invitation_expires_idx").on(table.expiresAt),
  ],
);
