#!/usr/bin/env bun
/**
 * Assemble `changelog.d/*.md` fragments into a dated CHANGELOG section.
 *
 * The release PR runs this, then commits the result (the fragments are
 * deleted): sections land in canonical order with `### Operator action
 * required` first and always present (`- None.` when no fragment has one),
 * bullets keep their exact text in fragment file-name order.
 *
 * The new section header starts with `## [<version>]`, so the images.yml
 * prerelease-notes awk (`index($0, head)`) keeps matching unchanged.
 *
 * Non-dry-run also bumps `apps/cli/Cargo.toml` (`[package]` version) and its
 * `Cargo.lock` `noite-cli` package entry to `<version>`.
 *
 *   bun scripts/changelog-release.ts <version> [YYYY-MM-DD] [--dry-run]
 *
 * `--dry-run` prints the new CHANGELOG to stdout without writing or
 * deleting anything (used to prove the cutover lost no lines).
 */
import { readdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import path from "node:path";

import { spliceRelease } from "./changelog-lib";

const root = new URL("../", import.meta.url).pathname;

const args = process.argv.slice(2);
const dryRun = args.includes("--dry-run");
const positional = args.filter((arg) => !arg.startsWith("--"));

const [version, dateArg] = positional;

if (!version) {
  console.error(
    "usage: bun scripts/changelog-release.ts <version> [YYYY-MM-DD] [--dry-run]"
  );
  process.exit(1);
}

const date = dateArg ?? new Date().toISOString().slice(0, 10);

/** Replace the `[package]` version in apps/cli/Cargo.toml. */
const bumpCargoToml = (toml: string, nextVersion: string): string => {
  const header = /^\[package\]\s*$/mu.exec(toml);

  if (!header) {
    throw new Error("apps/cli/Cargo.toml has no [package] section");
  }

  const start = header.index + header[0].length;
  const rest = toml.slice(start);
  const nextHeader = /^\[/mu.exec(rest);
  const end = start + (nextHeader?.index ?? rest.length);
  const section = toml.slice(start, end);
  const versionLine = /^version\s*=\s*"[^"]*"/mu;

  if (!versionLine.test(section)) {
    throw new Error("apps/cli/Cargo.toml [package] has no version");
  }

  return (
    toml.slice(0, start) +
    section.replace(versionLine, `version = "${nextVersion}"`) +
    toml.slice(end)
  );
};

/** Replace the `noite-cli` package version in apps/cli/Cargo.lock. */
const bumpCargoLock = (lock: string, nextVersion: string): string => {
  const pkg =
    /(?<prefix>\[\[package\]\]\r?\nname = "noite-cli"\r?\nversion = )"[^"]*"/u;

  if (!pkg.test(lock)) {
    throw new Error("apps/cli/Cargo.lock has no noite-cli package");
  }

  return lock.replace(pkg, `$<prefix>"${nextVersion}"`);
};

const dir = path.join(root, "changelog.d");

let entries: string[] = [];

try {
  entries = readdirSync(dir)
    .filter((name) => name.endsWith(".md"))
    .toSorted();
} catch (error) {
  // No changelog.d/ yet (the reset deleted the fragments): the pending
  // notes in ## [Unreleased] release on their own. Any other read failure
  // would silently drop fragment notes from the release, so it stops here.
  if (!(error instanceof Error && "code" in error && error.code === "ENOENT")) {
    throw error;
  }

  entries = [];
}

const changelogPath = path.join(root, "CHANGELOG.md");
const changelog = readFileSync(changelogPath, "utf-8");

let next: string;

try {
  next = spliceRelease(
    changelog,
    version,
    date,
    entries.map((name) => ({
      name,
      text: readFileSync(path.join(dir, name), "utf-8"),
    }))
  );
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}

if (dryRun) {
  process.stdout.write(next);
} else {
  const tomlPath = path.join(root, "apps/cli/Cargo.toml");
  const lockPath = path.join(root, "apps/cli/Cargo.lock");
  let toml: string;
  let lock: string;

  try {
    toml = bumpCargoToml(readFileSync(tomlPath, "utf-8"), version);
    lock = bumpCargoLock(readFileSync(lockPath, "utf-8"), version);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exit(1);
  }

  writeFileSync(changelogPath, next);
  writeFileSync(tomlPath, toml);
  writeFileSync(lockPath, lock);

  for (const name of entries) {
    unlinkSync(path.join(dir, name));
  }

  console.log(
    `changelog: released [${version}] from ${entries.length} fragment(s): ${entries.join(", ")}; bumped apps/cli/Cargo.toml and Cargo.lock`
  );
}
