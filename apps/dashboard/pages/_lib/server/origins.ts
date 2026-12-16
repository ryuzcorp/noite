// Instance origin validation and SSRF fencing. In production the console
// resolves the target hostname and refuses private, loopback, link-local,
// multicast and otherwise reserved addresses; local development keeps
// loopback (the Farol dev setup) working.

import { ConsoleError } from "./errors.ts";
import { fetchNoRedirect } from "./http.ts";

const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "::1", "[::1]"]);

export function isLoopbackHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return LOOPBACK_HOSTS.has(host) || host.endsWith(".localhost");
}

export function isLoopbackOrigin(origin: string): boolean {
  try {
    const url = new URL(origin);
    if (url.protocol === "http:") {
      return isLoopbackHost(url.hostname);
    }
    if (url.protocol === "https:") {
      return isLoopbackHost(url.hostname);
    }
    return false;
  } catch {
    return false;
  }
}

export interface NormalizeOriginOptions {
  /** Allow loopback http/https targets (local development only). */
  allowLoopback: boolean;
}

/** Normalize user input to a canonical origin; rejects credentials, paths,
 * queries, fragments, and non-https except loopback in development. */
export function normalizeInstanceOrigin(raw: string, options: NormalizeOriginOptions): string {
  let url: URL;
  try {
    url = new URL(raw.trim());
  } catch {
    throw new ConsoleError(400, "invalid_instance_url", "Enter a valid instance URL.");
  }
  if (url.username !== "" || url.password !== "") {
    throw new ConsoleError(
      400,
      "invalid_instance_url",
      "Instance URL must not contain credentials.",
    );
  }
  if (url.search !== "" || url.hash !== "") {
    throw new ConsoleError(
      400,
      "invalid_instance_url",
      "Instance URL must not contain a query or fragment.",
    );
  }
  if (url.pathname !== "/") {
    throw new ConsoleError(
      400,
      "invalid_instance_url",
      "Enter the instance origin only, without a path.",
    );
  }
  const loopback = isLoopbackHost(url.hostname);
  if (url.protocol === "https:") {
    if (loopback && !options.allowLoopback) {
      throw new ConsoleError(
        400,
        "invalid_instance_url",
        "Instance URL must be a public https origin.",
      );
    }
    return url.origin;
  }
  if (url.protocol === "http:" && loopback && options.allowLoopback) {
    return url.origin;
  }
  throw new ConsoleError(
    400,
    "invalid_instance_url",
    "Instance URL must be https (plain http is loopback-only in development).",
  );
}

function parseIpv4(address: string): number[] | null {
  const parts = address.split(".");
  if (parts.length !== 4) {
    return null;
  }
  const octets: number[] = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/u.test(part)) {
      return null;
    }
    const value = Number(part);
    if (value > 255) {
      return null;
    }
    octets.push(value);
  }
  return octets;
}

function isPrivateIpv4(octets: readonly number[]): boolean {
  const [a = 0, b = 0, c = 0, d = 0] = octets;
  if (a === 0 || a === 10 || a === 127) {
    return true;
  }
  if (a === 100 && b >= 64 && b <= 127) {
    return true; // carrier-grade NAT
  }
  if (a === 169 && b === 254) {
    return true; // link-local / cloud metadata
  }
  if (a === 172 && b >= 16 && b <= 31) {
    return true;
  }
  if (a === 192 && b === 168) {
    return true;
  }
  if (a === 192 && b === 0 && (c === 0 || c === 2)) {
    return true;
  }
  if (a === 192 && b === 88 && c === 99) {
    return true;
  }
  if (a === 198 && (b === 18 || b === 19)) {
    return true;
  }
  if (a === 198 && b === 51 && c === 100) {
    return true;
  }
  if (a === 203 && b === 0 && c === 113) {
    return true;
  }
  if (a >= 224) {
    return true;
  }
  return (
    (a === 0 && b === 0 && c === 0 && d === 0) || (a === 255 && b === 255 && c === 255 && d === 255)
  );
}

