// Sandbox conformance worker: one `?op=` route per asserted behavior,
// driven by `e2e/specs/sandbox.spec.ts`. Talks to the managed sandbox
// controller through the runner-injected `__VOID_SANDBOX` service binding,
// calling the cell stub's `invoke` wire directly (no `void` npm import at
// runtime; `package.json` still names the `void` release the controller
// bundle was built against, which the deploy's protocol check requires).
// Every route answers JSON; failures carry `ok: false` plus the raw error
// text so the spec can assert the exact refusal.
const json = (obj, status = 200) => Response.json(obj, { status });

const OPTIONS = { inactivityTimeoutMs: 600_000 };

// Test 1's ops share one sandbox: per-op ids would leak a live cell each
// and the 5th op would trip the lane's admission cap (4) before `limits`
// even runs. The destroy op closes this shared cell, so later tests start
// from zero live sandboxes.
const OPS_CELL = "e2e-ops";

const sandbox = (env, id, options = {}) =>
  env.__VOID_SANDBOX.getSandbox(id, { ...OPTIONS, ...options });

// Best-effort reset of one cell: a test-1 failure can strand its shared
// cell, and on contained fleets even one leftover can push the next create
// over capacity. Never fails the op; the op's own create still reports.
const dropCell = async (env, id) => {
  try {
    const cell = await sandbox(env, id);
    await cell.invoke("destroy", []).catch(() => null);
  } catch {
    // Best effort: a missing cell or a racing destroy is fine.
  }
};

const readStream = async (stream) => {
  if (stream === null || stream === undefined) {
    return "";
  }

  return await new Response(stream).text();
};

const outputOf = async (proc) => {
  const [stdout, stderr, exitCode] = await Promise.all([
    readStream(proc.stdout),
    readStream(proc.stderr),
    proc.capability.invoke("exitCode", []),
  ]);

  return { stdout, stderr, exitCode };
};

// Sleep helper (explicit construction: workerd has no timers/promises import).
const sleep = (ms) =>
  // oxlint-disable-next-line promise/avoid-new -- sleep needs explicit construction
  new Promise((resolve) => {
    setTimeout(resolve, ms);
  });

// Never let a stuck engine call hang the route past the edge's hold: the
// spec asserts kill/abort settle in under 10 s on Docker, and a hang must
// fail the op loudly (not as a 504).
const withTimeout = async (promise, ms, what) => {
  let timer;

  // oxlint-disable-next-line promise/avoid-new -- timeout race needs explicit construction
  const timeout = new Promise((resolve, reject) => {
    timer = setTimeout(() => {
      reject(new Error(`${what} hung past ${ms}ms`));
    }, ms);
  });

  try {
    return await Promise.race([promise, timeout]);
  } finally {
    clearTimeout(timer);
  }
};

