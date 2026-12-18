import { Tabs, TabsList, TabsPanel, TabsTab } from "@ilha/ui-sdk/tabs";
import { tabs, tabsList, tabsPanel, tabsTab } from "coatx/tabs";
import { h } from "ilha";

const stages = [
  {
    label: "Preview",
    title: "Give the fix its own URL.",
    body: "Deploy a branch with its own storage. Test a new discount rule with sample orders, without copying customer data from production.",
    href: "/apps/environments",
    link: "Preview a branch",
    subject: "Branch preview",
    rows: [
      ["Branch", "fix/discount"],
      ["Revision", "f79dc82"],
      ["Storage", "Isolated"],
    ],
  },
  {
    label: "Replay",
    title: "Compare two commits.",
    body: "Run the same requests against both versions in disposable environments. Here, both return 200 OK, but only the new code applies the discount.",
    href: "/apps/replay",
    link: "Explore Noite Replay",
    subject: "POST /checkout",
    rows: [
      ["HTTP status", "200 OK → 200 OK"],
      ["− Base", '{ "total": 100 }'],
      ["+ Head", '{ "total": 80 }'],
    ],
  },
  {
    label: "Deploy",
    title: "See exactly what’s live.",
    body: "Ship the reviewed commit, follow the build logs and check the revision serving traffic. Roll back the code without silently rewinding your database.",
    href: "/apps/deploy",
    link: "Read the deploy guide",
    subject: "Production",
    rows: [
      ["Target", "main"],
      ["Requested", "f79dc82"],
      ["Serving", "f79dc82"],
    ],
  },
] as const;

// Blume's React compiler owns TSX. Use Ilha's typed factory on both sides.
const panel = (stage: (typeof stages)[number]) =>
  h(
    TabsPanel,
    { class: tabsPanel(), key: stage.label, value: stage.label },
    h(
      "div",
      { class: "walkthrough" },
      h(
        "div",
        null,
        h("h2", null, stage.title),
        h("p", null, stage.body),
        h(
          "a",
          { class: "text-link", href: stage.href },
          stage.link,
          h("span", { "aria-hidden": "true" }, "→")
        )
      ),
      h(
        "div",
        { class: "comparison" },
        h(
          "div",
          { class: "subject" },
          h("strong", null, stage.subject),
          h("span", null, "Example")
        ),
        h(
          "dl",
          { "data-stage": stage.label },
          ...stage.rows.map(([key, value]) =>
            h("div", { key }, h("dt", null, key), h("dd", null, value))
          )
        )
      )
    )
  );

export const Workflow = () =>
  h(
    Tabs,
    { class: tabs(), defaultValue: "Replay" },
    h(
      TabsList,
      { "aria-label": "Deployment stages", class: tabsList() },
      ...stages.map(({ label }) =>
        h(TabsTab, { class: tabsTab(), key: label, value: label }, label)
      )
    ),
    ...stages.map(panel)
  );
