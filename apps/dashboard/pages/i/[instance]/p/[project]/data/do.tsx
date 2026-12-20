// Durable Objects: bound class list plus read-only instance inspection
// (handler-owned `?read=1` previews, capped before probing). No mutations.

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
  DataNav,
  MonoText,
  PaneButton,
  PaneList,
  Pad,
  PreBlock,
  Stack,
  TargetSelect,
  Toolbar,
  TwoPane,
  useDataTargets,
} from "../../../../../_data/ui.tsx";
import { FailureNote, failureOf, type Failure } from "../../../../../_shared/ui/feedback.tsx";
import { Blank, Muted, Panel, Section, LoadingRows, Note } from "../../../../../_shared/ui/ui.tsx";
import { useConsoleRoute } from "../../../../../_console/route.ts";
import { inspectDoClass, listDoClasses } from "../../../../../_data/client.ts";
import type { DoInspect } from "../../../../../_shared/runner/api.ts";

export default function DurableObjectsPage() {
  const { instanceId, projectRef, runnerUrl } = useConsoleRoute();
  const classes = atom<string[]>([]);
  const selected = atom("");
  const inspection = atom<DoInspect | null>(null);
  const failure = atom<Failure | null>(null);
  const loading = atom(true);
  const inspecting = atom(false);
  const { targets, targetId, choose } = useDataTargets(runnerUrl, projectRef, (next) => {
    void loadClasses(next);
  });

  watch.once(() => {
    void loadClasses("");
  });

  async function loadClasses(target: string): Promise<void> {
    loading.set(true);
    failure.set(null);
    inspection.set(null);
    selected.set("");
    const targetIdValue = target === "" ? undefined : target;
    try {
      const next = await listDoClasses(runnerUrl, projectRef, targetIdValue);
      classes.set(next.classes);
      if (next.classes.length > 0) {
        selected.set(next.classes[0] ?? "");
        await inspect(next.classes[0] ?? "", targetIdValue);
      }
    } catch (error) {
      classes.set([]);
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function inspect(name: string, targetOverride?: string): Promise<void> {
    if (name === "") {
      return;
    }
    const target = targetOverride ?? targetId();
    const targetIdValue = target === "" ? undefined : target;
    inspecting.set(true);
    failure.set(null);
    try {
      inspection.set(await inspectDoClass(runnerUrl, projectRef, name, targetIdValue));
    } catch (error) {
      inspection.set(null);
      failure.set(failureOf(error));
    } finally {
      inspecting.set(false);
    }
  }

  const current = inspection();
  const failureSnapshot = failure();
  return (
    <Stack>
      <DataNav instanceId={instanceId} projectRef={projectRef} active="do" />
      <Toolbar>
        <TargetSelect targets={targets()} value={targetId()} onChange={choose} />
      </Toolbar>
      <TwoPane
        sidebar={
          <Section title="Classes" aside={<Muted>{classes().length}</Muted>}>
            <Panel>
              {loading() && classes().length === 0 ? (
                <Pad>
                  <LoadingRows count={1} />
                </Pad>
              ) : failureSnapshot !== null && classes().length === 0 ? (
                <Pad>
                  <FailureNote error={failureSnapshot} scope="project:data:read" />
                </Pad>
              ) : classes().length === 0 ? (
                <Pad>
                  <Blank
                    text="No Durable Object classes are bound in this target."
                    cli="void deploy"
                  />
                </Pad>
              ) : (
                <PaneList>
                  {classes().map((name) => (
                    <PaneButton
                      key={`do-class:${name}`}
                      selected={selected() === name}
                      title={name}
                      onClick={() => {
                        selected.set(name);
                        void inspect(name);
                      }}
                    >
                      <MonoText wrap>{name}</MonoText>
                    </PaneButton>
                  ))}
                </PaneList>
              )}
            </Panel>
          </Section>
        }
      >
        <Section
          title={selected() === "" ? "Inspect" : selected()}
          aside={inspecting() ? <Muted>Loading…</Muted> : undefined}
        >
          <Panel>
            {failureSnapshot !== null && classes().length > 0 ? (
              <Pad>
                <FailureNote error={failureSnapshot} scope="project:data:read" />
              </Pad>
            ) : inspecting() && current === null ? (
              <Pad>
                <LoadingRows count={2} />
              </Pad>
            ) : current === null ? (
              <Pad>
                <Muted>Select a class to inspect its instances.</Muted>
              </Pad>
            ) : (
              <Stack>
                {current.truncated ? (
                  <Pad>
                    <Note tone="warning" title="Inspection truncated">
                      Probing stopped at the instance cap. This list is not complete.
                    </Note>
                  </Pad>
                ) : null}
                {current.instances.length === 0 ? (
                  <Pad>
                    <Blank text="No instances for this class in the current target." />
                  </Pad>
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
                          <tr
                            key={`do-instance:${instance.id}:${instance.scope}`}
                            class={tableRow()}
                          >
                            <td class={tableCell()}>
                              <MonoText wrap>{instance.id}</MonoText>
                            </td>
                            <td class={tableCell()}>{instance.scope}</td>
                            <td class={tableCell()}>
                              {instance.preview === null || instance.preview === undefined ? (
                                <Muted>No handler preview</Muted>
                              ) : (
                                <PreBlock
                                  text={instance.preview}
                                  label={`Preview ${instance.id}`}
                                />
                              )}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </Stack>
            )}
          </Panel>
        </Section>
      </TwoPane>
    </Stack>
  );
}
