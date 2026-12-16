// Custom domains: claim, DNS records wizard, live verification, and removal.
// Reads need `project:read`; domain changes need `instance:domains` (implied by
// `instance:admin`).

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
import { atom, watch } from "ilha";

import {
  Actions,
  ConfirmDialog,
  Field,
  ModalDialog,
  MutedText,
  Stack,
  TightStack,
} from "../../../../_config-kit.tsx";
import { Blank, Mono, Panel, Section, Status, TableActionsHead } from "../../../../_kit.tsx";
import type { SettingsDomain } from "../../../../_lib/api.ts";
import { hasScope, readSession } from "../../../../_lib/console.ts";
import { absoluteTime, timeAgo } from "../../../../_lib/format.ts";
import { useConsoleRoute } from "../../../../_lib/route.ts";
import {
  addDomain,
  listDomains,
  removeDomain,
  RunnerError,
  verifyDomain,
} from "../../../../_lib/runner.ts";
import { CopyChip, LoadingRows, NeedsScope, Note } from "../../../../_ui.tsx";

const styles = stylex.create({
  valueCell: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  statusCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.125rem",
  },
});

interface Failure {
  status: number;
  code: string;
  message: string;
}

function failureOf(error: unknown): Failure {
  return error instanceof RunnerError
    ? { code: error.code, message: error.message, status: error.status }
    : { code: "error", message: String(error), status: 0 };
}

export interface DnsRecordRow {
  type: "CNAME" | "TXT";
  name: string;
  value: string;
}

export interface DomainModel {
  hostname: string;
  status: string;
  statusLabel: string;
  tlsActive: boolean;
  tlsLabel: string;
  verifiedAt: string | null;
  records: DnsRecordRow[];
  hiddenToken: boolean;
}

/** The DNS rows a pending claim needs: the CNAME target when configured and
 * the TXT challenge token when the grant can see it. */
export function dnsRecordRows(domain: SettingsDomain): DnsRecordRow[] {
  const rows: DnsRecordRow[] = [];
  if (
    domain.cnameTarget !== null &&
    domain.cnameTarget !== undefined &&
    domain.cnameTarget !== ""
  ) {
    rows.push({ name: domain.hostname, type: "CNAME", value: domain.cnameTarget });
  }
  const pending = domain.status.toLowerCase() !== "verified";
  if (
    pending &&
    domain.verificationToken !== null &&
    domain.verificationToken !== undefined &&
    domain.verificationToken !== ""
  ) {
    rows.push({
      name: domain.challengeName || `_noite-challenge.${domain.hostname}`,
      type: "TXT",
      value: domain.verificationToken,
    });
  }
  return rows;
}

/** List-row model: pending/verified plus whether TLS is already served. */
export function domainModel(domain: SettingsDomain): DomainModel {
  const status = domain.status.toLowerCase();
  const verified = status === "verified";
  return {
    hiddenToken:
      !verified &&
      (domain.verificationToken === null ||
        domain.verificationToken === undefined ||
        domain.verificationToken === ""),
    hostname: domain.hostname,
    records: dnsRecordRows(domain),
    status,
    statusLabel: verified ? "Verified" : status === "pending" ? "Pending" : status,
    tlsActive: verified,
    tlsLabel: verified ? "TLS active" : "TLS pending",
    verifiedAt: domain.verifiedAt ?? null,
  };
}

function normalizeHostname(hostname: string): string {
  return hostname.trim().toLowerCase().replace(/\.+$/, "");
}