const OPS = {
  // run/exec output.
  run: async (env) => {
    const cell = await sandbox(env, OPS_CELL);
    const proc = await cell.invoke("exec", [["node", "--version"], {}]);

    return { ok: true, ...(await outputOf(proc)) };
  },
  // File write/read roundtrip.
  write: async (env) => {
    const cell = await sandbox(env, OPS_CELL);

    await cell.invoke("files", [
      "writeFile",
      "/workspace/e2e.txt",
      "hello-sandbox",
      {},
    ]);

    const res = await cell.invoke("files", [
      "readFile",
      "/workspace/e2e.txt",
      {},
    ]);

    return { ok: true, body: await res.text() };
  },
  // startProcess + port fetch: serve from the sandbox, read it back.
  serve: async (env) => {
    const cell = await sandbox(env, OPS_CELL);

    await cell.invoke("files", [
      "writeFile",
      "/workspace/server.mjs",
      "import http from 'node:http';\nhttp.createServer((req, res) => { res.end('served-from-sandbox'); }).listen(8080);\n",
      {},
    ]);

    const proc = await cell.invoke("exec", [
      ["node", "/workspace/server.mjs"],
      {},
    ]);

    try {
      let body = null;

      // oxlint-disable-next-line eslint/no-await-in-loop -- sequential port polls with backoff; each attempt depends on the last
      for (let i = 0; i < 40; i += 1) {
        // oxlint-disable-next-line eslint/no-await-in-loop -- sequential port polls with backoff; each attempt depends on the last
        const res = await cell
          .invoke("fetch", [8080, new Request("http://sandbox/")])
          .catch(() => null);

        if (res?.ok) {
          // oxlint-disable-next-line eslint/no-await-in-loop -- sequential port polls with backoff; each attempt depends on the last
          body = await res.text();

          break;
        }

        // oxlint-disable-next-line eslint/no-await-in-loop -- sequential port polls with backoff; each attempt depends on the last
        await sleep(500);
      }

      return { ok: true, body };
    } finally {
      await proc.capability.invoke("kill", []).catch(() => null);
    }
  },
  // PTY exec + resize. The marker goes through a file, not the exec
  // stream: Cello does not route pty-session bytes to `stdout` on every
  // engine, while `isPty`, a clean exit and the file prove the session
  // ran and the resize landed. (Whether pty bytes should also stream
  // is a Cello question, not this block's.)
  pty: async (env) => {
    const cell = await sandbox(env, OPS_CELL);

    // The shell must still be alive when `resize` runs: a bare `echo`
    // exits in milliseconds and the resize then 404s (Docker: "process
    // does not exist"; Podman: "exec session state improper"). The first
    // sleep holds the session open across the resize; the marker prints
    // after it; the last sleep outlives the reap (`exitCode` throws
    // while the process is still alive).
    const proc = await cell.invoke("exec", [
      ["sh", "-c", "sleep 2; echo pty-ok > /workspace/pty.txt; sleep 3"],
      { pty: true },
    ]);

    await proc.capability.invoke("resize", [80, 24]);
    await sleep(5500);

    const [output, marker] = await Promise.all([
      outputOf(proc),
      cell
        .invoke("files", ["readFile", "/workspace/pty.txt", {}])
        .then((r) => r.text()),
    ]);

    return { ok: true, isPty: proc.isPty ?? false, ...output, stdout: marker };
  },
  // kill settles the exit fast (SIGKILL through the exec kill path).
  // Resets test 1's shared cell first (best effort) and closes its own
  // cell at the end, so the test never holds more than one live sandbox
  // — contained fleets refuse early.
  kill: async (env) => {
    await dropCell(env, OPS_CELL);

    const cell = await sandbox(env, "e2e-kill");
    const proc = await cell.invoke("exec", [["sleep", "60"], {}]);
    const started = Date.now();

    await withTimeout(proc.capability.invoke("kill", []), 25_000, "kill");

    const exitCode = await withTimeout(
      proc.capability.invoke("exitCode", []),
      25_000,
      "exitCode"
    );

    await cell.invoke("destroy", []).catch(() => null);

    return { ok: true, elapsedMs: Date.now() - started, exitCode };
  },
  // An aborted exec settles fast too (abort sends SIGKILL the same way).
  abort: async (env) => {
    const cell = await sandbox(env, "e2e-abort");
    let closeAbort;

    // oxlint-disable-next-line promise/avoid-new -- the controller decodes cancellation from a readable stream, not a signal
    const abortStream = new ReadableStream({
      start(c) {
        closeAbort = () => {
          try {
            c.close();
          } catch (error) {
            void error;
          }
        };
      },
    });

    const pending = cell.invoke("exec", [
      ["sleep", "60"],
      { abort: abortStream },
    ]);

    await sleep(2000);

    const started = Date.now();

    closeAbort();

    let outcome;

    try {
      await withTimeout(pending, 25_000, "abort");

      outcome = "resolved";
    } catch (error) {
      outcome = `rejected: ${error && error.message ? error.message : String(error)}`;
    }

    await cell.invoke("destroy", []).catch(() => null);

    return { ok: true, elapsedMs: Date.now() - started, outcome };
  },
  // destroy flips running back to false.
  destroy: async (env) => {
    const cell = await sandbox(env, OPS_CELL);

    await cell.invoke("exec", [["true"], {}]);

    const before = await cell.invoke("running", []);

    await cell.invoke("destroy", []);

    const after = await cell.invoke("running", []);

    return { ok: true, before, after };
  },
  // Admission cap: over-capacity creates must refuse, never silently
  // over-admit. On uncontained fleets the lane default of 4 governs and
  // the 5th throws the concurrency refusal; on contained (multi-tenancy)
  // fleets Cello sizes capacity from the cgroup and a resource-shaped
  // refusal (CapacityExhausted, unavailable) can land earlier. Either
  // refusal proves the cap; only silence (no refusal) or a non-admission
  // error fails. The per-id outcomes ride along for triage.
  limits: async (env) => {
    const held = [];
    const outcomes = [];

    const REFUSAL = /concurrency|CapacityExhausted|SandboxLimit|unavailable/iu;

    const admit = async (id) => {
      try {
        const cell = await sandbox(env, id);
        await cell.invoke("exec", [["true"], {}]);
        held.push(cell);
        outcomes.push(`${id}:ok`);

        return true;
      } catch (error_) {
        const message = String((error_ && error_.message) || error_);

        outcomes.push(`${id}:${message}`);

        if (!REFUSAL.test(message)) {
          throw new Error(`limits setup ${outcomes.join(",")}`, {
            cause: error_,
          });
        }

        return false;
      }
    };

    try {
      let refused = false;

      // oxlint-disable-next-line eslint/no-await-in-loop -- one sandbox at a time; each start admits against the shared cap
      for (const id of [
        "e2e-lim-0",
        "e2e-lim-1",
        "e2e-lim-2",
        "e2e-lim-3",
        "e2e-lim-extra",
      ]) {
        // oxlint-disable-next-line eslint/no-await-in-loop -- one sandbox at a time; each start admits against the shared cap
        if (!(await admit(id))) {
          refused = true;
          break;
        }
      }

      const admitted = held.length;

      if (!refused) {
        return {
          ok: false,
          error: `limits admitted all ${admitted}, no refusal (${outcomes.join(",")})`,
        };
      }

      if (admitted < 1) {
        return {
          ok: false,
          error: `limits refused the first create (${outcomes.join(",")})`,
        };
      }

      return { ok: true, admitted, note: outcomes.join(",") };
    } finally {
      await Promise.all(
        held.map((cell) => cell.invoke("destroy", []).catch(() => null))
      );
    }
  },
  // DNS resolution + one external HTTPS fetch, with the app opting in
  // to egress (`enableInternet: true`): Void sandboxes are offline
  // unless the app opts in, and the runner attaches an opted-out cell
  // to the internal no-egress bridge.
  egress: async (env) => {
    const cell = await sandbox(env, "e2e-egress", { enableInternet: true });

    const proc = await withTimeout(
      cell.invoke("exec", [
        [
          "node",
          "-e",
          "fetch('https://example.com/',{signal:AbortSignal.timeout(20000)}).then(async r=>{console.log('STATUS:'+r.status)}).catch(e=>{console.error('ERR:'+e.message);process.exit(3)})",
        ],
        {},
      ]),
      25_000,
      "egress exec"
    );

    const out = { ok: true, ...(await outputOf(proc)) };
    await cell.invoke("destroy", []).catch(() => null);

    return out;
  },
  // Offline by default: without the opt-in the same fetch must fail
  // (pins the Void opt-in contract). The cell is closed afterwards so
  // the file never holds more than the admission cap live.
  noegress: async (env) => {
    const cell = await sandbox(env, "e2e-noegress");

    const proc = await withTimeout(
      cell.invoke("exec", [
        [
          "node",
          "-e",
          "fetch('https://example.com/',{signal:AbortSignal.timeout(20000)}).then(async r=>{console.log('STATUS:'+r.status)}).catch(e=>{console.error('ERR:'+e.message);process.exit(3)})",
        ],
        {},
      ]),
      25_000,
      "noegress exec"
    );

    const out = { ok: true, ...(await outputOf(proc)) };
    await cell.invoke("destroy", []).catch(() => null);

    return out;
  },
};

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    const op = url.searchParams.get("op") ?? "run";

    try {
      if (!env.__VOID_SANDBOX) {
        return json(
          {
            ok: false,
            error: "SandboxUnavailableError: no managed controller binding",
          },
          500
        );
      }

      const handler = OPS[op];

      if (!handler) {
        return json({ ok: false, error: `unknown op ${op}` }, 400);
      }

      return json(await handler(env));
    } catch (error) {
      return json(
        { ok: false, error: String((error && error.message) || error) },
        500
      );
    }
  },
};
