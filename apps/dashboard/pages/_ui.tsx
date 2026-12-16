// Shared presentational pieces: page headers, status dots/badges, copy chips,
// empty/loading states, instance guard, error notes, and mono blocks.
// Surfaces are coatx@0.1.0-beta.3 recipes; layout is small StyleX blocks.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { alert, alertDescription, alertTitle } from "coatx/alert";
import { badge, type BadgeVariant } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { empty, emptyContent, emptyDescription, emptyHeader, emptyTitle } from "coatx/empty";
import { skeleton } from "coatx/skeleton";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";
import type { View } from "ilha";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  headerRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "flex-start",
    justifyContent: "space-between",
    gap: "0.75rem",
    paddingBottom: "0.25rem",
  },
  headerCopy: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
  },
  title: {
    fontSize: "1.375rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    lineHeight: 1.25,
    margin: 0,
    color: colors.foreground,
  },
  subtle: {
    margin: 0,
    fontSize: "0.875rem",
    lineHeight: 1.5,
    color: colors.mutedForeground,
  },
  mono: {
    backgroundColor: colors.muted,
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    lineHeight: 1.55,
    margin: 0,
    overflowX: "auto",
    padding: "0.75rem 0.875rem",
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
    color: colors.foreground,
  },
  row: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  dot: {
    display: "inline-block",
    width: "0.5rem",
    height: "0.5rem",
    borderRadius: "9999px",
    flexShrink: 0,
  },
  dotSuccess: {
    backgroundColor: colors.success,
  },
  dotWarning: {
    backgroundColor: colors.warning,
  },
  dotError: {
    backgroundColor: colors.destructive,
  },
  dotNeutral: {
    backgroundColor: colors.mutedForeground,
  },
  copyChip: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.35rem",
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1,
    paddingBlock: "0.25rem",
    paddingInline: "0.5rem",
    borderRadius: "0.375rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.muted,
    color: colors.foreground,
    cursor: "pointer",
  },
  skeletonRow: {
    height: "2.5rem",
    width: "100%",
  },
  alertBody: {
    gridColumn: "1 / -1",
  },
});

export function PageHeader({
  title,
  description,
  actions,
}: {
  title: string;
  description?: string;
  actions?: View;
}) {
  return (
    <div class={stylex.attrs(styles.headerRow).class}>
      <div class={stylex.attrs(styles.headerCopy).class}>
        <h1 class={stylex.attrs(styles.title).class}>{title}</h1>
        {description === undefined ? null : (
          <p class={stylex.attrs(styles.subtle).class}>{description}</p>
        )}
      </div>
      {actions === undefined ? null : <div class={stylex.attrs(styles.row).class}>{actions}</div>}
    </div>
  );
}

export function Row({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.row).class}>{children}</div>;
}

export function Note({
  tone,
  title,
  children,
}: {
  tone?: "default" | "destructive" | "success" | "warning" | "info";
  title: string;
  children?: View;
}) {
  return (
    <div
      class={alert({ variant: tone ?? "default" })}
      role={tone === "destructive" ? "alert" : "status"}
    >
      <div class={stylex.attrs(styles.alertBody).class}>
        <p class={alertTitle()}>{title}</p>
        <div class={alertDescription()}>{children}</div>
      </div>
    </div>
  );
}

export function Unpaired({ what }: { what: string }) {
  return (
    <section aria-label="No instance" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>Connect a Noite instance</h2>
        <p class={cardDescription()}>
          {what} requires a connected instance. Add one once with the runner's passkey consent; the
          console keeps the connection alive for you.
        </p>
      </div>
      <div class={cardContent()}>
        <Link href="/instances" class={button()}>
          Manage instances
        </Link>
      </div>
    </section>
  );
}

const TERMINAL_BAD: Record<string, true> = {
  error: true,
  failed: true,
  crashed: true,
  cancelled: true,
};
const TERMINAL_OK: Record<string, true> = {
  serving: true,
  running: true,
  matched: true,
  ready: true,
  "signed in": true,
  succeeded: true,
  passed: true,
};
const IN_FLIGHT: Record<string, true> = {
  building: true,
  deploying: true,
  pending: true,
  queued: true,
  importing: true,
  provisioned: true,
  sleeping: true,
  stopped: true,
};

export function statusTone(status: string): "success" | "warning" | "destructive" | "neutral" {
  const word = status.toLowerCase();
  if (TERMINAL_BAD[word] === true) {
    return "destructive";
  }
  if (TERMINAL_OK[word] === true) {
    return "success";
  }
  if (IN_FLIGHT[word] === true) {
    return "warning";
  }
  return "neutral";
}

