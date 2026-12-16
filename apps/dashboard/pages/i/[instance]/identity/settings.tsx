// Instance Identity settings: open sign-up and OIDC signing-key rotation.

import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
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

import { ConfirmDialog } from "../../../_config-kit.tsx";
import { IdentityShell } from "../../../_identity-kit.tsx";
import {
  ensureConsole,
  failureInfo,
  FailureNote,
  PanelPad,
  type FailureInfo,
} from "../../../_instance-kit.tsx";
import { Blank, Mono, Muted, Panel, Section } from "../../../_kit.tsx";
import { readConsoleState, type InstanceSummary } from "../../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../../_lib/format.ts";
import {
  getIdentitySignupSetting,
  listIdentitySigningKeys,
  rotateIdentitySigningKey,
  setIdentitySignupSetting,
  type IdentitySigningKey,
} from "../../../_lib/identity.ts";
import { useConsoleRoute } from "../../../_lib/route.ts";
import { LoadingRows, NeedsScope, Note, PageHeader, Unpaired } from "../../../_ui.tsx";

const styles = stylex.create({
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
    color: colors.foreground,
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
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

function SettingsBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const signupOpen = atom<boolean | null>(null);
  const signingKeys = atom<IdentitySigningKey[] | null>(null);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const actionError = atom<FailureInfo | null>(null);
  const toggling = atom(false);
  const confirmRotate = atom(false);
  const rotating = atom(false);
  const rotateError = atom<FailureInfo | null>(null);

  async function loadAll(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    try {
      const [signup, keys] = await Promise.all([
        getIdentitySignupSetting(runnerUrl),
        listIdentitySigningKeys(runnerUrl),
      ]);
      signupOpen.set(signup.open);
      signingKeys.set(keys);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void loadAll();
  });

  async function toggleSignup(open: boolean): Promise<void> {
    toggling.set(true);
    actionError.set(null);
    notice.set(null);
    try {
      const result = await setIdentitySignupSetting(runnerUrl, open);
      signupOpen.set(result.open);
      notice.set(result.open ? "Open sign-up enabled." : "Open sign-up disabled.");
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      toggling.set(false);
    }
  }

  async function rotateKey(): Promise<void> {
    rotating.set(true);
    rotateError.set(null);
    actionError.set(null);
    notice.set(null);
    try {
      const rotated = await rotateIdentitySigningKey(runnerUrl);
      confirmRotate.set(false);
      signingKeys.set(await listIdentitySigningKeys(runnerUrl));
      notice.set(`Rotated signing key ${rotated.kid}.`);
    } catch (error) {
      rotateError.set(failureOf(error));
    } finally {
      rotating.set(false);
    }
  }

  const open = signupOpen();
  const keys = signingKeys();
  const actionFailure = actionError();
  const rotateFailure = rotateError();

  return (
    <IdentityShell
      instanceId={instance.id}
      runnerUrl={runnerUrl}
      tab="settings"
      canAdmin={canAdmin}
    >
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

      <Section title="Sign-up">
        <Panel>
          <PanelPad>
            {loading() && open === null ? (
              <LoadingRows count={1} />
            ) : (
              <div class={stylex.attrs(styles.switchRow).class}>
                <div class={stylex.attrs(styles.switchControl).class}>
                  <Switch
                    checked={open === true}
                    disabled={toggling() || loading()}
                    onCheckedChange={(checked) => void toggleSignup(checked)}
                    class={(state) => switchRoot({ checked: state.checked })}
                  >
                    <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
                  </Switch>
                  <span>Open sign-up</span>
                  <Muted>{open === true ? "On" : "Off"}</Muted>
                </div>
                <p class={stylex.attrs(styles.hint).class}>
                  Anyone can create a Noite ID account. Leave off to invite people.
                </p>
              </div>
            )}
          </PanelPad>
        </Panel>
      </Section>

      <Section
        title="Signing keys"
        aside={
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            disabled={loading() || rotating()}
            onclick={() => {
              rotateError.set(null);
              confirmRotate.set(true);
            }}
          >
            Rotate key
          </button>
        }
      >
        <Panel>
          {loading() && keys === null ? (
            <PanelPad>
              <LoadingRows count={2} />
            </PanelPad>
          ) : keys === null || keys.length === 0 ? (
            <Blank text="No signing keys yet." />
          ) : (
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Key ID</th>
                    <th class={tableHead()}>Algorithm</th>
                    <th class={tableHead()}>Created</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {keys.map((key) => (
                    <tr key={key.kid} class={tableRow()}>
                      <td class={tableCell()}>
                        <Mono title={key.kid}>{key.kid}</Mono>
                        {key.retiredAt === null ? null : <Muted> retired</Muted>}
                      </td>
                      <td class={tableCell()}>
                        <Mono>{key.alg}</Mono>
                      </td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(key.createdAt)}>{timeAgo(key.createdAt)}</Muted>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Panel>
        {rotateFailure === null ? null : (
          <NeedsScope
            status={rotateFailure.status}
            code={rotateFailure.code}
            message={rotateFailure.message}
            scope="instance:admin"
          />
        )}
      </Section>

      <ConfirmDialog
        open={confirmRotate()}
        title="Rotate signing key?"
        description="A new key signs future tokens. Existing keys stay published for verification."
        confirmLabel="Rotate key"
        busy={rotating()}
        error={rotateFailure === null ? null : rotateFailure.message}
        onConfirm={() => void rotateKey()}
        onClose={() => {
          if (!rotating()) {
            confirmRotate.set(false);
            rotateError.set(null);
          }
        }}
      />
    </IdentityShell>
  );
}

export default function IdentitySettingsPage() {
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
    <SettingsBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
