// Tokens: GitHub Actions OIDC trust policies (`/api/v1/oidc-trust`) with a
// copyable workflow example, and links to each project's per-project deploy
// tokens (which live on the project Settings tab).

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  CodeBlock,
  ensureConsole,
  FormField,
  FormGrid,
  MonoInput,
  PanelPad,
  PlainInput,
  ScopeCheckList,
  ScopeChips,
  useProjects,
} from "../../_instance/ui.tsx";
import { ConfirmDialog } from "../../_shared/ui/feedback.tsx";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import {
  Blank,
  Mono,
  Muted,
  Panel,
  RowLink,
  Rows,
  Section,
  TableActionsHead,
  Truncate,
  LoadingRows,
  NeedsScope,
  Note,
  PageHeader,
  Row,
  Unpaired,
} from "../../_shared/ui/ui.tsx";
import {
  addOidcTrust,
  addWorkloadTrust,
  deleteOidcTrust,
  deleteWorkloadTrust,
  listOidcTrust,
  listWorkloadTrust,
  type OidcTrustPolicy,
  type WorkloadTrustPolicy,
} from "../../_instance/client.ts";
import { readConsoleState, type InstanceSummary } from "../../_console/console.ts";
import { absoluteTime, timeAgo } from "../../_shared/runner/format.ts";
import { projectHref, useConsoleRoute } from "../../_console/route.ts";
import { SCOPES } from "../../_identity/scopes.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  form: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  monoSmall: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  monoCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.15rem",
    minWidth: 0,
  },
  repoText: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  actions: {
    display: "flex",
    justifyContent: "flex-end",
  },
  select: {
    width: "100%",
  },
  linkCell: {
    fontSize: "0.8125rem",
    color: colors.primary,
    whiteSpace: "nowrap",
  },
});

function errorText(error: unknown): string {
  if (error instanceof Error) {
    const maybe = error as Error & { code?: unknown };
    if (typeof maybe.code === "string") {
      return `${maybe.code}: ${error.message}`;
    }
    return error.message;
  }
  return String(error);
}

function resourceText(policy: OidcTrustPolicy): string {
  if (policy.type === "project" && policy.project_id) {
    return `project ${policy.project_id}`;
  }
  if (policy.type === "target" && policy.project_id && policy.target_id) {
    return `target ${policy.project_id} / ${policy.target_id}`;
  }
  return policy.type;
}

function patternLines(policy: OidcTrustPolicy): string[] {
  const lines: string[] = [];
  if (policy.ref_pattern) {
    lines.push(`ref ${policy.ref_pattern}`);
  }
  if (policy.environment_pattern) {
    lines.push(`env ${policy.environment_pattern}`);
  }
  if (policy.job_workflow_ref_pattern) {
    lines.push(`workflow ${policy.job_workflow_ref_pattern}`);
  }
  return lines;
}

function workflowExample(apiOrigin: string): string {
  return `permissions:
  id-token: write
  contents: read

steps:
  - uses: actions/checkout@v4
  - name: deploy
    run: |
      id_token="$(curl -fsS -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \\
        "\${ACTIONS_ID_TOKEN_REQUEST_URL}&audience=${apiOrigin}" | jq -r .value)"
      grant="$(curl -fsS "${apiOrigin}/oauth/token" \\
        --data-urlencode "grant_type=urn:ietf:params:oauth:grant-type:token-exchange" \\
        --data-urlencode "subject_token_type=urn:ietf:params:oauth:token-type:id_token" \\
        --data-urlencode "subject_token=$id_token" | jq -r .access_token)"
      VOID_TOKEN="$grant" void deploy --platform void --project app`;
}

