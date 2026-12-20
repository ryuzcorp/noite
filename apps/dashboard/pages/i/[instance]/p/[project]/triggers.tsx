// Triggers: cron schedules from the serving manifest with scheduler state,
// plus bound queues. Reads need `project:read`.

import * as stylex from "@stylexjs/stylex";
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

import { MutedText, Stack } from "../../../../_project/config-ui.tsx";
import {
  Blank,
  Mono,
  Panel,
  Section,
  Status,
  LoadingRows,
  NeedsScope,
} from "../../../../_shared/ui/ui.tsx";
import type {
  ProjectTriggers,
  TriggerCron,
  TriggerQueue,
} from "../../../../_project/api-config.ts";
import { getProjectTriggers } from "../../../../_project/api-config.ts";
import { absoluteTime, compact, timeAgo } from "../../../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../../../_console/route.ts";
import { describeCron } from "../../../../_project/model.ts";
import { RunnerError } from "../../../../_shared/runner/transport.ts";
import { SettingsSubNav } from "../../../../_project/ui.tsx";

const styles = stylex.create({
  cellStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.125rem",
    alignItems: "flex-start",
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

function futureLabel(iso: string | null | undefined, now = Date.now()): string {
  if (iso === null || iso === undefined || iso === "") {
    return "—";
  }
  const at = Date.parse(iso);
  if (!Number.isFinite(at)) {
    return "—";
  }
  const delta = at - now;
  if (delta <= 0) {
    return "due";
  }
  const minute = 60_000;
  if (delta < minute) {
    return "in under a minute";
  }
  if (delta < 60 * minute) {
    return `in ${Math.round(delta / minute)}m`;
  }
  const hour = 60 * minute;
  if (delta < 24 * hour) {
    return `in ${Math.round(delta / hour)}h`;
  }
  return `in ${Math.round(delta / (24 * hour))}d`;
}

function CronRow({ cron }: { cron: TriggerCron }) {
  return (
    <tr class={tableRow()}>
      <td class={tableCell()}>
        <Mono title={cron.expression}>{cron.expression}</Mono>
      </td>
      <td class={tableCell()}>{describeCron(cron.expression)}</td>
      <td class={tableCell()}>
        {cron.lastRunAt === null || cron.lastRunAt === undefined ? (
          <MutedText>Never</MutedText>
        ) : (
          <div class={stylex.attrs(styles.cellStack).class}>
            <span title={absoluteTime(cron.lastRunAt)}>{timeAgo(cron.lastRunAt)}</span>
            {cron.lastStatus === null || cron.lastStatus === undefined ? null : (
              <Status status={cron.lastStatus} />
            )}
          </div>
        )}
      </td>
      <td class={tableCell()} title={absoluteTime(cron.nextRunAt)}>
        {futureLabel(cron.nextRunAt)}
      </td>
    </tr>
  );
}

function QueueRow({ queue }: { queue: TriggerQueue }) {
  return (
    <tr class={tableRow()}>
      <td class={tableCell()}>
        <Mono>{queue.name}</Mono>
      </td>
      <td class={tableCell()}>
        <Mono>{queue.binding}</Mono>
      </td>
      <td class={tableCell()}>{queue.role}</td>
      <td class={tableCell()}>
        {queue.backlog === null || queue.backlog === undefined ? "—" : compact(queue.backlog)}
      </td>
    </tr>
  );
}

export default function TriggersPage() {
  const route = useConsoleRoute();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;

  const loading = atom(true);
  const failure = atom<Failure | null>(null);
  const triggers = atom<ProjectTriggers>({ crons: [], queues: [] });

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  async function load(): Promise<void> {
    loading.set(true);
    failure.set(null);
    try {
      const next = await getProjectTriggers(runnerUrl, projectRef);
      triggers.set({
        crons: Array.isArray(next.crons) ? next.crons : [],
        queues: Array.isArray(next.queues) ? next.queues : [],
      });
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  const failureSnapshot = failure();
  const current = triggers();
  const crons = current.crons ?? [];
  const queues = current.queues ?? [];

  return (
    <Stack>
      <SettingsSubNav section="triggers" instanceId={route.instanceId} projectRef={projectRef} />
      {failureSnapshot !== null ? (
        <NeedsScope
          status={failureSnapshot.status}
          code={failureSnapshot.code}
          message={failureSnapshot.message}
          scope="project:read"
        />
      ) : null}
      {loading() ? (
        <LoadingRows count={4} />
      ) : (
        <>
          <Section
            title="Crons"
            aside={
              <MutedText>{crons.length === 0 ? "None" : `${crons.length} scheduled`}</MutedText>
            }
          >
            <Panel>
              {crons.length === 0 ? (
                <Blank text="No cron triggers in the deployed manifest." cli="void deploy" />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Expression</th>
                        <th class={tableHead()}>Schedule</th>
                        <th class={tableHead()}>Last run</th>
                        <th class={tableHead()}>Next run</th>
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {crons.map((cron) => (
                        <CronRow key={cron.expression} cron={cron} />
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          </Section>
          <Section
            title="Queues"
            aside={<MutedText>{queues.length === 0 ? "None" : `${queues.length} bound`}</MutedText>}
          >
            <Panel>
              {queues.length === 0 ? (
                <Blank text="No queues bound." cli="void deploy" />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Name</th>
                        <th class={tableHead()}>Binding</th>
                        <th class={tableHead()}>Role</th>
                        <th class={tableHead()}>Backlog</th>
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {queues.map((queue) => (
                        <QueueRow
                          key={`${queue.role}:${queue.name}:${queue.binding}`}
                          queue={queue}
                        />
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          </Section>
        </>
      )}
    </Stack>
  );
}
