import assert from "node:assert/strict";
import { test } from "node:test";

import { ALL_SITES, missingSites, originForUrl, originsFor, originsForSites, wantedSites } from "./access.ts";
import type { PeerConfig } from "./protocol.ts";

function config(over: Partial<PeerConfig> = {}): PeerConfig {
  return {
    domains: [
      { domain: "example.com", cookies: true, in_page: false },
      { domain: "app.test", cookies: false, in_page: true },
      { domain: "off.org", cookies: false, in_page: false },
    ],
    capture: { active: false, domains: [], max_body_bytes: 1024 },
    ...over,
  };
}

test("a domain's patterns cover its subdomains, an IP's don't", () => {
  assert.deepEqual(originsFor("Example.com."), ["*://example.com/*", "*://*.example.com/*"]);
  assert.deepEqual(originsFor("127.0.0.1"), ["*://127.0.0.1/*"]);
  assert.deepEqual(originsFor("[::1]"), ["*://[::1]/*"]);
  assert.equal(originForUrl("https://API.example.com:8443/v1?x"), "https://api.example.com/*");
  assert.equal(originForUrl("http://[::1]:8080/"), "http://[::1]/*");
  assert.equal(originForUrl("file:///etc/passwd"), undefined);
});

test("wanted sites: enabled domains and the capture filter", () => {
  assert.deepEqual(wantedSites(config()), ["app.test", "example.com"]);
  const capturing = config({ capture: { active: true, domains: ["shop.io"], max_body_bytes: 1 } });
  assert.deepEqual(wantedSites(capturing), ["app.test", "example.com", "shop.io"]);
  const everything = config({ capture: { active: true, domains: [], max_body_bytes: 1 } });
  assert.deepEqual(wantedSites(everything), [ALL_SITES]);
  assert.deepEqual(originsForSites([ALL_SITES]), [ALL_SITES]);
  assert.deepEqual(originsForSites(["a.io", "a.io"]), ["*://a.io/*", "*://*.a.io/*"]);
});

test("missing sites are the ones Chrome hasn't granted", async () => {
  const granted = new Set(originsFor("example.com"));
  const has = async (origins: string[]) => origins.every((o) => granted.has(o));
  assert.deepEqual(await missingSites(config(), has), ["app.test"]);
  granted.add(ALL_SITES);
  const everything = config({ capture: { active: true, domains: [], max_body_bytes: 1 } });
  assert.deepEqual(await missingSites(everything, has), []);
});