export function StatusDot({ status }: { status: string }) {
  const tone = statusTone(status);
  const toneStyle =
    tone === "success"
      ? styles.dotSuccess
      : tone === "warning"
        ? styles.dotWarning
        : tone === "destructive"
          ? styles.dotError
          : styles.dotNeutral;
  return <span aria-hidden="true" class={stylex.attrs(styles.dot, toneStyle).class} />;
}

/** Semantic lifecycle badge using coatx@0.1.0-beta.3 success/warning/destructive variants. */
export function StatusBadge({ status }: { status: string }) {
  const tone = statusTone(status);
  const variant: BadgeVariant = tone === "neutral" ? "outline" : tone;
  return (
    <span class={badge({ variant })}>
      <StatusDot status={status} />
      {status}
    </span>
  );
}

/** Short monospace value (such as a 7-char commit SHA) with click-to-copy. */
export function CopyChip({
  value,
  display,
  title,
}: {
  value: string;
  display?: string;
  title?: string;
}) {
  const copied = atom(false);
  function copy(): void {
    if (typeof navigator !== "undefined" && navigator.clipboard !== undefined) {
      void navigator.clipboard.writeText(value).then(() => {
        copied.set(true);
        setTimeout(() => copied.set(false), 1500);
      });
    }
  }
  return (
    <button
      type="button"
      class={stylex.attrs(styles.copyChip).class}
      title={title ?? value}
      onclick={() => copy()}
    >
      <span>{copied() ? "Copied" : (display ?? value)}</span>
    </button>
  );
}

export function EmptyState({
  title,
  description,
  action,
}: {
  title: string;
  description: string;
  action?: View;
}) {
  return (
    <div class={empty()}>
      <div class={emptyHeader()}>
        <h3 class={emptyTitle()}>{title}</h3>
        <p class={emptyDescription()}>{description}</p>
      </div>
      {action === undefined ? null : <div class={emptyContent()}>{action}</div>}
    </div>
  );
}

export function LoadingRows({ count = 3 }: { count?: number }) {
  const rows = Array.from({ length: count }, (_, idx) => idx);
  return (
    <div aria-busy="true" class={stylex.attrs(styles.stack).class}>
      {rows.map((idx) => (
        <div
          key={`skel:${idx}`}
          class={skeleton({ class: stylex.attrs(styles.skeletonRow).class })}
        />
      ))}
    </div>
  );
}

export function Mono({ text, label }: { text: string; label?: string }) {
  return (
    <pre aria-label={label ?? "Output"} class={stylex.attrs(styles.mono).class}>
      {text}
    </pre>
  );
}

export function Subtle({ children }: { children?: View }) {
  return <p class={stylex.attrs(styles.subtle).class}>{children}</p>;
}

/** A 403 from the runner is a scope denial, not a fetch failure: name the
 * missing scope (the grant in the header cannot do this) instead of
 * surfacing a bare `forbidden`. Every other error keeps its code. */
export function NeedsScope({
  status,
  code,
  message,
  scope,
}: {
  status: number;
  code: string;
  message: string;
  scope: string;
}) {
  if (status === 403) {
    return (
      <Note tone="warning" title="Needs scope">
        This grant cannot do that — sign in again with the `{scope}` scope and retry.
      </Note>
    );
  }
  return (
    <Note tone="destructive" title="Request failed">
      {code}: {message}
    </Note>
  );
}

/** A data-route failure rendered with its scope: 503 `transfer_busy` /
 * `mutation_busy` is a shed-load retryable (the runner sends `Retry-After`),
 * every other 403 names the data scope to pair with, and anything else
 * keeps its code. */
export function DataDenied({
  status,
  code,
  message,
  scope,
  retryAfterMs,
}: {
  status: number;
  code: string;
  message: string;
  scope: string;
  retryAfterMs?: number | null;
}) {
  if (status === 503 && (code === "transfer_busy" || code === "mutation_busy")) {
    const seconds =
      retryAfterMs === null || retryAfterMs === undefined ? null : Math.ceil(retryAfterMs / 1000);
    return (
      <Note tone="warning" title="Runner busy — retryable">
        {message}{" "}
        {seconds === null
          ? "The runner is shedding load; wait a moment and retry."
          : `The runner is shedding load; retry in about ${seconds} second${seconds === 1 ? "" : "s"}.`}
      </Note>
    );
  }
  return <NeedsScope status={status} code={code} message={message} scope={scope} />;
}
