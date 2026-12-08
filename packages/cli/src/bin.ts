#!/usr/bin/env node
import { NodeRuntime, NodeServices } from "@effect/platform-node";
import { Effect } from "effect";
import { Command } from "effect/cli";

import pkg from "../package.json";
import { deploy } from "./deploy.js";
import { admin, grant, init } from "./farol-admin.js";
import { project } from "./farol-projects.js";
import { fixture, replay } from "./replay.js";
import { sandbox } from "./sandbox.js";
import { ci, doctor } from "./workflows.js";

// Bundled from package.json at build time (the bundler inlines the JSON import), so
// the advertised version can never drift from the published package.
const VERSION: string = pkg.version;

const root = Command.make("noite").pipe(
  Command.withDescription(
    "Noite CLI: deploy prebuilt dist to your own hardware, and drive projects, sandboxes and replays from a terminal"
  ),
  Command.withSubcommands([
    init,
    admin,
    grant,
    project,
    sandbox,
    replay,
    fixture,
    ci,
    doctor,
    deploy,
  ])
);

NodeRuntime.runMain(
  // Command.run needs the platform Environment (Stdio, Terminal, FileSystem,
  // Path, ChildProcessSpawner).
  Command.run(root, { version: VERSION }).pipe(
    Effect.provide(NodeServices.layer)
  )
);
