// Slice-local instance kit: pure models for the project grid, activity feed
// and invite flow, plus the shared bits the instance pages compose (confirm
// dialog, failure note, detail grid, scope chips, project/instance loaders).

import { Link } from "@ilha/void";
import {
  Dialog,
  DialogBackdrop,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card as cardRecipe } from "coatx/card";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import {
  deploymentActivity,
  eventsStreamQuery,
  getInstanceInfo,
  listAllProjects,
  type DeploymentPageView,
  type DeploymentWithProject,
  type InstanceInfo,
  type ProjectCardModel,
  type ProjectView,
} from "./_lib/api-instance.ts";
import { consoleFetch, getConsoleState, loadConsole } from "./_lib/console.ts";
import { duration as durationFromMs, shortSha, timeAgo } from "./_lib/format.ts";
import { projectHref } from "./_lib/route.ts";
import { listDeployments, readStream, RunnerError } from "./_lib/runner.ts";
import { beginStepUp } from "./_lib/step-up.ts";
import { SCOPES } from "./_lib/scopes.ts";
import { RowLink, Rows, Sparkline, Status, Muted, Dot, Truncate, Mono } from "./_kit.tsx";
import { shellQuote } from "./_project-kit.tsx";
import { NeedsScope } from "./_ui.tsx";

const styles = stylex.create({
  projectCard: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    padding: "0.875rem",
    color: colors.foreground,
    textDecoration: "none",
    minWidth: 0,
  },
  cardHead: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
    minWidth: 0,
  },
  cardName: {
    fontSize: "0.9375rem",
    fontWeight: 600,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  cardUrl: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  cardMeta: {
    display: "flex",
    flexDirection: "column",
    gap: "0.15rem",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    minWidth: 0,
  },
  cardMetaRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.4rem",
    minWidth: 0,
  },
  cardSpark: {
    height: "1.75rem",
    color: colors.primary,
    marginTop: "auto",
  },
  cardSparkMuted: {
    color: colors.mutedForeground,
  },
  detailGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(9rem, 1fr))",
    gap: "0.75rem",
    padding: "0.875rem 1rem",
  },
  detailItem: {
    display: "flex",
    flexDirection: "column",
    gap: "0.2rem",
    minWidth: 0,
  },
  detailLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  detailValue: {
    fontSize: "0.875rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  panelPad: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "0.875rem 1rem",
  },
  formGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
    gap: "0.75rem",
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
    minWidth: 0,
  },
  checkList: {
    display: "flex",
    flexDirection: "column",
    gap: "0.4rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  checkRow: {
    display: "flex",
    alignItems: "flex-start",
    gap: "0.5rem",
  },
  check: {
    width: "1rem",
    height: "1rem",
    marginTop: "0.1rem",
    accentColor: colors.primary,
    flexShrink: 0,
  },
  checkCopy: {
    display: "flex",
    flexDirection: "column",
    gap: "0.1rem",
    minWidth: 0,
    fontSize: "0.8125rem",
  },
  checkMono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.foreground,
  },
  checkBlurb: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  monoInput: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  codeBlock: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.55,
    padding: "0.75rem",
    borderRadius: "0.5rem",
    backgroundColor: colors.muted,
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    overflowX: "auto",
    whiteSpace: "pre",
    margin: 0,
    color: colors.foreground,
  },
  dialogStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  quickstart: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  quickstartTabs: {
    display: "flex",
    gap: "0.5rem",
  },
  quickstartTab: {
    flexGrow: 1,
    flexBasis: 0,
  },
  quickstartNote: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  chipWrap: {
    display: "flex",
    flexWrap: "wrap",
    gap: "0.25rem",
  },
  sparkTotal: {
    fontSize: "0.6875rem",
    color: colors.mutedForeground,
    fontVariantNumeric: "tabular-nums",
  },
  activityMain: {
    display: "flex",
    alignItems: "baseline",
    gap: "0.4rem",
    minWidth: 0,
    fontSize: "0.8125rem",
  },
  activityProject: {
    fontWeight: 600,
    color: colors.foreground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  activityMessage: {
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  activityTime: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
  },
});

