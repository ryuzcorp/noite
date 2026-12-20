// Noite ID admin client (`/api/v1/identity/*`, instance:admin) and pure
// helpers for the Identity console screens (snippets, redirect URIs, labels).

import { callRunner } from "../_shared/runner/transport.ts";

export interface IdentityUser {
  id: string;
  email: string;
  emailVerified: boolean;
  username: string;
  name: string;
  disabled: boolean;
  groupIds: string[];
  passkeyCount: number;
  createdAt: string;
  updatedAt: string;
}

export interface IdentityGroup {
  id: string;
  name: string;
  memberCount: number;
  createdAt: string;
}

export interface IdentityGroupMembers {
  groupId: string;
  userIds: string[];
}

export interface IdentityClient {
  id: string;
  name: string;
  public: boolean;
  redirectUris: string[];
  postLogoutRedirectUris: string[];
  allowedGroups: string[];
  openToAll: boolean;
  createdAt: string;
  updatedAt: string;
  secret?: string;
}

export interface CreateIdentityClientBody {
  name: string;
  public: boolean;
  redirectUris: string[];
  postLogoutRedirectUris: string[];
  allowedGroups: string[];
  openToAll: boolean;
}

export interface UpdateIdentityClientBody {
  name?: string;
  redirectUris?: string[];
  postLogoutRedirectUris?: string[];
  allowedGroups?: string[];
  openToAll?: boolean;
}

export interface IdentitySecretView {
  id: string;
  secret: string;
}

export interface IdentityInvitation {
  id: string;
  email: string;
  name: string;
  groups: string[];
  createdAt: string;
  expiresAt: string;
  consumedAt: string | null;
}

export interface CreatedIdentityInvitation {
  id: string;
  email: string;
  name: string;
  groups: string[];
  createdAt: string;
  expiresAt: string;
  token: string;
  inviteUrl: string;
}

export interface CreateIdentityInvitationBody {
  email?: string;
  name?: string;
  groups: string[];
}

export interface IdentitySignupSetting {
  open: boolean;
}

export interface IdentitySigningKey {
  kid: string;
  alg: string;
  createdAt: string;
  retiredAt: string | null;
}

export interface IdentityRotatedKey {
  kid: string;
}

interface OkView {
  ok: boolean;
}

// --- Users -------------------------------------------------------------------

export function listIdentityUsers(runnerUrl: string): Promise<IdentityUser[]> {
  return callRunner<IdentityUser[]>(runnerUrl, "/api/v1/identity/users");
}

export function disableIdentityUser(runnerUrl: string, id: string): Promise<OkView> {
  return callRunner<OkView>(runnerUrl, `/api/v1/identity/users/${encodeURIComponent(id)}/disable`, {
    method: "POST",
  });
}

export function enableIdentityUser(runnerUrl: string, id: string): Promise<OkView> {
  return callRunner<OkView>(runnerUrl, `/api/v1/identity/users/${encodeURIComponent(id)}/enable`, {
    method: "POST",
  });
}

