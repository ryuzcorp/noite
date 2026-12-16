// Console accounts section rendered on the Members page for console admins:
// current console accounts with roles, pending invitations with revoke, an
// invite form that shows the one-time /signup?invite= link, and the
// open-registration switch (off by default).

import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { switchRoot, switchThumb } from "coatx/switch";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { CodeBlock, PanelPad } from "./_instance-kit.tsx";
import { Blank, Muted, Panel, Section } from "./_kit.tsx";
import {
  inviteConsoleAccount,
  listConsoleAccounts,
  revokeConsoleInvitation,
  setConsoleOpenRegistration,
  type ConsoleAccountsOverview,
  type ConsoleInvitation,
} from "./_lib/console-accounts.ts";
import type { AccountRole } from "./_lib/console.ts";
import { absoluteTime, timeAgo } from "./_lib/format.ts";
import { LoadingRows, Note, Row } from "./_ui.tsx";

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
  inviteForm: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  formRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "flex-end",
    gap: "0.75rem",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
    minWidth: "12rem",
    flexGrow: 1,
  },
  cell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  name: {
    fontWeight: 600,
    color: colors.foreground,
  },
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
  },
  switchRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.625rem",
    fontSize: "0.875rem",
    color: colors.foreground,
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

export function ConsoleAccountsSection() {
  const overview = atom<ConsoleAccountsOverview | null>(null);
  const loading = atom(true);
  const problem = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const inviteEmail = atom("");
  const inviteRole = atom<AccountRole>("member");
  const creating = atom(false);
  const inviteLink = atom<string | null>(null);
  const copied = atom(false);
  const workingInvite = atom<string | null>(null);
  const toggling = atom(false);

  async function refresh(): Promise<void> {
    loading.set(true);
    problem.set(null);
    try {
      overview.set(await listConsoleAccounts());
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not load console accounts.");
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void refresh();
  });

  async function createInvite(): Promise<void> {
    notice.set(null);
    problem.set(null);
    inviteLink.set(null);
    if (inviteEmail().trim() === "") {
      problem.set("Enter an email address to invite.");
      return;
    }
    creating.set(true);
    try {
      const created = await inviteConsoleAccount(inviteEmail().trim(), inviteRole());
      const path = created.inviteUrl;
      const link = typeof location === "undefined" ? path : `${location.origin}${path}`;
      inviteLink.set(link);
      copyLink(link);
      notice.set(`Invitation created for ${created.invitation.email}.`);
      inviteEmail.set("");
      overview.set(await listConsoleAccounts());
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not create the invitation.");
    } finally {
      creating.set(false);
    }
  }

  function copyLink(link: string): void {
    if (typeof navigator !== "undefined" && navigator.clipboard !== undefined) {
      void navigator.clipboard
        .writeText(link)
        .then(() => copied.set(true))
        .catch(() => copied.set(false));
    }
  }

  async function revoke(invitation: ConsoleInvitation): Promise<void> {
    notice.set(null);
    problem.set(null);
    workingInvite.set(invitation.id);
    try {
      await revokeConsoleInvitation(invitation.id);
      notice.set(`Invitation for ${invitation.email} revoked.`);
      overview.set(await listConsoleAccounts());
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not revoke the invitation.");
    } finally {
      workingInvite.set(null);
    }
  }

  async function toggleOpenRegistration(enabled: boolean): Promise<void> {
    notice.set(null);
    problem.set(null);
    toggling.set(true);
    try {
      const applied = await setConsoleOpenRegistration(enabled);
      const current = overview();
      if (current !== null) {
        overview.set({ ...current, openRegistration: applied });
      }
      notice.set(applied ? "Open registration enabled." : "Open registration disabled.");
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not change open registration.");
    } finally {
      toggling.set(false);
    }
  }

  const data = overview();
  const accounts = data?.accounts ?? [];
  const invitations = data?.invitations ?? [];
  const openRegistration = data?.openRegistration === true;
  const pendingLink = inviteLink();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      {problem() === null ? null : (
        <Note tone="destructive" title="Console account problem">
          {problem()}
        </Note>
      )}
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}
      {pendingLink === null ? null : (
        <Note tone="success" title="Invitation link: copy it now">
          <div class={stylex.attrs(styles.inviteForm).class}>
            <CodeBlock label="Signup link" text={pendingLink} />
            <span class={stylex.attrs(styles.hint).class}>
              This link is shown once and carries the one-time token. It opens /signup with the
              invited email.
            </span>
            <Row>
              <button
                type="button"
                class={button({ variant: "outline", size: "sm" })}
                onclick={() => copyLink(pendingLink)}
              >
                {copied() ? "Copied" : "Copy link"}
              </button>
              <button
                type="button"
                class={button({ variant: "ghost", size: "sm" })}
                onclick={() => {
                  copied.set(false);
                  inviteLink.set(null);
                }}
              >
                Dismiss
              </button>
            </Row>
          </div>
        </Note>
      )}

      <Section
        title="Console accounts"
        aside={<span>{loading() && data === null ? "loading" : `${accounts.length} total`}</span>}
      >
        <Panel>
          {loading() && data === null ? (
            <PanelPad>
              <LoadingRows count={3} />
            </PanelPad>
          ) : accounts.length === 0 ? (
            <Blank text="No console accounts found." />
          ) : (
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Account</th>
                    <th class={tableHead()}>Role</th>
                    <th class={tableHead()}>Created</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {accounts.map((account) => (
                    <tr key={account.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cell).class}>
                          <span class={stylex.attrs(styles.name).class}>{account.name}</span>
                          <span class={stylex.attrs(styles.mono).class}>{account.email}</span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <span
                          class={badge({
                            variant: account.role === "admin" ? "default" : "outline",
                          })}
                        >
                          {account.role}
                        </span>
                      </td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(account.createdAt)}>
                          {timeAgo(account.createdAt)}
                        </Muted>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Panel>

        <Panel>
          <PanelPad>
            <div class={stylex.attrs(styles.switchRow).class}>
              <Switch
                checked={openRegistration}
                disabled={toggling()}
                onCheckedChange={(checked) => void toggleOpenRegistration(checked)}
                class={(state) => switchRoot({ checked: state.checked })}
              >
                <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
              </Switch>
              <span>Open registration</span>
              <Muted>{openRegistration ? "On" : "Off (default)"}</Muted>
            </div>
            <p class={stylex.attrs(styles.hint).class}>
              When on, anyone with the signup link can create a member account with a passkey. When
              off, only invited emails can sign up, and new invitations choose their role.
            </p>
          </PanelPad>
        </Panel>

        <Panel>
          <PanelPad>
            <div class={stylex.attrs(styles.inviteForm).class}>
              <div class={stylex.attrs(styles.formRow).class}>
                <div class={stylex.attrs(styles.field).class}>
                  <label class={label()} for="console-invite-email">
                    Invite email
                  </label>
                  <input
                    id="console-invite-email"
                    class={input()}
                    type="email"
                    autocomplete="off"
                    placeholder="teammate@example.com"
                    value={inviteEmail()}
                    oninput={(event) => inviteEmail.set((event.target as HTMLInputElement).value)}
                  />
                </div>
                <div class={stylex.attrs(styles.field).class}>
                  <label class={label()} for="console-invite-role">
                    Role
                  </label>
                  <select
                    id="console-invite-role"
                    class={input()}
                    value={inviteRole()}
                    onchange={(event) =>
                      inviteRole.set((event.target as HTMLSelectElement).value as AccountRole)
                    }
                  >
                    <option value="member">member</option>
                    <option value="admin">admin</option>
                  </select>
                </div>
                <button
                  type="button"
                  class={button()}
                  disabled={creating()}
                  onclick={() => void createInvite()}
                >
                  {creating() ? "Creating…" : "Create invitation"}
                </button>
              </div>
            </div>
          </PanelPad>
        </Panel>

        {invitations.length === 0 ? (
          <Panel>
            <Blank text="No pending invitations." />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Pending invitation</th>
                    <th class={tableHead()}>Role</th>
                    <th class={tableHead()}>Expires</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {invitations.map((invitation) => (
                    <tr key={invitation.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cell).class}>
                          <span class={stylex.attrs(styles.name).class}>{invitation.email}</span>
                          <span class={stylex.attrs(styles.mono).class}>
                            created {timeAgo(invitation.createdAt)}
                          </span>
                        </div>
                      </td>
                      <td class={tableCell()}>{invitation.role}</td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(invitation.expiresAt)}>
                          {timeAgo(invitation.expiresAt)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={workingInvite() !== null}
                          onclick={() => void revoke(invitation)}
                        >
                          Revoke
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>
    </div>
  );
}
