// Console home: minimal landing after sign-in. Points at Instances and the
// current instance's projects.
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";

import { readConsoleState, readSession } from "./_lib/console.ts";
import { PageHeader, Row, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    maxWidth: "38rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
  },
});

export default function Home() {
  const session = readSession();
  const state = readConsoleState();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Noite Console"
        description="One passkey session for every Noite instance you connect."
      />
      <section aria-label="Console" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>
            {session === null ? "No instance selected" : session.displayName}
          </h2>
          <p class={cardDescription()}>
            {session === null
              ? "Connect a Noite instance to get started."
              : `${session.apiOrigin} · ${sessionGrantText(session)}`}
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <Row>
              {session === null ? null : (
                <Link href="/projects" class={button()}>
                  Open projects
                </Link>
              )}
              <Link href="/instances" class={button({ variant: "outline" })}>
                Manage instances
              </Link>
              <Link href="/account" class={button({ variant: "outline" })}>
                Account
              </Link>
            </Row>
            {state.status === "error" ? <Subtle>{state.error}</Subtle> : null}
          </div>
        </div>
      </section>
    </div>
  );
}

function sessionGrantText(session: { instance: { status: string; scope: string } }): string {
  return session.instance.status === "ok"
    ? session.instance.scope === ""
      ? "no scopes"
      : session.instance.scope
    : session.instance.status;
}
