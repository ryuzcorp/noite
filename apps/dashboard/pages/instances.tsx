// Instances: list connected Noite instances, connect a new one (origin +
// display name -> runner consent), reconnect, or disconnect. The console
// server owns every runner token; this page only sees public summaries.
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { atom, watch } from "ilha";

import { stepUpWithPasskey } from "./_lib/auth-client.ts";
import {
  consoleFetch,
  loadConsole,
  readConsoleState,
  type InstanceSummary,
} from "./_lib/console.ts";
import { Note, PageHeader, Row, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  list: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  instanceRow: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    padding: "0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: "var(--border)",
  },
});

interface ConnectErrorBody {
  code?: unknown;
  message?: unknown;
}

async function readFailure(response: Response): Promise<{ code: string; message: string }> {
  let body: ConnectErrorBody = {};
  try {
    body = (await response.json()) as ConnectErrorBody;
  } catch {
    // Non-JSON error.
  }
  const code = typeof body.code === "string" ? body.code : "request_failed";
  const message =
    typeof body.message === "string" && body.message !== ""
      ? body.message
      : `Request answered ${response.status}.`;
  return { code, message };
}

export default function Instances() {
  const state = readConsoleState();
  const urlInput = atom("");
  const nameInput = atom("");
  const working = atom(false);
  const problem = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const retry = atom<
    { kind: "url"; url: string; name: string } | { kind: "instance"; instanceId: string } | null
  >(null);

  watch.once(() => {
    if (typeof location === "undefined") {
      return;
    }
    const query = new URLSearchParams(location.search);
    const message = query.get("connect_message");
    const error = query.get("connect_error");
    if (error !== null) {
      problem.set(message !== null && message !== "" ? message : error);
      const retryInstance = query.get("retry_instance");
      const retryUrl = query.get("retry_url");
      if (retryInstance !== null && retryInstance !== "") {
        retry.set({ kind: "instance", instanceId: retryInstance });
      } else if (retryUrl !== null && retryUrl !== "") {
        urlInput.set(retryUrl);
        nameInput.set(query.get("retry_name") ?? "");
        retry.set({ kind: "url", url: retryUrl, name: query.get("retry_name") ?? "" });
      }
    } else if (query.get("connected") === "1") {
      notice.set("Instance connected.");
    }
    void loadConsole(true);
  });

  async function connect(url: string, name: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const response = await consoleFetch("/api/instances", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ url, name: name === "" ? undefined : name }),
      });
      if (!response.ok) {
        const failure = await readFailure(response);
        problem.set(failure.message);
        return;
      }
      const body = (await response.json()) as { authorizeUrl?: unknown };
      if (typeof body.authorizeUrl !== "string" || body.authorizeUrl === "") {
        problem.set("The console returned no authorize URL.");
        return;
      }
      window.location.assign(body.authorizeUrl);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Connection failed.");
    } finally {
      working.set(false);
    }
  }

  async function reconnect(instanceId: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const response = await consoleFetch(
        `/api/instances/${encodeURIComponent(instanceId)}/reconnect`,
        { method: "POST" },
      );
      if (!response.ok) {
        const failure = await readFailure(response);
        problem.set(failure.message);
        return;
      }
      const body = (await response.json()) as { authorizeUrl?: unknown };
      if (typeof body.authorizeUrl !== "string" || body.authorizeUrl === "") {
        problem.set("The console returned no authorize URL.");
        return;
      }
      window.location.assign(body.authorizeUrl);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Reconnect failed.");
    } finally {
      working.set(false);
    }
  }

  async function disconnect(instanceId: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      let response = await consoleFetch(`/api/instances/${encodeURIComponent(instanceId)}`, {
        method: "DELETE",
      });
      if (response.status === 403) {
        const failure = await readFailure(response);
        if (failure.code === "fresh_auth_required") {
          const step = await stepUpWithPasskey();
          if (!step.ok) {
            problem.set(step.message);
            return;
          }
          response = await consoleFetch(`/api/instances/${encodeURIComponent(instanceId)}`, {
            method: "DELETE",
          });
        }
      }
      if (!response.ok) {
        const failure = await readFailure(response);
        problem.set(failure.message);
        return;
      }
      notice.set("Instance disconnected.");
      await loadConsole(true);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Disconnect failed.");
    } finally {
      working.set(false);
    }
  }

  const pendingRetry = retry();
  const instances = state.instances;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Instances"
        description="Connect a Noite instance once. The console refreshes its access server-side so you stay signed in."
      />
      {problem() === null ? null : (
        <Note tone="destructive" title="Connection problem">
          {problem()}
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
        </Note>
      )}
      {notice() === null ? null : <Note title="Done">{notice()}</Note>}

      <section aria-label="Connect an instance" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Connect an instance</h2>
          <p class={cardDescription()}>
            Enter the instance origin. You will approve the connection with a passkey on the
            instance; allow offline access so the console stays connected.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="instance-url">
                Instance URL
              </label>
              <input
                id="instance-url"
                class={input()}
                type="url"
                placeholder="https://api.noite.now"
                autocomplete="off"
                spellcheck={false}
                value={urlInput()}
                oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="instance-name">
                Display name (optional)
              </label>
              <input
                id="instance-name"
                class={input()}
                type="text"
                autocomplete="off"
                value={nameInput()}
                oninput={(event) => nameInput.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void connect(urlInput().trim(), nameInput().trim())}
              >
                {working() ? "Connecting…" : "Connect instance"}
              </button>
            </Row>
          </div>
        </div>
      </section>

      <section aria-label="Connected instances" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Your instances</h2>
          <p class={cardDescription()}>
            Run <code>noite-runner admin passkey add</code> on the instance if your account has no
            passkey yet.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.list).class}>
            {state.status === "loading" && instances.length === 0 ? (
              <Subtle>Loading instances…</Subtle>
            ) : null}
            {state.status === "ready" && instances.length === 0 ? (
              <Subtle>No instances yet.</Subtle>
            ) : null}
            {instances.map((instance) => (
              <InstanceItem
                key={instance.id}
                instance={instance}
                working={working()}
                onReconnect={() => void reconnect(instance.id)}
                onDisconnect={() => void disconnect(instance.id)}
              />
            ))}
          </div>
        </div>
      </section>
    </div>
  );
}

