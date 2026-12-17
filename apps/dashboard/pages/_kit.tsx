// Console design kit: the building blocks every page composes. Follows the
// console design spec (dense operator console, data first, no decorative
// chrome). Surfaces are coatx recipes; layout is StyleX.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { tableHead } from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { atom, type View } from "ilha";

const pulse = stylex.keyframes({
  "0%": { opacity: 1 },
  "50%": { opacity: 0.35 },
  "100%": { opacity: 1 },
});

const styles = stylex.create({
  section: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  sectionHead: {
    display: "flex",
    alignItems: "baseline",
    justifyContent: "space-between",
    gap: "1rem",
    minHeight: "2rem",
  },
  sectionTitle: {
    margin: 0,
    fontSize: "1rem",
    fontWeight: 600,
    letterSpacing: "-0.01em",
    color: colors.foreground,
  },
  sectionAside: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  panel: {
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.625rem",
    backgroundColor: colors.card,
    overflow: "hidden",
  },
  kpiGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(11rem, 1fr))",
    gap: 0,
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.625rem",
    backgroundColor: colors.card,
    overflow: "hidden",
  },
  kpi: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
    padding: "0.875rem 1rem",
    borderInlineEndWidth: 1,
    borderInlineEndStyle: "solid",
    borderInlineEndColor: colors.border,
    minWidth: 0,
  },
  kpiLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  kpiValueRow: {
    display: "flex",
    alignItems: "baseline",
    gap: "0.25rem",
  },
  kpiValue: {
    fontSize: "1.5rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    lineHeight: 1.1,
    color: colors.foreground,
    fontVariantNumeric: "tabular-nums",
  },
  kpiUnit: {
    fontSize: "0.875rem",
    fontWeight: 300,
    color: colors.mutedForeground,
  },
  kpiSpark: {
    height: "1.75rem",
    color: colors.primary,
  },
  kpiSparkBad: {
    color: colors.destructive,
  },
  sparkWrap: {
    position: "relative",
    display: "block",
    width: "100%",
    lineHeight: 0,
    cursor: "crosshair",
    outlineWidth: { default: 0, ":focus-visible": "2px" },
    outlineStyle: { default: "none", ":focus-visible": "solid" },
    outlineColor: colors.primary,
    outlineOffset: "2px",
    borderRadius: "2px",
  },
  sparkHairline: {
    position: "absolute",
    top: 0,
    bottom: 0,
    width: 1,
    backgroundColor: "currentColor",
    opacity: 0.35,
    pointerEvents: "none",
  },
  sparkDot: {
    position: "absolute",
    width: "0.5rem",
    height: "0.5rem",
    borderRadius: "9999px",
    backgroundColor: "currentColor",
    borderWidth: 2,
    borderStyle: "solid",
    borderColor: colors.card,
    transform: "translate(-50%, -50%)",
    pointerEvents: "none",
  },
  sparkReadout: {
    position: "absolute",
    top: 0,
    right: 0,
    display: "inline-flex",
    alignItems: "baseline",
    gap: "0.25rem",
    paddingBlock: "0.125rem",
    paddingInline: "0.375rem",
    borderRadius: "0.25rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    color: colors.foreground,
    fontSize: "0.6875rem",
    lineHeight: 1.2,
    fontVariantNumeric: "tabular-nums",
    whiteSpace: "nowrap",
    pointerEvents: "none",
    zIndex: 1,
  },
  sparkReadoutTime: {
    color: colors.mutedForeground,
  },
  status: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.4rem",
    fontSize: "0.8125rem",
    color: colors.foreground,
    whiteSpace: "nowrap",
  },
  dot: {
    display: "inline-block",
    width: "0.5rem",
    height: "0.5rem",
    borderRadius: "9999px",
    flexShrink: 0,
  },
  ok: { backgroundColor: colors.success },
  busy: {
    backgroundColor: colors.warning,
    animationName: pulse,
    animationDuration: "1.2s",
    animationIterationCount: "infinite",
  },
  bad: { backgroundColor: colors.destructive },
  idle: { backgroundColor: colors.mutedForeground },
  rows: {
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  rowItem: {
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
  },
  rowLink: {
    display: "grid",
    alignItems: "center",
    gap: "0.75rem",
    paddingBlock: "0.625rem",
    paddingInline: "1rem",
    color: colors.foreground,
    textDecoration: "none",
    fontSize: "0.875rem",
    minWidth: 0,
    backgroundColor: { default: "transparent", ":hover": colors.muted },
  },
  srOnly: {
    position: "absolute",
    width: 1,
    height: 1,
    padding: 0,
    margin: -1,
    overflow: "hidden",
    clip: "rect(0, 0, 0, 0)",
    whiteSpace: "nowrap",
    borderWidth: 0,
  },
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  muted: {
    color: colors.mutedForeground,
  },
  truncate: {
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  blank: {
    display: "flex",
    flexDirection: "column",
    alignItems: "flex-start",
    gap: "0.5rem",
    padding: "1.25rem 1rem",
    fontSize: "0.875rem",
    color: colors.mutedForeground,
  },
  cli: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    paddingBlock: "0.2rem",
    paddingInline: "0.4rem",
    borderRadius: "0.3rem",
    backgroundColor: colors.muted,
    color: colors.foreground,
  },
});