// --- Activity model ----------------------------------------------------------

export async function loadProjectActivity(
  runnerUrl: string,
  projects: readonly ProjectView[],
  limit: number,
): Promise<DeploymentWithProject[]> {
  const results = await Promise.allSettled(
    projects.map(async (project) => {
      const page = (await listDeployments(runnerUrl, project.id, {
        limit,
      })) as DeploymentPageView;
      return page.deployments.map((deployment) => ({ project, deployment }));
    }),
  );
  const all: DeploymentWithProject[] = [];
  let firstError: unknown = null;
  for (const result of results) {
    if (result.status === "fulfilled") {
      all.push(...result.value);
    } else if (firstError === null) {
      firstError = result.reason;
    }
  }
  if (all.length === 0 && firstError !== null) {
    throw firstError;
  }
  return deploymentActivity(all);
}

/** Subscribe to each project's deploy event stream and call `onSignal` when
 * something changes (debounced per project). Returns the cleanup function. */
export function openDeployEventStreams(
  runnerUrl: string,
  projectIds: readonly string[],
  onSignal: (projectId: string) => void,
): () => void {
  if (typeof window === "undefined") {
    return () => {};
  }
  const controllers: AbortController[] = [];
  const lastFired = new Map<string, number>();
  for (const projectId of projectIds) {
    const controller = new AbortController();
    controllers.push(controller);
    const query = eventsStreamQuery({ projectId, channel: "deploy" });
    void (async () => {
      try {
        for await (const _frame of readStream(runnerUrl, `/api/v1/events/stream?${query}`, {
          signal: controller.signal,
        })) {
          const now = Date.now();
          const previous = lastFired.get(projectId) ?? 0;
          if (now - previous >= 750) {
            lastFired.set(projectId, now);
            onSignal(projectId);
          }
        }
      } catch {
        // Aborts and scope errors stay quiet here; the REST load shows state.
      }
    })();
  }
  return () => {
    for (const controller of controllers) {
      controller.abort();
    }
  };
}

// --- Shared hooks ------------------------------------------------------------

export function ensureConsole(): void {
  watch.once(() => {
    if (getConsoleState().status === "idle") {
      void loadConsole();
    }
  });
}

export interface ConsoleFailure {
  code: string;
  message: string;
}

export async function consoleFailure(response: Response): Promise<ConsoleFailure> {
  let body: { code?: unknown; message?: unknown } = {};
  try {
    body = (await response.json()) as { code?: unknown; message?: unknown };
  } catch {
    // Non-JSON error body.
  }
  return {
    code: typeof body.code === "string" && body.code !== "" ? body.code : "request_failed",
    message:
      typeof body.message === "string" && body.message !== ""
        ? body.message
        : `Request answered ${response.status}.`,
  };
}

/** POST a connect/reconnect endpoint and return the runner authorize URL. */
export async function requestAuthorizeUrl(
  path: string,
  body?: unknown,
): Promise<{ ok: true; authorizeUrl: string } | { ok: false; failure: ConsoleFailure }> {
  try {
    const response = await consoleFetch(path, {
      method: "POST",
      ...(body === undefined
        ? {}
        : { headers: { "content-type": "application/json" }, body: JSON.stringify(body) }),
    });
    if (!response.ok) {
      return { ok: false, failure: await consoleFailure(response) };
    }
    const data = (await response.json()) as { authorizeUrl?: unknown };
    if (typeof data.authorizeUrl !== "string" || data.authorizeUrl === "") {
      return {
        ok: false,
        failure: { code: "no_authorize_url", message: "The console returned no authorize URL." },
      };
    }
    return { ok: true, authorizeUrl: data.authorizeUrl };
  } catch (error) {
    return {
      ok: false,
      failure: {
        code: "network_error",
        message: error instanceof Error ? error.message : "Connection failed.",
      },
    };
  }
}

