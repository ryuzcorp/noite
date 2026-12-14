// Invites: mint operator invites (`instance:admin` only), list them, and
// revoke them. The token-bearing URL appears once at creation — copy it
// then; the list never returns tokens. Redemption happens on the runner's
// own `/auth/redeem` page, where the invitee enrolls a passkey.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { createInvite, listInvites, revokeInvite, RunnerError } from "./_lib/runner.ts";
import { SCOPES } from "./_lib/scopes.ts";
import { hasScope } from "./_lib/session.ts";
import { readSession } from "./_lib/store.ts";
import type { InviteResponse, InviteSummary } from "./_lib/api.ts";
import { Mono, Note, PageHeader, Row, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  list: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    margin: 0,
    padding: 0,
    listStyle: "none",
  },
  scopeRow: {
    display: "flex",
    alignItems: "flex-start",
    gap: "0.5rem",
  },
  scopeName: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    color: colors.foreground,
  },
  check: {
    width: "1.1rem",
    height: "1.1rem",
    marginTop: "0.15rem",
    flexShrink: 0,
    accentColor: colors.primary,
  },
  textInput: {
    width: "100%",
  },
  inviteRow: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    paddingTop: "0.75rem",
    paddingBottom: "0.75rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
  mono: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
  },
});

/** Human-readable resource: `instance`, `project <id>`, `target <pid>/<tid>`. */
function resourceLabel(resource: unknown): string {
  if (typeof resource !== "object" || resource === null) {
    return "instance";
  }
  const record = resource as Record<string, unknown>;
  const type = typeof record["type"] === "string" ? (record["type"] as string) : "instance";
  const project = typeof record["project_id"] === "string" ? (record["project_id"] as string) : "";
  const target = typeof record["target_id"] === "string" ? (record["target_id"] as string) : "";
  if (type === "project" && project !== "") {
    return `project ${project}`;
  }
  if (type === "target" && project !== "" && target !== "") {
    return `target ${project} / ${target}`;
  }
  return type;
}

type ResourceKind = "instance" | "project" | "target";

function InviteForm({ runnerUrl, onCreated }: { runnerUrl: string; onCreated: () => void }) {
  const picked = atom<readonly string[]>(["project:read"]);
  const kind = atom<ResourceKind>("instance");
  const projectId = atom("");
  const targetId = atom("");
  const inviteLabel = atom("");
  const ttlDays = atom("7");
  const working = atom(false);
  const error = atom<string | null>(null);
  const created = atom<InviteResponse | null>(null);
  const copied = atom(false);

  function toggleScope(scope: string, on: boolean): void {
    if (scope === "project:read") {
      return;
    }
    const next = picked().filter((item) => item !== scope);
    picked.set(on ? [...next, scope] : next);
  }

  async function create(): Promise<void> {
    error.set(null);
    created.set(null);
    copied.set(false);
    working.set(true);
    try {
      const days = Number(ttlDays());
      const ttlSecs = Number.isFinite(days) ? Math.round(days * 86400) : NaN;
      const response = await createInvite(runnerUrl, {
        scopes: [...picked()],
        resource:
          kind() === "instance"
            ? { type: "instance" }
            : kind() === "project"
              ? { type: "project", project_id: projectId().trim() }
              : { type: "target", project_id: projectId().trim(), target_id: targetId().trim() },
        label: inviteLabel().trim() === "" ? undefined : inviteLabel().trim(),
        ttl_secs: Number.isFinite(ttlSecs) ? ttlSecs : undefined,
      });
      created.set(response);
      onCreated();
    } catch (err) {
      error.set(err instanceof RunnerError ? `${err.code}: ${err.message}` : String(err));
    } finally {
      working.set(false);
    }
  }

  async function copyLink(url: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(url);
      copied.set(true);
    } catch {
      copied.set(false);
    }
  }

  return (
    <section aria-label="Create invite" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>Create invite</h2>
        <p class={cardDescription()}>
          The invite grants exactly these scopes on this resource — never more than you hold. TTL
          defaults to 7 days.
        </p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.stack).class}>
          <ul class={stylex.attrs(styles.list).class}>
            {SCOPES.map((option) => (
              <li key={option.scope} class={stylex.attrs(styles.scopeRow).class}>
                <input
                  id={`invite-scope-${option.scope}`}
                  type="checkbox"
                  class={stylex.attrs(styles.check).class}
                  checked={picked().includes(option.scope)}
                  disabled={option.locked === true}
                  onchange={(event) =>
                    toggleScope(option.scope, (event.target as HTMLInputElement).checked)
                  }
                />
                <label for={`invite-scope-${option.scope}`}>
                  <span class={stylex.attrs(styles.scopeName).class}>{option.scope}</span>
                  <Subtle>{option.blurb}</Subtle>
                </label>
              </li>
            ))}
          </ul>
          <label class={label()} for="invite-resource">
            Resource
          </label>
          <select
            id="invite-resource"
            class={input()}
            value={kind()}
            onchange={(event) =>
              kind.set((event.target as HTMLSelectElement).value as ResourceKind)
            }
          >
            <option value="instance">instance</option>
            <option value="project">project</option>
            <option value="target">target</option>
          </select>
          {kind() === "instance" ? null : (
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="invite-project">
                Project id
              </label>
              <input
                id="invite-project"
                class={input()}
                type="text"
                placeholder="project id"
                autocomplete="off"
                spellcheck={false}
                value={projectId()}
                oninput={(event) => projectId.set((event.target as HTMLInputElement).value)}
              />
            </div>
          )}
          {kind() === "target" ? (
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="invite-target">
                Target id
              </label>
              <input
                id="invite-target"
                class={input()}
                type="text"
                placeholder="target id"
                autocomplete="off"
                spellcheck={false}
                value={targetId()}
                oninput={(event) => targetId.set((event.target as HTMLInputElement).value)}
              />
            </div>
          ) : null}
          <label class={label()} for="invite-label">
            Label (optional)
          </label>
          <input
            id="invite-label"
            class={input()}
            type="text"
            placeholder="on-call operator"
            autocomplete="off"
            spellcheck={false}
            value={inviteLabel()}
            oninput={(event) => inviteLabel.set((event.target as HTMLInputElement).value)}
          />
          <label class={label()} for="invite-ttl">
            Valid for (days)
          </label>
          <input
            id="invite-ttl"
            class={input()}
            type="number"
            min="1"
            value={ttlDays()}
            oninput={(event) => ttlDays.set((event.target as HTMLInputElement).value)}
          />
          {error() === null ? null : (
            <Note tone="destructive" title="Cannot create invite">
              {error()}
            </Note>
          )}
          {created() === null ? null : (
            <Note tone="default" title="Invite created — copy the link now">
              <Mono label="Invite link" text={created()?.invite_url ?? ""} />
              <Subtle>
                This URL shows once: it carries the one-time token. It expires{" "}
                {created()?.expires_at}.
              </Subtle>
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  onclick={() => void copyLink(created()?.invite_url ?? "")}
                >
                  {copied() ? "Copied" : "Copy link"}
                </button>
              </Row>
            </Note>
          )}
          <Row>
            <button
              type="button"
              class={button()}
              disabled={working()}
              onclick={() => void create()}
            >
              {working() ? "Creating…" : "Create invite"}
            </button>
          </Row>
        </div>
      </div>
    </section>
  );
}

