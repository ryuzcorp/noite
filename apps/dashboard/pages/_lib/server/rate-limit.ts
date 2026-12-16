// Per-isolate sign-in start limiter: a small in-memory fixed window keyed by
// client IP so one client cannot fan out discovery/token requests.

export const SIGNIN_RATE_LIMIT_MAX = 20;
export const SIGNIN_RATE_LIMIT_WINDOW_MS = 10 * 60 * 1000;

interface Bucket {
  count: number;
  resetAt: number;
}

const buckets = new Map<string, Bucket>();

function isIpLiteral(value: string): boolean {
  if (value.length === 0 || value.length > 64) {
    return false;
  }
  const parts = value.split(".");
  if (parts.length === 4) {
    return parts.every((part) => {
      if (!/^\d{1,3}$/u.test(part)) {
        return false;
      }
      const number = Number(part);
      return number >= 0 && number <= 255;
    });
  }
  return value.includes(":") && /^[0-9a-fA-F:]+$/u.test(value);
}

/** Key sign-in starts by the edge-attested client IP, never by client-forged
 * forwarding headers. Loopback dev keeps one local bucket; unattributed
 * production traffic is not collapsed into a shared bucket. */
export function signinClientKey(request: Request, options: { loopback: boolean }): string | null {
  const edgeIp = request.headers.get("x-noite-client-ip")?.trim() ?? "";
  if (isIpLiteral(edgeIp)) {
    return `ip:${edgeIp.toLowerCase()}`;
  }
  return options.loopback ? "local" : null;
}

/** Record one sign-in start for `clientIp`; false when the window is full. */
export function allowSigninStart(clientIp: string, nowMs = Date.now()): boolean {
  if (buckets.size > 10_000) {
    for (const [key, bucket] of buckets) {
      if (bucket.resetAt <= nowMs) {
        buckets.delete(key);
      }
    }
  }
  const existing = buckets.get(clientIp);
  if (existing === undefined || existing.resetAt <= nowMs) {
    buckets.set(clientIp, { count: 1, resetAt: nowMs + SIGNIN_RATE_LIMIT_WINDOW_MS });
    return true;
  }
  if (existing.count >= SIGNIN_RATE_LIMIT_MAX) {
    return false;
  }
  existing.count += 1;
  return true;
}

export function resetSigninRateLimiter(): void {
  buckets.clear();
}
