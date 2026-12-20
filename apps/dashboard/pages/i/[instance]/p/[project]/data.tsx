// Data hub: every D1 database, R2 bucket, KV namespace and Durable Object
// class bound in the selected target, with counts where the runner reports
// them. The target picker appears when the project has preview targets.

import { Link } from "@ilha/void";
import { button } from "coatx/button";
import { atom, watch } from "ilha";

import {
  DataNav,
  MonoText,
  Pad,
  Stack,
  TargetSelect,
  Toolbar,
  useDataTargets,
} from "../../../../_data/ui.tsx";
import { FailureNote, failureOf, type Failure } from "../../../../_shared/ui/feedback.tsx";
import {
  Blank,
  Muted,
  Panel,
  Rows,
  RowLink,
  Section,
  Truncate,
  LoadingRows,
} from "../../../../_shared/ui/ui.tsx";
import { projectHref, useConsoleRoute } from "../../../../_console/route.ts";
import { listBuckets, listDatabases, listDoClasses, listTables } from "../../../../_data/client.ts";
import { listKvNamespaces, type KvNamespace } from "../../../../_data/api-data.ts";

interface D1Detail {
  tables: number;
  rows: number;
}

interface ResourceErrors {
  d1: Failure | null;
  r2: Failure | null;
  kv: Failure | null;
  do: Failure | null;
}

const NO_ERRORS: ResourceErrors = { d1: null, r2: null, kv: null, do: null };

function formatCount(n: number, singular: string, plural: string): string {
  return `${n} ${n === 1 ? singular : plural}`;
}

