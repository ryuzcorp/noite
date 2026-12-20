import { readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, test } from "vite-plus/test";

import {
  checkIntegrityPins,
  hubTagUrl,
  imagePinFiles,
  npmIntegrityHex,
  onlineProbes,
  parseOnlineFlags,
  parseShasums,
  verifyFetchedPin,
  verifyImageDigest,
} from "./check-pins";
import type { PinFiles } from "./check-pins";
import { cargoPackageVersion, checkCliVersion } from "./check-versions";

const root = new URL("../", import.meta.url).pathname;

const readRepoFile = (rel: string): string =>
  readFileSync(path.join(root, rel), "utf-8");

// The real files, so a broken pin fails here as well as in check-versions.ts.
const repoFiles = (): PinFiles => ({
  ci: readRepoFile(".github/workflows/ci.yml"),
  compose: readRepoFile("docker/compose.yaml"),
  dockerfile: readRepoFile("docker/Dockerfile"),
  docs: readRepoFile("apps/website/docs/self-hosting/platforms.mdx"),
  sidecars: readRepoFile("docker/install-sidecars.sh"),
});

/** The current Node pin, so the bump test survives ordinary version bumps. */
const nodeVersion = (dockerfile: string): string =>
  /ARG NODE_VERSION=(?<version>\S+)/u.exec(dockerfile)?.groups?.version ?? "";

