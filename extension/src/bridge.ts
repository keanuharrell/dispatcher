// The extension's side of the bridge: a state machine over the messages
// from the native host and the daemon. Chrome APIs are injected (Deps), so
// this runs under node:test.

import { originForUrl, originsFor, type HasAccess } from "./access.ts";
import { covers, entryFor, hostOf } from "./domains.ts";
import {
  PROTOCOL_VERSION,
  type Cookie,
  type FetchCommand,
  type FetchResult,
  type Incoming,
  type Outgoing,
  type PeerConfig,
  type WireError,
} from "./protocol.ts";

export type ConnectionState =
  | { kind: "connecting" }
  /** The native host isn't installed (or can't start). */
  | { kind: "not_installed"; detail: string }
  /** The native host runs, the daemon doesn't. */
  | { kind: "waiting"; detail: string }
  | { kind: "connected"; daemonVersion: string }
  /** The daemon refused this extension (untrusted id, protocol mismatch). */
  | { kind: "refused"; code: string; detail: string };

/** An error with a protocol error code, for `result` messages. */
export class BridgeFailure extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}

export interface Deps {
  post(message: Outgoing): void;
  extension: { id: string; version: string; userAgent: string };
  getCookies(domain: string): Promise<Cookie[]>;
  /** Runs fetch in a tab; throws a BridgeFailure (e.g. `no_tab`). */
  runFetch(command: FetchCommand): Promise<FetchResult>;
  /**
   * Whether Chrome granted host access to these patterns
   * (chrome.permissions.contains). Absent: always (tests, all-sites builds).
   */
  hasAccess?: HasAccess;
  /** The state or the configuration changed. */
  onChange(): void;
}

/** Cookie changes are sent at most this often per domain. */
export const COOKIE_DEBOUNCE_MS = 1000;
/** How long the popup's actions wait for the daemon. */
export const ACTION_TIMEOUT_MS = 30_000;

const EMPTY_CONFIG: PeerConfig = {
  domains: [],
  capture: { active: false, domains: [], max_body_bytes: 256 * 1024 },
};

/** The error for a site the user hasn't granted the extension access to. */
export function noHostAccess(site: string): BridgeFailure {
  return new BridgeFailure(
    "no_host_access",
    `the Dispatcher extension has no access to ${site}: open its popup on that site and click "Grant access"`,
  );
}

function toWireError(e: unknown): WireError {
  if (e instanceof BridgeFailure) return { code: e.code, message: e.message };
  return { code: "failed", message: e instanceof Error ? e.message : String(e) };
}

export class BridgeClient {
  state: ConnectionState = { kind: "connecting" };
  config: PeerConfig = EMPTY_CONFIG;
  private readonly deps: Deps;
  private nextId = 1;
  private readonly waiting = new Map<
    string,
    { resolve: (v: unknown) => void; reject: (e: BridgeFailure) => void }
  >();
  private cookieDomains = new Set<string>();
  private readonly cookieTimers = new Map<string, ReturnType<typeof setTimeout>>();

  constructor(deps: Deps) {
    this.deps = deps;
  }

  get connected(): boolean {
    return this.state.kind === "connected";
  }

  private setState(state: ConnectionState): void {
    this.state = state;
    this.deps.onChange();
  }

  private hello(): void {
    this.deps.post({
      type: "hello",
      protocol: PROTOCOL_VERSION,
      extension: {
        id: this.deps.extension.id,
        version: this.deps.extension.version,
        user_agent: this.deps.extension.userAgent,
      },
    });
  }

  /** The native port opened. */
  portOpened(): void {
    this.setState({ kind: "connecting" });
  }

  /** The native port closed; `detail` is chrome.runtime.lastError's message. */
  portClosed(detail: string | undefined): void {
    this.failWaiting("the native host disconnected");
    const missing = /not found|forbidden|not allowed|failed to start/i.test(detail ?? "");
    if (this.state.kind === "refused") return;
    this.setState(
      missing
        ? { kind: "not_installed", detail: detail ?? "native host not found" }
        : { kind: "waiting", detail: detail ?? "the native host exited" },
    );
  }

  private failWaiting(reason: string): void {
    for (const [, w] of this.waiting) w.reject(new BridgeFailure("disconnected", reason));
    this.waiting.clear();
  }

