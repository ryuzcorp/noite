// Per-isolate sign-in start limiter: a small in-memory fixed window keyed by
// client IP so one client cannot fan out discovery/token requests.

export const SIGNIN_RATE_LIMIT_MAX = 20;
export const SIGNIN_RATE_LIMIT_WINDOW_MS = 10 * 60 * 1000;

interface Bucket {
  count: number;
  resetAt: number;
}

const buckets = new Map<string, Bucket>();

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
