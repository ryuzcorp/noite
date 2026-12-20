// Activity: every deployment across projects, newest first, refreshed live
// from each project's `/api/v1/events/stream` deploy channel.

import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";

import {
  ActivityRows,
  ensureConsole,
  loadProjectActivity,
  openDeployEventStreams,
} from "../../_instance/ui.tsx";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import { Panel, Section, LoadingRows, PageHeader, Unpaired } from "../../_shared/ui/ui.tsx";
import {
  listAllProjects,
  type DeploymentWithProject,
  type ProjectView,
} from "../../_instance/client.ts";
import { readConsoleState, type InstanceSummary } from "../../_console/console.ts";
import { useConsoleRoute } from "../../_console/route.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

function ActivityBody({
  instance,
  instanceId,
  runnerUrl,
}: {
  instance: InstanceSummary;
  instanceId: string;
  runnerUrl: string;
}) {
  const items = atom<DeploymentWithProject[]>([]);
  const loading = atom(true);
  const error = atom<unknown | null>(null);

  let stopStreams: (() => void) | null = null;
  let refreshTimer: ReturnType<typeof setTimeout> | null = null;

  async function refresh(list: ProjectView[]): Promise<void> {
    try {
      items.set(await loadProjectActivity(runnerUrl, list, 20));
      error.set(null);
    } catch (loadError) {
      error.set(loadError);
    } finally {
      loading.set(false);
    }
  }

  async function load(): Promise<void> {
    loading.set(true);
    error.set(null);
    try {
      const projects = await listAllProjects(runnerUrl);
      await refresh(projects);
      stopStreams?.();
      stopStreams = openDeployEventStreams(
        runnerUrl,
        projects.map((project) => project.id),
        () => {
          if (refreshTimer !== null) {
            return;
          }
          refreshTimer = setTimeout(() => {
            refreshTimer = null;
            void refresh(projects);
          }, 500);
        },
      );
    } catch (loadError) {
      error.set(loadError);
      loading.set(false);
    }
  }

  watch.once(() => {
    void load();
  });

  watch.once(() => () => {
    stopStreams?.();
    clearTimeout(refreshTimer ?? undefined);
  });

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Activity"
        description={`Deployments across projects on ${instance.displayName}, live.`}
      />
      <FailureNote error={error()} scope="project:read" />
      <Section title="Recent deployments" aside={<span>newest first · live</span>}>
        <Panel>
          {loading() ? (
            <div style="padding:0.75rem">
              <LoadingRows count={5} />
            </div>
          ) : (
            <ActivityRows items={items()} instanceId={instanceId} />
          )}
        </Panel>
      </Section>
    </div>
  );
}

export default function InstanceActivity() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Activity" description="Deployments across projects." />
        {state.status === "ready" ? (
          <Unpaired what="Instance activity" />
        ) : (
          <LoadingRows count={4} />
        )}
      </div>
    );
  }

  return (
    <ActivityBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      instanceId={route.instanceId}
      runnerUrl={route.runnerUrl}
    />
  );
}
