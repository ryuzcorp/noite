// Instance Identity: OIDC apps (clients), one-time secrets and connection
// snippets for Void apps.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { textarea } from "coatx/textarea";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  Actions,
  ConfirmDialog,
  ErrorText,
  Field,
  FieldBox,
  ModalDialog,
  MutedText,
  TightStack,
} from "../../../_config-kit.tsx";
import { RowMenu } from "../../../_deploys-kit.tsx";
import { GroupPicker, IdentityShell, SecretOnceField } from "../../../_identity-kit.tsx";
import {
  CodeBlock,
  ensureConsole,
  failureInfo,
  FailureNote,
  PanelPad,
  useInstanceInfo,
  type FailureInfo,
} from "../../../_instance-kit.tsx";
import { Blank, Mono, Muted, Panel, Section, TableActionsHead } from "../../../_kit.tsx";
import { readConsoleState, type InstanceSummary } from "../../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../../_lib/format.ts";
import {
  buildNoiteIdEnvSnippet,
  clientAllowedLabel,
  clientTypeLabel,
  createIdentityClient,
  deleteIdentityClient,
  formatRedirectUris,
  groupNamesById,
  listIdentityClients,
  listIdentityGroups,
  NOITE_ID_AUTH_SNIPPET,
  NOITE_ID_CALLBACK_PATH,
  parseRedirectUris,
  rotateIdentityClientSecret,
  updateIdentityClient,
  type IdentityClient,
  type IdentityGroup,
} from "../../../_lib/identity.ts";
import { useConsoleRoute } from "../../../_lib/route.ts";
import { CopyChip, LoadingRows, NeedsScope, Note, PageHeader, Unpaired } from "../../../_ui.tsx";

const styles = stylex.create({
  cell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
  },
  radioRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "1rem",
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  radioLabel: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.4rem",
  },
  radio: {
    accentColor: colors.primary,
  },
  inlineCode: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.foreground,
  },
  snippet: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
    minWidth: 0,
  },
  snippetHead: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
  },
  snippetLabel: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  panelPad: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "0.875rem 1rem",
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

interface OneTimeClient {
  kind: "created" | "rotated";
  clientId: string;
  name: string;
  public: boolean;
  secret: string | null;
}

function SnippetBlock({ labelText, text }: { labelText: string; text: string }) {
  return (
    <div class={stylex.attrs(styles.snippet).class}>
      <div class={stylex.attrs(styles.snippetHead).class}>
        <p class={stylex.attrs(styles.snippetLabel).class}>{labelText}</p>
        <CopyChip value={text} display="Copy" title={`Copy ${labelText}`} />
      </div>
      <CodeBlock text={text} label={labelText} />
    </div>
  );
}

function AppsBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const instanceInfo = useInstanceInfo(runnerUrl);
  const issuer = instanceInfo.info()?.identity?.issuer ?? "";

  const clients = atom<IdentityClient[] | null>(null);
  const groups = atom<IdentityGroup[]>([]);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const actionError = atom<FailureInfo | null>(null);

  const dialogOpen = atom(false);
  const editingId = atom<string | null>(null);
  const name = atom("");
  const redirectText = atom("");
  const logoutText = atom("");
  const isPublic = atom(false);
  const allowedMode = atom<"everyone" | "groups">("groups");
  const allowedGroups = atom<string[]>([]);
  const saving = atom(false);
  const formError = atom<FailureInfo | null>(null);
  const oneTime = atom<OneTimeClient | null>(null);
  const confirmDelete = atom<IdentityClient | null>(null);
  const deleting = atom(false);
  const rotating = atom<string | null>(null);

  async function loadAll(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    try {
      const [clientRows, groupRows] = await Promise.all([
        listIdentityClients(runnerUrl),
        listIdentityGroups(runnerUrl),
      ]);
      clients.set(clientRows);
      groups.set(groupRows);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void loadAll();
  });

  async function refreshClients(): Promise<void> {
    clients.set(await listIdentityClients(runnerUrl));
  }

  function openCreate(): void {
    editingId.set(null);
    name.set("");
    redirectText.set("");
    logoutText.set("");
    isPublic.set(false);
    allowedMode.set("groups");
    allowedGroups.set([]);
    formError.set(null);
    dialogOpen.set(true);
  }

  function openEdit(client: IdentityClient): void {
    editingId.set(client.id);
    name.set(client.name);
    redirectText.set(formatRedirectUris(client.redirectUris));
    logoutText.set(formatRedirectUris(client.postLogoutRedirectUris));
    isPublic.set(client.public);
    allowedMode.set(client.openToAll ? "everyone" : "groups");
    allowedGroups.set([...client.allowedGroups]);
    formError.set(null);
    dialogOpen.set(true);
  }

  function toggleAllowedGroup(id: string, on: boolean): void {
    allowedGroups.update((current) =>
      on ? [...current.filter((item) => item !== id), id] : current.filter((item) => item !== id),
    );
  }

  async function saveClient(): Promise<void> {
    const trimmedName = name().trim();
    const redirectUris = parseRedirectUris(redirectText());
    if (trimmedName === "") {
      formError.set({ status: 0, code: "input", message: "Enter an app name." });
      return;
    }
    if (redirectUris.length === 0) {
      formError.set({ status: 0, code: "input", message: "Add at least one redirect URI." });
      return;
    }
    const postLogoutRedirectUris = parseRedirectUris(logoutText());
    const openToAll = allowedMode() === "everyone";
    const allowed = openToAll ? [] : allowedGroups();
    saving.set(true);
    formError.set(null);
    notice.set(null);
    actionError.set(null);
    try {
      const editing = editingId();
      if (editing === null) {
        const created = await createIdentityClient(runnerUrl, {
          name: trimmedName,
          public: isPublic(),
          redirectUris,
          postLogoutRedirectUris,
          allowedGroups: allowed,
          openToAll,
        });
        dialogOpen.set(false);
        oneTime.set({
          kind: "created",
          clientId: created.id,
          name: created.name,
          public: created.public,
          secret: created.secret ?? null,
        });
      } else {
        const updated = await updateIdentityClient(runnerUrl, editing, {
          name: trimmedName,
          redirectUris,
          postLogoutRedirectUris,
          allowedGroups: allowed,
          openToAll,
        });
        dialogOpen.set(false);
        notice.set(`Updated ${updated.name}.`);
      }
      await refreshClients();
    } catch (error) {
      formError.set(failureOf(error));
    } finally {
      saving.set(false);
    }
  }

  async function rotateSecret(client: IdentityClient): Promise<void> {
    rotating.set(client.id);
    actionError.set(null);
    notice.set(null);
    try {
      const result = await rotateIdentityClientSecret(runnerUrl, client.id);
      oneTime.set({
        kind: "rotated",
        clientId: client.id,
        name: client.name,
        public: client.public,
        secret: result.secret,
      });
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      rotating.set(null);
    }
  }

  async function removeClient(): Promise<void> {
    const target = confirmDelete();
    if (target === null) {
      return;
    }
    deleting.set(true);
    actionError.set(null);
    notice.set(null);
    try {
      await deleteIdentityClient(runnerUrl, target.id);
      notice.set(`Deleted ${target.name}.`);
      if (oneTime()?.clientId === target.id) {
        oneTime.set(null);
      }
      await refreshClients();
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      confirmDelete.set(null);
      deleting.set(false);
    }
  }

  const names = groupNamesById(groups());
  const clientRows = clients();
  const currentOneTime = oneTime();
  const pendingDelete = confirmDelete();
  const currentFormError = formError();
  const actionFailure = actionError();
  const editing = editingId();
  const envSnippet =
    currentOneTime === null
      ? ""
      : buildNoiteIdEnvSnippet({
          clientId: currentOneTime.clientId,
          clientSecret: currentOneTime.secret,
          issuer,
        });

  return (
    <IdentityShell instanceId={instance.id} runnerUrl={runnerUrl} tab="apps" canAdmin={canAdmin}>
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

      {currentOneTime === null ? null : currentOneTime.kind === "created" ? (
        <Section
          title="Connect a Void app"
          aside={
            <button
              type="button"
              class={button({ variant: "ghost", size: "sm" })}
              onclick={() => oneTime.set(null)}
            >
              Dismiss
            </button>
          }
        >
          <Panel>
            <PanelPad>
              <div class={stylex.attrs(styles.panelPad).class}>
                {currentOneTime.secret === null || currentOneTime.secret === "" ? (
                  <MutedText>This is a public client, so there is no client secret.</MutedText>
                ) : (
                  <div>
                    <MutedText>Client secret for {currentOneTime.name}</MutedText>
                    <SecretOnceField label="Client secret" value={currentOneTime.secret} />
                  </div>
                )}
                <SnippetBlock labelText="Environment variables" text={envSnippet} />
                <SnippetBlock labelText="auth.ts" text={NOITE_ID_AUTH_SNIPPET} />
              </div>
            </PanelPad>
          </Panel>
        </Section>
      ) : (
        <Section
          title="New client secret"
          aside={
            <button
              type="button"
              class={button({ variant: "ghost", size: "sm" })}
              onclick={() => oneTime.set(null)}
            >
              Dismiss
            </button>
          }
        >
          <Panel>
            <PanelPad>
              <SecretOnceField label="Client secret" value={currentOneTime.secret ?? ""} />
            </PanelPad>
          </Panel>
        </Section>
      )}

      <Section
        title="Apps"
        aside={
          clientRows !== null && clientRows.length > 0 ? (
            <button type="button" class={button()} onclick={openCreate}>
              New app
            </button>
          ) : undefined
        }
      >
        {loading() && clientRows === null ? (
          <LoadingRows count={3} />
        ) : clientRows === null ? null : clientRows.length === 0 ? (
          <Panel>
            <Blank
              text="No apps yet."
              action={
                <button type="button" class={button()} onclick={openCreate}>
                  New app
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
                    <th class={tableHead()}>Client ID</th>
                    <th class={tableHead()}>Type</th>
                    <th class={tableHead()}>Allowed</th>
                    <th class={tableHead()}>Created</th>
                    <TableActionsHead />
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {clientRows.map((client) => (
                    <tr key={client.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cell).class}>
                          <span>{client.name}</span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <Mono title={client.id}>{client.id}</Mono>
                      </td>
                      <td class={tableCell()}>
                        <Muted>{clientTypeLabel(client.public)}</Muted>
                      </td>
                      <td class={tableCell()}>
                        <span>{clientAllowedLabel(client, names)}</span>
                      </td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(client.createdAt)}>
                          {timeAgo(client.createdAt)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <RowMenu
                          label={`Actions for ${client.name}`}
                          actions={[
                            {
                              key: "edit",
                              label: "Edit",
                              onSelect: () => openEdit(client),
                            },
                            {
                              key: "rotate",
                              label: "Rotate secret",
                              disabled: client.public || rotating() !== null,
                              onSelect: () => void rotateSecret(client),
                            },
                            {
                              key: "delete",
                              label: "Delete",
                              destructive: true,
                              onSelect: () => confirmDelete.set(client),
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
        <MutedText>
          Apps on this instance don't need an app here: turn on Access in a project to sign its
          visitors in with Noite ID.
        </MutedText>
      </Section>

      <ModalDialog
        open={dialogOpen()}
        title={editing === null ? "New app" : "Edit app"}
        description="Connect an OIDC app to Noite ID."
        size="lg"
        dismissible={!saving()}
        onClose={() => {
          if (!saving()) {
            dialogOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Name">
            <input
              class={input()}
              type="text"
              autocomplete="off"
              placeholder="My app"
              value={name()}
              oninput={(event) => name.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          <div>
            <label class={label()} for="app-redirect-uris">
              Redirect URIs
            </label>
            <textarea
              id="app-redirect-uris"
              class={textarea()}
              rows={3}
              autocomplete="off"
              spellcheck={false}
              placeholder={`https://app.example.com${NOITE_ID_CALLBACK_PATH}`}
              value={redirectText()}
              oninput={(event) => redirectText.set((event.target as HTMLTextAreaElement).value)}
            />
            <MutedText>
              One per line. Wildcards like{" "}
              <span class={stylex.attrs(styles.inlineCode).class}>
                https://*.example.com/callback
              </span>{" "}
              are allowed. Void apps use{" "}
              <span class={stylex.attrs(styles.inlineCode).class}>
                {`https://<app host>${NOITE_ID_CALLBACK_PATH}`}
              </span>
              .
            </MutedText>
          </div>
          <Field label="Type">
            <select
              class={input()}
              value={isPublic() ? "public" : "confidential"}
              disabled={editing !== null}
              onchange={(event) =>
                isPublic.set((event.target as HTMLSelectElement).value === "public")
              }
            >
              <option value="confidential">Confidential</option>
              <option value="public">Public</option>
            </select>
          </Field>
          <FieldBox label="Allowed">
            <div class={stylex.attrs(styles.radioRow).class}>
              <label class={stylex.attrs(styles.radioLabel).class}>
                <input
                  type="radio"
                  name="app-allowed"
                  class={stylex.attrs(styles.radio).class}
                  checked={allowedMode() === "everyone"}
                  onchange={() => allowedMode.set("everyone")}
                />
                <span>Everyone</span>
              </label>
              <label class={stylex.attrs(styles.radioLabel).class}>
                <input
                  type="radio"
                  name="app-allowed"
                  class={stylex.attrs(styles.radio).class}
                  checked={allowedMode() === "groups"}
                  onchange={() => allowedMode.set("groups")}
                />
                <span>Only these groups</span>
              </label>
            </div>
            {allowedMode() === "groups" ? (
              <div>
                <GroupPicker
                  idPrefix="app-group"
                  groups={groups()}
                  selected={allowedGroups()}
                  onToggle={toggleAllowedGroup}
                />
                {allowedGroups().length === 0 ? (
                  <MutedText>With no group selected, nobody can sign in yet.</MutedText>
                ) : null}
              </div>
            ) : null}
          </FieldBox>
          <div>
            <label class={label()} for="app-logout-uris">
              Logout redirect URIs (optional)
            </label>
            <textarea
              id="app-logout-uris"
              class={textarea()}
              rows={2}
              autocomplete="off"
              spellcheck={false}
              placeholder="https://app.example.com/"
              value={logoutText()}
              oninput={(event) => logoutText.set((event.target as HTMLTextAreaElement).value)}
            />
          </div>
          {currentFormError === null ? null : currentFormError.status === 0 ? (
            <ErrorText>{currentFormError.message}</ErrorText>
          ) : (
            <NeedsScope
              status={currentFormError.status}
              code={currentFormError.code}
              message={currentFormError.message}
              scope="instance:admin"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={saving()}
              onclick={() => void saveClient()}
            >
              {saving() ? "Saving…" : editing === null ? "Create app" : "Save changes"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={saving()}
              onclick={() => dialogOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <ConfirmDialog
        open={pendingDelete !== null}
        title="Delete app?"
        description={
          pendingDelete === null
            ? ""
            : `Delete ${pendingDelete.name}? Apps using this client ID can no longer sign in with Noite ID.`
        }
        confirmLabel="Delete app"
        destructive
        busy={deleting()}
        onConfirm={() => void removeClient()}
        onClose={() => {
          if (!deleting()) {
            confirmDelete.set(null);
          }
        }}
      />
    </IdentityShell>
  );
}

export default function IdentityAppsPage() {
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
    <AppsBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
