import assert from "node:assert/strict";
import { afterEach, test } from "node:test";

import { BridgeClient, BridgeFailure, type Deps } from "./bridge.ts";
import { toWireCookie } from "./cookies.ts";
import type { Cookie, FetchCommand, FetchResult, Incoming, Outgoing, PeerConfig } from "./protocol.ts";

const ID = "iomjdcjlfinnfpgcgbhglkopkcahgiok";

interface Fake {
  client: BridgeClient;
  posted: Outgoing[];
  fetches: FetchCommand[];
}

const clients: BridgeClient[] = [];
afterEach(() => {
  for (const c of clients.splice(0)) c.dispose();
});

function fake(over: Partial<Deps> = {}): Fake {
  const posted: Outgoing[] = [];
  const fetches: FetchCommand[] = [];
  const cookies: Cookie[] = [
    toWireCookie({ name: "sid", value: "s3cret", domain: ".example.com", path: "/", secure: true, httpOnly: true }),
    toWireCookie({ name: "x", value: "y", domain: "evil.org", path: "/", secure: false, httpOnly: false }),
  ];
  const client = new BridgeClient({
    post: (m) => posted.push(m),
    extension: { id: ID, version: "0.1.0", userAgent: "test" },
    getCookies: async () => cookies,
    runFetch: async (command): Promise<FetchResult> => {
      fetches.push(command);
      return {
        status: 200,
        status_text: "OK",
        url: command.url,
        redirected: false,
        headers: [],
        body_base64: "",
        body_truncated: false,
        duration_ms: 1,
      };
    },
    onChange: () => {},
    ...over,
  });
  clients.push(client);
  return { client, posted, fetches };
}

const config: PeerConfig = {
  domains: [
    { domain: "example.com", cookies: true, in_page: false },
    { domain: "app.test", cookies: false, in_page: true },
  ],
  capture: { active: false, domains: [], max_body_bytes: 1024 },
};

async function welcome(f: Fake): Promise<void> {
  await f.client.handle({ type: "bridge", state: "connected" });
  await f.client.handle({ type: "welcome", protocol: 1, daemon: { version: "0.1.0" }, config });
  // Let the initial cookie sync finish.
  await new Promise((r) => setImmediate(r));
}

test("says hello when the bridge connects and syncs allowed cookies on welcome", async () => {
  const f = fake();
  await welcome(f);
  assert.equal(f.posted[0]?.type, "hello");
  assert.equal(f.client.state.kind, "connected");
  const sync = f.posted.find((m) => m.type === "cookies");
  assert.ok(sync && sync.type === "cookies");
  assert.equal(sync.domain, "example.com");
  assert.deepEqual(
    sync.cookies.map((c) => c.name),
    ["sid"],
    "cookies outside the allowed domain are not sent",
  );
});

test("fetch runs only where in-page is allowed", async () => {
  const f = fake();
  await welcome(f);
  const fetch = (url: string): Incoming => ({
    type: "fetch",
    id: url,
    url,
    method: "GET",
    headers: [],
    redirect: "follow",
  });
  await f.client.handle(fetch("https://app.test/api"));
  await f.client.handle(fetch("https://example.com/api"));
  const results = f.posted.filter((m) => m.type === "result");
  assert.equal(results[0]?.ok, true);
  assert.equal(results[1]?.ok, false);
  assert.equal(results[1]?.ok === false ? results[1].error.code : "", "not_allowed");
  assert.equal(f.fetches.length, 1);
});

test("fetch failures become result errors with their code", async () => {
  const f = fake({
    runFetch: async () => {
      throw new BridgeFailure("no_tab", "no tab is open");
    },
  });
  await welcome(f);
  await f.client.handle({ type: "fetch", id: "1", url: "https://app.test/", method: "GET", headers: [], redirect: "follow" });
  const result = f.posted.find((m) => m.type === "result");
  assert.deepEqual(result, { type: "result", id: "1", ok: false, error: { code: "no_tab", message: "no tab is open" } });
});

test("cookies.get is refused for domains without consent", async () => {
  const f = fake();
  await welcome(f);
  await f.client.handle({ type: "cookies.get", id: "a", domain: "app.test" });
  await f.client.handle({ type: "cookies.get", id: "b", domain: "example.com" });
  const results = f.posted.filter((m) => m.type === "result");
  assert.equal(results[0]?.ok, false);
  assert.equal(results[1]?.ok, true);
});

test("a refusal and a lost daemon are reported, and pending actions fail", async () => {
  const f = fake();
  await welcome(f);
  const pending = f.client.invoke("browser.capture.stop", {});
  const action = f.posted.find((m) => m.type === "action");
  assert.ok(action && action.type === "action");
  await f.client.handle({ type: "bridge", state: "waiting", detail: "the daemon stopped" });
  await assert.rejects(pending, (e: unknown) => e instanceof BridgeFailure && e.code === "disconnected");
  assert.deepEqual(f.client.state, { kind: "waiting", detail: "the daemon stopped" });

  await f.client.handle({ type: "error", code: "untrusted_extension", message: "not trusted" });
  assert.equal(f.client.state.kind, "refused");
  f.client.portClosed("Native host has exited.");
  assert.equal(f.client.state.kind, "refused", "a refusal sticks until reconnecting");
});

