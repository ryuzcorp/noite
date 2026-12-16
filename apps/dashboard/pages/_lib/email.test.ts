import { expect, test } from "vite-plus/test";

import {
  defaultSender,
  emailDestinationAddedAt,
  emailDomainAddedAt,
  emailDomainTxtRecord,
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

test("emailDestinationAddedAt picks the earliest retained log for the address", () => {
  const logs = [
    {
      timestamp: "2026-12-16T10:05:00Z",
      direction: "sent",
      operationId: "op-2",
      recipient: "Alice@Example.com",
      status: "verification_sent",
      errorCode: null,
      providerReference: null,
    },
    {
      timestamp: "2026-12-16T10:00:00Z",
      direction: "sent",
      operationId: "op-1",
      recipient: "alice@example.com",
      status: "verification_sent",
      errorCode: null,
      providerReference: null,
    },
  ];
  expect(emailDestinationAddedAt("alice@example.com", logs)).toBe("2026-12-16T10:00:00Z");
  expect(emailDestinationAddedAt("bob@example.com", logs)).toBeNull();
  expect(emailDestinationAddedAt("alice@example.com", null)).toBeNull();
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
