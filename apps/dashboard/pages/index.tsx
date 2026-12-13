// Home: sign in to a runner with OAuth 2.1 (SPEC-V2 §4.3–4.4). The operator
// enters the runner API URL — remembered on this device, never the token.
// Sign-in discovers the runner's authorization server, stashes a PKCE
// round-trip in sessionStorage for the redirect, and navigates top-level to
// the runner's authorize page, where the passkey session approves (or
// silently re-approves) the scopes. The callback exchanges the code for a
// 15-minute bearer that lives in memory only. A reload re-authorizes
// silently; sign-out revokes the bearer.
//
// The collapsed Advanced section keeps the headless break-glass pairing
// (host-approved challenge + one-use code, SPEC-V2 §4.2): the only path
// when no browser can reach the runner's passkey pages.

import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { browserEnv, signOut, startInteractiveSignIn } from "./_lib/auth-flow.ts";
import {
  connectionChallenged,
  connectionCodeSubmitted,
  connectionFailed,
  connectionRunnerChanged,
  connectionStart,
  connectionSucceeded,
  type Connection,
} from "./_lib/machines.ts";
import { newVerifier, projectIdFromResource, s256Challenge } from "./_lib/oauth.ts";
import {
  forgetRunner,
  loadRememberedResource,
  loadRememberedRunner,
  loadRememberedScopes,
  rememberPairing,
} from "./_lib/remembered.ts";
import {
  approveCommand,
  connectLoopbackGrant,
  exchangeCode,
  loopbackRunnerUrlError,
  normalizeApiBase,
  runnerUrlError,
  RunnerError,
  unpair,
} from "./_lib/runner.ts";
import { SCOPES } from "./_lib/scopes.ts";
import { clearSession, getSession, sessionGrantLabel } from "./_lib/session.ts";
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
  details: {
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.5rem",
    padding: "0.75rem 1rem",
  },
  summary: {
    cursor: "pointer",
    fontWeight: 600,
  },
});

/** `noite:instance`, or `noite:project:<id>` when a project is picked. */
function resourceFor(projectId: string): string {
  const trimmed = projectId.trim();
  return trimmed === "" ? "noite:instance" : `noite:project:${trimmed}`;
}

