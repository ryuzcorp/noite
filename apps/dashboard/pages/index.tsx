// Home: connect to a runner and pair over OAuth 2.0 + S256 PKCE. The
// connection is one closed machine (`Connection` in `_lib/machines.ts`);
// the grant it mints lives in memory only (see `_lib/session.ts`) —
// reload = re-pair. No loader or action touches the runner: every call
// below is a browser `fetch` straight to the runner's /v2 API.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { forgetRunner, loadRememberedRunner, loadRememberedScopes } from "./_lib/remembered.ts";
import {
  connectionChallenged,
  connectionCodeSubmitted,
  connectionFailed,
  connectionRunnerChanged,
  connectionStart,
  connectionSucceeded,
  connectionUnpaired,
  type Connection,
} from "./_lib/machines.ts";
import {
  approveCommand,
  exchangeCode,
  newVerifier,
  normalizeApiBase,
  runnerUrlError,
  RunnerError,
  s256Challenge,
  unpair,
} from "./_lib/runner.ts";
import { getSession } from "./_lib/session.ts";
import { bumpSession, readSession } from "./_lib/store.ts";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle } from "./_ui.tsx";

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
});

interface ScopeOption {
  scope: string;
  blurb: string;
  locked?: boolean;
}

const SCOPES: readonly ScopeOption[] = [
  { blurb: "List projects, read status, logs, and metrics.", locked: true, scope: "project:read" },
  { blurb: "Create and manage previews.", scope: "project:preview" },
  { blurb: "Run Replay comparisons and read diffs.", scope: "project:replay" },
  { blurb: "Deploy and roll back production, edit env vars.", scope: "project:deploy" },
  { blurb: "Inspect D1, R2, and Durable Objects.", scope: "project:data:read" },
  { blurb: "Mutate D1, R2, and Durable Objects.", scope: "project:data:write" },
  { blurb: "Principals, grants, GitHub setup, ingress. Full control.", scope: "instance:admin" },
];

