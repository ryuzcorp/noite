import { describe, expect, test } from "bun:test";

import {
  environmentHost,
  environmentHostForReturn,
  environmentReturnPath,
  envAuthLocation,
  flatPreviewHost,
  previewHash8,
  previewSlugPrefix,
  sameOriginPath,
} from "./env-auth";

describe("sameOriginPath", () => {
  test("keeps a rooted path", () => {
    expect(sameOriginPath("/api/env-auth?env=e1&app=a1")).toBe(
      "/api/env-auth?env=e1&app=a1"
    );
  });

  test("refuses a protocol-relative or non-rooted value", () => {
    expect(sameOriginPath("//evil.example/x")).toBeNull();
    expect(sameOriginPath("https://evil.example/x")).toBeNull();
    expect(sameOriginPath("api/apps")).toBeNull();
    expect(sameOriginPath("")).toBeNull();
  });

  test("refuses a backslash (browsers normalize it to /)", () => {
    expect(sameOriginPath("/\\evil.example")).toBeNull();
  });

  test("refuses control characters that the URL parser strips", () => {
    // `"/\n//evil.example"` parses as `https://evil.example/` once the parser
    // drops the newline: an open redirect through `?return=`.
    expect(sameOriginPath("/\n//evil.example")).toBeNull();
    expect(sameOriginPath("/\t//evil.example")).toBeNull();
    expect(sameOriginPath("/ok\u0000")).toBeNull();
  });
});

describe("environmentHost", () => {
  test("joins label, slug and base", () => {
    expect(environmentHost("feat-x", "app-one", "noite.now", "")).toBe(
      "feat-x.app-one.noite.now"
    );
  });

  test("keeps the dev port", () => {
    expect(
      environmentHost("feat-x", "app-one", "noite.localhost", "9080")
    ).toBe("feat-x.app-one.noite.localhost:9080");
  });
});

describe("environmentReturnPath", () => {
  const host = "feat-x.app-one.noite.localhost:9080";

  test("keeps the path and query of a URL on the environment's own host", () => {
    expect(
      environmentReturnPath(`http://${host}/checkout/cart?step=2`, host)
    ).toBe("/checkout/cart?step=2");
  });

  test("falls back to / for another host (open-redirect guard)", () => {
    expect(environmentReturnPath("https://evil.example/steal", host)).toBe("/");
    expect(
      environmentReturnPath(`http://${host}.evil.example/steal`, host)
    ).toBe("/");
  });

  test("falls back to / when missing or malformed", () => {
    expect(environmentReturnPath("", host)).toBe("/");
    expect(environmentReturnPath("not a url", host)).toBe("/");
  });
});

describe("envAuthLocation", () => {
  test("encodes the token and the return path", () => {
    expect(
      envAuthLocation(
        "http://feat-x.app-one.noite.localhost:9080",
        "a b",
        "/x?y=1"
      )
    ).toBe(
      "http://feat-x.app-one.noite.localhost:9080/__noite/auth?token=a%20b&return=%2Fx%3Fy%3D1"
    );
  });
});

describe("previewSlugPrefix", () => {
  test("lowercases and collapses separators", () => {
    expect(previewSlugPrefix("App_One!")).toBe("app-one");
    expect(previewSlugPrefix("--a--b--")).toBe("a-b");
  });

  test("is ASCII-exact like the runner's is_ascii_alphanumeric", () => {
    // Kelvin sign and long s fold under /i but are separators to the
    // runner: they must not survive into the flat hostname.
    expect(previewSlugPrefix("\u212A")).toBe("preview");
    expect(previewSlugPrefix("ſ")).toBe("preview");
    expect(previewSlugPrefix("caf\u00E9")).toBe("caf");
    expect(previewSlugPrefix("ABC")).toBe("abc");
  });

  test("falls back to preview when nothing survives", () => {
    expect(previewSlugPrefix("---")).toBe("preview");
    expect(previewSlugPrefix("")).toBe("preview");
  });

  test("truncates to 48 chars without a trailing dash", () => {
    expect(previewSlugPrefix(`${"a".repeat(60)}-b`)).toBe("a".repeat(48));
  });
});

describe("previewHash8", () => {
  test("hashes project id and source ref like the runner", async () => {
    // `printf 'app-1\nrefs/heads/feat-x' | sha256sum` starts 2624a5c0.
    await expect(previewHash8("app-1", "refs/heads/feat-x")).resolves.toBe(
      "2624a5c0"
    );
  });
});

describe("flatPreviewHost", () => {
  test("builds the single-label host", () => {
    expect(flatPreviewHost("app-one", "2624a5c0", "noite.now", "")).toBe(
      "app-one-p-2624a5c0.noite.now"
    );
  });

  test("keeps the dev port", () => {
    expect(
      flatPreviewHost("app-one", "2624a5c0", "noite.localhost", "9080")
    ).toBe("app-one-p-2624a5c0.noite.localhost:9080");
  });
});

describe("environmentHostForReturn", () => {
  const legacy = "feat-x.app-one.noite.localhost:9080";
  const flat = "app-one-p-2624a5c0.noite.localhost:9080";

  test("keeps a flat-host visitor on the flat host", () => {
    expect(
      environmentHostForReturn(`http://${flat}/dash?tab=1`, legacy, flat)
    ).toBe(flat);
  });

  test("matches the flat host case-insensitively", () => {
    expect(
      environmentHostForReturn(
        `http://${flat.toUpperCase()}/dash`,
        legacy,
        flat
      )
    ).toBe(flat);
  });

  test("keeps a legacy-host visitor on the legacy host", () => {
    expect(
      environmentHostForReturn(`http://${legacy}/dash`, legacy, flat)
    ).toBe(legacy);
  });

  test("falls back to legacy for another host or garbage (open-redirect guard)", () => {
    expect(
      environmentHostForReturn("https://evil.example/steal", legacy, flat)
    ).toBe(legacy);
    expect(environmentHostForReturn("not a url", legacy, flat)).toBe(legacy);
    expect(environmentHostForReturn("", legacy, flat)).toBe(legacy);
  });
});
