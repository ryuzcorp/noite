/**
 * `POST /ai/toMarkdown`: local conversion for text, Markdown, HTML, CSV and
 * JSON documents. No upstream model is involved; unsupported types answer a
 * clear 415 JSON refusal the Void runtime surfaces to the app.
 *
 * Input accepts the shape Void sends over its JSON transport:
 * `{ inputs: [{ name, blob?, text?, content?, mimeType? }, ...], options? }`.
 * Because a `Blob` does not survive JSON, `blob` may be a string, a data URL,
 * `{ __voidFile, data, type }` (base64), a byte array, or a base64 string
 * with `encoding: "base64"`; `text`/`content`/`data` are accepted directly.
 */
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: document payloads are untrusted JSON */
import { asString, isRecord, json } from "./auth.ts";

interface DocumentInput {
  readonly name: string;
  readonly mimeType: string;
  readonly text: string;
}

class UnsupportedDocumentError extends Error {
  readonly status: 400 | 415;

  constructor(message: string, status: 400 | 415 = 415) {
    super(message);
    this.name = "UnsupportedDocumentError";
    this.status = status;
  }

  getName(): string {
    return this.name;
  }
}

const ENTITY_NAMES: Readonly<Record<string, string>> = {
  amp: "&",
  apos: "'",
  copy: "©",
  gt: ">",
  hellip: "…",
  laquo: "«",
  lt: "<",
  mdash: "—",
  nbsp: " ",
  ndash: "–",
  quot: '"',
  raquo: "»",
  reg: "®",
  trade: "™",
};

const decodeEntities = (value: string): string =>
  value.replaceAll(
    /&(?<entity>#x[\da-f]+|#\d+|[a-z][a-z\d]+);/giu,
    (match, entity: string) => {
      if (entity[0] === "#") {
        const hex = entity[1]?.toLowerCase() === "x";
        const radix = hex ? 16 : 10;

        const codePoint = Number.parseInt(
          hex ? entity.slice(2) : entity.slice(1),
          radix
        );

        if (
          Number.isFinite(codePoint) &&
          codePoint > 0 &&
          codePoint <= 0x10_ff_ff
        ) {
          try {
            return String.fromCodePoint(codePoint);
          } catch {
            return match;
          }
        }

        return match;
      }

      return ENTITY_NAMES[entity.toLowerCase()] ?? match;
    }
  );

const mimeFromExtension = (name: string): string | null => {
  const lower = name.toLowerCase();
  const dot = lower.lastIndexOf(".");

  if (dot === -1) {
    return null;
  }

  switch (lower.slice(dot + 1)) {
    case "csv": {
      return "text/csv";
    }

    case "htm":
    case "html": {
      return "text/html";
    }

    case "json": {
      return "application/json";
    }

    case "markdown":
    case "md": {
      return "text/markdown";
    }

    case "txt":
    case "text": {
      return "text/plain";
    }

    default: {
      return null;
    }
  }
};

const isSupportedMimeType = (mimeType: string): boolean =>
  mimeType === "text/plain" ||
  mimeType === "text/markdown" ||
  mimeType === "text/x-markdown" ||
  mimeType === "text/html" ||
  mimeType === "text/csv" ||
  mimeType === "application/csv" ||
  mimeType === "text/json" ||
  mimeType === "application/json" ||
  mimeType.endsWith("+json");

const normalizeMimeType = (raw: string | null): string | null => {
  if (!raw) {
    return null;
  }

  const mime = raw.split(";")[0]?.trim().toLowerCase() ?? "";

  return mime.length > 0 ? mime : null;
};

const decodeBase64Text = (value: string, name: string): string => {
  let binary: string;

  try {
    binary = atob(value.trim());
  } catch {
    throw new UnsupportedDocumentError(
      `toMarkdown cannot decode base64 content for ${name}`,
      400
    );
  }

  const bytes = new Uint8Array(binary.length);

  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.codePointAt(index) ?? 0;
  }

  return decodeUtf8(bytes, name);
};

const decodeUtf8 = (bytes: Uint8Array, name: string): string => {
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    throw new UnsupportedDocumentError(
      `toMarkdown cannot read ${name}: the document is not UTF-8 text`
    );
  }
};

