// The toolbar popup: connection status, and toggles for the current tab's
// site. Every change is an action the daemon runs (browser.*), so the CLI,
// the app and agents see the same state. Turning something on for a site
// first asks Chrome for access to it (the click is the user gesture
// chrome.permissions.request needs); sites enabled elsewhere (the CLI, an
// approved agent) get a "Grant access" button. Below the capture button,
// the captured endpoints (browser.capture.groups) can be saved to a
// workspace in one click (browser.capture.import).
//
// Turning something on (cookie sync, in-page requests) doesn't apply at
// once: the daemon asks the user to confirm it in the Dispatcher app (or
// `dispatch approvals`), since it can't tell this popup from another program
// speaking the bridge protocol. The popup shows "Waiting for confirmation in
// Dispatcher" with a countdown, and what happened if it was declined or
// expired. Turning things off applies at once.

import { ALL_SITES, missingSites, originsFor, originsForSites, wantedSites } from "./access.ts";
import { type GroupsOutput, type ImportOutput, importInput, importSummary, noiseNote, rows } from "./captured.ts";
import { anyPending, consentFor, consentNote } from "./consents.ts";
import { covers, entryFor, hostOf } from "./domains.ts";
import type { PopupRequest, PopupResponse, PopupState, StateChanged } from "./messages.ts";
import type { PeerConsent, PopupAction } from "./protocol.ts";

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
const cookiesConsent = el<HTMLParagraphElement>("cookies-consent");
const inPageConsent = el<HTMLParagraphElement>("in-page-consent");
const captureConsent = el<HTMLParagraphElement>("capture-consent");
const confirm = el<HTMLDivElement>("confirm");
const error = el<HTMLParagraphElement>("error");
const access = el<HTMLElement>("access");
const accessNote = el<HTMLParagraphElement>("access-note");
const grant = el<HTMLButtonElement>("grant");
const captured = el<HTMLDivElement>("captured");
const capturedCount = el<HTMLSpanElement>("captured-count");
const groupList = el<HTMLUListElement>("groups");
const noise = el<HTMLParagraphElement>("noise");
const workspaceRow = el<HTMLLabelElement>("workspace-row");
const workspaceSelect = el<HTMLSelectElement>("workspace");
const useSession = el<HTMLInputElement>("use-session");
const save = el<HTMLButtonElement>("save");
const saved = el<HTMLParagraphElement>("saved");
const savedNotes = el<HTMLUListElement>("saved-notes");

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
  const now = Date.now();
  let waiting = false;
  if (host) {
    siteName.textContent = host;
    const entry = entryFor(s.config.domains, host);
    const cookieAsk = consentFor(s.config.consents, "cookies", host);
    const inPageAsk = consentFor(s.config.consents, "in_page", host);
    // A pending change shows as on (what the user asked for), with a note.
    cookies.checked = (entry?.cookies ?? false) || cookieAsk?.state === "pending";
    inPage.checked = (entry?.in_page ?? false) || inPageAsk?.state === "pending";
    showConsent(cookiesConsent, entry?.cookies ? undefined : cookieAsk, now);
    showConsent(inPageConsent, entry?.in_page ? undefined : inPageAsk, now);
    waiting = cookieAsk?.state === "pending" || inPageAsk?.state === "pending";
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
  const captureAsk = consentFor(s.config.consents, "capture", host);
  showConsent(captureConsent, captureAsk, now);
  waiting ||= captureAsk?.state === "pending";
  confirm.hidden = !waiting;
  // The countdown ticks while something waits.
  clearTimeout(tick);
  if (anyPending(s.config.consents)) {
    tick = setTimeout(() => {
      if (last === s) render(s);
    }, 1000);
  }
  void renderAccess(s);
  scheduleGroups(s);
}

let tick: ReturnType<typeof setTimeout> | undefined;

/** A consent's note under its toggle (nothing when there is none). */
function showConsent(note: HTMLElement, consent: PeerConsent | undefined, now: number): void {
  note.textContent = consent ? consentNote(consent, now) : "";
  note.dataset.state = consent?.state ?? "";
  note.title = consent?.state === "pending" ? `dispatch approvals allow ${consent.id}` : (consent?.message ?? "");
}

// --- captured endpoints ---------------------------------------------------

let groups: GroupsOutput | undefined;
/** Keys the user unticked; new endpoints arrive ticked. */
const unticked = new Set<string>();
let groupsTimer: ReturnType<typeof setTimeout> | undefined;
let lastSent = -1;

