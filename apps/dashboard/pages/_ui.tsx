// Shared presentational pieces: page headers, the unpaired guard, error
// notes, status badges, and mono blocks. Surfaces are coatx recipes;
// layout is small StyleX blocks next to the markup.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { alert, alertDescription, alertTitle } from "coatx/alert";
import { badge, type BadgeVariant } from "coatx/badge";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { colors } from "coatx/tokens.stylex";
import { button } from "coatx/button";
import type { View } from "ilha";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  title: {
    fontSize: "1.5rem",
    fontWeight: 700,
    letterSpacing: "-0.01em",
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
    borderRadius: "0.375rem",
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    margin: 0,
    overflowX: "auto",
    padding: "0.75rem",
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
});

export function PageHeader({ title, description }: { title: string; description?: string }) {
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <h1 class={stylex.attrs(styles.title).class}>{title}</h1>
      {description === undefined ? null : (
        <p class={stylex.attrs(styles.subtle).class}>{description}</p>
      )}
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
  tone?: "default" | "destructive";
  title: string;
  children?: View;
}) {
  return (
    <div
      class={alert({ variant: tone === "destructive" ? "destructive" : "default" })}
      role={tone === "destructive" ? "alert" : "status"}
    >
      <div>
        <p class={alertTitle()}>{title}</p>
        <div class={alertDescription()}>{children}</div>
      </div>
    </div>
  );
}

export function Unpaired({ what }: { what: string }) {
  return (
    <section aria-label="Not paired" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>Not paired yet</h2>
        <p class={cardDescription()}>
          {what} needs a runner grant. Pairing takes a minute and stores nothing in this browser.
        </p>
      </div>
      <div class={cardContent()}>
        <Link href="/" class={button()}>
          Pair with a runner
        </Link>
      </div>
    </section>
  );
}

const TERMINAL_BAD: Record<string, true> = { error: true, failed: true };
const TERMINAL_OK: Record<string, true> = { serving: true, running: true, matched: true };

/** One closed badge for a lifecycle word: terminal-good is default fill, terminal-bad is destructive, the rest are outline. */
export function StatusBadge({ status }: { status: string }) {
  const word = status.toLowerCase();
  let variant: BadgeVariant = "outline";
  if (TERMINAL_BAD[word] === true) {
    variant = "destructive";
  } else if (TERMINAL_OK[word] === true) {
    variant = "default";
  }
  return <span class={badge({ variant })}>{status}</span>;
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
      <Note title="Needs scope">
        This grant cannot do that — pair again with the `{scope}` scope and retry.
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
 * `preview_data_shared` gets the production-only notice with the runner's
 * message (the grant or the addressed row is not production-provable),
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
      <Note title="Runner busy — retryable">
        {message}{" "}
        {seconds === null
          ? "The runner is shedding load; wait a moment and retry."
          : `The runner is shedding load; retry in about ${seconds} second${seconds === 1 ? "" : "s"}.`}
      </Note>
    );
  }
  if (status === 403 && code === "preview_data_shared") {
    return (
      <Note title="Production data only">
        {message} Data views address production storage — pair a production data grant and retry
        without a preview target.
      </Note>
    );
  }
  return <NeedsScope status={status} code={code} message={message} scope={scope} />;
}
