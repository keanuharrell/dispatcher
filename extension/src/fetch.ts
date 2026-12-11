// In-page requests: pick a tab of the target origin and run fetch inside it
// with chrome.scripting.executeScript (ARCHITECTURE.md §8c, "In-page
// transport").

import type { FetchResult, NameValue, WireError } from "./protocol.ts";

/** In-page response bodies are cut at this size (base64 must fit 64 MiB). */
export const MAX_RESPONSE_BYTES = 32 * 1024 * 1024;

export interface PageFetchArgs {
  url: string;
  method: string;
  headers: NameValue[];
  body_base64?: string;
  timeout_ms?: number;
  redirect: "follow" | "manual";
  max_body_bytes: number;
}

export type PageFetchOutcome = { ok: true; result: FetchResult } | { ok: false; error: WireError };

/**
 * Runs inside the page, in the extension's isolated world: the page can't
 * patch this `fetch`, which is still same-origin with the page and sends its
 * cookies. executeScript serializes this function's source, so it must not
 * use anything from the module around it. It never throws.
 */
export async function pageFetch(args: PageFetchArgs): Promise<PageFetchOutcome> {
  const started = performance.now();
  const controller = new AbortController();
  const timer =
    args.timeout_ms !== undefined ? setTimeout(() => controller.abort(), args.timeout_ms) : undefined;
  try {
    let body: Uint8Array | undefined;
    if (args.body_base64 !== undefined) {
      const binary = atob(args.body_base64);
      body = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) body[i] = binary.charCodeAt(i);
    }
    const headers = new Headers();
    for (const h of args.headers) {
      try {
        headers.append(h.name, h.value);
      } catch {
        // A header fetch forbids (Cookie, Host, …) or an invalid one: skip.
      }
    }
    const init: RequestInit = {
      method: args.method,
      headers,
      redirect: args.redirect,
      credentials: "include",
      signal: controller.signal,
    };
    if (body !== undefined && args.method !== "GET" && args.method !== "HEAD") {
      init.body = body as BodyInit;
    }
    const response = await fetch(args.url, init);
    const bytes = new Uint8Array(await response.arrayBuffer());
    const truncated = bytes.length > args.max_body_bytes;
    const kept = truncated ? bytes.subarray(0, args.max_body_bytes) : bytes;
    let binary = "";
    for (let i = 0; i < kept.length; i += 0x8000) {
      binary += String.fromCharCode(...kept.subarray(i, i + 0x8000));
    }
    const out: NameValue[] = [];
    response.headers.forEach((value, name) => out.push({ name, value }));
    return {
      ok: true,
      result: {
        status: response.status,
        status_text: response.statusText,
        url: response.url || args.url,
        redirected: response.redirected,
        headers: out,
        body_base64: btoa(binary),
        body_truncated: truncated,
        duration_ms: performance.now() - started,
      },
    };
  } catch (e) {
    const name = e instanceof Error ? e.name : "";
    const message = e instanceof Error ? e.message : String(e);
    if (name === "AbortError") {
      return { ok: false, error: { code: "timeout", message: `no response within ${args.timeout_ms} ms` } };
    }
    // TypeError: network failure or CORS; the page's console has details.
    return { ok: false, error: { code: "fetch_failed", message: `${name || "Error"}: ${message}` } };
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

/** The subset of chrome.tabs.Tab this module reads. */
export interface TabLike {
  id?: number;
  url?: string;
  active?: boolean;
  lastAccessed?: number;
  discarded?: boolean;
}

/** The best tab for `url`'s origin: active first, then the most recently used. */
export function pickTab<T extends TabLike>(tabs: readonly T[], url: string): T | undefined {
  let origin: string;
  try {
    origin = new URL(url).origin;
  } catch {
    return undefined;
  }
  const matching = tabs.filter((t) => {
    if (t.id === undefined || t.discarded || !t.url) return false;
    try {
      return new URL(t.url).origin === origin;
    } catch {
      return false;
    }
  });
  matching.sort(
    (a, b) => Number(b.active ?? false) - Number(a.active ?? false) || (b.lastAccessed ?? 0) - (a.lastAccessed ?? 0),
  );
  return matching[0];
}

/** A match pattern for every tab on `url`'s host (patterns ignore ports). */
export function hostPattern(url: string): string | undefined {
  try {
    const u = new URL(url);
    return `*://${u.hostname}/*`;
  } catch {
    return undefined;
  }
}
