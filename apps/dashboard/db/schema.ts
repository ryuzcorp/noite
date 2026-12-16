// Console database schema (Drizzle, generated migrations under db/migrations).
// The console has no accounts of its own: a console user is created from the
// Noite instance identity that signed in, and one instance row is the durable
// connection to that instance.
import { index, integer, sqliteTable, text, uniqueIndex } from "void/schema-d1";

/** One console person, named by the instance identity they first signed in with. */
export const consoleUser = sqliteTable("console_user", {
  id: text("id").primaryKey(),
  displayName: text("display_name").notNull(),
  email: text("email"),
  createdAt: integer("created_at").notNull(),
  lastSeenAt: integer("last_seen_at").notNull(),
});

/** Browser sessions: only the SHA-256 hash of the cookie value is stored. */
export const consoleSession = sqliteTable(
  "console_session",
  {
    id: text("id").primaryKey(),
    tokenHash: text("token_hash").notNull().unique(),
    userId: text("user_id")
      .notNull()
      .references(() => consoleUser.id, { onDelete: "cascade" }),
    createdAt: integer("created_at").notNull(),
    freshAuthAt: integer("fresh_auth_at").notNull(),
    /** Instance whose passkey assertion produced `freshAuthAt`. */
    freshAuthInstanceId: text("fresh_auth_instance_id"),
    lastSeenAt: integer("last_seen_at").notNull(),
    expiresAt: integer("expires_at").notNull(),
  },
  (table) => [
    index("console_session_user_idx").on(table.userId),
    index("console_session_expires_idx").on(table.expiresAt),
  ],
);

/** One connected (or future managed) Noite instance owned by a console user. */
export const instance = sqliteTable(
  "instance",
  {
    id: text("id").primaryKey(),
    ownerUserId: text("owner_user_id")
      .notNull()
      .references(() => consoleUser.id, { onDelete: "cascade" }),
    /** Operator principal on the instance that this connection authenticated. */
    principalId: text("principal_id").notNull(),
    /** 1 when this instance may create a console session (sign in). */
    signinEnabled: integer("signin_enabled").notNull().default(0),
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
    uniqueIndex("instance_origin_principal_idx").on(table.apiOrigin, table.principalId),
  ],
);

/** Server-side OAuth authorize round-trip (never sent to the browser). */
export const oauthPending = sqliteTable(
  "oauth_pending",
  {
    state: text("state").primaryKey(),
    /** Null for `signin`: that flow starts signed out. */
    ownerUserId: text("owner_user_id").references(() => consoleUser.id, {
      onDelete: "cascade",
    }),
    /** signin | connect | reconnect | stepup */
    mode: text("mode").notNull().default("connect"),
    /** Same-origin path to return to after the callback. */
    returnTo: text("return_to"),
    /** Existing instance id when reconnecting or stepping up. */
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
