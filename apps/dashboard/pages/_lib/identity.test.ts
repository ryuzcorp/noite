import { expect, test } from "vite-plus/test";

import {
  buildNoiteIdEnvSnippet,
  clientAllowedLabel,
  clientTypeLabel,
  formatRedirectUris,
  groupNames,
  groupNamesById,
  NOITE_ID_AUTH_SNIPPET,
  NOITE_ID_CALLBACK_PATH,
  parseRedirectUris,
  type IdentityGroup,
} from "./identity.ts";

const groups: IdentityGroup[] = [
  { id: "g1", name: "Staff", memberCount: 2, createdAt: "2026-12-01T10:00:00Z" },
  { id: "g2", name: "Admins", memberCount: 1, createdAt: "2026-12-01T11:00:00Z" },
];

test("env snippet replaces the issuer and includes the secret only for confidential clients", () => {
  expect(
    buildNoiteIdEnvSnippet({
      clientId: "client-1",
      clientSecret: "secret-1",
      issuer: "https://id.example.com",
    }),
  ).toBe(
    [
      "NOITE_ID_CLIENT_ID=client-1",
      "NOITE_ID_CLIENT_SECRET=secret-1",
      "NOITE_ID_ISSUER=https://id.example.com",
    ].join("\n"),
  );
  expect(
    buildNoiteIdEnvSnippet({
      clientId: "client-2",
      clientSecret: null,
      issuer: "https://id.example.com",
    }),
  ).toBe(["NOITE_ID_CLIENT_ID=client-2", "NOITE_ID_ISSUER=https://id.example.com"].join("\n"));
});

test("auth snippet is the Noite ID genericOAuth config", () => {
  expect(NOITE_ID_CALLBACK_PATH).toBe("/api/auth/oauth2/callback/noite-id");
  expect(NOITE_ID_AUTH_SNIPPET).toContain('import { defineAuth } from "void/auth";');
  expect(NOITE_ID_AUTH_SNIPPET).toContain('import { genericOAuth } from "better-auth/plugins";');
  expect(NOITE_ID_AUTH_SNIPPET).toContain('providerId: "noite-id"');
  expect(NOITE_ID_AUTH_SNIPPET).toContain("env.NOITE_ID_ISSUER");
  expect(NOITE_ID_AUTH_SNIPPET).not.toContain("redirectURI");
  expect(NOITE_ID_AUTH_SNIPPET).not.toContain("APP_URL");
  expect(NOITE_ID_AUTH_SNIPPET).toContain('scopes: ["openid", "profile", "email", "groups"]');
});

test("redirect URI textarea parsing trims blank lines and joins back", () => {
  expect(parseRedirectUris(" https://a.example/cb\n\nhttps://b.example/cb \n")).toEqual([
    "https://a.example/cb",
    "https://b.example/cb",
  ]);
  expect(parseRedirectUris("  \n")).toEqual([]);
  expect(formatRedirectUris(["https://a.example/cb", "https://b.example/cb"])).toBe(
    "https://a.example/cb\nhttps://b.example/cb",
  );
});

test("client labels cover type and allowed groups", () => {
  expect(clientTypeLabel(false)).toBe("Confidential");
  expect(clientTypeLabel(true)).toBe("Public");
  const names = groupNamesById(groups);
  expect(clientAllowedLabel({ openToAll: true, allowedGroups: [] }, names)).toBe("Everyone");
  expect(clientAllowedLabel({ openToAll: false, allowedGroups: [] }, names)).toBe("Nobody yet");
  expect(clientAllowedLabel({ openToAll: false, allowedGroups: ["g1", "g2"] }, names)).toBe(
    "Staff, Admins",
  );
  expect(clientAllowedLabel({ openToAll: false, allowedGroups: ["missing"] }, names)).toBe(
    "missing",
  );
  expect(groupNames(["g2", "g1"], names)).toBe("Admins, Staff");
});
