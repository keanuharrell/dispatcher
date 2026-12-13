// The bridge protocol, version 1 (ARCHITECTURE.md §8c, "Message protocol").
// Mirrors crates/dispatcher-browser/src/wire.rs.

export const PROTOCOL_VERSION = 1;
export const NATIVE_HOST_NAME = "rs.dispatche.dispatcher";

export interface NameValue {
  name: string;
  value: string;
}

export interface PeerDomain {
  domain: string;
  cookies: boolean;
  in_page: boolean;
}

export interface PeerCapture {
  active: boolean;
  /** Empty: every site. */
  domains: string[];
  max_body_bytes: number;
}

export type ConsentKind = "cookies" | "in_page" | "impersonate" | "agents" | "page_auth" | "capture";

/**
 * A consent change the popup asked for, waiting for the user's confirmation
 * in Dispatcher, or recently denied, expired or failed (ARCHITECTURE.md §8c,
 * "Confirming consent from the popup"). Applied ones leave the list.
 */
export interface PeerConsent {
  /** The approval's id (`dispatch approvals allow <id>`). */
  id: string;
  kind: ConsentKind;
  action: string;
  domain?: string;
  /** A capture of several sites. */
  domains?: string[];
  state: "pending" | "denied" | "expired" | "failed";
  message?: string;
  created_ms: number;
  expires_ms: number;
}

export interface PeerConfig {
  domains: PeerDomain[];
  capture: PeerCapture;
  /** Absent when empty. */
  consents?: PeerConsent[];
}

/** A popup action's answer when it waits for confirmation in Dispatcher. */
export interface PendingResult {
  pending: true;
  consent: PeerConsent;
}

export interface WireError {
  code: string;
  message: string;
}

export interface FetchCommand {
  type: "fetch";
  id: string;
  url: string;
  method: string;
  headers: NameValue[];
  body_base64?: string;
  timeout_ms?: number;
  redirect: "follow" | "manual";
}

export interface FetchResult {
  status: number;
  status_text: string;
  url: string;
  redirected: boolean;
  headers: NameValue[];
  body_base64: string;
  body_truncated: boolean;
  duration_ms: number;
  tab_id?: number;
}

export interface Cookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  secure: boolean;
  http_only: boolean;
  same_site?: string;
  /** Unix seconds; absent for session cookies. */
  expires?: number;
}

export interface RawCapture {
  request_id: string;
  ts_ms: number;
  method: string;
  url: string;
  tab_url?: string;
  resource_type: string;
  request_headers: NameValue[];
  request_body?: string;
  body_encoding?: "utf8" | "base64";
  /** Why the request's body was not sent (too large, a file part, …). */
  body_omitted?: string;
  status?: number;
  response_headers: NameValue[];
  error?: string;
  duration_ms?: number;
}

/** Messages the extension receives (from the daemon or the native host). */
export type Incoming =
  | { type: "bridge"; state: "connected" | "waiting"; detail?: string }
  | { type: "welcome"; protocol: number; daemon: { version: string }; config: PeerConfig }
  | ({ type: "config" } & PeerConfig)
  | FetchCommand
  | { type: "cookies.get"; id: string; domain: string }
  | { type: "result"; id: string; ok: boolean; result?: unknown; error?: WireError }
  | { type: "error"; code: string; message: string };

/** Messages the extension sends. */
export type Outgoing =
  | {
      type: "hello";
      protocol: number;
      extension: { id: string; version: string; user_agent: string };
    }
  | { type: "captured"; requests: RawCapture[] }
  | { type: "cookies"; domain: string; cookies: Cookie[] }
  | { type: "result"; id: string; ok: true; result: unknown }
  | { type: "result"; id: string; ok: false; error: WireError }
  | { type: "action"; id: string; action: string; input: unknown }
  | { type: "start_daemon" };

/** Actions the popup may ask the daemon to run (the daemon checks too). */
export const POPUP_ACTIONS = [
  "browser.cookies.allow",
  "browser.cookies.revoke",
  "browser.in_page.allow",
  "browser.in_page.revoke",
  "browser.capture.start",
  "browser.capture.stop",
  "browser.capture.groups",
  "browser.capture.import",
] as const;
export type PopupAction = (typeof POPUP_ACTIONS)[number];
