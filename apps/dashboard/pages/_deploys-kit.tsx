// Slice-local kit for the deploy pages: deployment list rows with their
// action menu, the confirm dialog shell, failure notes, and a small toast
// region. Shared pages/_kit.tsx pieces (Dot, Panel, Rows) are composed here.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { menuContent, menuItem } from "coatx/menu";
import { toast, toastDescription, toastRegion, toastTitle } from "coatx/toast";
import { colors } from "coatx/tokens.stylex";
import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import { Menu, MenuContent, MenuItem, MenuTrigger } from "@ilha/ui-sdk/menu";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { Dot, Mono, Rows, Truncate } from "./_kit.tsx";
import { RunnerError } from "./_lib/runner.ts";
import type { DeploymentRow } from "./_lib/api-deploys.ts";
import { NeedsScope, Note } from "./_ui.tsx";

const styles = stylex.create({
  row: {
    display: "grid",
    gridTemplateColumns: "minmax(0, 1fr) auto",
    alignItems: "center",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
  },
  rowLink: {
    display: "grid",
    gridTemplateColumns: "5.5rem 4.5rem minmax(5rem, 1fr) 7rem 6rem 5.25rem 4.5rem",
    alignItems: "center",
    columnGap: "0.75rem",
    paddingBlock: "0.625rem",
    paddingInlineStart: "1rem",
    paddingInlineEnd: "0.25rem",
    color: colors.foreground,
    textDecoration: "none",
    fontSize: "0.875rem",
    minWidth: 0,
    backgroundColor: { default: "transparent", ":hover": colors.muted },
  },
  rowLinkNarrow: {
    "@media (max-width: 56rem)": {
      gridTemplateColumns: "4.75rem 4.5rem minmax(4rem, 1fr) 4.75rem",
    },
  },
  statusCell: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.375rem",
    minWidth: 0,
    whiteSpace: "nowrap",
  },
  statusText: {
    fontSize: "0.8125rem",
    color: colors.foreground,
    overflow: "hidden",
    textOverflow: "ellipsis",
  },
  cell: {
    minWidth: 0,
  },
  hideNarrow: {
    "@media (max-width: 56rem)": {
      display: "none",
    },
  },
  meta: {
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  menuAnchor: {
    display: "inline-flex",
    alignItems: "center",
    paddingInlineEnd: "0.375rem",
  },
  menuButton: {
    color: colors.mutedForeground,
    fontSize: "1rem",
    lineHeight: 1,
  },
  dim: {
    opacity: 0.45,
  },
  actionStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  toastRegion: {
    position: "fixed",
    insetBlockEnd: "1rem",
    insetInlineEnd: "1rem",
    zIndex: 60,
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    pointerEvents: "none",
  },
});

export interface RowMenuAction {
  key: string;
  label: string;
  destructive?: boolean;
  disabled?: boolean;
  onSelect: () => void;
}

/** Row overflow menu ("⋯") built on the ui-sdk Menu behavior + coatx recipe. */
export function RowMenu({ label, actions }: { label: string; actions: readonly RowMenuAction[] }) {
  const open = atom(false);
  if (actions.length === 0) {
    return null;
  }
  return (
    <span class={stylex.attrs(styles.menuAnchor).class}>
      <Menu open={open()} onOpenChange={(next) => open.set(next)}>
        <MenuTrigger
          class={`${button({ variant: "ghost", size: "iconSm" })} ${stylex.attrs(styles.menuButton).class}`}
          aria-label={label}
        >
          ⋯
        </MenuTrigger>
        <MenuContent class={menuContent()}>
          {actions.map((action) => (
            <MenuItem
              key={action.key}
              class={menuItem({
                destructive: action.destructive === true,
                disabled: action.disabled === true,
              })}
              disabled={action.disabled === true}
              onSelect={() => {
                open.set(false);
                if (action.disabled !== true) {
                  action.onSelect();
                }
              }}
            >
              {action.label}
            </MenuItem>
          ))}
        </MenuContent>
      </Menu>
    </span>
  );
}

