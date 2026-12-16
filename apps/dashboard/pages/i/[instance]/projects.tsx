// Projects: searchable table of every project on the instance, filtered by
// lifecycle status. Creation is CLI-only on the runner, so "New project"
// opens the two commands instead of a template form.

import { Link } from "@ilha/void";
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
import { atom } from "ilha";

import { ensureConsole, FailureNote, NewProjectDialog, useProjects } from "../../_instance-kit.tsx";
import { Blank, Mono, Panel, Section, Status } from "../../_kit.tsx";
import { filterProjectCards, projectCardModels, projectStatuses } from "../../_lib/api-instance.ts";
import { readConsoleState, type InstanceSummary } from "../../_lib/console.ts";
import { timeAgo } from "../../_lib/format.ts";
import { projectHref, useConsoleRoute } from "../../_lib/route.ts";
import { LoadingRows, PageHeader, Row, Unpaired } from "../../_ui.tsx";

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
  search: {
    maxWidth: "20rem",
    flexGrow: 1,
  },
  statusSelect: {
    width: "auto",
    minWidth: "10rem",
  },
  projectCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
  },
  projectLink: {
    fontWeight: 600,
    color: colors.foreground,
    textDecoration: "none",
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    ":hover": { textDecoration: "underline" },
  },
  slug: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  url: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    maxWidth: "22rem",
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  meta: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
  },
});

function ProjectsBody({
  instance,
  instanceId,
  runnerUrl,
}: {
  instance: InstanceSummary;
  instanceId: string;
  runnerUrl: string;
}) {
  const { projects, loading, error, reload } = useProjects(runnerUrl);
  const query = atom("");
  const statusFilter = atom("");
  const newOpen = atom(false);

  const cards = projectCardModels(projects(), {});
  const rows = filterProjectCards(cards, { query: query(), status: statusFilter() });
  const statuses = projectStatuses(projects());
  const filtered = query().trim() !== "" || statusFilter() !== "";

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Projects"
        description={`${instance.displayName} · ${instance.apiOrigin}`}
        actions={
          <Row>
            <button
              type="button"
              class={button({ variant: "outline", size: "sm" })}
              onclick={() => void reload()}
              disabled={loading()}
            >
              {loading() ? "Refreshing…" : "Refresh"}
            </button>
            <button type="button" class={button({ size: "sm" })} onclick={() => newOpen.set(true)}>
              New project
            </button>
          </Row>
        }
      />

      <FailureNote error={error()} scope="project:read" />

      {loading() && projects().length === 0 ? (
        <LoadingRows count={5} />
      ) : projects().length === 0 ? (
        <Panel>
          <Blank
            text="No projects yet."
            cli="void connect <instance>"
            action={
              <button
                type="button"
                class={button({ size: "sm" })}
                onclick={() => newOpen.set(true)}
              >
                New project
              </button>
            }
          />
        </Panel>
      ) : (
        <Section title="All projects" aside={<span>{rows.length} shown</span>}>
          <div class={stylex.attrs(styles.toolbar).class}>
            <input
              aria-label="Search projects"
              class={`${input()} ${stylex.attrs(styles.search).class}`}
              type="search"
              placeholder="Search by name, slug, or URL"
              value={query()}
              oninput={(event) => query.set((event.target as HTMLInputElement).value)}
            />
            <select
              aria-label="Filter by status"
              class={`${input()} ${stylex.attrs(styles.statusSelect).class}`}
              value={statusFilter()}
              onchange={(event) => statusFilter.set((event.target as HTMLSelectElement).value)}
            >
              <option value="">All statuses</option>
              {statuses.map((status) => (
                <option key={status} value={status}>
                  {status}
                </option>
              ))}
            </select>
            {filtered ? (
              <button
                type="button"
                class={button({ variant: "ghost", size: "sm" })}
                onclick={() => {
                  query.set("");
                  statusFilter.set("");
                }}
              >
                Clear filters
              </button>
            ) : null}
          </div>

          {rows.length === 0 ? (
            <Panel>
              <Blank text="No projects match these filters." />
            </Panel>
          ) : (
            <Panel>
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Project</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>URL</th>
                      <th class={tableHead()}>Last deploy</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {rows.map((card) => (
                      <tr key={card.id} class={tableRow()}>
                        <td class={tableCell()}>
                          <div class={stylex.attrs(styles.projectCell).class}>
                            <Link
                              href={projectHref(instanceId, card.id)}
                              class={stylex.attrs(styles.projectLink).class}
                            >
                              {card.name}
                            </Link>
                            <span class={stylex.attrs(styles.slug).class}>{card.slug}</span>
                          </div>
                        </td>
                        <td class={tableCell()}>
                          <Status status={card.status} />
                        </td>
                        <td class={tableCell()}>
                          <span class={stylex.attrs(styles.url).class} title={card.url}>
                            {card.url}
                          </span>
                        </td>
                        <td class={tableCell()}>
                          {card.lastDeploy === null ? (
                            <span class={stylex.attrs(styles.meta).class}>No deploy yet</span>
                          ) : (
                            <span class={stylex.attrs(styles.meta).class}>
                              <Mono title={card.lastDeploy.sha}>{card.lastDeploy.shortSha}</Mono>{" "}
                              {timeAgo(card.lastDeploy.at)}
                            </span>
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
      )}

      <NewProjectDialog open={newOpen()} onOpenChange={(open) => newOpen.set(open)} />
    </div>
  );
}

export default function Projects() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Projects" description="Every project on this instance." />
        {state.status === "ready" ? (
          <Unpaired what="The project list" />
        ) : (
          <LoadingRows count={4} />
        )}
      </div>
    );
  }

  return (
    <ProjectsBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      instanceId={route.instanceId}
      runnerUrl={route.runnerUrl}
    />
  );
}
