// Project Email (Void platform routes): default sender, permanent alias,
// monthly usage, verified destinations, sending domains with DNS TXT
// verification, and 30-day delivery logs.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { progress, progressIndicator, progressTrack } from "coatx/progress";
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
  ErrorText,
  Field,
  FieldBox,
  ModalDialog,
  TightStack,
} from "../../../../_config-kit.tsx";
import { createNotifier, ToastRegion } from "../../../../_deploys-kit.tsx";
import {
  failureInfo,
  FailureNote,
  PanelPad,
  useInstanceInfo,
  type FailureInfo,
} from "../../../../_instance-kit.tsx";
import { Blank, Mono, Muted, Panel, Section, Status, TableActionsHead } from "../../../../_kit.tsx";
import { hasScope } from "../../../../_lib/console.ts";
import {
  addEmailDestination,
  addEmailDomain,
  defaultSender,
  emailDomainAddedAt,
  emailDomainTxtRecord,
  emailLogStateLabel,
  emailStatusLabel,
  getEmailSettings,
  getEmailUsage,
  listEmailDestinations,
  listEmailDomains,
  listEmailLogs,
  recipientPolicyLabel,
  removeEmailDestination,
  removeEmailDomain,
  rotateEmailDomain,
  setEmailAlias,
  syncEmailDomain,
  usagePercent,
  type EmailDestination,
  type EmailDomain,
  type EmailLog,
  type EmailSettings,
  type EmailUsage,
} from "../../../../_lib/email.ts";
import { absoluteTime, timeAgo } from "../../../../_lib/format.ts";
import { useConsoleRoute } from "../../../../_lib/route.ts";
import { SettingsSubNav } from "../../../../_project-kit.tsx";
import { CopyChip, LoadingRows, NeedsScope } from "../../../../_ui.tsx";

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
  row: {
    display: "flex",
    flexDirection: "column",
    gap: "0.2rem",
    minWidth: 0,
  },
  rowLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  rowValue: {
    fontSize: "0.875rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  inlineRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  aliasInput: {
    width: "auto",
    minWidth: "10rem",
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  usageText: {
    margin: 0,
    fontSize: "0.875rem",
    color: colors.foreground,
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  actions: {
    display: "flex",
    flexWrap: "wrap",
    justifyContent: "flex-end",
    gap: "0.35rem",
  },
  valueRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  disabledBox: {
    display: "flex",
    flexDirection: "column",
    alignItems: "flex-start",
    gap: "0.5rem",
    padding: "1rem",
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

function unsupported(error: unknown): boolean {
  const info = failureOf(error);
  return info.status === 501 || info.code === "capability_unavailable";
}

export default function ProjectEmailPage() {
  const route = useConsoleRoute();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const instanceInfo = useInstanceInfo(runnerUrl);
  const emailStatus = instanceInfo.info()?.email;
  const canDeploy = hasScope("project:deploy") || hasScope("instance:admin");

  const notifier = createNotifier();
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const actionError = atom<FailureInfo | null>(null);

  const settings = atom<EmailSettings | null>(null);
  const usage = atom<EmailUsage | null>(null);
  const destinations = atom<EmailDestination[] | null>(null);
  const domains = atom<EmailDomain[] | null>(null);
  const logs = atom<EmailLog[] | null>(null);

  const aliasInput = atom("");
  const aliasBusy = atom(false);

  const addRecipientOpen = atom(false);
  const recipientInput = atom("");
  const recipientBusy = atom(false);
  const recipientError = atom<FailureInfo | null>(null);
  const workingDestination = atom<string | null>(null);

  const addDomainOpen = atom(false);
  const domainInput = atom("");
  const domainBusy = atom(false);
  const domainError = atom<FailureInfo | null>(null);
  const verifyDomain = atom<EmailDomain | null>(null);
  const verifyError = atom<FailureInfo | null>(null);
  const workingDomain = atom<string | null>(null);
  const confirmRemoveDomain = atom<string | null>(null);
  const confirmRemoveDestination = atom<EmailDestination | null>(null);

  async function loadAll(): Promise<void> {
    loading.set(true);
    loadError.set(null);
    try {
      const [nextSettings, nextUsage, nextDestinations, nextDomains, nextLogs] = await Promise.all([
        getEmailSettings(runnerUrl, projectRef),
        getEmailUsage(runnerUrl, projectRef),
        listEmailDestinations(runnerUrl, projectRef),
        listEmailDomains(runnerUrl, projectRef),
        listEmailLogs(runnerUrl, projectRef, 100),
      ]);
      settings.set(nextSettings);
      usage.set(nextUsage);
      destinations.set(nextDestinations);
      domains.set(nextDomains);
      logs.set(nextLogs.logs);
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
  }

  async function refreshSettings(): Promise<void> {
    settings.set(await getEmailSettings(runnerUrl, projectRef));
  }

  async function refreshDestinations(): Promise<void> {
    destinations.set(await listEmailDestinations(runnerUrl, projectRef));
    usage.set(await getEmailUsage(runnerUrl, projectRef));
  }

  async function refreshDomains(): Promise<void> {
    domains.set(await listEmailDomains(runnerUrl, projectRef));
  }

  async function refreshLogs(): Promise<void> {
    const result = await listEmailLogs(runnerUrl, projectRef, 100);
    logs.set(result.logs);
  }

  watch.once(() => {
    void loadAll();
  });

  async function saveAlias(): Promise<void> {
    const alias = aliasInput().trim().toLowerCase();
    if (alias === "") {
      actionError.set({ status: 0, code: "input", message: "Enter an alias." });
      return;
    }
    aliasBusy.set(true);
    actionError.set(null);
    try {
      const result = await setEmailAlias(runnerUrl, projectRef, alias);
      await refreshSettings();
      aliasInput.set("");
      notifier.notify(`Alias set to ${result.address}.`);
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      aliasBusy.set(false);
    }
  }

  function openAddRecipient(): void {
    recipientInput.set("");
    recipientError.set(null);
    addRecipientOpen.set(true);
  }

  async function submitRecipient(): Promise<void> {
    const address = recipientInput().trim();
    if (address === "") {
      recipientError.set({ status: 0, code: "input", message: "Enter an email address." });
      return;
    }
    recipientBusy.set(true);
    recipientError.set(null);
    actionError.set(null);
    try {
      await addEmailDestination(runnerUrl, projectRef, address);
      addRecipientOpen.set(false);
      await refreshDestinations();
      await refreshLogs();
      notifier.notify(`Verification mail sent to ${address}.`);
    } catch (error) {
      recipientError.set(failureOf(error));
    } finally {
      recipientBusy.set(false);
    }
  }

  async function resendVerification(destination: EmailDestination): Promise<void> {
    workingDestination.set(destination.id);
    actionError.set(null);
    try {
      await addEmailDestination(runnerUrl, projectRef, destination.address);
      await refreshDestinations();
      await refreshLogs();
      notifier.notify(`Verification mail sent to ${destination.address}.`);
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      workingDestination.set(null);
    }
  }

  async function removeDestination(): Promise<void> {
    const target = confirmRemoveDestination();
    if (target === null) {
      return;
    }
    workingDestination.set(target.id);
    actionError.set(null);
    try {
      await removeEmailDestination(runnerUrl, projectRef, target.id);
      await refreshDestinations();
      notifier.notify(`Removed ${target.address}.`);
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      confirmRemoveDestination.set(null);
      workingDestination.set(null);
    }
  }

  function openAddDomain(): void {
    domainInput.set("");
    domainError.set(null);
    addDomainOpen.set(true);
  }

  async function submitDomain(): Promise<void> {
    const domain = domainInput().trim().toLowerCase();
    if (domain === "") {
      domainError.set({ status: 0, code: "input", message: "Enter a domain." });
      return;
    }
    domainBusy.set(true);
    domainError.set(null);
    actionError.set(null);
    try {
      const created = await addEmailDomain(runnerUrl, projectRef, domain);
      addDomainOpen.set(false);
      verifyError.set(null);
      verifyDomain.set(created);
      await refreshDomains();
      await refreshLogs();
    } catch (error) {
      domainError.set(failureOf(error));
    } finally {
      domainBusy.set(false);
    }
  }

  async function syncDomain(domain: string): Promise<void> {
    workingDomain.set(domain);
    actionError.set(null);
    verifyError.set(null);
    try {
      const updated = await syncEmailDomain(runnerUrl, projectRef, domain);
      await refreshDomains();
      const current = verifyDomain();
      if (current !== null && current.domain === domain) {
        verifyDomain.set(updated);
      }
      notifier.notify(
        updated.status === "ready"
          ? `Verified ${domain}.`
          : `TXT record not found yet for ${domain}.`,
      );
    } catch (error) {
      if (verifyDomain()?.domain === domain) {
        verifyError.set(failureOf(error));
      } else {
        actionError.set(failureOf(error));
      }
    } finally {
      workingDomain.set(null);
    }
  }

  async function rotateDomain(domain: string): Promise<void> {
    workingDomain.set(domain);
    actionError.set(null);
    try {
      const updated = await rotateEmailDomain(runnerUrl, projectRef, domain);
      await refreshDomains();
      const current = verifyDomain();
      if (current !== null && current.domain === domain) {
        verifyDomain.set(updated);
      }
      notifier.notify(`Rotated the domain secret for ${domain}.`);
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      workingDomain.set(null);
    }
  }

  async function removeDomain(): Promise<void> {
    const target = confirmRemoveDomain();
    if (target === null) {
      return;
    }
    workingDomain.set(target);
    actionError.set(null);
    try {
      await removeEmailDomain(runnerUrl, projectRef, target);
      await refreshDomains();
      if (verifyDomain()?.domain === target) {
        verifyDomain.set(null);
      }
      notifier.notify(`Removed ${target}.`);
    } catch (error) {
      actionError.set(failureOf(error));
    } finally {
      confirmRemoveDomain.set(null);
      workingDomain.set(null);
    }
  }

  const infoLoading = instanceInfo.loading();
  const infoError = instanceInfo.error();
  const subNav = (
    <SettingsSubNav section="email" instanceId={route.instanceId} projectRef={projectRef} />
  );
  if (infoLoading && emailStatus === undefined) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        {subNav}
        <LoadingRows count={4} />
      </div>
    );
  }
  if (infoError !== null && emailStatus === undefined) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        {subNav}
        <FailureNote error={infoError} scope="project:read" />
      </div>
    );
  }
  if (emailStatus?.enabled !== true) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        {subNav}
        <Panel>
          <div class={stylex.attrs(styles.disabledBox).class}>
            <p class={stylex.attrs(styles.rowValue).class}>
              Email isn't set up on this instance. An administrator configures SMTP in the instance
              settings.
            </p>
            <a
              href="https://noite.now/apps/email"
              target="_blank"
              rel="noopener"
              class={button({ variant: "link", size: "sm" })}
            >
              Email docs
            </a>
          </div>
        </Panel>
      </div>
    );
  }

  const currentSettings = settings();
  const currentUsage = usage();
  const destinationRows = destinations();
  const domainRows = domains();
  const logRows = logs();
  const actionFailure = actionError();
  const alias = currentSettings?.emailAlias ?? null;
  const sender = currentSettings === null ? "" : defaultSender(currentSettings);
  const minuteLimit = emailStatus.minuteLimit;
  const recipientFailure = recipientError();
  const domainFailure = domainError();
  const verify = verifyDomain();
  const verifyFailure = verifyError();
  const removingDomain = confirmRemoveDomain();
  const removingDestination = confirmRemoveDestination();
  const sortedLogs = [...(logRows ?? [])].sort(
    (a, b) => Date.parse(b.timestamp) - Date.parse(a.timestamp),
  );

  return (
    <div class={stylex.attrs(styles.stack).class}>
      {subNav}
      {loadError() === null || unsupported(loadError()) ? null : (
        <NeedsScope
          status={failureOf(loadError()).status}
          code={failureOf(loadError()).code}
          message={failureOf(loadError()).message}
          scope="project:read"
        />
      )}
      {actionFailure === null ? null : (
        <NeedsScope
          status={actionFailure.status}
          code={actionFailure.code}
          message={actionFailure.message}
          scope="project:deploy"
        />
      )}

      {loading() && currentSettings === null ? (
        <LoadingRows count={4} />
      ) : loadError() !== null && unsupported(loadError()) ? (
        <Panel>
          <div class={stylex.attrs(styles.disabledBox).class}>
            <p class={stylex.attrs(styles.rowValue).class}>
              Email isn't set up on this instance. An administrator configures SMTP in the instance
              settings.
            </p>
            <a
              href="https://noite.now/apps/email"
              target="_blank"
              rel="noopener"
              class={button({ variant: "link", size: "sm" })}
            >
              Email docs
            </a>
          </div>
        </Panel>
      ) : currentSettings === null ? null : (
        <>
          <Section title="Sending">
            <Panel>
              <PanelPad>
                <div class={stylex.attrs(styles.pad).class}>
                  <div class={stylex.attrs(styles.row).class}>
                    <span class={stylex.attrs(styles.rowLabel).class}>Default sender</span>
                    <div class={stylex.attrs(styles.inlineRow).class}>
                      <Mono title={sender}>{sender}</Mono>
                    </div>
                  </div>
                  <div class={stylex.attrs(styles.row).class}>
                    <span class={stylex.attrs(styles.rowLabel).class}>Alias</span>
                    {alias === null ? (
                      <div class={stylex.attrs(styles.inlineRow).class}>
                        <input
                          aria-label="Alias"
                          class={`${input()} ${stylex.attrs(styles.aliasInput).class}`}
                          type="text"
                          autocomplete="off"
                          spellcheck={false}
                          placeholder={currentSettings.domains.projectSlug}
                          disabled={aliasBusy() || !canDeploy}
                          value={aliasInput()}
                          oninput={(event) =>
                            aliasInput.set((event.target as HTMLInputElement).value)
                          }
                        />
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={aliasBusy() || !canDeploy}
                          onclick={() => void saveAlias()}
                        >
                          {aliasBusy() ? "Saving…" : "Set alias"}
                        </button>
                      </div>
                    ) : (
                      <div class={stylex.attrs(styles.inlineRow).class}>
                        <Mono>{`${alias}@${currentSettings.sharedDomain}`}</Mono>
                        <Muted>permanent</Muted>
                      </div>
                    )}
                  </div>
                  <div class={stylex.attrs(styles.row).class}>
                    <span class={stylex.attrs(styles.rowLabel).class}>Recipient policy</span>
                    <span class={stylex.attrs(styles.rowValue).class}>
                      {recipientPolicyLabel(emailStatus.recipients)}
                    </span>
                  </div>
                </div>
              </PanelPad>
            </Panel>
          </Section>

          <Section title="Usage">
            <Panel>
              <PanelPad>
                <div class={stylex.attrs(styles.pad).class}>
                  {currentUsage === null ? (
                    <LoadingRows count={1} />
                  ) : (
                    <>
                      <p class={stylex.attrs(styles.usageText).class}>
                        {currentUsage.attempts} of {currentUsage.limit} recipient attempts this
                        month
                      </p>
                      <div
                        class={progress()}
                        role="progressbar"
                        aria-label="Monthly recipient attempts"
                        aria-valuemin="0"
                        aria-valuemax={String(currentUsage.limit)}
                        aria-valuenow={String(currentUsage.attempts)}
                      >
                        <div class={progressTrack()}>
                          <div
                            class={progressIndicator()}
                            style={`width: ${usagePercent(currentUsage.attempts, currentUsage.limit)}%`}
                          />
                        </div>
                      </div>
                      <Muted>{minuteLimit} recipient attempts per minute.</Muted>
                    </>
                  )}
                </div>
              </PanelPad>
            </Panel>
          </Section>

          <Section
            title="Recipients"
            aside={
              destinationRows !== null && destinationRows.length > 0 ? (
                <button
                  type="button"
                  class={button()}
                  disabled={!canDeploy}
                  onclick={openAddRecipient}
                >
                  Add recipient
                </button>
              ) : undefined
            }
          >
            <Panel>
              {destinationRows === null ? (
                <PanelPad>
                  <LoadingRows count={2} />
                </PanelPad>
              ) : destinationRows.length === 0 ? (
                <Blank
                  text="No recipients yet."
                  action={
                    <button type="button" class={button()} onclick={openAddRecipient}>
                      Add recipient
                    </button>
                  }
                />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Address</th>
                        <th class={tableHead()}>Status</th>
                        <TableActionsHead />
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {destinationRows.map((destination) => {
                        return (
                          <tr key={destination.id} class={tableRow()}>
                            <td class={tableCell()}>
                              <Mono title={destination.address}>{destination.address}</Mono>
                            </td>
                            <td class={tableCell()}>
                              <Status
                                status={destination.status}
                                label={emailStatusLabel(destination.status)}
                              />
                            </td>
                            <td class={tableCell()}>
                              <div class={stylex.attrs(styles.actions).class}>
                                {destination.status === "pending" ? (
                                  <button
                                    type="button"
                                    class={button({ variant: "outline", size: "sm" })}
                                    disabled={workingDestination() !== null}
                                    onclick={() => void resendVerification(destination)}
                                  >
                                    Resend verification
                                  </button>
                                ) : null}
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "sm" })}
                                  disabled={workingDestination() !== null}
                                  onclick={() => confirmRemoveDestination.set(destination)}
                                >
                                  Remove
                                </button>
                              </div>
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          </Section>

          <Section
            title="Domains"
            aside={
              domainRows !== null && domainRows.length > 0 ? (
                <button
                  type="button"
                  class={button()}
                  disabled={!canDeploy}
                  onclick={openAddDomain}
                >
                  Add domain
                </button>
              ) : undefined
            }
          >
            <Panel>
              {domainRows === null ? (
                <PanelPad>
                  <LoadingRows count={2} />
                </PanelPad>
              ) : domainRows.length === 0 ? (
                <Blank
                  text="No sending domains yet."
                  action={
                    <button type="button" class={button()} onclick={openAddDomain}>
                      Add domain
                    </button>
                  }
                />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Domain</th>
                        <th class={tableHead()}>Status</th>
                        <th class={tableHead()}>Added</th>
                        <TableActionsHead />
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {domainRows.map((domain) => {
                        const addedAt = emailDomainAddedAt(domain);
                        return (
                          <tr key={domain.domain} class={tableRow()}>
                            <td class={tableCell()}>
                              <Mono title={domain.domain}>{domain.domain}</Mono>
                            </td>
                            <td class={tableCell()}>
                              <Status
                                status={domain.status}
                                label={emailStatusLabel(domain.status)}
                              />
                            </td>
                            <td class={tableCell()}>
                              {addedAt === null ? (
                                <Muted>Not recorded</Muted>
                              ) : (
                                <Muted title={absoluteTime(addedAt)}>{timeAgo(addedAt)}</Muted>
                              )}
                            </td>
                            <td class={tableCell()}>
                              <div class={stylex.attrs(styles.actions).class}>
                                <button
                                  type="button"
                                  class={button({ variant: "outline", size: "sm" })}
                                  disabled={workingDomain() !== null}
                                  onclick={() => void syncDomain(domain.domain)}
                                >
                                  Check now
                                </button>
                                <button
                                  type="button"
                                  class={button({ variant: "outline", size: "sm" })}
                                  disabled={workingDomain() !== null}
                                  onclick={() => void rotateDomain(domain.domain)}
                                >
                                  Rotate
                                </button>
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "sm" })}
                                  disabled={workingDomain() !== null}
                                  onclick={() => confirmRemoveDomain.set(domain.domain)}
                                >
                                  Remove
                                </button>
                              </div>
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          </Section>

          <Section title="Logs" aside={<Muted>Kept for 30 days</Muted>}>
            <Panel>
              {logRows === null ? (
                <PanelPad>
                  <LoadingRows count={3} />
                </PanelPad>
              ) : sortedLogs.length === 0 ? (
                <Blank text="No email activity yet." />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Time</th>
                        <th class={tableHead()}>Recipient</th>
                        <th class={tableHead()}>State</th>
                        <th class={tableHead()}>Code</th>
                        <th class={tableHead()}>Operation id</th>
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {sortedLogs.slice(0, 100).map((log, index) => (
                        <tr key={`${log.timestamp}:${log.operationId}:${index}`} class={tableRow()}>
                          <td class={tableCell()}>
                            <Muted title={absoluteTime(log.timestamp)}>
                              {timeAgo(log.timestamp)}
                            </Muted>
                          </td>
                          <td class={tableCell()}>{log.recipient}</td>
                          <td class={tableCell()}>{emailLogStateLabel(log.status)}</td>
                          <td class={tableCell()}>
                            {log.errorCode === null || log.errorCode === "" ? null : (
                              <Mono>{log.errorCode}</Mono>
                            )}
                          </td>
                          <td class={tableCell()}>
                            <Mono title={log.operationId}>{log.operationId}</Mono>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          </Section>
        </>
      )}

      <ModalDialog
        open={addRecipientOpen()}
        title="Add recipient"
        description="Noite sends a verification link before this address accepts mail."
        dismissible={!recipientBusy()}
        onClose={() => {
          if (!recipientBusy()) {
            addRecipientOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Address">
            <input
              class={input()}
              type="email"
              autocomplete="off"
              placeholder="person@example.com"
              value={recipientInput()}
              oninput={(event) => recipientInput.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          {recipientFailure === null ? null : recipientFailure.status === 0 ? (
            <ErrorText>{recipientFailure.message}</ErrorText>
          ) : (
            <NeedsScope
              status={recipientFailure.status}
              code={recipientFailure.code}
              message={recipientFailure.message}
              scope="project:deploy"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={recipientBusy()}
              onclick={() => void submitRecipient()}
            >
              {recipientBusy() ? "Sending…" : "Add recipient"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={recipientBusy()}
              onclick={() => addRecipientOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <ModalDialog
        open={addDomainOpen()}
        title="Add domain"
        description="Register a sending domain and prove ownership with a DNS TXT record."
        dismissible={!domainBusy()}
        onClose={() => {
          if (!domainBusy()) {
            addDomainOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Domain">
            <input
              class={input()}
              type="text"
              autocomplete="off"
              spellcheck={false}
              placeholder="brand.example"
              value={domainInput()}
              oninput={(event) => domainInput.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          {domainFailure === null ? null : domainFailure.status === 0 ? (
            <ErrorText>{domainFailure.message}</ErrorText>
          ) : (
            <NeedsScope
              status={domainFailure.status}
              code={domainFailure.code}
              message={domainFailure.message}
              scope="project:deploy"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={domainBusy()}
              onclick={() => void submitDomain()}
            >
              {domainBusy() ? "Adding…" : "Add domain"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={domainBusy()}
              onclick={() => addDomainOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <ModalDialog
        open={verify !== null}
        title={verify === null ? "Verify domain" : `Verify ${verify.domain}`}
        description="Create this DNS TXT record, then check again."
        size="lg"
        dismissible={workingDomain() === null}
        onClose={() => {
          if (workingDomain() === null) {
            verifyDomain.set(null);
            verifyError.set(null);
          }
        }}
      >
        <TightStack>
          {verify === null ? null : (
            <>
              <Status status={verify.status} label={emailStatusLabel(verify.status)} />
              <Panel>
                <PanelPad>
                  <div class={stylex.attrs(styles.pad).class}>
                    <FieldBox label="TXT record name">
                      <div class={stylex.attrs(styles.valueRow).class}>
                        <Mono title={emailDomainTxtRecord(verify).name}>
                          {emailDomainTxtRecord(verify).name}
                        </Mono>
                        <CopyChip value={emailDomainTxtRecord(verify).name} display="Copy" />
                      </div>
                    </FieldBox>
                    <FieldBox label="Value">
                      <div class={stylex.attrs(styles.valueRow).class}>
                        <Mono title={emailDomainTxtRecord(verify).value}>
                          {emailDomainTxtRecord(verify).value}
                        </Mono>
                        <CopyChip value={emailDomainTxtRecord(verify).value} display="Copy" />
                      </div>
                    </FieldBox>
                  </div>
                </PanelPad>
              </Panel>
              {verifyFailure === null ? null : (
                <NeedsScope
                  status={verifyFailure.status}
                  code={verifyFailure.code}
                  message={verifyFailure.message}
                  scope="project:deploy"
                />
              )}
              <Actions>
                <button
                  type="button"
                  class={button()}
                  disabled={workingDomain() !== null}
                  onclick={() => void syncDomain(verify.domain)}
                >
                  {workingDomain() === verify.domain ? "Checking…" : "Check now"}
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={workingDomain() !== null}
                  onclick={() => {
                    verifyDomain.set(null);
                    verifyError.set(null);
                  }}
                >
                  Done
                </button>
              </Actions>
            </>
          )}
        </TightStack>
      </ModalDialog>

      <ConfirmDialog
        open={removingDestination !== null}
        title="Remove recipient?"
        description={
          removingDestination === null
            ? ""
            : `Remove ${removingDestination.address} from this project's recipients?`
        }
        confirmLabel="Remove recipient"
        destructive
        busy={workingDestination() !== null}
        onConfirm={() => void removeDestination()}
        onClose={() => {
          if (workingDestination() === null) {
            confirmRemoveDestination.set(null);
          }
        }}
      />

      <ConfirmDialog
        open={removingDomain !== null}
        title="Remove domain?"
        description={
          removingDomain === null
            ? ""
            : `Remove ${removingDomain}? Sending from this domain stops working.`
        }
        confirmLabel="Remove domain"
        destructive
        busy={workingDomain() !== null}
        onConfirm={() => void removeDomain()}
        onClose={() => {
          if (workingDomain() === null) {
            confirmRemoveDomain.set(null);
          }
        }}
      />

      <ToastRegion message={notifier.message()} />
    </div>
  );
}
