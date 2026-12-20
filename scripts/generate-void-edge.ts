#!/usr/bin/env bun
/**
 * Generate (or verify) the Noite edge-dispatch artifact and the ISR key test
 * vectors from the pinned Void npm packages (`void` 1.18.1).
 *
 * The edge wrapper (`apps/runner/src/api/void_platform/edge_wrap.rs`) embeds
 * `@void/edge`'s routing, headers, https and pages-protocol modules; the ISR
 * key vectors are the pinned `@void/isr`'s own outputs for Noite's Rust
 * purge matcher and the cohosted proxy's ported helpers. Both are checked in
 * so the runner binary needs no Node package, and `--check` (CI) regenerates
 * them from the pinned tarballs and fails on any byte drift.
 *
 *   bun scripts/generate-void-edge.ts          # regenerate both files
 *   bun scripts/generate-void-edge.ts --check  # CI: checked-in == pinned Void
 */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = new URL("../", import.meta.url).pathname;

/** Exact `void` npm version the dashboard and conformance replay pin. */
const VOID_VERSION = "1.18.1";

const PACKAGES = {
  edge: {
    integrity:
      "sha512-74KmCBahBmeY3VQNIdnv2Ler+sODBmQ13uKyLmnIQcXn/6933TOHmkVP0xrcn/NJqPpBFcRoxepTMc1TA5Mo5A==",
    name: "@void/edge",
    url: `https://registry.npmjs.org/@void/edge/-/edge-${VOID_VERSION}.tgz`,
  },
  isr: {
    integrity:
      "sha512-yFt+C/l88HuHde+00MuXcjLsF4AhOndtLs6PdDx3/T7F5emUOfLiAy30YE9l1sYjBhaIYyI5erm+JLVl9aSf4g==",
    name: "@void/isr",
    url: `https://registry.npmjs.org/@void/isr/-/isr-${VOID_VERSION}.tgz`,
  },
} as const;

const ARTIFACT = "apps/runner/src/api/void_platform/void_edge.gen.js";
const VECTORS = "apps/void-proxy/isr-vectors.json";

const fail = (message: string): never => {
  console.error(`generate-void-edge: ${message}`);
  process.exit(1);
};

const sha = (
  bytes: Uint8Array,
  algorithm: "sha256" | "sha512",
  encoding: "base64" | "hex"
): string => createHash(algorithm).update(bytes).digest(encoding);

const checkPinConsumers = (): void => {
  // SAFETY: package.json is repo-owned JSON; only devDependencies.void is read.
  const dashboard = JSON.parse(
    readFileSync(path.join(root, "apps/dashboard/package.json"), "utf-8")
  ) as { devDependencies?: Record<string, string> };

  if (dashboard.devDependencies?.void !== VOID_VERSION) {
    fail(
      `apps/dashboard/package.json pins void ${dashboard.devDependencies?.void ?? "nothing"}, not ${VOID_VERSION}`
    );
  }

  const ci = readFileSync(path.join(root, ".github/workflows/ci.yml"), "utf-8");

  if (!ci.includes(`- void_version: "${VOID_VERSION}"`)) {
    fail(`.github/workflows/ci.yml has no void_version "${VOID_VERSION}" lane`);
  }
};

interface ExtractedPackage {
  dir: string;
  extracted: string;
  sha256: string;
}

const downloadPackage = async (spec: {
  integrity: string;
  name: string;
  url: string;
}): Promise<ExtractedPackage> => {
  const response = await fetch(spec.url, {
    headers: { "user-agent": "noite-generate-void-edge" },
  });

  if (!response.ok) {
    fail(`GET ${spec.url}: HTTP ${response.status}`);
  }

  const bytes = Buffer.from(await response.arrayBuffer());
  const integrity = `sha512-${sha(bytes, "sha512", "base64")}`;

  if (integrity !== spec.integrity) {
    fail(
      `${spec.name}@${VOID_VERSION} tarball sha512 ${integrity} != pin ${spec.integrity}`
    );
  }

  const dir = mkdtempSync(path.join(tmpdir(), "noite-void-"));
  const tarball = path.join(dir, "package.tgz");
  const extracted = path.join(dir, "extract");
  writeFileSync(tarball, bytes);
  mkdirSync(extracted);

  const tar = spawnSync("tar", ["-xzf", tarball, "-C", extracted], {
    encoding: "utf-8",
  });

  if (tar.status !== 0) {
    rmSync(dir, { force: true, recursive: true });
    fail(`tar: ${tar.stderr}`);
  }

  // SAFETY: pinned tarball's package.json; version is checked against the pin.
  const packageJson = JSON.parse(
    readFileSync(path.join(extracted, "package/package.json"), "utf-8")
  ) as { version?: string };

  if (packageJson.version !== VOID_VERSION) {
    rmSync(dir, { force: true, recursive: true });
    fail(
      `${spec.name} tarball is version ${packageJson.version ?? "unknown"}, expected ${VOID_VERSION}`
    );
  }

  return { dir, extracted, sha256: sha(bytes, "sha256", "hex") };
};

