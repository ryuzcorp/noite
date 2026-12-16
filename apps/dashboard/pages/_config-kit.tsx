// Slice-local additions for the config surfaces (environment, domains,
// triggers, CI, settings, replay): layout helpers and the shared confirm
// dialog. Design surfaces stay in `_kit.tsx` / `_ui.tsx`; this file only holds
// what more than one config page composes.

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
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { colors } from "coatx/tokens.stylex";
import type { View } from "ilha";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  tight: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  row: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  formGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(10rem, 1fr))",
    alignItems: "end",
  },
  pad: {
    padding: "0.75rem 1rem",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
    minWidth: 0,
  },
  fieldLabel: {
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  errorText: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.destructive,
    overflowWrap: "anywhere",
  },
  dangerPanel: {
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.destructive,
    borderRadius: "0.625rem",
    backgroundColor: `color-mix(in oklab, ${colors.destructive} 7%, ${colors.card})`,
    overflow: "hidden",
  },
  tokenBox: {
    padding: "0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.muted,
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
    lineHeight: 1.5,
  },
  valueMono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
  },
  muted: {
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
    margin: 0,
  },
});

export function Stack({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.stack).class}>{children}</div>;
}

export function TightStack({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.tight).class}>{children}</div>;
}

export function Actions({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.row).class}>{children}</div>;
}

export function FormGrid({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.formGrid).class}>{children}</div>;
}

export function Pad({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.pad).class}>{children}</div>;
}

export function Field({ label, children }: { label: string; children?: View }) {
  return (
    <label class={stylex.attrs(styles.field).class}>
      <span class={stylex.attrs(styles.fieldLabel).class}>{label}</span>
      {children}
    </label>
  );
}

/** A labelled field shell for controls that are not a single labelable input. */
export function FieldBox({ label, children }: { label: string; children?: View }) {
  return (
    <div class={stylex.attrs(styles.field).class}>
      <span class={stylex.attrs(styles.fieldLabel).class}>{label}</span>
      {children}
    </div>
  );
}

export function ErrorText({ children }: { children?: View }) {
  return <p class={stylex.attrs(styles.errorText).class}>{children}</p>;
}

export function MutedText({ children }: { children?: View }) {
  return <p class={stylex.attrs(styles.muted).class}>{children}</p>;
}

export function DangerPanel({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.dangerPanel).class}>{children}</div>;
}

export function TokenBox({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.tokenBox).class}>{children}</div>;
}

/** Destructive or state-changing confirmation rendered in a coatx dialog. */
export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel = "Confirm",
  busy = false,
  destructive = false,
  error = null,
  confirmDisabled = false,
  onConfirm,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  description?: string;
  confirmLabel?: string;
  busy?: boolean;
  destructive?: boolean;
  error?: string | null;
  confirmDisabled?: boolean;
  onConfirm: () => void;
  onClose: () => void;
  children?: View;
}) {
  return (
    <Dialog
      open={open}
      dismissible={!busy}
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
          {description === undefined ? null : (
            <DialogDescription class={dialogDescription()}>{description}</DialogDescription>
          )}
        </div>
        {children}
        {error === null ? null : <ErrorText>{error}</ErrorText>}
        <div class={dialogFooter()}>
          <button
            type="button"
            class={button({ disabled: busy, variant: "outline" })}
            disabled={busy}
            onclick={onClose}
          >
            Cancel
          </button>
          <button
            type="button"
            class={button({
              disabled: busy || confirmDisabled,
              variant: destructive ? "destructive" : "default",
            })}
            disabled={busy || confirmDisabled}
            onclick={onConfirm}
          >
            {busy ? "Working…" : confirmLabel}
          </button>
        </div>
      </DialogContent>
    </Dialog>
  );
}

/** A controlled dialog for custom forms (import, token creation, delete). */
export function ModalDialog({
  open,
  title,
  description,
  onClose,
  size = "default",
  dismissible = true,
  children,
}: {
  open: boolean;
  title: string;
  description?: string;
  onClose: () => void;
  size?: "sm" | "default" | "lg" | "xl";
  dismissible?: boolean;
  children?: View;
}) {
  return (
    <Dialog
      open={open}
      dismissible={dismissible}
      onOpenChange={(next) => {
        if (!next && dismissible) {
          onClose();
        }
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={dialogContent({ size })}>
        <div class={dialogHeader()}>
          <DialogTitle class={dialogTitle()}>{title}</DialogTitle>
          {description === undefined ? null : (
            <DialogDescription class={dialogDescription()}>{description}</DialogDescription>
          )}
        </div>
        {children}
      </DialogContent>
    </Dialog>
  );
}
