// Dev-stack-only soft authenticator: registers the first operator's Noite ID
// passkey from an `admin init` / `admin invite` link, then follows the
// Noite ID -> API operator hand-off and prints the resulting
// `__Host-noite_session=<token>` cookie header. It produces the same
// WebAuthn `none` attestation shape as the runner's test helper
// `authority::webauthn::test_support::SoftAuth` (ES256/P-256, UP|UV|AT).
import { createHash, generateKeyPairSync, randomBytes } from "node:crypto";

const [inviteUrl, apiOrigin, name = "Noite Console Dev", email = "dev@console.local"] =
  process.argv.slice(2);
if (!inviteUrl || !apiOrigin) {
  console.error("usage: dev-operator-passkey.mjs <invite-url> <api-origin> [name] [email]");
  process.exit(2);
}

const idOrigin = new URL(inviteUrl).origin;
const inviteToken = new URL(inviteUrl).hash.slice(1);
if (!inviteToken) {
  console.error("invite URL has no fragment token");
  process.exit(1);
}

const head = (major, n) => {
  if (n < 24) return Buffer.from([(major << 5) | n]);
  if (n < 256) return Buffer.from([(major << 5) | 24, n]);
  if (n < 65536) {
    const b = Buffer.alloc(3);
    b[0] = (major << 5) | 25;
    b.writeUInt16BE(n, 1);
    return b;
  }
  const b = Buffer.alloc(5);
  b[0] = (major << 5) | 26;
  b.writeUInt32BE(n, 1);
  return b;
};
const cint = (n) => (n >= 0 ? head(0, n) : head(1, -n - 1));
const cbytes = (b) => Buffer.concat([head(2, b.length), b]);
const ctext = (s) => {
  const b = Buffer.from(s, "utf8");
  return Buffer.concat([head(3, b.length), b]);
};
const cmap = (pairs) => Buffer.concat([head(5, pairs.length), ...pairs.flat()]);
const cempty = () => head(5, 0);

const setCookies = (res) => {
  if (typeof res.headers.getSetCookie === "function") return res.headers.getSetCookie();
  const raw = res.headers.get("set-cookie");
  return raw ? [raw] : [];
};

const cookies = new Map();
const cookieHeader = (url) => {
  const jar = cookies.get(url.host);
  if (!jar || jar.size === 0) return "";
  return [...jar.entries()].map(([name, value]) => `${name}=${value}`).join("; ");
};
const storeCookies = (url, res) => {
  let jar = cookies.get(url.host);
  if (!jar) {
    jar = new Map();
    cookies.set(url.host, jar);
  }
  for (const raw of setCookies(res)) {
    const [pair, ...attributes] = raw.split(";").map((part) => part.trim());
    const eq = pair.indexOf("=");
    if (eq <= 0) continue;
    const name = pair.slice(0, eq).trim();
    const value = pair.slice(eq + 1);
    const expired = attributes.some(
      (attribute) =>
        /^max-age=0$/i.test(attribute) ||
        /^expires=thu, 01 jan 1970/i.test(attribute)
    );
    if (expired) jar.delete(name);
    else jar.set(name, value);
  }
};

const postJson = async (url, body) => {
  const res = await fetch(url, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      origin: idOrigin,
      cookie: cookieHeader(new URL(url)),
    },
    body: JSON.stringify(body),
  });
  storeCookies(new URL(url), res);
  const text = await res.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = { error: text };
  }
  if (!res.ok) {
    throw new Error(`POST ${url} -> ${res.status}: ${text}`);
  }
  return json;
};

try {
  const options = await postJson(`${idOrigin}/identity/register/options`, {
    invite_token: inviteToken,
    email,
    name,
  });
  const pk = options.publicKey;
  const challenge = pk.challenge;
  const rpId = pk.rp.id;
  const { publicKey } = generateKeyPairSync("ec", { namedCurve: "prime256v1" });
  const jwk = publicKey.export({ format: "jwk" });
  const x = Buffer.from(jwk.x, "base64url");
  const y = Buffer.from(jwk.y, "base64url");
  const credId = randomBytes(32);
  const coseKey = cmap([
    [cint(1), cint(2)],
    [cint(3), cint(-7)],
    [cint(-1), cint(1)],
    [cint(-2), cbytes(x)],
    [cint(-3), cbytes(y)],
  ]);
  const rpIdHash = createHash("sha256").update(rpId).digest();
  const aaguid = Buffer.from("noite-testaaguid", "ascii");
  const counter = Buffer.alloc(4);
  const credLen = Buffer.alloc(2);
  credLen.writeUInt16BE(credId.length, 0);
  const authData = Buffer.concat([
    rpIdHash,
    Buffer.from([0x45]),
    counter,
    aaguid,
    credLen,
    credId,
    coseKey,
  ]);
  const clientData = Buffer.from(
    JSON.stringify({ type: "webauthn.create", challenge, origin: idOrigin }),
    "utf8"
  );
  const attestation = cmap([
    [ctext("fmt"), ctext("none")],
    [ctext("authData"), cbytes(authData)],
    [ctext("attStmt"), cempty()],
  ]);
  const completed = await postJson(`${idOrigin}/identity/register/complete`, {
    challenge_id: options.challenge_id,
    invite_token: inviteToken,
    email,
    name,
    username: "",
    credential: {
      id: credId.toString("base64url"),
      type: "public-key",
      response: {
        clientDataJSON: clientData.toString("base64url"),
        attestationObject: attestation.toString("base64url"),
        transports: ["internal"],
      },
    },
  });

  let next = completed.continue_url || `${apiOrigin}/auth/account`;
  for (let hop = 0; hop < 12; hop += 1) {
    const url = new URL(next, idOrigin);
    const res = await fetch(url, {
      redirect: "manual",
      headers: cookieHeader(url) ? { cookie: cookieHeader(url) } : {},
    });
    storeCookies(url, res);
    if (res.status >= 300 && res.status < 400) {
      const location = res.headers.get("location");
      if (!location) throw new Error(`HTTP ${res.status} with no Location from ${url}`);
      next = new URL(location, url).href;
      continue;
    }
    const text = await res.text();
    if (res.status !== 200) {
      throw new Error(`hand-off ended at ${res.status} ${url}: ${text.slice(0, 200)}`);
    }
    const apiHost = new URL(apiOrigin).host;
    const token = cookies.get(apiHost)?.get("__Host-noite_session");
    if (!token) {
      throw new Error(`hand-off landed on ${apiOrigin} without __Host-noite_session`);
    }
    process.stdout.write(`__Host-noite_session=${token}`);
    process.exit(0);
  }
  throw new Error("hand-off redirect chain did not terminate");
} catch (error) {
  console.error(String(error instanceof Error ? error.message : error));
  process.exit(1);
}
