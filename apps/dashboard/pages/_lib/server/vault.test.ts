// Token vault: AES-GCM round trip, AAD (instance id) binding, and malformed
// key/blob refusals.

import { describe, expect, test } from "vite-plus/test";

import { decryptToken, encryptToken, importVaultKey, VaultError } from "./vault.ts";

const KEY_BYTES = new Uint8Array(32).fill(7);
const KEY_B64 = btoa(String.fromCharCode(...KEY_BYTES));

describe("token vault", () => {
  test("encrypts and decrypts with the instance id as AAD", async () => {
    const key = await importVaultKey(KEY_B64);
    const first = await encryptToken(key, "nt_secret_access", "inst-1");
    const second = await encryptToken(key, "nt_secret_access", "inst-1");
    expect(first).not.toBe(second);
    expect(first.startsWith("v1.")).toBe(true);
    expect(first).not.toContain("nt_secret_access");
    await expect(decryptToken(key, first, "inst-1")).resolves.toBe("nt_secret_access");
    await expect(decryptToken(key, second, "inst-1")).resolves.toBe("nt_secret_access");
  });

  test("an AAD mismatch refuses decryption", async () => {
    const key = await importVaultKey(KEY_B64);
    const blob = await encryptToken(key, "rt_secret_refresh", "inst-1");
    await expect(decryptToken(key, blob, "inst-2")).rejects.toBeInstanceOf(VaultError);
  });

  test("a tampered ciphertext or wrong key refuses decryption", async () => {
    const key = await importVaultKey(KEY_B64);
    const blob = await encryptToken(key, "rt_secret_refresh", "inst-1");
    const [version, iv, ciphertext] = blob.split(".");
    expect(version).toBe("v1");
    const flipped = `${ciphertext?.slice(0, -2)}${ciphertext?.endsWith("AA") ? "AB" : "AA"}`;
    await expect(decryptToken(key, `${version}.${iv}.${flipped}`, "inst-1")).rejects.toBeInstanceOf(
      VaultError,
    );

    const otherKey = await importVaultKey(btoa(String.fromCharCode(...new Uint8Array(32).fill(9))));
    await expect(decryptToken(otherKey, blob, "inst-1")).rejects.toBeInstanceOf(VaultError);
  });

  test("rejects keys that do not decode to exactly 32 bytes", async () => {
    await expect(importVaultKey(btoa("too-short"))).rejects.toBeInstanceOf(VaultError);
    await expect(importVaultKey("not base64 %%%")).rejects.toBeInstanceOf(VaultError);
  });

  test("rejects malformed blobs", async () => {
    const key = await importVaultKey(KEY_B64);
    await expect(decryptToken(key, "not-a-blob", "inst-1")).rejects.toBeInstanceOf(VaultError);
    await expect(decryptToken(key, "v2.a.b", "inst-1")).rejects.toBeInstanceOf(VaultError);
    await expect(decryptToken(key, "v1.short.short", "inst-1")).rejects.toBeInstanceOf(VaultError);
  });
});
