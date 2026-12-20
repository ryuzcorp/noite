// Project workspace information architecture: the seven top-level tabs, the
// section sub-navs, and the shared Git/Void CLI deploy experience. Pure route
// and command helpers are exported for tests and pages.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { colors } from "coatx/tokens.stylex";
import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import { atom } from "ilha";

import { projectHref } from "../_console/route.ts";
import { CopyChip } from "../_shared/ui/ui.tsx";

export type SourceMode = "git" | "void" | "unlinked";

export interface ProjectSource {
  slug: string;
  gitUrl?: string;
  sourceMode?: SourceMode;
}

export type TopTabSegment = "" | "deployments" | "logs" | "data" | "env" | "domains" | "settings";

export interface TopTab {
  segment: TopTabSegment;
  label: string;
}

/** The seven project top-level tabs; each groups several underlying routes. */
export const TOP_TABS: readonly TopTab[] = [
  { segment: "", label: "Overview" },
  { segment: "deployments", label: "Deployments" },
  { segment: "logs", label: "Observability" },
  { segment: "data", label: "Data" },
  { segment: "env", label: "Environment" },
  { segment: "domains", label: "Domains" },
  { segment: "settings", label: "Settings" },
];

const API_PREFIX = /^api\./;
const CONTROL_CHARS = /[\u0000-\u001F\u007F]/;
const WHITESPACE_OR_CONTROL = /[\u0000-\u0020\u007F]/;
const SHELL_META = /['"`$\\|&;<>(){}*?!~#^]/;
const SLUG_PATTERN = /^[a-z0-9][a-z0-9-]*$/i;
const SHELL_SAFE = /^[A-Za-z0-9._:/@-]+$/;

function isLoopbackHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return (
    host === "localhost" || host.endsWith(".localhost") || host === "127.0.0.1" || host === "[::1]"
  );
}

function validateExplicitGitUrl(raw: string): string | null {
  if (CONTROL_CHARS.test(raw)) {
    return null;
  }
  const trimmed = raw.trim();
  if (trimmed === "" || WHITESPACE_OR_CONTROL.test(trimmed) || SHELL_META.test(trimmed)) {
    return null;
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "https:" && parsed.protocol !== "http:") {
    return null;
  }
  if (parsed.username !== "" || parsed.password !== "") {
    return null;
  }
  if (parsed.protocol === "http:" && !isLoopbackHost(parsed.hostname)) {
    return null;
  }
  return trimmed;
}

/** Explicit origin when set, else a legacy git host derived from the runner's API
 * host. Returns null when invalid or when the runner intentionally disabled Git. */
export function deriveGitUrl(
  apiOrigin: string,
  slug: string,
  explicit?: string,
  sourceMode?: SourceMode,
): string | null {
  const raw = explicit ?? "";
  if (CONTROL_CHARS.test(raw)) {
    return null;
  }
  const trimmed = raw.trim();
  if (trimmed !== "") {
    return validateExplicitGitUrl(trimmed);
  }
  if (sourceMode !== undefined) {
    return null;
  }
  if (!SLUG_PATTERN.test(slug)) {
    return null;
  }
  try {
    const parsed = new URL(apiOrigin);
    const host = parsed.hostname.replace(API_PREFIX, "");
    const port = parsed.port === "" ? "" : `:${parsed.port}`;
    return `${parsed.protocol}//git.${host}${port}/${slug}`;
  } catch {
    return `https://git.localhost/${slug}`;
  }
}

/** POSIX single-quote a shell argument when it contains non-safe characters.
 * Rejects control characters and newlines before interpolation. */
export function shellQuote(value: string): string {
  if (CONTROL_CHARS.test(value)) {
    throw new Error("Refusing to interpolate control characters into a shell command.");
  }
  if (SHELL_SAFE.test(value)) {
    return value;
  }
  return `'${value.replaceAll("'", "'\\''")}'`;
}

/** Explicit mode when present, else git when a repository origin exists. */
export function sourceModeOf(project: ProjectSource): SourceMode {
  if (project.sourceMode !== undefined) {
    return project.sourceMode;
  }
  return (project.gitUrl?.trim() ?? "") !== "" ? "git" : "unlinked";
}