/** Refreshes the list when the popup opens and as captures arrive. */
function scheduleGroups(s: PopupState): void {
  if (s.state.kind !== "connected" || !host) {
    captured.hidden = true;
    return;
  }
  if (s.captureSent === lastSent && groups) return;
  lastSent = s.captureSent;
  clearTimeout(groupsTimer);
  groupsTimer = setTimeout(() => void loadGroups(), groups ? 400 : 0);
}

async function loadGroups(): Promise<void> {
  if (!host) return;
  const response = await send({ type: "action", action: "browser.capture.groups", input: { site: host } });
  if (!response.ok) {
    captured.hidden = true;
    return;
  }
  groups = response.result as GroupsOutput;
  renderGroups();
}

function renderGroups(): void {
  if (!groups) return;
  const list = rows(groups);
  captured.hidden = list.length === 0 && !saved.textContent;
  capturedCount.textContent = list.length ? `${list.length} endpoint${list.length === 1 ? "" : "s"}` : "";
  groupList.replaceChildren(
    ...list.map((row) => {
      const li = document.createElement("li");
      const label = document.createElement("label");
      const box = document.createElement("input");
      box.type = "checkbox";
      box.checked = !unticked.has(row.key);
      box.addEventListener("change", () => {
        if (box.checked) unticked.delete(row.key);
        else unticked.add(row.key);
        save.disabled = picked().length === 0 || !workspaceReady();
      });
      const path = document.createElement("span");
      path.className = "path";
      path.textContent = row.label;
      path.title = row.key;
      const count = document.createElement("span");
      count.className = "count";
      count.textContent = row.detail;
      label.append(box, path);
      if (row.credentials) {
        const key = document.createElement("span");
        key.className = "key";
        key.textContent = "⚿";
        key.title = "Sends a credential header: saved as a {{variable}} you set yourself";
        label.append(key);
      }
      label.append(count);
      li.append(label);
      return li;
    }),
  );
  noise.textContent = noiseNote(groups.noise);
  const spaces = groups.workspaces;
  const current = workspaceSelect.value;
  workspaceSelect.replaceChildren(
    ...spaces.map((w) => {
      const option = document.createElement("option");
      option.value = w.id;
      option.textContent = w.name;
      option.title = w.root;
      return option;
    }),
  );
  if (spaces.some((w) => w.id === current)) workspaceSelect.value = current;
  workspaceRow.hidden = spaces.length < 2;
  if (spaces.length === 0) {
    saved.textContent = "";
    savedNotes.replaceChildren(note("Open a workspace in Dispatcher first (the app, or run `dispatch browser capture save` in one)."));
  }
  save.disabled = picked().length === 0 || !workspaceReady();
}

function workspaceReady(): boolean {
  return (groups?.workspaces.length ?? 0) > 0;
}

function picked(): string[] {
  return (groups?.groups ?? []).map((g) => g.key).filter((k) => !unticked.has(k));
}

function note(text: string): HTMLLIElement {
  const li = document.createElement("li");
  li.textContent = text;
  return li;
}

save.addEventListener("click", () => {
  const site = host;
  if (!site || !groups || !last) return;
  error.textContent = "";
  const keys = picked();
  const all = groups.groups.map((g) => g.key);
  const workspace = groups.workspaces.length > 1 ? workspaceSelect.value : groups.workspaces[0]?.id;
  const workspaceName = groups.workspaces.find((w) => w.id === workspace)?.name;
  // Sending with the session needs cookie sync for the site: turn it on
  // from this click (Chrome's prompt needs the gesture), as the toggle does.
  const domain = settingDomain() ?? site;
  const needsSync = useSession.checked && !(entryFor(last.config.domains, site)?.cookies ?? false);
  const granted = needsSync ? askAccess(originsFor(domain), "read its cookies") : Promise.resolve(true);
  if (needsSync) rememberRequested([domain]);
  save.disabled = true;
  void (async () => {
    if (needsSync) {
      await run("browser.cookies.allow", { domain });
      if (!(await granted)) await run("browser.cookies.revoke", { domain });
    }
    const response = await send({
      type: "action",
      action: "browser.capture.import",
      input: importInput({ site, picked: keys, all, workspace, useSession: useSession.checked }),
    });
    if (!response.ok) {
      error.textContent = response.error;
    } else {
      const { line, notes } = importSummary(response.result as ImportOutput, workspaceName);
      saved.textContent = line;
      savedNotes.replaceChildren(...notes.map(note));
    }
    await loadGroups();
  })();
});

