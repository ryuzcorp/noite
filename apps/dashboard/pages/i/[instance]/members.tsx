// Members: instance principals (`instance:admin`) with removal guarded by a
// confirm dialog, plus the invite flow ported from the old invites page —
// scopes/resource/TTL form, one-time invite URL, list, and revoke.

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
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

import { ConsoleAccountsSection } from "../../_console-accounts.tsx";
import {
  CodeBlock,
  ConfirmDialog,
  ensureConsole,
  failureInfo,
  FailureNote,
  FormField,
  FormGrid,
  PanelPad,
  ScopeCheckList,
  ScopeChips,
} from "../../_instance-kit.tsx";
import { Blank, Muted, Panel, Section } from "../../_kit.tsx";
import {
  createInvite,
  initialInviteFlow,
  inviteCreated,
  inviteDraftChanged,
  inviteFailed,
  inviteReset,
  inviteStarted,
  inviteValidate,
  listInvites,
  listMembers,
  removeMember,
  revokeInvite,
  toggleInviteScope,
  type InviteFlow,
  type InviteSummary,
  type MemberSummary,
} from "../../_lib/api-instance.ts";
import { readConsoleState, type InstanceSummary } from "../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../_lib/format.ts";
import { useConsoleRoute } from "../../_lib/route.ts";
import { LoadingRows, NeedsScope, Note, PageHeader, Row, Unpaired } from "../../_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  memberCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  memberName: {
    fontWeight: 600,
    color: colors.foreground,
    display: "flex",
    alignItems: "center",
    gap: "0.4rem",
  },
  inviteForm: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  inviteUrl: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    overflowWrap: "anywhere",
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
  },
});

function errorText(error: unknown): string {
  const info = failureInfo(error);
  if (info === null) {
    return "";
  }
  return info.code === "http_error" ? info.message : `${info.code}: ${info.message}`;
}

function resourceLabel(resource: unknown): string {
  if (typeof resource !== "object" || resource === null) {
    return "instance";
  }
  const record = resource as Record<string, unknown>;
  const type = typeof record["type"] === "string" ? (record["type"] as string) : "instance";
  const project = typeof record["project_id"] === "string" ? (record["project_id"] as string) : "";
  const target = typeof record["target_id"] === "string" ? (record["target_id"] as string) : "";
  if (type === "project" && project !== "") {
    return `project ${project}`;
  }
  if (type === "target" && project !== "" && target !== "") {
    return `target ${project} / ${target}`;
  }
  return type;
}

function memberRemovalMessage(info: { status: number; code: string; message: string }): string {
  if (info.code === "last_admin" || info.message.toLowerCase().includes("last admin")) {
    return "The last instance admin cannot be removed. Grant another member admin first.";
  }
  if (info.code === "self" || info.message.toLowerCase().includes("yourself")) {
    return "You cannot remove your own membership.";
  }
  return `${info.code}: ${info.message}`;
}

