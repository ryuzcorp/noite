// Instances: connected Noite instance cards with status, the Connect
// instance flow (URL -> runner authorize redirect), reconnect for
// needs_reconnect rows, and disconnect with a confirm dialog.

import { Link } from "@ilha/void";
import {
  Dialog,
  DialogBackdrop,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card } from "coatx/card";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { connectErrorMessage } from "./_console/connect-errors.ts";

import { ensureConsole, FormField, PlainInput, ScopeChips } from "./_instance/ui.tsx";
import { ConfirmDialog } from "./_shared/ui/feedback.tsx";
import {
  consoleFailure,
  disconnectConsoleInstance,
  requestAuthorizeUrl,
} from "./_console/registry.ts";
import {
  Blank,
  Panel,
  Section,
  Status,
  Truncate,
  LoadingRows,
  Note,
  PageHeader,
  Row,
} from "./_shared/ui/ui.tsx";
import {
  consoleFetch,
  loadConsole,
  readConsoleState,
  renameInstance,
  type InstanceSummary,
} from "./_console/console.ts";
import { timeAgo } from "./_shared/runner/format.ts";
import { instanceHref } from "./_console/route.ts";
import { beginStepUp } from "./_console/step-up.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  grid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fill, minmax(20rem, 1fr))",
    gap: "0.75rem",
  },
  card: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    padding: "0.875rem",
    color: colors.foreground,
    minWidth: 0,
  },
  cardHead: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
    minWidth: 0,
  },
  cardName: {
    fontSize: "0.9375rem",
    fontWeight: 600,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  origin: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
  },
  meta: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  dialogForm: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  hint: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  renameForm: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  renameError: {
    fontSize: "0.75rem",
    color: colors.destructive,
  },
});

interface RetryState {
  kind: "url" | "instance";
  url: string;
  name: string;
  instanceId: string;
}

function ConnectDialog({
  open,
  url,
  name,
  working,
  problem,
  onOpenChange,
  onUrl,
  onName,
  onConnect,
}: {
  open: boolean;
  url: string;
  name: string;
  working: boolean;
  problem: string | null;
  onOpenChange: (open: boolean) => void;
  onUrl: (value: string) => void;
  onName: (value: string) => void;
  onConnect: () => void;
}) {
  return (
    <Dialog open={open} onOpenChange={(next) => onOpenChange(next)}>
      <div>
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={dialogContent()}>
          <div class={dialogHeader()}>
            <DialogTitle class={dialogTitle()}>Connect an instance</DialogTitle>
            <DialogDescription class={dialogDescription()}>
              Enter the address of your Noite instance. You will approve the connection on the
              instance with your passkey.
            </DialogDescription>
          </div>
          <form
            class={stylex.attrs(styles.dialogForm).class}
            onsubmit={(event) => {
              event.preventDefault();
              if (working || url.trim() === "") {
                return;
              }
              onConnect();
            }}
          >
            {problem === null ? null : (
              <Note tone="destructive" title="Connection problem">
                {problem}
              </Note>
            )}
            <FormField id="instance-url" labelText="Instance URL">
              <PlainInput
                id="instance-url"
                value={url}
                type="text"
                placeholder="noite.example.com"
                onInput={onUrl}
              />
            </FormField>
            <FormField id="instance-name" labelText="Display name (optional)">
              <PlainInput
                id="instance-name"
                value={name}
                placeholder="Production"
                onInput={onName}
              />
            </FormField>
            <div class={dialogFooter()}>
              <DialogClose type="button" class={button({ variant: "outline" })} disabled={working}>
                Cancel
              </DialogClose>
              <button type="submit" class={button()} disabled={working || url.trim() === ""}>
                {working ? "Connecting…" : "Connect instance"}
              </button>
            </div>
          </form>
        </DialogContent>
      </div>
    </Dialog>
  );
}

