// Slice-local building blocks for the Data console pages: target picker,
// resource sub-navigation, two-pane layout, failure mapping, confirm dialog,
// and mono/preview blocks. Shared kit files are main-owned; additions live
// here and are named in the slice report.

import { Link } from "@ilha/void";
import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogTitle,
} from "coatx/dialog";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { refLabel } from "./_lib/format.ts";
import { projectHref } from "./_lib/route.ts";
import { listTargets, RunnerError } from "./_lib/runner.ts";
import type { TargetSummary } from "./_lib/api.ts";
import { DataDenied, Note } from "./_ui.tsx";

const styles = stylex.create({
  twoPane: {
    display: "grid",
    gridTemplateColumns: "minmax(0, 1fr)",
    gap: "1rem",
    alignItems: "start",
    "@media (min-width: 48rem)": {
      gridTemplateColumns: "minmax(12rem, 16rem) minmax(0, 1fr)",
    },
  },
  widePane: {
    display: "grid",
    gridTemplateColumns: "minmax(0, 1fr)",
    gap: "1rem",
    alignItems: "start",
    "@media (min-width: 64rem)": {
      gridTemplateColumns: "minmax(14rem, 18rem) minmax(0, 1fr)",
    },
  },
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    minWidth: 0,
  },
  row: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  grow: {
    flexGrow: 1,
    minWidth: 0,
  },
  navScroll: {
    overflowX: "auto",
    maxWidth: "100%",
  },
  navRow: {
    display: "flex",
    width: "100%",
    minWidth: "max-content",
  },
  navLink: {
    textDecoration: "none",
  },
  list: {
    display: "flex",
    flexDirection: "column",
    gap: "0.125rem",
    padding: "0.25rem",
  },
  listButton: {
    width: "100%",
    justifyContent: "flex-start",
    textAlign: "start",
    minWidth: 0,
  },
  listCopy: {
    display: "flex",
    flexDirection: "column",
    alignItems: "flex-start",
    gap: "0.125rem",
    minWidth: 0,
    maxWidth: "100%",
  },
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  monoWrap: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
    wordBreak: "break-word",
  },
  monoSmall: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    maxWidth: "100%",
  },
  pre: {
    margin: 0,
    padding: "0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.muted,
    color: colors.foreground,
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    whiteSpace: "pre-wrap",
    wordBreak: "break-word",
    overflowX: "auto",
    maxHeight: "32rem",
    overflowY: "auto",
  },
  preFixed: {
    whiteSpace: "pre",
    wordBreak: "normal",
  },
  selectWrap: {
    maxWidth: "18rem",
    width: "100%",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
  },
  emptyPad: {
    padding: "0.75rem",
  },
  dialogBody: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    minWidth: 0,
  },
});

const DATA_TABS = [
  { active: "overview", label: "Overview", tab: "data" },
  { active: "d1", label: "D1", tab: "data/d1" },
  { active: "r2", label: "R2", tab: "data/r2" },
  { active: "kv", label: "KV", tab: "data/kv" },
  { active: "do", label: "Durable Objects", tab: "data/do" },
] as const;

export type DataTab = (typeof DATA_TABS)[number]["active"];

/** Secondary resource navigation across the Data section. */
export function DataNav({
  instanceId,
  projectRef,
  active,
}: {
  instanceId: string;
  projectRef: string;
  active: DataTab;
}) {
  return (
    <nav aria-label="Data sections" class={stylex.attrs(styles.navScroll).class}>
      <div class={`${tabsList({ variant: "line" })} ${stylex.attrs(styles.navRow).class}`}>
        {DATA_TABS.map((item) => {
          const selected = item.active === active;
          return (
            <Link
              key={`data-tab:${item.active}`}
              href={projectHref(instanceId, projectRef, item.tab)}
              aria-current={selected ? "page" : undefined}
              class={`${tabsTab({ selected, variant: "line" })} ${stylex.attrs(styles.navLink).class} nav-link`}
            >
              {item.label}
            </Link>
          );
        })}
      </div>
    </nav>
  );
}

/** Default target label for the picker and target-aware headings. */
export function targetLabel(target: TargetSummary): string {
  return target.kind === "production" ? "Production" : `Preview · ${refLabel(target.sourceRef)}`;
}

/** Load this project's targets and keep the selected preview id. Preview
 * targets render the picker; production-only projects hide it entirely. */
export function useDataTargets(
  runnerUrl: string,
  projectId: string,
  onChange: (targetId: string) => void,
) {
  const targets = atom<TargetSummary[]>([]);
  const targetId = atom("");
  watch.once(() => {
    void load();
  });

  async function load(): Promise<void> {
    try {
      const next = await listTargets(runnerUrl, projectId);
      targets.set(next);
      const current = targetId();
      if (current !== "" && !next.some((target) => target.id === current)) {
        targetId.set("");
      }
    } catch {
      // The picker is optional chrome; each data read surfaces its own error.
    }
  }

  function choose(next: string): void {
    if (next === targetId()) {
      return;
    }
    targetId.set(next);
    onChange(next);
  }

  return { targets, targetId, choose };
}

/** Target picker: production (default) plus each preview target. Renders
 * nothing when the project has no previews. */
