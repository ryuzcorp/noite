// Display formatting shared by every console page. Pure; tested.

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** "just now", "4m ago", "3h ago", "2d ago", "in 7 days", then a short date. */
export function timeAgo(iso: string | number | null | undefined, now = Date.now()): string {
  if (iso === null || iso === undefined || iso === "") {
    return "never";
  }
  const at = typeof iso === "number" ? iso : Date.parse(iso);
  if (!Number.isFinite(at)) {
    return "unknown";
  }
  if (at > now) {
    const future = at - now;
    if (future < 45 * SECOND) {
      return "just now";
    }
    if (future < HOUR) {
      const minutes = Math.max(1, Math.round(future / MINUTE));
      return `in ${minutes} minute${minutes === 1 ? "" : "s"}`;
    }
    if (future < DAY) {
      const hours = Math.max(1, Math.round(future / HOUR));
      return `in ${hours} hour${hours === 1 ? "" : "s"}`;
    }
    if (future < 14 * DAY) {
      const days = Math.max(1, Math.round(future / DAY));
      return `in ${days} day${days === 1 ? "" : "s"}`;
    }
    return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
  }
  const delta = now - at;
  if (delta < 45 * SECOND) {
    return "just now";
  }
  if (delta < HOUR) {
    return `${Math.round(delta / MINUTE)}m ago`;
  }
  if (delta < DAY) {
    return `${Math.round(delta / HOUR)}h ago`;
  }
  if (delta < 14 * DAY) {
    return `${Math.round(delta / DAY)}d ago`;
  }
  return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** Absolute timestamp for titles/tooltips. */
export function absoluteTime(iso: string | number | null | undefined): string {
  if (iso === null || iso === undefined || iso === "") {
    return "";
  }
  const at = typeof iso === "number" ? iso : Date.parse(iso);
  return Number.isFinite(at) ? new Date(at).toLocaleString() : "";
}

/** Milliseconds to "850ms", "12s", "3m 04s", "1h 02m". */
export function duration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) {
    return "—";
  }
  if (ms < SECOND) {
    return `${Math.round(ms)}ms`;
  }
  if (ms < MINUTE) {
    return `${Math.round(ms / SECOND)}s`;
  }
  if (ms < HOUR) {
    const m = Math.floor(ms / MINUTE);
    const s = Math.round((ms % MINUTE) / SECOND);
    return `${m}m ${String(s).padStart(2, "0")}s`;
  }
  const h = Math.floor(ms / HOUR);
  const m = Math.round((ms % HOUR) / MINUTE);
  return `${h}h ${String(m).padStart(2, "0")}m`;
}

/** Span between two ISO timestamps, formatted with `duration`. */
export function span(from: string | null | undefined, to: string | null | undefined): string {
  if (!from || !to) {
    return "—";
  }
  return duration(Date.parse(to) - Date.parse(from));
}

/** 1234 → "1.2k", 1_500_000 → "1.5M". */
export function compact(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  return new Intl.NumberFormat(undefined, { notation: "compact", maximumFractionDigits: 1 }).format(
    value,
  );
}

/** Bytes to "512 B", "1.4 KB", "3.2 MB", "1.1 GB". */
export function bytes(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value) || value < 0) {
    return "—";
  }
  const units = ["B", "KB", "MB", "GB", "TB"];
  let n = value;
  let unit = 0;
  while (n >= 1024 && unit < units.length - 1) {
    n /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? n : n.toFixed(n < 10 ? 1 : 0)} ${units[unit]}`;
}

/** 0.0123 → "1.2%". */
export function percent(ratio: number | null | undefined): string {
  if (ratio === null || ratio === undefined || !Number.isFinite(ratio)) {
    return "—";
  }
  const p = ratio * 100;
  return `${p < 10 ? p.toFixed(1) : Math.round(p)}%`;
}

export function shortSha(sha: string | null | undefined): string {
  return sha ? sha.slice(0, 7) : "—";
}

/** `refs/heads/feature-x` → `feature-x`; `production` stays. */
export function refLabel(ref: string | null | undefined): string {
  if (!ref) {
    return "—";
  }
  return ref.startsWith("refs/heads/") ? ref.slice("refs/heads/".length) : ref;
}
