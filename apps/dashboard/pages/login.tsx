// Console login: passkey sign-in (no password, no email link). The session
// cookie is HttpOnly and lasts 7 days sliding, capped at 30 days absolute.
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { atom } from "ilha";

import { authClient } from "./_lib/auth-client.ts";
import { loadConsole } from "./_lib/console.ts";
import { Note, PageHeader, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    maxWidth: "32rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
  },
});

function nextTarget(): string {
  if (typeof location === "undefined") {
    return "/instances";
  }
  const raw = new URLSearchParams(location.search).get("next");
  if (raw !== null && raw.startsWith("/") && !raw.startsWith("//") && !raw.startsWith("/\\")) {
    try {
      const target = new URL(raw, location.origin);
      if (target.origin === location.origin) {
        return `${target.pathname}${target.search}${target.hash}`;
      }
    } catch {
      // Fall through to the default destination.
    }
  }
  return "/instances";
}

export default function Login() {
  const working = atom(false);
  const problem = atom<string | null>(null);

  async function signIn(): Promise<void> {
    problem.set(null);
    working.set(true);
    try {
      const result = await authClient.signIn.passkey();
      if (result.data) {
        await loadConsole(true);
        window.location.assign(nextTarget());
        return;
      }
      problem.set(result.error?.message ?? "Passkey sign-in did not complete.");
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Passkey sign-in failed.");
    } finally {
      working.set(false);
    }
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader title="Sign in" description="Use the passkey you registered for this console." />
      <section aria-label="Passkey sign-in" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Passkey</h2>
          <p class={cardDescription()}>
            The console keeps your connections server-side; the browser never holds a runner token.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {problem() === null ? null : (
              <Note tone="destructive" title="Sign-in failed">
                {problem()}
              </Note>
            )}
            <button
              type="button"
              class={button()}
              disabled={working()}
              onclick={() => void signIn()}
            >
              {working() ? "Waiting for passkey…" : "Sign in with a passkey"}
            </button>
            <Subtle>
              First run? Open your one-time setup link (<code>/setup?token=…</code>) to create the
              first account. <Link href="/setup">Setup</Link>
            </Subtle>
          </div>
        </div>
      </section>
    </div>
  );
}
