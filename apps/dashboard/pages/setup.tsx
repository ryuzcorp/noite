// First-run bootstrap: while no console user exists, /setup creates the
// console admin account with the configured NOITE_ADMIN_EMAIL. When
// CONSOLE_SETUP_TOKEN is set, the token is also required. The server claims
// the single bootstrap slot atomically; after the first user sign-up is
// closed (later accounts need an admin invitation or open registration).
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import { KeyRound } from "lucide";

import { authClient } from "./_lib/auth-client.ts";
import { Icon } from "./_shell.tsx";
import { Note } from "./_ui.tsx";
import { BrandMark } from "./layout.tsx";
import type { Props } from "./setup.server.ts";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.5rem",
  },
  form: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  brand: {
    width: "2.25rem",
    height: "2rem",
  },
  heading: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  title: {
    margin: 0,
    fontSize: "1.5rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    color: colors.foreground,
  },
  lead: {
    margin: 0,
    fontSize: "0.875rem",
    lineHeight: 1.5,
    color: colors.mutedForeground,
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  action: {
    width: "100%",
    height: "2.75rem",
    gap: "0.5rem",
  },
  hint: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

export default function Setup({ adminEmail }: Props) {
  const token = atom("");
  const name = atom("");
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
    if (adminEmail === "") {
      problem.set("Setup is disabled: NOITE_ADMIN_EMAIL is not configured on this install.");
      return;
    }
    if (name().trim() === "") {
      problem.set("Enter your name.");
      return;
    }
    working.set(true);
    try {
      const result = await authClient.passkey.addPasskey({
        name: "First passkey",
        context: JSON.stringify({
          mode: "bootstrap",
          setupToken: token().trim(),
          name: name().trim(),
          email: adminEmail,
        }),
        createSession: true,
      });
      if (result.data) {
        done.set(true);
        window.location.assign("/");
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
      <BrandMark class={stylex.attrs(styles.brand).class} />
      <div class={stylex.attrs(styles.heading).class}>
        <h1 class={stylex.attrs(styles.title).class}>Set up Noite Console</h1>
        <p class={stylex.attrs(styles.lead).class}>
          Create the console admin account. This page works once; sign-up closes after it.
        </p>
      </div>
      {adminEmail === "" ? (
        <Note tone="destructive" title="Setup is disabled">
          Set NOITE_ADMIN_EMAIL to the admin email before bootstrapping the console.
        </Note>
      ) : null}
      {problem() === null ? null : (
        <Note tone="destructive" title="Setup failed">
          {problem()}
        </Note>
      )}
      {done() ? <Note title="Account created">Opening your console…</Note> : null}
      <div class={stylex.attrs(styles.form).class}>
        <div class={stylex.attrs(styles.field).class}>
          <label class={label()} for="setup-email">
            Admin email
          </label>
          <input
            id="setup-email"
            class={input()}
            type="email"
            value={adminEmail}
            readonly
            autocomplete="email"
          />
          <p class={stylex.attrs(styles.hint).class}>
            Fixed by NOITE_ADMIN_EMAIL. The first account becomes the console admin.
          </p>
        </div>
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
          <label class={label()} for="setup-token">
            Setup token (optional)
          </label>
          <input
            id="setup-token"
            class={input()}
            type="password"
            autocomplete="off"
            value={token()}
            oninput={(event) => token.set((event.target as HTMLInputElement).value)}
          />
          <p class={stylex.attrs(styles.hint).class}>
            Required only when this install sets CONSOLE_SETUP_TOKEN.
          </p>
        </div>
      </div>
      <button
        type="button"
        class={`${button({ size: "lg" })} ${stylex.attrs(styles.action).class}`}
        disabled={working() || adminEmail === ""}
        onclick={() => void createAccount()}
      >
        <Icon icon={KeyRound} />
        {working() ? "Waiting for your passkey…" : "Create account with a passkey"}
      </button>
      <p class={stylex.attrs(styles.hint).class}>
        Your device stores the passkey. Add more devices later from Account.
      </p>
    </div>
  );
}
