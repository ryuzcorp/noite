// Project settings: safe identity fields, domains with verification
// status, and limit overrides. Reads need `project:read`; the desired-state
// flip needs `project:deploy`; domain claim/verify/remove and every limit
// write need `instance:admin` and hide without it. Pending-claim TXT
// records render for grants that can manage domains.
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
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
import { atom, watch } from "ilha";

import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
} from "./_lib/machines.ts";
import {
  addDomain,
  getSettings,
  patchSettings,
  putLimits,
  removeDomain,
  RunnerError,
  verifyDomain,
} from "./_lib/runner.ts";
import { challengeName } from "./_lib/data.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { ProjectSettings, SettingsDomain } from "./_lib/api.ts";
import { NeedsScope, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  detailGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(9rem, 1fr))",
  },
  detailLabel: {
    fontSize: "0.75rem",
    margin: 0,
  },
  detailValue: {
    fontWeight: 600,
    margin: 0,
    overflowWrap: "anywhere",
  },
});

interface Failure {
  status: number;
  code: string;
  message: string;
}

const LIMIT_FIELDS = [
  { key: "clientRpm", label: "Client RPM (empty = default)" },
  { key: "appRpm", label: "App RPM (empty = default)" },
  { key: "memoryMb", label: "Memory MB (empty = default)" },
  { key: "cpuMaxPercent", label: "CPU percent of one core (empty = install ceiling)" },
  { key: "pidsMax", label: "Max processes/threads (empty = install cap)" },
  { key: "sleepAfterS", label: "Sleep after seconds (empty = default)" },
] as const;

function SettingsPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void load();
    }
  });
  const settings = atom<ProjectSettings | null>(null);
  const domainInput = atom("");
  const clientRpm = atom("");
  const appRpm = atom("");
  const memoryMb = atom("");
  const cpuMaxPercent = atom("");
  const pidsMax = atom("");
  const sleepAfterS = atom("");
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pending = atom<{ action: string; hostname: string }>({ action: "", hostname: "" });
  const failure = atom<Failure | null>(null);
  const working = atom(false);

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? { code: error.code, message: error.message, status: error.status }
        : { code: "error", message: String(error), status: 0 },
    );
  }
  const canMutate = hasScope("project:deploy");
  const canAdmin = hasScope("instance:admin");

  async function load(): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set({ code: "input", message: "Enter a project id.", status: 0 });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const next = await getSettings(runnerUrl, id);
      settings.set(next);
      clientRpm.set(next.limits.clientRpm?.toString() ?? "");
      appRpm.set(next.limits.appRpm?.toString() ?? "");
      memoryMb.set(next.limits.memoryMb?.toString() ?? "");
      cpuMaxPercent.set(next.limits.cpuMaxPercent?.toString() ?? "");
      pidsMax.set(next.limits.pidsMax?.toString() ?? "");
      sleepAfterS.set(next.limits.sleepAfterS?.toString() ?? "");
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  function review(action: string, summary: string, hostname = ""): void {
    pending.set({ action, hostname });
    confirm.set(opsStarted(action, summary));
  }

  function limitValue(raw: string): number | null {
    const trimmed = raw.trim();
    if (trimmed === "") {
      return null;
    }
    const parsed = Number.parseInt(trimmed, 10);
    return Number.isNaN(parsed) ? null : parsed;
  }

  async function send(): Promise<void> {
    const id = projectInput().trim();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending") {
      return;
    }
    try {
      const job = pending();
      if (job.action === "domain.add") {
        const domains: SettingsDomain[] = await addDomain(runnerUrl, id, {
          hostname: job.hostname,
        });
        const next = settings();
        if (next !== null) {
          settings.set({ ...next, domains });
        }
      } else if (job.action === "domain.verify") {
        const domains: SettingsDomain[] = await verifyDomain(runnerUrl, id, {
          hostname: job.hostname,
        });
        const next = settings();
        if (next !== null) {
          settings.set({ ...next, domains });
        }
      } else if (job.action === "domain.remove") {
        const domains: SettingsDomain[] = await removeDomain(runnerUrl, id, job.hostname);
        const next = settings();
        if (next !== null) {
          settings.set({ ...next, domains });
        }
      } else if (job.action === "settings.desired") {
        settings.set(
          await patchSettings(runnerUrl, id, {
            desiredState: job.hostname === "running" ? "running" : "stopped",
          }),
        );
      } else {
        const limits = await putLimits(runnerUrl, id, {
          appRpm: limitValue(appRpm()),
          clientRpm: limitValue(clientRpm()),
          memoryMb: limitValue(memoryMb()),
          cpuMaxPercent: limitValue(cpuMaxPercent()),
          pidsMax: limitValue(pidsMax()),
          sleepAfterS: limitValue(sleepAfterS()),
        });
        const next = settings();
        if (next !== null) {
          settings.set({ ...next, limits });
        }
      }
      domainInput.set("");
      confirm.set(opsSucceeded(state));
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  function reviewDomain(action: string, verb: string): void {
    const hostname = domainInput().trim();
    if (hostname === "") {
      failure.set({ code: "input", message: "Enter a hostname.", status: 0 });
      return;
    }
    review(action, `${verb} ${hostname} on ${projectInput().trim()}`, hostname);
  }

  const failureSnapshot = failure();
  const confirmState = confirm();
  const current = settings();
  const limitAtoms = { appRpm, clientRpm, memoryMb, cpuMaxPercent, pidsMax, sleepAfterS };
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Project settings" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Project settings</h2>
          <p class={cardDescription()}>
            Identity, domains, and limits — credentials never travel; pending-claim tokens render
            only for domain managers.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="psettings-project">
              Project id
            </label>
            <input
              id="psettings-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void load()}
              >
                {working() ? "Loading…" : "Load"}
              </button>
            </Row>
            {failureSnapshot === null ? null : (
              <NeedsScope
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope="project:read"
              />
            )}
            {current === null ? (
              <Subtle>Load a project to see its settings.</Subtle>
            ) : (
              <div class={stylex.attrs(styles.detailGrid).class}>
                <div>
                  <p class={stylex.attrs(styles.detailLabel).class}>Name</p>
                  <p class={stylex.attrs(styles.detailValue).class}>{current.project.name}</p>
                </div>
                <div>
                  <p class={stylex.attrs(styles.detailLabel).class}>Slug</p>
                  <p class={stylex.attrs(styles.detailValue).class}>{current.project.slug}</p>
                </div>
                <div>
                  <p class={stylex.attrs(styles.detailLabel).class}>Observed</p>
                  <p class={stylex.attrs(styles.detailValue).class}>
                    <StatusBadge status={current.project.status} />
                  </p>
                </div>
                <div>
                  <p class={stylex.attrs(styles.detailLabel).class}>Desired</p>
                  <p class={stylex.attrs(styles.detailValue).class}>
                    {current.project.desiredState}
                  </p>
                </div>
                <div>
                  <p class={stylex.attrs(styles.detailLabel).class}>Serving SHA</p>
                  <p class={stylex.attrs(styles.detailValue).class}>
                    {current.project.servingSha ?? "—"}
                  </p>
                </div>
              </div>
            )}
            {current === null || !canMutate ? null : (
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  onclick={() =>
                    review(
                      "settings.desired",
                      `Set desired state to running on ${projectInput().trim()}`,
                      "running",
                    )
                  }
                >
                  Run…
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  onclick={() =>
                    review(
                      "settings.desired",
                      `Set desired state to stopped on ${projectInput().trim()}`,
                      "stopped",
                    )
                  }
                >
                  Stop…
                </button>
              </Row>
            )}
            {current === null || !canMutate ? null : confirmState._tag === "Idle" ? null : (
              <div class={stylex.attrs(styles.stack).class}>
                <Note title={confirmState._tag === "Failed" ? "Write failed" : "Confirm write"}>
                  {confirmState.summary}
                  {confirmState._tag === "Failed" ? ` — ${confirmState.error}` : ""}
                </Note>
                <Row>
                  {confirmState._tag === "Sending" ? (
                    <Subtle>Sending…</Subtle>
                  ) : confirmState._tag === "Done" ? (
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => confirm.set(opsDismissed(confirmState))}
                    >
                      Done
                    </button>
                  ) : (
                    <button type="button" class={button()} onclick={() => void send()}>
                      {confirmState._tag === "Failed" ? "Retry" : "Confirm"}
                    </button>
                  )}
                  {confirmState._tag === "Done" ? null : (
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => confirm.set(opsCancelled(confirmState))}
                    >
                      Cancel
                    </button>
                  )}
                </Row>
              </div>
            )}
          </div>
        </div>
      </section>
      {current === null ? null : (
        <section aria-label="Domains" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Domains</h2>
            <p class={cardDescription()}>
              Pending claims carry their TXT proof for domain managers.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              {current.domains.length === 0 ? (
                <Subtle>No domains claimed.</Subtle>
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Hostname</th>
                        <th class={tableHead()}>Status</th>
                        <th class={tableHead()}>Verify</th>
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {current.domains.map((domain) => (
                        <tr key={domain.hostname} class={tableRow()}>
                          <td class={tableCell()}>
                            {domain.hostname}
                            {domain.status === "pending" &&
                            domain.verificationToken !== null &&
                            domain.verificationToken !== undefined ? (
                              <p class={stylex.attrs(styles.detailLabel).class}>
                                TXT {challengeName(domain.hostname)} → {domain.verificationToken}
                              </p>
                            ) : null}
                            {domain.status === "pending" &&
                            (domain.verificationToken === null ||
                              domain.verificationToken === undefined) ? (
                              <p class={stylex.attrs(styles.detailLabel).class}>
                                Token hidden — pair with `instance:admin` to prove this claim.
                              </p>
                            ) : null}
                          </td>
                          <td class={tableCell()}>
                            <StatusBadge status={domain.status} />
                          </td>
                          <td class={tableCell()}>
                            {!canAdmin ? null : (
                              <Row>
                                <button
                                  type="button"
                                  class={button({ variant: "outline" })}
                                  onclick={() =>
                                    review(
                                      "domain.verify",
                                      `Verify ${domain.hostname} on ${projectInput().trim()}`,
                                      domain.hostname,
                                    )
                                  }
                                >
                                  Verify…
                                </button>
                                <button
                                  type="button"
                                  class={button({ variant: "outline" })}
                                  onclick={() =>
                                    review(
                                      "domain.remove",
                                      `Remove ${domain.hostname} from ${projectInput().trim()}`,
                                      domain.hostname,
                                    )
                                  }
                                >
                                  Remove…
                                </button>
                              </Row>
                            )}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
              {!canAdmin ? (
                <Note title="Missing scope">
                  This grant has no `instance:admin` scope, so domain changes hide. Pair again with
                  the admin scope to manage domains.
                </Note>
              ) : (
                <div class={stylex.attrs(styles.stack).class}>
                  <label class={label()} for="psettings-domain">
                    Hostname
                  </label>
                  <input
                    id="psettings-domain"
                    class={input()}
                    type="text"
                    placeholder="app.example.com"
                    autocomplete="off"
                    spellcheck={false}
                    value={domainInput()}
                    oninput={(event) => domainInput.set((event.target as HTMLInputElement).value)}
                  />
                  <Row>
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => reviewDomain("domain.add", "Claim")}
                    >
                      Claim…
                    </button>
                  </Row>
                </div>
              )}
            </div>
          </div>
        </section>
      )}
      {current === null ? null : (
        <section aria-label="Limits" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Limits</h2>
            <p class={cardDescription()}>Overrides — empty clears back to the platform default.</p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              {LIMIT_FIELDS.map((field) => (
                <div key={field.key}>
                  <label class={label()} for={`psettings-${field.key}`}>
                    {field.label}
                  </label>
                  <input
                    id={`psettings-${field.key}`}
                    class={input()}
                    type="text"
                    autocomplete="off"
                    spellcheck={false}
                    value={limitAtoms[field.key]()}
                    oninput={(event) =>
                      limitAtoms[field.key].set((event.target as HTMLInputElement).value)
                    }
                  />
                </div>
              ))}
              {!canAdmin ? (
                <Note title="Missing scope">
                  This grant has no `instance:admin` scope, so limit writes hide. Pair again with
                  the admin scope to change limits.
                </Note>
              ) : confirmState._tag === "Idle" ? (
                <Row>
                  <button
                    type="button"
                    class={button()}
                    onclick={() =>
                      review("limits.put", `Replace limits on ${projectInput().trim()}`)
                    }
                  >
                    Save limits…
                  </button>
                </Row>
              ) : null}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}

export default function ProjectSettingsPage() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Project" description="Identity, domains, and limits." />
        <Unpaired what="Project settings" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/project-settings" />
      {active !== null ? null : (
        <PageHeader
          title="Project"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <SettingsPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
