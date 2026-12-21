import { describe, expect, test } from "vite-plus/test";

import { composeEnvKeys, envReadsIn, findDrift } from "./check-compose-env";

// Compose interpolation, spelled without tripping the template-in-string
// lint (mirrors the `arg` helper in check-versions.ts).
const interp = (name: string): string => `\${${name}}`;

describe("composeEnvKeys", () => {
  test("collects the noite service environment keys", () => {
    const keys = composeEnvKeys(
      [
        "services:",
        "  noite:",
        "    image: example",
        "    environment:",
        `      BASE_DOMAIN: ${interp("BASE_DOMAIN:-noite.localhost")}`,
        `      NOITE_TENANCY: ${interp("NOITE_TENANCY:-")}`,
        "  rustfs:",
        "    environment:",
        `      RUSTFS_ACCESS_KEY: ${interp("RUSTFS_ACCESS_KEY:-x")}`,
        "",
      ].join("\n")
    );

    expect([...keys].toSorted()).toEqual(["BASE_DOMAIN", "NOITE_TENANCY"]);
  });

  test("collects bare KEY: entries forwarded only when set", () => {
    const keys = composeEnvKeys(
      [
        "services:",
        "  noite:",
        "    image: example",
        "    environment:",
        "      NOITE_CHANNEL:",
        "      NOITE_COOKIE_PREFIX: # trailing comment stays a bare entry",
        `      BASE_DOMAIN: ${interp("BASE_DOMAIN:-noite.localhost")}`,
        "  rustfs:",
        "    environment:",
        "      RUSTFS_ACCESS_KEY: x",
        "",
      ].join("\n")
    );

    expect([...keys].toSorted()).toEqual([
      "BASE_DOMAIN",
      "NOITE_CHANNEL",
      "NOITE_COOKIE_PREFIX",
    ]);
  });
});

describe("envReadsIn", () => {
  test("finds direct, helper and multiline reads", () => {
    const source = [
      `let a = std::env::var("NOITE_DIRECT").ok();`,
      "let b = env::var_os(",
      `    "NOITE_MULTILINE",`,
      ");",
      "let c = env_num(",
      `    "NOITE_NUM",`,
      "    1,",
      ");",
      `let d = present("NOITE_PRESENT");`,
      `let e = parse_port("NOITE_PORT", 1, &mut problems);`,
    ].join("\n");

    expect([...envReadsIn(source)].toSorted()).toEqual([
      "NOITE_DIRECT",
      "NOITE_MULTILINE",
      "NOITE_NUM",
      "NOITE_PORT",
      "NOITE_PRESENT",
    ]);
  });

  test("skips test files and inline cfg(test) modules", () => {
    const inline = [
      `let a = env::var("NOITE_PROD").ok();`,
      "#[cfg(test)]",
      "mod tests {",
      `    let b = env::var("NOITE_TEST_ONLY").ok();`,
      "}",
    ].join("\n");

    expect([...envReadsIn(inline)]).toEqual(["NOITE_PROD"]);

    expect([
      ...envReadsIn(inline, undefined, "apps/runner/src/foo_tests.rs"),
    ]).toEqual([]);

    expect([
      ...envReadsIn(
        `let b = env::var("X").ok();`,
        undefined,
        "apps/runner/src/tests/bar.rs"
      ),
    ]).toEqual([]);
  });
});

describe("findDrift", () => {
  test("fails on a runner var compose does not pass", () => {
    const drift = findDrift(
      new Set(["NOITE_PASSED", "NOITE_MISSING"]),
      new Set(["NOITE_PASSED"]),
      {}
    );

    expect(drift.missing).toEqual(["NOITE_MISSING"]);
  });

  test("honors the allowlist", () => {
    const drift = findDrift(new Set(["NOITE_ALLOWED"]), new Set(), {
      NOITE_ALLOWED: "test-only",
    });

    expect(drift.missing).toEqual([]);
  });
});