/** DELETE an instance connection; a fresh-auth refusal redirects to the
 * instance's passkey verification before returning to re-run the action. */
export async function disconnectConsoleInstance(
  instanceId: string,
): Promise<{ ok: true; signedOut: boolean } | { ok: false; failure: ConsoleFailure }> {
  const url = `/api/instances/${encodeURIComponent(instanceId)}`;
  try {
    const response = await consoleFetch(url, { method: "DELETE" });
    if (response.status === 403) {
      const failure = await consoleFailure(response);
      if (failure.code !== "fresh_auth_required") {
        return { ok: false, failure };
      }
      try {
        await beginStepUp({ instanceId });
      } catch (error) {
        return {
          ok: false,
          failure: {
            code: "fresh_auth_required",
            message: error instanceof Error ? error.message : failure.message,
          },
        };
      }
      return {
        ok: false,
        failure: {
          code: "fresh_auth_required",
          message: "Verify with your passkey on the instance, then disconnect again.",
        },
      };
    }
    if (!response.ok) {
      return { ok: false, failure: await consoleFailure(response) };
    }
    const data = (await response.json()) as { signedOut?: unknown };
    return { ok: true, signedOut: data.signedOut === true };
  } catch (error) {
    return {
      ok: false,
      failure: {
        code: "network_error",
        message: error instanceof Error ? error.message : "Disconnect failed.",
      },
    };
  }
}

export function useProjects(runnerUrl: string) {
  const projects = atom<ProjectView[]>([]);
  const loading = atom(true);
  const error = atom<unknown | null>(null);

  async function reload(): Promise<void> {
    loading.set(true);
    error.set(null);
    try {
      projects.set(await listAllProjects(runnerUrl));
    } catch (loadError) {
      error.set(loadError);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void reload();
  });

  return { projects, loading, error, reload };
}

export function useInstanceInfo(runnerUrl: string) {
  const info = atom<InstanceInfo | null>(null);
  const loading = atom(true);
  const error = atom<unknown | null>(null);

  async function reload(): Promise<void> {
    loading.set(true);
    error.set(null);
    try {
      info.set(await getInstanceInfo(runnerUrl));
    } catch (loadError) {
      error.set(loadError);
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void reload();
  });

  return { info, loading, error, reload };
}

/** Uptime since an ISO start time, using the shared duration formatter. */
export function uptimeLabel(startedAt: string | null | undefined, now = Date.now()): string {
  if (startedAt === null || startedAt === undefined || startedAt === "") {
    return "unknown";
  }
  const at = Date.parse(startedAt);
  if (!Number.isFinite(at)) {
    return "unknown";
  }
  return durationFromMs(Math.max(0, now - at));
}

// --- Shared presentational components ---------------------------------------

export interface FailureInfo {
  status: number;
  code: string;
  message: string;
}

export function failureInfo(error: unknown): FailureInfo | null {
  if (error === null || error === undefined) {
    return null;
  }
  if (error instanceof RunnerError) {
    return { status: error.status, code: error.code, message: error.message };
  }
  return {
    status: 0,
    code: "error",
    message: error instanceof Error ? error.message : String(error),
  };
}

export function FailureNote({ error, scope }: { error: unknown; scope: string }) {
  const info = failureInfo(error);
  if (info === null) {
    return null;
  }
  return <NeedsScope status={info.status} code={info.code} message={info.message} scope={scope} />;
}

export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel,
  destructive,
  working,
  onOpenChange,
  onConfirm,
}: {
  open: boolean;
  title: string;
  description: string;
  confirmLabel?: string;
  destructive?: boolean;
  working?: boolean;
  onOpenChange: (open: boolean) => void;
  onConfirm: () => void;
}) {
  return (
    <Dialog open={open} onOpenChange={(next) => onOpenChange(next)}>
      <div>
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={dialogContent()}>
          <div class={dialogHeader()}>
            <DialogTitle class={dialogTitle()}>{title}</DialogTitle>
            <DialogDescription class={dialogDescription()}>{description}</DialogDescription>
          </div>
          <div class={dialogFooter()}>
            <DialogClose
              type="button"
              class={button({ variant: "outline" })}
              disabled={working === true}
            >
              Cancel
            </DialogClose>
            <button
              type="button"
              class={button({ variant: destructive === true ? "destructive" : "default" })}
              disabled={working === true}
              onclick={() => onConfirm()}
            >
              {working === true ? "Working…" : (confirmLabel ?? "Confirm")}
            </button>
          </div>
        </DialogContent>
      </div>
    </Dialog>
  );
}