describe("checkIntegrityPins", () => {
  test("the repository pins pass", () => {
    expect(checkIntegrityPins(repoFiles()).failures).toEqual([]);
  });

  test("every external FROM is digest-pinned", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(
        `@\${CADDY_DIGEST} AS caddy-build`,
        " AS caddy-build"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        `FROM docker.io/library/caddy:\${CADDY_VERSION}-builder must be image:tag@\${DIGEST}`
      )
    );
  });

  test("a digest ARG must be one 64-hex sha256", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(
        /ARG CADDY_DIGEST=sha256:[0-9a-f]{64}/u,
        "ARG CADDY_DIGEST=sha256:not-a-digest"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "must pin ARG CADDY_DIGEST=sha256:<64 hex> exactly once"
      )
    );
  });

  test("each arch's checksum is required: dropping arm64 fails", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(/^ARG NODE_SHA256_ARM64=.*$/mu, ""),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining("NODE_SHA256_ARM64")
    );
  });

  test("a version bump alone leaves the stale checksum in the online path", () => {
    const files = repoFiles();
    const pinnedVersion = nodeVersion(files.dockerfile);

    const bumped = {
      ...files,
      dockerfile: files.dockerfile.replace(
        `ARG NODE_VERSION=${pinnedVersion}`,
        "ARG NODE_VERSION=9.9.9"
      ),
    };

    // The offline structure is intact — the version and its checksums still
    // sit together — but the probe now asks the publisher about v9.9.9 and
    // compares it with the old digest, which is what CI's online leg rejects.
    const report = checkIntegrityPins(bumped);

    expect(report.failures).toEqual([]);

    const probe = onlineProbes(report, bumped, { images: true }).find(
      (entry) =>
        entry.kind === "shasums" && entry.name === "node SHASUMS256.txt"
    );

    expect(probe?.url).toBe(
      "https://nodejs.org/download/release/v9.9.9/SHASUMS256.txt"
    );

    if (probe?.kind === "shasums") {
      expect(probe.entries["node-v9.9.9-linux-x64.tar.xz"]).toBe(
        report.downloads.find((download) => download.name === "node")?.digests
          .x64
      );
    }
  });

  test("a checksum that no download verifies with fails", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: files.sidecars.replace(
        `echo "\${ESBUILD_SHA512}  /tmp/esbuild.tgz" | sha512sum -c -`,
        'echo "unchecked"'
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        `esbuild: the install must verify the download with \${ESBUILD_SHA512}`
      )
    );
  });

  test("a checksum defined but never referenced fails", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: `${files.sidecars}\nBOGUS_SHA256=${"a".repeat(64)}\n`,
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "docker/install-sidecars.sh: BOGUS_SHA256 is pinned but never verified"
      )
    );
  });

  test("piping a download into tar fails, even across a continuation", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: files.sidecars.replace(
        `curl -fsSL --retry 5 --retry-all-errors --connect-timeout 15 -o /tmp/esbuild.tgz "https://registry.npmjs.org/@esbuild/\${ESBUILD_PKG}/-/\${ESBUILD_PKG}-\${ESBUILD_VERSION}.tgz"`,
        `curl -fsSL "https://registry.npmjs.org/@esbuild/\${ESBUILD_PKG}/-/\${ESBUILD_PKG}-\${ESBUILD_VERSION}.tgz" \\\n    | tar -xz -C /tmp`
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining("a download is piped into tar/sh")
    );
  });

  test("compose's rustfs image must carry a digest", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      compose: files.compose.replace(
        /(?<ref>image: \S*rustfs\/rustfs:[^\s@]+)@sha256:[0-9a-f]{64}/u,
        "$<ref>"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "docker/compose.yaml must pin the image as tag@sha256:<64 hex>"
      )
    );
  });

  test("CI's rustfs service must match compose", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      ci: files.ci.replace(
        /image: \S*rustfs\/rustfs:[\w.-]+@sha256:[0-9a-f]{64}/u,
        "image: docker.io/rustfs/rustfs:0.0.1"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        ".github/workflows/ci.yml must serve docker.io/rustfs/rustfs:"
      )
    );
  });

  test("platforms.mdx must document the compose tag", () => {
    const files = repoFiles();

    const documented = /\| `rustfs` [^|]*\| `rustfs\/rustfs:[\w.-]+`/u.exec(
      files.docs
    )?.[0];

    if (documented === undefined) {
      throw new Error("platforms.mdx no longer documents the rustfs image");
    }

    const report = checkIntegrityPins({
      ...files,
      docs: files.docs.replace(
        documented,
        "| `rustfs` | `rustfs/rustfs:0.0.1` |"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining("but platforms.mdx documents 0.0.1")
    );
  });

  test("the Caddy builder's digest is checked too (the line is easy to miss)", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(`@\${CADDY_DIGEST}`, ""),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        `FROM docker.io/library/caddy:\${CADDY_VERSION}-builder must be image:tag@\${DIGEST}`
      )
    );
  });

  test("an indented or lowercase FROM is still parsed and checked", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(
        `FROM --platform=$BUILDPLATFORM docker.io/library/caddy:\${CADDY_VERSION}-builder@\${CADDY_DIGEST} AS caddy-build`,
        `  from --platform=$BUILDPLATFORM docker.io/library/caddy:\${CADDY_VERSION}-builder AS caddy-build`
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        `FROM docker.io/library/caddy:\${CADDY_VERSION}-builder must be image:tag@\${DIGEST}`
      )
    );
  });

  test("a bare external image is not mistaken for an earlier stage", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile.replace(
        "FROM docker.io/library/rust:",
        "FROM alpine\nFROM docker.io/library/rust:"
      ),
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(`FROM alpine must be image:tag@\${DIGEST}`)
    );
  });

  test("the Caddy builder is a pinned image, so the online leg resolves it", () => {
    const files = repoFiles();
    const report = checkIntegrityPins(files);

    const caddyVersion = /ARG CADDY_VERSION=(?<version>\S+)/u.exec(
      files.dockerfile
    )?.groups?.version;

    const caddy = report.images.find((image) => image.name.includes("caddy:"));

    expect(caddy?.name).toBe(`docker.io/library/caddy:${caddyVersion}-builder`);
    expect(caddy?.digest).toMatch(/^[0-9a-f]{64}$/u);
  });

  test("a later stage alias does not exempt an earlier bare FROM", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      dockerfile: files.dockerfile
        .replace(
          "FROM docker.io/library/rust:",
          "FROM alpine\nFROM docker.io/library/rust:"
        )
        .replace("FROM base AS dev", "FROM base AS dev\nFROM base AS alpine"),
    });

    // The alias `alpine` is declared after this line, so it is an external
    // image here — exactly once, not silently exempted file-wide.
    expect(
      report.failures.filter((failure) =>
        failure.includes(`FROM alpine must be image:tag@\${DIGEST}`)
      )
    ).toHaveLength(1);
  });

  test("a newly added archive download without a checksum line fails", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: `${files.sidecars}\ncurl -fsSL -o /tmp/extra.tgz "https://example.com/extra.tgz"\n`,
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "/tmp/extra.tgz is downloaded but no checksum line verifies it"
      )
    );
  });

  test("--output=<path> is checked like -o", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: `${files.sidecars}\ncurl -fsSL --output=/tmp/extra.tgz "https://example.com/extra.tgz"\n`,
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "/tmp/extra.tgz is downloaded but no checksum line verifies it"
      )
    );
  });

  test("curl -O is refused because its path cannot be verified", () => {
    const files = repoFiles();

    const report = checkIntegrityPins({
      ...files,
      sidecars: `${files.sidecars}\ncurl -fsSL -O "https://example.com/three.tgz"\n`,
    });

    expect(report.failures).toContainEqual(
      expect.stringContaining(
        "curl -O/--remote-name saves a path no checksum line names"
      )
    );
  });
});

