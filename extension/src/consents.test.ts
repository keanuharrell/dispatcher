import assert from "node:assert/strict";
import { test } from "node:test";

import { anyPending, consentFor, consentNote, isPending, remaining } from "./consents.ts";
import type { PeerConsent } from "./protocol.ts";

function consent(over: Partial<PeerConsent>): PeerConsent {
  return {
    id: "a1",
    kind: "cookies",
    action: "browser.cookies.allow",
    domain: "example.com",
    state: "pending",
    created_ms: 1_000,
    expires_ms: 601_000,
    ...over,
  };
}

test("the consent for a site covers subdomains, pending first", () => {
  const list = [
    consent({ id: "old", state: "expired", created_ms: 1 }),
    consent({ id: "now", state: "pending", created_ms: 0 }),
    consent({ id: "other", domain: "other.org" }),
    consent({ id: "cap", kind: "capture", domain: undefined, action: "browser.capture.start" }),
  ];
  assert.equal(consentFor(list, "cookies", "app.example.com")?.id, "now");
  assert.equal(consentFor(list, "cookies", "nope.io"), undefined);
  assert.equal(consentFor(list, "in_page", "example.com"), undefined);
  assert.equal(consentFor(list, "capture", "anything.io")?.id, "cap");
  assert.equal(consentFor(undefined, "cookies", "example.com"), undefined);
  const ended = [consent({ id: "a", state: "denied", created_ms: 1 }), consent({ id: "b", state: "expired", created_ms: 2 })];
  assert.equal(consentFor(ended, "cookies", "example.com")?.id, "b");
});

test("notes say what to do", () => {
  assert.equal(remaining(601_000, 1_000), "10:00");
  assert.equal(remaining(5_500, 1_000), "0:05");
  assert.equal(remaining(0, 1_000), "0:00");
  assert.match(consentNote(consent({}), 1_000), /Waiting for confirmation in Dispatcher · 10:00/);
  assert.match(consentNote(consent({ state: "denied" }), 0), /Declined/);
  assert.match(consentNote(consent({ state: "expired" }), 0), /Not confirmed in time/);
  assert.match(consentNote(consent({ state: "failed", message: "disk full" }), 0), /disk full/);
});

test("pending answers and the badge", () => {
  assert.ok(isPending({ pending: true, consent: consent({}) }));
  assert.ok(!isPending({ domain: "example.com" }));
  assert.ok(!isPending(null));
  assert.ok(anyPending([consent({})]));
  assert.ok(!anyPending([consent({ state: "denied" })]));
  assert.ok(!anyPending(undefined));
});