function SignInFlow() {
  const rememberedUrl = atom<string | null>(null);
  const urlInput = atom("");
  const urlProblem = atom<string | null>(null);
  const picked = atom<readonly string[]>(["project:read"]);
  const projectId = atom("");
  const working = atom(false);
  const notice = atom<string | null>(null);

  // Prefill runs on every mount, signed in or not: after a reload the
  // session is gone from memory but the atoms are fresh, and a later
  // sign-out must still show the remembered URL and project. Storage is
  // the source of truth and this runs once, so user edits are never
  // clobbered.
  watch.once(() => {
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
      // A project-scoped teammate returns to a project-scoped sign-in: the
      // remembered resource restores the Project field (an id, not a
      // credential). Empty for instance sign-ins.
      projectId.set(projectIdFromResource(loadRememberedResource()));
    }
  });

  function toggleScope(scope: string, on: boolean): void {
    if (scope === "project:read") {
      return;
    }
    const next = picked().filter((item) => item !== scope);
    picked.set(on ? [...next, scope] : next);
  }

  async function signIn(): Promise<void> {
    const problem = runnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    const env = browserEnv();
    if (env === null) {
      return;
    }
    const runnerUrl = normalizeApiBase(urlInput());
    const scopes = [...picked()];
    notice.set(null);
    working.set(true);
    try {
      // Remember the origin and resource (never the token) before leaving:
      // a reload mid-flow still returns to this runner and project.
      const resource = resourceFor(projectId());
      rememberPairing(runnerUrl, scopes, resource);
      await startInteractiveSignIn(env, { runnerUrl, scopes, resource });
    } catch (error) {
      notice.set(error instanceof Error ? error.message : String(error));
      working.set(false);
    }
  }

  async function leave(): Promise<void> {
    const session = getSession();
    if (session === null) {
      return;
    }
    const env = browserEnv();
    working.set(true);
    try {
      if (session.kind === "oauth" && env !== null) {
        await signOut(env);
      } else if (session.kind === "operator-loopback") {
        // Loopback operator grants are not pairing tokens: drop from RAM
        // without calling `/v2/pairing/revoke` (which 404s on hosted runners).
        clearSession();
      } else {
        try {
          await unpair(session.runnerUrl);
        } catch {
          // Revocation is best-effort on the way out; the session drops either way.
        }
      }
    } finally {
      bumpSession();
      working.set(false);
    }
  }

  const session = readSession();

  if (session !== null) {
    const isLoopbackOperator = session.kind === "operator-loopback";
    const pageTitle =
      session.kind === "oauth"
        ? "Signed in"
        : isLoopbackOperator
          ? "Connected over loopback"
          : "Paired with a runner";
    const cardHeading =
      session.kind === "oauth"
        ? `Signed in to ${session.runnerUrl}`
        : isLoopbackOperator
          ? `Connected to ${session.runnerUrl}`
          : `Paired with ${session.runnerUrl}`;
    const leaveLabel = isLoopbackOperator
      ? working()
        ? "Disconnecting…"
        : "Disconnect (clear token)"
      : working()
        ? "Signing out…"
        : "Sign out (revoke token)";
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader
          title={pageTitle}
          description="The browser talks straight to the runner's /v2 API — no proxy, no standing credentials."
        />
        <section aria-label="Signed in" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>{cardHeading}</h2>
            <p class={cardDescription()}>
              {sessionGrantLabel(session)}
              {session.scope === "" ? " · no scopes" : ` · ${session.scope}`}
              {session.expiresAt === null
                ? " · no expiry"
                : ` · expires ${new Date(session.expiresAt).toLocaleString()}`}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <Row>
                <StatusBadge status={session.scope === "" ? "no scopes" : "signed in"} />
                <Subtle>
                  {isLoopbackOperator
                    ? "The operator bearer lives in memory only and is never persisted — reloading clears it. Revoke the grant on the runner host when finished."
                    : "The access token lives in memory only — a reload signs back in silently, and only the runner URL is remembered on this device."}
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
                  {leaveLabel}
                </button>
              </Row>
              {isLoopbackOperator ? null : (
                <Row>
                  <a href={`${session.runnerUrl}/auth/account`}>Manage passkeys on the runner</a>
                </Row>
              )}
              <Row>
                {rememberedUrl() === null && loadRememberedRunner() === null ? null : (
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
              </Row>
            </div>
          </div>
        </section>
      </div>
    );
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Sign in"
        description="The browser talks straight to the runner's /v2 API — no proxy, no standing credentials. The token lives in memory only, so a reload re-signs silently; this device remembers only the runner URL and project."
      />

      <section aria-label="Sign in" class={card()}>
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
            <label class={label()} for="signin-project">
              Project (optional — leave empty for an instance-wide sign-in)
            </label>
            <input
              id="signin-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectId()}
              oninput={(event) => projectId.set((event.target as HTMLInputElement).value)}
            />
            {notice() === null ? null : (
              <Note tone="destructive" title="Cannot reach the runner">
                {notice()}
              </Note>
            )}
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void signIn()}
              >
                {working() ? "Contacting the runner…" : "Sign in with a passkey"}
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
            </Row>
            <Subtle>
              The runner approves the scopes on its own page (or silently, when it already has). The
              consent it records is the intersection of what you pick and what you hold.
            </Subtle>
          </div>
        </div>
      </section>

      <details class={stylex.attrs(styles.details).class}>
        <summary class={stylex.attrs(styles.summary).class}>
          Advanced: headless break-glass pairing
        </summary>
        <BreakGlass runnerUrl={urlInput()} />
      </details>

      <details class={stylex.attrs(styles.details).class}>
        <summary class={stylex.attrs(styles.summary).class}>
          Advanced: operator loopback grant (hosted SSH tunnel)
        </summary>
        <LoopbackGrant />
      </details>
    </div>
  );
}

const LOOPBACK_MINT_SNIPPET = [
  "# 1. Forward the hosted runner's loopback API over SSH:",
  "ssh -N -L 8080:127.0.0.1:8080 <host>",
  "",
  "# 2. Mint a short-lived operator grant on the runner host:",
  "noite-runner admin grant create --principal <id> \\",
  "  --scope project:read --scope project:deploy --scope project:data:read \\",
  "  --scope instance:admin --instance --ttl-secs 3600",
].join("\n");

