import assert from "node:assert/strict";
import { test } from "node:test";

import { covers, entryFor, hostOf, inFilter } from "./domains.ts";

test("an entry covers its host and subdomains only", () => {
  assert.ok(covers("example.com", "example.com"));
  assert.ok(covers("example.com", "api.Example.com"));
  assert.ok(covers("example.com", "example.com."));
  assert.ok(!covers("example.com", "notexample.com"));
  assert.ok(!covers("example.com", "example.com.evil.org"));
});

test("the most specific entry wins", () => {
  const domains = [
    { domain: "example.com", cookies: true, in_page: false },
    { domain: "api.example.com", cookies: false, in_page: true },
  ];
  assert.equal(entryFor(domains, "v2.api.example.com")?.domain, "api.example.com");
  assert.equal(entryFor(domains, "www.example.com")?.domain, "example.com");
  assert.equal(entryFor(domains, "other.org"), undefined);
});

test("hosts come from http(s) URLs only", () => {
  assert.equal(hostOf("https://App.Example.com:8443/x"), "app.example.com");
  assert.equal(hostOf("chrome://settings"), undefined);
  assert.equal(hostOf("not a url"), undefined);
  assert.equal(hostOf(undefined), undefined);
});

test("an empty capture filter means every site", () => {
  assert.ok(inFilter([], "any.org"));
  assert.ok(inFilter(["example.com"], "a.example.com"));
  assert.ok(!inFilter(["example.com"], "any.org"));
});