/**
 * The wrapper needs these modules (everything before `runtime.ts`, minus
 * access/client-manifest): they are contiguous in the package's bundled
 * `dist/index.mjs`, carry no imports of their own, and use only each other.
 * Slicing the pinned bundle is deterministic across Bun versions, unlike
 * re-bundling it in CI.
 */
const EDGE_SECTIONS = [
  "pages-protocol",
  "https",
  "pattern",
  "headers",
  "routing-rules",
] as const;

const GLUE_SOURCE = "apps/runner/src/api/void_platform/edge_wrap.rs";

const GLUE_START =
  'format!(\n        r##"// Generated by the Noite runner: per-deploy edge dispatch.';

const JS_KEYWORDS = new Set([
  "await",
  "case",
  "catch",
  "class",
  "delete",
  "do",
  "else",
  "finally",
  "for",
  "function",
  "if",
  "in",
  "instanceof",
  "new",
  "return",
  "super",
  "switch",
  "this",
  "throw",
  "try",
  "typeof",
  "void",
  "while",
  "with",
  "yield",
]);

const JS_GLOBALS = new Set([
  "AbortController",
  "Array",
  "BigInt",
  "Blob",
  "Boolean",
  "Date",
  "Error",
  "FormData",
  "Function",
  "Headers",
  "Int32Array",
  "JSON",
  "Map",
  "Math",
  "Number",
  "Object",
  "Promise",
  "Proxy",
  "Reflect",
  "Request",
  "Response",
  "Set",
  "String",
  "Symbol",
  "TextDecoder",
  "TextEncoder",
  "Uint8Array",
  "URL",
  "clearTimeout",
  "console",
  "crypto",
  "decodeURIComponent",
  "encodeURIComponent",
  "isNaN",
  "parseFloat",
  "parseInt",
  "queueMicrotask",
  "setTimeout",
  "structuredClone",
]);

const addParamNames = (
  params: string | undefined,
  names: Set<string>
): void => {
  for (const param of (params ?? "").split(",")) {
    const [name = ""] = param.trim().split(/[=\s]/u);

    if (name) {
      names.add(name);
    }
  }
};

/** Identifiers defined inside the glue template (functions, params, methods, consts). */
const glueLocalNames = (glue: string): Set<string> => {
  const names = new Set<string>();

  for (const match of glue.matchAll(
    /\bfunction\s+(?<name>[A-Za-z_$][\w$]*)\s*\((?<params>[^)]*)\)/gu
  )) {
    names.add(match.groups?.name ?? "");
    addParamNames(match.groups?.params, names);
  }

  for (const match of glue.matchAll(
    /\b(?:const|let|var)\s+(?<name>[A-Za-z_$][\w$]*)/gu
  )) {
    names.add(match.groups?.name ?? "");
  }

  for (const match of glue.matchAll(
    /\b(?:async\s+)?\((?<params>[^()]*)\)\s*=>/gu
  )) {
    addParamNames(match.groups?.params, names);
  }

  for (const match of glue.matchAll(
    /(?:^|[{,;])\s*(?:async\s+)?(?<name>[A-Za-z_$][\w$]*)\s*\((?<params>[^)]*)\)\s*\{/gmu
  )) {
    const name = match.groups?.name ?? "";

    if (!JS_KEYWORDS.has(name)) {
      names.add(name);
      addParamNames(match.groups?.params, names);
    }
  }

  return names;
};

/**
 * Every artifact function the emitted glue calls. Scanned from the Rust glue
 * template rather than hand-listed, so a new call site cannot be forgotten
 * when the pinned package layout changes.
 */
