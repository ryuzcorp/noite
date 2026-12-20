// Instance Overview: health line from GET /api/v1/instance, one card per
// project (name, URL, status, last deploy, 24 h request sparkline), and the
// recent deployments feed across projects.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  ActivityRows,
  ensureConsole,
  NewProjectDialog,
  PanelPad,
  ProjectCard,
  QuickstartTabs,
  loadProjectActivity,
  openDeployEventStreams,
  uptimeLabel,
  useInstanceInfo,
} from "../../_instance/ui.tsx";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import {
  Panel,
  Section,
  Status,
  LoadingRows,
  PageHeader,
  Row,
  Unpaired,
} from "../../_shared/ui/ui.tsx";
import type { AppMetric } from "../../_shared/runner/api.ts";
import {
  listAllProjects,
  projectCardModel,
  type DeploymentWithProject,
  type ProjectView,
} from "../../_instance/client.ts";
import { readConsoleState, type InstanceSummary } from "../../_console/console.ts";
import { instanceHref, useConsoleRoute } from "../../_console/route.ts";
import { getMetrics } from "../../_observability/client.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.25rem",
  },
  grid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fill, minmax(17rem, 1fr))",
    gap: "0.75rem",
  },
  healthLine: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.75rem",
    padding: "0.625rem 0.875rem",
    borderRadius: "0.625rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  healthStrong: {
    color: colors.foreground,
    fontWeight: 600,
  },
  firstAppTitle: {
    margin: 0,
    fontSize: "0.9375rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  firstAppText: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  link: {
    color: colors.primary,
    textDecoration: "none",
    fontSize: "0.8125rem",
    ":hover": { textDecoration: "underline" },
  },
});

/** One project card whose 24 h sparkline loads when the card scrolls into view. */
function LazyProjectCard({
  project,
  instanceId,
  runnerUrl,
  baseDomain,
}: {
  project: ProjectView;
  instanceId: string;
  runnerUrl: string;
  baseDomain: string;
}) {
  const rows = atom<AppMetric[] | undefined>(undefined);
  const loaded = atom(false);
  let observer: IntersectionObserver | null = null;
  let started = false;

  function fetchRows(): void {
    if (started) {
      return;
    }
    started = true;
    void getMetrics(runnerUrl, project.id, { hours: 24 }).then(
      (result) => {
        rows.set(result);
        loaded.set(true);
      },
      () => {
        loaded.set(true);
      },
    );
  }

  function attach(element: Element | null): void {
    if (element === null) {
      observer?.disconnect();
      observer = null;
      return;
    }
    if (typeof IntersectionObserver === "undefined") {
      fetchRows();
      return;
    }
    observer?.disconnect();
    observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          observer?.disconnect();
          observer = null;
          fetchRows();
        }
      },
      { rootMargin: "256px" },
    );
    observer.observe(element);
  }

  watch.once(() => () => {
    observer?.disconnect();
    observer = null;
  });

  return (
    <ProjectCard
      card={projectCardModel(project, rows(), baseDomain)}
      instanceId={instanceId}
      metricsLoaded={loaded()}
      cardRef={attach}
    />
  );
}

