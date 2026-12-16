import { expect, test } from "vite-plus/test";

import { connectErrorMessage } from "./connect-errors.ts";

test("maps connect error codes to fixed copy and never echoes unknown input", () => {
  expect(connectErrorMessage("state_mismatch")).toBe(
    "The connect reply was not for this request. Start again.",
  );
  expect(connectErrorMessage("private_target")).toBe(
    "This instance address is not a public destination.",
  );
  expect(connectErrorMessage("oauth_access_denied")).toBe("The instance declined the connection.");
  expect(connectErrorMessage("<script>alert(1)</script>")).toBe("Connection failed.");
  expect(connectErrorMessage("")).toBe("Connection failed.");
  expect(connectErrorMessage(null)).toBe("Connection failed.");
});
