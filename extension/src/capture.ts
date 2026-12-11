// Capture: correlates chrome.webRequest events into RawCaptures and sends
// them in batches. No debugger, no content scripts. The daemon masks
// credentials on arrival; this side only filters and limits sizes.

import { hostOf, inFilter } from "./domains.ts";
import type { NameValue, PeerCapture, RawCapture } from "./protocol.ts";

/** The subset of chrome.webRequest details this module reads. */
export interface RequestDetails {
  requestId: string;
  url: string;
  method: string;
  type: string;
  timeStamp: number;
  initiator?: string;
  tabId: number;
  requestBody?: {
    raw?: { bytes?: ArrayBuffer }[];
    formData?: Record<string, string[]>;
    error?: string;
  } | null;
  requestHeaders?: { name: string; value?: string }[];
  responseHeaders?: { name: string; value?: string }[];
  statusCode?: number;
  error?: string;
}

/** How often batches are flushed. */
export const FLUSH_MS = 500;
/** Requests waiting for completion are dropped after this long. */
export const PENDING_TTL_MS = 120_000;

function headers(list: { name: string; value?: string }[] | undefined): NameValue[] {
  return (list ?? []).map((h) => ({ name: h.name, value: h.value ?? "" }));
}

function base64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

/** What `encodeBody` makes of a request body. */
export type EncodedBody =
  | { body: string; encoding: "utf8" | "base64" }
  /** The request had a body that isn't sent, and why. */
  | { omitted: string };

function tooLarge(size: number, maxBytes: number): { omitted: string } {
  const limit = maxBytes >= 1024 ? `${Math.floor(maxBytes / 1024)} KiB` : `${maxBytes}-byte`;
  return { omitted: `${size} bytes, larger than the ${limit} capture limit` };
}

/**
 * The request body as text (or base64 when it isn't UTF-8, e.g. gzip; the
 * daemon decodes `Content-Encoding`), if small enough. `undefined` when
 * there is no body.
 */
export function encodeBody(body: RequestDetails["requestBody"], maxBytes: number): EncodedBody | undefined {
  if (!body) return undefined;
  if (body.error) return { omitted: `the browser did not provide it (${body.error})` };
  if (body.formData) {
    const params = new URLSearchParams();
    for (const [name, values] of Object.entries(body.formData)) {
      for (const value of values) params.append(name, value);
    }
    const text = params.toString();
    return text.length <= maxBytes ? { body: text, encoding: "utf8" } : tooLarge(text.length, maxBytes);
  }
  const parts = (body.raw ?? []).map((p) => (p.bytes ? new Uint8Array(p.bytes) : undefined));
  if (parts.length === 0) return undefined;
  // A file upload part has no bytes: skip the body rather than send half.
  if (parts.some((p) => p === undefined)) return { omitted: "it contains a file upload" };
  const size = parts.reduce((n, p) => n + (p?.length ?? 0), 0);
  if (size > maxBytes) return tooLarge(size, maxBytes);
  const all = new Uint8Array(size);
  let offset = 0;
  for (const p of parts) {
    if (p) {
      all.set(p, offset);
      offset += p.length;
    }
  }
  try {
    return { body: new TextDecoder("utf-8", { fatal: true }).decode(all), encoding: "utf8" };
  } catch {
    return { body: base64(all), encoding: "base64" };
  }
}

interface Pending {
  capture: RawCapture;
  started: number;
}

/**
 * Collects webRequest events while capture is active. `send` receives each
 * batch; `extensionOrigin` (chrome-extension://<id>) traffic is skipped.
 */
export class CaptureRecorder {
  private config: PeerCapture = { active: false, domains: [], max_body_bytes: 256 * 1024 };
  private pending = new Map<string, Pending>();
  private ready: RawCapture[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;
  private readonly send: (batch: RawCapture[]) => void;
  private readonly extensionOrigin: string;
  /** Captures sent since capture last started. */
  sent = 0;

  constructor(send: (batch: RawCapture[]) => void, extensionOrigin: string) {
    this.send = send;
    this.extensionOrigin = extensionOrigin;
  }

  get active(): boolean {
    return this.config.active;
  }

  configure(config: PeerCapture): void {
    if (config.active && !this.config.active) this.sent = 0;
    this.config = config;
    if (!config.active) {
      this.pending.clear();
      this.flush();
    }
  }

  private wanted(d: RequestDetails): string | undefined {
    if (!this.config.active) return undefined;
    if (d.initiator?.startsWith(this.extensionOrigin) || d.initiator?.startsWith("chrome-extension://")) {
      return undefined;
    }
    const host = hostOf(d.url);
    if (!host || !inFilter(this.config.domains, host)) return undefined;
    return host;
  }

  onBeforeRequest(d: RequestDetails): void {
    if (!this.wanted(d)) return;
    const body = encodeBody(d.requestBody, this.config.max_body_bytes);
    const capture: RawCapture = {
      request_id: d.requestId,
      ts_ms: d.timeStamp,
      method: d.method,
      url: d.url,
      resource_type: d.type,
      request_headers: [],
      response_headers: [],
    };
    if (body && "omitted" in body) {
      capture.body_omitted = body.omitted;
    } else if (body) {
      capture.request_body = body.body;
      capture.body_encoding = body.encoding;
    }
    this.pending.set(d.requestId, { capture, started: d.timeStamp });
    this.expire(d.timeStamp);
  }

  onSendHeaders(d: RequestDetails): void {
    const p = this.pending.get(d.requestId);
    if (p) p.capture.request_headers = headers(d.requestHeaders);
  }

  onCompleted(d: RequestDetails, tabUrl?: string): void {
    this.finish(d, tabUrl, (c) => {
      if (d.statusCode !== undefined) c.status = d.statusCode;
      c.response_headers = headers(d.responseHeaders);
    });
  }

  onErrorOccurred(d: RequestDetails, tabUrl?: string): void {
    this.finish(d, tabUrl, (c) => {
      c.error = d.error ?? "failed";
    });
  }

  private finish(d: RequestDetails, tabUrl: string | undefined, apply: (c: RawCapture) => void): void {
    const p = this.pending.get(d.requestId);
    if (!p) return;
    this.pending.delete(d.requestId);
    apply(p.capture);
    p.capture.duration_ms = Math.max(0, d.timeStamp - p.started);
    if (tabUrl) p.capture.tab_url = tabUrl;
    this.ready.push(p.capture);
    this.schedule();
  }

  private expire(now: number): void {
    for (const [id, p] of this.pending) {
      if (now - p.started > PENDING_TTL_MS) this.pending.delete(id);
    }
  }

  private schedule(): void {
    if (this.timer !== undefined) return;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      this.flush();
    }, FLUSH_MS);
  }

  /** Sends what is ready now. */
  flush(): void {
    if (this.timer !== undefined) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
    if (this.ready.length === 0) return;
    const batch = this.ready;
    this.ready = [];
    this.sent += batch.length;
    this.send(batch);
  }
}