function OverviewBody({
  instance,
  instanceId,
  runnerUrl,
}: {
  instance: InstanceSummary;
  instanceId: string;
  runnerUrl: string;
}) {
  const instanceInfo = useInstanceInfo(runnerUrl);
  const projects = atom<ProjectView[]>([]);
  const projectsLoading = atom(true);
  const projectsError = atom<unknown | null>(null);
  const newOpen = atom(false);
  const activity = atom<DeploymentWithProject[]>([]);
  const activityLoading = atom(true);
  const activityError = atom<unknown | null>(null);

  let stopStreams: (() => void) | null = null;
  let refreshTimer: ReturnType<typeof setTimeout> | null = null;

  async function refreshActivity(list: ProjectView[]): Promise<void> {
    try {
      activity.set(await loadProjectActivity(runnerUrl, list, 5));
      activityError.set(null);
    } catch (error) {
      activityError.set(error);
    } finally {
      activityLoading.set(false);
    }
  }

  function scheduleActivityRefresh(list: ProjectView[]): void {
    if (refreshTimer !== null) {
      return;
    }
    refreshTimer = setTimeout(() => {
      refreshTimer = null;
      void refreshActivity(list);
    }, 500);
  }

  async function loadOverview(): Promise<void> {
    projectsLoading.set(true);
    projectsError.set(null);
    try {
      const list = await listAllProjects(runnerUrl);
      projects.set(list);
      await refreshActivity(list);
      stopStreams?.();
      stopStreams = openDeployEventStreams(
        runnerUrl,
        list.map((project) => project.id),
        () => scheduleActivityRefresh(list),
      );
    } catch (error) {
      projectsError.set(error);
      activityLoading.set(false);
    } finally {
      projectsLoading.set(false);
    }
  }

  watch.once(() => {
    void loadOverview();
  });

  watch.once(() => () => {
    stopStreams?.();
    clearTimeout(refreshTimer ?? undefined);
  });

  const info = instanceInfo.info();
  const projectList = projects();
  const awake = projectList.filter((project) => project.status === "running").length;
  const sleeping = projectList.filter((project) => project.status === "sleeping").length;
  const healthLine =
    info === null
      ? instanceInfo.error() === null
        ? "Loading instance health…"
        : "Instance health unavailable"
      : [
          info.version ? `Noite ${info.version}` : null,
          info.celloVersion ? `Cello ${info.celloVersion}` : null,
          info.startedAt ? `up ${uptimeLabel(info.startedAt)}` : null,
          `${awake} awake / ${sleeping} sleeping`,
        ]
          .filter((part): part is string => part !== null)
          .join(" · ");

  const baseDomain = info?.baseDomain ?? "noite.now";

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Overview"
        description={`${instance.displayName} · ${instance.apiOrigin}`}
        actions={
          <Row>
            <button type="button" class={button({ size: "sm" })} onclick={() => newOpen.set(true)}>
              New project
            </button>
          </Row>
        }
      />

      <div class={stylex.attrs(styles.healthLine).class}>
        <Status status={instance.status} />
        <span class={stylex.attrs(styles.healthStrong).class}>{healthLine}</span>
      </div>
      <FailureNote error={instanceInfo.error()} scope="project:read" />

      <Section
        title="Projects"
        aside={
          <Link href={instanceHref(instanceId, "projects")} class={stylex.attrs(styles.link).class}>
            All projects
          </Link>
        }
      >
        <FailureNote error={projectsError()} scope="project:read" />
        {projectsLoading() ? (
          <LoadingRows count={3} />
        ) : projectList.length === 0 ? (
          <Panel>
            <PanelPad>
              <h3 class={stylex.attrs(styles.firstAppTitle).class}>Deploy your first project</h3>
              <p class={stylex.attrs(styles.firstAppText).class}>
                Connect from your terminal with the Void CLI or push to your instance's git remote.
              </p>
              <QuickstartTabs apiOrigin={instance.apiOrigin} />
            </PanelPad>
          </Panel>
        ) : (
          <div class={stylex.attrs(styles.grid).class}>
            {projectList.map((project) => (
              <LazyProjectCard
                key={project.id}
                project={project}
                instanceId={instanceId}
                runnerUrl={runnerUrl}
                baseDomain={baseDomain}
              />
            ))}
          </div>
        )}
      </Section>

      <Section
        title="Activity"
        aside={
          <Link href={instanceHref(instanceId, "activity")} class={stylex.attrs(styles.link).class}>
            All activity
          </Link>
        }
      >
        <FailureNote error={activityError()} scope="project:read" />
        <Panel>
          {activityLoading() ? (
            <div class={stylex.attrs(styles.healthLine).class}>
              <span>Loading deployments…</span>
            </div>
          ) : (
            <ActivityRows items={activity()} instanceId={instanceId} />
          )}
        </Panel>
      </Section>

      <NewProjectDialog
        open={newOpen()}
        onOpenChange={(open) => newOpen.set(open)}
        apiOrigin={instance.apiOrigin}
      />
    </div>
  );
}

export default function InstanceOverview() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader
          title="Overview"
          description="Instance health, projects, and recent deployments."
        />
        {state.status === "ready" ? (
          <Unpaired what="The instance overview" />
        ) : (
          <LoadingRows count={3} />
        )}
      </div>
    );
  }

  return (
    <OverviewBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      instanceId={route.instanceId}
      runnerUrl={route.runnerUrl}
    />
  );
}