const glueCalledSymbols = (): string[] => {
  const rust = readFileSync(path.join(root, GLUE_SOURCE), "utf-8");
  const start = rust.indexOf(GLUE_START);

  if (start === -1) {
    fail(`${GLUE_SOURCE} has no expected edge glue template`);
  }

  const contentStart = start + GLUE_START.length - 1;
  const end = rust.indexOf('"##', contentStart);

  if (end === -1) {
    fail(`${GLUE_SOURCE} edge glue template is unterminated`);
  }

  const glue = rust
    .slice(contentStart, end)
    .replaceAll(/\/\*[\s\S]*?\*\//gu, "")
    .replaceAll(/^\s*\/\/.*$/gmu, "");

  const localNames = glueLocalNames(glue);
  const symbols = new Set<string>();

  for (const match of glue.matchAll(
    /(?<prefix>^|[^.\w$])(?<name>[A-Za-z_$][\w$]*)\s*\(/gu
  )) {
    const name = match.groups?.name ?? "";

    if (
      !name.startsWith("__") &&
      !localNames.has(name) &&
      !JS_KEYWORDS.has(name) &&
      !JS_GLOBALS.has(name)
    ) {
      symbols.add(name);
    }
  }

  if (symbols.size === 0) {
    fail(`${GLUE_SOURCE} glue template calls no artifact symbols`);
  }

  return [...symbols].toSorted();
};

/** Balanced-brace span of a top-level JS declaration starting at `marker`. */
const braceSpan = (
  source: string,
  marker: string,
  label: string
): [number, number] | null => {
  const start = source.indexOf(marker);

  if (start === -1) {
    return null;
  }

  const open = source.indexOf("{", start);

  if (open === -1) {
    fail(`@void/edge@${VOID_VERSION} ${label} has no body`);
  }

  let depth = 0;

  for (let i = open; i < source.length; i += 1) {
    const char = source[i];

    if (char === "{") {
      depth += 1;
    } else if (char === "}") {
      depth -= 1;

      if (depth === 0) {
        return [start, i + 1];
      }
    }
  }

  fail(`@void/edge@${VOID_VERSION} ${label} body is unterminated`);
};

/**
 * Dispatch must never build a RegExp from tenant pattern text. Upstream's
 * pinned slice keeps an unused compatibility `toRegExp` definition and a lazy
 * `get regex()` view on compiled objects; forbid every access to either from
 * anywhere else in the slice (and any RegExp constructor outside toRegExp).
 */
const assertNoRegexpDispatch = (body: string): void => {
  const toRegExpSpan = braceSpan(body, "function toRegExp(", "toRegExp");
  const getRegexSpan = braceSpan(body, "get regex(", "get regex");

  const allowedAccess = [toRegExpSpan, getRegexSpan].filter(
    (span): span is [number, number] => span !== null
  );

  for (const match of body.matchAll(/\.regex\b|\btoRegExp\s*\(/gu)) {
    const index = match.index ?? 0;

    if (!allowedAccess.some(([start, end]) => index >= start && index < end)) {
      fail(
        `@void/edge@${VOID_VERSION} slice uses ${match[0].trim()} outside the pinned toRegExp/get regex definitions; dispatch must not build RegExp from tenant pattern text`
      );
    }
  }

  for (const match of body.matchAll(/\bRegExp\s*\(|\bnew\s+RegExp\b/gu)) {
    const index = match.index ?? 0;

    if (
      toRegExpSpan === null ||
      index < toRegExpSpan[0] ||
      index >= toRegExpSpan[1]
    ) {
      fail(
        `@void/edge@${VOID_VERSION} slice constructs a RegExp outside toRegExp; dispatch must not build RegExp from tenant pattern text`
      );
    }
  }
};

const buildEdgeArtifact = (edge: ExtractedPackage): string => {
  const distDir = path.join(edge.extracted, "package/dist");
  const source = readFileSync(path.join(distDir, "index.mjs"), "utf-8");

  const headerChunk = readdirSync(distDir).find((name) =>
    /^void-headers-.*\.mjs$/u.test(name)
  );

  if (!headerChunk) {
    fail(
      `@void/edge@${VOID_VERSION} dist has no void-headers chunk for VoidHeader`
    );
  }

  const headerSource = readFileSync(path.join(distDir, headerChunk), "utf-8");

  const headerSpan = braceSpan(
    headerSource,
    "const VoidHeader = {",
    "VoidHeader"
  );

  if (!headerSpan) {
    fail(`@void/edge@${VOID_VERSION} VoidHeader definition is missing`);
  }

  const voidHeader = `${headerSource.slice(headerSpan[0], headerSpan[1])};`;

  const startMarker = `// src/${EDGE_SECTIONS[0]}.ts`;
  const endMarker = "// src/runtime.ts";
  const start = source.indexOf(startMarker);

  const end = source.indexOf(endMarker);

  if (start === -1 || end === -1 || end <= start) {
    fail(
      `@void/edge@${VOID_VERSION} dist/index.mjs does not contain the expected ${startMarker}..${endMarker} section`
    );
  }

  const body = source.slice(start, end).trimEnd();

  if (/^(?:import|export)\s/mu.test(body)) {
    fail(
      `@void/edge@${VOID_VERSION} sliced modules carry a top-level import/export`
    );
  }

  for (const symbol of glueCalledSymbols()) {
    if (!body.includes(`function ${symbol}(`)) {
      fail(
        `@void/edge@${VOID_VERSION} slice lacks function ${symbol} called by ${GLUE_SOURCE}`
      );
    }
  }

  assertNoRegexpDispatch(`${voidHeader}\n${body}`);

  return [
    "// @generated by scripts/generate-void-edge.ts — do not edit by hand.",
    `// Source: ${PACKAGES.edge.name}@${VOID_VERSION} (MIT; https://github.com/voidzero-dev/void)`,
    `// Source tarball sha256: ${edge.sha256}; npm integrity: ${PACKAGES.edge.integrity}`,
    `// Modules: void-headers, ${EDGE_SECTIONS.join(", ")}`,
    "",
    "// src/void-headers.ts (VoidHeader names only)",
    voidHeader,
    "",
    body,
    "",
  ].join("\n");
};

interface IsrModule {
  canonicalIsrPathname: (pathname: string) => string;
  denormalizeIsrPath: (normalized: string) => string;
  hashOriginalUrl: (originalUrl: string) => string;
  isrCacheKey: (
    projectId: string,
    deploymentId: string,
    host: string,
    pathname: string,
    originalUrl?: string
  ) => string;
  isrCachePrefix: (projectId: string, deploymentId?: string) => string;
  isrCacheVariantPrefix: (
    projectId: string,
    deploymentId: string,
    host: string,
    pathname: string
  ) => string;
  isrEdgeCacheUrlForToken: (
    hostname: string,
    pathname: string,
    deploymentId: string,
    variant: "html" | "json",
    variantToken?: string | null
  ) => string;
  normalizeIsrPath: (pathname: string) => string;
  splitIsrCacheKey: (fullKey: string) => {
    normalizedPath: string;
    variantToken: string | null;
  };
}

const DIRECT = "__void_direct__";

const buildIsrVectors = async (isr: ExtractedPackage) => {
  const moduleUrl = pathToFileURL(
    path.join(isr.extracted, "package/dist/index.mjs")
  ).href;

  // The module lives in a freshly extracted temp directory selected at run
  // time, so it cannot be a static import.
  // SAFETY: the pinned @void/isr dist module exports every function in IsrModule.
  const mod = (await import(moduleUrl)) as IsrModule;

  const normalizeInputs = [
    "/",
    "/blog/hello",
    "/blog/hello/",
    "blog",
    "",
    "/a//b",
    "/docs/",
    "__index__",
  ];

  const hashInputs = [
    "https://example.com/en/docs?x=1",
    "",
    "https://example.com/café?q=ü",
    "https://example.com/docs",
    "https://example.com/docs?a=1&b=2",
  ];

  const keyInputs: {
    deploymentId: string;
    host: string;
    originalUrl: string | null;
    pathname: string;
    projectId: string;
  }[] = [
    {
      deploymentId: "dep1",
      host: "example.com",
      originalUrl: null,
      pathname: "/",
      projectId: DIRECT,
    },
    {
      deploymentId: "dep1",
      host: "example.com",
      originalUrl: null,
      pathname: "/blog/hello",
      projectId: DIRECT,
    },
    {
      deploymentId: "dep1",
      host: "example.com",
      originalUrl: null,
      pathname: "/blog/hello/",
      projectId: DIRECT,
    },
    {
      deploymentId: "",
      host: "example.com",
      originalUrl: null,
      pathname: "/docs",
      projectId: DIRECT,
    },
    ...hashInputs.map((originalUrl) => ({
      deploymentId: "dep1",
      host: "example.com",
      originalUrl,
      pathname: "/docs",
      projectId: DIRECT,
    })),
  ];

  const prefixInputs: {
    deploymentId: string | null;
    projectId: string;
  }[] = [
    { deploymentId: null, projectId: DIRECT },
    { deploymentId: "", projectId: DIRECT },
    { deploymentId: "dep1", projectId: DIRECT },
    { deploymentId: "dep2", projectId: "proj" },
  ];

  const splitInputs = [
    "blog/hello",
    "docs#rw=6e6839223953d3ba",
    "a/b/c#rw=0123456789abcdef",
    "docs#rw=",
  ];

  const denormalizeInputs = ["__index__", "blog/hello", "docs", ""];

  const canonicalInputs = [
    "/",
    "/blog/hello",
    "/blog/hello/",
    "docs/",
    "/a//b/",
  ];

  const edgeUrlInputs: {
    deploymentId: string;
    hostname: string;
    pathname: string;
    variant: "html" | "json";
    variantToken: string | null;
  }[] = [
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/",
      variant: "html",
      variantToken: null,
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/blog/hello",
      variant: "html",
      variantToken: null,
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/blog/hello",
      variant: "json",
      variantToken: null,
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/blog/hello/",
      variant: "html",
      variantToken: null,
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/docs",
      variant: "html",
      variantToken: "6e6839223953d3ba",
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/docs",
      variant: "json",
      variantToken: "6e6839223953d3ba",
    },
    {
      deploymentId: "",
      hostname: "example.com",
      pathname: "/",
      variant: "html",
      variantToken: null,
    },
    {
      deploymentId: "dep1",
      hostname: "example.com",
      pathname: "/docs",
      variant: "html",
      variantToken: "",
    },
    {
      deploymentId: "dep2",
      hostname: "www.example.com",
      pathname: "/café",
      variant: "json",
      variantToken: "0123456789abcdef",
    },
  ];

  return {
    canonicalIsrPathname: canonicalInputs.map((pathname) => ({
      expected: mod.canonicalIsrPathname(pathname),
      input: pathname,
    })),
    denormalizeIsrPath: denormalizeInputs.map((input) => ({
      expected: mod.denormalizeIsrPath(input),
      input,
    })),
    hashOriginalUrl: hashInputs.map((input) => ({
      expected: mod.hashOriginalUrl(input),
      input,
    })),
    isrCacheKey: keyInputs.map((input) => ({
      ...input,
      expected: mod.isrCacheKey(
        input.projectId,
        input.deploymentId,
        input.host,
        input.pathname,
        input.originalUrl ?? undefined
      ),
    })),
    isrCachePrefix: prefixInputs.map((input) => ({
      ...input,
      expected: mod.isrCachePrefix(
        input.projectId,
        input.deploymentId ?? undefined
      ),
    })),
    isrCacheVariantPrefix: [
      {
        deploymentId: "dep1",
        expected: mod.isrCacheVariantPrefix(
          DIRECT,
          "dep1",
          "example.com",
          "/docs"
        ),
        host: "example.com",
        pathname: "/docs",
        projectId: DIRECT,
      },
    ],
    isrEdgeCacheUrlForToken: edgeUrlInputs.map((input) => ({
      ...input,
      expected: mod.isrEdgeCacheUrlForToken(
        input.hostname,
        input.pathname,
        input.deploymentId,
        input.variant,
        input.variantToken
      ),
    })),
    normalizeIsrPath: normalizeInputs.map((input) => ({
      expected: mod.normalizeIsrPath(input),
      input,
    })),
    source: {
      integrity: PACKAGES.isr.integrity,
      package: PACKAGES.isr.name,
      version: VOID_VERSION,
    },
    splitIsrCacheKey: splitInputs.map((input) => ({
      ...mod.splitIsrCacheKey(input),
      input,
    })),
  };
};

const tempDirs: string[] = [];

try {
  checkPinConsumers();

  const edge = await downloadPackage(PACKAGES.edge);
  tempDirs.push(edge.dir);

  const isr = await downloadPackage(PACKAGES.isr);
  tempDirs.push(isr.dir);

  const artifact = buildEdgeArtifact(edge);
  const vectors = `${JSON.stringify(await buildIsrVectors(isr), null, 2)}\n`;

  const outputs = [
    { content: artifact, path: ARTIFACT },
    { content: vectors, path: VECTORS },
  ];

  const check = process.argv.includes("--check");
  let drifted = false;

  for (const output of outputs) {
    const full = path.join(root, output.path);

    if (!check) {
      writeFileSync(full, output.content);
      console.log(`generate-void-edge: wrote ${output.path}`);
      continue;
    }

    const current = readFileSync(full, "utf-8");

    if (current === output.content) {
      console.log(
        `generate-void-edge: ${output.path} matches pinned Void ${VOID_VERSION}`
      );
    } else {
      console.error(
        `generate-void-edge: ${output.path} differs from pinned Void ${VOID_VERSION}; run \`bun scripts/generate-void-edge.ts\``
      );
      drifted = true;
    }
  }

  if (drifted) {
    process.exit(1);
  }
} finally {
  for (const dir of tempDirs) {
    rmSync(dir, { force: true, recursive: true });
  }
}
