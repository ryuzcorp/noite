import { beforeEach, expect, test, vi } from "vite-plus/test";

const { stepUp } = vi.hoisted(() => ({ stepUp: vi.fn() }));
vi.mock("./auth-client.ts", () => ({ stepUpWithPasskey: stepUp }));

import { withFreshAuth } from "./step-up.ts";

beforeEach(() => {
  stepUp.mockReset();
});

function freshAuthError(): Error & { code: string } {
  return Object.assign(new Error("Verify with your passkey."), {
    code: "fresh_auth_required",
  });
}

test("runs once when the call succeeds", async () => {
  const run = vi.fn(async () => "ok");
  await expect(withFreshAuth(run)).resolves.toBe("ok");
  expect(run).toHaveBeenCalledTimes(1);
  expect(stepUp).not.toHaveBeenCalled();
});

test("steps up with a passkey and retries once on fresh_auth_required", async () => {
  stepUp.mockResolvedValue({ ok: true });
  const run = vi
    .fn<() => Promise<string>>()
    .mockRejectedValueOnce(freshAuthError())
    .mockResolvedValueOnce("done");
  await expect(withFreshAuth(run)).resolves.toBe("done");
  expect(stepUp).toHaveBeenCalledTimes(1);
  expect(run).toHaveBeenCalledTimes(2);
});

test("does not retry more than once and surfaces a failed step-up", async () => {
  stepUp.mockResolvedValue({ ok: false, message: "Passkey cancelled." });
  const run = vi.fn<() => Promise<string>>().mockRejectedValue(freshAuthError());
  await expect(withFreshAuth(run)).rejects.toThrow("Passkey cancelled.");
  expect(run).toHaveBeenCalledTimes(1);

  stepUp.mockResolvedValue({ ok: true });
  const alwaysFresh = vi.fn<() => Promise<string>>().mockRejectedValue(freshAuthError());
  await expect(withFreshAuth(alwaysFresh)).rejects.toMatchObject({ code: "fresh_auth_required" });
  expect(alwaysFresh).toHaveBeenCalledTimes(2);
});

test("propagates non-fresh errors without a step-up", async () => {
  const run = vi.fn<() => Promise<string>>().mockRejectedValue({ code: "forbidden" });
  await expect(withFreshAuth(run)).rejects.toMatchObject({ code: "forbidden" });
  expect(stepUp).not.toHaveBeenCalled();
  expect(run).toHaveBeenCalledTimes(1);
});
