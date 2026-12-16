// Server-side AES-GCM vault: refresh and access tokens are encrypted with
// WebCrypto before they touch D1. The key is CONSOLE_VAULT_KEY (base64 of
// exactly 32 bytes) and every blob is bound to its instance id and field
// (`<instanceId>:access` or `<instanceId>:refresh`) through the GCM additional
// authenticated data (AAD), so a ciphertext copied to another instance row or
// swapped between fields fails to decrypt. Legacy blobs bound only to the
// instance id still decrypt and are re-encrypted on the next write.

const VERSION = "v1";
const IV_BYTES = 12;
const KEY_BYTES = 32;

export class VaultError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "VaultError";
  }
}

function decodeBase64(value: string): Uint8Array<ArrayBuffer> {
  const normalized = value.trim().replaceAll("-", "+").replaceAll("_", "/");
  const padded = normalized.padEnd(Math.ceil(normalized.length / 4) * 4, "=");
  let binary: string;
  try {
    binary = atob(padded);
  } catch {
    throw new VaultError("Invalid base64 value.");
  }
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) {
    bytes[index] = binary.charCodeAt(index);
  }
  return bytes;
}

function encodeBase64Url(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

function decodeBase64Url(value: string): Uint8Array<ArrayBuffer> {
  return decodeBase64(value);
}

/** Import the base64-encoded 32-byte vault key for AES-GCM. */
export async function importVaultKey(base64Key: string): Promise<CryptoKey> {
  const raw = decodeBase64(base64Key);
  if (raw.length !== KEY_BYTES) {
    throw new VaultError("CONSOLE_VAULT_KEY must decode to exactly 32 bytes.");
  }
  return crypto.subtle.importKey("raw", raw, { name: "AES-GCM" }, false, ["encrypt", "decrypt"]);
}

export type TokenField = "access" | "refresh";

async function decryptWithAad(
  key: CryptoKey,
  iv: Uint8Array<ArrayBuffer>,
  ciphertext: Uint8Array<ArrayBuffer>,
  aad: string,
): Promise<string> {
  const plaintext = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv, additionalData: new TextEncoder().encode(aad) },
    key,
    ciphertext,
  );
  return new TextDecoder().decode(plaintext);
}

export async function encryptToken(
  key: CryptoKey,
  plaintext: string,
  instanceId: string,
  field: TokenField,
): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(IV_BYTES));
  const ciphertext = await crypto.subtle.encrypt(
    {
      name: "AES-GCM",
      iv,
      additionalData: new TextEncoder().encode(`${instanceId}:${field}`),
    },
    key,
    new TextEncoder().encode(plaintext),
  );
  return `${VERSION}.${encodeBase64Url(iv)}.${encodeBase64Url(new Uint8Array(ciphertext))}`;
}

export async function decryptToken(
  key: CryptoKey,
  blob: string,
  instanceId: string,
  field: TokenField,
): Promise<string> {
  const parts = blob.split(".");
  if (parts.length !== 3 || parts[0] !== VERSION) {
    throw new VaultError("Unsupported token blob.");
  }
  const iv = decodeBase64Url(parts[1] ?? "");
  const ciphertext = decodeBase64Url(parts[2] ?? "");
  if (iv.length !== IV_BYTES || ciphertext.length === 0) {
    throw new VaultError("Malformed token blob.");
  }
  try {
    return await decryptWithAad(key, iv, ciphertext, `${instanceId}:${field}`);
  } catch {
    try {
      // Legacy rows bound only to the instance id.
      return await decryptWithAad(key, iv, ciphertext, instanceId);
    } catch {
      throw new VaultError("Token decryption failed.");
    }
  }
}

/** Generate a fresh base64url value (state, PKCE verifier). */
export function randomBase64Url(byteLength: number): string {
  return encodeBase64Url(crypto.getRandomValues(new Uint8Array(byteLength)));
}

/** S256 code challenge for a PKCE verifier. */
export async function s256CodeChallenge(verifier: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return encodeBase64Url(new Uint8Array(digest));
}