function parseIpv6Words(address: string): number[] | null {
  let input = address.toLowerCase();
  if (input.startsWith("[") && input.endsWith("]")) {
    input = input.slice(1, -1);
  }
  const zoneIndex = input.indexOf("%");
  if (zoneIndex !== -1) {
    input = input.slice(0, zoneIndex);
  }
  if (input === "") {
    return null;
  }
  let tailWords: number[] = [];
  const embeddedV4 = input.match(/(\d+\.\d+\.\d+\.\d+)$/u);
  if (embeddedV4 !== null) {
    const octets = parseIpv4(embeddedV4[1] ?? "");
    if (octets === null) {
      return null;
    }
    const [a = 0, b = 0, c = 0, d = 0] = octets;
    tailWords = [(a << 8) | b, (c << 8) | d];
    input = input.slice(0, -embeddedV4[1].length);
    if (input.endsWith(":")) {
      input = input.slice(0, -1);
    }
  }
  const doubleColon = input.indexOf("::");
  let groups: string[];
  if (doubleColon !== -1) {
    if (input.indexOf("::", doubleColon + 2) !== -1) {
      return null;
    }
    const head = input.slice(0, doubleColon);
    const tail = input.slice(doubleColon + 2);
    const headGroups = head === "" ? [] : head.split(":");
    const tailGroups = tail === "" ? [] : tail.split(":");
    const total = 8 - tailWords.length;
    const missing = total - headGroups.length - tailGroups.length;
    if (missing < 1) {
      return null;
    }
    groups = [...headGroups, ...Array.from({ length: missing }, () => "0"), ...tailGroups];
  } else {
    groups = input === "" ? [] : input.split(":");
    if (groups.length + tailWords.length !== 8) {
      return null;
    }
  }
  const words: number[] = [];
  for (const group of groups) {
    if (!/^[0-9a-f]{1,4}$/u.test(group)) {
      return null;
    }
    words.push(Number.parseInt(group, 16));
  }
  words.push(...tailWords);
  return words.length === 8 ? words : null;
}

function isPrivateIpv6(words: readonly number[]): boolean {
  const [w0 = 0, w1 = 0, w2 = 0, w3 = 0, w4 = 0, w5 = 0, w6 = 0, w7 = 0] = words;
  // Unspecified, loopback, IPv4-compatible/mapped, NAT64, discard-only.
  if (w0 === 0 && w1 === 0 && w2 === 0 && w3 === 0 && w4 === 0 && w5 === 0) {
    if (w6 === 0 && (w7 === 0 || w7 === 1)) {
      return true;
    }
    if (w6 === 0xffff) {
      return isPrivateIpv4([(w7 >> 8) & 0xff, w7 & 0xff, 0, 0]);
    }
    return true;
  }
  if (w0 === 0x64 && w1 === 0xff9b) {
    return true; // NAT64
  }
  if (w0 === 0x100 && w1 === 0 && w2 === 0 && w3 === 0) {
    return true; // discard
  }
  if ((w0 & 0xfe00) === 0xfc00) {
    return true; // unique local fc00::/7
  }
  if ((w0 & 0xffc0) === 0xfe80) {
    return true; // link-local fe80::/10
  }
  if ((w0 & 0xffc0) === 0xfec0) {
    return true; // deprecated site-local
  }
  if ((w0 & 0xff00) === 0xff00) {
    return true; // multicast
  }
  if (w0 === 0x2001 && w1 === 0x0db8) {
    return true; // documentation
  }
  if (w0 === 0x2001 && (w1 & 0xfff0) === 0x0010) {
    return true; // ORCHID
  }
  if (w0 === 0x2002) {
    return true; // 6to4
  }
  return false;
}

