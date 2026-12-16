// Console sign-up: accept an admin invitation from /signup?invite=<token>,
// or register freely while open registration is enabled (off by default).
// Passkey-only; the server checks the invitation or open-registration flag.
import { Link } from "@ilha/void";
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
import type { Props } from "./signup.server.ts";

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
  foot: {
    margin: 0,
    paddingTop: "1rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  link: {
    color: colors.foreground,
  },
});

export default function Signup({ openRegistration }: Props) {
  const inviteToken = atom("");
  const name = atom("");
  const email = atom("");
  const working = atom(false);
  const problem = atom<string | null>(null);
  const done = atom(false);

  watch.once(() => {
    if (typeof location === "undefined") {
      return;
    }
    const fromQuery = new URLSearchParams(location.search).get("invite");
    if (fromQuery !== null) {
      inviteToken.set(fromQuery.trim());
    }
  });

  async function createAccount(): Promise<void> {
    problem.set(null);
    if (inviteToken() === "" && !openRegistration) {
      problem.set("Sign-up is closed. Ask a console admin for an invitation link.");
      return;
    }
    if (name().trim() === "" || email().trim() === "") {
      problem.set("Enter your name and email.");
      return;
    }
    working.set(true);
    try {
      const result = await authClient.passkey.addPasskey({
        name: "Passkey",
        context: JSON.stringify({
          mode: "signup",
          name: name().trim(),
          email: email().trim(),
          ...(inviteToken() === "" ? {} : { inviteToken: inviteToken() }),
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

  const closed = inviteToken() === "" && !openRegistration;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <BrandMark class={stylex.attrs(styles.brand).class} />
      <div class={stylex.attrs(styles.heading).class}>
        <h1 class={stylex.attrs(styles.title).class}>Create a Noite account</h1>
        <p class={stylex.attrs(styles.lead).class}>
          {inviteToken() === ""
            ? "Register with a passkey. No passwords."
            : "Accept your invitation with a passkey. Use the email the invitation was sent to."}
        </p>
      </div>
      {closed ? (
        <Note tone="warning" title="Sign-up is closed">
          Open registration is off. Sign in instead, or ask a console admin for an invitation link.
        </Note>
      ) : null}
      {problem() === null ? null : (
        <Note tone="destructive" title="Sign-up failed">
          {problem()}
        </Note>
      )}
      {done() ? <Note title="Account created">Opening your console…</Note> : null}
      <div class={stylex.attrs(styles.form).class}>
        <div class={stylex.attrs(styles.field).class}>
          <label class={label()} for="signup-name">
            Name
          </label>
          <input
            id="signup-name"
            class={input()}
            type="text"
            autocomplete="name"
            value={name()}
            oninput={(event) => name.set((event.target as HTMLInputElement).value)}
          />
        </div>
        <div class={stylex.attrs(styles.field).class}>
          <label class={label()} for="signup-email">
            Email
          </label>
          <input
            id="signup-email"
            class={input()}
            type="email"
            autocomplete="email"
            value={email()}
            oninput={(event) => email.set((event.target as HTMLInputElement).value)}
          />
        </div>
      </div>
      <button
        type="button"
        class={`${button({ size: "lg" })} ${stylex.attrs(styles.action).class}`}
        disabled={working() || closed}
        onclick={() => void createAccount()}
      >
        <Icon icon={KeyRound} />
        {working() ? "Waiting for your passkey…" : "Create account with a passkey"}
      </button>
      <p class={stylex.attrs(styles.foot).class}>
        Already have an account?{" "}
        <Link href="/login" class={stylex.attrs(styles.link).class}>
          Sign in
        </Link>
        .
      </p>
    </div>
  );
}
