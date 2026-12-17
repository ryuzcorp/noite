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

import { MutedText, Stack } from "../../../../_config-kit.tsx";
import { Blank, Mono, Panel, Section, Status } from "../../../../_kit.tsx";
import type { ProjectTriggers, TriggerCron, TriggerQueue } from "../../../../_lib/api-config.ts";
import { getProjectTriggers } from "../../../../_lib/api-config.ts";
import { absoluteTime, compact, timeAgo } from "../../../../_lib/format.ts";
import { useConsoleRoute } from "../../../../_lib/route.ts";
import { RunnerError } from "../../../../_lib/runner.ts";
import { SettingsSubNav } from "../../../../_project-kit.tsx";
import { LoadingRows, NeedsScope } from "../../../../_ui.tsx";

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

const MONTH_NAMES = [
  "January",
  "February",
  "March",
  "April",
  "May",
  "June",
  "July",
  "August",
  "September",
  "October",
  "November",
  "December",
];
const DAY_NAMES = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTH_ALIASES: Record<string, number> = {
  APR: 4,
  AUG: 8,
  DEC: 12,
  FEB: 2,
  JAN: 1,
  JUL: 7,
  JUN: 6,
  MAR: 3,
  MAY: 5,
  NOV: 11,
  OCT: 10,
  SEP: 9,
};
const DAY_ALIASES: Record<string, number> = {
  FRI: 5,
  MON: 1,
  SAT: 6,
  SUN: 0,
  THU: 4,
  TUE: 2,
  WED: 3,
};

function parseAtom(
  raw: string | undefined,
  min: number,
  max: number,
  aliases?: Record<string, number>,
): number | null {
  if (raw === undefined || raw === "") {
    return null;
  }
  const alias = aliases?.[raw.toUpperCase()];
  const value = alias !== undefined ? alias : /^\d+$/.test(raw) ? Number(raw) : Number.NaN;
  if (!Number.isInteger(value) || value < min || value > max) {
    return null;
  }
  return value;
}

function parseCronField(
  raw: string,
  min: number,
  max: number,
  aliases?: Record<string, number>,
): number[] | null {
  if (raw === "") {
    return null;
  }
  const values = new Set<number>();
  for (const part of raw.split(",")) {
    if (part === "") {
      return null;
    }
    const chunks = part.split("/");
    if (chunks.length > 2) {
      return null;
    }
    const base = chunks[0] ?? "";
    const stepRaw = chunks[1];
    let step = 1;
    if (stepRaw !== undefined) {
      if (!/^\d+$/.test(stepRaw)) {
        return null;
      }
      step = Number(stepRaw);
      if (step <= 0) {
        return null;
      }
    }
    let start: number;
    let end: number;
    if (base === "*") {
      start = min;
      end = max;
    } else if (base.includes("-")) {
      const bounds = base.split("-");
      if (bounds.length !== 2) {
        return null;
      }
      const a = parseAtom(bounds[0], min, max, aliases);
      const b = parseAtom(bounds[1], min, max, aliases);
      if (a === null || b === null || a > b) {
        return null;
      }
      start = a;
      end = b;
    } else {
      const a = parseAtom(base, min, max, aliases);
      if (a === null) {
        return null;
      }
      start = a;
      end = stepRaw === undefined ? a : max;
    }
    for (let value = start; value <= end; value += step) {
      values.add(value);
    }
  }
  if (values.size === 0) {
    return null;
  }
  return [...values].sort((a, b) => a - b);
}

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

function ordinal(value: number): string {
  const mod100 = value % 100;
  if (mod100 >= 11 && mod100 <= 13) {
    return `${value}th`;
  }
  const mod10 = value % 10;
  if (mod10 === 1) {
    return `${value}st`;
  }
  if (mod10 === 2) {
    return `${value}nd`;
  }
  if (mod10 === 3) {
    return `${value}rd`;
  }
  return `${value}th`;
}