function LoopbackGrant() {
  const urlInput = atom("http://localhost:8080");
  const urlProblem = atom<string | null>(null);
  const tokenInput = atom("");
  const notice = atom<string | null>(null);
  const working = atom(false);

  async function connect(): Promise<void> {
    const problem = loopbackRunnerUrlError(urlInput());
    urlProblem.set(problem);
    if (problem !== null) {
      return;
    }
    const token = tokenInput().trim();
    if (token === "") {
      notice.set("Paste an operator bearer token.");
      return;
    }
    notice.set(null);
    working.set(true);
    try {
      await connectLoopbackGrant({
        grant: token,
        runnerUrl: urlInput(),
      });
      tokenInput.set("");
      bumpSession();
    } catch (error) {
      notice.set(
        error instanceof RunnerError
          ? `${error.code}: ${error.message}`
          : error instanceof Error
            ? error.message
            : String(error),
      );
    } finally {
      working.set(false);
    }
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <Subtle>
        Connect to a loopback-only runner (such as a hosted instance reached over an SSH tunnel
        where pairing is disabled). Refuses non-loopback URLs; the token stays in memory only and is
        never persisted.
      </Subtle>
      <Mono label="SSH tunnel & short-lived grant" text={LOOPBACK_MINT_SNIPPET} />
      <label class={label()} for="loopback-url">
        Loopback runner URL
      </label>
      <input
        id="loopback-url"
        class={input()}
        type="text"
        placeholder="http://localhost:8080"
        autocomplete="off"
        spellcheck={false}
        value={urlInput()}
        oninput={(event) => urlInput.set((event.target as HTMLInputElement).value)}
      />
      {urlProblem() === null ? null : (
        <Note tone="destructive" title="Loopback URL required">
          {urlProblem()}
        </Note>
      )}
      <label class={label()} for="loopback-grant">
        Operator bearer token
      </label>
      <input
        id="loopback-grant"
        class={input()}
        type="password"
        placeholder="nt_…"
        autocomplete="off"
        spellcheck={false}
        value={tokenInput()}
        oninput={(event) => tokenInput.set((event.target as HTMLInputElement).value)}
      />
      {notice() === null ? null : (
        <Note tone="destructive" title="Cannot connect">
          {notice()}
        </Note>
      )}
      <Row>
        <button type="button" class={button()} disabled={working()} onclick={() => void connect()}>
          {working() ? "Verifying grant…" : "Connect over loopback"}
        </button>
      </Row>
    </div>
  );
}

function BreakGlass({ runnerUrl }: { runnerUrl: string }) {
  const connection = atom<Connection>(connectionStart(""));
  const urlInput = atom(runnerUrl);
  const urlProblem = atom<string | null>(null);
  const codeInput = atom("");
  const notice = atom<string | null>(null);
  const working = atom(false);

  watch.once(() => {
    const remembered = loadRememberedRunner();
    if (remembered !== null && urlInput() === "") {
      urlInput.set(remembered);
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

  const state = connection();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <Subtle>
        No browser can reach the runner's passkey pages (bootstrap, recovery, headless shells): run
        the approve command on the runner host, then paste the one-use code here. The grant still
        lives in memory only.
      </Subtle>
      <label class={label()} for="breakglass-url">
        Runner API base URL
      </label>
      <input
        id="breakglass-url"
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
        <button type="button" class={button({ variant: "outline" })} onclick={() => chooseRunner()}>
          Use this runner
        </button>
        {state.runnerUrl === null ? null : <Subtle>Runner: {state.runnerUrl}</Subtle>}
      </Row>
      {state._tag === "Challenged" ? (
        <div class={stylex.attrs(styles.stack).class}>
          <Subtle>
            Run this on the runner host (admin socket), then paste the one-use code below. Scopes
            are pinned by the approve command — redemption cannot widen them.
          </Subtle>
          <Mono
            label="Approve command"
            text={approveCommand(state.challenge, ["project:read"], undefined)}
          />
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
      ) : (
        <Row>
          <button
            type="button"
            class={button({ variant: "outline" })}
            disabled={working()}
            onclick={() => void makeChallenge()}
          >
            {working() ? "Working…" : "Generate challenge"}
          </button>
        </Row>
      )}
      {state._tag === "Failed" ? (
        <Note tone="destructive" title="Pairing failed">
          {state.error}
        </Note>
      ) : null}
    </div>
  );
}

export default function Home() {
  return <SignInFlow />;
}
