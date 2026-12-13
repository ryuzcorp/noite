import { afterEach, expect, test } from "vite-plus/test";
import { renderHtml } from "ilha/test";

import { PROJECT_TABS } from "./_nav.ts";
import { ProjectWorkspaceHeader, shortSha } from "./_project-chrome.tsx";
import { setActiveProject } from "./_lib/store.ts";

afterEach(() => {
  setActiveProject(null);
});

test("shortSha truncates 40-char commit hashes to 7 characters", () => {
  expect(shortSha("a1b2c3d4e5f67890")).toBe("a1b2c3d");
  expect(shortSha("")).toBeNull();
  expect(shortSha(undefined)).toBeNull();
});

test("ProjectWorkspaceHeader renders project identity and every workspace tab", async () => {
  const html = await renderHtml(
    () => (
      <ProjectWorkspaceHeader
        activeHref="/deployments"
        projectOverride={{
          desiredState: "running",
          id: "proj_1234567890",
          name: "Chapter and Verse",
          servingSha: "abcdef1234567890abcdef1234567890abcdef12",
          slug: "chapter-and-verse",
          status: "running",
        }}
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Chapter and Verse");
  expect(html).toContain("chapter-and-verse");
  expect(html).toContain("@abcdef1");
  expect(html).toContain("running");
  for (const tab of PROJECT_TABS) {
    expect(html).toContain(`href="${tab.href}"`);
    expect(html).toContain(tab.label.replaceAll("&", "&amp;"));
  }
});
