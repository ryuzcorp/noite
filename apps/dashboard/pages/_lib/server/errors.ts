// Typed errors for the console server: route handlers map them to JSON
// `{ code, message }` responses; tokens are never included.

export class ConsoleError extends Error {
  readonly code: string;
  readonly status: number;
  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ConsoleError";
    this.code = code;
    this.status = status;
  }
}

export function isConsoleError(value: unknown): value is ConsoleError {
  return value instanceof ConsoleError;
}

export function errorResponse(error: unknown): Response {
  const consoleError =
    error instanceof ConsoleError
      ? error
      : new ConsoleError(500, "internal_error", "Something went wrong.");
  return Response.json(
    { code: consoleError.code, message: consoleError.message },
    {
      status: consoleError.status,
      headers: { "cache-control": "no-store" },
    },
  );
}
