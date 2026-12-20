// Audit: paginated audit trail from GET /api/v1/audit, with a server-side
// project filter and a client-side action filter over the loaded pages.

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

import { ensureConsole, ScopeChips, useProjects } from "../../_instance/ui.tsx";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import {
  Blank,
  Mono,
  Muted,
  Panel,
  Section,
  Status,
  Truncate,
  LoadingRows,
  PageHeader,
  Unpaired,
} from "../../_shared/ui/ui.tsx";
import { filterAuditEntries, listAudit, type AuditEntry } from "../../_instance/client.ts";
import { readConsoleState, type InstanceSummary } from "../../_console/console.ts";
import { absoluteTime, shortSha, timeAgo } from "../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../_console/route.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  toolbar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  projectSelect: {
    width: "auto",
    minWidth: "12rem",
  },
  actionInput: {
    width: "auto",
    minWidth: "14rem",
  },
  monoSmall: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
  },
  cellStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.15rem",
    minWidth: 0,
  },
  footer: {
    padding: "0.75rem 1rem",
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
  },
});

function AuditBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const { projects, error: projectsError } = useProjects(runnerUrl);
  const projectFilter = atom("");
  const actionFilter = atom("");
  const entries = atom<AuditEntry[]>([]);
  const cursor = atom<string | null>(null);
  const loading = atom(true);
  const loadingMore = atom(false);
  const error = atom<unknown | null>(null);
  let sequence = 0;

  async function loadFirst(): Promise<void> {
    const current = ++sequence;
    loading.set(true);
    loadingMore.set(false);
    error.set(null);
    entries.set([]);
    cursor.set(null);
    try {
      const page = await listAudit(runnerUrl, {
        project: projectFilter(),
        limit: 50,
      });
      if (current !== sequence) {
        return;
      }
      entries.set(Array.isArray(page.entries) ? page.entries : []);
      cursor.set(
        page.nextCursor === null || page.nextCursor === undefined ? null : String(page.nextCursor),
      );
    } catch (loadError) {
      if (current === sequence) {
        error.set(loadError);
      }
    } finally {
      if (current === sequence) {
        loading.set(false);
      }
    }
  }

  async function loadMore(): Promise<void> {
    const next = cursor();
    if (next === null || loadingMore()) {
      return;
    }
    const current = sequence;
    loadingMore.set(true);
    error.set(null);
    try {
      const page = await listAudit(runnerUrl, {
        project: projectFilter(),
        cursor: next,
        limit: 50,
      });
      if (current !== sequence) {
        return;
      }
      entries.set([...entries(), ...(Array.isArray(page.entries) ? page.entries : [])]);
      cursor.set(
        page.nextCursor === null || page.nextCursor === undefined ? null : String(page.nextCursor),
      );
    } catch (loadError) {
      if (current === sequence) {
        error.set(loadError);
      }
    } finally {
      loadingMore.set(false);
    }
  }

  watch.once(() => {
    void loadFirst();
  });

  const filtered = filterAuditEntries(entries(), actionFilter());
  const actions = [...new Set(entries().map((entry) => entry.action))].sort();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Audit"
        description={`Who changed what on ${instance.displayName}.`}
        actions={
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            onclick={() => void loadFirst()}
            disabled={loading()}
          >
            {loading() ? "Refreshing…" : "Refresh"}
          </button>
        }
      />

      <FailureNote error={error()} scope="instance:audit" />
      <FailureNote error={projectsError()} scope="project:read" />

      <Section
        title="Audit log"
        aside={
          <span>
            {filtered.length === entries().length
              ? `${entries().length} loaded`
              : `${filtered.length} of ${entries().length} shown`}
          </span>
        }
      >
        <div class={stylex.attrs(styles.toolbar).class}>
          <select
            aria-label="Filter by project"
            class={`${input()} ${stylex.attrs(styles.projectSelect).class}`}
            value={projectFilter()}
            onchange={(event) => {
              projectFilter.set((event.target as HTMLSelectElement).value);
              void loadFirst();
            }}
          >
            <option value="">All projects</option>
            {projects().map((project) => (
              <option key={project.id} value={project.id}>
                {project.name.trim() === "" ? project.slug : project.name}
              </option>
            ))}
          </select>
          <input
            aria-label="Filter by action"
            list="audit-action-options"
            class={`${input()} ${stylex.attrs(styles.actionInput).class}`}
            type="search"
            placeholder="Filter action"
            value={actionFilter()}
            oninput={(event) => actionFilter.set((event.target as HTMLInputElement).value)}
          />
          <datalist id="audit-action-options">
            {actions.map((action) => (
              <option key={action} value={action} />
            ))}
          </datalist>
          {actionFilter() === "" && projectFilter() === "" ? null : (
            <button
              type="button"
              class={button({ variant: "ghost", size: "sm" })}
              onclick={() => {
                actionFilter.set("");
                if (projectFilter() !== "") {
                  projectFilter.set("");
                  void loadFirst();
                }
              }}
            >
              Clear filters
            </button>
          )}
        </div>

        {loading() ? (
          <LoadingRows count={5} />
        ) : entries().length === 0 && error() === null ? (
          <Panel>
            <Blank
              text={
                projectFilter() === ""
                  ? "No audit entries yet."
                  : "No audit entries for this project."
              }
            />
          </Panel>
        ) : filtered.length === 0 && entries().length > 0 ? (
          <Panel>
            <Blank text="No entries match this action filter." />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Time</th>
                    <th class={tableHead()}>Action</th>
                    <th class={tableHead()}>Outcome</th>
                    <th class={tableHead()}>Actor</th>
                    <th class={tableHead()}>Project / Target</th>
                    <th class={tableHead()}>SHA</th>
                    <th class={tableHead()}>Scopes</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {filtered.map((entry) => (
                    <tr key={entry.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(entry.ts)}>{timeAgo(entry.ts)}</Muted>
                      </td>
                      <td class={tableCell()}>
                        <Mono title={entry.action}>{entry.action}</Mono>
                      </td>
                      <td class={tableCell()}>
                        <Status status={entry.outcome} />
                      </td>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cellStack).class}>
                          <span class={stylex.attrs(styles.monoSmall).class}>
                            {entry.actorId === "" ? "—" : entry.actorId}
                          </span>
                          {entry.label === null ||
                          entry.label === undefined ||
                          entry.label === "" ? null : (
                            <Truncate title={entry.label}>{entry.label}</Truncate>
                          )}
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.cellStack).class}>
                          <Muted>{entry.projectId ?? "—"}</Muted>
                          {entry.targetId === null || entry.targetId === undefined ? null : (
                            <span class={stylex.attrs(styles.monoSmall).class}>
                              {entry.targetId}
                            </span>
                          )}
                        </div>
                      </td>
                      <td class={tableCell()}>
                        {entry.sha === null || entry.sha === undefined || entry.sha === "" ? (
                          <Muted>—</Muted>
                        ) : (
                          <Mono title={entry.sha}>{shortSha(entry.sha)}</Mono>
                        )}
                      </td>
                      <td class={tableCell()}>
                        <ScopeChips scopes={entry.scopes} />
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            {cursor() === null ? null : (
              <div class={stylex.attrs(styles.footer).class}>
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  disabled={loadingMore()}
                  onclick={() => void loadMore()}
                >
                  {loadingMore() ? "Loading…" : "Load more"}
                </button>
                <Muted>oldest first · cursor-paged</Muted>
              </div>
            )}
          </Panel>
        )}
      </Section>
    </div>
  );
}

export default function InstanceAudit() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Audit" description="Instance audit trail." />
        {state.status === "ready" ? <Unpaired what="The audit log" /> : <LoadingRows count={4} />}
      </div>
    );
  }

  return (
    <AuditBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