/** Lifecycle words grouped by tone. Unknown words render idle. */
const OK: Record<string, true> = {
  ok: true,
  serving: true,
  running: true,
  ready: true,
  succeeded: true,
  success: true,
  passed: true,
  verified: true,
  active: true,
};
const BUSY: Record<string, true> = {
  queued: true,
  pending: true,
  building: true,
  checking: true,
  staging: true,
  migrating: true,
  activating: true,
  deploying: true,
  importing: true,
  provisioned: true,
  in_progress: true,
  verifying: true,
};
const BAD: Record<string, true> = {
  failed: true,
  error: true,
  errored: true,
  crashed: true,
  needs_reconnect: true,
  unreachable: true,
  failure: true,
};

export type Tone = "ok" | "busy" | "bad" | "idle";

export function toneOf(status: string | null | undefined): Tone {
  const word = (status ?? "").toLowerCase();
  if (OK[word] === true) {
    return "ok";
  }
  if (BUSY[word] === true) {
    return "busy";
  }
  if (BAD[word] === true) {
    return "bad";
  }
  return "idle";
}

const STATUS_LABEL: Record<string, string> = {
  serving: "Ready",
  running: "Ready",
  ok: "Connected",
  needs_reconnect: "Reconnect needed",
  unreachable: "Unreachable",
  superseded: "Superseded",
  in_progress: "In progress",
};

export function statusLabel(status: string | null | undefined): string {
  const word = (status ?? "").toLowerCase();
  if (STATUS_LABEL[word] !== undefined) {
    return STATUS_LABEL[word];
  }
  return word === "" ? "Unknown" : word.charAt(0).toUpperCase() + word.slice(1).replace(/_/g, " ");
}

export function Dot({ status }: { status: string | null | undefined }) {
  const tone = toneOf(status);
  const toneStyle =
    tone === "ok"
      ? styles.ok
      : tone === "busy"
        ? styles.busy
        : tone === "bad"
          ? styles.bad
          : styles.idle;
  return <span aria-hidden="true" class={stylex.attrs(styles.dot, toneStyle).class} />;
}

/** Dot plus a human label ("Ready", "Building", "Failed"). */
export function Status({ status, label }: { status: string | null | undefined; label?: string }) {
  return (
    <span class={stylex.attrs(styles.status).class}>
      <Dot status={status} />
      {label ?? statusLabel(status)}
    </span>
  );
}

/** Screen-reader-only header for a table's row-actions column. */
export function TableActionsHead() {
  return (
    <th class={tableHead()}>
      <span class={stylex.attrs(styles.srOnly).class}>Actions</span>
    </th>
  );
}

/** A titled block: title left, small aside (counts, links, filters) right. */
export function Section({
  title,
  aside,
  children,
}: {
  title: string;
  aside?: View;
  children?: View;
}) {
  return (
    <section class={stylex.attrs(styles.section).class} aria-label={title}>
      <div class={stylex.attrs(styles.sectionHead).class}>
        <h2 class={stylex.attrs(styles.sectionTitle).class}>{title}</h2>
        {aside === undefined ? null : (
          <div class={stylex.attrs(styles.sectionAside).class}>{aside}</div>
        )}
      </div>
      {children}
    </section>
  );
}

/** Bordered card surface without header chrome. */
export function Panel({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.panel).class}>{children}</div>;
}

/** A row of KPIs sharing one bordered strip. */
export function KpiStrip({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.kpiGrid).class}>{children}</div>;
}

export function Kpi({
  label,
  value,
  unit,
  series,
  bad,
  formatValue,
  interactive,
}: {
  label: string;
  value: string;
  unit?: string;
  series?: readonly number[];
  bad?: boolean;
  formatValue?: (n: number) => string;
  interactive?: boolean;
}) {
  return (
    <div class={stylex.attrs(styles.kpi).class}>
      <span class={stylex.attrs(styles.kpiLabel).class}>{label}</span>
      <span class={stylex.attrs(styles.kpiValueRow).class}>
        <span class={stylex.attrs(styles.kpiValue).class}>{value}</span>
        {unit === undefined ? null : <span class={stylex.attrs(styles.kpiUnit).class}>{unit}</span>}
      </span>
      {series === undefined || series.length < 2 ? null : (
        <span class={stylex.attrs(styles.kpiSpark, bad === true && styles.kpiSparkBad).class}>
          <Sparkline values={series} formatValue={formatValue} interactive={interactive} />
        </span>
      )}
    </div>
  );
}

