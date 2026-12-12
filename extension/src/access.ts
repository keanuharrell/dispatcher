// Site access (ARCHITECTURE.md §8c, "Site access"). The extension has no
// host access at install time: `<all_urls>` is only an optional host
// permission. The popup asks Chrome for access to a site when the user
// turns something on for it (a click is required for
// chrome.permissions.request), and these helpers say which sites the
// current configuration needs that Chrome hasn't granted yet.

import type { PeerConfig } from "./protocol.ts";

/** The optional host permission that covers every site. */
export const ALL_SITES = "<all_urls>";

/** Checks whether Chrome granted every pattern (chrome.permissions.contains). */
export type HasAccess = (origins: string[]) => Promise<boolean>;

function isIpLiteral(host: string): boolean {
  return host.startsWith("[") || /^\d{1,3}(\.\d{1,3}){3}$/.test(host);
}

/**
 * Match patterns for a browser.toml domain: the host and its subdomains
 * (an entry covers both), on http and https, any port. An IP address has
 * no subdomains.
 */
export function originsFor(domain: string): string[] {
  const d = domain.trim().toLowerCase().replace(/^\./, "").replace(/\.$/, "");
  return isIpLiteral(d) ? [`*://${d}/*`] : [`*://${d}/*`, `*://*.${d}/*`];
}

/**
 * The pattern a request to `url` needs: its own scheme and host, so a grant
 * made in Chrome's site-access menu (`https://host/*`) is enough too.
 * Undefined for anything but http(s).
 */
export function originForUrl(url: string): string | undefined {
  try {
    const u = new URL(url);
    if (u.protocol !== "http:" && u.protocol !== "https:") return undefined;
    return `${u.protocol}//${u.hostname.toLowerCase()}/*`;
  } catch {
    return undefined;
  }
}

/**
 * The sites the configuration uses: domains with cookie sync or in-page
 * requests on, and the capture filter while capture runs. `ALL_SITES` when
 * capture runs without a filter (every site).
 */
export function wantedSites(config: PeerConfig): string[] {
  const sites = new Set<string>();
  for (const d of config.domains) {
    if (d.cookies || d.in_page) sites.add(d.domain);
  }
  if (config.capture.active) {
    if (config.capture.domains.length === 0) return [ALL_SITES];
    for (const d of config.capture.domains) sites.add(d);
  }
  return [...sites].sort();
}

/** The patterns to request for `sites` (as returned by wantedSites). */
export function originsForSites(sites: readonly string[]): string[] {
  if (sites.includes(ALL_SITES)) return [ALL_SITES];
  return [...new Set(sites.flatMap(originsFor))];
}

/** The sites of `config` that Chrome hasn't granted access to. */
export async function missingSites(config: PeerConfig, has: HasAccess): Promise<string[]> {
  const missing: string[] = [];
  for (const site of wantedSites(config)) {
    const origins = site === ALL_SITES ? [ALL_SITES] : originsFor(site);
    if (!(await has(origins))) missing.push(site);
  }
  return missing;
}