  /** Handles one message from the native port. */
  async handle(message: Incoming): Promise<void> {
    switch (message.type) {
      case "bridge":
        if (message.state === "connected") {
          // A daemon is there (perhaps a new one): introduce ourselves.
          this.hello();
        } else {
          this.failWaiting("the daemon went away");
          this.setState({ kind: "waiting", detail: message.detail ?? "the daemon is not running" });
        }
        return;
      case "welcome":
        if (message.protocol !== PROTOCOL_VERSION) {
          this.setState({
            kind: "refused",
            code: "protocol_mismatch",
            detail: `the daemon speaks protocol ${message.protocol}, this extension ${PROTOCOL_VERSION}`,
          });
          return;
        }
        this.state = { kind: "connected", daemonVersion: message.daemon.version };
        this.applyConfig(message.config, true);
        return;
      case "config":
        this.applyConfig({ domains: message.domains, capture: message.capture, consents: message.consents }, false);
        return;
      case "error":
        this.setState({ kind: "refused", code: message.code, detail: message.message });
        return;
      case "result": {
        const w = this.waiting.get(message.id);
        if (!w) return;
        this.waiting.delete(message.id);
        if (message.ok) w.resolve(message.result);
        else w.reject(new BridgeFailure(message.error?.code ?? "failed", message.error?.message ?? "failed"));
        return;
      }
      case "fetch":
        await this.answer(message.id, () => this.fetch(message));
        return;
      case "cookies.get":
        await this.answer(message.id, async () => {
          const entry = this.config.domains.find((d) => d.domain === message.domain);
          if (!entry?.cookies) {
            throw new BridgeFailure("not_allowed", `cookie sync is not allowed for ${message.domain}`);
          }
          if (!(await this.canRead(originsFor(message.domain)))) throw noHostAccess(message.domain);
          return { cookies: await this.cookiesFor(message.domain) };
        });
        return;
    }
  }

  private async answer(id: string, run: () => Promise<unknown>): Promise<void> {
    try {
      const result = await run();
      this.deps.post({ type: "result", id, ok: true, result });
    } catch (e) {
      this.deps.post({ type: "result", id, ok: false, error: toWireError(e) });
    }
  }

  private async fetch(command: FetchCommand): Promise<FetchResult> {
    // The daemon checked consent; check again so a bug there can't use the
    // session of a site the user never enabled.
    const host = hostOf(command.url);
    if (!host || !entryFor(this.config.domains, host)?.in_page) {
      throw new BridgeFailure("not_allowed", `in-page requests are not enabled for ${host ?? command.url}`);
    }
    const origin = originForUrl(command.url);
    if (!origin || !(await this.canRead([origin]))) throw noHostAccess(host);
    return this.deps.runFetch(command);
  }

  private async canRead(origins: string[]): Promise<boolean> {
    if (!this.deps.hasAccess) return true;
    try {
      return await this.deps.hasAccess(origins);
    } catch {
      return false;
    }
  }

  private async cookiesFor(domain: string): Promise<Cookie[]> {
    const all = await this.deps.getCookies(domain);
    return all.filter((c) => covers(domain, c.domain.replace(/^\./, "")));
  }

  private applyConfig(config: PeerConfig, initial: boolean): void {
    this.config = { ...config, consents: config.consents ?? [] };
    const allowed = new Set(config.domains.filter((d) => d.cookies).map((d) => d.domain));
    const added = [...allowed].filter((d) => initial || !this.cookieDomains.has(d));
    this.cookieDomains = allowed;
    this.deps.onChange();
    for (const domain of added) void this.syncCookies(domain);
  }

  /** Sends a snapshot of an allowed domain's cookies. */
  async syncCookies(domain: string): Promise<void> {
    if (!this.connected || !this.cookieDomains.has(domain)) return;
    // Without site access Chrome returns no cookies: sending that empty
    // list would wipe the stored ones. Wait for the user to grant access.
    if (!(await this.canRead(originsFor(domain)))) return;
    try {
      const cookies = await this.cookiesFor(domain);
      // Access may have been removed while reading: then the list is
      // empty or partial, so drop it rather than replace the stored jar.
      if (!(await this.canRead(originsFor(domain)))) return;
      this.deps.post({ type: "cookies", domain, cookies });
    } catch (e) {
      console.warn("dispatcher: cookie sync failed", domain, e);
    }
  }

  /** Chrome's granted site access changed: sync what just became readable. */
  accessChanged(): void {
    for (const domain of this.cookieDomains) void this.syncCookies(domain);
    this.deps.onChange();
  }

  /** A cookie changed in the browser: re-sync the allowed entries covering it, debounced. */
  cookieChanged(cookieDomain: string): void {
    const host = cookieDomain.replace(/^\./, "").toLowerCase();
    for (const domain of this.cookieDomains) {
      if (!covers(domain, host) && !covers(host, domain)) continue;
      if (this.cookieTimers.has(domain)) continue;
      this.cookieTimers.set(
        domain,
        setTimeout(() => {
          this.cookieTimers.delete(domain);
          void this.syncCookies(domain);
        }, COOKIE_DEBOUNCE_MS),
      );
    }
  }

  /** Asks the daemon to run a popup action; resolves with its output. */
  invoke(action: string, input: unknown): Promise<unknown> {
    if (!this.connected) {
      return Promise.reject(new BridgeFailure("not_connected", "not connected to the Dispatcher daemon"));
    }
    const id = `x${this.nextId++}`;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.waiting.delete(id)) reject(new BridgeFailure("timeout", "the daemon did not answer"));
      }, ACTION_TIMEOUT_MS);
      this.waiting.set(id, {
        resolve: (v) => {
          clearTimeout(timer);
          resolve(v);
        },
        reject: (e) => {
          clearTimeout(timer);
          reject(e);
        },
      });
      this.deps.post({ type: "action", id, action, input });
    });
  }

  /** Stops pending timers (tests, shutdown). */
  dispose(): void {
    for (const t of this.cookieTimers.values()) clearTimeout(t);
    this.cookieTimers.clear();
    this.failWaiting("closed");
  }
}