/** Area sparkline in currentColor; scales to its container. */
export function Sparkline({
  values,
  height = 28,
  timestamps,
  formatValue,
  label,
  interactive = false,
}: {
  values: readonly number[];
  height?: number;
  timestamps?: readonly number[];
  formatValue?: (n: number) => string;
  label?: string;
  interactive?: boolean;
}) {
  const hovered = atom<number | null>(null);
  const width = 120;
  const max = Math.max(1, ...values);
  const step = values.length > 1 ? width / (values.length - 1) : width;
  const points = values.map(
    (v, i) => `${(i * step).toFixed(1)},${(height - (v / max) * (height - 2) - 1).toFixed(1)}`,
  );
  const line = points.join(" ");
  const area = `0,${height} ${line} ${width},${height}`;
  const svg = (
    <svg
      aria-hidden="true"
      viewBox={`0 0 ${width} ${height}`}
      {...{ preserveAspectRatio: "none" }}
      width="100%"
      height={String(height)}
    >
      <polygon points={area} fill="currentColor" fill-opacity="0.12" />
      <polyline
        points={line}
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        vector-effect="non-scaling-stroke"
      />
    </svg>
  );
  if (!interactive) {
    return svg;
  }
  const count = values.length;
  const clampIndex = (index: number): number => Math.min(count - 1, Math.max(0, index));
  const activeRaw = hovered();
  const active = activeRaw === null || count === 0 ? null : clampIndex(activeRaw);
  const format = formatValue ?? ((n: number) => String(n));
  let xPercent = 0;
  let yPercent = 0;
  let readout: View = null;
  if (active !== null) {
    const value = values[active] ?? 0;
    const y = height - (value / max) * (height - 2) - 1;
    xPercent = ((active * step) / width) * 100;
    yPercent = height > 0 ? (y / height) * 100 : 0;
    const stamp = timestamps?.[active];
    readout = (
      <span class={stylex.attrs(styles.sparkReadout).class}>
        {format(value)}
        {stamp === undefined ? null : (
          <span class={stylex.attrs(styles.sparkReadoutTime).class}>{String(stamp)}</span>
        )}
      </span>
    );
  }
  return (
    <div
      class={stylex.attrs(styles.sparkWrap).class}
      role="img"
      aria-label={label ?? "Sparkline"}
      tabindex="0"
      onpointermove={(event) => {
        if (count === 0) {
          return;
        }
        const rect = event.currentTarget.getBoundingClientRect();
        if (rect.width <= 0) {
          return;
        }
        const ratio = (event.clientX - rect.left) / rect.width;
        hovered.set(clampIndex(Math.round(ratio * (count - 1))));
      }}
      onpointerleave={() => hovered.set(null)}
      onblur={() => hovered.set(null)}
      onkeydown={(event) => {
        if (count === 0) {
          return;
        }
        const current = active;
        if (event.key === "ArrowRight" || event.key === "ArrowUp") {
          event.preventDefault();
          hovered.set(current === null ? 0 : clampIndex(current + 1));
        } else if (event.key === "ArrowLeft" || event.key === "ArrowDown") {
          event.preventDefault();
          hovered.set(current === null ? count - 1 : clampIndex(current - 1));
        } else if (event.key === "Home") {
          event.preventDefault();
          hovered.set(0);
        } else if (event.key === "End") {
          event.preventDefault();
          hovered.set(count - 1);
        } else if (event.key === "Escape") {
          hovered.set(null);
        }
      }}
    >
      {svg}
      {active === null ? null : (
        <>
          <span
            aria-hidden="true"
            class={stylex.attrs(styles.sparkHairline).class}
            style={`left:${xPercent}%;`}
          />
          <span
            aria-hidden="true"
            class={stylex.attrs(styles.sparkDot).class}
            style={`left:${xPercent}%;top:${yPercent}%;`}
          />
          {readout}
        </>
      )}
    </div>
  );
}

/** A list of clickable rows inside a Panel. `columns` is a CSS grid template. */
export function Rows({ children }: { children?: View }) {
  return <ul class={stylex.attrs(styles.rows).class}>{children}</ul>;
}

export function RowLink({
  href,
  columns,
  children,
}: {
  href: string;
  columns: string;
  children?: View;
}) {
  return (
    <li class={stylex.attrs(styles.rowItem).class}>
      <Link
        href={href}
        class={stylex.attrs(styles.rowLink).class}
        style={`grid-template-columns:${columns}`}
      >
        {children}
      </Link>
    </li>
  );
}

export function Mono({ children, title }: { children?: View; title?: string }) {
  return (
    <span class={stylex.attrs(styles.mono, styles.truncate).class} title={title}>
      {children}
    </span>
  );
}

export function Muted({ children, title }: { children?: View; title?: string }) {
  return (
    <span class={stylex.attrs(styles.muted, styles.truncate).class} title={title}>
      {children}
    </span>
  );
}

export function Truncate({ children, title }: { children?: View; title?: string }) {
  return (
    <span class={stylex.attrs(styles.truncate).class} title={title}>
      {children}
    </span>
  );
}

/** Empty state: one line, an optional action, and the CLI equivalent. */
export function Blank({ text, action, cli }: { text: string; action?: View; cli?: string }) {
  return (
    <div class={stylex.attrs(styles.blank).class}>
      <span>{text}</span>
      {action ?? null}
      {cli === undefined ? null : <code class={stylex.attrs(styles.cli).class}>{cli}</code>}
    </div>
  );
}