export function gitDeployCommands(gitUrl: string | null): readonly string[] {
  if (gitUrl === null) {
    return [];
  }
  return [
    `git remote add noite ${shellQuote(gitUrl)}`,
    'git add -A && git commit -m "deploy"',
    "git push noite main",
  ];
}

export function voidDeployCommands(apiOrigin: string): readonly string[] {
  return [`void connect ${shellQuote(apiOrigin)}`, "void deploy", "void deploy --preview <branch>"];
}

/** Which of the seven top tabs owns a project subpath. */
export function activeTabFor(subpath: string): TopTabSegment {
  const clean = (subpath.split(/[?#]/)[0] ?? "").replace(/^\/+|\/+$/g, "");
  const first = clean.split("/")[0] ?? "";
  switch (first) {
    case "":
    case "overview":
      return "";
    case "deployments":
    case "ci":
      return "deployments";
    case "labs":
      return clean === "labs/replay" || clean.startsWith("labs/replay/") ? "deployments" : "";
    case "logs":
    case "analytics":
    case "errors":
      return "logs";
    case "data":
    case "d1":
    case "r2":
    case "kv":
    case "do":
      return "data";
    case "env":
      return "env";
    case "domains":
      return "domains";
    case "settings":
    case "access":
    case "email":
    case "triggers":
      return "settings";
    default:
      return "";
  }
}

export function tabForRoute(subpath: string): TopTab {
  const segment = activeTabFor(subpath);
  return TOP_TABS.find((tab) => tab.segment === segment) ?? TOP_TABS[0]!;
}

const SOURCE_MODE_LABEL: Record<SourceMode, string> = {
  git: "Git",
  void: "Void CLI",
  unlinked: "Not deployed yet",
};

const SOURCE_MODE_VARIANT = {
  git: "success",
  void: "outline",
  unlinked: "warning",
} as const;

function baseSection(subpath: string): string {
  const clean = (subpath.split(/[?#]/)[0] ?? "").replace(/^\/+|\/+$/g, "");
  return clean;
}

const styles = stylex.create({
  tabs: {
    display: "flex",
    gap: "0.25rem",
    overflowX: "auto",
    scrollbarWidth: "none",
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  tab: {
    position: "relative",
    flexShrink: 0,
    paddingBlock: "0.625rem",
    paddingInline: "0.625rem",
    fontSize: "0.875rem",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    textDecoration: "none",
    whiteSpace: "nowrap",
    borderBottomWidth: 2,
    borderBottomStyle: "solid",
    borderBottomColor: "transparent",
    marginBlockEnd: -1,
  },
  tabActive: {
    color: colors.foreground,
    fontWeight: 600,
    borderBottomColor: colors.foreground,
  },
  subNav: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.25rem",
    marginBlockEnd: "1rem",
  },
  subNavItem: {
    display: "inline-flex",
    alignItems: "center",
    paddingBlock: "0.3125rem",
    paddingInline: "0.625rem",
    borderRadius: "9999px",
    fontSize: "0.8125rem",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    textDecoration: "none",
    whiteSpace: "nowrap",
  },
  subNavItemActive: {
    color: colors.foreground,
    fontWeight: 600,
    backgroundColor: colors.muted,
  },
  settingsNav: {
    display: "flex",
    flexDirection: "column",
    gap: "0.125rem",
    "@media (max-width: 56rem)": {
      flexDirection: "row",
      flexWrap: "wrap",
      gap: "0.25rem",
    },
  },
  settingsItem: {
    display: "inline-flex",
    alignItems: "center",
    paddingBlock: "0.4375rem",
    paddingInline: "0.625rem",
    borderRadius: "0.375rem",
    fontSize: "0.8125rem",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    textDecoration: "none",
    whiteSpace: "nowrap",
    "@media (max-width: 56rem)": {
      borderRadius: "9999px",
    },
  },
  settingsItemActive: {
    color: colors.foreground,
    fontWeight: 600,
    backgroundColor: colors.muted,
  },
  originBar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
  },
  originInline: {
    paddingBlock: "0.625rem",
    borderTopWidth: 1,
    borderBottomWidth: 1,
    borderTopStyle: "solid",
    borderBottomStyle: "solid",
    borderTopColor: colors.border,
    borderBottomColor: colors.border,
  },
  originCard: {
    padding: "0.875rem 1rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.625rem",
    backgroundColor: colors.card,
  },
  originMain: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem 0.75rem",
    minWidth: 0,
  },
  originLabel: {
    fontSize: "0.75rem",
    fontWeight: 500,
    color: colors.mutedForeground,
  },
  originUrl: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  originActions: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  dialogBody: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  dialogTabs: {
    display: "grid",
    gridTemplateColumns: "1fr 1fr",
    gap: "0.25rem",
    padding: "0.25rem",
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
  },
  dialogTab: {
    paddingBlock: "0.4375rem",
    paddingInline: "0.625rem",
    borderRadius: "0.375rem",
    borderWidth: 0,
    backgroundColor: "transparent",
    color: colors.mutedForeground,
    fontSize: "0.8125rem",
    fontWeight: 500,
    cursor: "pointer",
    textAlign: "center",
    ":hover": {
      color: colors.foreground,
    },
  },
  dialogTabActive: {
    backgroundColor: colors.background,
    color: colors.foreground,
    fontWeight: 600,
  },
  dialogPanel: {
    display: "flex",
    flexDirection: "column",
    gap: "0.625rem",
  },
  fieldLabel: {
    fontSize: "0.75rem",
    fontWeight: 500,
    color: colors.mutedForeground,
  },
  repoRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    padding: "0.5rem 0.625rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
    minWidth: 0,
  },
  commandList: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  commandRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    padding: "0.5rem 0.625rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
    minWidth: 0,
  },
  commandText: {
    flexGrow: 1,
    flexShrink: 1,
    minWidth: 0,
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  note: {
    margin: 0,
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    color: colors.mutedForeground,
  },
  inlineLink: {
    color: colors.foreground,
    textDecoration: "underline",
  },
  dialogFooterRow: {
    display: "flex",
    justifyContent: "flex-end",
  },
});

export function ProjectTabs({
  section,
  instanceId,
  projectRef,
}: {
  section: string;
  instanceId: string;
  projectRef: string;
}) {
  const active = activeTabFor(section);
  return (
    <nav aria-label="Project sections" class={stylex.attrs(styles.tabs).class}>
      {TOP_TABS.map((tab) => {
        const isActive = tab.segment === active;
        return (
          <Link
            key={tab.segment === "" ? "overview" : tab.segment}
            href={projectHref(instanceId, projectRef, tab.segment)}
            class={stylex.attrs(styles.tab, isActive && styles.tabActive).class}
            aria-current={isActive ? "page" : undefined}
          >
            {tab.label}
          </Link>
        );
      })}
    </nav>
  );
}

interface SubNavItem {
  key: string;
  label: string;
  href: string;
  active: boolean;
}

function SubNav({ label, items }: { label: string; items: readonly SubNavItem[] }) {
  return (
    <nav aria-label={label} class={stylex.attrs(styles.subNav).class}>
      {items.map((item) => (
        <Link
          key={item.key}
          href={item.href}
          class={stylex.attrs(styles.subNavItem, item.active && styles.subNavItemActive).class}
          aria-current={item.active ? "page" : undefined}
        >
          {item.label}
        </Link>
      ))}
    </nav>
  );
}

export function DeploymentsSubNav({
  section,
  instanceId,
  projectRef,
}: {
  section: string;
  instanceId: string;
  projectRef: string;
}) {
  const clean = baseSection(section);
  const historyActive = clean === "deployments" || clean.startsWith("deployments/") || clean === "";
  const ciActive = clean === "ci" || clean.startsWith("ci/");
  const replayActive = clean === "labs/replay" || clean.startsWith("labs/replay/");
  const items: SubNavItem[] = [
    {
      key: "history",
      label: "History",
      href: projectHref(instanceId, projectRef, "deployments"),
      active: historyActive,
    },
    {
      key: "ci",
      label: "CI Runs",
      href: projectHref(instanceId, projectRef, "ci"),
      active: ciActive,
    },
    {
      key: "replay",
      label: "Replay",
      href: projectHref(instanceId, projectRef, "labs/replay"),
      active: replayActive,
    },
  ];
  return <SubNav label="Deployments sections" items={items} />;
}

export function ObservabilitySubNav({
  section,
  instanceId,
  projectRef,
}: {
  section: string;
  instanceId: string;
  projectRef: string;
}) {
  const clean = baseSection(section);
  const items: SubNavItem[] = [
    {
      key: "logs",
      label: "Logs & Requests",
      href: projectHref(instanceId, projectRef, "logs"),
      active: clean === "" || clean === "logs" || clean.startsWith("logs/"),
    },
    {
      key: "analytics",
      label: "Analytics",
      href: projectHref(instanceId, projectRef, "analytics"),
      active: clean === "analytics" || clean.startsWith("analytics/"),
    },
    {
      key: "errors",
      label: "Errors & Alerts",
      href: projectHref(instanceId, projectRef, "errors"),
      active: clean === "errors" || clean.startsWith("errors/"),
    },
  ];
  return <SubNav label="Observability sections" items={items} />;
}

export function SettingsSubNav({
  section,
  instanceId,
  projectRef,
}: {
  section: string;
  instanceId: string;
  projectRef: string;
}) {
  const clean = baseSection(section);
  const generalActive = clean === "" || clean === "settings" || clean.startsWith("settings/");
  const items: SubNavItem[] = [
    {
      key: "settings",
      label: "General & Git",
      href: projectHref(instanceId, projectRef, "settings"),
      active: generalActive,
    },
    {
      key: "access",
      label: "Access (Noite ID)",
      href: projectHref(instanceId, projectRef, "access"),
      active: clean === "access" || clean.startsWith("access/"),
    },
    {
      key: "email",
      label: "Email",
      href: projectHref(instanceId, projectRef, "email"),
      active: clean === "email" || clean.startsWith("email/"),
    },
    {
      key: "triggers",
      label: "Triggers",
      href: projectHref(instanceId, projectRef, "triggers"),
      active: clean === "triggers" || clean.startsWith("triggers/"),
    },
    {
      key: "tokens",
      label: "Limits & Tokens",
      href: `${projectHref(instanceId, projectRef, "settings")}#deploy-tokens`,
      active: false,
    },
  ];
  return (
    <nav aria-label="Settings sections" class={stylex.attrs(styles.settingsNav).class}>
      {items.map((item) => (
        <Link
          key={item.key}
          href={item.href}
          class={stylex.attrs(styles.settingsItem, item.active && styles.settingsItemActive).class}
          aria-current={item.active ? "page" : undefined}
        >
          {item.label}
        </Link>
      ))}
    </nav>
  );
}

function CommandRow({ command }: { command: string }) {
  return (
    <div class={stylex.attrs(styles.commandRow).class}>
      <code class={stylex.attrs(styles.commandText).class}>{command}</code>
      <CopyChip value={command} display="Copy" title={`Copy command: ${command}`} />
    </div>
  );
}

function CommandList({ commands }: { commands: readonly string[] }) {
  return (
    <div class={stylex.attrs(styles.commandList).class}>
      {commands.map((command) => (
        <CommandRow key={command} command={command} />
      ))}
    </div>
  );
}

type DeployTab = "git" | "void";

export function DeployDialog({
  open,
  onClose,
  apiOrigin,
  project,
  instanceId = "",
  projectRef = project.slug,
}: {
  open: boolean;
  onClose: () => void;
  apiOrigin: string;
  project: ProjectSource;
  instanceId?: string;
  projectRef?: string;
}) {
  const tab = atom<DeployTab>("git");
  const gitUrl = deriveGitUrl(apiOrigin, project.slug, project.gitUrl, project.sourceMode);
  const tokensHref =
    instanceId === ""
      ? "#deploy-tokens"
      : `${projectHref(instanceId, projectRef, "settings")}#deploy-tokens`;

  return (
    <Dialog
      open={open}
      dismissible
      onOpenChange={(next) => {
        if (!next) {
          onClose();
        }
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={dialogContent({ size: "lg" })}>
        <div class={dialogHeader()}>
          <DialogTitle class={dialogTitle()}>Deploy instructions</DialogTitle>
          <DialogDescription class={dialogDescription()}>
            Push to the Noite Git remote or deploy from your machine with the Void CLI.
          </DialogDescription>
        </div>
        <div class={stylex.attrs(styles.dialogBody).class}>
          <div
            role="tablist"
            aria-label="Deploy method"
            class={stylex.attrs(styles.dialogTabs).class}
          >
            <button
              type="button"
              role="tab"
              aria-selected={tab() === "git"}
              class={
                stylex.attrs(styles.dialogTab, tab() === "git" && styles.dialogTabActive).class
              }
              onclick={() => tab.set("git")}
            >
              Git
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab() === "void"}
              class={
                stylex.attrs(styles.dialogTab, tab() === "void" && styles.dialogTabActive).class
              }
              onclick={() => tab.set("void")}
            >
              Void CLI
            </button>
          </div>
          {tab() === "git" ? (
            <div role="tabpanel" aria-label="Git" class={stylex.attrs(styles.dialogPanel).class}>
              {gitUrl === null ? (
                <p class={stylex.attrs(styles.note).class}>
                  Git push is disabled on this instance. Use the Void CLI tab or connect a
                  repository with GitHub sync.
                </p>
              ) : (
                <>
                  <span class={stylex.attrs(styles.fieldLabel).class}>Repository Origin</span>
                  <div class={stylex.attrs(styles.repoRow).class}>
                    <code class={stylex.attrs(styles.commandText).class}>{gitUrl}</code>
                    <CopyChip
                      value={gitUrl}
                      display="Copy"
                      title={`Copy repository origin ${gitUrl}`}
                    />
                  </div>
                  <p class={stylex.attrs(styles.note).class}>
                    Git pushes authenticate with a deploy token from{" "}
                    <Link href={tokensHref} class={stylex.attrs(styles.inlineLink).class}>
                      Settings → Deploy Tokens
                    </Link>
                    .
                  </p>
                  <CommandList commands={gitDeployCommands(gitUrl)} />
                </>
              )}
            </div>
          ) : (
            <div
              role="tabpanel"
              aria-label="Void CLI"
              class={stylex.attrs(styles.dialogPanel).class}
            >
              <p class={stylex.attrs(styles.note).class}>
                Connect this machine to <code>{apiOrigin}</code> and deploy the current directory.
              </p>
              <CommandList commands={voidDeployCommands(apiOrigin)} />
            </div>
          )}
        </div>
        <div class={dialogFooter()}>
          <div class={stylex.attrs(styles.dialogFooterRow).class}>
            <button type="button" class={button({ variant: "outline" })} onclick={onClose}>
              Close
            </button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

export function RepoOriginBar({
  project,
  apiOrigin,
  variant = "inline",
  instanceId = "",
  projectRef = project.slug,
}: {
  project: ProjectSource;
  apiOrigin: string;
  variant?: "inline" | "card";
  instanceId?: string;
  projectRef?: string;
}) {
  const dialogOpen = atom(false);
  const mode = sourceModeOf(project);
  const gitUrl = deriveGitUrl(apiOrigin, project.slug, project.gitUrl, project.sourceMode);
  return (
    <>
      <div
        class={
          stylex.attrs(
            styles.originBar,
            variant === "card" ? styles.originCard : styles.originInline,
          ).class
        }
      >
        <div class={stylex.attrs(styles.originMain).class}>
          <span class={badge({ variant: SOURCE_MODE_VARIANT[mode] })}>
            {SOURCE_MODE_LABEL[mode]}
          </span>
          {gitUrl === null ? (
            <span class={stylex.attrs(styles.originLabel).class}>
              Git push disabled on this instance
            </span>
          ) : (
            <>
              <span class={stylex.attrs(styles.originLabel).class}>Repository Origin</span>
              <code class={stylex.attrs(styles.originUrl).class}>{gitUrl}</code>
            </>
          )}
        </div>
        <div class={stylex.attrs(styles.originActions).class}>
          {gitUrl === null ? null : (
            <CopyChip value={gitUrl} display="Copy" title={`Copy repository origin ${gitUrl}`} />
          )}
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            onclick={() => dialogOpen.set(true)}
          >
            Deploy instructions
          </button>
        </div>
      </div>
      <DeployDialog
        open={dialogOpen()}
        onClose={() => dialogOpen.set(false)}
        apiOrigin={apiOrigin}
        project={project}
        instanceId={instanceId}
        projectRef={projectRef}
      />
    </>
  );
}