function MembersBody({
  instance,
  runnerUrl,
  consoleAccountAdmin,
}: {
  instance: InstanceSummary;
  runnerUrl: string;
  consoleAccountAdmin: boolean;
}) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const members = atom<MemberSummary[] | null>(null);
  const invites = atom<InviteSummary[] | null>(null);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const memberError = atom<{ status: number; code: string; message: string } | null>(null);
  const inviteError = atom<string | null>(null);
  const workingMember = atom<string | null>(null);
  const confirmMember = atom<MemberSummary | null>(null);
  const workingInvite = atom<string | null>(null);
  const confirmInvite = atom<InviteSummary | null>(null);
  const flow = atom<InviteFlow>(initialInviteFlow());
  const copied = atom(false);

  async function loadAll(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    try {
      const [memberRows, inviteRows] = await Promise.all([
        listMembers(runnerUrl),
        listInvites(runnerUrl),
      ]);
      members.set(memberRows);
      invites.set(inviteRows);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void loadAll();
  });

  async function confirmRemoveMember(): Promise<void> {
    const target = confirmMember();
    if (target === null) {
      return;
    }
    workingMember.set(target.principalId);
    memberError.set(null);
    notice.set(null);
    try {
      await removeMember(runnerUrl, target.principalId);
      notice.set(`Removed ${target.displayName}.`);
      members.set(await listMembers(runnerUrl));
    } catch (error) {
      const info = failureInfo(error);
      memberError.set(
        info ?? {
          status: 0,
          code: "error",
          message: error instanceof Error ? error.message : String(error),
        },
      );
    } finally {
      confirmMember.set(null);
      workingMember.set(null);
    }
  }

  async function submitInvite(): Promise<void> {
    const state = flow();
    if (state.step === "creating") {
      return;
    }
    const validation = inviteValidate(state.draft);
    if (!validation.ok) {
      flow.set({ step: "failed", draft: state.draft, error: validation.error });
      return;
    }
    inviteError.set(null);
    notice.set(null);
    flow.set(inviteStarted(state));
    try {
      const created = await createInvite(runnerUrl, validation.body);
      flow.set(inviteCreated(flow(), created));
      copied.set(false);
      notice.set("Invite created.");
      invites.set(await listInvites(runnerUrl));
    } catch (error) {
      flow.set(inviteFailed(flow(), errorText(error)));
    }
  }

  async function confirmRevoke(): Promise<void> {
    const target = confirmInvite();
    if (target === null) {
      return;
    }
    workingInvite.set(target.id);
    inviteError.set(null);
    notice.set(null);
    try {
      await revokeInvite(runnerUrl, target.id);
      notice.set("Invite revoked.");
      invites.set(await listInvites(runnerUrl));
    } catch (error) {
      inviteError.set(errorText(error));
    } finally {
      confirmInvite.set(null);
      workingInvite.set(null);
    }
  }

  async function copyInviteUrl(): Promise<void> {
    const state = flow();
    if (state.step !== "created") {
      return;
    }
    try {
      await navigator.clipboard.writeText(state.created.invite_url);
      copied.set(true);
    } catch {
      copied.set(false);
    }
  }

  if (!canAdmin) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Members" description="Instance principals and invites." />
        <NeedsScope
          status={403}
          code="forbidden"
          message="Members and invites require the instance:admin scope."
          scope="instance:admin"
        />
        {consoleAccountAdmin ? <ConsoleAccountsSection /> : null}
      </div>
    );
  }

  const current = flow();
  const memberRows = members();
  const inviteRows = invites();
  const pendingMember = confirmMember();
  const pendingInvite = confirmInvite();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Members"
        description={`Principals and invites on ${instance.displayName}.`}
        actions={
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            onclick={() => void loadAll()}
            disabled={loading()}
          >
            {loading() ? "Refreshing…" : "Refresh"}
          </button>
        }
      />

      <FailureNote error={loadError()} scope="instance:admin" />
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}
      {memberError() === null ? null : (
        <Note tone="destructive" title="Cannot remove member">
          {memberRemovalMessage(memberError() as { status: number; code: string; message: string })}
        </Note>
      )}
      {inviteError() === null ? null : (
        <Note tone="destructive" title="Invite action failed">
          {inviteError()}
        </Note>
      )}

      <Section
        title="Members"
        aside={<span>{memberRows === null ? "loading" : `${memberRows.length} total`}</span>}
      >
        {loading() && memberRows === null ? (
          <LoadingRows count={4} />
        ) : memberRows === null || memberRows.length === 0 ? (
          <Panel>
            <Blank text="No members found." />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Member</th>
                    <th class={tableHead()}>Kind</th>
                    <th class={tableHead()}>Scopes</th>
                    <th class={tableHead()}>Last seen</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {memberRows.map((member) => (
                    <tr key={member.principalId} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.memberCell).class}>
                          <span class={stylex.attrs(styles.memberName).class}>
                            {member.displayName}
                            {member.self ? (
                              <span class={badge({ variant: "secondary" })}>you</span>
                            ) : null}
                            {member.disabled ? (
                              <span class={badge({ variant: "outline" })}>disabled</span>
                            ) : null}
                          </span>
                          {member.email !== undefined &&
                          member.email !== null &&
                          member.email !== "" ? (
                            <span class={stylex.attrs(styles.mono).class}>{member.email}</span>
                          ) : null}
                          <span class={stylex.attrs(styles.mono).class}>
                            {member.principalId} · {member.resource}
                          </span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <Muted>{member.kind}</Muted>
                      </td>
                      <td class={tableCell()}>
                        <ScopeChips scopes={member.scopes} />
                      </td>
                      <td class={tableCell()}>
                        <Muted title={member.lastSeenAt ?? undefined}>
                          {timeAgo(member.lastSeenAt)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        {member.self ? (
                          <Muted>You</Muted>
                        ) : member.disabled ? (
                          <Muted>Disabled</Muted>
                        ) : (
                          <button
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            disabled={workingMember() !== null}
                            onclick={() => confirmMember.set(member)}
                          >
                            Remove
                          </button>
                        )}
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
        title="Invites"
        aside={<span>{inviteRows === null ? "loading" : `${inviteRows.length} total`}</span>}
      >
        <Panel>
          <PanelPad>
            <div class={stylex.attrs(styles.inviteForm).class}>
              <ScopeCheckList
                picked={current.draft.scopes}
                onToggle={(scope, on) =>
                  flow.set(
                    inviteDraftChanged(flow(), {
                      scopes: toggleInviteScope(flow().draft, scope, on).scopes,
                    }),
                  )
                }
              />
              <FormGrid>
                <FormField id="invite-resource" labelText="Resource">
                  <select
                    id="invite-resource"
                    class={input()}
                    value={current.draft.resourceKind}
                    onchange={(event) => {
                      const value = (event.target as HTMLSelectElement).value as
                        | "instance"
                        | "project"
                        | "target";
                      flow.set(inviteDraftChanged(flow(), { resourceKind: value }));
                    }}
                  >
                    <option value="instance">instance</option>
                    <option value="project">project</option>
                    <option value="target">target</option>
                  </select>
                </FormField>
                {current.draft.resourceKind === "instance" ? null : (
                  <FormField id="invite-project" labelText="Project id">
                    <input
                      id="invite-project"
                      class={input()}
                      type="text"
                      autocomplete="off"
                      spellcheck={false}
                      placeholder="project id"
                      value={current.draft.projectId}
                      oninput={(event) =>
                        flow.set(
                          inviteDraftChanged(flow(), {
                            projectId: (event.target as HTMLInputElement).value,
                          }),
                        )
                      }
                    />
                  </FormField>
                )}
                {current.draft.resourceKind !== "target" ? null : (
                  <FormField id="invite-target" labelText="Target id">
                    <input
                      id="invite-target"
                      class={input()}
                      type="text"
                      autocomplete="off"
                      spellcheck={false}
                      placeholder="target id"
                      value={current.draft.targetId}
                      oninput={(event) =>
                        flow.set(
                          inviteDraftChanged(flow(), {
                            targetId: (event.target as HTMLInputElement).value,
                          }),
                        )
                      }
                    />
                  </FormField>
                )}
                <FormField id="invite-label" labelText="Label (optional)">
                  <input
                    id="invite-label"
                    class={input()}
                    type="text"
                    autocomplete="off"
                    spellcheck={false}
                    placeholder="on-call operator"
                    value={current.draft.label}
                    oninput={(event) =>
                      flow.set(
                        inviteDraftChanged(flow(), {
                          label: (event.target as HTMLInputElement).value,
                        }),
                      )
                    }
                  />
                </FormField>
                <FormField id="invite-ttl" labelText="Valid for (days)">
                  <input
                    id="invite-ttl"
                    class={input()}
                    type="number"
                    min="1"
                    max="30"
                    value={current.draft.ttlDays}
                    oninput={(event) =>
                      flow.set(
                        inviteDraftChanged(flow(), {
                          ttlDays: (event.target as HTMLInputElement).value,
                        }),
                      )
                    }
                  />
                </FormField>
              </FormGrid>

              {current.step === "failed" ? (
                <Note tone="destructive" title="Cannot create invite">
                  {current.error}
                </Note>
              ) : null}

              {current.step === "created" ? (
                <Note tone="success" title="Invite created: copy the link now">
                  <div class={stylex.attrs(styles.inviteForm).class}>
                    <CodeBlock label="Invite link" text={current.created.invite_url} />
                    <span class={stylex.attrs(styles.inviteUrl).class}>
                      This URL is shown once and carries the one-time token. It expires{" "}
                      {absoluteTime(current.created.expires_at)}.
                    </span>
                    <Row>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "sm" })}
                        onclick={() => void copyInviteUrl()}
                      >
                        {copied() ? "Copied" : "Copy link"}
                      </button>
                      <button
                        type="button"
                        class={button({ variant: "ghost", size: "sm" })}
                        onclick={() => {
                          copied.set(false);
                          flow.set(inviteReset(flow()));
                        }}
                      >
                        Create another
                      </button>
                    </Row>
                  </div>
                </Note>
              ) : null}

              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={current.step === "creating"}
                  onclick={() => void submitInvite()}
                >
                  {current.step === "creating" ? "Creating…" : "Create invite"}
                </button>
              </Row>
            </div>
          </PanelPad>
        </Panel>

        <Panel>
          {loading() && inviteRows === null ? (
            <PanelPad>
              <LoadingRows count={2} />
            </PanelPad>
          ) : inviteRows === null || inviteRows.length === 0 ? (
            <Blank text="No invites yet." />
          ) : (
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Invite</th>
                    <th class={tableHead()}>Resource</th>
                    <th class={tableHead()}>Scopes</th>
                    <th class={tableHead()}>Expires</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.actions).class}`}>Actions</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {inviteRows.map((invite) => (
                    <tr key={invite.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.memberCell).class}>
                          <span>{invite.label === "" ? invite.id : invite.label}</span>
                          <span class={stylex.attrs(styles.mono).class}>{invite.id}</span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <Muted>{resourceLabel(invite.resource)}</Muted>
                      </td>
                      <td class={tableCell()}>
                        <ScopeChips scopes={invite.scopes} />
                      </td>
                      <td class={tableCell()}>
                        <Muted title={invite.expires_at}>
                          {invite.consumed_at === null
                            ? timeAgo(invite.expires_at)
                            : `used ${timeAgo(invite.consumed_at)}`}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={workingInvite() !== null}
                          onclick={() => confirmInvite.set(invite)}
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

      {consoleAccountAdmin ? <ConsoleAccountsSection /> : null}

      <ConfirmDialog
        open={pendingMember !== null}
        title="Remove member?"
        description={
          pendingMember === null
            ? ""
            : `Revoke ${pendingMember.displayName}'s grants and disable the principal on this instance.`
        }
        confirmLabel="Remove member"
        destructive
        working={workingMember() !== null}
        onOpenChange={(open) => {
          if (!open) {
            confirmMember.set(null);
          }
        }}
        onConfirm={() => void confirmRemoveMember()}
      />
      <ConfirmDialog
        open={pendingInvite !== null}
        title="Revoke invite?"
        description={
          pendingInvite === null
            ? ""
            : `The invite ${pendingInvite.label === "" ? pendingInvite.id : pendingInvite.label} can no longer be redeemed.`
        }
        confirmLabel="Revoke invite"
        destructive
        working={workingInvite() !== null}
        onOpenChange={(open) => {
          if (!open) {
            confirmInvite.set(null);
          }
        }}
        onConfirm={() => void confirmRevoke()}
      />
    </div>
  );
}

export default function Members() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Members" description="Instance principals and invites." />
        {state.status === "ready" ? (
          <Unpaired what="Instance members" />
        ) : (
          <LoadingRows count={4} />
        )}
        {state.user?.role === "admin" ? <ConsoleAccountsSection /> : null}
      </div>
    );
  }

  return (
    <MembersBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
      consoleAccountAdmin={state.user?.role === "admin"}
    />
  );
}
