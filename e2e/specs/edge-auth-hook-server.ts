// Narrow hook authority for the hosted edge-auth e2e lane.
//
// This is the "co-located product service" side of the wire contract: it
// listens on the protected Unix socket the runner mounts, verifies the
// signed request the edge sends, and answers with a signed decision. The
// only state it keeps is a mode switch and the last request's metadata, so
// the Playwright spec can drive allow/challenge/deny/preview and prove the
// edge fails closed on a wrong signer or a missing socket.
//
// It never prints a request body, a signature, a cookie value or the shared
// secret: stdout is the lane log. The shared secret arrives through the
// environment (never argv) and is not exported to tenants by the runner.
import { createHmac, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";
import type { IncomingMessage, Server, ServerResponse } from "node:http";
import { unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";

type Mode = "allow" | "bad-signature" | "challenge" | "deny";

interface Capture {
  client_ip: string;
  cookies: Record<string, string>;
  escaped_path: string;
  form: string;
  header_version: string;
  host: string;
  method: string;
  path: string;
  project_id: string;
  query: string;
  signature_ok: boolean;
  surface: string;
  version: number;
}

interface HookPayload {
  cookies?: Record<string, string>;
  client_ip?: string;
  escaped_path?: string;
  form?: string;
  host?: string;
  method?: string;
  path?: string;
  project_id?: string;
  query?: string;
  surface?: string;
  version?: number;
}

const socketPath = process.env.E2E_EDGE_AUTH_SOCKET_HOST ?? "";
const secret = process.env.E2E_EDGE_AUTH_SECRET ?? "";
const directory = process.env.E2E_EDGE_AUTH_DIR ?? "";

if (socketPath === "" || secret === "" || directory === "") {
  throw new Error(
    "E2E_EDGE_AUTH_SOCKET_HOST, E2E_EDGE_AUTH_SECRET and E2E_EDGE_AUTH_DIR are required"
  );
}

let mode: Mode = "allow";
let last: Capture | undefined;
let authServer: Server | undefined;

const isMode = (value: unknown): value is Mode =>
  value === "allow" ||
  value === "bad-signature" ||
  value === "challenge" ||
  value === "deny";

const hmac = (key: string, material: Buffer): string =>
  createHmac("sha256", key).update(material).digest("hex");

const signatureMatches = (expected: string, got: string): boolean => {
  const left = Buffer.from(expected, "hex");
  const right = Buffer.from(got, "hex");

  return left.length === right.length && timingSafeEqual(left, right);
};

const responseMaterial = (
  requestId: string,
  status: number,
  location: string,
  cookies: string[],
  body: Buffer
): Buffer =>
  Buffer.concat([
    Buffer.from(
      `response\n${requestId}\n${String(status)}\n${location}\n${cookies.join("\n")}\n`
    ),
    body,
  ]);

const readBody = (request: IncomingMessage): Promise<Buffer> => {
  const { promise, resolve, reject } = Promise.withResolvers<Buffer>();
  const chunks: Buffer[] = [];
  let size = 0;

  request.on("data", (chunk: Buffer) => {
    chunks.push(chunk);
    size += chunk.length;
    if (size > 64 * 1024) {
      reject(new Error("hook request too large"));
    }
  });
  request.on("end", () => resolve(Buffer.concat(chunks)));
  request.on("error", reject);
  return promise;
};

const answer = (
  response: ServerResponse,
  requestId: string,
  status: number,
  headers: Record<string, string | string[]>,
  body: string,
  signingKey = secret
): void => {
  const raw = Buffer.from(body);
  for (const [name, value] of Object.entries(headers)) {
    response.setHeader(name, value);
  }
  const location = response.getHeader("location");
  const cookies = response.getHeader("set-cookie");
  const signature = hmac(
    signingKey,
    responseMaterial(
      requestId,
      status,
      typeof location === "string" ? location : "",
      Array.isArray(cookies)
        ? cookies.map(String)
        : typeof cookies === "string"
          ? [cookies]
          : [],
      raw
    )
  );
  response.setHeader(
    "X-Noite-Edge-Auth-Response-Signature",
    `sha256=${signature}`
  );
  response.statusCode = status;
  response.end(raw);
};

const decide = (
  response: ServerResponse,
  requestId: string
): void => {
  switch (mode) {
    case "allow": {
      answer(response, requestId, 204, {}, "");
      return;
    }
    case "bad-signature": {
      answer(response, requestId, 204, {}, "", `${secret}-wrong`);
      return;
    }
    case "challenge": {
      answer(
        response,
        requestId,
        302,
        {
          "content-type": "text/plain; charset=utf-8",
          location: "/auth/continue",
          "set-cookie":
            "__Host-e2e-edge-auth=challenge; Path=/; SameSite=Lax",
        },
        "challenge"
      );
      return;
    }
    case "deny": {
      answer(
        response,
        requestId,
        403,
        { "content-type": "text/plain; charset=utf-8" },
        "denied"
      );
      return;
    }
  }
};

const hookHandler = async (
  request: IncomingMessage,
  response: ServerResponse
): Promise<void> => {
  if (request.method !== "POST" || request.url !== "/v1/edge-auth") {
    response.statusCode = 404;
    response.end();
    return;
  }
  const raw = await readBody(request);
  let payload: HookPayload;
  try {
    // SAFETY: the edge is the only writer; a parse failure is a protocol
    // error and must fail closed, never be treated as an empty identity.
    payload = JSON.parse(raw.toString("utf8")) as HookPayload;
  } catch {
    response.statusCode = 400;
    response.end();
    return;
  }
  const timestamp = String(request.headers["x-noite-edge-auth-timestamp"] ?? "");
  const claimed = String(request.headers["x-noite-edge-auth-signature"] ?? "");
  const expected = hmac(
    secret,
    Buffer.concat([Buffer.from(`${timestamp}.`), raw])
  );
  const signatureOk =
    timestamp !== "" &&
    claimed.startsWith("sha256=") &&
    signatureMatches(expected, claimed.slice("sha256=".length));

  last = {
    client_ip: payload.client_ip ?? "",
    cookies: payload.cookies ?? {},
    escaped_path: payload.escaped_path ?? "",
    form: payload.form ?? "",
    header_version: String(request.headers["x-noite-edge-auth"] ?? ""),
    host: payload.host ?? "",
    method: payload.method ?? "",
    path: payload.path ?? "",
    project_id: payload.project_id ?? "",
    query: payload.query ?? "",
    signature_ok: signatureOk,
    surface: payload.surface ?? "",
    version: payload.version ?? 0,
  };

  if (!signatureOk) {
    response.statusCode = 503;
    response.end();
    return;
  }
  decide(response, String(payload.request_id ?? ""));
};

const startAuth = (): Promise<void> => {
  const { promise, resolve, reject } = Promise.withResolvers<void>();
  const server = createServer((request, response) => {
    hookHandler(request, response).catch(() => {
      response.statusCode = 503;
      response.end();
    });
  });
  server.once("error", reject);
  server.listen(socketPath, () => {
    server.removeListener("error", reject);
    authServer = server;
    resolve();
  });
  return promise;
};

const stopAuth = (): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<void>();
  const server = authServer;
  authServer = undefined;
  const remove = (): void => {
    try {
      unlinkSync(socketPath);
    } catch {
      // Already gone: the edge must fail closed either way.
    }
    resolve();
  };
  if (server === undefined) {
    remove();
    return promise;
  }
  server.close(remove);
  return promise;
};

const controlHandler = async (
  request: IncomingMessage,
  response: ServerResponse
): Promise<void> => {
  const url = new URL(request.url ?? "/", "http://control.invalid");
  const json = (status: number, body: unknown): void => {
    response.writeHead(status, { "content-type": "application/json" });
    response.end(JSON.stringify(body));
  };
  if (request.method === "GET" && url.pathname === "/last") {
    json(200, last ?? null);
    return;
  }
  if (request.method === "POST" && url.pathname === "/reset") {
    last = undefined;
    mode = "allow";
    json(200, { mode });
    return;
  }
  if (request.method === "POST" && url.pathname === "/mode") {
    const raw = await readBody(request);
    // SAFETY: the spec is the only caller; a malformed body is a test bug.
    const body = JSON.parse(raw.toString("utf8")) as { mode?: unknown };
    if (!isMode(body.mode)) {
      json(400, { error: "unknown mode" });
      return;
    }
    mode = body.mode;
    json(200, { mode });
    return;
  }
  if (request.method === "POST" && url.pathname === "/hide") {
    await stopAuth();
    json(200, { hidden: true });
    return;
  }
  if (request.method === "POST" && url.pathname === "/show") {
    await startAuth();
    json(200, { hidden: false });
    return;
  }
  json(404, { error: "not found" });
};

const control = createServer((request, response) => {
  controlHandler(request, response).catch(() => {
    response.statusCode = 500;
    response.end();
  });
});

await startAuth();
control.listen(0, "127.0.0.1", () => {
  const address = control.address();
  if (address === null || typeof address === "string") {
    throw new Error("control listener has no TCP port");
  }
  writeFileSync(join(directory, "control.port"), `${String(address.port)}\n`, {
    mode: 0o600,
  });
  // stderr/stdout carry no secret, request body or cookie value.
  console.log(
    `edge-auth hook fixture listening on ${socketPath}; control :${String(address.port)}`
  );
});

const shutdown = (): void => {
  control.close();
  void stopAuth().finally(() => {
    process.exit(0);
  });
};

process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