/** Deployment rows shared by the overview's recent list and the full list. */
export function DeploymentList({
  rows,
  hrefFor,
  menuActions,
}: {
  rows: readonly DeploymentRow[];
  hrefFor: (row: DeploymentRow) => string;
  menuActions?: (row: DeploymentRow) => readonly RowMenuAction[];
}) {
  return (
    <Rows>
      {rows.map((row) => (
        <li key={row.id} class={stylex.attrs(styles.row).class}>
          <Link
            href={hrefFor(row)}
            class={stylex.attrs(styles.rowLink, styles.rowLinkNarrow).class}
          >
            <span class={stylex.attrs(styles.statusCell).class} title={row.statusLabel}>
              <Dot status={row.status} />
              <span class={stylex.attrs(styles.statusText).class}>{row.statusLabel}</span>
            </span>
            <Mono title={row.sha}>{row.shortSha}</Mono>
            <Truncate title={row.commitMessage === "" ? "No commit message" : row.commitMessage}>
              <span
                class={
                  row.commitMessage === "" ? stylex.attrs(styles.meta, styles.dim).class : undefined
                }
              >
                {row.commitMessage === "" ? "No commit message" : row.commitMessage}
              </span>
            </Truncate>
            <span
              class={stylex.attrs(styles.cell, styles.meta, styles.hideNarrow).class}
              title={row.targetLabel}
            >
              {row.targetLabel}
            </span>
            <span
              class={stylex.attrs(styles.cell, styles.meta, styles.hideNarrow).class}
              title={row.actor}
            >
              {row.actor}
            </span>
            <span class={stylex.attrs(styles.cell, styles.meta).class}>{row.timeLabel}</span>
            <span
              class={stylex.attrs(styles.cell, styles.meta, styles.hideNarrow).class}
              title="Duration"
            >
              {row.durationLabel}
            </span>
          </Link>
          {menuActions === undefined ? null : (
            <div class={stylex.attrs(styles.menuAnchor).class}>
              <RowMenu label={`Actions for ${row.shortSha}`} actions={menuActions(row)} />
            </div>
          )}
        </li>
      ))}
    </Rows>
  );
}

/** One modal confirm shell for deploy mutations. */
export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel,
  busy,
  error,
  destructive,
  confirmDisabled,
  onConfirm,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  description: string;
  confirmLabel: string;
  busy: boolean;
  error: string | null;
  destructive?: boolean;
  confirmDisabled?: boolean;
  onConfirm: () => void;
  onClose: () => void;
  children?: View;
}) {
  if (!open) {
    return null;
  }
  return (
    <Dialog
      open
      onOpenChange={(next) => {
        if (!next && !busy) {
          onClose();
        }
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={dialogContent({ size: "sm" })}>
        <div class={dialogHeader()}>
          <DialogTitle class={dialogTitle()}>{title}</DialogTitle>
          <DialogDescription class={dialogDescription()}>{description}</DialogDescription>
        </div>
        {children === undefined ? null : (
          <div class={stylex.attrs(styles.actionStack).class}>{children}</div>
        )}
        {error === null ? null : (
          <Note tone="destructive" title="Action failed">
            {error}
          </Note>
        )}
        <div class={dialogFooter()}>
          <button
            type="button"
            class={button({ variant: "outline" })}
            disabled={busy}
            onclick={onClose}
          >
            Cancel
          </button>
          <button
            type="button"
            class={button({ variant: destructive === true ? "destructive" : "default" })}
            disabled={busy || confirmDisabled === true}
            onclick={onConfirm}
          >
            {busy ? "Working…" : confirmLabel}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}

export interface Failure {
  status: number;
  code: string;
  message: string;
}

export function failureOf(error: unknown): Failure {
  if (error instanceof RunnerError) {
    return { code: error.code, message: error.message, status: error.status };
  }
  return {
    code: "error",
    message: error instanceof Error ? error.message : String(error),
    status: 0,
  };
}

/** 403 names the missing scope; every other failure keeps its code. */
export function FailureNote({
  failure,
  scope,
  title,
}: {
  failure: Failure | null;
  scope: string;
  title: string;
}) {
  if (failure === null) {
    return null;
  }
  if (failure.status === 403) {
    return (
      <NeedsScope
        status={failure.status}
        code={failure.code}
        message={failure.message}
        scope={scope}
      />
    );
  }
  return (
    <Note tone="destructive" title={title}>
      {failure.code}: {failure.message}
    </Note>
  );
}

export interface ToastMessage {
  id: number;
  text: string;
  tone: "success" | "destructive";
}

/** Page-local notifier: one transient toast message, auto-cleared. */
export function createNotifier() {
  const message = atom<ToastMessage | null>(null);
  let timer: ReturnType<typeof setTimeout> | undefined;
  watch.once(() => () => {
    clearTimeout(timer);
  });
  return {
    message,
    notify(text: string, tone: ToastMessage["tone"] = "success"): void {
      clearTimeout(timer);
      message.set({ id: Date.now(), text, tone });
      timer = setTimeout(() => message.set(null), 4000);
    },
  };
}

export function ToastRegion({ message }: { message: ToastMessage | null }) {
  if (message === null) {
    return null;
  }
  return (
    <div aria-live="polite" class={stylex.attrs(styles.toastRegion).class}>
      <div
        class={`${toastRegion()} ${toast({ variant: message.tone === "destructive" ? "destructive" : "success" })}`}
      >
        <div>
          <p class={toastTitle()}>{message.tone === "destructive" ? "Failed" : "Done"}</p>
          <p class={toastDescription()}>{message.text}</p>
        </div>
      </div>
    </div>
  );
}
