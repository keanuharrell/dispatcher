// Consent changes the popup asked for and Dispatcher hasn't applied yet
// (ARCHITECTURE.md §8c, "Confirming consent from the popup"): turning on
// cookie sync, in-page requests or capture of every site waits for the
// user's confirmation in the Dispatcher app (or `dispatch approvals`).
// Pure, so it runs under node:test.

import { covers } from "./domains.ts";
import type { ConsentKind, PeerConsent, PendingResult } from "./protocol.ts";

/**
 * The consent of `kind` that matters for `host`: a pending one first, else
 * the newest ended one (denied, expired, failed). Capture consents have no
 * domain and match any host.
 */
export function consentFor(
  consents: readonly PeerConsent[] | undefined,
  kind: ConsentKind,
  host: string | undefined,
): PeerConsent | undefined {
  const matching = (consents ?? []).filter(
    (c) => c.kind === kind && (kind === "capture" || (host !== undefined && c.domain !== undefined && covers(c.domain, host))),
  );
  return matching.find((c) => c.state === "pending") ?? matching.sort((a, b) => b.created_ms - a.created_ms)[0];
}

/** `9:41`, `0:05`, or `0:00`. */
export function remaining(expiresMs: number, nowMs: number): string {
  const secs = Math.max(0, Math.ceil((expiresMs - nowMs) / 1000));
  return `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, "0")}`;
}

/** One line about a consent for the popup. */
export function consentNote(consent: PeerConsent, nowMs: number): string {
  switch (consent.state) {
    case "pending":
      return `Waiting for confirmation in Dispatcher · ${remaining(consent.expires_ms, nowMs)}`;
    case "denied":
      return "Declined in Dispatcher.";
    case "expired":
      return "Not confirmed in time. Turn it on again to retry.";
    case "failed":
      return `Confirmed, but it failed: ${consent.message ?? "unknown error"}`;
  }
}

/** Whether a popup action's answer says it waits for confirmation. */
export function isPending(result: unknown): result is PendingResult {
  return typeof result === "object" && result !== null && (result as { pending?: unknown }).pending === true;
}

/** Whether any consent waits for confirmation (the badge shows it). */
export function anyPending(consents: readonly PeerConsent[] | undefined): boolean {
  return (consents ?? []).some((c) => c.state === "pending");
}