function joinWords(words: string[]): string {
  if (words.length === 0) {
    return "";
  }
  if (words.length === 1) {
    return words[0] ?? "";
  }
  if (words.length === 2) {
    return `${words[0]} and ${words[1]}`;
  }
  return `${words.slice(0, -1).join(", ")} and ${words[words.length - 1]}`;
}

function stepOnly(field: string): number | null {
  const match = /^\*\/(\d+)$/.exec(field);
  return match === null ? null : Number(match[1]);
}

function singleNumber(field: string): number | null {
  return /^\d+$/.test(field) ? Number(field) : null;
}

function hourRange(field: string): { from: number; to: number } | null {
  const match = /^(\d{1,2})-(\d{1,2})$/.exec(field);
  if (match === null) {
    return null;
  }
  const from = Number(match[1]);
  const to = Number(match[2]);
  return from <= to ? { from, to } : null;
}

function sameValues(values: number[], expected: number[]): boolean {
  return (
    values.length === expected.length && values.every((value, index) => value === expected[index])
  );
}

function describeDaysOfWeek(values: number[]): { every: string; on: string } | null {
  if (values.length === 7) {
    return null;
  }
  if (sameValues(values, [1, 2, 3, 4, 5])) {
    return { every: "every weekday", on: "on weekdays" };
  }
  if (sameValues(values, [0, 6])) {
    return { every: "every weekend", on: "on weekends" };
  }
  const names = values.map((value) => DAY_NAMES[value] ?? `day ${value}`);
  if (names.length === 1) {
    return { every: `every ${names[0]}`, on: `on ${names[0]}` };
  }
  const joined = joinWords(names);
  return { every: `every ${joined}`, on: `on ${joined}` };
}

function describeTime(
  minuteField: string,
  hourField: string,
  minuteValues: number[],
  hourValues: number[],
): { kind: "fixed" | "freq"; text: string } {
  const minuteStar = minuteField === "*";
  const hourStar = hourField === "*";
  const minuteStep = stepOnly(minuteField);
  const hourStep = stepOnly(hourField);
  const minuteSingle = singleNumber(minuteField);
  const hourSingle = singleNumber(hourField);
  const range = hourRange(hourField);

  if (minuteStar && hourStar) {
    return { kind: "freq", text: "every minute" };
  }
  if (minuteStep !== null && hourStar) {
    return {
      kind: "freq",
      text: minuteStep === 1 ? "every minute" : `every ${minuteStep} minutes`,
    };
  }
  if (minuteSingle !== null && hourStar) {
    return {
      kind: "freq",
      text: minuteSingle === 0 ? "every hour" : `every hour at minute ${minuteSingle}`,
    };
  }
  if (minuteSingle !== null && hourStep !== null) {
    const prefix = hourStep === 1 ? "every hour" : `every ${hourStep} hours`;
    return {
      kind: "freq",
      text: minuteSingle === 0 ? prefix : `${prefix} at minute ${minuteSingle}`,
    };
  }
  if (minuteSingle !== null && hourSingle !== null) {
    return { kind: "fixed", text: `at ${pad2(hourSingle)}:${pad2(minuteSingle)}` };
  }
  if (minuteStep !== null && hourSingle !== null) {
    const cadence = minuteStep === 1 ? "every minute" : `every ${minuteStep} minutes`;
    return { kind: "freq", text: `${cadence} during the ${pad2(hourSingle)}:00 hour` };
  }
  if (minuteStep !== null && range !== null) {
    const cadence = minuteStep === 1 ? "every minute" : `every ${minuteStep} minutes`;
    return {
      kind: "freq",
      text: `${cadence} from ${pad2(range.from)}:00 to ${pad2(range.to)}:59`,
    };
  }
  if (minuteStep !== null && hourValues.length > 1) {
    const cadence = minuteStep === 1 ? "every minute" : `every ${minuteStep} minutes`;
    return {
      kind: "freq",
      text: `${cadence} during hours ${hourValues.map((value) => pad2(value)).join(", ")}`,
    };
  }
  if (minuteStar && hourSingle !== null) {
    return { kind: "freq", text: `every minute during the ${pad2(hourSingle)}:00 hour` };
  }
  if (minuteStar && range !== null) {
    return {
      kind: "freq",
      text: `every minute from ${pad2(range.from)}:00 to ${pad2(range.to)}:59`,
    };
  }
  if (minuteStar && hourStep !== null) {
    return {
      kind: "freq",
      text: `every minute during every ${hourStep} hours`,
    };
  }
  if (minuteStar && hourValues.length > 0) {
    return {
      kind: "freq",
      text: `every minute during hours ${hourValues.map((value) => pad2(value)).join(", ")}`,
    };
  }
  if (minuteValues.length > 0 && hourSingle !== null) {
    const times = minuteValues.map((value) => `${pad2(hourSingle)}:${pad2(value)}`);
    return {
      kind: "fixed",
      text: times.length === 1 ? `at ${times[0]}` : `at ${joinWords(times)}`,
    };
  }
  if (minuteValues.length > 0 && hourStar) {
    if (minuteValues.length === 1) {
      const minute = minuteValues[0] ?? 0;
      return {
        kind: "freq",
        text: minute === 0 ? "every hour" : `every hour at minute ${minute}`,
      };
    }
    return {
      kind: "freq",
      text: `at minutes ${joinWords(minuteValues.map((value) => String(value)))} of every hour`,
    };
  }
  if (minuteStep !== null && hourStep !== null) {
    return {
      kind: "freq",
      text: `every ${minuteStep} minutes during every ${hourStep} hours`,
    };
  }
  return {
    kind: "freq",
    text: `at minute ${minuteField} of hour ${hourField}`,
  };
}

