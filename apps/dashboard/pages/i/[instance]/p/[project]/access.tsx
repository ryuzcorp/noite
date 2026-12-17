// Project Access: sign in with Noite ID (`/api/v1/projects/{id}/protection`).
// Groups come from the instance:admin directory; without that scope the
// configured group ids stay read-only.

import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { switchRoot, switchThumb } from "coatx/switch";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  Actions,
  ConfirmDialog,
  ErrorText,
  FieldBox,
  MutedText,
  Stack,
  TightStack,
} from "../../../../_config-kit.tsx";
import { GroupPicker } from "../../../../_identity-kit.tsx";
import { failureInfo, PanelPad, type FailureInfo } from "../../../../_instance-kit.tsx";
import { Muted, Panel, Section } from "../../../../_kit.tsx";
import { readSession } from "../../../../_lib/console.ts";
import { listIdentityGroups, type IdentityGroup } from "../../../../_lib/identity.ts";
import {
  getProjectProtection,
  protectionChanged,
  putProjectProtection,
  type ProjectProtection,
} from "../../../../_lib/protection.ts";
import { useConsoleRoute } from "../../../../_lib/route.ts";
import { SettingsSubNav } from "../../../../_project-kit.tsx";
import { LoadingRows, NeedsScope } from "../../../../_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    minWidth: 0,
  },
  pad: {
    display: "flex",
    flexDirection: "column",
    gap: "0.875rem",
  },
  switchRow: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
  },
  switchControl: {
    display: "flex",
    alignItems: "center",
    gap: "0.625rem",
    fontSize: "0.875rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    color: colors.mutedForeground,
  },
  radioRow: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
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
  explainer: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  mono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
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

