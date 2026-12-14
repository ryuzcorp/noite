// Data: D1 browsing/editing, read-only Durable Object inspection, and
// R2 browsing/upload/delete against the selected target's own isolated
// storage (SPEC-V2 §4.2). A target-scoped grant sees only its own target.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { atom, watch } from "ilha";

import { DoPanel } from "./_data-do.tsx";
import { D1Panel } from "./_data-d1.tsx";
import { R2Panel } from "./_data-r2.tsx";
import { listTargets, RunnerError } from "./_lib/runner.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import { sessionGrantLabel } from "./_lib/session.ts";
import type { TargetSummary } from "./_lib/api.ts";
import { Note, PageHeader, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
});

function targetLabel(target: TargetSummary): string {
  return target.kind === "production" ? "production" : target.sourceRef;
}

function DataPanels({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void loadTargets();
    }
  });
  const targets = atom<TargetSummary[]>([]);
  const targetInput = atom("");
  const failure = atom<string | null>(null);
  const working = atom(false);

  // The project the targets list (and every panel below) was loaded for.
  // Panels key on this, never on the live input: typing a new id must not
  // remount — and wipe — the loaded views before Load is pressed.
  const loadedProject = atom("");
  async function loadTargets(): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set("Enter a project id.");
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const next = await listTargets(runnerUrl, id);
      targets.set(next);
      loadedProject.set(id);
      // Reloading the list must not disturb the combobox: keep the selected
      // target when it is still there, fall back to production otherwise.
      if (!next.some((target) => target.id === targetInput())) {
        targetInput.set("");
      }
    } catch (error) {
      failure.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    } finally {
      working.set(false);
    }
  }

  const projectId = loadedProject();
  const targetId = targetInput() === "" ? undefined : targetInput();
  const panelKey = `${projectId}::${targetInput()}`;
  const failureSnapshot = failure();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <Note title="One target's own storage">
        Data views address the selected target's isolated storage — production or one preview —
        never another target's bytes. A target-scoped grant sees only its own target; a preview
        target with no deploy yet reads as not found.
      </Note>
      <section aria-label="Project" class={card()}>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="data-project">
              Project id
            </label>
            <input
              id="data-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <div>
              <button class={button()} onclick={() => void loadTargets()} type="button">
                {working() ? "Loading…" : "Load targets"}
              </button>
            </div>
            {failureSnapshot !== null ? <Subtle>{failureSnapshot}</Subtle> : null}
            {projectId === "" ? (
              <Subtle>Enter a project id — every section below reads it.</Subtle>
            ) : (
              <div class={stylex.attrs(styles.stack).class}>
                <label class={label()} for="data-target">
                  Target
                </label>
                <select
                  id="data-target"
                  class={nativeSelect()}
                  value={targetInput()}
                  onchange={(event) => targetInput.set((event.target as HTMLSelectElement).value)}
                >
                  <option value="">production (default)</option>
                  {targets()
                    .filter((target) => target.kind !== "production")
                    .map((target) => (
                      <option key={target.id} value={target.id}>
                        {targetLabel(target)}
                      </option>
                    ))}
                </select>
              </div>
            )}
          </div>
        </div>
      </section>
      {projectId === "" ? null : (
        <div class={stylex.attrs(styles.stack).class}>
          <D1Panel
            key={`d1-${panelKey}`}
            runnerUrl={runnerUrl}
            projectId={projectId}
            targetId={targetId}
          />
          <DoPanel
            key={`do-${panelKey}`}
            runnerUrl={runnerUrl}
            projectId={projectId}
            targetId={targetId}
          />
          <R2Panel
            key={`r2-${panelKey}`}
            runnerUrl={runnerUrl}
            projectId={projectId}
            targetId={targetId}
          />
        </div>
      )}
    </div>
  );
}

export default function DataPage() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader
          title="Data"
          description="D1, Durable Objects, and R2 on the selected target\u2019s storage."
        />
        <Unpaired what="Data views" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/data" />
      {active !== null ? null : (
        <PageHeader
          title="Data"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <DataPanels
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
