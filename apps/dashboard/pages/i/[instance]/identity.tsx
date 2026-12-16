// Instance Identity: Noite ID end users and pending invitations.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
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

import {
  Actions,
  ConfirmDialog,
  Field,
  FieldBox,
  ModalDialog,
  TightStack,
} from "../../_config-kit.tsx";
import { RowMenu } from "../../_deploys-kit.tsx";
import { GroupPicker, IdentityShell, SecretOnceField } from "../../_identity-kit.tsx";
import { ensureConsole, failureInfo, FailureNote, type FailureInfo } from "../../_instance-kit.tsx";
import { Blank, Muted, Panel, Section } from "../../_kit.tsx";
import { readConsoleState, type InstanceSummary } from "../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../_lib/format.ts";
import {
  createIdentityInvitation,
  deleteIdentityUser,
  disableIdentityUser,
  enableIdentityUser,
  groupNames,
  groupNamesById,
  listIdentityGroups,
  listIdentityInvitations,
  listIdentityUsers,
  revokeIdentityInvitation,
  type CreatedIdentityInvitation,
  type IdentityGroup,
  type IdentityInvitation,
  type IdentityUser,
} from "../../_lib/identity.ts";
import { useConsoleRoute } from "../../_lib/route.ts";
import { LoadingRows, NeedsScope, Note, PageHeader, Unpaired } from "../../_ui.tsx";

const styles = stylex.create({
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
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
    display: "flex",
    alignItems: "center",
    gap: "0.4rem",
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
  },
  inviteResult: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
});

function failureOf(error: unknown): FailureInfo {
  const info = failureInfo(error);
  if (info !== null) {
    return info;
  }
  return {
    status: 0,
    code: "error",
    message: error instanceof Error ? error.message : String(error),
  };
}

function userLabel(user: IdentityUser): string {
  if (user.name.trim() !== "") {
    return user.name;
  }
  if (user.username.trim() !== "") {
    return user.username;
  }
  if (user.email.trim() !== "") {
    return user.email;
  }
  return user.id;
}

function UsersBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const users = atom<IdentityUser[] | null>(null);
  const groups = atom<IdentityGroup[]>([]);
  const invitations = atom<IdentityInvitation[] | null>(null);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const actionError = atom<FailureInfo | null>(null);
  const workingUser = atom<string | null>(null);
  const workingInvite = atom<string | null>(null);
  const confirmDelete = atom<IdentityUser | null>(null);

  const inviteOpen = atom(false);
  const inviteEmail = atom("");
  const inviteName = atom("");
  const inviteGroups = atom<string[]>([]);
  const inviteBusy = atom(false);
  const inviteError = atom<FailureInfo | null>(null);
  const inviteResult = atom<CreatedIdentityInvitation | null>(null);

  async function loadUsers(): Promise<IdentityUser[]> {
    const rows = await listIdentityUsers(runnerUrl);
    users.set(rows);
    return rows;
  }

  async function loadInvitations(): Promise<IdentityInvitation[]> {
    const rows = await listIdentityInvitations(runnerUrl);
    invitations.set(rows);
    return rows;
  }

  async function loadAll(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    try {
      const [userRows, groupRows, inviteRows] = await Promise.all([
        listIdentityUsers(runnerUrl),
        listIdentityGroups(runnerUrl),
        listIdentityInvitations(runnerUrl),
      ]);
      users.set(userRows);
      groups.set(groupRows);
      invitations.set(inviteRows);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void loadAll();
  });

  function openInvite(): void {
    inviteEmail.set("");
    inviteName.set("");
    inviteGroups.set([]);
    inviteError.set(null);
    inviteOpen.set(true);
  }

  function toggleInviteGroup(id: string, on: boolean): void {
    inviteGroups.update((current) =>
      on ? [...current.filter((item) => item !== id), id] : current.filter((item) => item !== id),
    );
  }

  async function submitInvite(): Promise<void> {
    inviteBusy.set(true);
    inviteError.set(null);
    notice.set(null);
    actionError.set(null);
    try {
      const created = await createIdentityInvitation(runnerUrl, {
        email: inviteEmail().trim(),
        name: inviteName().trim(),
        groups: inviteGroups(),
      });
      inviteResult.set(created);
      inviteOpen.set(false);
      await loadInvitations();
      notice.set("Invitation created.");
    } catch (error) {
      inviteError.set(failureOf(error));
    } finally {
      inviteBusy.set(false);
    }
  }

  async function toggleUser(user: IdentityUser): Promise<void> {
    workingUser.set(user.id);
    actionError.set(null);
    notice.set(null);
    try {
      if (user.disabled) {
        await enableIdentityUser(runnerUrl, user.id);
        notice.set(`Enabled ${userLabel(user)}.`);
      } else {
        await disableIdentityUser(runnerUrl, user.id);
        notice.set(`Disabled ${userLabel(user)}.`);
      }
      await loadUsers();
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      workingUser.set(null);
    }
  }

  async function removeUser(): Promise<void> {
    const target = confirmDelete();
    if (target === null) {
      return;
    }
    workingUser.set(target.id);
    actionError.set(null);
    notice.set(null);
    try {
      await deleteIdentityUser(runnerUrl, target.id);
      notice.set(`Deleted ${userLabel(target)}.`);
      await loadUsers();
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      confirmDelete.set(null);
      workingUser.set(null);
    }
  }

  async function revokeInvitation(invitation: IdentityInvitation): Promise<void> {
    workingInvite.set(invitation.id);
    actionError.set(null);
    notice.set(null);
    try {
      await revokeIdentityInvitation(runnerUrl, invitation.id);
      notice.set("Invitation revoked.");
      await loadInvitations();
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      workingInvite.set(null);
    }
  }

  const names = groupNamesById(groups());
  const userRows = users();
  const invitationRows = invitations();
  const pendingInvites = (invitationRows ?? []).filter(
    (invitation) => invitation.consumedAt === null,
  );
  const pendingDelete = confirmDelete();
  const inviteFailure = inviteError();
  const actionFailure = actionError();
  const result = inviteResult();

  return (
    <IdentityShell instanceId={instance.id} runnerUrl={runnerUrl} tab="users" canAdmin={canAdmin}>
      <FailureNote error={loadError()} scope="instance:admin" />
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}
      {actionFailure === null ? null : (
        <NeedsScope
          status={actionFailure.status}
          code={actionFailure.code}
          message={actionFailure.message}
          scope="instance:admin"
        />
      )}
      {result === null ? null : (
        <Note tone="success" title="Invitation created">
          <div class={stylex.attrs(styles.inviteResult).class}>
            <SecretOnceField label="Invitation link" value={result.inviteUrl} />
            <Actions>
              <button
                type="button"
                class={button({ variant: "ghost", size: "sm" })}
                onclick={() => inviteResult.set(null)}
              >
                Dismiss
              </button>
            </Actions>
          </div>
        </Note>
      )}

      <Section
        title="Users"
        aside={
          <button type="button" class={button()} onclick={openInvite}>
            Invite user
          </button>
        }
      >
        {loading() && userRows === null ? (
          <LoadingRows count={4} />
        ) : userRows === null ? null : userRows.length === 0 ? (
          <Panel>
            <Blank
              text="No users yet."
              action={
                <button type="button" class={button()} onclick={openInvite}>
                  Invite user
                </button>
              }
            />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Name</th>
                    <th class={tableHead()}>Email</th>
                    <th class={tableHead()}>Groups</th>
                    <th class={tableHead()}>Passkeys</th>
                    <th class={tableHead()}>Created</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {userRows.map((user) => (
                    <tr key={user.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cell).class}>
                          <span class={stylex.attrs(styles.name).class}>
                            {userLabel(user)}
                            {user.disabled ? <Muted>disabled</Muted> : null}
                          </span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cell).class}>
                          <span>{user.email === "" ? "No email" : user.email}</span>
                          {user.email !== "" && !user.emailVerified ? (
                            <Muted>unverified</Muted>
                          ) : null}
                        </div>
                      </td>
                      <td class={tableCell()}>
                        {user.groupIds.length === 0 ? (
                          <Muted>None</Muted>
                        ) : (
                          <span>{groupNames(user.groupIds, names)}</span>
                        )}
                      </td>
                      <td class={tableCell()}>{String(user.passkeyCount)}</td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(user.createdAt)}>
                          {timeAgo(user.createdAt)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <RowMenu
                          label={`Actions for ${userLabel(user)}`}
                          actions={[
                            {
                              key: "toggle",
                              label: user.disabled ? "Enable" : "Disable",
                              disabled: workingUser() !== null,
                              onSelect: () => void toggleUser(user),
                            },
                            {
                              key: "delete",
                              label: "Delete",
                              destructive: true,
                              disabled: workingUser() !== null,
                              onSelect: () => confirmDelete.set(user),
                            },
                          ]}
                        />
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>

      <Section
        title="Pending invitations"
        aside={
          <span>{invitationRows === null ? "loading" : `${pendingInvites.length} total`}</span>
        }
      >
        <Panel>
          {loading() && invitationRows === null ? (
            <div class={stylex.attrs(styles.inviteResult).class}>
              <LoadingRows count={2} />
            </div>
          ) : pendingInvites.length === 0 ? (
            <Blank text="No pending invitations." />
          ) : (
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Email</th>
                    <th class={tableHead()}>Name</th>
                    <th class={tableHead()}>Groups</th>
                    <th class={tableHead()}>Expires</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {pendingInvites.map((invitation) => (
                    <tr key={invitation.id} class={tableRow()}>
                      <td class={tableCell()}>
                        {invitation.email === "" ? <Muted>No email</Muted> : invitation.email}
                      </td>
                      <td class={tableCell()}>
                        {invitation.name === "" ? <Muted>No name</Muted> : invitation.name}
                      </td>
                      <td class={tableCell()}>
                        {invitation.groups.length === 0 ? (
                          <Muted>None</Muted>
                        ) : (
                          <span>{groupNames(invitation.groups, names)}</span>
                        )}
                      </td>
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
                          onclick={() => void revokeInvitation(invitation)}
                        >
                          Revoke
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Panel>
      </Section>

      <ModalDialog
        open={inviteOpen()}
        title="Invite user"
        description="Create a one-time sign-up link for a Noite ID account."
        dismissible={!inviteBusy()}
        onClose={() => {
          if (!inviteBusy()) {
            inviteOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Email (optional)">
            <input
              class={input()}
              type="email"
              autocomplete="off"
              placeholder="person@example.com"
              value={inviteEmail()}
              oninput={(event) => inviteEmail.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          <Field label="Name">
            <input
              class={input()}
              type="text"
              autocomplete="off"
              placeholder="Ada Lovelace"
              value={inviteName()}
              oninput={(event) => inviteName.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          <FieldBox label="Groups">
            <GroupPicker
              idPrefix="invite-group"
              groups={groups()}
              selected={inviteGroups()}
              onToggle={toggleInviteGroup}
            />
          </FieldBox>
          {inviteFailure === null ? null : (
            <NeedsScope
              status={inviteFailure.status}
              code={inviteFailure.code}
              message={inviteFailure.message}
              scope="instance:admin"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={inviteBusy()}
              onclick={() => void submitInvite()}
            >
              {inviteBusy() ? "Creating…" : "Create invitation"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={inviteBusy()}
              onclick={() => inviteOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <ConfirmDialog
        open={pendingDelete !== null}
        title="Delete user?"
        description={
          pendingDelete === null
            ? ""
            : `Delete ${userLabel(pendingDelete)} and remove their passkeys, groups and sessions.`
        }
        confirmLabel="Delete user"
        destructive
        busy={workingUser() !== null}
        onConfirm={() => void removeUser()}
        onClose={() => {
          if (workingUser() === null) {
            confirmDelete.set(null);
          }
        }}
      />
    </IdentityShell>
  );
}

export default function IdentityPage() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div>
        <PageHeader title="Noite ID" description="Passkey sign-in for the apps on this instance." />
        {state.status === "ready" ? <Unpaired what="Noite ID" /> : <LoadingRows count={4} />}
      </div>
    );
  }

  return (
    <UsersBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
