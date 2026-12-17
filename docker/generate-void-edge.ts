#!/usr/bin/env bun
/**
 * Generate (or verify) the Noite edge-dispatch artifact and the ISR key test
 * vectors from the pinned Void npm packages (`void` 1.17.1).
 *
 * The edge wrapper (`apps/runner/src/api/void_platform/edge_wrap.rs`) embeds
 * `@void/edge`'s routing, headers, https and pages-protocol modules; the ISR
 * key vectors are the pinned `@void/isr`'s own outputs for Noite's Rust
 * purge matcher and the cohosted proxy's ported helpers. Both are checked in
 * so the runner binary needs no Node package, and `--check` (CI) regenerates
 * them from the pinned tarballs and fails on any byte drift.
 *
 *   bun docker/generate-void-edge.ts          # regenerate both files
 *   bun docker/generate-void-edge.ts --check  # CI: checked-in == pinned Void
 */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = new URL("../", import.meta.url).pathname;

/** Exact `void` npm version the dashboard and conformance replay pin. */
const VOID_VERSION = "1.17.1";

const PACKAGES = {
  edge: {
    integrity:
      "sha512-9Qi5SrP7PjXdneKtSLAFyk+CqTGTl8WnfyG5Q5ZVgcfD8ZSEU5GRMa30CPgGZ6n4bBQl2gHpT0hAcHpt5qiOAQ==",
    name: "@void/edge",
    url: `https://registry.npmjs.org/@void/edge/-/edge-${VOID_VERSION}.tgz`,
  },
  isr: {
    integrity:
      "sha512-tuqTauD7Z9NYjVNE/AUHYzNQJhWEhh3VbREx012sBVQsGLT9k8ES0refnW0e31o4KF1RD+ly7XkilR/SXISfZA==",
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

const buildEdgeArtifact = (edge: ExtractedPackage): string => {
  const source = readFileSync(
    path.join(edge.extracted, "package/dist/index.mjs"),
    "utf-8"
  );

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

  for (const symbol of [
    "function applyHeaderRules",
    "function applyRoutingRules",
    "function redirectToHttps",
  ]) {
    if (!body.includes(symbol)) {
      fail(`@void/edge@${VOID_VERSION} slice lacks ${symbol}`);
    }
  }

  return [
    "// @generated by docker/generate-void-edge.ts — do not edit by hand.",
    `// Source: ${PACKAGES.edge.name}@${VOID_VERSION} (MIT; https://github.com/voidzero-dev/void)`,
    `// Source tarball sha256: ${edge.sha256}; npm integrity: ${PACKAGES.edge.integrity}`,
    `// Modules: ${EDGE_SECTIONS.join(", ")}`,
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
        `generate-void-edge: ${output.path} differs from pinned Void ${VOID_VERSION}; run \`bun docker/generate-void-edge.ts\``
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