/** Derive the git origin from an instance's API origin: swap a leading
 * `api.` label for `git.`, or prepend `git.` when there is none. */
export function gitOriginFor(apiOrigin: string): string {
  let url: URL;
  try {
    url = new URL(apiOrigin);
  } catch {
    return apiOrigin;
  }
  const hostname = url.hostname;
  const gitHost = hostname.toLowerCase().startsWith("api.")
    ? `git.${hostname.slice(4)}`
    : `git.${hostname}`;
  return `${url.protocol}//${gitHost}${url.port === "" ? "" : `:${url.port}`}`;
}

export function quickstartCommands(apiOrigin: string): {
  cli: string;
  git: string;
} {
  const gitOrigin = shellQuote(`${gitOriginFor(apiOrigin)}/<app-slug>`);
  return {
    cli: `void connect ${shellQuote(apiOrigin)}\nvoid deploy`,
    git: `git remote add noite ${gitOrigin}\ngit add -A && git commit -m "init"\ngit push noite main`,
  };
}

/** Two-tab quickstart (Void CLI | Git Push) with copy-paste ready commands
 * for the instance's real API and git origins. */
export function QuickstartTabs({ apiOrigin }: { apiOrigin: string }) {
  const active = atom<"cli" | "git">("cli");
  const copied = atom<"cli" | "git" | null>(null);
  const commands = quickstartCommands(apiOrigin);
  const tabs = [
    { id: "cli", label: "Void CLI", command: commands.cli },
    { id: "git", label: "Git Push", command: commands.git },
  ] as const;
  const current = tabs.find((tab) => tab.id === active()) ?? tabs[0];

  function copy(): void {
    if (typeof navigator !== "undefined" && navigator.clipboard !== undefined) {
      void navigator.clipboard.writeText(current.command).then(() => {
        copied.set(current.id);
        setTimeout(() => copied.set(null), 1500);
      });
    }
  }

  return (
    <div class={stylex.attrs(styles.quickstart).class}>
      <div
        role="tablist"
        aria-label="Deploy method"
        class={stylex.attrs(styles.quickstartTabs).class}
      >
        {tabs.map((tab) => (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={active() === tab.id}
            class={`${button({ variant: active() === tab.id ? "default" : "outline", size: "sm" })} ${stylex.attrs(styles.quickstartTab).class}`}
            onclick={() => active.set(tab.id)}
          >
            {tab.label}
          </button>
        ))}
      </div>
      <div
        role="tabpanel"
        aria-label={`${current.label} commands`}
        class={stylex.attrs(styles.quickstart).class}
      >
        <pre class={stylex.attrs(styles.codeBlock).class}>{current.command}</pre>
        {current.id === "git" ? (
          <span class={stylex.attrs(styles.quickstartNote).class}>
            Use a deploy token as the password when Git asks for credentials.
          </span>
        ) : null}
        <div>
          <button type="button" class={button({ variant: "outline", size: "sm" })} onclick={copy}>
            {copied() === current.id ? "Copied" : `Copy ${current.label} commands`}
          </button>
        </div>
      </div>
    </div>
  );
}

