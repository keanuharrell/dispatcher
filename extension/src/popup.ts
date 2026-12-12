// The toolbar popup: connection status, and toggles for the current tab's
// site. Every change is an action the daemon runs (browser.*), so the CLI,
// the app and agents see the same state. Turning something on for a site
// first asks Chrome for access to it (the click is the user gesture
// chrome.permissions.request needs); sites enabled elsewhere (the CLI, an
// approved agent) get a "Grant access" button.

import { ALL_SITES, missingSites, originsFor, originsForSites } from "./access.ts";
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
const access = el<HTMLElement>("access");
const accessNote = el<HTMLParagraphElement>("access-note");
const grant = el<HTMLButtonElement>("grant");

let host: string | undefined;
let last: PopupState | undefined;
let missing: string[] = [];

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
  void renderAccess(s);
}

async function renderAccess(s: PopupState): Promise<void> {
  const found = await missingSites(s.config, (origins) => chrome.permissions.contains({ origins }));
  if (s !== last) return; // a newer state is being rendered
  missing = found;
  access.hidden = found.length === 0;
  const sites = found.includes(ALL_SITES) ? "every site (capture without a filter)" : found.join(", ");
  accessNote.textContent = `Chrome hasn't given Dispatcher access to ${sites}. Until you grant it, nothing is read there.`;
}

/** Asks Chrome for access to `origins`; must run straight from a click. */
async function requestAccess(origins: string[], why: string): Promise<boolean> {
  try {
    if (await chrome.permissions.request({ origins })) return true;
    error.textContent = `Dispatcher needs access to the site to ${why}.`;
  } catch (e) {
    error.textContent = e instanceof Error ? e.message : String(e);
  }
  return false;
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

async function toggle(box: HTMLInputElement, allow: PopupAction, revoke: PopupAction, why: string): Promise<void> {
  const domain = settingDomain();
  if (!domain) return;
  error.textContent = "";
  if (box.checked && !(await requestAccess(originsFor(domain), why))) {
    box.checked = false;
    return;
  }
  await run(box.checked ? allow : revoke, { domain });
}

cookies.addEventListener("change", () => {
  void toggle(cookies, "browser.cookies.allow", "browser.cookies.revoke", "read its cookies");
});
inPage.addEventListener("change", () => {
  void toggle(inPage, "browser.in_page.allow", "browser.in_page.revoke", "run requests in its tabs");
});
capture.addEventListener("click", () => {
  if (last?.config.capture.active) {
    void run("browser.capture.stop", {});
    return;
  }
  const site = host;
  if (!site) return;
  error.textContent = "";
  void requestAccess(originsFor(site), "see its requests").then((ok) => {
    if (ok) void run("browser.capture.start", { domains: [site] });
  });
});
grant.addEventListener("click", () => {
  error.textContent = "";
  void requestAccess(originsForSites(missing), "use what you enabled for it").then(() => {
    if (last) render(last);
  });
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