/** Human description of a five-field cron expression (UTC). */
export function describeCron(expression: string): string {
  const fields = expression.trim().split(/\s+/);
  if (fields.length !== 5) {
    return "Invalid cron expression";
  }
  const [minuteField = "", hourField = "", domField = "", monthField = "", dowField = ""] = fields;
  const minuteValues = parseCronField(minuteField, 0, 59);
  const hourValues = parseCronField(hourField, 0, 23);
  const domValues = parseCronField(domField, 1, 31);
  const monthValues = parseCronField(monthField, 1, 12, MONTH_ALIASES);
  const dowRaw = parseCronField(dowField, 0, 7, DAY_ALIASES);
  if (
    minuteValues === null ||
    hourValues === null ||
    domValues === null ||
    monthValues === null ||
    dowRaw === null
  ) {
    return "Invalid cron expression";
  }
  const dowValues = [...new Set(dowRaw.map((value) => (value === 7 ? 0 : value)))].sort(
    (a, b) => a - b,
  );
  const domAny = domField === "*";
  const monthAny = monthField === "*";
  const dowAny = dowField === "*" || dowValues.length === 7;
  const dow = dowAny ? null : describeDaysOfWeek(dowValues);
  const domList = joinWords(domValues.map((value) => `the ${ordinal(value)}`));
  const monthList = joinWords(
    monthValues.map((value) => MONTH_NAMES[value - 1] ?? `month ${value}`),
  );

  let fixedDay = "";
  let onSuffix = "";
  if (!domAny && !monthAny && !dowAny && dow !== null) {
    fixedDay = `${dow.every} and on ${domList} of ${monthList}`;
    onSuffix = `${dow.on} and on ${domList} of ${monthList}`;
  } else if (!domAny && dowAny) {
    fixedDay = monthAny ? `on ${domList} of every month` : `on ${domList} of ${monthList}`;
    onSuffix = fixedDay;
  } else if (!dowAny && dow !== null) {
    fixedDay = monthAny ? dow.every : `${dow.every} in ${monthList}`;
    onSuffix = monthAny ? dow.on : `${dow.on} in ${monthList}`;
  } else if (!monthAny) {
    fixedDay = `every day in ${monthList}`;
    onSuffix = `in ${monthList}`;
  }

  const time = describeTime(minuteField, hourField, minuteValues, hourValues);
  if (time.kind === "fixed") {
    return `${fixedDay === "" ? "every day" : fixedDay} ${time.text}`;
  }
  return onSuffix === "" ? time.text : `${time.text} ${onSuffix}`;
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