function TokensBody({
  instance,
  instanceId,
  runnerUrl,
}: {
  instance: InstanceSummary;
  instanceId: string;
  runnerUrl: string;
}) {
  const canAdmin = instance.scopes.includes("instance:admin");
  const policies = atom<OidcTrustPolicy[] | null>(null);
  const loading = atom(true);
  const loadError = atom<unknown | null>(null);
  const notice = atom<string | null>(null);
  const formError = atom<string | null>(null);
  const actionError = atom<string | null>(null);
  const working = atom(false);
  const confirmRemove = atom<OidcTrustPolicy | null>(null);

  const repository = atom("");
  const resourceKind = atom<"project" | "target">("project");
  const projectId = atom("");
  const targetId = atom("");
  const labelInput = atom("");
  const refPattern = atom("");
  const environmentPattern = atom("");
  const workflowPattern = atom("");
  const scopes = atom<readonly string[]>(["project:read"]);

  const workloadPolicies = atom<WorkloadTrustPolicy[] | null>(null);
  const workloadLoading = atom(true);
  const workloadError = atom<unknown | null>(null);
  const workloadNotice = atom<string | null>(null);
  const workloadFormError = atom<string | null>(null);
  const workloadActionError = atom<string | null>(null);
  const workloadWorking = atom(false);
  const workloadConfirmRemove = atom<WorkloadTrustPolicy | null>(null);
  const workloadProjectId = atom("");
  const workloadScopes = atom<readonly string[]>(["project:deploy"]);

  const { projects, loading: projectsLoading, error: projectsError } = useProjects(runnerUrl);

  async function loadPolicies(): Promise<void> {
    if (!canAdmin) {
      loading.set(false);
      workloadLoading.set(false);
      return;
    }
    loading.set(true);
    loadError.set(null);
    workloadLoading.set(true);
    workloadError.set(null);
    try {
      policies.set(await listOidcTrust(runnerUrl));
    } catch (error) {
      loadError.set(error);
    } finally {
      loading.set(false);
    }
    try {
      workloadPolicies.set(await listWorkloadTrust(runnerUrl));
    } catch (error) {
      workloadError.set(error);
    } finally {
      workloadLoading.set(false);
    }
  }

  watch.once(() => {
    void loadPolicies();
  });

  async function addPolicy(): Promise<void> {
    formError.set(null);
    notice.set(null);
    actionError.set(null);
    const repo = repository().trim();
    if (repo === "") {
      formError.set("Enter the repository as owner/repo.");
      return;
    }
    const pickedScopes = [...scopes()];
    if (pickedScopes.length === 0) {
      formError.set("Pick at least one scope.");
      return;
    }
    const project = projectId().trim();
    const target = targetId().trim();
    if (resourceKind() === "project" && project === "") {
      formError.set("Enter the project id.");
      return;
    }
    if (resourceKind() === "target" && (project === "" || target === "")) {
      formError.set("Enter the project id and target id.");
      return;
    }
    const ref = refPattern().trim();
    const workflow = workflowPattern().trim();
    if (ref === "" && workflow === "") {
      formError.set("Set a ref pattern or a job workflow ref pattern.");
      return;
    }
    working.set(true);
    try {
      await addOidcTrust(runnerUrl, {
        repository: repo,
        scopes: pickedScopes,
        type: resourceKind(),
        ...(project === "" ? {} : { project_id: project }),
        ...(resourceKind() === "target" && target !== "" ? { target_id: target } : {}),
        ...(labelInput().trim() === "" ? {} : { label: labelInput().trim() }),
        ...(ref === "" ? {} : { ref_pattern: ref }),
        ...(environmentPattern().trim() === ""
          ? {}
          : { environment_pattern: environmentPattern().trim() }),
        ...(workflow === "" ? {} : { job_workflow_ref_pattern: workflow }),
      });
      notice.set("Trust policy added.");
      repository.set("");
      labelInput.set("");
      refPattern.set("");
      environmentPattern.set("");
      workflowPattern.set("");
      policies.set(await listOidcTrust(runnerUrl));
    } catch (error) {
      formError.set(errorText(error));
    } finally {
      working.set(false);
    }
  }

  async function removePolicy(): Promise<void> {
    const target = confirmRemove();
    if (target === null) {
      return;
    }
    working.set(true);
    actionError.set(null);
    notice.set(null);
    try {
      await deleteOidcTrust(runnerUrl, target.id);
      notice.set("Trust policy removed.");
      policies.set(await listOidcTrust(runnerUrl));
    } catch (error) {
      actionError.set(errorText(error));
    } finally {
      confirmRemove.set(null);
      working.set(false);
    }
  }

  async function addWorkloadPolicy(): Promise<void> {
    workloadFormError.set(null);
    workloadNotice.set(null);
    workloadActionError.set(null);
    const project = workloadProjectId().trim();
    if (project === "") {
      workloadFormError.set("Enter the project id.");
      return;
    }
    const picked = [...workloadScopes()];
    if (picked.length === 0) {
      workloadFormError.set("Pick at least one scope.");
      return;
    }
    workloadWorking.set(true);
    try {
      await addWorkloadTrust(runnerUrl, { project_id: project, scopes: picked });
      workloadNotice.set("Workload policy saved.");
      workloadProjectId.set("");
      workloadPolicies.set(await listWorkloadTrust(runnerUrl));
    } catch (error) {
      workloadFormError.set(errorText(error));
    } finally {
      workloadWorking.set(false);
    }
  }

  async function removeWorkloadPolicy(): Promise<void> {
    const target = workloadConfirmRemove();
    if (target === null) {
      return;
    }
    workloadWorking.set(true);
    workloadActionError.set(null);
    workloadNotice.set(null);
    try {
      await deleteWorkloadTrust(runnerUrl, target.id);
      workloadNotice.set("Workload policy removed.");
      workloadPolicies.set(await listWorkloadTrust(runnerUrl));
    } catch (error) {
      workloadActionError.set(errorText(error));
    } finally {
      workloadConfirmRemove.set(null);
      workloadWorking.set(false);
    }
  }

  if (!canAdmin) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader
          title="Noite ID · Instance trust"
          description="OIDC trust policies and deploy tokens."
        />
        <NeedsScope
          status={403}
          code="forbidden"
          message="OIDC trust policies require the instance:admin scope."
          scope="instance:admin"
        />
      </div>
    );
  }

  const policyRows = policies();
  const workloadRows = workloadPolicies();
  const scopeOptions = SCOPES.filter((option) => option.scope.startsWith("project:"));
  const pending = confirmRemove();
  const workloadPending = workloadConfirmRemove();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Noite ID · Instance trust"
        description={`OIDC trust policies for GitHub Actions on ${instance.displayName}.`}
        actions={
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            onclick={() => void loadPolicies()}
            disabled={loading()}
          >
            {loading() ? "Refreshing…" : "Refresh"}
          </button>
        }
      />

      <FailureNote error={loadError()} scope="instance:admin" />
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}
      {actionError() === null ? null : (
        <Note tone="destructive" title="Cannot remove trust policy">
          {actionError()}
        </Note>
      )}
      {workloadNotice() === null ? null : (
        <Note tone="success" title="Done">
          {workloadNotice()}
        </Note>
      )}
      {workloadActionError() === null ? null : (
        <Note tone="destructive" title="Cannot remove workload policy">
          {workloadActionError()}
        </Note>
      )}

      <Section
        title="OIDC trust policies"
        aside={<span>{policyRows === null ? "loading" : `${policyRows.length} total`}</span>}
      >
        {loading() && policyRows === null ? (
          <LoadingRows count={3} />
        ) : policyRows === null || policyRows.length === 0 ? (
          <Panel>
            <Blank text="No trust policies yet." cli="noite-runner admin oidc-trust add" />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Repository</th>
                    <th class={tableHead()}>Resource</th>
                    <th class={tableHead()}>Scopes</th>
                    <th class={tableHead()}>Patterns</th>
                    <th class={tableHead()}>Created</th>
                    <TableActionsHead />
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {policyRows.map((policy) => (
                    <tr key={policy.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.monoCell).class}>
                          <span class={stylex.attrs(styles.repoText).class}>
                            {policy.repository}
                          </span>
                          {policy.label === "" ? null : (
                            <Truncate title={policy.label}>{policy.label}</Truncate>
                          )}
                          <span class={stylex.attrs(styles.monoSmall).class}>{policy.id}</span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <Muted>{resourceText(policy)}</Muted>
                      </td>
                      <td class={tableCell()}>
                        <ScopeChips scopes={policy.scopes} />
                      </td>
                      <td class={tableCell()}>
                        {patternLines(policy).length === 0 ? (
                          <Muted>none</Muted>
                        ) : (
                          <div class={stylex.attrs(styles.monoCell).class}>
                            {patternLines(policy).map((line) => (
                              <span key={line} class={stylex.attrs(styles.monoSmall).class}>
                                {line}
                              </span>
                            ))}
                          </div>
                        )}
                      </td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(policy.created_at)}>
                          {timeAgo(policy.created_at)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={working()}
                          onclick={() => confirmRemove.set(policy)}
                        >
                          Delete
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>

      <Section title="Add trust policy">
        <Panel>
          <PanelPad>
            <div class={stylex.attrs(styles.form).class}>
              <FormGrid>
                <FormField id="trust-repository" labelText="Repository (owner/repo)">
                  <MonoInput
                    id="trust-repository"
                    value={repository()}
                    placeholder="ryuzcorp/noite"
                    onInput={(value) => repository.set(value)}
                  />
                </FormField>
                <FormField id="trust-resource" labelText="Resource">
                  <select
                    id="trust-resource"
                    class={`${input()} ${stylex.attrs(styles.select).class}`}
                    value={resourceKind()}
                    onchange={(event) =>
                      resourceKind.set(
                        (event.target as HTMLSelectElement).value as "project" | "target",
                      )
                    }
                  >
                    <option value="project">project</option>
                    <option value="target">target</option>
                  </select>
                </FormField>
                <FormField id="trust-project" labelText="Project id">
                  <MonoInput
                    id="trust-project"
                    value={projectId()}
                    placeholder="app"
                    onInput={(value) => projectId.set(value)}
                  />
                </FormField>
                {resourceKind() === "target" ? (
                  <FormField id="trust-target" labelText="Target id">
                    <MonoInput
                      id="trust-target"
                      value={targetId()}
                      placeholder="target id"
                      onInput={(value) => targetId.set(value)}
                    />
                  </FormField>
                ) : null}
                <FormField id="trust-label" labelText="Label (optional)">
                  <PlainInput
                    id="trust-label"
                    value={labelInput()}
                    placeholder="ci deploy"
                    onInput={(value) => labelInput.set(value)}
                  />
                </FormField>
                <FormField id="trust-ref" labelText="Ref pattern">
                  <MonoInput
                    id="trust-ref"
                    value={refPattern()}
                    placeholder="refs/heads/main"
                    onInput={(value) => refPattern.set(value)}
                  />
                </FormField>
                <FormField id="trust-workflow" labelText="Job workflow ref pattern">
                  <MonoInput
                    id="trust-workflow"
                    value={workflowPattern()}
                    placeholder="ryuzcorp/noite/.github/workflows/ci.yml@refs/heads/main"
                    onInput={(value) => workflowPattern.set(value)}
                  />
                </FormField>
                <FormField id="trust-environment" labelText="Environment pattern (optional)">
                  <MonoInput
                    id="trust-environment"
                    value={environmentPattern()}
                    placeholder="production"
                    onInput={(value) => environmentPattern.set(value)}
                  />
                </FormField>
              </FormGrid>
              <ScopeCheckList
                options={scopeOptions}
                lockedScopes={[]}
                picked={scopes()}
                onToggle={(scope, on) => {
                  const next = scopes().filter((item) => item !== scope);
                  scopes.set(on ? [...next, scope] : next);
                }}
              />
              <Muted>
                At least one of ref pattern or job workflow ref pattern is required. A policy can
                only grant scopes the creating admin holds.
              </Muted>
              {formError() === null ? null : (
                <Note tone="destructive" title="Cannot add trust policy">
                  {formError()}
                </Note>
              )}
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working()}
                  onclick={() => void addPolicy()}
                >
                  {working() ? "Saving…" : "Add trust policy"}
                </button>
              </Row>
            </div>
          </PanelPad>
        </Panel>
      </Section>

      <Section
        title="Workload trust policies"
        aside={<span>{workloadRows === null ? "loading" : `${workloadRows.length} total`}</span>}
      >
        {workloadLoading() && workloadRows === null ? (
          <LoadingRows count={2} />
        ) : workloadRows === null || workloadRows.length === 0 ? (
          <Panel>
            <Blank
              text="No workload policies yet. Workers exchange nothing until an operator registers their project."
              cli="POST /api/v1/workload-trust"
            />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Project</th>
                    <th class={tableHead()}>Scopes</th>
                    <th class={tableHead()}>Created</th>
                    <TableActionsHead />
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {workloadRows.map((policy) => (
                    <tr key={policy.id} class={tableRow()}>
                      <td class={tableCell()}>
                        <div class={stylex.attrs(styles.monoCell).class}>
                          <span class={stylex.attrs(styles.monoSmall).class}>
                            {policy.project_id}
                          </span>
                          <span class={stylex.attrs(styles.monoSmall).class}>{policy.id}</span>
                        </div>
                      </td>
                      <td class={tableCell()}>
                        <ScopeChips scopes={policy.scopes} />
                      </td>
                      <td class={tableCell()}>
                        <Muted title={absoluteTime(policy.created_at)}>
                          {timeAgo(policy.created_at)}
                        </Muted>
                      </td>
                      <td class={`${tableCell()} ${stylex.attrs(styles.actions).class}`}>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={workloadWorking()}
                          onclick={() => workloadConfirmRemove.set(policy)}
                        >
                          Delete
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>

      <Section title="Add workload policy">
        <Panel>
          <PanelPad>
            <div class={stylex.attrs(styles.form).class}>
              <FormGrid>
                <FormField id="workload-project" labelText="Project id">
                  <MonoInput
                    id="workload-project"
                    value={workloadProjectId()}
                    placeholder="app"
                    onInput={(value) => workloadProjectId.set(value)}
                  />
                </FormField>
              </FormGrid>
              <ScopeCheckList
                options={scopeOptions}
                lockedScopes={[]}
                picked={workloadScopes()}
                onToggle={(scope, on) => {
                  const next = workloadScopes().filter((item) => item !== scope);
                  workloadScopes.set(on ? [...next, scope] : next);
                }}
              />
              <Muted>
                One policy per project; saving again replaces the scopes. A policy can only grant
                scopes the creating admin holds.
              </Muted>
              {workloadFormError() === null ? null : (
                <Note tone="destructive" title="Cannot save workload policy">
                  {workloadFormError()}
                </Note>
              )}
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={workloadWorking()}
                  onclick={() => void addWorkloadPolicy()}
                >
                  {workloadWorking() ? "Saving…" : "Save workload policy"}
                </button>
              </Row>
            </div>
          </PanelPad>
        </Panel>
      </Section>

      <Section title="GitHub Actions example">
        <Panel>
          <PanelPad>
            <Muted>
              Exchange a GitHub-issued ID token for a short-lived grant on{" "}
              <Mono>{instance.apiOrigin}</Mono>.
            </Muted>
            <CodeBlock label="GitHub Actions workflow" text={workflowExample(instance.apiOrigin)} />
          </PanelPad>
        </Panel>
      </Section>

      <Section title="Project deploy tokens">
        <FailureNote error={projectsError()} scope="project:read" />
        <Panel>
          {projectsLoading() ? (
            <PanelPad>
              <LoadingRows count={2} />
            </PanelPad>
          ) : projects().length === 0 ? (
            <Blank text="No projects yet." cli="void connect <instance>" />
          ) : (
            <Rows>
              {projects().map((project) => (
                <RowLink
                  key={project.id}
                  href={projectHref(instanceId, project.id, "settings")}
                  columns="minmax(0,1fr) auto"
                >
                  <span class={stylex.attrs(styles.monoCell).class}>
                    <span>{project.name.trim() === "" ? project.slug : project.name}</span>
                    <span class={stylex.attrs(styles.monoSmall).class}>{project.slug}</span>
                  </span>
                  <span class={stylex.attrs(styles.linkCell).class}>Deploy tokens</span>
                </RowLink>
              ))}
            </Rows>
          )}
        </Panel>
      </Section>

      <ConfirmDialog
        open={pending !== null}
        title="Delete trust policy?"
        description={
          pending === null
            ? ""
            : `New GitHub Actions exchanges from ${pending.repository} will stop matching.`
        }
        confirmLabel="Delete policy"
        destructive
        busy={working()}
        onClose={() => {
          if (!working()) {
            confirmRemove.set(null);
          }
        }}
        onConfirm={() => void removePolicy()}
      />
      <ConfirmDialog
        open={workloadPending !== null}
        title="Delete workload policy?"
        description={
          workloadPending === null
            ? ""
            : `Workers of project ${workloadPending.project_id} will stop exchanging tokens.`
        }
        confirmLabel="Delete policy"
        destructive
        busy={workloadWorking()}
        onClose={() => {
          if (!workloadWorking()) {
            workloadConfirmRemove.set(null);
          }
        }}
        onConfirm={() => void removeWorkloadPolicy()}
      />
    </div>
  );
}

export default function InstanceTokens() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader
          title="Noite ID · Instance trust"
          description="OIDC trust policies and deploy tokens."
        />
        {state.status === "ready" ? <Unpaired what="Instance tokens" /> : <LoadingRows count={4} />}
      </div>
    );
  }

  return (
    <TokensBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      instanceId={route.instanceId}
      runnerUrl={route.runnerUrl}
    />
  );
}
