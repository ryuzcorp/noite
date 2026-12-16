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
  FailureNote,
  ProjectCard,
  loadProjectActivity,
  openDeployEventStreams,
  uptimeLabel,
  useInstanceInfo,
} from "../../_instance-kit.tsx";
import { Blank, Panel, Section, Status } from "../../_kit.tsx";
import type { AppMetric } from "../../_lib/api.ts";
import {
  listAllProjects,
  projectCardModels,
  type DeploymentWithProject,
  type ProjectView,
} from "../../_lib/api-instance.ts";
import { readConsoleState, type InstanceSummary } from "../../_lib/console.ts";
import { instanceHref, useConsoleRoute } from "../../_lib/route.ts";
import { getMetrics } from "../../_lib/runner.ts";
import { LoadingRows, PageHeader, Unpaired } from "../../_ui.tsx";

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
  link: {
    color: colors.primary,
    textDecoration: "none",
    fontSize: "0.8125rem",
    ":hover": { textDecoration: "underline" },
  },
});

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
  const metricsByProject = atom<Record<string, AppMetric[] | undefined>>({});
  const metricsLoaded = atom(false);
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
      const settled = await Promise.allSettled(
        list.map(async (project) => ({
          id: project.id,
          rows: await getMetrics(runnerUrl, project.id, { hours: 24 }),
        })),
      );
      const metrics: Record<string, AppMetric[] | undefined> = {};
      for (const result of settled) {
        if (result.status === "fulfilled") {
          metrics[result.value.id] = result.value.rows;
        }
      }
      metricsByProject.set(metrics);
      metricsLoaded.set(true);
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
  const healthLine =
    info === null
      ? instanceInfo.error() === null
        ? "Loading instance health…"
        : "Instance health unavailable"
      : `Noite ${info.version} · Cello ${info.celloVersion} · up ${uptimeLabel(info.startedAt)} · ${info.projects} ${info.projects === 1 ? "project" : "projects"}`;

  const cards = projectCardModels(projects(), metricsByProject(), info?.baseDomain);

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Overview"
        description={`${instance.displayName} · ${instance.apiOrigin}`}
        actions={
          <Link
            href={instanceHref(instanceId, "projects")}
            class={button({ variant: "outline", size: "sm" })}
          >
            Projects
          </Link>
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
        ) : projects().length === 0 ? (
          <Panel>
            <Blank text="No projects yet." cli="void connect <instance>" />
          </Panel>
        ) : (
          <div class={stylex.attrs(styles.grid).class}>
            {cards.map((card) => (
              <ProjectCard
                key={card.id}
                card={card}
                instanceId={instanceId}
                metricsLoaded={metricsLoaded()}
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
