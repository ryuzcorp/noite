/**
 * Image-build bundler for the sandbox controller (`bun ./build.ts`).
 *
 * Compiles `worker.ts` plus `src/` into the fixed single-file `dist/worker.js`
 * and records `dist/meta.json` (`void` version, controller protocol, bundle
 * sha256). The `void/_sandbox-container` and `@cloudflare/sandbox` npm
 * modules are bundled in; `cloudflare:*` and `node:*` imports stay external
 * for the deploy bundler and the runtime to provide (the rendered controller
 * config needs the `nodejs_compat` flag — see SPEC.md "Void sandbox
 * controller"). The build reads only the package's own lockfile, so the same
 * tree always produces the same bytes.
 *
 * Build-time only: never imported by the worker, never shipped.
 */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { CONTROLLER_PROTOCOL, VOID_VERSION } from "./src/meta.ts";

export interface ControllerBundle {
  readonly source: string;
  readonly sha256: string;
}

export interface BundleMeta {
  readonly bundleSha256: string;
  readonly controllerProtocol: number;
  readonly void: string;
}

interface BunBuildResult {
  success: boolean;
  logs: string[];
  outputs: { text: () => Promise<string> }[];
}

interface BunBuildOptions {
  entrypoints: string[];
  external: string[];
  format: string;
  minify: boolean;
  target: string;
}

interface BunGlobal {
  build: (opts: BunBuildOptions) => Promise<BunBuildResult>;
}

/** Bundle the controller in memory. Fails loudly on any resolve error. */
export const buildControllerBundle = async (): Promise<ControllerBundle> => {
  const rootDir = import.meta.dirname;
  const entrypoint = path.join(rootDir, "worker.ts");
  // SAFETY: `globalThis.Bun` is only defined under the Bun runtime; under Node it is undefined and the CLI fallback is used.
  const globalScope: unknown = globalThis;
  // SAFETY: narrows the untyped global scope to the optional Bun binding shape.
  const bun = (globalScope as { Bun?: BunGlobal }).Bun;

  let source: string;

  if (bun === undefined) {
    const dir = mkdtempSync(path.join(tmpdir(), "void-sandbox-build-"));
    const outfile = path.join(dir, "worker.js");

    const proc = spawnSync(
      "bun",
      [
        "build",
        entrypoint,
        "--outfile",
        outfile,
        "--format",
        "esm",
        "--target",
        "node",
        "--minify",
        "--external",
        "cloudflare:workers",
        "--external",
        "node:os",
      ],
      { encoding: "utf-8" }
    );

    if (proc.status !== 0) {
      throw new Error(
        `Sandbox controller build failed:\n${proc.stderr ?? proc.stdout ?? ""}`
      );
    }

    source = readFileSync(outfile, "utf-8");
  } else {
    const result = await bun.build({
      entrypoints: [entrypoint],
      external: ["cloudflare:workers", "node:os"],
      format: "esm",
      minify: true,
      target: "node",
    });

    if (!result.success) {
      throw new Error(
        `Sandbox controller build failed:\n${result.logs.join("\n")}`
      );
    }

    const [output] = result.outputs;

    if (result.outputs.length !== 1 || output === undefined) {
      throw new Error(
        `Sandbox controller build emitted ${result.outputs.length} files, expected 1.`
      );
    }

    source = await output.text();
  }

  return { sha256: createHash("sha256").update(source).digest("hex"), source };
};

/** Bundle and write `worker.js` + `meta.json` into `outdir` (`dist/`). */
export const writeControllerBundle = async (
  outdir: string = path.join(import.meta.dirname, "dist")
): Promise<{ readonly metaPath: string; readonly workerPath: string }> => {
  const bundle = await buildControllerBundle();
  mkdirSync(outdir, { recursive: true });
  const workerPath = path.join(outdir, "worker.js");
  const metaPath = path.join(outdir, "meta.json");

  const meta: BundleMeta = {
    bundleSha256: bundle.sha256,
    controllerProtocol: CONTROLLER_PROTOCOL,
    void: VOID_VERSION,
  };

  writeFileSync(workerPath, bundle.source);
  writeFileSync(metaPath, `${JSON.stringify(meta, null, 2)}\n`);

  return { metaPath, workerPath };
};

if (import.meta.main || process.argv[1]?.endsWith("build.ts")) {
  const { metaPath, workerPath } = await writeControllerBundle();
  console.log(`wrote ${workerPath} + ${metaPath}`);
}