export default function DomainsPage() {
  const route = useConsoleRoute();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const session = readSession();
  const canAdmin = session !== null && (hasScope("instance:admin") || hasScope("instance:domains"));

  const loading = atom(true);
  const working = atom(false);
  const loadFailure = atom<Failure | null>(null);
  const actionFailure = atom<Failure | null>(null);
  const actionNotice = atom<string | null>(null);
  const domains = atom<SettingsDomain[]>([]);
  const addOpen = atom(false);
  const addHost = atom("");
  const addBusy = atom(false);
  const addFailure = atom<Failure | null>(null);
  const wizardHost = atom<string | null>(null);
  const wizardDomain = atom<SettingsDomain | null>(null);
  const verifyFailure = atom<Failure | null>(null);
  const removeHost = atom<string | null>(null);
  const removeBusy = atom(false);
  const removeFailure = atom<Failure | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    const timer = setInterval(() => {
      if (working() || !domains().some((domain) => domain.status === "pending")) {
        return;
      }
      void poll();
    }, 5000);
    return () => clearInterval(timer);
  });

  async function load(): Promise<void> {
    loading.set(true);
    loadFailure.set(null);
    try {
      domains.set(await listDomains(runnerUrl, projectRef));
    } catch (error) {
      loadFailure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  function syncWizard(list: SettingsDomain[]): void {
    const host = wizardHost();
    if (host === null) {
      return;
    }
    const found = list.find((domain) => normalizeHostname(domain.hostname) === host);
    if (found !== undefined) {
      wizardDomain.set(found);
    }
  }

  async function poll(): Promise<void> {
    try {
      const list = await listDomains(runnerUrl, projectRef);
      domains.set(list);
      syncWizard(list);
    } catch {
      // Silent background refresh; the next action surfaces errors.
    }
  }

  function openAdd(): void {
    addHost.set("");
    addFailure.set(null);
    addOpen.set(true);
  }

  async function claim(): Promise<void> {
    const hostname = normalizeHostname(addHost());
    if (hostname === "") {
      addFailure.set({ code: "input", message: "Enter a hostname.", status: 0 });
      return;
    }
    addBusy.set(true);
    addFailure.set(null);
    try {
      const list = await addDomain(runnerUrl, projectRef, { hostname });
      domains.set(list);
      const claimed =
        list.find((domain) => normalizeHostname(domain.hostname) === hostname) ?? null;
      addOpen.set(false);
      addHost.set("");
      actionNotice.set(null);
      verifyFailure.set(null);
      if (claimed !== null) {
        wizardHost.set(hostname);
        wizardDomain.set(claimed);
      } else {
        actionNotice.set(`Added ${hostname}.`);
      }
    } catch (error) {
      addFailure.set(failureOf(error));
    } finally {
      addBusy.set(false);
    }
  }

  async function verify(hostname: string): Promise<void> {
    working.set(true);
    actionFailure.set(null);
    actionNotice.set(null);
    verifyFailure.set(null);
    try {
      const list = await verifyDomain(runnerUrl, projectRef, { hostname });
      domains.set(list);
      syncWizard(list);
      actionNotice.set(`Verified ${hostname}.`);
    } catch (error) {
      const failure = failureOf(error);
      if (wizardHost() === normalizeHostname(hostname)) {
        verifyFailure.set(failure);
      } else {
        actionFailure.set(failure);
      }
    } finally {
      working.set(false);
    }
  }

  function askRemove(hostname: string): void {
    removeHost.set(hostname);
    removeFailure.set(null);
  }

  async function confirmRemove(): Promise<void> {
    const hostname = removeHost();
    if (hostname === null) {
      return;
    }
    removeBusy.set(true);
    removeFailure.set(null);
    try {
      const list = await removeDomain(runnerUrl, projectRef, hostname);
      domains.set(list);
      removeHost.set(null);
      if (wizardHost() === normalizeHostname(hostname)) {
        wizardHost.set(null);
        wizardDomain.set(null);
        verifyFailure.set(null);
      }
      actionNotice.set(`Removed ${hostname}.`);
    } catch (error) {
      removeFailure.set(failureOf(error));
    } finally {
      removeBusy.set(false);
    }
  }

  function closeWizard(): void {
    wizardHost.set(null);
    wizardDomain.set(null);
    verifyFailure.set(null);
  }

  const failureSnapshot = loadFailure();
  const actionFailureSnapshot = actionFailure();
  const wizard = wizardDomain();
  const wizardModel = wizard === null ? null : domainModel(wizard);
  const wizardFailure = verifyFailure();
  const removing = removeHost();

  return (
    <Stack>
      <Section
        title="Domains"
        aside={
          canAdmin ? (
            <button type="button" class={button()} onclick={openAdd}>
              Add domain
            </button>
          ) : undefined
        }
      >
        {actionNotice() === null ? null : (
          <Note tone="success" title="Updated">
            {actionNotice()}
          </Note>
        )}
        {actionFailureSnapshot === null ? null : (
          <NeedsScope
            status={actionFailureSnapshot.status}
            code={actionFailureSnapshot.code}
            message={actionFailureSnapshot.message}
            scope="instance:domains"
          />
        )}
        {failureSnapshot !== null ? (
          <NeedsScope
            status={failureSnapshot.status}
            code={failureSnapshot.code}
            message={failureSnapshot.message}
            scope="project:read"
          />
        ) : loading() ? (
          <LoadingRows count={3} />
        ) : (
          <Panel>
            {domains().length === 0 ? (
              <Blank
                text="No custom domains claimed."
                action={
                  canAdmin ? (
                    <button type="button" class={button({ variant: "outline" })} onclick={openAdd}>
                      Add domain
                    </button>
                  ) : undefined
                }
                cli="void domain add HOST"
              />
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Hostname</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>Added</th>
                      {canAdmin ? <TableActionsHead /> : null}
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {domains().map((domain) => {
                      const model = domainModel(domain);
                      return (
                        <tr key={domain.hostname} class={tableRow()}>
                          <td class={tableCell()}>
                            <Mono>{domain.hostname}</Mono>
                          </td>
                          <td class={tableCell()}>
                            <div class={stylex.attrs(styles.statusCell).class}>
                              <Status status={model.status} label={model.statusLabel} />
                              <MutedText>{model.tlsLabel}</MutedText>
                            </div>
                          </td>
                          <td class={tableCell()}>
                            {model.verifiedAt === null ? (
                              <MutedText>Pending</MutedText>
                            ) : (
                              <span title={absoluteTime(model.verifiedAt)}>
                                {timeAgo(model.verifiedAt)}
                              </span>
                            )}
                          </td>
                          {canAdmin ? (
                            <td class={tableCell()}>
                              <Actions>
                                {model.status === "pending" ? (
                                  <button
                                    type="button"
                                    class={button({ variant: "outline", size: "sm" })}
                                    disabled={working()}
                                    onclick={() => void verify(domain.hostname)}
                                  >
                                    Verify
                                  </button>
                                ) : null}
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "sm" })}
                                  onclick={() => askRemove(domain.hostname)}
                                >
                                  Remove
                                </button>
                              </Actions>
                            </td>
                          ) : null}
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>
        )}
        {canAdmin ? null : (
          <Note title="Read-only">
            Domain changes need `instance:domains` (or `instance:admin`).
          </Note>
        )}
      </Section>

      <ModalDialog
        open={addOpen()}
        title="Add a domain"
        description="The wizard shows the DNS records required to verify the hostname."
        dismissible={!addBusy()}
        onClose={() => {
          if (!addBusy()) {
            addOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Hostname">
            <input
              class={input()}
              type="text"
              placeholder="app.example.com"
              autocomplete="off"
              spellcheck={false}
              value={addHost()}
              oninput={(event) => addHost.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          {addFailure() === null ? null : (
            <NeedsScope
              status={addFailure()?.status ?? 0}
              code={addFailure()?.code ?? "error"}
              message={addFailure()?.message ?? ""}
              scope="instance:domains"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={addBusy()}
              onclick={() => void claim()}
            >
              {addBusy() ? "Adding…" : "Add domain"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={addBusy()}
              onclick={() => addOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>

      <ModalDialog
        open={wizardHost() !== null}
        title={wizard === null ? "Domain" : wizard.hostname}
        description="Publish these DNS records, then verify the claim. TLS activates after verification."
        size="lg"
        dismissible={!working()}
        onClose={() => {
          if (!working()) {
            closeWizard();
          }
        }}
      >
        <TightStack>
          {wizardModel === null ? (
            <LoadingRows count={2} />
          ) : (
            <>
              <div class={stylex.attrs(styles.statusCell).class}>
                <Status status={wizardModel.status} label={wizardModel.statusLabel} />
                <MutedText>{wizardModel.tlsLabel}</MutedText>
              </div>
              {wizardModel.records.length > 0 ? (
                <Panel>
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          <th class={tableHead()}>Type</th>
                          <th class={tableHead()}>Name</th>
                          <th class={tableHead()}>Value</th>
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {wizardModel.records.map((record) => (
                          <tr key={`${record.type}:${record.name}`} class={tableRow()}>
                            <td class={tableCell()}>
                              <Mono>{record.type}</Mono>
                            </td>
                            <td class={tableCell()}>
                              <div class={stylex.attrs(styles.valueCell).class}>
                                <Mono title={record.name}>{record.name}</Mono>
                                <CopyChip value={record.name} display="Copy" />
                              </div>
                            </td>
                            <td class={tableCell()}>
                              <div class={stylex.attrs(styles.valueCell).class}>
                                <Mono title={record.value}>{record.value}</Mono>
                                <CopyChip value={record.value} display="Copy" />
                              </div>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </Panel>
              ) : null}
              {wizardModel.hiddenToken ? (
                <Note title="Verification token hidden">
                  This grant cannot see the pending TXT token. Pair with `instance:admin` to prove
                  the claim.
                </Note>
              ) : null}
              {wizardModel.status === "verified" ? (
                <MutedText>The domain is verified and served with on-demand TLS.</MutedText>
              ) : null}
              {wizardFailure === null ? null : (
                <NeedsScope
                  status={wizardFailure.status}
                  code={wizardFailure.code}
                  message={wizardFailure.message}
                  scope="instance:domains"
                />
              )}
              <Actions>
                {wizardModel.status === "pending" && canAdmin ? (
                  <button
                    type="button"
                    class={button()}
                    disabled={working()}
                    onclick={() => void verify(wizardModel.hostname)}
                  >
                    {working() ? "Verifying…" : "Verify"}
                  </button>
                ) : null}
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={closeWizard}
                >
                  Done
                </button>
              </Actions>
            </>
          )}
        </TightStack>
      </ModalDialog>

      <ConfirmDialog
        open={removing !== null}
        title={removing === null ? "Remove domain" : `Remove ${removing}`}
        description="Requests to this hostname will stop reaching the project."
        confirmLabel="Remove"
        destructive
        busy={removeBusy()}
        onConfirm={() => void confirmRemove()}
        onClose={() => {
          if (!removeBusy()) {
            removeHost.set(null);
            removeFailure.set(null);
          }
        }}
      >
        {removeFailure() === null ? null : (
          <NeedsScope
            status={removeFailure()?.status ?? 0}
            code={removeFailure()?.code ?? "error"}
            message={removeFailure()?.message ?? ""}
            scope="instance:domains"
          />
        )}
      </ConfirmDialog>
    </Stack>
  );
}
