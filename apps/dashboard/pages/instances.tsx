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

import { connectErrorMessage } from "./_lib/connect-errors.ts";

import {
  ConfirmDialog,
  disconnectConsoleInstance,
  ensureConsole,
  FormField,
  PlainInput,
  requestAuthorizeUrl,
  ScopeChips,
} from "./_instance-kit.tsx";
import { Blank, Panel, Section, Status, Truncate } from "./_kit.tsx";
import { loadConsole, readConsoleState, type InstanceSummary } from "./_lib/console.ts";
import { timeAgo } from "./_lib/format.ts";
import { instanceHref } from "./_lib/route.ts";
import { LoadingRows, Note, PageHeader, Row } from "./_ui.tsx";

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
  onOpenChange,
  onUrl,
  onName,
  onConnect,
}: {
  open: boolean;
  url: string;
  name: string;
  working: boolean;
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
              Enter the instance origin. You will approve the connection with a passkey on the
              instance; allow offline access so the console can keep the connection alive.
            </DialogDescription>
          </div>
          <div class={stylex.attrs(styles.dialogForm).class}>
            <FormField id="instance-url" labelText="Instance URL">
              <PlainInput
                id="instance-url"
                value={url}
                type="url"
                placeholder="https://api.noite.now"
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
          </div>
          <div class={dialogFooter()}>
            <DialogClose type="button" class={button({ variant: "outline" })} disabled={working}>
              Cancel
            </DialogClose>
            <button
              type="button"
              class={button()}
              disabled={working || url.trim() === ""}
              onclick={onConnect}
            >
              {working ? "Connecting…" : "Connect instance"}
            </button>
          </div>
        </DialogContent>
      </div>
    </Dialog>
  );
}

function InstanceCard({
  instance,
  working,
  onReconnect,
  onDisconnect,
}: {
  instance: InstanceSummary;
  working: boolean;
  onReconnect: () => void;
  onDisconnect: () => void;
}) {
  const canReconnect = instance.status !== "ok";
  return (
    <article class={`${card()} ${stylex.attrs(styles.card).class}`}>
      <div class={stylex.attrs(styles.cardHead).class}>
        <span class={stylex.attrs(styles.cardName).class}>{instance.displayName}</span>
        <Status status={instance.status} />
      </div>
      <span class={stylex.attrs(styles.origin).class}>{instance.apiOrigin}</span>
      <div class={stylex.attrs(styles.meta).class}>
        <span>{instance.kind}</span>
        <span>last used {timeAgo(instance.lastUsedAt)}</span>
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
            disabled={working}
            onclick={onReconnect}
          >
            Reconnect
          </button>
        ) : null}
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={working}
          onclick={onDisconnect}
        >
          Disconnect
        </button>
      </Row>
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
  const confirmDisconnect = atom<InstanceSummary | null>(null);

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
    working.set(true);
    try {
      const result = await requestAuthorizeUrl("/api/instances", {
        url,
        ...(name === "" ? {} : { name }),
      });
      if (!result.ok) {
        problem.set(result.failure.message);
        return;
      }
      connectOpen.set(false);
      window.location.assign(result.authorizeUrl);
    } finally {
      working.set(false);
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

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Instances"
        description="Connect a Noite instance once. The console refreshes its access server-side so you stay signed in."
        actions={
          <button
            type="button"
            class={button({ size: "sm" })}
            onclick={() => {
              problem.set(null);
              connectOpen.set(true);
            }}
          >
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
                <button
                  type="button"
                  class={button({ size: "sm" })}
                  onclick={() => connectOpen.set(true)}
                >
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
                onReconnect={() => void reconnect(instance.id)}
                onDisconnect={() => confirmDisconnect.set(instance)}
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
        onOpenChange={(open) => connectOpen.set(open)}
        onUrl={(value) => urlInput.set(value)}
        onName={(value) => nameInput.set(value)}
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
        working={working()}
        onOpenChange={(open) => {
          if (!open) {
            confirmDisconnect.set(null);
          }
        }}
        onConfirm={() => void confirmDisconnectNow()}
      />
    </div>
  );
}