describe("onlineProbes", () => {
  test("docker.io tags resolve through the Hub API, other registries do not", () => {
    expect(hubTagUrl("docker.io/library/node:24.22.3-slim")).toBe(
      "https://hub.docker.com/v2/repositories/library/node/tags/24.22.3-slim"
    );
    expect(hubTagUrl("docker.io/oven/bun:1.4-slim")).toBe(
      "https://hub.docker.com/v2/repositories/oven/bun/tags/1.4-slim"
    );
    expect(hubTagUrl("ghcr.io/ryuzcorp/cello:0.1.0")).toBeUndefined();
  });

  test("the repository's pins probe every publisher source", () => {
    const files = repoFiles();

    const probes = onlineProbes(checkIntegrityPins(files), files, {
      images: true,
    });

    const kinds = probes.map((probe) => probe.kind);

    expect(kinds).toContain("image");
    expect(kinds).toContain("shasums");
    expect(kinds).toContain("npm-integrity");
    expect(kinds).toContain("github-asset");

    // A shared base image is resolved once, not once per stage.
    const slim = probes.filter(
      (probe) => probe.kind === "image" && probe.url.endsWith(":1.4-slim")
    );

    expect(slim).toHaveLength(1);

    // Every digest-pinned FROM reaches the online leg, the builder included.
    const caddyVersion = /ARG CADDY_VERSION=(?<version>\S+)/u.exec(
      files.dockerfile
    )?.groups?.version;

    const names = probes
      .filter((probe) => probe.kind === "image")
      .map((probe) => probe.name);

    expect(names).toContain(`docker.io/library/caddy:${caddyVersion}-builder`);
  });

  test("jup, npm and pnpm are checked against their registry integrity", () => {
    const files = repoFiles();

    const probes = onlineProbes(checkIntegrityPins(files), files, {
      images: true,
    });

    const names = probes
      .filter((probe) => probe.kind === "npm-integrity")
      .map((probe) => probe.name);

    expect(names).toEqual(
      expect.arrayContaining(["jup", "npm", "pnpm", "@esbuild/linux-x64"])
    );
  });
});