export default function DataHubPage() {
  const { instanceId, projectRef, runnerUrl } = useConsoleRoute();
  const d1 = atom<string[]>([]);
  const r2 = atom<string[]>([]);
  const doClasses = atom<string[]>([]);
  const kv = atom<KvNamespace[]>([]);
  const d1Details = atom<Record<string, D1Detail>>({});
  const errors = atom<ResourceErrors>(NO_ERRORS);
  const loading = atom(true);
  const { targets, targetId, choose } = useDataTargets(runnerUrl, projectRef, (next) => {
    void loadAll(next);
  });

  watch.once(() => {
    void loadAll("");
  });

  async function loadAll(target: string): Promise<void> {
    loading.set(true);
    errors.set(NO_ERRORS);
    const targetIdValue = target === "" ? undefined : target;
    const [d1Result, r2Result, kvResult, doResult] = await Promise.allSettled([
      listDatabases(runnerUrl, projectRef, targetIdValue),
      listBuckets(runnerUrl, projectRef, targetIdValue),
      listKvNamespaces(runnerUrl, projectRef, targetIdValue),
      listDoClasses(runnerUrl, projectRef, targetIdValue),
    ]);
    const nextErrors: ResourceErrors = { ...NO_ERRORS };
    if (d1Result.status === "fulfilled") {
      const names = d1Result.value.databases;
      d1.set(names);
      const details: Record<string, D1Detail> = {};
      const tablePages = await Promise.allSettled(
        names.map(async (database) => ({
          database,
          page: await listTables(runnerUrl, projectRef, database, targetIdValue),
        })),
      );
      for (const entry of tablePages) {
        if (entry.status === "fulfilled") {
          details[entry.value.database] = {
            tables: entry.value.page.tables.length,
            rows: entry.value.page.tables.reduce((sum, table) => sum + table.rowCount, 0),
          };
        }
      }
      d1Details.set(details);
    } else {
      d1.set([]);
      d1Details.set({});
      nextErrors.d1 = failureOf(d1Result.reason);
    }
    if (r2Result.status === "fulfilled") {
      r2.set(r2Result.value.buckets);
    } else {
      r2.set([]);
      nextErrors.r2 = failureOf(r2Result.reason);
    }
    if (kvResult.status === "fulfilled") {
      kv.set(kvResult.value);
    } else {
      kv.set([]);
      nextErrors.kv = failureOf(kvResult.reason);
    }
    if (doResult.status === "fulfilled") {
      doClasses.set(doResult.value.classes);
    } else {
      doClasses.set([]);
      nextErrors.do = failureOf(doResult.reason);
    }
    errors.set(nextErrors);
    loading.set(false);
  }

  const err = errors();
  const details = d1Details();
  return (
    <Stack>
      <DataNav instanceId={instanceId} projectRef={projectRef} active="overview" />
      <Toolbar>
        <TargetSelect targets={targets()} value={targetId()} onChange={choose} />
        <Muted>{targetId() === "" ? "Production storage" : "Preview storage"}</Muted>
      </Toolbar>
      <Section
        title="D1 databases"
        aside={<Muted>{formatCount(d1().length, "database", "databases")}</Muted>}
      >
        <Panel>
          {loading() && d1().length === 0 ? (
            <Pad>
              <LoadingRows count={1} />
            </Pad>
          ) : err.d1 !== null ? (
            <Pad>
              <FailureNote error={err.d1} scope="project:data:read" />
            </Pad>
          ) : d1().length === 0 ? (
            <Pad>
              <Blank text="No D1 databases are bound in this target." cli="void deploy" />
            </Pad>
          ) : (
            <Rows>
              {d1().map((name) => {
                const detail = details[name];
                return (
                  <RowLink
                    key={`hub:d1:${name}`}
                    href={projectHref(instanceId, projectRef, "data/d1")}
                    columns="minmax(0,1fr) auto"
                  >
                    <Truncate>
                      <MonoText>{name}</MonoText>
                    </Truncate>
                    <Muted>
                      {detail === undefined
                        ? "Open to browse"
                        : `${formatCount(detail.tables, "table", "tables")} · ${formatCount(detail.rows, "row", "rows")}`}
                    </Muted>
                  </RowLink>
                );
              })}
            </Rows>
          )}
        </Panel>
      </Section>
      <Section
        title="R2 buckets"
        aside={<Muted>{formatCount(r2().length, "bucket", "buckets")}</Muted>}
      >
        <Panel>
          {loading() && r2().length === 0 ? (
            <Pad>
              <LoadingRows count={1} />
            </Pad>
          ) : err.r2 !== null ? (
            <Pad>
              <FailureNote error={err.r2} scope="project:data:read" />
            </Pad>
          ) : r2().length === 0 ? (
            <Pad>
              <Blank text="No R2 buckets are bound in this target." cli="void deploy" />
            </Pad>
          ) : (
            <Rows>
              {r2().map((name) => (
                <RowLink
                  key={`hub:r2:${name}`}
                  href={projectHref(instanceId, projectRef, "data/r2")}
                  columns="minmax(0,1fr) auto"
                >
                  <Truncate>
                    <MonoText>{name}</MonoText>
                  </Truncate>
                  <Muted>Open to browse</Muted>
                </RowLink>
              ))}
            </Rows>
          )}
        </Panel>
      </Section>
      <Section
        title="KV namespaces"
        aside={<Muted>{formatCount(kv().length, "namespace", "namespaces")}</Muted>}
      >
        <Panel>
          {loading() && kv().length === 0 ? (
            <Pad>
              <LoadingRows count={1} />
            </Pad>
          ) : err.kv !== null ? (
            <Pad>
              <FailureNote error={err.kv} scope="project:data:read" />
            </Pad>
          ) : kv().length === 0 ? (
            <Pad>
              <Blank text="No KV namespaces are bound in this target." cli="void deploy" />
            </Pad>
          ) : (
            <Rows>
              {kv().map((namespace) => (
                <RowLink
                  key={`hub:kv:${namespace.binding}`}
                  href={projectHref(instanceId, projectRef, "data/kv")}
                  columns="minmax(0,1fr) auto"
                >
                  <Truncate>
                    <MonoText>{namespace.binding}</MonoText>
                  </Truncate>
                  <Muted title={namespace.namespaceId}>{namespace.namespaceId}</Muted>
                </RowLink>
              ))}
            </Rows>
          )}
        </Panel>
      </Section>
      <Section
        title="Durable Objects"
        aside={<Muted>{formatCount(doClasses().length, "class", "classes")}</Muted>}
      >
        <Panel>
          {loading() && doClasses().length === 0 ? (
            <Pad>
              <LoadingRows count={1} />
            </Pad>
          ) : err.do !== null ? (
            <Pad>
              <FailureNote error={err.do} scope="project:data:read" />
            </Pad>
          ) : doClasses().length === 0 ? (
            <Pad>
              <Blank text="No Durable Object classes are bound in this target." cli="void deploy" />
            </Pad>
          ) : (
            <Rows>
              {doClasses().map((name) => (
                <RowLink
                  key={`hub:do:${name}`}
                  href={projectHref(instanceId, projectRef, "data/do")}
                  columns="minmax(0,1fr) auto"
                >
                  <Truncate>
                    <MonoText>{name}</MonoText>
                  </Truncate>
                  <Muted>Inspect instances</Muted>
                </RowLink>
              ))}
            </Rows>
          )}
        </Panel>
      </Section>
      <Link
        href={projectHref(instanceId, projectRef)}
        class={button({ variant: "ghost", size: "sm" })}
      >
        Back to overview
      </Link>
    </Stack>
  );
}