const bytesFromUnknown = (value: unknown): Uint8Array | null => {
  if (Array.isArray(value) && value.every((v) => typeof v === "number")) {
    return Uint8Array.from(value);
  }

  if (!isRecord(value)) {
    return null;
  }

  const keys = Object.keys(value);

  if (
    keys.length === 0 ||
    !keys.every((key) => /^\d+$/u.test(key)) ||
    !keys.every((key) => typeof value[key] === "number")
  ) {
    return null;
  }

  const length = Math.max(...keys.map(Number)) + 1;
  const bytes = new Uint8Array(length);

  for (const key of keys) {
    bytes[Number(key)] = Number(value[key]);
  }

  return bytes;
};

const decodeDataUrl = (
  value: string
): { mimeType: string | null; text: string } => {
  const match =
    /^data:(?<mime>[^;,]*)(?<base64>;base64)?,(?<payload>.*)$/su.exec(value);

  if (!match) {
    return { mimeType: null, text: value };
  }

  const mimeType = normalizeMimeType(match.groups?.mime ?? "");
  const isBase64 = (match.groups?.base64 ?? "").length > 0;
  const payload = match.groups?.payload ?? "";

  if (isBase64) {
    let binary: string;

    try {
      binary = atob(payload);
    } catch {
      throw new UnsupportedDocumentError(
        "toMarkdown received invalid data URL base64",
        400
      );
    }

    const bytes = Uint8Array.from(binary, (char) => char.codePointAt(0) ?? 0);

    return { mimeType, text: decodeUtf8(bytes, "data URL") };
  }

  try {
    return { mimeType, text: decodeURIComponent(payload) };
  } catch {
    return { mimeType, text: payload };
  }
};

// oxlint-disable-next-line complexity -- document envelope has one branch per accepted JSON transport shape
const extractDocument = (raw: unknown, index: number): DocumentInput => {
  if (typeof raw === "string") {
    return {
      mimeType: "text/plain",
      name: `document-${index + 1}.txt`,
      text: raw,
    };
  }

  if (!isRecord(raw)) {
    throw new UnsupportedDocumentError(
      "toMarkdown input must be a document object or a string",
      400
    );
  }

  const name = asString(raw.name) ?? `document-${index + 1}`;

  const declaredMime =
    normalizeMimeType(asString(raw.mimeType)) ??
    normalizeMimeType(asString(raw.contentType)) ??
    normalizeMimeType(asString(raw.type));

  let dataUrlMime: string | null = null;
  let extracted: string | null = null;

  const assignDataUrl = (value: string): boolean => {
    if (!value.startsWith("data:")) {
      return false;
    }

    const decoded = decodeDataUrl(value);

    dataUrlMime = decoded.mimeType;
    extracted = decoded.text;

    return true;
  };

  if (typeof raw.text === "string") {
    extracted = raw.text;
  } else if (typeof raw.content === "string") {
    if (!assignDataUrl(raw.content)) {
      extracted = raw.content;
    }
  } else if (typeof raw.data === "string") {
    if (!assignDataUrl(raw.data)) {
      extracted =
        raw.encoding === "base64" ? decodeBase64Text(raw.data, name) : raw.data;
    }
  } else if (typeof raw.base64 === "string") {
    extracted = decodeBase64Text(raw.base64, name);
  } else if (typeof raw.blobBase64 === "string") {
    extracted = decodeBase64Text(raw.blobBase64, name);
  } else if (raw.blob !== undefined) {
    const { blob } = raw;

    if (typeof blob === "string") {
      if (!assignDataUrl(blob)) {
        extracted =
          raw.encoding === "base64" ? decodeBase64Text(blob, name) : blob;
      }
    } else if (isRecord(blob) && blob.__voidFile === true) {
      const payload = asString(blob.data);

      if (!payload) {
        throw new UnsupportedDocumentError(
          `toMarkdown input ${name} has no readable bytes`,
          400
        );
      }

      const fileMime = normalizeMimeType(asString(blob.type));

      const text =
        fileMime && !isSupportedMimeType(fileMime)
          ? (() => {
              throw new UnsupportedDocumentError(
                `toMarkdown supports text, Markdown, HTML, CSV and JSON only; cannot convert ${fileMime} (${name})`
              );
            })()
          : decodeBase64Text(payload, name);

      extracted = text;
      dataUrlMime = fileMime;
    } else if (isRecord(blob) && typeof blob.data === "string") {
      if (!assignDataUrl(blob.data)) {
        extracted = blob.data;
      }
    } else if (isRecord(blob) && typeof blob.text === "string") {
      extracted = blob.text;
    } else {
      const bytes = bytesFromUnknown(blob);

      if (bytes) {
        extracted = decodeUtf8(bytes, name);
      }
    }
  }

  if (extracted === null) {
    throw new UnsupportedDocumentError(
      `toMarkdown input ${name} has no readable text; send the document as a string, data URL or base64 payload`,
      400
    );
  }

  const mimeType =
    normalizeMimeType(declaredMime) ??
    normalizeMimeType(dataUrlMime) ??
    mimeFromExtension(name) ??
    "text/plain";

  if (!isSupportedMimeType(mimeType)) {
    throw new UnsupportedDocumentError(
      `toMarkdown supports text, Markdown, HTML, CSV and JSON only; cannot convert ${mimeType} (${name})`
    );
  }

  return { mimeType, name, text: extracted };
};

