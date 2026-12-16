// Account: signed-in console identity, connected instances, and sign out.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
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

import { DetailGrid } from "./_instance-kit.tsx";
import { Blank, Muted, Panel, Section, Status } from "./_kit.tsx";
import { loadConsole, readConsoleState, signOutConsole } from "./_lib/console.ts";
import { timeAgo } from "./_lib/format.ts";
import { LoadingRows, Note, PageHeader, Row } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  pad: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "0.875rem 1rem",
  },
  origin: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    overflowWrap: "anywhere",
  },
});

export default function Account() {
  const state = readConsoleState();
  const working = atom(false);
  const problem = atom<string | null>(null);

  watch.once(() => {
    void loadConsole(true);
  });

  async function signOut(): Promise<void> {
    working.set(true);
    problem.set(null);
    try {
      await signOutConsole();
      window.location.assign("/login");
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Sign out failed.");
      working.set(false);
    }
  }

  const user = state.user;
  const instances = state.instances;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Account"
        description="Who you are signed in as, and the instances you can sign in with."
      />

      {problem() === null ? null : (
        <Note tone="destructive" title="Account problem">
          {problem()}
        </Note>
      )}

      <Section title="Profile">
        <Panel>
          <DetailGrid
            items={[
              { label: "Name", value: user?.name ?? "Loading account…" },
              {
                label: "Email",
                value: user?.email ?? (user === null ? "Loading account…" : "Not set"),
              },
            ]}
          />
          <div class={stylex.attrs(styles.pad).class}>
            <Row>
              <button
                type="button"
                class={button({ variant: "outline" })}
                disabled={working()}
                onclick={() => void signOut()}
              >
                Sign out
              </button>
            </Row>
          </div>
        </Panel>
      </Section>

      <Section
        title="Connected instances"
        aside={
          <span>
            {state.status === "loading" && instances.length === 0
              ? "loading"
              : instances.length === 0
                ? "none"
                : `${instances.length} total`}
          </span>
        }
      >
        {state.status === "loading" && instances.length === 0 ? (
          <LoadingRows count={2} />
        ) : instances.length === 0 ? (
          <Panel>
            <Blank
              text="No instances connected."
              action={
                <Link href="/instances" class={button({ size: "sm" })}>
                  Connect instance
                </Link>
              }
            />
          </Panel>
        ) : (
          <Panel>
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Instance</th>
                    <th class={tableHead()}>Origin</th>
                    <th class={tableHead()}>Status</th>
                    <th class={tableHead()}>Last used</th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {instances.map((instance) => (
                    <tr key={instance.id} class={tableRow()}>
                      <td class={tableCell()}>{instance.displayName}</td>
                      <td class={tableCell()}>
                        <span class={stylex.attrs(styles.origin).class}>{instance.apiOrigin}</span>
                      </td>
                      <td class={tableCell()}>
                        <Status status={instance.status} />
                      </td>
                      <td class={tableCell()}>
                        <Muted>{timeAgo(instance.lastUsedAt)}</Muted>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        )}
      </Section>
    </div>
  );
}
