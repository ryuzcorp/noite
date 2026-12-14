// Production deploys and rollbacks. Both mutations hide without the
// `project:deploy` scope (scope-aware UI), and every send carries an
// idempotency key minted when the dialog opens — retrying a failed send
// reuses the key, so a retry returns the same attempt instead of queueing
// a second one. The state is one closed `DeployRequest` machine.

import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";
import {
  deployCancelled,
  deployConfirmed,
  deployDismissed,
  deployFailed,
  deployStarted,
  deploySucceeded,
  type DeployRequest,
} from "./_lib/machines.ts";
import {
  deploymentStatus,
  getProject,
  newIdempotencyKey,
  readStream,
  rollbackTarget,
  RunnerError,
  shaError,
  triggerDeployment,
} from "./_lib/runner.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { Project, TargetAttempt } from "./_lib/api.ts";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

const TAIL_LIMIT = 300;

function DeployPanel({
  runnerUrl,
  kind,
  initialProjectId = "",
}: {
  runnerUrl: string;
  kind: "deploy" | "rollback";
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  const shaInput = atom("");
  const request = atom<DeployRequest>({ _tag: "Idle" });
  const attempt = atom<TargetAttempt | null>(null);
  const project = atom<Project | null>(null);
  const tail = atom<string[]>([]);
  const working = atom(false);
  const problem = atom<string | null>(null);
  const controller = atom<AbortController | null>(null);

  watch.once(() => () => controller()?.abort());

  const title = kind === "deploy" ? "Deploy a SHA to production" : "Roll back production";

  function push(line: string): void {
    const next = [...tail(), line];
    tail.set(next.length > TAIL_LIMIT ? next.slice(next.length - TAIL_LIMIT) : next);
  }

  async function openDialog(): Promise<void> {
    problem.set(null);
    const projectId = projectInput().trim();
    if (projectId === "") {
      problem.set("Enter a project id first.");
      return;
    }
    const bad = shaError(shaInput());
    if (bad !== null) {
      problem.set(bad);
      return;
    }
    try {
      project.set(await getProject(runnerUrl, projectId));
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
      return;
    }
    tail.set([]);
    attempt.set(null);
    request.set(deployStarted(projectId, shaInput().trim(), newIdempotencyKey(), kind));
  }

  async function confirm(): Promise<void> {
    const state = request();
    if (state._tag !== "Confirming" && state._tag !== "Failed") {
      return;
    }
    request.set(deployConfirmed(state));
    working.set(true);
    problem.set(null);
    try {
      const body =
        state.kind === "deploy"
          ? { idempotencyKey: state.idempotencyKey, sha: state.sha }
          : { sha: state.sha };
      const made =
        state.kind === "deploy"
          ? await triggerDeployment(runnerUrl, state.projectId, { ...body, intent: "deploy" })
          : await rollbackTarget(runnerUrl, state.projectId, body);
      attempt.set(made);
      request.set(deploySucceeded(request(), made.id, made.status));
    } catch (error) {
      const message =
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error);
      request.set(deployFailed(request(), message));
    } finally {
      working.set(false);
    }
  }
  // In-flight attempt statuses (farol_projects.rs `status`). Terminal ones
  // (`serving`, `superseded`, `failed`, `cancelled`, `stopped`) have no
  // `/stream` anymore — it 404s — so the panel offers no tail for them.
  const BUILD_LIVE: Record<string, true> = {
    queued: true,
    building: true,
    checking: true,
    staging: true,
    migrating: true,
    activating: true,
  };

  function buildLive(): boolean {
    const status = attempt()?.status;
    return status !== undefined && BUILD_LIVE[status] === true;
  }

  async function refreshStatus(): Promise<void> {
    const made = attempt();
    if (made === null) {
      return;
    }
    try {
      attempt.set(await deploymentStatus(runnerUrl, made.projectId, made.id));
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    }
  }

  async function followBuild(): Promise<void> {
    const made = attempt();
    if (made === null) {
      return;
    }
    controller()?.abort();
    const next = new AbortController();
    controller.set(next);
    try {
      for await (const frame of readStream(
        runnerUrl,
        `/api/v1/projects/${encodeURIComponent(made.projectId)}/deployments/${encodeURIComponent(made.id)}/stream`,
        { signal: next.signal },
      )) {
        push(`[${frame.event}] ${frame.data}`);
      }
    } catch (error) {
      // A finished attempt has no `/stream` (404). Swallow that race: the
      // refresh below renders the terminal state, which already links the
      // close reason. Genuine mid-build failures still surface.
      if (!next.signal.aborted && buildLive()) {
        problem.set(
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        );
      }
    } finally {
      if (controller() === next) {
        controller.set(null);
      }
    }
    void refreshStatus();
  }

  const state = request();
  const canMutate = hasScope("project:deploy");
  return (
    <section aria-label={title} class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>{title}</h2>
        <p class={cardDescription()}>
          {kind === "deploy"
            ? "Drives the production target to the SHA. Rollback lives on its own endpoint so the rejected tip is pinned first."
            : "Serves the SHA again. The currently serving SHA is pinned as the rejected tip first, so reconciliation cannot redeploy it mid-rollback."}
        </p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.stack).class}>
          {!canMutate ? (
            <Note title="Missing scope">
              This grant has no `project:deploy` scope, so production mutation is hidden. Pair again
              with the deploy scope to use this panel.
            </Note>
          ) : (
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for={`${kind}-project`}>
                Project id
              </label>
              <input
                id={`${kind}-project`}
                class={input()}
                type="text"
                placeholder="project id"
                autocomplete="off"
                spellcheck={false}
                value={projectInput()}
                oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
              />
              <label class={label()} for={`${kind}-sha`}>
                Commit SHA
              </label>
              <input
                id={`${kind}-sha`}
                class={input()}
                type="text"
                placeholder="40-char lowercase hex SHA"
                autocomplete="off"
                spellcheck={false}
                value={shaInput()}
                oninput={(event) => shaInput.set((event.target as HTMLInputElement).value)}
              />
              {problem() === null ? null : (
                <Note tone="destructive" title="Cannot proceed">
                  {problem()}
                </Note>
              )}
              {state._tag === "Confirming" ||
              state._tag === "Sending" ||
              state._tag === "Failed" ? (
                <Note
                  title={
                    state._tag === "Failed" ? "Send failed — retry is safe" : `Confirm ${kind}`
                  }
                >
                  {kind === "deploy" ? "Deploy" : "Roll back"} {state.projectId}{" "}
                  {state.kind === "rollback" ? "to" : "at"} {state.sha}
                  {project() === null
                    ? null
                    : ` (${project()?.name}, serving ${project()?.servingSha ?? "nothing yet"})`}
                  . Idempotency key {state.idempotencyKey} — a retry returns the same attempt.
                </Note>
              ) : null}
              {state._tag === "Failed" ? (
                <Note tone="destructive" title="Send failed">
                  {state.error}
                </Note>
              ) : null}
              <Row>
                {state._tag === "Idle" || state._tag === "Done" ? (
                  <button type="button" class={button()} onclick={() => void openDialog()}>
                    {kind === "deploy" ? "Review deploy…" : "Review rollback…"}
                  </button>
                ) : (
                  <div class={stylex.attrs(styles.stack).class}>
                    <Row>
                      <button
                        type="button"
                        class={button()}
                        disabled={working() || state._tag === "Sending"}
                        onclick={() => void confirm()}
                      >
                        {working()
                          ? "Sending…"
                          : state._tag === "Failed"
                            ? "Retry with the same key"
                            : `Confirm ${kind}`}
                      </button>
                      <button
                        type="button"
                        class={button({ variant: "outline" })}
                        disabled={working()}
                        onclick={() => request.set(deployCancelled(state))}
                      >
                        Cancel
                      </button>
                    </Row>
                  </div>
                )}
                {state._tag === "Done" ? (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => {
                      request.set(deployDismissed(state));
                      attempt.set(null);
                      tail.set([]);
                    }}
                  >
                    New {kind}
                  </button>
                ) : null}
              </Row>
              {attempt() === null ? null : (
                <div class={stylex.attrs(styles.stack).class}>
                  <Row>
                    <StatusBadge status={attempt()?.status ?? ""} />
                    <Subtle>
                      Attempt {attempt()?.id} · target {attempt()?.targetId ?? "—"} · generation{" "}
                      {attempt()?.generation}
                    </Subtle>
                  </Row>
                  {attempt()?.error === undefined || attempt()?.error === null ? null : (
                    <Note tone="destructive" title="Attempt closed">
                      {attempt()?.error}
                    </Note>
                  )}
                  <Row>
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => void refreshStatus()}
                    >
                      Refresh status
                    </button>
                    {controller() === null ? (
                      buildLive() ? (
                        <button
                          type="button"
                          class={button({ variant: "outline" })}
                          onclick={() => void followBuild()}
                        >
                          Follow build
                        </button>
                      ) : null
                    ) : (
                      <button
                        type="button"
                        class={button({ variant: "outline" })}
                        onclick={() => controller()?.abort()}
                      >
                        Stop build tail
                      </button>
                    )}
                  </Row>
                  {tail().length === 0 ? null : (
                    <Mono label="Build stream" text={tail().join("\n")} />
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </section>
  );
}

export default function Deploy() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Deploy" description="Deploy a SHA and roll back production." />
        <Unpaired what="Production deploys" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/deploy" />
      {active !== null ? null : (
        <PageHeader
          title="Deploy"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <DeployPanel
        key={`deploy-${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        kind="deploy"
        initialProjectId={active?.id ?? ""}
      />
      <DeployPanel
        key={`rollback-${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        kind="rollback"
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