interface HtmlNode {
  readonly attrs: Readonly<Record<string, string>>;
  readonly children: HtmlNodeChild[];
  readonly tag: string;
}

type HtmlNodeChild = HtmlNode | string;

const VOID_TAGS = new Set([
  "area",
  "base",
  "br",
  "col",
  "embed",
  "hr",
  "img",
  "input",
  "link",
  "meta",
  "param",
  "source",
  "track",
  "wbr",
]);

const parseAttributes = (raw: string): Record<string, string> => {
  const attrs: Record<string, string> = {};

  const pattern =
    /(?<name>[a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*(?:=\s*(?:"(?<doubleQuoted>[^"]*)"|'(?<singleQuoted>[^']*)'|(?<unquoted>[^\s"'=<>`]+)))?/gu;

  for (const match of raw.matchAll(pattern)) {
    const name = match.groups?.name?.toLowerCase();

    if (!name) {
      continue;
    }

    const value =
      match.groups?.doubleQuoted ??
      match.groups?.singleQuoted ??
      match.groups?.unquoted ??
      "";

    attrs[name] = decodeEntities(value);
  }

  return attrs;
};

// oxlint-disable-next-line complexity -- HTML tokenizer handles comments, closing tags, opens and text
const parseHtml = (html: string): HtmlNode => {
  const root: HtmlNode = { attrs: {}, children: [], tag: "#root" };
  const stack: HtmlNode[] = [root];

  const tokenPattern = /<!--[\s\S]*?-->|<\/?[a-zA-Z][^>]*>|[^<]+|</gu;

  for (const match of html.matchAll(tokenPattern)) {
    const [token] = match;

    if (token.startsWith("<!--")) {
      continue;
    }

    if (token.startsWith("</")) {
      const name = /^<\/\s*(?<tagName>[a-zA-Z][\w:-]*)/u
        .exec(token)
        ?.groups?.tagName.toLowerCase();

      if (!name) {
        continue;
      }

      for (let depth = stack.length - 1; depth > 0; depth -= 1) {
        if (stack[depth]?.tag === name) {
          stack.length = depth;

          break;
        }
      }

      continue;
    }

    if (token.startsWith("<")) {
      const open =
        /^<\s*(?<tagName>[a-zA-Z][\w:-]*)(?<rawAttrs>[\s\S]*?)\/?>$/u.exec(
          token
        );

      if (!open) {
        stack.at(-1)?.children.push(token);

        continue;
      }

      const tag = (open.groups?.tagName ?? "").toLowerCase();
      const rawAttrs = open.groups?.rawAttrs ?? "";

      const selfClosing = token.endsWith("/>") || VOID_TAGS.has(tag);

      const node: HtmlNode = {
        attrs: parseAttributes(rawAttrs),
        children: [],
        tag,
      };

      stack.at(-1)?.children.push(node);

      if (!selfClosing) {
        stack.push(node);
      }

      continue;
    }

    stack.at(-1)?.children.push(token);
  }

  return root;
};

const escapeTableCell = (value: string): string =>
  value.replaceAll("|", "\\|").replaceAll(/\r?\n/gu, "<br>").trim();

const inlineText = (children: readonly HtmlNodeChild[]): string =>
  renderHtmlChildren(children).replaceAll(/\s+/gu, " ").trim();

const textContent = (children: readonly HtmlNodeChild[]): string => {
  let out = "";

  for (const child of children) {
    if (typeof child === "string") {
      out += decodeEntities(child);

      continue;
    }

    if (child.tag === "br") {
      out += "\n";

      continue;
    }

    if (child.tag === "script" || child.tag === "style") {
      continue;
    }

    out += textContent(child.children);
  }

  return out;
};

const renderList = (node: HtmlNode, depth: number): string => {
  const ordered = node.tag === "ol";
  const lines: string[] = [];
  let itemNumber = 0;

  for (const child of node.children) {
    if (typeof child === "string" || child.tag !== "li") {
      continue;
    }

    itemNumber += 1;
    const nested: HtmlNode[] = [];
    const contentChildren: HtmlNodeChild[] = [];

    for (const part of child.children) {
      if (
        typeof part !== "string" &&
        (part.tag === "ul" || part.tag === "ol")
      ) {
        nested.push(part);
      } else {
        contentChildren.push(part);
      }
    }

    const content = renderHtmlChildren(contentChildren)
      .split(/\r?\n/u)
      .map((line) => line.trim())
      .filter((line) => line.length > 0);

    const indent = "  ".repeat(depth);
    const marker = ordered ? `${itemNumber}. ` : "- ";
    const first = content[0] ?? "";

    lines.push(`${indent}${marker}${first}`);

    for (const extra of content.slice(1)) {
      lines.push(`${indent}  ${extra}`);
    }

    for (const list of nested) {
      const rendered = renderList(list, depth + 1).trimEnd();

      if (rendered.length > 0) {
        lines.push(rendered);
      }
    }
  }

  return `${lines.join("\n")}\n\n`;
};

const renderTable = (node: HtmlNode): string => {
  const rows: string[][] = [];

  const visit = (current: HtmlNode): void => {
    if (current.tag === "tr") {
      const cells: string[] = [];

      for (const child of current.children) {
        if (typeof child === "string") {
          continue;
        }

        if (child.tag === "th" || child.tag === "td") {
          cells.push(
            escapeTableCell(
              renderHtmlChildren(child.children).replaceAll(/\s+/gu, " ")
            )
          );
        }
      }

      if (cells.length > 0) {
        rows.push(cells);
      }

      return;
    }

    for (const child of current.children) {
      if (typeof child !== "string") {
        visit(child);
      }
    }
  };

  for (const child of node.children) {
    if (typeof child !== "string") {
      visit(child);
    }
  }

  if (rows.length === 0) {
    return "";
  }

  const columns = Math.max(...rows.map((row) => row.length));

  const pad = (row: string[]): string[] => [
    ...row,
    ...Array.from({ length: columns - row.length }, () => ""),
  ];

  const formatRow = (row: string[]): string => `| ${pad(row).join(" | ")} |`;

  const lines = [
    formatRow(rows[0] ?? []),
    `| ${Array.from({ length: columns }, () => "---").join(" | ")} |`,
    ...rows.slice(1).map(formatRow),
  ];

  return `${lines.join("\n")}\n\n`;
};

// oxlint-disable-next-line complexity -- HTML tag dispatch table; each tag maps to one Markdown rendering
const renderHtmlNode = (node: HtmlNode): string => {
  const { tag } = node;

  if (
    tag === "script" ||
    tag === "style" ||
    tag === "head" ||
    tag === "noscript" ||
    tag === "template"
  ) {
    return "";
  }

  if (tag === "br") {
    return "\n";
  }

  if (tag === "hr") {
    return "\n\n---\n\n";
  }

  if (tag === "img") {
    const alt = node.attrs.alt ?? "";
    const src = node.attrs.src ?? "";

    return src ? `![${alt}](${src})` : alt;
  }

  if (/^h[1-6]$/u.test(tag)) {
    const level = Number(tag[1]);
    const text = inlineText(node.children);

    return text ? `${"#".repeat(level)} ${text}\n\n` : "";
  }

  if (
    tag === "p" ||
    tag === "div" ||
    tag === "section" ||
    tag === "article" ||
    tag === "header" ||
    tag === "footer" ||
    tag === "main" ||
    tag === "aside" ||
    tag === "nav" ||
    tag === "figure" ||
    tag === "figcaption" ||
    tag === "address"
  ) {
    const body = renderHtmlChildren(node.children).trim();

    return body ? `${body}\n\n` : "";
  }

  if (tag === "pre") {
    const code = textContent(node.children).replace(/^\n/u, "").trimEnd();

    const firstChild = node.children.find(
      (child): child is HtmlNode =>
        typeof child !== "string" && child.tag === "code"
    );

    const className = firstChild?.attrs.class ?? "";

    const language =
      /(?:^|\s)(?:language|lang)-(?<language>[\w-]+)/u.exec(className)?.groups
        ?.language ?? "";

    const fence = code.includes("```") ? "~~~~" : "```";

    return `${fence}${language}\n${code}\n${fence}\n\n`;
  }

  if (tag === "code") {
    const code = textContent(node.children);
    const ticks = code.includes("`") ? "``" : "`";
    const padding = code.startsWith("`") || code.endsWith("`") ? " " : "";

    return `${ticks}${padding}${code}${padding}${ticks}`;
  }

  if (tag === "strong" || tag === "b") {
    const body = inlineText(node.children);

    return body ? `**${body}**` : "";
  }

  if (tag === "em" || tag === "i") {
    const body = inlineText(node.children);

    return body ? `*${body}*` : "";
  }

  if (tag === "del" || tag === "s" || tag === "strike") {
    const body = inlineText(node.children);

    return body ? `~~${body}~~` : "";
  }

  if (tag === "a") {
    const body = inlineText(node.children);
    const href = node.attrs.href ?? "";

    if (!href) {
      return body;
    }

    const title = node.attrs.title ? ` "${node.attrs.title}"` : "";

    return `[${body}](${href.replaceAll(")", "\\)")}${title})`;
  }

  if (tag === "ul" || tag === "ol") {
    return renderList(node, 0);
  }

  if (tag === "li") {
    return `- ${inlineText(node.children)}\n`;
  }

  if (tag === "blockquote") {
    const body = renderHtmlChildren(node.children).trim();

    const quoted = body
      .split(/\r?\n/u)
      .map((line) => (line.length > 0 ? `> ${line}` : ">"))
      .join("\n");

    return quoted ? `${quoted}\n\n` : "";
  }

  if (tag === "table") {
    return renderTable(node);
  }

  return renderHtmlChildren(node.children);
};

const renderHtmlChildren = (children: readonly HtmlNodeChild[]): string => {
  let out = "";

  for (const child of children) {
    if (typeof child === "string") {
      out += decodeEntities(child).replaceAll(/[\t\r\n ]+/gu, " ");

      continue;
    }

    out += renderHtmlNode(child);
  }

  return out;
};

export const htmlToMarkdown = (html: string): string => {
  const cleaned = html
    .replaceAll(/<!--[\s\S]*?-->/gu, "")
    .replaceAll(
      /<(?<tagName>script|style|head|noscript|template)\b[^>]*>[\s\S]*?<\/\k<tagName>\s*>/giu,
      ""
    );

  return renderHtmlChildren(parseHtml(cleaned).children)
    .replaceAll(/[ \t]+\n/gu, "\n")
    .replaceAll(/\n[ \t]+\n/gu, "\n\n")
    .replaceAll(/\n{3,}/gu, "\n\n")
    .trim();
};

// oxlint-disable-next-line complexity -- CSV state machine tracks quotes, CRLF and cell state
const parseCsv = (text: string): string[][] => {
  const rows: string[][] = [];
  let row: string[] = [];
  let cell = "";
  let inQuotes = false;

  for (let index = 0; index < text.length; index += 1) {
    const char = text[index] ?? "";

    if (inQuotes) {
      if (char === '"') {
        if (text[index + 1] === '"') {
          cell += '"';
          index += 1;
        } else {
          inQuotes = false;
        }
      } else {
        cell += char;
      }

      continue;
    }

    if (char === '"' && cell.length === 0) {
      inQuotes = true;
    } else if (char === ",") {
      row.push(cell);
      cell = "";
    } else if (char === "\r" || char === "\n") {
      if (char === "\r" && text[index + 1] === "\n") {
        index += 1;
      }

      row.push(cell);
      cell = "";
      rows.push(row);
      row = [];
    } else {
      cell += char;
    }
  }

  if (inQuotes) {
    throw new UnsupportedDocumentError(
      "toMarkdown received an unterminated CSV quote",
      400
    );
  }

  if (cell.length > 0 || row.length > 0) {
    row.push(cell);
    rows.push(row);
  }

  while (
    rows.length > 0 &&
    rows.at(-1)?.length === 1 &&
    rows.at(-1)?.[0] === ""
  ) {
    rows.pop();
  }

  return rows;
};

const escapeCsvCell = (value: string): string =>
  escapeTableCell(value).replaceAll("\\|", "\\|");

const csvToMarkdown = (text: string): string => {
  const rows = parseCsv(text);

  if (rows.length === 0) {
    return "";
  }

  const columns = Math.max(...rows.map((row) => row.length));

  const format = (row: string[]): string => {
    const padded = [
      ...row.map(escapeCsvCell),
      ...Array.from({ length: columns - row.length }, () => ""),
    ];

    return `| ${padded.join(" | ")} |`;
  };

  const lines = [
    format(rows[0] ?? []),
    `| ${Array.from({ length: columns }, () => "---").join(" | ")} |`,
    ...rows.slice(1).map(format),
  ];

  return `${lines.join("\n")}\n`;
};

const jsonToMarkdown = (text: string, name: string): string => {
  let parsed: unknown;

  try {
    parsed = JSON.parse(text);
  } catch {
    throw new UnsupportedDocumentError(
      `toMarkdown cannot parse JSON document ${name}`,
      400
    );
  }

  return `\`\`\`json\n${JSON.stringify(parsed, null, 2)}\n\`\`\``;
};

const convertDocument = (document: DocumentInput): string => {
  const { mimeType } = document;

  if (mimeType === "text/markdown" || mimeType === "text/x-markdown") {
    return document.text;
  }

  if (mimeType === "text/html") {
    return htmlToMarkdown(document.text);
  }

  if (mimeType === "text/csv" || mimeType === "application/csv") {
    return csvToMarkdown(document.text);
  }

  if (
    mimeType === "application/json" ||
    mimeType === "text/json" ||
    mimeType.endsWith("+json")
  ) {
    return jsonToMarkdown(document.text, document.name);
  }

  return document.text;
};

const conversionFor = (document: DocumentInput) => {
  const data = convertDocument(document);

  return {
    data,
    format: "markdown",
    id: document.name,
    mimeType: document.mimeType,
    name: document.name,
    tokens: Math.ceil(data.length / 4),
  };
};

const parseItems = (
  body: Record<string, unknown>
): {
  readonly single: boolean;
  readonly items: unknown[];
} => {
  let raw = body.inputs ?? body.files;

  if (isRecord(raw) && Array.isArray(raw.files) && raw.name === undefined) {
    raw = raw.files;
  }

  if (Array.isArray(raw)) {
    return { items: raw, single: false };
  }

  if (raw !== undefined) {
    return { items: [raw], single: true };
  }

  return { items: [], single: false };
};

export const handleAiToMarkdown = (body: Record<string, unknown>): Response => {
  const { items, single } = parseItems(body);

  if (items.length === 0) {
    return json(
      {
        error: "toMarkdown inputs required",
        message: "Send one document or an array of documents as `inputs`.",
      },
      400
    );
  }

  try {
    const documents = items.map((item, index) => extractDocument(item, index));
    const results = documents.map(conversionFor);

    return json(single ? results[0] : results);
  } catch (error) {
    if (!(error instanceof UnsupportedDocumentError)) {
      throw error;
    }

    return json(
      {
        error:
          error.status === 415
            ? "unsupported file type"
            : "invalid toMarkdown input",
        message: error.message,
      },
      error.status
    );
  }
};
