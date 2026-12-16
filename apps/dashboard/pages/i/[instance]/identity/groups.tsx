// Instance Identity: Noite ID groups and their membership sheet.

import {
  Drawer,
  DrawerBackdrop,
  DrawerContent,
  DrawerDescription,
  DrawerTitle,
} from "@ilha/ui-sdk/drawer";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  drawerBackdrop,
  drawerContent,
  drawerDescription,
  drawerHeader,
  drawerTitle,
} from "coatx/drawer";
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

import { Actions, ErrorText, Field, ModalDialog, TightStack } from "../../../_config-kit.tsx";
import { IdentityShell } from "../../../_identity-kit.tsx";
import {
  ensureConsole,
  failureInfo,
  FailureNote,
  type FailureInfo,
} from "../../../_instance-kit.tsx";
import { Blank, Muted, Panel, Section } from "../../../_kit.tsx";
import { readConsoleState, type InstanceSummary } from "../../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../../_lib/format.ts";
import {
  addIdentityGroupMember,
  createIdentityGroup,
  getIdentityGroupMembers,
  listIdentityGroups,
  listIdentityUsers,
  removeIdentityGroupMember,
  type IdentityGroup,
  type IdentityUser,
} from "../../../_lib/identity.ts";
import { useConsoleRoute } from "../../../_lib/route.ts";
import { LoadingRows, NeedsScope, Note, PageHeader, Unpaired } from "../../../_ui.tsx";

