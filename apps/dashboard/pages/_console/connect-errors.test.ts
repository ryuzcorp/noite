import { expect, test } from "vite-plus/test";

import { connectErrorMessage } from "./connect-errors.ts";

test("maps connect error codes to fixed copy and never echoes unknown input", () => {
  expect(connectErrorMessage("state_mismatch")).toBe(
    "This sign-in request did not match. Start again.",
  );
  expect(connectErrorMessage("private_target")).toBe(
    "That address is not reachable from the internet. Use a public instance address.",
  );
  expect(connectErrorMessage("oauth_access_denied")).toBe(
    "The instance declined the connection. Approve it on the instance and try again.",
  );
  expect(connectErrorMessage("<script>alert(1)</script>")).toBe("Could not connect. Try again.");
  expect(connectErrorMessage("")).toBe("Could not connect. Try again.");
  expect(connectErrorMessage(null)).toBe("Could not connect. Try again.");
});
