// Build script for the sandbox conformance fixture (`bun build.mjs` runs in
// the lane's deploy): writes Void's own build output shape directly —
// `dist/ssr/wrangler.json` with the managed-sandbox `containers[]` entry —
// so the runner classifies the deploy as a Void app and stages the sandbox
// controller. No bundler, no npm deps: the worker below only uses the
// `__VOID_SANDBOX` service binding the runner injects.
import { cpSync, mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

const root = import.meta.dirname;
const ssr = path.join(root, "dist", "ssr");
const client = path.join(root, "dist", "client");

mkdirSync(ssr, { recursive: true });

mkdirSync(client, { recursive: true });

cpSync(path.join(root, "src", "worker.js"), path.join(ssr, "worker.js"));

writeFileSync(
  path.join(ssr, "wrangler.json"),
  JSON.stringify(
    {
      name: "sandbox-conformance",
      main: "worker.js",
      compatibility_date: "2026-09-01",
      assets: {
        binding: "ASSETS",
        directory: "../client",
        run_worker_first: ["/*"],
      },
      durable_objects: {
        bindings: [{ name: "SANDBOX", class_name: "SandboxV1" }],
      },
      containers: [
        {
          name: "void-sandbox-v1",
          class_name: "SandboxV1",
          scheduling_policy: "durable_object",
          // The Dockerfile needs no local files (both images come from
          // registries), so the build context is just its own directory:
          // the app root holds node_modules, which would blow the
          // context-size cap.
          images: {
            default: {
              dockerfile: "../../image/sandbox.Dockerfile",
              build_context: "../../image",
            },
          },
        },
      ],
    },
    null,
    2
  )
);

writeFileSync(
  path.join(client, "index.html"),
  "<!doctype html><title>sandbox conformance</title>\n"
);
