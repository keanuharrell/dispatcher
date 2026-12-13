// The service worker: the native port to Dispatcher, capture listeners,
// cookie watching and in-page fetch. Chrome only delivers events and data
// for sites the user granted access to (access.ts). The logic lives in bridge.ts and
// capture.ts; this file only wires Chrome's APIs to them.

import { BridgeClient, BridgeFailure } from "./bridge.ts";
import { CaptureRecorder, type RequestDetails } from "./capture.ts";
import { anyPending } from "./consents.ts";
import { toWireCookie } from "./cookies.ts";
import { MAX_RESPONSE_BYTES, hostPattern, pageFetch, pickTab } from "./fetch.ts";
import type { PopupRequest, PopupResponse, PopupState, StateChanged } from "./messages.ts";
import {
  NATIVE_HOST_NAME,
  POPUP_ACTIONS,
  type FetchCommand,
  type FetchResult,
  type Incoming,
  type Outgoing,
} from "./protocol.ts";

let port: chrome.runtime.Port | undefined;
let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
let backoffMs = 1000;

function post(message: Outgoing): void {
  try {
    port?.postMessage(message);
  } catch (e) {
    console.warn("dispatcher: cannot post to the native host", e);
  }
}

async function runFetch(command: FetchCommand): Promise<FetchResult> {
  const pattern = hostPattern(command.url);
  const tabs = pattern ? await chrome.tabs.query({ url: pattern }) : [];
  const tab = pickTab(tabs, command.url);
  if (tab?.id === undefined) {
    throw new BridgeFailure("no_tab", `no tab is open on ${new URL(command.url).origin}`);
  }
  const args = {
    url: command.url,
    method: command.method,
    headers: command.headers,
    redirect: command.redirect,
    max_body_bytes: MAX_RESPONSE_BYTES,
    ...(command.body_base64 !== undefined ? { body_base64: command.body_base64 } : {}),
    ...(command.timeout_ms !== undefined ? { timeout_ms: command.timeout_ms } : {}),
  };
  let injected: chrome.scripting.InjectionResult<Awaited<ReturnType<typeof pageFetch>>>[];
  try {
    injected = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: pageFetch,
      args: [args],
    });
  } catch (e) {
    throw new BridgeFailure("script_failed", `cannot run in the tab: ${e instanceof Error ? e.message : e}`);
  }
  const outcome = injected[0]?.result;
  if (!outcome) throw new BridgeFailure("script_failed", "the tab returned nothing");
  if (!outcome.ok) throw new BridgeFailure(outcome.error.code, outcome.error.message);
  return { ...outcome.result, tab_id: tab.id };
}

const client = new BridgeClient({
  post,
  extension: {
    id: chrome.runtime.id,
    version: chrome.runtime.getManifest().version,
    userAgent: navigator.userAgent,
  },
  async getCookies(domain) {
    const cookies = await chrome.cookies.getAll({ domain });
    return cookies.map(toWireCookie);
  },
  runFetch,
  hasAccess: (origins) => chrome.permissions.contains({ origins }),
  onChange() {
    recorder.configure(client.config.capture);
    if (client.state.kind === "connected") backoffMs = 1000;
    const message: StateChanged = { type: "state_changed", state: popupState() };
    // No popup open is fine.
    chrome.runtime.sendMessage(message).catch(() => {});
    void updateBadge();
  },
});

const recorder = new CaptureRecorder(
  (requests) => post({ type: "captured", requests }),
  `chrome-extension://${chrome.runtime.id}`,
);

function popupState(): PopupState {
  return {
    state: client.state,
    config: client.config,
    captureSent: recorder.sent,
    extensionId: chrome.runtime.id,
  };
}

async function updateBadge(): Promise<void> {
  const capturing = client.connected && client.config.capture.active;
  const off = client.state.kind !== "connected";
  // A consent change waits for confirmation in Dispatcher.
  const waiting = client.connected && anyPending(client.config.consents);
  const text = capturing ? "REC" : off ? "off" : waiting ? "?" : "";
  await chrome.action.setBadgeText({ text });
  await chrome.action.setBadgeBackgroundColor({ color: capturing ? "#d93025" : waiting ? "#f5d90a" : "#5f6368" });
}

function connect(): void {
  if (reconnectTimer !== undefined) {
    clearTimeout(reconnectTimer);
    reconnectTimer = undefined;
  }
  if (port) return;
  const opened = chrome.runtime.connectNative(NATIVE_HOST_NAME);
  port = opened;
  client.portOpened();
  opened.onMessage.addListener((message: Incoming) => {
    void client.handle(message);
  });
  opened.onDisconnect.addListener(() => {
    const detail = chrome.runtime.lastError?.message;
    if (port === opened) port = undefined;
    client.portClosed(detail);
    // Reconnect with backoff; slowly when the host isn't installed.
    const wait = client.state.kind === "not_installed" ? 30_000 : backoffMs;
    backoffMs = Math.min(backoffMs * 2, 60_000);
    reconnectTimer = setTimeout(connect, wait);
  });
}

// Listeners are registered at the top level so they survive service
// worker restarts. They do nothing unless capture is on, and Chrome fires
// them only for sites the user granted access to.
const filter: chrome.webRequest.RequestFilter = { urls: ["<all_urls>"], types: ["xmlhttprequest"] };
chrome.webRequest.onBeforeRequest.addListener(
  (d) => {
    recorder.onBeforeRequest(d as RequestDetails);
    return undefined;
  },
  filter,
  ["requestBody"],
);
chrome.webRequest.onSendHeaders.addListener((d) => recorder.onSendHeaders(d as RequestDetails), filter, [
  "requestHeaders",
]);
chrome.webRequest.onCompleted.addListener(
  (d) => recorder.onCompleted(d as RequestDetails, (d as RequestDetails).initiator),
  filter,
  ["responseHeaders"],
);
chrome.webRequest.onErrorOccurred.addListener((d) =>
  recorder.onErrorOccurred(d as RequestDetails, (d as RequestDetails).initiator),
  filter,
);

chrome.cookies.onChanged.addListener((info) => client.cookieChanged(info.cookie.domain));
chrome.permissions.onAdded.addListener(() => client.accessChanged());
chrome.permissions.onRemoved.addListener(() => client.accessChanged());

chrome.runtime.onMessage.addListener((request: PopupRequest, sender, respond: (r: PopupResponse) => void) => {
  // Only our own pages (the popup) talk to the worker.
  if (sender.id !== chrome.runtime.id) return false;
  switch (request.type) {
    case "get_state":
      respond({ ok: true, state: popupState() });
      return false;
    case "start_daemon":
      post({ type: "start_daemon" });
      respond({ ok: true, state: popupState() });
      return false;
    case "reconnect":
      backoffMs = 1000;
      connect();
      respond({ ok: true, state: popupState() });
      return false;
    case "action":
      if (!(POPUP_ACTIONS as readonly string[]).includes(request.action)) {
        respond({ ok: false, state: popupState(), error: `not allowed: ${request.action}` });
        return false;
      }
      client.invoke(request.action, request.input).then(
        (result) => respond({ ok: true, state: popupState(), result }),
        (e: unknown) =>
          respond({ ok: false, state: popupState(), error: e instanceof Error ? e.message : String(e) }),
      );
      return true; // responds asynchronously
  }
});

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