describe("online flags", () => {
  test("--online-images implies --online; plain --online is the immutable set", () => {
    expect(parseOnlineFlags([])).toEqual({ images: false, online: false });
    expect(parseOnlineFlags(["--online"])).toEqual({
      images: false,
      online: true,
    });
    expect(parseOnlineFlags(["--online-images"])).toEqual({
      images: true,
      online: true,
    });
    expect(parseOnlineFlags(["--online", "--online-images"])).toEqual({
      images: true,
      online: true,
    });
  });

  test("image probes are selected only with --online-images", () => {
    const files = repoFiles();
    const report = checkIntegrityPins(files);

    const tarballs = onlineProbes(report, files, { images: false });
    const all = onlineProbes(report, files, { images: true });

    // Floating tags must not fail a PR that changed no pin: without the
    // flag, no image tag is resolved.
    expect(tarballs.map((probe) => probe.kind)).not.toContain("image");
    expect(tarballs).toHaveLength(all.length - report.images.length);

    // The immutable publisher pins (SHASUMS, npm integrity) run either way.
    expect(tarballs.map((probe) => probe.kind)).toEqual(
      expect.arrayContaining(["shasums", "npm-integrity"])
    );

    expect(all.filter((probe) => probe.kind === "image")).toHaveLength(
      report.images.length
    );
  });

  // check.yml resolves image tag digests only for a PR that changes one of
  // these files, so its paths filter must keep listing every file the guard
  // reads for an image pin: a new source outside the filter would silently
  // demote that pin to the weekly drift run.
  test("check.yml's image filter covers every file that carries an image pin", () => {
    const lines = readRepoFile(".github/workflows/check.yml").split("\n");

    const filters = lines.findIndex((line) =>
      /^\s*filters: \|\s*$/u.test(line)
    );

    const image = lines.findIndex(
      (line, index) => index > filters && /^\s+image:\s*$/u.test(line)
    );

    if (filters === -1 || image === -1) {
      throw new Error("check.yml has no image paths filter");
    }

    const baseIndent = (/^\s*/u.exec(lines[image])?.[0] ?? "").length;
    const globs: string[] = [];

    for (const line of lines.slice(image + 1)) {
      if (!line.trim()) {
        continue;
      }

      if ((/^\s*/u.exec(line)?.[0] ?? "").length <= baseIndent) {
        break;
      }

      const glob = /^\s*-\s+(?<glob>.+?)\s*$/u.exec(line)?.groups?.glob;

      if (glob !== undefined) {
        globs.push(glob.replaceAll(/^['"]|['"]$/gu, ""));
      }
    }

    expect(globs).toEqual(expect.arrayContaining([...imagePinFiles]));
  });
});

describe("publisher parsers", () => {
  test("parseShasums reads sha256sum manifests, `*binary` included", () => {
    const x64 =
      "4f2b175a6d53a5c617a80dba2676238a0688cef28c6da4eba35c7d844e66fcfb";

    const arm64 =
      "6e51a2ada00f0011cc266f65d98922b403d7ad88f809ca2aa615a5fe1ce6e86c";

    const manifest = [
      `${x64}  node-v24.22.3-linux-x64.tar.xz`,
      `${arm64} *node-v24.22.3-linux-arm64.tar.xz`,
      "not a checksum line",
      "",
    ].join("\n");

    expect(parseShasums(manifest)).toEqual({
      "node-v24.22.3-linux-arm64.tar.xz": arm64,
      "node-v24.22.3-linux-x64.tar.xz": x64,
    });

    // rustup publishes its checksum as `<hex> *./rustup-init` (the online
    // probe expects exactly that file name): a format change must fail here.
    expect(parseShasums(`${arm64} *./rustup-init`)).toEqual({
      "./rustup-init": arm64,
    });
  });

  test("npmIntegrityHex converts npm's base64 sha512 to hex", () => {
    // sha512 of the empty string, base64: the known-answer vector.
    expect(
      npmIntegrityHex(
        "sha512-z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg=="
      )
    ).toBe(
      "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
    );
    expect(npmIntegrityHex("sha1-deadbeef")).toBeUndefined();
  });
});

describe("online comparators", () => {
  const sha512Empty =
    "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";

  test("a tag must resolve to exactly the pinned index digest", () => {
    const probe = {
      digest: "a".repeat(64),
      kind: "image" as const,
      name: "docker.io/library/x:1",
      url: "docker.io/library/x:1",
    };

    expect(
      verifyImageDigest(probe, `sha256:${"a".repeat(64)}`)
    ).toBeUndefined();
    expect(verifyImageDigest(probe, `sha256:${"b".repeat(64)}`)).toContain(
      "now resolves to sha256:bbbb"
    );
    expect(verifyImageDigest(probe, "")).toContain("now resolves to nothing");
  });

  test("a SHASUMS entry must match the pinned checksum", () => {
    const digest = "c".repeat(64);

    const probe = {
      entries: { "node-v1-linux-x64.tar.xz": digest },
      kind: "shasums" as const,
      name: "node",
      url: "https://nodejs.org/download/release/v1/SHASUMS256.txt",
    };

    expect(
      verifyFetchedPin(probe, `${digest}  node-v1-linux-x64.tar.xz\n`)
    ).toBeUndefined();
    expect(
      verifyFetchedPin(probe, `${"d".repeat(64)}  node-v1-linux-x64.tar.xz\n`)
    ).toContain("lists node-v1-linux-x64.tar.xz as");
    expect(verifyFetchedPin(probe, "")).toContain("as nothing");
  });

  test("a cloudflared release asset digest must match the pin", () => {
    const probe = {
      asset: "cloudflared-linux-amd64",
      digest: "a".repeat(64),
      kind: "github-asset" as const,
      name: "cloudflared",
      url: "https://api.github.com/repos/cloudflare/cloudflared/releases/tags/2026.12.0",
    };

    const matching = JSON.stringify({
      assets: [
        { digest: `sha256:${"a".repeat(64)}`, name: "cloudflared-linux-amd64" },
        { digest: "sha256:other", name: "cloudflared-linux-arm64" },
      ],
    });

    const mismatched = JSON.stringify({
      assets: [{ digest: "sha256:deadbeef", name: "cloudflared-linux-amd64" }],
    });

    expect(verifyFetchedPin(probe, matching)).toBeUndefined();
    expect(verifyFetchedPin(probe, mismatched)).toContain(
      "lists cloudflared-linux-amd64 as sha256:deadbeef"
    );
    expect(verifyFetchedPin(probe, JSON.stringify({ assets: [] }))).toContain(
      "as nothing"
    );
  });

  test("npm integrity must convert to the pinned sha512", () => {
    const probe = {
      digest: sha512Empty,
      kind: "npm-integrity" as const,
      name: "@esbuild/linux-x64",
      url: "https://registry.npmjs.org/@esbuild/linux-x64/0.0.1",
    };

    expect(
      verifyFetchedPin(
        probe,
        JSON.stringify({
          dist: {
            integrity:
              "sha512-z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==",
          },
        })
      )
    ).toBeUndefined();
    expect(
      verifyFetchedPin(probe, JSON.stringify({ dist: { integrity: "sha1-x" } }))
    ).toContain("publishes sha1-x");
  });
});

describe("CLI version guard", () => {
  test("reads the [package] version and ignores dependency versions", () => {
    const toml = [
      "[package]",
      'name = "noite-cli"',
      'version = "0.3.0-beta.14"',
      "",
      "[dependencies]",
      'serde = { version = "1", features = ["derive"] }',
      "",
      "[workspace.dependencies]",
      'version = "9.9.9"',
    ].join("\n");

    expect(cargoPackageVersion(toml)).toBe("0.3.0-beta.14");
  });

  test("accepts a CLI version at or ahead of the latest dated CHANGELOG section", () => {
    const changelog =
      "# Changelog\n\n## [Unreleased]\n\n## [0.3.0-beta.13] - 2026-12-18\n";

    expect(
      checkCliVersion('[package]\nversion = "0.3.0-beta.13"\n', changelog)
    ).toEqual({
      failures: [],
      message: "cli: 0.3.0-beta.13 (>= [0.3.0-beta.13])",
    });
    expect(
      checkCliVersion('[package]\nversion = "0.3.0"\n', changelog).failures
    ).toEqual([]);
  });

  test("rejects a missing, non-semver, or behind CLI version", () => {
    const changelog = "## [Unreleased]\n\n## [0.3.0-beta.13] - 2026-12-18\n";

    expect(
      checkCliVersion('[package]\nname = "noite-cli"\n', changelog).failures
    ).toEqual(["cli: apps/cli/Cargo.toml version is not semver (missing)"]);
    expect(
      checkCliVersion('[package]\nversion = "next"\n', changelog).failures
    ).toEqual(["cli: apps/cli/Cargo.toml version is not semver (next)"]);
    expect(
      checkCliVersion('[package]\nversion = "0.3.0-beta.12"\n', changelog)
        .failures
    ).toEqual([
      "cli: 0.3.0-beta.12 is behind the latest CHANGELOG section [0.3.0-beta.13] (bump apps/cli/Cargo.toml in the release commit)",
    ]);
  });

  test("accepts a fresh baseline with no dated CHANGELOG section", () => {
    expect(
      checkCliVersion('[package]\nversion = "0.3.0"\n', "## [Unreleased]\n")
    ).toEqual({
      failures: [],
      message: "cli: 0.3.0 (fresh baseline, no dated section yet)",
    });
  });

  test("the repository CLI version is at least the latest dated section", () => {
    expect(
      checkCliVersion(
        readRepoFile("apps/cli/Cargo.toml"),
        readRepoFile("CHANGELOG.md")
      ).failures
    ).toEqual([]);
  });
});
