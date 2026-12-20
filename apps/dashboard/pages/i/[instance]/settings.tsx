// Instance settings: runner health from GET /api/v1/instance and the console
// connection (status, granted scopes, last used, Reconnect / Disconnect).
// There is no console-server rename endpoint yet, so displayName is read-only.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";

import {
  DetailGrid,
  ensureConsole,
  ScopeChips,
  uptimeLabel,
  useInstanceInfo,
  type DetailItem,
} from "../../_instance/ui.tsx";
import { ConfirmDialog } from "../../_shared/ui/feedback.tsx";
import { disconnectConsoleInstance, requestAuthorizeUrl } from "../../_console/registry.ts";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import {
  Mono,
  Muted,
  Panel,
  Section,
  Status,
  LoadingRows,
  Note,
  PageHeader,
  Row,
  Unpaired,
} from "../../_shared/ui/ui.tsx";
import { readConsoleState, loadConsole, type InstanceSummary } from "../../_console/console.ts";
import { instanceRecipientPolicyText } from "../../_project/email.ts";
import { absoluteTime, timeAgo } from "../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../_console/route.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  loadingPad: {
    padding: "0.75rem",
  },
  statusMessage: {
    paddingInline: "1rem",
    paddingBottom: "0.75rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  emptyNote: {
    padding: "0.75rem",
    fontSize: "0.875rem",
    color: colors.mutedForeground,
  },
  infoMono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
  },
});

function SettingsBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const instanceInfo = useInstanceInfo(runnerUrl);
  const working = atom(false);
  const problem = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const confirmOpen = atom(false);

  async function reconnect(): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const result = await requestAuthorizeUrl(
        `/api/instances/${encodeURIComponent(instance.id)}/reconnect`,
      );
      if (!result.ok) {
        problem.set(result.failure.message);
        return;
      }
      window.location.assign(result.authorizeUrl);
    } finally {
      working.set(false);
    }
  }

  async function disconnect(): Promise<void> {
    problem.set(null);
    notice.set(null);
    working.set(true);
    try {
      const result = await disconnectConsoleInstance(instance.id);
      confirmOpen.set(false);
      if (!result.ok) {
        problem.set(result.failure.message);
        return;
      }
      notice.set("Instance disconnected.");
      await loadConsole(true);
    } finally {
      working.set(false);
    }
  }

  const info = instanceInfo.info();
  const infoItems: DetailItem[] =
    info === null
      ? []
      : [
          { label: "Runner version", value: <Mono>{info.version}</Mono> },
          { label: "Cello", value: <Mono>{info.celloVersion}</Mono> },
          ...(info.platformVersion === undefined
            ? []
            : [{ label: "Platform", value: <Mono>{info.platformVersion}</Mono> }]),
          ...(info.schemaVersion === undefined
            ? []
            : [{ label: "Schema", value: <Mono>{String(info.schemaVersion)}</Mono> }]),
          { label: "Channel", value: info.channel ?? "default" },
          { label: "Base domain", value: info.baseDomain ?? "unknown" },
          {
            label: "Started",
            value: (
              <span title={absoluteTime(info.startedAt)}>
                {timeAgo(info.startedAt)} · up {uptimeLabel(info.startedAt)}
              </span>
            ),
          },
          { label: "Projects", value: String(info.projects) },
          { label: "Tenancy", value: info.tenancy },
          {
            label: "AI",
            value:
              info.ai?.enabled === true ? (
                <span>
                  OpenAI-compatible ·{" "}
                  <span class={stylex.attrs(styles.infoMono).class}>{info.ai.upstreamHost}</span>
                </span>
              ) : (
                <a
                  href="https://noite.now/self-hosting/void-ai"
                  target="_blank"
                  rel="noopener"
                  class={button({ variant: "link", size: "sm" })}
                >
                  Not configured
                </a>
              ),
          },
          {
            label: "Email",
            value:
              info.email?.enabled === true ? (
                <span>
                  <span class={stylex.attrs(styles.infoMono).class}>{info.email.domain}</span> ·{" "}
                  {instanceRecipientPolicyText(info.email.recipients)}
                </span>
              ) : (
                <a
                  href="https://noite.now/apps/email"
                  target="_blank"
                  rel="noopener"
                  class={button({ variant: "link", size: "sm" })}
                >
                  Not configured
                </a>
              ),
          },
          {
            label: "Noite ID",
            value:
              info.identity?.issuer === undefined || info.identity.issuer === "" ? (
                <Muted>Unavailable</Muted>
              ) : (
                <span class={stylex.attrs(styles.infoMono).class}>{info.identity.issuer}</span>
              ),
          },
        ];

  const connectionItems: DetailItem[] = [
    {
      label: "Status",
      value: <Status status={instance.status} />,
    },
    {
      label: "Instance URL",
      value: <Mono>{instance.apiOrigin}</Mono>,
    },
    {
      label: "Display name",
      value: instance.displayName,
    },
    {
      label: "Kind",
      value: instance.kind,
    },
    {
      label: "Granted scopes",
      value: <ScopeChips scopes={instance.scopes} />,
    },
    {
      label: "Last used",
      value: <span title={absoluteTime(instance.lastUsedAt)}>{timeAgo(instance.lastUsedAt)}</span>,
    },
    {
      label: "Connected",
      value: <span title={absoluteTime(instance.createdAt)}>{timeAgo(instance.createdAt)}</span>,
    },
  ];

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Instance"
        description={`Runner health and the console connection for ${instance.displayName}.`}
        actions={
          <Link href="/instances" class={button({ variant: "outline", size: "sm" })}>
            All instances
          </Link>
        }
      />

      {problem() === null ? null : (
        <Note tone="destructive" title="Connection problem">
          {problem()}
        </Note>
      )}
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}

      <Section title="Instance">
        <FailureNote error={instanceInfo.error()} scope="project:read" />
        <Panel>
          {instanceInfo.loading() && info === null ? (
            <div class={stylex.attrs(styles.loadingPad).class}>
              <LoadingRows count={3} />
            </div>
          ) : info === null ? (
            <div class={stylex.attrs(styles.emptyNote).class}>Instance health is unavailable.</div>
          ) : (
            <DetailGrid items={infoItems} />
          )}
        </Panel>
      </Section>

      <Section title="Console connection">
        <Panel>
          <DetailGrid items={connectionItems} />
          {instance.statusMessage === null || instance.statusMessage === "" ? null : (
            <div class={stylex.attrs(styles.statusMessage).class}>{instance.statusMessage}</div>
          )}
        </Panel>
        <Row>
          <button
            type="button"
            class={button({ variant: "outline", size: "sm" })}
            disabled={working()}
            onclick={() => void reconnect()}
          >
            {working() ? "Working…" : "Reconnect"}
          </button>
          <button
            type="button"
            class={button({ variant: "destructive", size: "sm" })}
            disabled={working()}
            onclick={() => confirmOpen.set(true)}
          >
            Disconnect
          </button>
        </Row>
      </Section>

      <ConfirmDialog
        open={confirmOpen()}
        title="Disconnect instance?"
        description="The console revokes its refresh token and deletes the vaulted tokens for this instance. You can reconnect later from Instances."
        confirmLabel="Disconnect"
        destructive
        busy={working()}
        onClose={() => confirmOpen.set(false)}
        onConfirm={() => void disconnect()}
      />
    </div>
  );
}

export default function InstanceSettings() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Instance" description="Runner health and the console connection." />
        {state.status === "ready" ? (
          <Unpaired what="Instance settings" />
        ) : (
          <LoadingRows count={4} />
        )}
      </div>
    );
  }

  return (
    <SettingsBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