export function NewProjectDialog({
  open,
  onOpenChange,
  apiOrigin,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  apiOrigin: string;
}) {
  return (
    <Dialog open={open} onOpenChange={(next) => onOpenChange(next)}>
      <div>
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={dialogContent()}>
          <div class={dialogHeader()}>
            <DialogTitle class={dialogTitle()}>New project</DialogTitle>
            <DialogDescription class={dialogDescription()}>
              Projects are created from your terminal. There is no web template flow on the runner.
            </DialogDescription>
          </div>
          <div class={stylex.attrs(styles.dialogStack).class}>
            <QuickstartTabs apiOrigin={apiOrigin} />
          </div>
          <div class={dialogFooter()}>
            <DialogClose type="button" class={button({ variant: "outline" })}>
              Close
            </DialogClose>
          </div>
        </DialogContent>
      </div>
    </Dialog>
  );
}

export interface DetailItem {
  label: string;
  value: View;
}

export function DetailGrid({ items }: { items: readonly DetailItem[] }) {
  return (
    <div class={stylex.attrs(styles.detailGrid).class}>
      {items.map((item, index) => (
        <div key={`detail:${index}:${item.label}`} class={stylex.attrs(styles.detailItem).class}>
          <span class={stylex.attrs(styles.detailLabel).class}>{item.label}</span>
          <span class={stylex.attrs(styles.detailValue).class}>{item.value}</span>
        </div>
      ))}
    </div>
  );
}

export function ScopeChips({ scopes }: { scopes: readonly string[] }) {
  if (scopes.length === 0) {
    return <Muted>no scopes</Muted>;
  }
  return (
    <span class={stylex.attrs(styles.chipWrap).class}>
      {scopes.map((scope) => (
        <span key={scope} class={badge({ variant: "outline" })}>
          {scope}
        </span>
      ))}
    </span>
  );
}

export function ActivityRows({
  items,
  instanceId,
  emptyText = "No deployments yet.",
  emptyCli = "void deploy",
}: {
  items: readonly DeploymentWithProject[];
  instanceId: string;
  emptyText?: string;
  emptyCli?: string;
}) {
  if (items.length === 0) {
    return (
      <div class={stylex.attrs(styles.panelPad).class}>
        <span class={stylex.attrs(styles.activityTime).class}>{emptyText}</span>
        <code class={stylex.attrs(styles.codeBlock).class}>{emptyCli}</code>
      </div>
    );
  }
  return (
    <Rows>
      {items.map(({ project, deployment }) => (
        <RowLink
          key={`${project.id}:${deployment.id}`}
          href={projectHref(
            instanceId,
            project.id,
            `deployments/${encodeURIComponent(deployment.id)}`,
          )}
          columns="auto minmax(0,1fr) auto"
        >
          <Dot status={deployment.status} />
          <span class={stylex.attrs(styles.activityMain).class}>
            <span class={stylex.attrs(styles.activityProject).class}>
              {project.name.trim() === "" ? project.slug : project.name}
            </span>
            <Mono title={deployment.sha}>{shortSha(deployment.sha)}</Mono>
            <span class={stylex.attrs(styles.activityMessage).class}>
              {deployment.commitMessage ?? deployment.error ?? deployment.status}
            </span>
          </span>
          <span class={stylex.attrs(styles.activityTime).class} title={deployment.createdAt}>
            {timeAgo(deployment.createdAt)}
          </span>
        </RowLink>
      ))}
    </Rows>
  );
}