function InstanceCard({
  instance,
  working,
  toggling,
  lastSignin,
  renaming,
  renameDraft,
  renameError,
  renameBusy,
  onReconnect,
  onDisconnect,
  onStartRename,
  onRenameDraft,
  onSaveRename,
  onCancelRename,
  onToggleSignin,
}: {
  instance: InstanceSummary;
  working: boolean;
  toggling: boolean;
  lastSignin: boolean;
  renaming: boolean;
  renameDraft: string;
  renameError: string | null;
  renameBusy: boolean;
  onReconnect: () => void;
  onDisconnect: () => void;
  onStartRename: () => void;
  onRenameDraft: (value: string) => void;
  onSaveRename: () => void;
  onCancelRename: () => void;
  onToggleSignin: () => void;
}) {
  const canReconnect = instance.status !== "ok";
  const busy = working || toggling || renameBusy;
  const renameInputId = `instance-name-${instance.id}`;
  return (
    <article class={`${card()} ${stylex.attrs(styles.card).class}`}>
      <div class={stylex.attrs(styles.cardHead).class}>
        <span class={stylex.attrs(styles.cardName).class}>{instance.displayName}</span>
        <Status status={instance.status} />
      </div>
      <span class={stylex.attrs(styles.origin).class}>{instance.apiOrigin}</span>
      {renaming ? (
        <form
          class={stylex.attrs(styles.renameForm).class}
          onsubmit={(event) => {
            event.preventDefault();
            if (renameBusy || working) {
              return;
            }
            onSaveRename();
          }}
        >
          <FormField id={renameInputId} labelText="Display name">
            <PlainInput
              id={renameInputId}
              value={renameDraft}
              placeholder="Production"
              onInput={onRenameDraft}
            />
          </FormField>
          {renameError === null ? null : (
            <span class={stylex.attrs(styles.renameError).class} role="alert">
              {renameError}
            </span>
          )}
          <Row>
            <button type="submit" class={button({ size: "sm" })} disabled={renameBusy || working}>
              {renameBusy ? "Saving…" : "Save"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline", size: "sm" })}
              disabled={renameBusy}
              onclick={onCancelRename}
            >
              Cancel
            </button>
          </Row>
        </form>
      ) : null}
      <div class={stylex.attrs(styles.meta).class}>
        <span>{instance.kind}</span>
        <span>last used {timeAgo(instance.lastUsedAt)}</span>
        {instance.signinEnabled ? (
          <span class={badge({ variant: "outline" })}>Sign-in enabled</span>
        ) : null}
      </div>
      <ScopeChips scopes={instance.scopes} />
      {instance.statusMessage === null || instance.statusMessage === "" ? null : (
        <Truncate title={instance.statusMessage}>{instance.statusMessage}</Truncate>
      )}
      <Row>
        {instance.status === "ok" ? (
          <Link href={instanceHref(instance.id)} reloadDocument class={button({ size: "sm" })}>
            Open
          </Link>
        ) : null}
        {canReconnect ? (
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            disabled={busy}
            onclick={onReconnect}
          >
            Reconnect
          </button>
        ) : null}
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={busy || renaming}
          aria-label={`Rename ${instance.displayName}`}
          onclick={onStartRename}
        >
          Rename
        </button>
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={busy || lastSignin}
          aria-label={`${instance.signinEnabled ? "Disable" : "Enable"} sign-in on ${instance.displayName}`}
          onclick={onToggleSignin}
        >
          {toggling ? "Updating…" : instance.signinEnabled ? "Disable sign-in" : "Enable sign-in"}
        </button>
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={busy}
          onclick={onDisconnect}
        >
          Disconnect
        </button>
      </Row>
      {lastSignin ? (
        <span class={stylex.attrs(styles.hint).class}>
          At least one instance must allow sign-in.
        </span>
      ) : null}
    </article>
  );
}

export default function Instances() {
  ensureConsole();
  const state = readConsoleState();
  const urlInput = atom("");
  const nameInput = atom("");
  const working = atom(false);
  const problem = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const retry = atom<RetryState | null>(null);
  const connectOpen = atom(false);
  const dialogProblem = atom<string | null>(null);
  const confirmDisconnect = atom<InstanceSummary | null>(null);
  const togglingId = atom<string | null>(null);
  const renamingId = atom<string | null>(null);
  const renameDraft = atom("");
  const renameError = atom<string | null>(null);
  const renameBusy = atom(false);

  watch.once(() => {
    if (typeof location !== "undefined") {
      const query = new URLSearchParams(location.search);
      const error = query.get("connect_error");
      if (error !== null) {
        // Only the error code is trusted; copy is fixed and nothing else from
        // the query string is reflected (connect-errors.ts).
        problem.set(connectErrorMessage(error));
        const retryInstance = query.get("retry_instance");
        if (retryInstance !== null && retryInstance !== "") {
          retry.set({
            kind: "instance",
            instanceId: retryInstance,
            url: "",
            name: "",
          });
        }
      } else if (query.get("connected") === "1") {
        notice.set("Instance connected.");
      }
    }
    void loadConsole(true);
  });

  async function connect(url: string, name: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    dialogProblem.set(null);
    working.set(true);
    try {
      const result = await requestAuthorizeUrl("/api/instances", {
        url,
        ...(name === "" ? {} : { name }),
      });
      if (!result.ok) {
        if (connectOpen()) {
          dialogProblem.set(result.failure.message);
        } else {
          problem.set(result.failure.message);
        }
        return;
      }
      connectOpen.set(false);
      window.location.assign(result.authorizeUrl);
    } finally {
      working.set(false);
    }
  }

  function openConnectDialog(): void {
    problem.set(null);
    dialogProblem.set(null);
    connectOpen.set(true);
  }

  function startRename(instance: InstanceSummary): void {
    problem.set(null);
    notice.set(null);
    renamingId.set(instance.id);
    renameDraft.set(instance.displayName);
    renameError.set(null);
  }

  function cancelRename(): void {
    renamingId.set(null);
    renameError.set(null);
  }

  async function saveRename(instance: InstanceSummary): Promise<void> {
    if (renameBusy()) {
      return;
    }
    const trimmed = renameDraft().trim();
    if (trimmed.length < 1 || trimmed.length > 80) {
      renameError.set("Enter a display name between 1 and 80 characters.");
      return;
    }
    renameBusy.set(true);
    renameError.set(null);
    try {
      await renameInstance(instance.id, trimmed);
      renamingId.set(null);
      await loadConsole(true);
    } catch (error) {
      renameError.set(error instanceof Error ? error.message : "Could not rename the instance.");
    } finally {
      renameBusy.set(false);
    }
  }

  async function toggleSignin(instance: InstanceSummary, enabled: boolean): Promise<void> {
    if (togglingId() !== null) {
      return;
    }
    togglingId.set(instance.id);
    problem.set(null);
    notice.set(null);
    try {
      const response = await consoleFetch(`/api/instances/${encodeURIComponent(instance.id)}`, {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ signinEnabled: enabled }),
      });
      if (response.status === 403) {
        const failure = await consoleFailure(response);
        if (failure.code === "fresh_auth_required") {
          const stepUpInstance = instance.signinEnabled
            ? instance
            : state.instances.find((item) => item.signinEnabled);
          if (stepUpInstance === undefined) {
            problem.set("Enable sign-in on an instance first.");
            return;
          }
          try {
            await beginStepUp({ instanceId: stepUpInstance.id, next: "/instances" });
          } catch (error) {
            problem.set(error instanceof Error ? error.message : "Verification failed.");
          }
          return;
        }
        problem.set(failure.message);
        return;
      }
      if (!response.ok) {
        const failure = await consoleFailure(response);
        problem.set(failure.message);
        return;
      }
      await loadConsole(true);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not update sign-in.");
    } finally {
      togglingId.set(null);
    }
  }

  async function reconnect(instanceId: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const result = await requestAuthorizeUrl(
        `/api/instances/${encodeURIComponent(instanceId)}/reconnect`,
      );
      if (!result.ok) {
        problem.set(result.failure.message);
        return;
      }
      window.location.assign(result.authorizeUrl);
    } finally {
      working.set(false);
    }
  }

  async function confirmDisconnectNow(): Promise<void> {
    const target = confirmDisconnect();
    if (target === null) {
      return;
    }
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const result = await disconnectConsoleInstance(target.id);
      confirmDisconnect.set(null);
      if (!result.ok) {
        problem.set(result.failure.message);
        return;
      }
      if (result.signedOut) {
        notice.set("Account removed. Signing out.");
        window.location.assign("/login");
        return;
      }
      notice.set("Instance disconnected.");
      await loadConsole(true);
    } finally {
      working.set(false);
    }
  }

  const instances = state.instances;
  const pendingRetry = retry();
  const pendingDisconnect = confirmDisconnect();
  const enabledCount = instances.filter((instance) => instance.signinEnabled).length;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Instances"
        description="Connect a Noite instance once. The console refreshes its access server-side so you stay signed in."
        actions={
          <button type="button" class={button({ size: "sm" })} onclick={openConnectDialog}>
            Connect instance
          </button>
        }
      />

      {problem() === null ? null : (
        <Note tone="destructive" title="Connection problem">
          <div class={stylex.attrs(styles.stack).class}>
            <span>{problem()}</span>
            {pendingRetry === null ? null : (
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  disabled={working()}
                  onclick={() => {
                    if (pendingRetry.kind === "instance") {
                      void reconnect(pendingRetry.instanceId);
                    } else {
                      void connect(pendingRetry.url, pendingRetry.name);
                    }
                  }}
                >
                  Retry
                </button>
              </Row>
            )}
          </div>
        </Note>
      )}
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}

      <Section
        title="Connected instances"
        aside={<span>{instances.length === 0 ? "none" : `${instances.length} total`}</span>}
      >
        {state.status === "loading" && instances.length === 0 ? (
          <LoadingRows count={2} />
        ) : state.status === "error" && instances.length === 0 ? (
          <Note tone="destructive" title="Cannot load instances">
            {state.error ?? "Console state unavailable."}
          </Note>
        ) : instances.length === 0 ? (
          <Panel>
            <Blank
              text="No instances connected yet. Add one once; the console keeps the connection alive."
              action={
                <button type="button" class={button({ size: "sm" })} onclick={openConnectDialog}>
                  Connect instance
                </button>
              }
            />
          </Panel>
        ) : (
          <div class={stylex.attrs(styles.grid).class}>
            {instances.map((instance) => (
              <InstanceCard
                key={instance.id}
                instance={instance}
                working={working()}
                toggling={togglingId() === instance.id}
                lastSignin={instance.signinEnabled && enabledCount <= 1}
                renaming={renamingId() === instance.id}
                renameDraft={renameDraft()}
                renameError={renamingId() === instance.id ? renameError() : null}
                renameBusy={renameBusy()}
                onReconnect={() => void reconnect(instance.id)}
                onDisconnect={() => confirmDisconnect.set(instance)}
                onStartRename={() => startRename(instance)}
                onRenameDraft={(value) => {
                  renameDraft.set(value);
                  renameError.set(null);
                }}
                onSaveRename={() => void saveRename(instance)}
                onCancelRename={cancelRename}
                onToggleSignin={() => void toggleSignin(instance, !instance.signinEnabled)}
              />
            ))}
          </div>
        )}
      </Section>

      <ConnectDialog
        open={connectOpen()}
        url={urlInput()}
        name={nameInput()}
        working={working()}
        problem={dialogProblem()}
        onOpenChange={(open) => {
          connectOpen.set(open);
          if (open) {
            dialogProblem.set(null);
          }
        }}
        onUrl={(value) => {
          urlInput.set(value);
          dialogProblem.set(null);
        }}
        onName={(value) => {
          nameInput.set(value);
          dialogProblem.set(null);
        }}
        onConnect={() => void connect(urlInput().trim(), nameInput().trim())}
      />

      <ConfirmDialog
        open={pendingDisconnect !== null}
        title={instances.length <= 1 ? "Disconnect and sign out?" : "Disconnect instance?"}
        description={
          pendingDisconnect === null
            ? ""
            : instances.length <= 1
              ? `This is your only connected instance. Disconnecting deletes your console account and all its sessions, and signs you out. You can sign in again with ${pendingDisconnect.displayName}'s passkey.`
              : `The console revokes its refresh token and deletes the vaulted tokens for ${pendingDisconnect.displayName}. You can reconnect later.`
        }
        confirmLabel={instances.length <= 1 ? "Disconnect and sign out" : "Disconnect"}
        destructive
        busy={working()}
        onClose={() => confirmDisconnect.set(null)}
        onConfirm={() => void confirmDisconnectNow()}
      />
    </div>
  );
}