/** True when an IPv4 or IPv6 literal is not a public unicast destination. */
export function isPrivateOrReservedAddress(address: string): boolean {
  const trimmed = address.trim();
  const ipv4 = parseIpv4(trimmed);
  if (ipv4 !== null) {
    return isPrivateIpv4(ipv4);
  }
  const ipv6 = parseIpv6Words(trimmed);
  if (ipv6 !== null) {
    const first = ipv6[0] ?? 0;
    const second = ipv6[1] ?? 0;
    // IPv4-mapped ::ffff:a.b.c.d -> check embedded IPv4 properly.
    if (
      first === 0 &&
      second === 0 &&
      ipv6[2] === 0 &&
      ipv6[3] === 0 &&
      ipv6[4] === 0 &&
      ipv6[5] === 0xffff
    ) {
      const high = ipv6[6] ?? 0;
      const low = ipv6[7] ?? 0;
      return isPrivateIpv4([(high >> 8) & 0xff, high & 0xff, (low >> 8) & 0xff, low & 0xff]);
    }
    return isPrivateIpv6(ipv6);
  }
  // A hostname is not an IP literal; the resolver must supply addresses.
  return false;
}

export type HostResolver = (hostname: string) => Promise<string[]>;

/** Resolve A + AAAA records through Cloudflare's DNS-over-HTTPS endpoint. */
export const resolveHostPublicDns: HostResolver = async (hostname) => {
  const addresses: string[] = [];
  for (const type of ["A", "AAAA"] as const) {
    const url = `https://cloudflare-dns.com/dns-query?name=${encodeURIComponent(hostname)}&type=${type}`;
    let response: Response;
    try {
      response = await fetchNoRedirect(fetch, url, {
        headers: { accept: "application/dns-json" },
        cache: "no-store",
        signal: AbortSignal.timeout(5000),
      });
    } catch {
      throw new ConsoleError(502, "dns_lookup_failed", "Could not resolve the instance host.");
    }
    if (!response.ok) {
      throw new ConsoleError(502, "dns_lookup_failed", "Could not resolve the instance host.");
    }
    let body: { Answer?: Array<{ data?: string; type?: number }> };
    try {
      body = (await response.json()) as typeof body;
    } catch {
      throw new ConsoleError(502, "dns_lookup_failed", "Could not resolve the instance host.");
    }
    for (const answer of body.Answer ?? []) {
      if (typeof answer.data === "string" && (answer.type === 1 || answer.type === 28)) {
        addresses.push(answer.data);
      }
    }
  }
  return addresses;
};

/** Resolve the origin host (or use an IP literal) and refuse SSRF targets. */
export async function assertPublicInstanceTarget(
  origin: string,
  resolve: HostResolver = resolveHostPublicDns,
): Promise<void> {
  let hostname: string;
  try {
    hostname = new URL(origin).hostname;
  } catch {
    throw new ConsoleError(400, "invalid_instance_url", "Enter a valid instance URL.");
  }
  const unbracketed =
    hostname.startsWith("[") && hostname.endsWith("]") ? hostname.slice(1, -1) : hostname;
  const isLiteral = parseIpv4(unbracketed) !== null || parseIpv6Words(unbracketed) !== null;
  if (isLiteral) {
    if (isPrivateOrReservedAddress(unbracketed)) {
      throw new ConsoleError(
        400,
        "private_target",
        "Instance host resolves to a private or reserved address.",
      );
    }
    return;
  }
  if (isLoopbackHost(hostname)) {
    throw new ConsoleError(
      400,
      "private_target",
      "Instance host resolves to a private or reserved address.",
    );
  }
  const addresses = await resolve(unbracketed);
  if (addresses.length === 0) {
    throw new ConsoleError(400, "dns_lookup_failed", "Instance host did not resolve.");
  }
  for (const address of addresses) {
    if (isPrivateOrReservedAddress(address) || !isPublicLiteral(address)) {
      throw new ConsoleError(
        400,
        "private_target",
        "Instance host resolves to a private or reserved address.",
      );
    }
  }
}

function isPublicLiteral(address: string): boolean {
  return parseIpv4(address) !== null || parseIpv6Words(address) !== null;
}
