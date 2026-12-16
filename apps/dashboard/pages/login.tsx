// Console login: passkey sign-in only. The session cookie is HttpOnly, 7 days
// sliding, capped at 30 days absolute; `/` then lands on the last instance.
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";
import { KeyRound } from "lucide";

import { authClient } from "./_lib/auth-client.ts";
import { Icon } from "./_shell.tsx";
import { Note } from "./_ui.tsx";
import { BrandMark } from "./layout.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.5rem",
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
  action: {
    width: "100%",
    height: "2.75rem",
    gap: "0.5rem",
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

/** Same-origin path from `?next=`, else the console home. */
export function nextTarget(search: string, origin: string): string {
  const raw = new URLSearchParams(search).get("next");
  if (raw !== null && raw.startsWith("/") && !raw.startsWith("//") && !raw.startsWith("/\\")) {
    try {
      const target = new URL(raw, origin);
      if (target.origin === origin) {
        return `${target.pathname}${target.search}${target.hash}`;
      }
    } catch {
      // Fall through to the console home.
    }
  }
  return "/";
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
        window.location.assign(nextTarget(location.search, location.origin));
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
      <BrandMark class={stylex.attrs(styles.brand).class} />
      <div class={stylex.attrs(styles.heading).class}>
        <h1 class={stylex.attrs(styles.title).class}>Sign in to Noite</h1>
        <p class={stylex.attrs(styles.lead).class}>
          Every instance you connect stays connected. One passkey, no passwords.
        </p>
      </div>
      {problem() === null ? null : (
        <Note tone="destructive" title="Sign-in failed">
          {problem()}
        </Note>
      )}
      <button
        type="button"
        class={`${button({ size: "lg" })} ${stylex.attrs(styles.action).class}`}
        disabled={working()}
        onclick={() => void signIn()}
      >
        <Icon icon={KeyRound} />
        {working() ? "Waiting for your passkey…" : "Continue with passkey"}
      </button>
      <p class={stylex.attrs(styles.foot).class}>
        Setting up a new console? Open the one-time setup link from your install, or go to{" "}
        <Link href="/setup" class={stylex.attrs(styles.link).class}>
          setup
        </Link>
        .
      </p>
    </div>
  );
}
