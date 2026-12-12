import assert from "node:assert/strict";
import { afterEach, test } from "node:test";

import { hostPattern, pageFetch, pickTab } from "./fetch.ts";

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

test("picks the active tab of the exact origin, then the most recent", () => {
  const tabs = [
    { id: 1, url: "https://app.test:8443/a", active: true },
    { id: 2, url: "https://app.test/b", lastAccessed: 5 },
    { id: 3, url: "https://app.test/c", lastAccessed: 9 },
    { id: 4, url: "https://app.test/d", active: true, discarded: true },
  ];
  assert.equal(pickTab(tabs, "https://app.test/api")?.id, 3);
  assert.equal(pickTab(tabs, "https://app.test:8443/api")?.id, 1);
  assert.equal(pickTab(tabs, "https://other.test/"), undefined);
  assert.equal(hostPattern("https://app.test:8443/x"), "*://app.test/*");
});

test("pageFetch sends the request with the page's credentials", async () => {
  let seen: { url: string; init: RequestInit } | undefined;
  globalThis.fetch = (async (url: string, init: RequestInit) => {
    seen = { url, init };
    return new Response('{"ok":true}', { status: 201, headers: { "content-type": "application/json" } });
  }) as typeof fetch;
  const outcome = await pageFetch({
    url: "https://app.test/api",
    method: "POST",
    headers: [
      { name: "X-A", value: "1" },
      { name: "Bad Header", value: "x" },
    ],
    body_base64: btoa("hi"),
    redirect: "follow",
    max_body_bytes: 4,
  });
  assert.ok(outcome.ok);
  assert.equal(outcome.result.status, 201);
  assert.equal(outcome.result.body_truncated, true);
  assert.equal(atob(outcome.result.body_base64), '{"ok');
  assert.deepEqual(outcome.result.headers, [{ name: "content-type", value: "application/json" }]);
  assert.equal(seen?.init.credentials, "include");
  assert.equal((seen?.init.headers as Headers).get("x-a"), "1");
  assert.equal(new TextDecoder().decode(seen?.init.body as Uint8Array), "hi");
});

test("pageFetch reports timeouts and network errors without throwing", async () => {
  globalThis.fetch = ((_url: string, init: RequestInit) =>
    new Promise((_resolve, reject) => {
      init.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
    })) as typeof fetch;
  const timedOut = await pageFetch({
    url: "https://app.test/",
    method: "GET",
    headers: [],
    timeout_ms: 10,
    redirect: "follow",
    max_body_bytes: 10,
  });
  assert.deepEqual(timedOut, { ok: false, error: { code: "timeout", message: "no response within 10 ms" } });

  globalThis.fetch = (async () => {
    throw new TypeError("Failed to fetch");
  }) as typeof fetch;
  const failed = await pageFetch({ url: "https://app.test/", method: "GET", headers: [], redirect: "follow", max_body_bytes: 10 });
  assert.equal(failed.ok, false);
  assert.equal(failed.ok ? "" : failed.error.code, "fetch_failed");
});
