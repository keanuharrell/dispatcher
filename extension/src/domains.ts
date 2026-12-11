// Domain matching, the same rules as the daemon's config.rs: an entry
// covers its host and every subdomain; the most specific entry wins.

import type { PeerDomain } from "./protocol.ts";

/** Whether the entry `domain` covers `host`. */
export function covers(domain: string, host: string): boolean {
  const d = domain.toLowerCase();
  const h = host.toLowerCase().replace(/\.$/, "");
  return h === d || h.endsWith(`.${d}`);
}

/** The most specific entry covering `host`. */
export function entryFor(domains: readonly PeerDomain[], host: string): PeerDomain | undefined {
  let best: PeerDomain | undefined;
  for (const entry of domains) {
    if (covers(entry.domain, host) && (!best || entry.domain.length > best.domain.length)) {
      best = entry;
    }
  }
  return best;
}

/** The lowercase host of an http(s) URL, or undefined. */
export function hostOf(url: string | undefined): string | undefined {
  if (!url) return undefined;
  try {
    const u = new URL(url);
    if (u.protocol !== "http:" && u.protocol !== "https:") return undefined;
    // IPv6 hosts keep their brackets, like the daemon's normalized form.
    return u.hostname.toLowerCase();
  } catch {
    return undefined;
  }
}

/** Whether `host` passes a capture filter (empty: every site). */
export function inFilter(filter: readonly string[], host: string): boolean {
  return filter.length === 0 || filter.some((d) => covers(d, host));
}
