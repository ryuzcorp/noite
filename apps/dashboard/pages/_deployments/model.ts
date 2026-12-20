// Deployments-domain models: error-hint sanitizing for replay deep links.
const MAX_ERROR_HINT_LENGTH = 128;
const CONTROL_CHARS_GLOBAL = /[\u0000-\u001F\u007F]/g;

/** Sanitize an ?error= hint: trim, strip control chars, cap at 128 chars. */
export function sanitizeErrorHint(raw: string | null | undefined): string {
  return (raw ?? "").trim().replace(CONTROL_CHARS_GLOBAL, "").slice(0, MAX_ERROR_HINT_LENGTH);
}