async function renderAccess(s: PopupState): Promise<void> {
  let found: string[];
  try {
    found = await missingSites(s.config, (origins) => chrome.permissions.contains({ origins }));
  } catch (e) {
    console.warn("dispatcher: cannot check site access", e);
    found = [];
  }
  if (s !== last) return; // a newer state is being rendered
  missing = found;
  access.hidden = found.length === 0;
  const sites = found.includes(ALL_SITES) ? "every site (capture without a filter)" : found.join(", ");
  accessNote.textContent = `Chrome hasn't given Dispatcher access to ${sites}. Until you grant it, nothing is read there.`;
}

/**
 * Starts Chrome's access prompt for `origins` now: call it straight from a
 * click, before any await (Chrome requires the user gesture). Resolves to
 * whether access was granted.
 */
function askAccess(origins: string[], why: string): Promise<boolean> {
  let pending: Promise<boolean>;
  try {
    pending = chrome.permissions.request({ origins });
  } catch (e) {
    error.textContent = e instanceof Error ? e.message : String(e);
    return Promise.resolve(false);
  }
  return pending.then(
    (ok) => {
      if (!ok) error.textContent = `Dispatcher needs access to the site to ${why}.`;
      return ok;
    },
    (e: unknown) => {
      error.textContent = e instanceof Error ? e.message : String(e);
      return false;
    },
  );
}

// Domains whose access this popup asked for, so that turning their last
// setting off gives the access back without touching what the user
// granted in Chrome's own menus. localStorage: the popup is an extension
// page, and this needs no extra permission.
const REQUESTED_KEY = "dispatcher.requested-sites";

function requestedSites(): Set<string> {
  try {
    const list: unknown = JSON.parse(localStorage.getItem(REQUESTED_KEY) ?? "[]");
    return new Set(Array.isArray(list) ? list.filter((d): d is string => typeof d === "string") : []);
  } catch {
    return new Set();
  }
}

function rememberRequested(domains: readonly string[]): void {
  const sites = requestedSites();
  for (const d of domains) if (d !== ALL_SITES) sites.add(d);
  localStorage.setItem(REQUESTED_KEY, JSON.stringify([...sites].sort()));
}

/**
 * Removes the access this popup requested for domains that no setting or
 * capture filter uses any more. Nothing is removed while all sites are
 * granted (the user chose that) or a capture of every site runs.
 */
async function releaseUnused(): Promise<void> {
  if (!last) return;
  const wanted = wantedSites(last.config);
  if (wanted.includes(ALL_SITES)) return;
  try {
    const granted = await chrome.permissions.getAll();
    if (granted.origins?.includes(ALL_SITES)) return;
    const sites = requestedSites();
    for (const domain of [...sites]) {
      if (wanted.some((w) => covers(domain, w) || covers(w, domain))) continue;
      await chrome.permissions.remove({ origins: originsFor(domain) });
      sites.delete(domain);
    }
    localStorage.setItem(REQUESTED_KEY, JSON.stringify([...sites].sort()));
  } catch (e) {
    console.warn("dispatcher: cannot remove site access", e);
  }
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
  if (!box.checked) {
    await run(revoke, { domain });
    await releaseUnused();
    return;
  }
  // Chrome's prompt and the setting start together: if the popup closes
  // during the prompt, the setting is on and the grant applies when given
  // (the worker re-syncs on permissions.onAdded). A refusal turns it off.
  const granted = askAccess(originsFor(domain), why);
  rememberRequested([domain]);
  await run(allow, { domain });
  if (!(await granted)) {
    await run(revoke, { domain });
    error.textContent = `Dispatcher needs access to ${domain} to ${why}.`;
  }
}

cookies.addEventListener("change", () => {
  void toggle(cookies, "browser.cookies.allow", "browser.cookies.revoke", "read its cookies");
});
inPage.addEventListener("change", () => {
  void toggle(inPage, "browser.in_page.allow", "browser.in_page.revoke", "run requests in its tabs");
});
capture.addEventListener("click", () => {
  error.textContent = "";
  if (last?.config.capture.active) {
    void run("browser.capture.stop", {}).then(releaseUnused);
    return;
  }
  const site = host;
  if (!site) return;
  const granted = askAccess(originsFor(site), "see its requests");
  rememberRequested([site]);
  void (async () => {
    await run("browser.capture.start", { domains: [site] });
    if (!(await granted)) {
      await run("browser.capture.stop", {});
      error.textContent = `Dispatcher needs access to ${site} to see its requests.`;
    }
  })();
});
grant.addEventListener("click", () => {
  error.textContent = "";
  const sites = missing;
  const granted = askAccess(originsForSites(sites), "use what you enabled for it");
  rememberRequested(sites);
  void granted.then(() => {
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