function PairingFlow() {
  const connection = atom<Connection>(connectionStart(""));
  const rememberedUrl = atom<string | null>(null);
  const urlInput = atom("");
  const urlProblem = atom<string | null>(null);
  const picked = atom<readonly string[]>(["project:read"]);
  const projectId = atom("");
  const working = atom(false);
  const codeInput = atom("");
  const notice = atom<string | null>(null);

  watch.once(() => {
    const session = getSession();
    if (session !== null) {
      connection.set({ _tag: "Paired", runnerUrl: session.runnerUrl } as Connection);
      urlInput.set(session.runnerUrl);
      return;
    }
    // One-click re-pair: the remembered origin (never the grant) prefills
    // the field, and the last checked scopes restore themselves.
    const remembered = loadRememberedRunner();
    if (remembered !== null) {
      rememberedUrl.set(remembered);
      urlInput.set(remembered);
      const scopes = loadRememberedScopes().filter((scope) =>
        SCOPES.some((option) => option.scope === scope),
      );
      if (scopes.length > 0) {
        picked.set([...new Set(["project:read", ...scopes])]);
      }
    }
  });

  function chooseRunner(): void {
    const problem = runnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    connection.set(connectionRunnerChanged(connection(), normalizeApiBase(urlInput())));
    notice.set(null);
  }

  function toggleScope(scope: string, on: boolean): void {
    if (scope === "project:read") {
      return;
    }
    const next = picked().filter((item) => item !== scope);
    picked.set(on ? [...next, scope] : next);
  }

  async function makeChallenge(): Promise<void> {
    const state = connection();
    if (state._tag !== "Disconnected" && state._tag !== "Failed") {
      return;
    }
    notice.set(null);
    working.set(true);
    try {
      const verifier = newVerifier();
      const challenge = await s256Challenge(verifier);
      connection.set(connectionChallenged(state, verifier, challenge));
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      connection.set(
        connectionFailed(
          state,
          `This page needs WebCrypto (serve over https or http://localhost): ${message}`,
        ),
      );
    } finally {
      working.set(false);
    }
  }

  async function submitCode(): Promise<void> {
    const state = connection();
    if (state._tag !== "Challenged") {
      return;
    }
    const code = codeInput().trim();
    if (code === "") {
      notice.set("Paste the one-use pairing code.");
      return;
    }
    notice.set(null);
    working.set(true);
    connection.set(connectionCodeSubmitted(state));
    try {
      await exchangeCode({ code, runnerUrl: state.runnerUrl, verifier: state.verifier });
      connection.set(connectionSucceeded(connection()));
      codeInput.set("");
      bumpSession();
    } catch (error) {
      const message =
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error);
      const back = connection();
      connection.set(connectionFailed(back._tag === "Exchanging" ? back : state, message));
    } finally {
      working.set(false);
    }
  }

  async function leave(): Promise<void> {
    const state = connection();
    const url = state._tag === "Paired" ? state.runnerUrl : getSession()?.runnerUrl;
    if (url === undefined || url === null || url === "") {
      return;
    }
    working.set(true);
    try {
      await unpair(url);
    } catch {
      // Revocation is best-effort on the way out; the session drops either way.
    } finally {
      bumpSession();
      connection.set(connectionUnpaired(state));
      working.set(false);
    }
  }

  const state = connection();
  const session = readSession();

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Pair with a runner"
        description="The browser talks straight to the runner's /v2 API — no proxy, no standing credentials. The grant lives in memory only, so a reload drops it — but the runner URL is remembered on this device, and re-pairing restores your scopes."
      />

      {state._tag === "Paired" && session !== null ? (
        <section aria-label="Paired" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Paired with {session.runnerUrl}</h2>
            <p class={cardDescription()}>
              Grant {session.grantId} for {session.principalId}
              {session.expiresAt === null ? " (no expiry)" : ` (expires ${session.expiresAt})`}.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <Row>
                <StatusBadge status={session.scope === "" ? "no scopes" : "paired"} />
                <Subtle>
                  {session.scope === ""
                    ? "This grant carries no scopes."
                    : `Scopes: ${session.scope}`}
                </Subtle>
              </Row>
              <Row>
                <Link href="/projects" class={button()}>
                  Open projects
                </Link>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void leave()}
                >
                  {working() ? "Unpairing…" : "Unpair (revoke grant)"}
                </button>
              </Row>
            </div>
          </div>
        </section>
      ) : (
        <section aria-label="Connect" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>1. Runner API origin</h2>
            <p class={cardDescription()}>
              HTTPS required. Plain HTTP is accepted only for loopback (localhost, *.localhost,
              127.0.0.1, ::1).
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="runner-url">
                Runner API base URL
              </label>
              <input
                id="runner-url"
                class={input()}
                type="text"
                placeholder="https://api.example.com"
                autocomplete="off"
                spellcheck={false}
                value={urlInput()}
                oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
              />
              {urlProblem() === null ? null : (
                <Note tone="destructive" title="Unusable runner URL">
                  {urlProblem()}
                </Note>
              )}
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  onclick={() => chooseRunner()}
                >
                  Use this runner
                </button>
                {rememberedUrl() === null ? null : (
                  <button
                    type="button"
                    class={button({ variant: "ghost" })}
                    onclick={() => {
                      forgetRunner();
                      rememberedUrl.set(null);
                    }}
                  >
                    Forget remembered URL
                  </button>
                )}
                {state.runnerUrl === null ? null : <Subtle>Runner: {state.runnerUrl}</Subtle>}
              </Row>
            </div>
          </div>
        </section>
      )}

      {state._tag === "Paired" ? null : state._tag === "Failed" ? (
        <Note tone="destructive" title="Pairing failed">
          {state.error}
        </Note>
      ) : state._tag === "Disconnected" && state.runnerUrl === null ? null : (
        <section aria-label="Approve" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>2. Approve the challenge</h2>
            <p class={cardDescription()}>
              Scopes are pinned by the approve command on the runner host — redemption cannot widen
              them.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <ul class={stylex.attrs(styles.list).class}>
                {SCOPES.map((option) => (
                  <li key={option.scope} class={stylex.attrs(styles.scopeRow).class}>
                    <input
                      id={`scope-${option.scope}`}
                      type="checkbox"
                      class={stylex.attrs(styles.check).class}
                      checked={picked().includes(option.scope)}
                      disabled={option.locked === true}
                      onchange={(event) =>
                        toggleScope(option.scope, (event.target as HTMLInputElement).checked)
                      }
                    />
                    <label for={`scope-${option.scope}`}>
                      <span class={stylex.attrs(styles.scopeName).class}>{option.scope}</span>
                      <Subtle>{option.blurb}</Subtle>
                    </label>
                  </li>
                ))}
              </ul>
              <label class={label()} for="approve-project">
                Project (optional — leave empty for an instance grant)
              </label>
              <input
                id="approve-project"
                class={input()}
                type="text"
                placeholder="project id"
                autocomplete="off"
                spellcheck={false}
                value={projectId()}
                oninput={(event) => projectId.set((event.target as HTMLInputElement).value)}
              />
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void makeChallenge()}
                >
                  {working()
                    ? "Working…"
                    : state._tag === "Challenged"
                      ? "Regenerate challenge"
                      : "Generate challenge"}
                </button>
              </Row>
              {state._tag === "Challenged" ? (
                <div class={stylex.attrs(styles.stack).class}>
                  <Subtle>
                    Run this on the runner host (admin socket), then paste the one-use code below:
                  </Subtle>
                  <Mono
                    label="Approve command"
                    text={approveCommand(state.challenge, picked(), projectId())}
                  />
                  <Subtle>
                    Switching runners reloads the grant binding — set the runner above first.
                  </Subtle>
                </div>
              ) : null}
            </div>
          </div>
        </section>
      )}

      {state._tag === "Challenged" || state._tag === "Exchanging" ? (
        <section aria-label="Exchange" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>3. Exchange the code</h2>
            <p class={cardDescription()}>
              The one-use ap_… code travels in the POST body only — never the URL.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="pair-code">
                One-use pairing code
              </label>
              <input
                id="pair-code"
                class={input()}
                type="password"
                autocomplete="off"
                spellcheck={false}
                value={codeInput()}
                oninput={(event) => codeInput.set((event.target as HTMLInputElement).value)}
              />
              {notice() === null ? null : (
                <Note tone="destructive" title="Cannot exchange">
                  {notice()}
                </Note>
              )}
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working()}
                  onclick={() => void submitCode()}
                >
                  {working() ? "Exchanging…" : "Exchange code for grant"}
                </button>
              </Row>
            </div>
          </div>
        </section>
      ) : null}
    </div>
  );
}

export default function Home() {
  return <PairingFlow />;
}