function InviteList({ runnerUrl }: { runnerUrl: string }) {
  const invites = atom<readonly InviteSummary[]>([]);
  const loading = atom(true);
  const error = atom<string | null>(null);
  const workingId = atom<string | null>(null);

  async function load(): Promise<void> {
    loading.set(true);
    error.set(null);
    try {
      invites.set(await listInvites(runnerUrl));
    } catch (err) {
      error.set(err instanceof RunnerError ? `${err.code}: ${err.message}` : String(err));
    } finally {
      loading.set(false);
    }
  }

  async function revoke(id: string): Promise<void> {
    workingId.set(id);
    error.set(null);
    try {
      await revokeInvite(runnerUrl, id);
      await load();
    } catch (err) {
      error.set(err instanceof RunnerError ? `${err.code}: ${err.message}` : String(err));
    } finally {
      workingId.set(null);
    }
  }

  watch.once(() => {
    void load();
  });

  return (
    <section aria-label="Invites" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>Invites</h2>
        <p class={cardDescription()}>Newest first. The list never shows token values.</p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.stack).class}>
          {error() === null ? null : (
            <Note tone="destructive" title="Cannot load invites">
              {error()}
            </Note>
          )}
          {loading() ? <Subtle>Loading invites…</Subtle> : null}
          {!loading() && invites().length === 0 && error() === null ? (
            <Subtle>No invites yet.</Subtle>
          ) : null}
          {invites().map((invite) => (
            <div key={invite.id} class={stylex.attrs(styles.inviteRow).class}>
              <span class={stylex.attrs(styles.mono).class}>
                {invite.label === "" ? invite.id : `${invite.label} (${invite.id})`}
              </span>
              <Subtle>
                {invite.scopes.join(" ") || "(no scopes)"} · {resourceLabel(invite.resource)} ·
                created {invite.created_at} · expires {invite.expires_at}
                {invite.consumed_at === null ? " · unused" : ` · used ${invite.consumed_at}`}
              </Subtle>
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={workingId() === invite.id}
                  onclick={() => void revoke(invite.id)}
                >
                  {workingId() === invite.id ? "Revoking…" : "Revoke"}
                </button>
              </Row>
            </div>
          ))}
        </div>
      </div>
    </section>
  );
}

export default function Invites() {
  const session = readSession();
  const refreshKey = atom(0);

  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Invites" description="Mint and revoke operator invites." />
        <Unpaired what="Invite management" />
      </div>
    );
  }
  if (!hasScope("instance:admin")) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Invites" description="Mint and revoke operator invites." />
        <section aria-label="Not allowed" class={card()}>
          <div class={cardContent()}>
            <Note tone="destructive" title="Instance admin only">
              Invites require the instance:admin scope; this session carries:{" "}
              {session.scope === "" ? "(no scopes)" : session.scope}.
            </Note>
          </div>
        </section>
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Invites"
        description={`Mint and revoke operator invites on ${session.runnerUrl}.`}
      />
      <InviteForm runnerUrl={session.runnerUrl} onCreated={() => refreshKey.update((n) => n + 1)} />
      <InviteList key={refreshKey()} runnerUrl={session.runnerUrl} />
    </div>
  );
}