test("actions resolve with the daemon's result", async () => {
  const f = fake();
  await welcome(f);
  const pending = f.client.invoke("browser.in_page.allow", { domain: "x.dev" });
  const action = f.posted.find((m) => m.type === "action");
  assert.ok(action && action.type === "action");
  await f.client.handle({ type: "result", id: action.id, ok: true, result: { domain: "x.dev" } });
  assert.deepEqual(await pending, { domain: "x.dev" });
});

test("a missing native host is told apart from a crash", () => {
  const f = fake();
  f.client.portClosed("Specified native messaging host not found.");
  assert.equal(f.client.state.kind, "not_installed");
  f.client.portOpened();
  f.client.portClosed("Native host has exited.");
  assert.equal(f.client.state.kind, "waiting");
});

test("cookie changes are debounced per allowed domain", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const f = fake();
  await welcome(f);
  const before = f.posted.filter((m) => m.type === "cookies").length;
  f.client.cookieChanged(".example.com");
  f.client.cookieChanged("www.example.com");
  f.client.cookieChanged("other.org");
  t.mock.timers.tick(1000);
  await new Promise((r) => setImmediate(r));
  assert.equal(f.posted.filter((m) => m.type === "cookies").length, before + 1);
});

test("without site access, nothing is read and the empty jar isn't synced", async () => {
  const granted = new Set<string>();
  const f = fake({ hasAccess: async (origins) => origins.every((o) => granted.has(o)) });
  await welcome(f);
  assert.equal(
    f.posted.find((m) => m.type === "cookies"),
    undefined,
    "no snapshot (it would wipe the stored cookies)",
  );
  await f.client.handle({ type: "cookies.get", id: "c", domain: "example.com" });
  await f.client.handle({ type: "fetch", id: "f", url: "https://app.test/api", method: "GET", headers: [], redirect: "follow" });
  const results = f.posted.filter((m) => m.type === "result");
  assert.deepEqual(
    results.map((r) => (r.type === "result" && !r.ok ? r.error.code : "ok")),
    ["no_host_access", "no_host_access"],
  );
  assert.equal(f.fetches.length, 0);

  // The user grants access in the popup: the allowed domain syncs at once.
  for (const o of ["*://example.com/*", "*://*.example.com/*", "https://app.test/*"]) granted.add(o);
  f.client.accessChanged();
  await new Promise((r) => setImmediate(r));
  const sync = f.posted.find((m) => m.type === "cookies");
  assert.ok(sync && sync.type === "cookies" && sync.domain === "example.com");
  await f.client.handle({ type: "fetch", id: "g", url: "https://app.test/api", method: "GET", headers: [], redirect: "follow" });
  assert.equal(f.fetches.length, 1);
});

test("access removed while reading cookies drops the snapshot", async () => {
  let checks = 0;
  // Granted for the check before reading, gone for the one after.
  const f = fake({ hasAccess: async () => ++checks === 1 });
  await welcome(f);
  assert.equal(checks, 2);
  assert.equal(f.posted.find((m) => m.type === "cookies"), undefined);
});

test("in-page access accepts a scheme-specific grant (Chrome's site menu)", async () => {
  const f = fake({ hasAccess: async (origins) => origins.every((o) => o === "https://app.test/*") });
  await welcome(f);
  await f.client.handle({ type: "fetch", id: "s", url: "https://app.test/api", method: "GET", headers: [], redirect: "follow" });
  await f.client.handle({ type: "fetch", id: "p", url: "http://app.test/api", method: "GET", headers: [], redirect: "follow" });
  const results = f.posted.filter((m) => m.type === "result");
  assert.deepEqual(
    results.map((r) => (r.type === "result" && !r.ok ? r.error.code : "ok")),
    ["ok", "no_host_access"],
  );
});

test("pushed consents reach the popup's config", async () => {
  const { client, posted } = fake();
  await client.handle({ type: "bridge", state: "connected" });
  await client.handle({
    type: "welcome",
    protocol: 1,
    daemon: { version: "0.1.0" },
    config: { domains: [], capture: { active: false, domains: [], max_body_bytes: 1 } },
  });
  assert.deepEqual(client.config.consents, []);
  const pending = {
    id: "a1",
    kind: "cookies" as const,
    action: "browser.cookies.allow",
    domain: "example.com",
    state: "pending" as const,
    created_ms: 1,
    expires_ms: 2,
  };
  await client.handle({
    type: "config",
    domains: [],
    capture: { active: false, domains: [], max_body_bytes: 1 },
    consents: [pending],
  });
  assert.deepEqual(client.config.consents, [pending]);
  // Not allowed yet: no cookie snapshot is sent.
  await new Promise((r) => setImmediate(r));
  assert.ok(!posted.some((m) => m.type === "cookies"));
});