const styles = stylex.create({
  nameButton: {
    paddingBlock: 0,
    paddingInline: 0,
    height: "auto",
  },
  sheetStack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    minWidth: 0,
  },
  memberRow: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
    paddingBlock: "0.5rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
    minWidth: 0,
  },
  memberCopy: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  memberName: {
    fontSize: "0.875rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  memberEmail: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
  },
  addRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  selectGrow: {
    flexGrow: 1,
    minWidth: "12rem",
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

function GroupsBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const groups = atom<IdentityGroup[] | null>(null);
  const users = atom<IdentityUser[]>([]);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const actionError = atom<FailureInfo | null>(null);

  const newOpen = atom(false);
  const newName = atom("");
  const newBusy = atom(false);
  const newError = atom<FailureInfo | null>(null);

  const selected = atom<IdentityGroup | null>(null);
  const members = atom<string[] | null>(null);
  const sheetLoading = atom(false);
  const sheetError = atom<FailureInfo | null>(null);
  const addUserId = atom("");
  const sheetWorking = atom(false);

  async function loadAll(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    try {
      const [groupRows, userRows] = await Promise.all([
        listIdentityGroups(runnerUrl),
        listIdentityUsers(runnerUrl),
      ]);
      groups.set(groupRows);
      users.set(userRows);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void loadAll();
  });

  async function refreshGroups(): Promise<void> {
    groups.set(await listIdentityGroups(runnerUrl));
  }

  async function openGroup(group: IdentityGroup): Promise<void> {
    selected.set(group);
    members.set(null);
    sheetError.set(null);
    addUserId.set("");
    sheetLoading.set(true);
    try {
      const data = await getIdentityGroupMembers(runnerUrl, group.id);
      members.set(data.userIds);
    } catch (error) {
      sheetError.set(failureOf(error));
    } finally {
      sheetLoading.set(false);
    }
  }

  function closeGroup(): void {
    selected.set(null);
    members.set(null);
    sheetError.set(null);
    addUserId.set("");
  }

  async function createGroup(): Promise<void> {
    const name = newName().trim();
    if (name === "") {
      newError.set({ status: 0, code: "input", message: "Enter a group name." });
      return;
    }
    newBusy.set(true);
    newError.set(null);
    notice.set(null);
    actionError.set(null);
    try {
      await createIdentityGroup(runnerUrl, name);
      newOpen.set(false);
      newName.set("");
      await refreshGroups();
      notice.set(`Created ${name}.`);
    } catch (error) {
      newError.set(failureOf(error));
    } finally {
      newBusy.set(false);
    }
  }

  async function addMember(): Promise<void> {
    const group = selected();
    if (group === null) {
      return;
    }
    const available = users().filter((user) => !(members() ?? []).includes(user.id));
    const picked =
      addUserId() !== "" && available.some((user) => user.id === addUserId())
        ? addUserId()
        : (available[0]?.id ?? "");
    if (picked === "") {
      return;
    }
    sheetWorking.set(true);
    sheetError.set(null);
    try {
      await addIdentityGroupMember(runnerUrl, group.id, picked);
      const data = await getIdentityGroupMembers(runnerUrl, group.id);
      members.set(data.userIds);
      addUserId.set("");
      await refreshGroups();
    } catch (error) {
      sheetError.set(failureOf(error));
    } finally {
      sheetWorking.set(false);
    }
  }

  async function removeMember(userId: string): Promise<void> {
    const group = selected();
    if (group === null) {
      return;
    }
    sheetWorking.set(true);
    sheetError.set(null);
    try {
      await removeIdentityGroupMember(runnerUrl, group.id, userId);
      const data = await getIdentityGroupMembers(runnerUrl, group.id);
      members.set(data.userIds);
      await refreshGroups();
    } catch (error) {
      sheetError.set(failureOf(error));
    } finally {
      sheetWorking.set(false);
    }
  }

  const groupRows = groups();
  const userRows = users();
  const userById = new Map(userRows.map((user) => [user.id, user]));
  const currentGroup = selected();
  const currentMembers = members();
  const memberIds = currentMembers ?? [];
  const memberUsers = memberIds.map(
    (id) =>
      userById.get(id) ?? {
        id,
        email: "",
        emailVerified: false,
        username: "",
        name: "",
        disabled: false,
        groupIds: [],
        passkeyCount: 0,
        createdAt: "",
        updatedAt: "",
      },
  );
  const available = userRows.filter((user) => !memberIds.includes(user.id));
  const pickedUser =
    addUserId() !== "" && available.some((user) => user.id === addUserId())
      ? addUserId()
      : (available[0]?.id ?? "");
  const newFailure = newError();
  const sheetFailure = sheetError();
  const actionFailure = actionError();

  return (
    <IdentityShell instanceId={instance.id} runnerUrl={runnerUrl} tab="groups" canAdmin={canAdmin}>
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

      <Section
        title="Groups"
        aside={
          groupRows !== null && groupRows.length > 0 ? (
            <button
              type="button"
              class={button()}
              onclick={() => {
                newName.set("");
                newError.set(null);
                newOpen.set(true);
              }}
            >
              New group
            </button>
          ) : undefined
        }
      >
        {loading() && groupRows === null ? (
          <LoadingRows count={3} />
        ) : groupRows === null ? null : groupRows.length === 0 ? (
          <Panel>
            <Blank
              text="No groups yet."
              action={
                <button
                  type="button"
                  class={button()}
                  onclick={() => {
                    newName.set("");
                    newError.set(null);
                    newOpen.set(true);
                  }}
                >
                  New group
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
                    <th class={tableHead()}>Members</th>
                    <th class={tableHead()}>Created</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {groupRows.map((group) => (
                    <tr key={group.id} class={tableRow()} onclick={() => void openGroup(group)}>
                      <td class={tableCell()}>
                        <button
                          type="button"
                          class={`${button({ variant: "link", size: "sm" })} ${stylex.attrs(styles.nameButton).class}`}
                          onclick={(event) => {
                            event.stopPropagation();
                            void openGroup(group);
                          }}
                        >
                          {group.name}
                        </button>
                      </td>
                      <td class={tableCell()}>{String(group.memberCount)}</td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(group.createdAt)}>
                          {timeAgo(group.createdAt)}
                        </Muted>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>

      <ModalDialog
        open={newOpen()}
        title="New group"
        description="Groups narrow who can sign in to protected projects and OIDC apps."
        dismissible={!newBusy()}
        onClose={() => {
          if (!newBusy()) {
            newOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Name">
            <input
              class={input()}
              type="text"
              autocomplete="off"
              placeholder="Staff"
              value={newName()}
              oninput={(event) => newName.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          {newFailure === null ? null : newFailure.status === 0 ? (
            <ErrorText>{newFailure.message}</ErrorText>
          ) : (
            <NeedsScope
              status={newFailure.status}
              code={newFailure.code}
              message={newFailure.message}
              scope="instance:admin"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={newBusy()}
              onclick={() => void createGroup()}
            >
              {newBusy() ? "Creating…" : "Create group"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={newBusy()}
              onclick={() => newOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <Drawer
        open={currentGroup !== null}
        onOpenChange={(next) => {
          if (!next) {
            closeGroup();
          }
        }}
      >
        <DrawerBackdrop class={drawerBackdrop()} />
        <DrawerContent class={drawerContent({ direction: "right" })}>
          <div class={drawerHeader()}>
            <DrawerTitle class={drawerTitle()}>{currentGroup?.name ?? "Group"}</DrawerTitle>
            <DrawerDescription class={drawerDescription()}>
              Add or remove Noite ID users in this group.
            </DrawerDescription>
          </div>
          <div class={stylex.attrs(styles.sheetStack).class}>
            {sheetFailure === null ? null : (
              <NeedsScope
                status={sheetFailure.status}
                code={sheetFailure.code}
                message={sheetFailure.message}
                scope="instance:admin"
              />
            )}
            {sheetLoading() && currentMembers === null ? (
              <LoadingRows count={3} />
            ) : memberUsers.length === 0 ? (
              <Muted>No members yet.</Muted>
            ) : (
              <div>
                {memberUsers.map((user) => (
                  <div key={user.id} class={stylex.attrs(styles.memberRow).class}>
                    <div class={stylex.attrs(styles.memberCopy).class}>
                      <span class={stylex.attrs(styles.memberName).class}>{userLabel(user)}</span>
                      {user.email === "" ? null : (
                        <span class={stylex.attrs(styles.memberEmail).class}>{user.email}</span>
                      )}
                    </div>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={sheetWorking()}
                      onclick={() => void removeMember(user.id)}
                    >
                      Remove
                    </button>
                  </div>
                ))}
              </div>
            )}
            {available.length === 0 ? (
              <Muted>All users are in this group.</Muted>
            ) : (
              <div class={stylex.attrs(styles.addRow).class}>
                <select
                  aria-label="Add user"
                  class={`${input()} ${stylex.attrs(styles.selectGrow).class}`}
                  value={pickedUser}
                  disabled={sheetWorking()}
                  onchange={(event) => addUserId.set((event.target as HTMLSelectElement).value)}
                >
                  {available.map((user) => (
                    <option key={user.id} value={user.id}>
                      {userLabel(user)}
                      {user.email === "" ? "" : ` (${user.email})`}
                    </option>
                  ))}
                </select>
                <button
                  type="button"
                  class={button({ size: "sm" })}
                  disabled={sheetWorking() || pickedUser === ""}
                  onclick={() => void addMember()}
                >
                  Add member
                </button>
              </div>
            )}
            <Actions>
              <button type="button" class={button({ variant: "outline" })} onclick={closeGroup}>
                Done
              </button>
            </Actions>
          </div>
        </DrawerContent>
      </Drawer>
    </IdentityShell>
  );
}

export default function IdentityGroupsPage() {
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
    <GroupsBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
