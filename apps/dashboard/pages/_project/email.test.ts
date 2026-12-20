import { expect, test } from "vite-plus/test";

import {
  defaultSender,
  emailDomainAddedAt,
  emailDomainTxtRecord,
  emailLogStateLabel,
  emailStatusLabel,
  instanceRecipientPolicyText,
  recipientPolicyLabel,
  usagePercent,
} from "./email.ts";

test("defaultSender uses the project slug and shared mail domain", () => {
  expect(
    defaultSender({ sharedDomain: "mail.example.com", domains: { projectSlug: "acme-web" } }),
  ).toBe("acme-web+noreply@mail.example.com");
});

test("recipient policy labels cover verified and any", () => {
  expect(recipientPolicyLabel("verified")).toBe("Only verified recipients");
  expect(recipientPolicyLabel("any")).toBe("Any recipient");
  expect(instanceRecipientPolicyText("verified")).toBe("verified recipients only");
  expect(instanceRecipientPolicyText("any")).toBe("any recipient");
});

test("emailDomainTxtRecord formats the server verification record and falls back to the challenge host", () => {
  expect(
    emailDomainTxtRecord({
      domain: "brand.example",
      verification: {
        type: "TXT",
        name: " _noite-email.brand.example ",
        value: " noite-email-verify=abc ",
      },
    }),
  ).toEqual({
    type: "TXT",
    name: "_noite-email.brand.example",
    value: "noite-email-verify=abc",
  });
  expect(emailDomainTxtRecord({ domain: "brand.example" })).toEqual({
    type: "TXT",
    name: "_noite-email.brand.example",
    value: "",
  });
});

test("email status labels map ready and pending to the console wording", () => {
  expect(emailStatusLabel("ready")).toBe("Verified");
  expect(emailStatusLabel("verified")).toBe("Verified");
  expect(emailStatusLabel("pending")).toBe("Pending");
  expect(emailStatusLabel("failed")).toBe("Failed");
});

test("usagePercent clamps the monthly allowance bar to 0..100", () => {
  expect(usagePercent(0, 200)).toBe(0);
  expect(usagePercent(50, 200)).toBe(25);
  expect(usagePercent(300, 200)).toBe(100);
  expect(usagePercent(3, 0)).toBe(0);
});

test("email log state labels cover every runner status", () => {
  expect(emailLogStateLabel("verification_pending")).toBe("Verification pending");
  expect(emailLogStateLabel("verification_sent")).toBe("Verification sent");
  expect(emailLogStateLabel("verification_failed")).toBe("Verification failed");
  expect(emailLogStateLabel("attempt_started")).toBe("Sending");
  expect(emailLogStateLabel("provider_accepted")).toBe("Accepted");
  expect(emailLogStateLabel("rejected")).toBe("Rejected");
  expect(emailLogStateLabel("failed")).toBe("Failed");
  expect(emailLogStateLabel("outcome_unknown")).toBe("Unknown");
  expect(emailLogStateLabel("")).toBe("Unknown");
});

test("emailDomainAddedAt prefers the outbound readiness timestamp", () => {
  expect(
    emailDomainAddedAt({
      domain: "brand.example",
      status: "ready",
      readiness: {
        outbound: { status: "ready", observedAt: "2026-12-01T10:00:00Z" },
        management: { status: "ready", observedAt: "2026-11-01T10:00:00Z" },
      },
    }),
  ).toBe("2026-12-01T10:00:00Z");
  expect(emailDomainAddedAt({ domain: "brand.example", status: "pending" })).toBeNull();
});
