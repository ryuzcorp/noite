// Account: signed-in console identity, connected instances, and sign out.

import { Link } from "@ilha/void";
import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { switchRoot, switchThumb } from "coatx/switch";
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

import { consoleFailure } from "./_console/registry.ts";
import { DetailGrid } from "./_instance/ui.tsx";
import {
  Blank,
  Muted,
  Panel,
  Section,
  Status,
  LoadingRows,
  Note,
  PageHeader,
  Row,
} from "./_shared/ui/ui.tsx";
import { installApp, installReady, onInstallReady } from "./_shell/pwa.ts";
import { ThemeControl } from "./_shell/shell.tsx";
import {
  consoleFetch,
  loadConsole,
  readConsoleState,
  signOutConsole,
  type InstanceSummary,
} from "./_console/console.ts";
import { timeAgo } from "./_shared/runner/format.ts";
import { beginStepUp } from "./_console/step-up.ts";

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
  origin: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
  },
  signinCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
  },
  switchControl: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  switchHint: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

export default function Account() {
  const state = readConsoleState();
  const working = atom(false);
  const togglingId = atom<string | null>(null);
  const problem = atom<string | null>(null);

  const installable = atom(false);
  const installing = atom(false);

  watch.once(() => {
    void loadConsole(true);
  });

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    installable.set(installReady());
    return onInstallReady(() => installable.set(installReady()));
  });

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

  async function toggleSignin(instance: InstanceSummary, enabled: boolean): Promise<void> {
    if (togglingId() !== null) {
      return;
    }
    togglingId.set(instance.id);
    problem.set(null);
    try {
      const response = await consoleFetch(`/api/instances/${encodeURIComponent(instance.id)}`, {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ signinEnabled: enabled }),
      });
      if (response.status === 403) {
        const failure = await consoleFailure(response);
        if (failure.code === "fresh_auth_required") {
          const stepUpInstance = instance.signinEnabled
            ? instance
            : instances.find((item) => item.signinEnabled);
          if (stepUpInstance === undefined) {
            problem.set("Enable sign-in on an instance first.");
            return;
          }
          try {
            await beginStepUp({ instanceId: stepUpInstance.id, next: "/account" });
          } catch (error) {
            problem.set(error instanceof Error ? error.message : "Verification failed.");
          }
          return;
        }
        problem.set(failure.message);
        return;
      }
      if (!response.ok) {
        const failure = await consoleFailure(response);
        problem.set(failure.message);
        return;
      }
      await loadConsole(true);
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Could not update sign-in.");
    } finally {
      togglingId.set(null);
    }
  }

  const user = state.user;
  const instances = state.instances;
  const enabledCount = instances.filter((instance) => instance.signinEnabled).length;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Account"
        description="Who you are signed in as, and the instances you can sign in with."
      />

      {problem() === null ? null : (
        <Note tone="destructive" title="Account problem">
          {problem()}
        </Note>
      )}

      <Section title="Profile">
        <Panel>
          <DetailGrid
            items={[
              { label: "Name", value: user?.name ?? "Loading account…" },
              {
                label: "Email",
                value: user?.email ?? (user === null ? "Loading account…" : "Not set"),
              },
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

      <Section title="Appearance">
        <Panel>
          <div class={stylex.attrs(styles.pad).class}>
            <ThemeControl />
            <p class={stylex.attrs(styles.hint).class}>
              System follows your phone or computer. Saved on this device.
            </p>
          </div>
        </Panel>
      </Section>

      <Section title="Install App (PWA)">
        <Panel>
          <div class={stylex.attrs(styles.pad).class}>
            {installable() ? (
              <Row>
                <button
                  type="button"
                  disabled={installing()}
                  onclick={() => {
                    installing.set(true);
                    void installApp().finally(() => installing.set(false));
                  }}
                  class={button()}
                >
                  {installing() ? "Installing…" : "Install app"}
                </button>
              </Row>
            ) : (
              <p class={stylex.attrs(styles.hint).class}>
                Use your browser's install action (address bar or menu) to add this console to your
                device.
              </p>
            )}
            <p class={stylex.attrs(styles.hint).class}>
              Install metadata:{" "}
              <Link href="/manifest.webmanifest" reloadDocument>
                manifest.webmanifest
              </Link>
            </p>
          </div>
        </Panel>
      </Section>

      <Section
        title="Connected instances"
        aside={
          <span>
            {state.status === "loading" && instances.length === 0
              ? "loading"
              : instances.length === 0
                ? "none"
                : `${instances.length} total`}
          </span>
        }
      >
        {state.status === "loading" && instances.length === 0 ? (
          <LoadingRows count={2} />
        ) : instances.length === 0 ? (
          <Panel>
            <Blank
              text="No instances connected."
              action={
                <Link href="/instances" class={button({ size: "sm" })}>
                  Connect instance
                </Link>
              }
            />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Instance</th>
                    <th class={tableHead()}>Origin</th>
                    <th class={tableHead()}>Status</th>
                    <th class={tableHead()}>Sign-in</th>
                    <th class={tableHead()}>Last used</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {instances.map((instance) => {
                    const lastSignin = instance.signinEnabled && enabledCount <= 1;
                    const busy = togglingId() === instance.id;
                    return (
                      <tr key={instance.id} class={tableRow()}>
                        <td class={tableCell()}>{instance.displayName}</td>
                        <td class={tableCell()}>
                          <span class={stylex.attrs(styles.origin).class}>
                            {instance.apiOrigin}
                          </span>
                        </td>
                        <td class={tableCell()}>
                          <Status status={instance.status} />
                        </td>
                        <td class={tableCell()}>
                          <div class={stylex.attrs(styles.signinCell).class}>
                            <div class={stylex.attrs(styles.switchControl).class}>
                              <Switch
                                checked={instance.signinEnabled}
                                disabled={busy || working() || lastSignin}
                                aria-label={`Allow sign-in on ${instance.displayName}`}
                                onCheckedChange={(checked) =>
                                  void toggleSignin(instance, checked === true)
                                }
                                class={(switchState) =>
                                  switchRoot({ checked: switchState.checked })
                                }
                              >
                                <SwitchThumb
                                  class={(thumbState) =>
                                    switchThumb({ checked: thumbState.checked })
                                  }
                                />
                              </Switch>
                              <span>{instance.signinEnabled ? "Enabled" : "Off"}</span>
                            </div>
                            {lastSignin ? (
                              <span class={stylex.attrs(styles.switchHint).class}>
                                At least one instance must allow sign-in.
                              </span>
                            ) : null}
                          </div>
                        </td>
                        <td class={tableCell()}>
                          <Muted>{timeAgo(instance.lastUsedAt)}</Muted>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>
    </div>
  );
}
