// Env vars: masked list plus add/edit/delete behind confirm machines.
// The runner masks every secret server-side (`secret: true` rows carry an
// empty value); only `FLAG_*` toggles holding `1`/`0` travel in plain. This
// page never echoes a typed value after send — it renders the masked row
// the runner returns and clears the input.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { atom, watch } from "ilha";

import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
} from "./_lib/machines.ts";
import { deleteEnv, listEnv, listTargets, RunnerError, setEnv } from "./_lib/runner.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { EnvVarView, TargetSummary } from "./_lib/api.ts";
import { NeedsScope, Note, PageHeader, Row, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

interface Failure {
  status: number;
  code: string;
  message: string;
}

function targetLabel(target: TargetSummary): string {
  return target.kind === "production" ? "production" : target.sourceRef;
}

/** Human name for the target an env action addresses: production rows, a
 * known preview's ref, or the raw id a target-scoped grant typed in. Pure
 * so the confirm text and the row binding can share it (and tests pin it).
 */
export function targetDisplayName(targets: TargetSummary[], targetId: string | undefined): string {
  if (targetId === undefined || targetId === "") {
    return "production (project-level rows)";
  }
  const known = targets.find((target) => target.id === targetId);
  if (known === undefined) {
    return `preview ${targetId}`;
  }
  return known.kind === "production" ? "production (project-level rows)" : known.sourceRef;
}

function EnvPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void load();
    }
  });
  const targets = atom<TargetSummary[]>([]);
  const targetInput = atom("");
  // The target the visible rows were loaded with: every row action binds to
  // this, never to the live input, so switching the input after Load cannot
  // retarget a Delete onto another target's variable. `undefined` reads the
  // production rows; `null` means nothing loaded yet.
  const loadedTarget = atom<string | undefined | null>(null);
  // Same for the project: changing the id after Load must not retarget the
  // pending actions onto another project's variables.
  const loadedProject = atom<string | null>(null);
  const nameInput = atom("");
  const valueInput = atom("");
  const pendingName = atom("");
  const rows = atom<EnvVarView[]>([]);
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const failure = atom<Failure | null>(null);
  const working = atom(false);

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? { code: error.code, message: error.message, status: error.status }
        : { code: "error", message: String(error), status: 0 },
    );
  }

  const canMutate = hasScope("project:deploy");

  // The target the next row action addresses: the loaded one once rows
  // are on screen, the live input before the first Load.
  function effectiveProject(): string {
    return loadedProject() ?? projectInput().trim();
  }

  function effectiveTarget(): string | undefined {
    const loaded = loadedTarget();
    if (loaded !== null) {
      return loaded;
    }
    return targetInput() === "" ? undefined : targetInput();
  }

  async function load(): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set({ code: "input", message: "Enter a project id.", status: 0 });
      return;
    }
    const target = targetInput() === "" ? undefined : targetInput();
    working.set(true);
    failure.set(null);
    try {
      const vars = await listEnv(runnerUrl, id, target);
      // A grant scoped to one target cannot list targets (`project:read`
      // required): that must not block loading its own variables, which
      // only need the id it already holds.
      try {
        targets.set(await listTargets(runnerUrl, id));
      } catch {
        // Keep whatever the last successful load listed (possibly nothing):
        // the id input below still addresses the grant's own target.
      }
      rows.set(vars);
      loadedTarget.set(target);
      loadedProject.set(id);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  function reviewSet(): void {
    const name = nameInput().trim();
    if (name === "") {
      failure.set({ code: "input", message: "Enter a variable name.", status: 0 });
      return;
    }
    pendingName.set(name);
    const where = targetDisplayName(targets(), effectiveTarget());
    confirm.set(opsStarted("env.set", `Set ${name} on ${effectiveProject()} (${where})`));
  }

  function reviewDelete(name: string): void {
    pendingName.set(name);
    const where = targetDisplayName(targets(), effectiveTarget());
    confirm.set(opsStarted("env.delete", `Delete ${name} from ${effectiveProject()} (${where})`));
  }

  async function send(): Promise<void> {
    const id = effectiveProject();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending") {
      return;
    }
    try {
      const target = effectiveTarget();
      if (state.action === "env.delete") {
        await deleteEnv(runnerUrl, id, pendingName(), target);
      } else {
        await setEnv(runnerUrl, id, { name: pendingName(), value: valueInput() }, target);
      }
      // The typed value never renders again: clear it, then show the
      // masked rows the runner returns.
      valueInput.set("");
      confirm.set(opsSucceeded(state));
      rows.set(await listEnv(runnerUrl, id, effectiveTarget()));
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  const failureSnapshot = failure();
  const confirmState = confirm();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Environment variables" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Env vars</h2>
          <p class={cardDescription()}>
            Secrets stay masked — a secret row reads empty with its badge, never its value. Previews
            never inherit production values: pick a preview target to read and manage its own
            overrides (they start empty).
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="env-project">
              Project id
            </label>
            <input
              id="env-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <label class={label()} for="env-target">
              Target id (empty reads production rows; a preview id reads that preview's own
              overrides — pick from the loaded list or paste the id a target-scoped grant holds)
            </label>
            <input
              id="env-target"
              class={input()}
              type="text"
              placeholder="target id (empty = production)"
              autocomplete="off"
              spellcheck={false}
              value={targetInput()}
              oninput={(event) => targetInput.set((event.target as HTMLInputElement).value)}
              list="env-target-list"
            />
            <datalist id="env-target-list">
              {targets().map((target) => (
                <option key={target.id} value={target.id}>
                  {targetLabel(target)}
                </option>
              ))}
            </datalist>
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void load()}
              >
                {working() ? "Loading…" : "Load"}
              </button>
              <Subtle>
                {rows().length === 0 ? "No variables loaded." : `${rows().length} shown`}
              </Subtle>
            </Row>
            {failureSnapshot === null ? null : (
              <NeedsScope
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope="project:read"
              />
            )}
            {rows().length === 0 ? null : (
              <Subtle>
                Showing vars for{" "}
                {(loadedProject() ?? "") +
                  " / " +
                  targetDisplayName(targets(), loadedTarget() ?? undefined)}{" "}
                — row actions are bound to this project and target.
                {loadedTarget() !== null &&
                  (targetInput() === "" ? undefined : targetInput()) !== loadedTarget() &&
                  " Target changed — press Load to refresh."}
                {loadedProject() !== null &&
                  projectInput().trim() !== loadedProject() &&
                  " Project changed — press Load to refresh."}
              </Subtle>
            )}
            {rows().length === 0 ? null : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Name</th>
                      <th class={tableHead()}>Value</th>
                      <th class={tableHead()}>Delete</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {rows().map((row) => (
                      <tr key={row.name} class={tableRow()}>
                        <td class={tableCell()}>{row.name}</td>
                        <td class={tableCell()}>
                          {row.secret ? "•••••• (secret, masked)" : row.value}
                        </td>
                        <td class={tableCell()}>
                          {!canMutate ? null : (
                            <button
                              type="button"
                              class={button({ variant: "outline" })}
                              onclick={() => reviewDelete(row.name)}
                            >
                              Delete…
                            </button>
                          )}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            {!canMutate ? (
              <Note title="Missing scope">
                This grant has no `project:deploy` scope, so add, edit, and delete hide. Pair again
                with the deploy scope to change variables.
              </Note>
            ) : (
              <div class={stylex.attrs(styles.stack).class}>
                <label class={label()} for="env-name">
                  Variable name
                </label>
                <input
                  id="env-name"
                  class={input()}
                  type="text"
                  placeholder="API_KEY"
                  autocomplete="off"
                  spellcheck={false}
                  value={nameInput()}
                  oninput={(event) => nameInput.set((event.target as HTMLInputElement).value)}
                />
                <label class={label()} for="env-value">
                  New value (never shown again after send)
                </label>
                <input
                  id="env-value"
                  class={input()}
                  type="password"
                  placeholder="value"
                  autocomplete="off"
                  spellcheck={false}
                  value={valueInput()}
                  oninput={(event) => valueInput.set((event.target as HTMLInputElement).value)}
                />
                {confirmState._tag === "Idle" ? (
                  <Row>
                    <button type="button" class={button()} onclick={() => reviewSet()}>
                      Set variable…
                    </button>
                  </Row>
                ) : (
                  <div class={stylex.attrs(styles.stack).class}>
                    <Note title={confirmState._tag === "Failed" ? "Write failed" : "Confirm write"}>
                      {confirmState.summary}
                      {confirmState._tag === "Failed" ? ` — ${confirmState.error}` : ""}
                    </Note>
                    <Row>
                      {confirmState._tag === "Sending" ? (
                        <Subtle>Sending…</Subtle>
                      ) : confirmState._tag === "Done" ? (
                        <button
                          type="button"
                          class={button({ variant: "outline" })}
                          onclick={() => confirm.set(opsDismissed(confirmState))}
                        >
                          Done
                        </button>
                      ) : (
                        <button type="button" class={button()} onclick={() => void send()}>
                          {confirmState._tag === "Failed" ? "Retry" : "Confirm"}
                        </button>
                      )}
                      {confirmState._tag === "Done" ? null : (
                        <button
                          type="button"
                          class={button({ variant: "outline" })}
                          onclick={() => confirm.set(opsCancelled(confirmState))}
                        >
                          Cancel
                        </button>
                      )}
                    </Row>
                  </div>
                )}
              </div>
            )}
          </div>
        </div>
      </section>
    </div>
  );
}

export default function Env() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Env vars" description="Masked variables, guarded writes." />
        <Unpaired what="Env vars" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/env" />
      {active !== null ? null : (
        <PageHeader
          title="Env vars"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <EnvPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