export function deleteIdentityUser(runnerUrl: string, id: string): Promise<OkView> {
  return callRunner<OkView>(runnerUrl, `/api/v1/identity/users/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Invitations -------------------------------------------------------------

export function listIdentityInvitations(runnerUrl: string): Promise<IdentityInvitation[]> {
  return callRunner<IdentityInvitation[]>(runnerUrl, "/api/v1/identity/invitations");
}

export function createIdentityInvitation(
  runnerUrl: string,
  body: CreateIdentityInvitationBody,
): Promise<CreatedIdentityInvitation> {
  return callRunner<CreatedIdentityInvitation>(runnerUrl, "/api/v1/identity/invitations", {
    method: "POST",
    body,
  });
}

export function revokeIdentityInvitation(runnerUrl: string, id: string): Promise<OkView> {
  return callRunner<OkView>(runnerUrl, `/api/v1/identity/invitations/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Groups ------------------------------------------------------------------

export function listIdentityGroups(runnerUrl: string): Promise<IdentityGroup[]> {
  return callRunner<IdentityGroup[]>(runnerUrl, "/api/v1/identity/groups");
}

export function createIdentityGroup(runnerUrl: string, name: string): Promise<IdentityGroup> {
  return callRunner<IdentityGroup>(runnerUrl, "/api/v1/identity/groups", {
    method: "POST",
    body: { name },
  });
}

export function getIdentityGroupMembers(
  runnerUrl: string,
  id: string,
): Promise<IdentityGroupMembers> {
  return callRunner<IdentityGroupMembers>(
    runnerUrl,
    `/api/v1/identity/groups/${encodeURIComponent(id)}/members`,
  );
}

export function addIdentityGroupMember(
  runnerUrl: string,
  groupId: string,
  userId: string,
): Promise<OkView> {
  return callRunner<OkView>(
    runnerUrl,
    `/api/v1/identity/groups/${encodeURIComponent(groupId)}/members`,
    { method: "POST", body: { userId } },
  );
}

export function removeIdentityGroupMember(
  runnerUrl: string,
  groupId: string,
  userId: string,
): Promise<OkView> {
  return callRunner<OkView>(
    runnerUrl,
    `/api/v1/identity/groups/${encodeURIComponent(groupId)}/members/${encodeURIComponent(userId)}`,
    { method: "DELETE" },
  );
}

// --- OIDC clients ------------------------------------------------------------

export function listIdentityClients(runnerUrl: string): Promise<IdentityClient[]> {
  return callRunner<IdentityClient[]>(runnerUrl, "/api/v1/identity/clients");
}

export function createIdentityClient(
  runnerUrl: string,
  body: CreateIdentityClientBody,
): Promise<IdentityClient> {
  return callRunner<IdentityClient>(runnerUrl, "/api/v1/identity/clients", {
    method: "POST",
    body,
  });
}

export function updateIdentityClient(
  runnerUrl: string,
  id: string,
  body: UpdateIdentityClientBody,
): Promise<IdentityClient> {
  return callRunner<IdentityClient>(
    runnerUrl,
    `/api/v1/identity/clients/${encodeURIComponent(id)}`,
    { method: "PATCH", body },
  );
}

export function deleteIdentityClient(runnerUrl: string, id: string): Promise<OkView> {
  return callRunner<OkView>(runnerUrl, `/api/v1/identity/clients/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

export function rotateIdentityClientSecret(
  runnerUrl: string,
  id: string,
): Promise<IdentitySecretView> {
  return callRunner<IdentitySecretView>(
    runnerUrl,
    `/api/v1/identity/clients/${encodeURIComponent(id)}/rotate-secret`,
    { method: "POST" },
  );
}

// --- Settings and signing keys ----------------------------------------------

export function getIdentitySignupSetting(runnerUrl: string): Promise<IdentitySignupSetting> {
  return callRunner<IdentitySignupSetting>(runnerUrl, "/api/v1/identity/settings/signup");
}

export function setIdentitySignupSetting(
  runnerUrl: string,
  open: boolean,
): Promise<IdentitySignupSetting> {
  return callRunner<IdentitySignupSetting>(runnerUrl, "/api/v1/identity/settings/signup", {
    method: "PUT",
    body: { open },
  });
}

export function listIdentitySigningKeys(runnerUrl: string): Promise<IdentitySigningKey[]> {
  return callRunner<IdentitySigningKey[]>(runnerUrl, "/api/v1/identity/signing-keys");
}

export function rotateIdentitySigningKey(runnerUrl: string): Promise<IdentityRotatedKey> {
  return callRunner<IdentityRotatedKey>(runnerUrl, "/api/v1/identity/signing-keys/rotate", {
    method: "POST",
  });
}

// --- Pure helpers ------------------------------------------------------------

export interface NoiteIdSnippetInput {
  clientId: string;
  clientSecret?: string | null;
  issuer: string;
}

/** Env block for a Void app connected to Noite ID. Public clients omit the
 * secret line (they authenticate with PKCE). */
export function buildNoiteIdEnvSnippet(input: NoiteIdSnippetInput): string {
  const lines = [`NOITE_ID_CLIENT_ID=${input.clientId}`];
  if (
    input.clientSecret !== undefined &&
    input.clientSecret !== null &&
    input.clientSecret !== ""
  ) {
    lines.push(`NOITE_ID_CLIENT_SECRET=${input.clientSecret}`);
  }
  lines.push(`NOITE_ID_ISSUER=${input.issuer}`);
  return lines.join("\n");
}

/** Callback path Better Auth derives from the app's base URL for the
 * `noite-id` genericOAuth provider. */
export const NOITE_ID_CALLBACK_PATH = "/api/auth/callback/noite-id";

/** Better Auth `genericOAuth` config from the Noite ID docs. */
export const NOITE_ID_AUTH_SNIPPET = `// auth.ts
import { defineAuth } from "void/auth";
import { genericOAuth } from "better-auth/plugins";

export default defineAuth(({ defaults, env }) => ({
  ...defaults,
  plugins: [
    genericOAuth({
      config: [
        {
          providerId: "noite-id",
          clientId: env.NOITE_ID_CLIENT_ID,
          clientSecret: env.NOITE_ID_CLIENT_SECRET,
          discoveryUrl: \`\${env.NOITE_ID_ISSUER}/.well-known/openid-configuration\`,
          scopes: ["openid", "profile", "email", "groups"],
          pkce: true,
          mapProfileToUser: (profile) => ({
            name: profile.name,
            email: profile.email,
            username: profile.preferred_username,
            // Add \`groups: profile.groups\` only if your app's user schema
            // has a matching field.
          }),
        },
      ],
    }),
  ],
}));`;

/** Split the redirect-URI textarea into trimmed non-empty lines. */
export function parseRedirectUris(value: string): string[] {
  return value
    .split(/\r?\n/u)
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

export function formatRedirectUris(uris: readonly string[]): string {
  return uris.join("\n");
}

export function clientTypeLabel(isPublic: boolean): string {
  return isPublic ? "Public" : "Confidential";
}

export function groupNamesById(groups: readonly IdentityGroup[]): Map<string, string> {
  return new Map(groups.map((group) => [group.id, group.name]));
}

export function groupNames(ids: readonly string[], names: ReadonlyMap<string, string>): string {
  return ids.map((id) => names.get(id) ?? id).join(", ");
}

/** Allowed column for a client: "Everyone", group names, or "Nobody yet". */
export function clientAllowedLabel(
  client: Pick<IdentityClient, "openToAll" | "allowedGroups">,
  names: ReadonlyMap<string, string>,
): string {
  if (client.openToAll) {
    return "Everyone";
  }
  if (client.allowedGroups.length === 0) {
    return "Nobody yet";
  }
  return groupNames(client.allowedGroups, names);
}
