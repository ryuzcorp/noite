// Account: signed-in user, passkey management (add/remove), and sign out.
// The console stores passkeys server-side; each passkey signs in the same
// console account and can step up destructive actions within five minutes.
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { atom, watch } from "ilha";

import {
  authClient,
  deletePasskey,
  listPasskeys,
  PasskeyRequestError,
  signOutConsole,
  stepUpWithPasskey,
  type PasskeySummary,
} from "./_lib/auth-client.ts";
import { loadConsole, readConsoleState } from "./_lib/console.ts";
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
    gap: "0.625rem",
  },
  passkeyRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
    padding: "0.625rem 0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: "var(--border)",
  },
});

interface PasskeyAuthFailure {
  code: string;
  message: string;
  status: number;
}

function passkeyFailure(result: { data: unknown; error: unknown }): PasskeyAuthFailure | null {
  if (result.data) {
    return null;
  }
  const error = result.error;
  if (typeof error !== "object" || error === null) {
    return { code: "", message: "Passkey request failed.", status: 0 };
  }
  const record = error as { code?: unknown; message?: unknown; status?: unknown };
  return {
    code: typeof record.code === "string" ? record.code : "",
    message: typeof record.message === "string" ? record.message : "Passkey request failed.",
    status: typeof record.status === "number" ? record.status : 0,
  };
}

function passkeyLabel(passkey: PasskeySummary): string {
  if (typeof passkey.name === "string" && passkey.name.trim() !== "") {
    return passkey.name.trim();
  }
  return `Passkey ${passkey.id.slice(0, 8)}`;
}

function passkeyDate(passkey: PasskeySummary): string {
  if (passkey.createdAt === undefined || passkey.createdAt === null) {
    return "";
  }
  const time = new Date(passkey.createdAt).getTime();
  return Number.isFinite(time) ? new Date(time).toISOString().slice(0, 10) : "";
}

export default function Account() {
  const state = readConsoleState();
  const passkeys = atom<PasskeySummary[] | null>(null);
  const passkeyName = atom("");
  const working = atom(false);
  const problem = atom<string | null>(null);
  const notice = atom<string | null>(null);

  async function refreshPasskeys(): Promise<void> {
    try {
      passkeys.set(await listPasskeys());
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not load passkeys.");
    }
  }

  watch.once(() => {
    void loadConsole(true);
    void refreshPasskeys();
  });

  async function addPasskey(): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const name = passkeyName().trim();
      let result = await authClient.passkey.addPasskey({ name: name === "" ? undefined : name });
      let failure = passkeyFailure(result);
      if (
        failure !== null &&
        (failure.code === "SESSION_NOT_FRESH" ||
          failure.code === "SESSION_REQUIRED" ||
          failure.status === 401 ||
          failure.status === 403)
      ) {
        const step = await stepUpWithPasskey();
        if (!step.ok) {
          problem.set(step.message);
          return;
        }
        result = await authClient.passkey.addPasskey({ name: name === "" ? undefined : name });
        failure = passkeyFailure(result);
      }
      if (!result.data) {
        problem.set(failure?.message ?? "Could not add the passkey.");
        return;
      }
      passkeyName.set("");
      notice.set("Passkey added.");
      await refreshPasskeys();
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not add the passkey.");
    } finally {
      working.set(false);
    }
  }

  async function removePasskey(id: string): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      try {
        await deletePasskey(id);
      } catch (error) {
        if (!(error instanceof PasskeyRequestError) || error.code !== "fresh_auth_required") {
          throw error;
        }
        const step = await stepUpWithPasskey();
        if (!step.ok) {
          problem.set(step.message);
          return;
        }
        await deletePasskey(id);
      }
      notice.set("Passkey removed.");
      await refreshPasskeys();
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not remove the passkey.");
    } finally {
      working.set(false);
    }
  }

  async function signOut(): Promise<void> {
    working.set(true);
    problem.set(null);
    try {
      await signOutConsole();
      window.location.assign("/login");
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Sign out failed.");
      working.set(false);
    }
  }

  const user = state.user;
  const rows = passkeys();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader title="Account" description="Your console identity, passkeys, and session." />
      {problem() === null ? null : (
        <Note tone="destructive" title="Account problem">
          {problem()}
        </Note>
      )}
      {notice() === null ? null : <Note title="Done">{notice()}</Note>}

      <section aria-label="Profile" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>{user?.name ?? "Console account"}</h2>
          <p class={cardDescription()}>{user?.email ?? "Loading account…"}</p>
        </div>
        <div class={cardContent()}>
          <Row>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={working()}
              onclick={() => void signOut()}
            >
              Sign out
            </button>
          </Row>
        </div>
      </section>

      <section aria-label="Passkeys" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Passkeys</h2>
          <p class={cardDescription()}>
            Register more than one passkey so a lost device does not lock you out. Adding a passkey
            asks for a fresh passkey check.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.list).class}>
            {rows === null ? <Subtle>Loading passkeys…</Subtle> : null}
            {rows !== null && rows.length === 0 ? <Subtle>No passkeys registered.</Subtle> : null}
            {(rows ?? []).map((passkey) => (
              <div key={passkey.id} class={stylex.attrs(styles.passkeyRow).class}>
                <div>
                  <strong>{passkeyLabel(passkey)}</strong>
                  <div class={stylex.attrs(styles.field).class}>
                    <Subtle>
                      {passkeyDate(passkey) === "" ? "registered" : `added ${passkeyDate(passkey)}`}
                      {passkey.backedUp === true ? " · synced" : ""}
                    </Subtle>
                  </div>
                </div>
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  disabled={working() || (rows?.length ?? 0) <= 1}
                  onclick={() => void removePasskey(passkey.id)}
                >
                  Remove
                </button>
              </div>
            ))}
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="passkey-name">
                New passkey name
              </label>
              <input
                id="passkey-name"
                class={input()}
                type="text"
                autocomplete="off"
                placeholder="Laptop"
                value={passkeyName()}
                oninput={(event) => passkeyName.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void addPasskey()}
              >
                {working() ? "Waiting for passkey…" : "Add passkey"}
              </button>
            </Row>
          </div>
        </div>
      </section>
    </div>
  );
}
