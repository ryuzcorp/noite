// Shared feedback primitives: one confirm dialog, one modal dialog, and one
// failure mapping/note. Every context imports these from here — never
// redefine them per kit.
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

import { RunnerError } from "../runner/transport.ts";
import { NeedsScope, Note } from "./ui.tsx";

const styles = stylex.create({
  errorText: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.destructive,
    overflowWrap: "anywhere",
  },
});

export function ErrorText({ children }: { children?: View }) {
  return <p class={stylex.attrs(styles.errorText).class}>{children}</p>;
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

// --- Failure mapping ----------------------------------------------------------

export interface Failure {
  status: number;
  code: string;
  message: string;
  retryAfterMs?: number | null;
}

/** Map any runner-call failure to a renderable `Failure` (`null` when there
 * is no failure). Runner errors keep their status/code (plus the shed-load
 * `Retry-After` hint); anything else keeps its code when it has one. */
export function failureOf(error: unknown): Failure | null {
  if (error === null || error === undefined) {
    return null;
  }
  if (error instanceof RunnerError) {
    return {
      status: error.status,
      code: error.code,
      message: error.message,
      retryAfterMs: error.retryAfterMs,
    };
  }
  if (typeof error === "object") {
    const record = error as Record<string, unknown>;
    const status = typeof record["status"] === "number" ? record["status"] : 0;
    const code = typeof record["code"] === "string" ? record["code"] : "error";
    const message =
      error instanceof Error
        ? error.message
        : typeof record["message"] === "string"
          ? record["message"]
          : String(error);
    const retryAfterMs = typeof record["retryAfterMs"] === "number" ? record["retryAfterMs"] : null;
    return { status, code, message, retryAfterMs };
  }
  return { status: 0, code: "error", message: String(error) };
}

/** Render a failure: 503 `transfer_busy`/`mutation_busy` is a shed-load
 * retryable (the runner sends `Retry-After`), every other 403 names the
 * scope to pair with, and anything else keeps its code. */
export function FailureNote({
  error,
  scope,
  title = "Request failed",
}: {
  error: unknown;
  scope: string;
  title?: string;
}) {
  const failure = failureOf(error);
  if (failure === null) {
    return null;
  }
  if (
    failure.status === 503 &&
    (failure.code === "transfer_busy" || failure.code === "mutation_busy")
  ) {
    const seconds =
      failure.retryAfterMs === null || failure.retryAfterMs === undefined
        ? null
        : Math.ceil(failure.retryAfterMs / 1000);
    return (
      <Note tone="warning" title="Runner busy — retryable">
        {failure.message}{" "}
        {seconds === null
          ? "The runner is shedding load; wait a moment and retry."
          : `The runner is shedding load; retry in about ${seconds} second${seconds === 1 ? "" : "s"}.`}
      </Note>
    );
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
