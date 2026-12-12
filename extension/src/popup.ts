// The toolbar popup: connection status, and toggles for the current tab's
// site. Every change is an action the daemon runs (browser.*), so the CLI,
// the app and agents see the same state.

import { entryFor, hostOf } from "./domains.ts";
import type { PopupRequest, PopupResponse, PopupState, StateChanged } from "./messages.ts";
import type { PopupAction } from "./protocol.ts";

function el<T extends HTMLElement>(id: string): T {
  const found = document.getElementById(id);
  if (!found) throw new Error(`missing #${id}`);
  return found as T;
}

const status = el<HTMLDivElement>("status");
const detail = el<HTMLParagraphElement>("detail");
const startDaemon = el<HTMLButtonElement>("start-daemon");
const retry = el<HTMLButtonElement>("retry");
const site = el<HTMLElement>("site");
const siteName = el<HTMLSpanElement>("site-name");
const cookies = el<HTMLInputElement>("cookies");
const inPage = el<HTMLInputElement>("in-page");
const capture = el<HTMLButtonElement>("capture");
const captureNote = el<HTMLParagraphElement>("capture-note");
const error = el<HTMLParagraphElement>("error");

let host: string | undefined;
let last: PopupState | undefined;

function send(request: PopupRequest): Promise<PopupResponse> {
  return chrome.runtime.sendMessage(request);
}

function render(s: PopupState): void {
  last = s;
  const st = s.state;
  status.dataset.kind = st.kind;
  const labels: Record<typeof st.kind, string> = {
    connecting: "Connecting…",
    connected: "Connected to Dispatcher",
    waiting: "Daemon not running",
    not_installed: "Native host not installed",
    refused: "Refused by Dispatcher",
  };
  status.textContent = labels[st.kind];
  switch (st.kind) {
    case "connected":
      detail.textContent = `dispatch ${st.daemonVersion}`;
      break;
    case "waiting":
      detail.textContent = st.detail;
      break;
    case "not_installed":
      detail.textContent = "Run `dispatch browser install`, then retry.";
      break;
    case "refused":
      detail.textContent = st.detail;
      break;
    case "connecting":
      detail.textContent = "";
      break;
  }
  startDaemon.hidden = st.kind !== "waiting";
  retry.hidden = st.kind !== "not_installed" && st.kind !== "refused";

  const connected = st.kind === "connected";
  site.hidden = !host;
  if (host) {
    siteName.textContent = host;
    const entry = entryFor(s.config.domains, host);
    cookies.checked = entry?.cookies ?? false;
    inPage.checked = entry?.in_page ?? false;
    // An entry for a parent domain is changed where it was set.
    cookies.title = inPage.title = entry && entry.domain !== host ? `set for ${entry.domain}` : "";
  }
  cookies.disabled = inPage.disabled = capture.disabled = !connected;
  const active = s.config.capture.active;
  capture.textContent = active ? "Stop capture" : "Capture this site";
  capture.dataset.active = String(active);
  captureNote.textContent = active
    ? `Recording ${s.config.capture.domains.length ? s.config.capture.domains.join(", ") : "every site"} · ${s.captureSent} sent`
    : "";
}

async function run(action: PopupAction, input: unknown): Promise<void> {
  error.textContent = "";
  const response = await send({ type: "action", action, input });
  if (!response.ok) error.textContent = response.error;
  render(response.state);
}

function settingDomain(): string | undefined {
  if (!host || !last) return host;
  return entryFor(last.config.domains, host)?.domain ?? host;
}

cookies.addEventListener("change", () => {
  const domain = settingDomain();
  if (domain) void run(cookies.checked ? "browser.cookies.allow" : "browser.cookies.revoke", { domain });
});
inPage.addEventListener("change", () => {
  const domain = settingDomain();
  if (domain) void run(inPage.checked ? "browser.in_page.allow" : "browser.in_page.revoke", { domain });
});
capture.addEventListener("click", () => {
  if (last?.config.capture.active) void run("browser.capture.stop", {});
  else if (host) void run("browser.capture.start", { domains: [host] });
});
startDaemon.addEventListener("click", () => {
  void send({ type: "start_daemon" }).then((r) => render(r.state));
});
retry.addEventListener("click", () => {
  void send({ type: "reconnect" }).then((r) => render(r.state));
});

chrome.runtime.onMessage.addListener((message: StateChanged) => {
  if (message.type === "state_changed") render(message.state);
});

async function init(): Promise<void> {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  host = hostOf(tab?.url);
  const response = await send({ type: "get_state" });
  render(response.state);
}

void init();
