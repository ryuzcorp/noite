// Token vault: AES-GCM round trip, field-specific AAD
// (`<instanceId>:access` / `<instanceId>:refresh`), legacy instance-id AAD
// fallback, and malformed key/blob refusals.

import { describe, expect, test } from "vite-plus/test";

import { decryptToken, encryptToken, importVaultKey, VaultError } from "./vault.ts";

const KEY_BYTES = new Uint8Array(32).fill(7);
const KEY_B64 = btoa(String.fromCharCode(...KEY_BYTES));

function encodeBase64Url(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

async function legacyEncrypt(
  key: CryptoKey,
  plaintext: string,
  instanceId: string,
): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv, additionalData: new TextEncoder().encode(instanceId) },
    key,
    new TextEncoder().encode(plaintext),
  );
  return `v1.${encodeBase64Url(iv)}.${encodeBase64Url(new Uint8Array(ciphertext))}`;
}

describe("token vault", () => {
  test("encrypts and decrypts with the instance id and field as AAD", async () => {
    const key = await importVaultKey(KEY_B64);
    const first = await encryptToken(key, "nt_secret_access", "inst-1", "access");
    const second = await encryptToken(key, "nt_secret_access", "inst-1", "access");
    expect(first).not.toBe(second);
    expect(first.startsWith("v1.")).toBe(true);
    expect(first).not.toContain("nt_secret_access");
    await expect(decryptToken(key, first, "inst-1", "access")).resolves.toBe("nt_secret_access");
    await expect(decryptToken(key, second, "inst-1", "access")).resolves.toBe("nt_secret_access");
  });

  test("an access blob cannot be decrypted as a refresh blob and vice versa", async () => {
    const key = await importVaultKey(KEY_B64);
    const access = await encryptToken(key, "nt_access", "inst-1", "access");
    const refresh = await encryptToken(key, "rt_refresh", "inst-1", "refresh");
    await expect(decryptToken(key, access, "inst-1", "refresh")).rejects.toBeInstanceOf(VaultError);
    await expect(decryptToken(key, refresh, "inst-1", "access")).rejects.toBeInstanceOf(VaultError);
  });

  test("legacy instance-id-only blobs still decrypt and re-encrypt with the field AAD", async () => {
    const key = await importVaultKey(KEY_B64);
    const legacy = await legacyEncrypt(key, "rt_legacy", "inst-1");
    await expect(decryptToken(key, legacy, "inst-1", "refresh")).resolves.toBe("rt_legacy");
    const migrated = await encryptToken(key, "rt_legacy", "inst-1", "refresh");
    await expect(decryptToken(key, migrated, "inst-1", "refresh")).resolves.toBe("rt_legacy");
    await expect(decryptToken(key, migrated, "inst-1", "access")).rejects.toBeInstanceOf(
      VaultError,
    );
  });

  test("an AAD mismatch refuses decryption", async () => {
    const key = await importVaultKey(KEY_B64);
    const blob = await encryptToken(key, "rt_secret_refresh", "inst-1", "refresh");
    await expect(decryptToken(key, blob, "inst-2", "refresh")).rejects.toBeInstanceOf(VaultError);
  });

  test("a tampered ciphertext or wrong key refuses decryption", async () => {
    const key = await importVaultKey(KEY_B64);
    const blob = await encryptToken(key, "rt_secret_refresh", "inst-1", "refresh");
    const [version, iv, ciphertext] = blob.split(".");
    expect(version).toBe("v1");
    const flipped = `${ciphertext?.slice(0, -2)}${ciphertext?.endsWith("AA") ? "AB" : "AA"}`;
    await expect(
      decryptToken(key, `${version}.${iv}.${flipped}`, "inst-1", "refresh"),
    ).rejects.toBeInstanceOf(VaultError);

    const otherKey = await importVaultKey(btoa(String.fromCharCode(...new Uint8Array(32).fill(9))));
    await expect(decryptToken(otherKey, blob, "inst-1", "refresh")).rejects.toBeInstanceOf(
      VaultError,
    );
  });

  test("rejects keys that do not decode to exactly 32 bytes", async () => {
    await expect(importVaultKey(btoa("too-short"))).rejects.toBeInstanceOf(VaultError);
    await expect(importVaultKey("not base64 %%%")).rejects.toBeInstanceOf(VaultError);
  });

  test("rejects malformed blobs", async () => {
    const key = await importVaultKey(KEY_B64);
    await expect(decryptToken(key, "not-a-blob", "inst-1", "access")).rejects.toBeInstanceOf(
      VaultError,
    );
    await expect(decryptToken(key, "v2.a.b", "inst-1", "access")).rejects.toBeInstanceOf(
      VaultError,
    );
    await expect(decryptToken(key, "v1.short.short", "inst-1", "access")).rejects.toBeInstanceOf(
      VaultError,
    );
  });
});
