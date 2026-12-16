// Fixed copy for connect/sign-in error codes shown on /login and /instances.
// The error code is the only query parameter the page trusts: messages and
// retry URLs are never reflected from the query string.

const CONNECT_ERROR_MESSAGES: Record<string, string> = {
  connect_failed: "Connection failed.",
  discovery_failed: "Instance discovery failed.",
  discovery_invalid: "The instance returned invalid discovery data.",
  discovery_unreachable: "Cannot reach the instance.",
  endpoint_origin_mismatch: "The instance endpoints point at another origin.",
  expired_state: "The connection request expired. Start again.",
  forbidden: "This connection belongs to another account.",
  identity_unavailable: "The instance did not describe the signed-in operator.",
  instance_claimed: "This instance is already connected to another console account.",
  instance_not_found: "Instance not found.",
  invalid_instance_url: "Enter a valid instance URL.",
  issuer_mismatch: "The instance issuer does not match its origin.",
  iss_mismatch: "The reply names another issuer. Start again.",
  missing_code: "The instance returned no authorization code.",
  offline_access_required: "Allow offline access so the console stays connected.",
  principal_mismatch: "This connection belongs to a different operator identity.",
  private_target: "This instance address is not a public destination.",
  rate_limited: "Too many sign-in attempts. Try again later.",
  signin_not_enabled:
    "This instance is connected to a console account but is not allowed to sign in. Sign in with your sign-in instance and enable it on the Account page.",
  state_binding_mismatch: "The connect reply is not bound to this browser. Start again.",
  stale_auth: "This verification is stale. Verify with your passkey again.",
  state_mismatch: "The connect reply was not for this request. Start again.",
  token_exchange_failed: "The instance rejected the token exchange.",
  token_exchange_invalid: "The instance returned an invalid token response.",
  token_exchange_unreachable: "Cannot reach the instance token endpoint.",
  unauthenticated: "Sign in to the console first.",
};

export function connectErrorMessage(code: string | null | undefined): string {
  if (typeof code !== "string" || code === "") {
    return "Connection failed.";
  }
  if (code.startsWith("oauth_")) {
    return "The instance declined the connection.";
  }
  return CONNECT_ERROR_MESSAGES[code] ?? "Connection failed.";
}
