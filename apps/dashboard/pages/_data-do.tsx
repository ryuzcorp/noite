// Durable Object data view: class browser with read-only instance
// inspection. Reads need `project:data:read`; there is no mutation surface
// — inspection is handler-owned `?read=1` previews, capped before probing.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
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

import { inspectDoClass, listDoClasses, RunnerError } from "./_lib/runner.ts";
import { hasScope } from "./_lib/session.ts";
import type { DoInspect } from "./_lib/api.ts";
import { DataDenied, Note, Row, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  preview: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    whiteSpace: "pre-wrap",
    wordBreak: "break-word",
  },
});

interface Failure {
  code: string;
  message: string;
  status: number;
  scope: string;
  /** Only transport failures carry this; local failures leave it unset. */
  retryAfterMs?: number | null;
}

export function DoPanel({
  runnerUrl,
  projectId,
  targetId,
}: {
  runnerUrl: string;
  projectId: string;
  targetId?: string;
}) {
  const classes = atom<string[]>([]);
  const className = atom("");
  const inspection = atom<DoInspect | null>(null);
  const failure = atom<Failure | null>(null);
  const working = atom(false);
  // Set on the first successful list: an empty target then renders an
  // explicit empty state instead of the pristine Load button again.
  const loaded = atom(false);
  watch.once(() => {
    void loadClasses();
  });

  const canRead = hasScope("project:data:read");

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? {
            code: error.code,
            message: error.message,
            scope: "project:data:read",
            status: error.status,
            retryAfterMs: error.retryAfterMs,
          }
        : {
            code: "error",
            message: String(error),
            scope: "project:data:read",
            status: 0,
            retryAfterMs: null,
          },
    );
  }

  async function loadClasses(): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      const next = await listDoClasses(runnerUrl, projectId, targetId);
      classes.set(next.classes);
      loaded.set(true);
      if (next.classes.length === 1 && className() === "") {
        className.set(next.classes[0] ?? "");
        await inspect();
      }
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function inspect(): Promise<void> {
    const name = className().trim();
    if (name === "") {
      failure.set({
        code: "input",
        message: "Pick a class.",
        scope: "project:data:read",
        status: 0,
      });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      inspection.set(await inspectDoClass(runnerUrl, projectId, name, targetId));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  const failureSnapshot = failure();
  const current = inspection();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Durable Object classes" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Durable Objects</h2>
          <p class={cardDescription()}>
            Read-only inspection — the preview is the app's own handler output, never a storage
            write path.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {!loaded() ? (
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working() || !canRead}
                  onclick={() => void loadClasses()}
                >
                  {working() ? "Loading…" : "Load classes"}
                </button>
                {!canRead ? <Subtle>This grant has no `project:data:read` scope.</Subtle> : null}
              </Row>
            ) : classes().length === 0 ? (
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void loadClasses()}
                >
                  {working() ? "Loading…" : "Reload classes"}
                </button>
                <Subtle>No Durable Object classes in this target's storage yet.</Subtle>
              </Row>
            ) : (
              <div>
                <label class={label()} for="do-class">
                  Class
                </label>
                <select
                  id="do-class"
                  class={nativeSelect()}
                  value={className()}
                  onchange={(event) => {
                    className.set((event.target as HTMLSelectElement).value);
                    void inspect();
                  }}
                >
                  {classes().map((name) => (
                    <option key={name} value={name}>
                      {name}
                    </option>
                  ))}
                </select>
              </div>
            )}
            {failureSnapshot === null ? null : (
              <DataDenied
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope={failureSnapshot.scope}
                retryAfterMs={failureSnapshot.retryAfterMs}
              />
            )}
            {current === null ? null : (
              <div class={stylex.attrs(styles.stack).class}>
                {current.truncated ? (
                  <Note title="Inspection truncated">
                    Probing stopped at the instance cap — this list is not complete.
                  </Note>
                ) : null}
                {current.instances.length === 0 ? (
                  <Subtle>No instances.</Subtle>
                ) : (
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          <th class={tableHead()}>Instance</th>
                          <th class={tableHead()}>Scope</th>
                          <th class={tableHead()}>Preview</th>
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {current.instances.map((instance) => (
                          <tr key={instance.id} class={tableRow()}>
                            <td class={tableCell()}>{instance.id}</td>
                            <td class={tableCell()}>{instance.scope}</td>
                            <td class={tableCell()}>
                              {instance.preview === null || instance.preview === undefined ? (
                                <Subtle>No handler preview.</Subtle>
                              ) : (
                                <p class={stylex.attrs(styles.preview).class}>{instance.preview}</p>
                              )}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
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