export function ProjectCard({
  card,
  instanceId,
  metricsLoaded,
}: {
  card: ProjectCardModel;
  instanceId: string;
  metricsLoaded: boolean;
}) {
  const series = card.requests.length >= 2 ? card.requests : [0, 0];
  const hasTraffic = card.requestTotal > 0;
  return (
    <Link
      href={projectHref(instanceId, card.id)}
      class={`${cardRecipe()} ${stylex.attrs(styles.projectCard).class}`}
    >
      <div class={stylex.attrs(styles.cardHead).class}>
        <span class={stylex.attrs(styles.cardName).class}>{card.name}</span>
        <Status status={card.status} />
      </div>
      <span class={stylex.attrs(styles.cardUrl).class} title={card.url}>
        {card.url}
      </span>
      <div class={stylex.attrs(styles.cardMeta).class}>
        {card.lastDeploy === null ? (
          <span>No deploy yet</span>
        ) : (
          <span class={stylex.attrs(styles.cardMetaRow).class}>
            <span title={card.lastDeploy.sha}>{card.lastDeploy.shortSha}</span>
            <span>{timeAgo(card.lastDeploy.at)}</span>
            {card.lastDeploy.message === "" ? null : (
              <Truncate title={card.lastDeploy.message}>{card.lastDeploy.message}</Truncate>
            )}
          </span>
        )}
      </div>
      <span
        class={
          stylex.attrs(styles.cardSpark, metricsLoaded && !hasTraffic && styles.cardSparkMuted)
            .class
        }
      >
        <Sparkline values={series} height={24} />
      </span>
      <span class={stylex.attrs(styles.sparkTotal).class}>
        {metricsLoaded
          ? `${card.requestTotal.toLocaleString()} requests · 24 h`
          : "Loading requests…"}
      </span>
    </Link>
  );
}

export function MonoInput({
  id,
  value,
  placeholder,
  type,
  onInput,
}: {
  id: string;
  value: string;
  placeholder?: string;
  type?: string;
  onInput: (value: string) => void;
}) {
  return (
    <input
      id={id}
      class={`${input()} ${stylex.attrs(styles.monoInput).class}`}
      type={type ?? "text"}
      autocomplete="off"
      spellcheck={false}
      placeholder={placeholder}
      value={value}
      oninput={(event) => onInput((event.target as HTMLInputElement).value)}
    />
  );
}

export function PlainInput({
  id,
  value,
  placeholder,
  type,
  min,
  onInput,
}: {
  id: string;
  value: string;
  placeholder?: string;
  type?: string;
  min?: string;
  onInput: (value: string) => void;
}) {
  return (
    <input
      id={id}
      class={input()}
      type={type ?? "text"}
      autocomplete="off"
      spellcheck={false}
      placeholder={placeholder}
      min={min}
      value={value}
      oninput={(event) => onInput((event.target as HTMLInputElement).value)}
    />
  );
}

export function CodeBlock({ text, label }: { text: string; label?: string }) {
  return (
    <pre aria-label={label ?? "Example"} class={stylex.attrs(styles.codeBlock).class}>
      {text}
    </pre>
  );
}

export function PanelPad({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.panelPad).class}>{children}</div>;
}

export function FormField({
  id,
  labelText,
  children,
}: {
  id: string;
  labelText: string;
  children?: View;
}) {
  return (
    <div class={stylex.attrs(styles.field).class}>
      <label for={id} class={label()}>
        {labelText}
      </label>
      {children}
    </div>
  );
}

export function FormGrid({ children }: { children?: View }) {
  return <div class={stylex.attrs(styles.formGrid).class}>{children}</div>;
}

export function ScopeCheckList({
  picked,
  onToggle,
  options = SCOPES,
  lockedScopes = ["project:read"],
}: {
  picked: readonly string[];
  onToggle: (scope: string, on: boolean) => void;
  options?: readonly { scope: string; blurb: string }[];
  lockedScopes?: readonly string[];
}) {
  return (
    <ul class={stylex.attrs(styles.checkList).class}>
      {options.map((option) => {
        const locked = lockedScopes.includes(option.scope);
        return (
          <li key={option.scope} class={stylex.attrs(styles.checkRow).class}>
            <input
              id={`scope-${option.scope}`}
              type="checkbox"
              class={stylex.attrs(styles.check).class}
              checked={locked || picked.includes(option.scope)}
              disabled={locked}
              onchange={(event) =>
                onToggle(option.scope, (event.target as HTMLInputElement).checked)
              }
            />
            <label for={`scope-${option.scope}`} class={stylex.attrs(styles.checkCopy).class}>
              <span class={stylex.attrs(styles.checkMono).class}>{option.scope}</span>
              <span class={stylex.attrs(styles.checkBlurb).class}>{option.blurb}</span>
            </label>
          </li>
        );
      })}
    </ul>
  );
}
