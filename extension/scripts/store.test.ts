import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  isChromeVersion,
  justifiedPermissions,
  type Manifest,
  packageEntries,
  requestedPermissions,
  storeManifest,
  unzip,
  withVersion,
  zip,
} from "./store.ts";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const manifest: Manifest = JSON.parse(readFileSync(join(root, "static", "manifest.json"), "utf8"));
const listing = readFileSync(join(root, "store", "listing.md"), "utf8");

/** Chrome's id for a public key: sha256, first 16 bytes, hex digits 0-f as a-p. */
function extensionId(key: string): string {
  const hex = createHash("sha256").update(Buffer.from(key, "base64")).digest("hex").slice(0, 32);
  return [...hex].map((c) => String.fromCharCode(97 + parseInt(c, 16))).join("");
}

test("the development manifest keeps the key; its id is the daemon's DEV_EXTENSION_ID", () => {
  assert.ok(manifest.key, "the dev build needs `key` for a stable id");
  const wire = readFileSync(join(root, "..", "crates", "dispatcher-browser", "src", "wire.rs"), "utf8");
  const dev = /pub const DEV_EXTENSION_ID: &str = "([a-p]{32})"/.exec(wire)?.[1];
  assert.equal(extensionId(manifest.key), dev);
});

test("the store manifest has no key and changes nothing else", () => {
  const store = storeManifest(manifest);
  assert.equal("key" in store, false);
  const { key: _key, ...rest } = manifest;
  assert.deepEqual(store, rest);
  assert.ok("key" in manifest, "the source manifest is not modified");
});

test("permissions are exactly the ones justified in store/listing.md", () => {
  assert.deepEqual(
    [...requestedPermissions(manifest)].sort(),
    [...justifiedPermissions(listing)].sort(),
  );
  assert.equal(manifest.host_permissions, undefined, "no host access at install time");
  assert.deepEqual(manifest.optional_host_permissions, ["<all_urls>"]);
});

test("release versions map to Chrome versions", () => {
  assert.ok(isChromeVersion("0.1.0") && isChromeVersion("1") && isChromeVersion("1.2.3.4"));
  assert.ok(!isChromeVersion("01.0") && !isChromeVersion("1.2.3.4.5") && !isChromeVersion("70000"));
  assert.deepEqual(withVersion(manifest, "v0.2.0").version, "0.2.0");
  assert.equal(withVersion(manifest, "0.2.0").version_name, undefined);
  const rc = withVersion(manifest, "0.3.0-rc.1");
  assert.equal(rc.version, "0.3.0");
  assert.equal(rc.version_name, "0.3.0-rc.1");
  assert.throws(() => withVersion(manifest, "nightly"));
});

test("the package zip round-trips and refuses source maps", () => {
  const dir = mkdtempSync(join(tmpdir(), "dispatcher-ext-"));
  try {
    mkdirSync(join(dir, "icons"));
    writeFileSync(join(dir, "manifest.json"), JSON.stringify(storeManifest(manifest)));
    writeFileSync(join(dir, "background.js"), "console.log('x');\n".repeat(50));
    writeFileSync(join(dir, "icons", "icon-16.png"), Buffer.from([0x89, 0x50, 0x4e, 0x47]));
    writeFileSync(join(dir, ".DS_Store"), "junk");
    const entries = packageEntries(dir);
    assert.deepEqual(
      entries.map((e) => e.name),
      ["background.js", "icons/icon-16.png", "manifest.json"],
    );
    const archive = zip(entries);
    assert.deepEqual(zip(entries), archive, "deterministic");
    const back = unzip(archive);
    assert.deepEqual(
      back.map((e) => [e.name, Buffer.from(e.data).toString("hex")]),
      entries.map((e) => [e.name, Buffer.from(e.data).toString("hex")]),
    );
    const packed = JSON.parse(Buffer.from(back.find((e) => e.name === "manifest.json")!.data).toString());
    assert.equal(packed.key, undefined);
    writeFileSync(join(dir, "background.js.map"), "{}");
    assert.throws(() => packageEntries(dir), /background\.js\.map/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the listing's short description is the manifest's, within 132 characters", () => {
  assert.ok(manifest.description && String(manifest.description).length <= 132);
  assert.ok(listing.includes(`> ${manifest.description}`), "listing.md quotes the manifest description");
});
