// Fixed copy for connect/sign-in error codes shown on /login and /instances.
// The error code is the only query parameter the page trusts: messages and
// retry URLs are never reflected from the query string.

const CONNECT_ERROR_MESSAGES: Record<string, string> = {
  connect_failed: "Could not connect. Try again.",
  discovery_failed: "Could not find Noite at that address. Check the address and try again.",
  discovery_invalid:
    "That address did not answer like a Noite instance. Check the address and try again.",
  discovery_unreachable: "Could not reach the instance. Check that it is running and try again.",
  endpoint_origin_mismatch:
    "That instance sends sign-in to another site. Check the instance address and try again.",
  expired_state: "This request expired. Start again.",
  forbidden: "This connection belongs to another account.",
  identity_unavailable:
    "The instance did not say who is signed in. Sign in on the instance and try again.",
  instance_claimed: "This instance is already connected to another console account.",
  instance_not_found: "Instance not found.",
  invalid_instance_url: "Enter a valid instance address.",
  issuer_mismatch:
    "That address did not answer like a Noite instance. Check the address and try again.",
  iss_mismatch: "The instance replied with a different address. Start again.",
  missing_code: "The instance did not finish sign-in. Try again.",
  offline_access_required:
    "Allow the console to keep you signed in, then approve the connection again.",
  principal_mismatch: "That sign-in belongs to a different user. Try again.",
  private_target: "That address is not reachable from the internet. Use a public instance address.",
  rate_limited: "Too many sign-in attempts. Try again later.",
  signin_not_enabled:
    "This instance is not allowed to sign in. Sign in with an enabled instance and turn it on under Instances.",
  state_binding_mismatch:
    "This sign-in was started in another window or browser. Start again here.",
  stale_auth: "Your verification expired. Approve with your passkey again.",
  state_mismatch: "This sign-in request did not match. Start again.",
  token_exchange_failed: "The instance did not complete sign-in. Try again.",
  token_exchange_invalid: "The instance gave an unexpected answer. Try again.",
  token_exchange_unreachable: "Could not reach the instance to finish sign-in. Try again.",
  unauthenticated: "Sign in to the console first.",
};

export function connectErrorMessage(code: string | null | undefined): string {
  if (typeof code !== "string" || code === "") {
    return "Could not connect. Try again.";
  }
  if (code.startsWith("oauth_")) {
    return "The instance declined the connection. Approve it on the instance and try again.";
  }
  return CONNECT_ERROR_MESSAGES[code] ?? "Could not connect. Try again.";
}