export default function ProjectAccessPage() {
  const route = useConsoleRoute();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const session = readSession();
  const canAdmin = session !== null && session.scopes.includes("instance:admin");

  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const actionError = atom<FailureInfo | null>(null);
  const notice = atom<string | null>(null);
  const saving = atom(false);

  const saved = atom<ProjectProtection>({ protected: false, allowedGroups: [] });
  const draftProtected = atom(false);
  const draftMode = atom<"everyone" | "groups">("everyone");
  const draftGroups = atom<string[]>([]);
  const groups = atom<IdentityGroup[]>([]);
  const confirmOff = atom(false);

  async function load(): Promise<void> {
    loading.set(true);
    loadError.set(null);
    try {
      const [protection, groupRows] = await Promise.all([
        getProjectProtection(runnerUrl, projectRef),
        canAdmin ? listIdentityGroups(runnerUrl).catch(() => [] as IdentityGroup[]) : [],
      ]);
      saved.set({ protected: protection.protected, allowedGroups: [...protection.allowedGroups] });
      draftProtected.set(protection.protected);
      draftMode.set(protection.allowedGroups.length > 0 ? "groups" : "everyone");
      draftGroups.set([...protection.allowedGroups]);
      groups.set(groupRows);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  function toggleGroup(id: string, on: boolean): void {
    draftGroups.update((current) =>
      on ? [...current.filter((item) => item !== id), id] : current.filter((item) => item !== id),
    );
  }

  const draftAllowed = draftMode() === "groups" ? draftGroups() : [];
  const draft: ProjectProtection = { protected: draftProtected(), allowedGroups: draftAllowed };
  const changed = protectionChanged(saved(), draft);
  const groupsMissing = draftProtected() && draftMode() === "groups" && draftAllowed.length === 0;
  const actionFailure = actionError();

  async function save(): Promise<void> {
    saving.set(true);
    actionError.set(null);
    notice.set(null);
    try {
      const body: ProjectProtection = {
        protected: draftProtected(),
        allowedGroups: draftMode() === "groups" ? draftGroups() : [],
      };
      const result = await putProjectProtection(runnerUrl, projectRef, body);
      saved.set({ protected: result.protected, allowedGroups: [...result.allowedGroups] });
      draftProtected.set(result.protected);
      draftMode.set(result.allowedGroups.length > 0 ? "groups" : "everyone");
      draftGroups.set([...result.allowedGroups]);
      notice.set("Protection updated.");
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      saving.set(false);
    }
  }

  function requestSave(): void {
    actionError.set(null);
    if (saved().protected && !draftProtected()) {
      confirmOff.set(true);
      return;
    }
    void save();
  }

  return (
    <Stack>
      <SettingsSubNav section="access" instanceId={route.instanceId} projectRef={projectRef} />
      <Section title="Sign in with Noite ID">
        {loadError() === null ? null : (
          <NeedsScope
            status={failureOf(loadError()).status}
            code={failureOf(loadError()).code}
            message={failureOf(loadError()).message}
            scope="project:read"
          />
        )}
        {loading() ? (
          <LoadingRows count={3} />
        ) : loadError() !== null ? null : (
          <Panel>
            <PanelPad>
              <div class={stylex.attrs(styles.pad).class}>
                <div class={stylex.attrs(styles.switchRow).class}>
                  <div class={stylex.attrs(styles.switchControl).class}>
                    <Switch
                      checked={draftProtected()}
                      disabled={saving()}
                      onCheckedChange={(checked) => draftProtected.set(checked)}
                      class={(state) => switchRoot({ checked: state.checked })}
                    >
                      <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
                    </Switch>
                    <span>Require sign-in</span>
                    <Muted>{draftProtected() ? "On" : "Off"}</Muted>
                  </div>
                  <p class={stylex.attrs(styles.hint).class}>
                    Visitors sign in with a passkey before they reach the app. Apps using Void Auth
                    get the signed-in user automatically.
                  </p>
                </div>

                {draftProtected() ? (
                  <FieldBox label="Who can sign in">
                    <TightStack>
                      <div class={stylex.attrs(styles.radioRow).class}>
                        <label class={stylex.attrs(styles.radioLabel).class}>
                          <input
                            type="radio"
                            name="access-who"
                            class={stylex.attrs(styles.radio).class}
                            checked={draftMode() === "everyone"}
                            disabled={saving()}
                            onchange={() => draftMode.set("everyone")}
                          />
                          <span>Everyone with a Noite ID account</span>
                        </label>
                        <label class={stylex.attrs(styles.radioLabel).class}>
                          <input
                            type="radio"
                            name="access-who"
                            class={stylex.attrs(styles.radio).class}
                            checked={draftMode() === "groups"}
                            disabled={saving() || (!canAdmin && draftGroups().length === 0)}
                            onchange={() => draftMode.set("groups")}
                          />
                          <span>Only these groups</span>
                        </label>
                      </div>
                      {draftMode() === "groups" ? (
                        canAdmin ? (
                          <GroupPicker
                            idPrefix="access-group"
                            groups={groups()}
                            selected={draftGroups()}
                            disabled={saving()}
                            onToggle={toggleGroup}
                          />
                        ) : (
                          <span class={stylex.attrs(styles.mono).class}>
                            {draftGroups().length === 0
                              ? "No groups selected."
                              : draftGroups().join(", ")}
                          </span>
                        )
                      ) : null}
                      {groupsMissing ? (
                        <ErrorText>Pick at least one group, or choose everyone.</ErrorText>
                      ) : null}
                      {!canAdmin ? (
                        <MutedText>
                          You need instance admin permissions to change group access.
                        </MutedText>
                      ) : null}
                    </TightStack>
                  </FieldBox>
                ) : null}

                <ul class={stylex.attrs(styles.explainer).class}>
                  <li class={stylex.attrs(styles.hint).class}>
                    Your app receives{" "}
                    <span class={stylex.attrs(styles.inlineCode).class}>Void-Access-Email</span>,{" "}
                    <span class={stylex.attrs(styles.inlineCode).class}>Void-Access-Name</span> and{" "}
                    <span class={stylex.attrs(styles.inlineCode).class}>Void-Access-Sub</span>.
                  </li>
                  <li class={stylex.attrs(styles.hint).class}>
                    <span class={stylex.attrs(styles.inlineCode).class}>requireAuth(c)</span> from{" "}
                    <span class={stylex.attrs(styles.inlineCode).class}>void/auth</span> returns
                    this user.
                  </li>
                  <li class={stylex.attrs(styles.hint).class}>
                    Previews of this project are protected too.
                  </li>
                </ul>

                {notice() === null ? null : <MutedText>{notice()}</MutedText>}
                {actionFailure === null ? null : (
                  <NeedsScope
                    status={actionFailure.status}
                    code={actionFailure.code}
                    message={actionFailure.message}
                    scope="project:deploy"
                  />
                )}

                <Actions>
                  <button
                    type="button"
                    class={button()}
                    disabled={!changed || saving() || groupsMissing}
                    onclick={requestSave}
                  >
                    {saving() ? "Saving…" : "Save"}
                  </button>
                </Actions>
              </div>
            </PanelPad>
          </Panel>
        )}
      </Section>

      <ConfirmDialog
        open={confirmOff()}
        title="Turn off protection?"
        description="Anyone with the link can open this app."
        confirmLabel="Turn off protection"
        destructive
        busy={saving()}
        onConfirm={() => {
          confirmOff.set(false);
          void save();
        }}
        onClose={() => {
          if (!saving()) {
            confirmOff.set(false);
          }
        }}
      />
    </Stack>
  );
}