export function TargetSelect({
  targets,
  value,
  onChange,
}: {
  targets: readonly TargetSummary[];
  value: string;
  onChange: (next: string) => void;
}) {
  const previews = targets.filter((target) => target.kind !== "production");
  if (previews.length === 0) {
    return null;
  }
  return (
    <div class={stylex.attrs(styles.row).class}>
      <label class={label()} for="data-target">
        Target
      </label>
      <div class={stylex.attrs(styles.selectWrap).class}>
        <select
          id="data-target"
          class={nativeSelect()}
          value={value}
          onchange={(event) => onChange((event.target as HTMLSelectElement).value)}
        >
          <option value="">Production</option>
          {previews.map((target) => (
            <option key={`data-target:${target.id}`} value={target.id}>
              {targetLabel(target)}
            </option>
          ))}
        </select>
      </div>
    </div>
  );
}

/** Two-pane console layout: list left, content right; stacked on phones. */
export function TwoPane({
  sidebar,
  children,
  wide = false,
}: {
  sidebar: View;
  children?: View;
  wide?: boolean;
}) {
  return (
    <div class={stylex.attrs(wide ? styles.widePane : styles.twoPane).class}>
      <div class={stylex.attrs(styles.stack).class}>{sidebar}</div>
      <div class={stylex.attrs(styles.stack).class}>{children}</div>
    </div>
  );
}

export function Stack({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.stack).class}>{children}</div>;
}

export function Toolbar({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.row).class}>{children}</div>;
}

/** A selectable list row for sidebars (buckets, tables, classes, namespaces). */
export function PaneButton({
  selected,
  onClick,
  title,
  children,
}: {
  selected: boolean;
  onClick: () => void;
  title?: string;
  children?: View;
}) {
  return (
    <button
      type="button"
      title={title}
      aria-pressed={selected}
      class={`${button({ variant: selected ? "secondary" : "ghost", size: "sm" })} ${stylex.attrs(styles.listButton).class}`}
      onclick={onClick}
    >
      <span class={stylex.attrs(styles.listCopy).class}>{children}</span>
    </button>
  );
}

export function PaneList({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.list).class}>{children}</div>;
}

/** Monospace text that preserves long identifiers and wraps them. */
export function MonoText({ children, wrap = false }: { children?: View; wrap?: boolean }) {
  return <span class={stylex.attrs(wrap ? styles.monoWrap : styles.mono).class}>{children}</span>;
}

/** Muted single-line monospace hint (namespace ids, object keys). */
export function MonoHint({ children }: { children?: View }) {
  return <span class={stylex.attrs(styles.monoSmall).class}>{children}</span>;
}

/** Bounded scrolling pre block for values, previews and SQL dumps. */
export function PreBlock({
  text,
  label,
  fixed = false,
}: {
  text: string;
  label?: string;
  fixed?: boolean;
}) {
  return (
    <pre
      aria-label={label ?? "Content"}
      class={stylex.attrs(styles.pre, fixed && styles.preFixed).class}
    >
      {text}
    </pre>
  );
}

export function Field({
  id,
  labelText,
  children,
}: {
  id: string;
  labelText: string;
  children?: View;
}) {
  return (
    <div class={stylex.attrs(styles.field).class}>
      <label class={label()} for={id}>
        {labelText}
      </label>
      {children}
    </div>
  );
}

/** Empty-state wrapper with comfortable padding inside a panel. */
export function Pad({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.emptyPad).class}>{children}</div>;
}

// --- Failure mapping ----------------------------------------------------------

export interface Failure {
  code: string;
  message: string;
  status: number;
  scope: string;
  retryAfterMs?: number | null;
}

export function failureOf(error: unknown, scope: string): Failure {
  return error instanceof RunnerError
    ? {
        code: error.code,
        message: error.message,
        scope,
        status: error.status,
        retryAfterMs: error.retryAfterMs,
      }
    : { code: "error", message: String(error), scope, status: 0, retryAfterMs: null };
}

/** Render a failure with the shared 403 scope note and 503 retry guidance. */
export function FailureNote({ failure }: { failure: Failure | null }) {
  if (failure === null) {
    return null;
  }
  return (
    <DataDenied
      status={failure.status}
      code={failure.code}
      message={failure.message}
      scope={failure.scope}
      retryAfterMs={failure.retryAfterMs}
    />
  );
}

// --- Confirm dialog -----------------------------------------------------------

/** Modal confirm for destructive writes: shows the summary, keeps the user's
 * explicit action in the footer, and surfaces a failed attempt inline so
 * retry stays safe. */
export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel = "Confirm",
  busy = false,
  error = null,
  onConfirm,
  onCancel,
  children,
}: {
  open: boolean;
  title: string;
  description: string;
  confirmLabel?: string;
  busy?: boolean;
  error?: string | null;
  onConfirm: () => void;
  onCancel: () => void;
  children?: View;
}) {
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          onCancel();
        }
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={dialogContent()}>
        <DialogTitle class={dialogTitle()}>{title}</DialogTitle>
        <DialogDescription class={dialogDescription()}>{description}</DialogDescription>
        <div class={stylex.attrs(styles.dialogBody).class}>
          {children}
          {error === null ? null : (
            <Note tone="destructive" title="Request failed">
              {error}
            </Note>
          )}
        </div>
        <div class={dialogFooter()}>
          <button
            type="button"
            class={button({ variant: "outline" })}
            disabled={busy}
            onclick={onCancel}
          >
            Cancel
          </button>
          <button
            type="button"
            class={button({ variant: "destructive" })}
            disabled={busy}
            onclick={onConfirm}
          >
            {busy ? "Working…" : confirmLabel}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