function statusLabel(instance: InstanceSummary): string {
  if (instance.status === "ok") {
    return "connected";
  }
  return instance.status === "needs_reconnect" ? "needs reconnect" : "unreachable";
}

function InstanceItem({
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
  return (
    <div class={stylex.attrs(styles.instanceRow).class}>
      <Row>
        <strong>{instance.displayName}</strong>
        <span class={badge({ variant: instance.status === "ok" ? "success" : "warning" })}>
          {statusLabel(instance)}
        </span>
        <Subtle>{instance.kind}</Subtle>
      </Row>
      <Subtle>{instance.apiOrigin}</Subtle>
      {instance.scope === "" ? null : <Subtle>Scopes: {instance.scope}</Subtle>}
      {instance.statusMessage === null || instance.statusMessage === "" ? null : (
        <Subtle>{instance.statusMessage}</Subtle>
      )}
      <Row>
        {instance.status === "ok" ? (
          // A document navigation makes the ?i selection visible to the
          // console state loader (GET /api/me?i=...).
          <Link
            href={`/projects?i=${encodeURIComponent(instance.id)}`}
            reloadDocument
            class={button({ size: "sm" })}
          >
            Open
          </Link>
        ) : null}
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={working}
          onclick={onReconnect}
        >
          Reconnect
        </button>
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={working}
          onclick={onDisconnect}
        >
          Disconnect
        </button>
      </Row>
    </div>
  );
}
