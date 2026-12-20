// SSE stream parsing through the console proxy (EventSource cannot send the
// CSRF header, so streams are parsed here with a `fetch` reader).
import { consoleFetch } from "../../_console/console.ts";
import { proxyUrl, readError, RunnerError } from "./transport.ts";
export interface StreamFrame {
  event: string;
  data: string;
}

export interface StreamOptions {
  signal: AbortSignal;
  /** Reconnect attempts after a drop before giving up. */
  retries?: number;
}

const STREAM_RETRY_BASE_MS = 1000;
const STREAM_RETRY_MAX_MS = 15_000;
/** A single SSE line may never grow past this: a newline-free flood is a
 * broken or hostile frame, not a slow one. */
export const STREAM_MAX_LINE_BYTES = 256 * 1024;

export async function* readStream(
  runnerUrl: string,
  path: string,
  options: StreamOptions,
): AsyncGenerator<StreamFrame, void, void> {
  const retries = options.retries ?? 5;
  let attempt = 0;
  let buffer = "";
  let pendingEvent = "message";

  const connect = async (): Promise<Response> => {
    const res = await consoleFetch(proxyUrl(runnerUrl, path), {
      headers: { accept: "text/event-stream" },
      signal: options.signal,
    });
    if (!res.ok || res.body === null) {
      throw await readError(res);
    }
    return res;
  };

  while (true) {
    let res: Response;
    try {
      res = await connect();
    } catch (error) {
      if (options.signal.aborted || attempt >= retries) {
        throw error;
      }
      attempt += 1;
      await sleep(
        Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
        options.signal,
      );
      continue;
    }
    attempt = 0;
    if (options.signal.aborted) {
      // Aborted while connecting (before the abort listener below
      // existed): adding a listener now would never fire, so drop the
      // fresh body instead of starting a read that pends forever.
      await res.body!.cancel().catch(() => {});
      return;
    }
    buffer = "";
    pendingEvent = "message";
    try {
      const reader = res.body!.getReader();
      const onAbort = (): void => {
        reader.cancel().catch(() => {});
      };
      options.signal.addEventListener("abort", onAbort, { once: true });
      try {
        const decoder = new TextDecoder();
        for (;;) {
          const { done, value } = await reader.read();
          if (done) {
            break;
          }
          buffer += decoder.decode(value, { stream: true });
          if (buffer.length > STREAM_MAX_LINE_BYTES && !buffer.includes("\n")) {
            throw new RunnerError(502, "protocol_error", "Stream frame exceeded the line limit.");
          }
          let index: number;
          while ((index = buffer.indexOf("\n")) !== -1) {
            const line = buffer.slice(0, index).replace(/\r$/, "");
            buffer = buffer.slice(index + 1);
            if (line === "") {
              pendingEvent = "message";
              continue;
            }
            if (line.startsWith(":")) {
              continue; // heartbeat comment
            }
            if (line.startsWith("event:")) {
              pendingEvent = line.slice(6).trim();
              continue;
            }
            if (line.startsWith("data:")) {
              const data = line.slice(5).replace(/^ /, "");
              yield { data, event: pendingEvent };
              pendingEvent = "message";
            }
          }
        }
      } finally {
        options.signal.removeEventListener("abort", onAbort);
      }
    } catch (error) {
      if (options.signal.aborted) {
        return;
      }
      if (attempt >= retries) {
        throw error;
      }
      attempt += 1;
      await sleep(
        Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
        options.signal,
      );
      continue;
    }
    if (options.signal.aborted) {
      return;
    }
    if (attempt >= retries) {
      return;
    }
    attempt += 1;
    await sleep(
      Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
      options.signal,
    );
  }
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  const { promise, reject, resolve } = Promise.withResolvers<void>();
  if (signal.aborted) {
    reject(new DOMException("Aborted", "AbortError"));
    return promise;
  }
  const timer = setTimeout(() => {
    signal.removeEventListener("abort", onAbort);
    resolve();
  }, ms);
  const onAbort = () => {
    clearTimeout(timer);
    reject(new DOMException("Aborted", "AbortError"));
  };
  signal.addEventListener("abort", onAbort, { once: true });
  return promise;
}
