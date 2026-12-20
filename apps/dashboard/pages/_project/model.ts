// Project configuration models: dotenv parsing, domain DNS models, and
// cron descriptions. Pure functions, tested in `./model.test.ts`.
import type { SettingsDomain } from "../_shared/runner/api.ts";

export interface ParsedEnvEntry {
  name: string;
  value: string;
  line: number;
}

export interface DotenvError {
  line: number;
  text: string;
  message: string;
}

export interface DotenvParseResult {
  entries: ParsedEnvEntry[];
  errors: DotenvError[];
  duplicates: string[];
}

export const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;

/** Parse paste-style `.env` text into entries with line numbers. Supports
 * comments, blank lines, `export` prefixes, single/double quotes (with escapes
 * in double quotes), inline comments on unquoted values, and last-wins
 * duplicate keys. Invalid lines are reported instead of silently dropped. */
export function parseDotenv(source: string): DotenvParseResult {
  const entries: ParsedEnvEntry[] = [];
  const errors: DotenvError[] = [];
  const duplicates: string[] = [];
  const lines = source.split(/\r?\n/);
  for (let index = 0; index < lines.length; index += 1) {
    const raw = lines[index] ?? "";
    const line = index + 1;
    let trimmed = raw.trim();
    if (trimmed === "" || trimmed.startsWith("#")) {
      continue;
    }
    if (/^export\s+/i.test(trimmed)) {
      trimmed = trimmed.replace(/^export\s+/i, "");
    }
    const eq = trimmed.indexOf("=");
    if (eq <= 0) {
      errors.push({ line, message: "Expected KEY=VALUE.", text: raw });
      continue;
    }
    const name = trimmed.slice(0, eq).trim();
    if (!ENV_NAME.test(name)) {
      errors.push({
        line,
        message: "Names start with a letter or _ and use letters, numbers, and _.",
        text: raw,
      });
      continue;
    }
    let rest = trimmed.slice(eq + 1).trim();
    let value = "";
    let parsed = true;
    if (rest.startsWith('"')) {
      let out = "";
      let closed = false;
      let cursor = 1;
      for (; cursor < rest.length; cursor += 1) {
        const ch = rest[cursor] ?? "";
        if (ch === "\\") {
          const next = rest[cursor + 1];
          if (next === undefined) {
            break;
          }
          cursor += 1;
          if (next === "n") {
            out += "\n";
          } else if (next === "r") {
            out += "\r";
          } else if (next === "t") {
            out += "\t";
          } else if (next === '"') {
            out += '"';
          } else if (next === "\\") {
            out += "\\";
          } else {
            out += next;
          }
        } else if (ch === '"') {
          closed = true;
          cursor += 1;
          break;
        } else {
          out += ch;
        }
      }
      if (!closed) {
        errors.push({ line, message: "Unterminated double-quoted value.", text: raw });
        parsed = false;
      } else {
        const tail = rest.slice(cursor).trim();
        if (tail !== "" && !tail.startsWith("#")) {
          errors.push({ line, message: "Unexpected text after quoted value.", text: raw });
          parsed = false;
        } else {
          value = out;
        }
      }
    } else if (rest.startsWith("'")) {
      const end = rest.indexOf("'", 1);
      if (end === -1) {
        errors.push({ line, message: "Unterminated single-quoted value.", text: raw });
        parsed = false;
      } else {
        const tail = rest.slice(end + 1).trim();
        if (tail !== "" && !tail.startsWith("#")) {
          errors.push({ line, message: "Unexpected text after quoted value.", text: raw });
          parsed = false;
        } else {
          value = rest.slice(1, end);
        }
      }
    } else {
      const comment = rest.search(/\s+#/);
      if (comment !== -1) {
        rest = rest.slice(0, comment);
      }
      value = rest.trimEnd();
    }
    if (!parsed) {
      continue;
    }
    if (duplicates.includes(name)) {
      const previous = entries.findIndex((entry) => entry.name === name);
      if (previous !== -1) {
        entries.splice(previous, 1);
      }
    } else if (entries.some((entry) => entry.name === name)) {
      duplicates.push(name);
      const previous = entries.findIndex((entry) => entry.name === name);
      if (previous !== -1) {
        entries.splice(previous, 1);
      }
    }
    entries.push({ line, name, value });
  }
  return { duplicates, entries, errors };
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

export function normalizeHostname(hostname: string): string {
  return hostname.trim().toLowerCase().replace(/\.+$/, "");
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
