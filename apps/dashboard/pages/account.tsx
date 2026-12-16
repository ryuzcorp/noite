// Account: signed-in console identity, passkey management (add/remove with a
// fresh passkey step-up), and sign out.

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { atom, watch } from "ilha";

import { ConfirmDialog, DetailGrid, FormField, PlainInput } from "./_instance-kit.tsx";
import { Blank, Muted, Panel, Section } from "./_kit.tsx";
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
import { LoadingRows, Note, PageHeader, Row, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  pad: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "0.875rem 1rem",
  },
  addRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "flex-end",
    gap: "0.5rem",
  },
  passkeyName: {
    fontWeight: 600,
    color: colors.foreground,
  },
  syncedBadge: {
    marginInlineStart: "0.4rem",
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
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
  const confirmRemove = atom<PasskeySummary | null>(null);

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

  async function removePasskeyById(id: string): Promise<void> {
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
      confirmRemove.set(null);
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
  const pending = confirmRemove();
  const canRemove = (rows?.length ?? 0) > 1;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader title="Account" description="Your console identity, passkeys, and session." />

      {problem() === null ? null : (
        <Note tone="destructive" title="Account problem">
          {problem()}
        </Note>
      )}
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}

      <Section title="Profile">
        <Panel>
          <DetailGrid
            items={[
              { label: "Name", value: user?.name ?? "Loading account…" },
              { label: "Email", value: user?.email ?? "Loading account…" },
            ]}
          />
          <div class={stylex.attrs(styles.pad).class}>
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
        </Panel>
      </Section>

      <Section
        title="Passkeys"
        aside={<span>{rows === null ? "loading" : `${rows.length} registered`}</span>}
      >
        <Panel>
          <div class={stylex.attrs(styles.pad).class}>
            <Subtle>
              Register more than one passkey so a lost device does not lock you out. Adding or
              removing a passkey asks for a fresh passkey check.
            </Subtle>
            <div class={stylex.attrs(styles.addRow).class}>
              <FormField id="passkey-name" labelText="New passkey name">
                <PlainInput
                  id="passkey-name"
                  value={passkeyName()}
                  placeholder="Laptop"
                  onInput={(value) => passkeyName.set(value)}
                />
              </FormField>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void addPasskey()}
              >
                {working() ? "Waiting for passkey…" : "Add passkey"}
              </button>
            </div>
          </div>
        </Panel>

        {rows === null ? (
          problem() === null ? (
            <LoadingRows count={2} />
          ) : null
        ) : rows.length === 0 ? (
          <Panel>
            <Blank text="No passkeys registered." />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Passkey</th>
                    <th class={tableHead()}>Added</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {rows.map((passkey) => (
                    <tr key={passkey.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <span class={stylex.attrs(styles.passkeyName).class}>
                          {passkeyLabel(passkey)}
                        </span>
                        {passkey.backedUp === true ? (
                          <span
                            class={`${badge({ variant: "outline" })} ${stylex.attrs(styles.syncedBadge).class}`}
                          >
                            synced
                          </span>
                        ) : null}
                      </td>
                      <td class={tableCell()}>
                        <Muted>
                          {passkeyDate(passkey) === "" ? "registered" : passkeyDate(passkey)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={working() || !canRemove}
                          onclick={() => confirmRemove.set(passkey)}
                        >
                          Remove
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
        {!canRemove && rows !== null && rows.length === 1 ? (
          <Muted>The last passkey cannot be removed.</Muted>
        ) : null}
      </Section>

      <ConfirmDialog
        open={pending !== null}
        title="Remove passkey?"
        description={
          pending === null
            ? ""
            : `You will no longer be able to sign in with ${passkeyLabel(pending)}.`
        }
        confirmLabel="Remove passkey"
        destructive
        working={working()}
        onOpenChange={(open) => {
          if (!open) {
            confirmRemove.set(null);
          }
        }}
        onConfirm={() => {
          const target = confirmRemove();
          if (target !== null) {
            void removePasskeyById(target.id);
          }
        }}
      />
    </div>
  );
}
