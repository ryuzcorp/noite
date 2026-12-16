// First-run bootstrap: while no console user exists, /setup?token=<secret>
// lets the operator register the first passkey account. The server checks
// CONSOLE_SETUP_TOKEN and claims the single bootstrap slot atomically; after
// the first user sign-up is closed.
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { atom, watch } from "ilha";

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
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
});

export default function Setup() {
  const token = atom("");
  const name = atom("");
  const email = atom("");
  const working = atom(false);
  const problem = atom<string | null>(null);
  const done = atom(false);

  watch.once(() => {
    if (typeof location === "undefined") {
      return;
    }
    const fromQuery = new URLSearchParams(location.search).get("token");
    if (fromQuery !== null) {
      token.set(fromQuery);
    }
  });

  async function createAccount(): Promise<void> {
    problem.set(null);
    if (token().trim() === "") {
      problem.set("The setup token is required. Open /setup?token=<CONSOLE_SETUP_TOKEN>.");
      return;
    }
    if (name().trim() === "" || email().trim() === "") {
      problem.set("Enter your name and email.");
      return;
    }
    working.set(true);
    try {
      const result = await authClient.passkey.addPasskey({
        name: "First passkey",
        context: JSON.stringify({
          setupToken: token().trim(),
          name: name().trim(),
          email: email().trim(),
        }),
        createSession: true,
      });
      if (result.data) {
        done.set(true);
        await loadConsole(true);
        window.location.assign("/instances");
        return;
      }
      problem.set(result.error?.message ?? "Passkey registration did not complete.");
    } catch (error) {
      problem.set(error instanceof Error ? error.message : "Passkey registration failed.");
    } finally {
      working.set(false);
    }
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Set up the console"
        description="Create the first console account with a passkey and the one-time setup token."
      />
      <section aria-label="Setup" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>First account</h2>
          <p class={cardDescription()}>
            Sign-up is open only while no user exists. Afterwards this link is closed.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {problem() === null ? null : (
              <Note tone="destructive" title="Setup failed">
                {problem()}
              </Note>
            )}
            {done() ? <Note title="Account created">Redirecting to your instances…</Note> : null}
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="setup-name">
                Name
              </label>
              <input
                id="setup-name"
                class={input()}
                type="text"
                autocomplete="name"
                value={name()}
                oninput={(event) => name.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="setup-email">
                Email
              </label>
              <input
                id="setup-email"
                class={input()}
                type="email"
                autocomplete="email"
                value={email()}
                oninput={(event) => email.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <div class={stylex.attrs(styles.field).class}>
              <label class={label()} for="setup-token">
                Setup token
              </label>
              <input
                id="setup-token"
                class={input()}
                type="password"
                autocomplete="off"
                value={token()}
                oninput={(event) => token.set((event.target as HTMLInputElement).value)}
              />
            </div>
            <button
              type="button"
              class={button()}
              disabled={working()}
              onclick={() => void createAccount()}
            >
              {working() ? "Waiting for passkey…" : "Create account with a passkey"}
            </button>
            <Subtle>Register a passkey on this device. You can add more passkeys later.</Subtle>
          </div>
        </div>
      </section>
    </div>
  );
}
