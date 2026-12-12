// Builds the extension: compile src/ with tsc, copy static/.
//
//   pnpm build          dist/, the development build: load it unpacked
//                       (chrome://extensions, Developer mode). Its manifest
//                       keeps `key`, so its id is always the development id.
//   pnpm build:store    dist-store/ and dispatcher-extension-<version>.zip,
//                       the Chrome Web Store package: no `key` (the store
//                       assigns the id).
//   pnpm build:store --version 0.2.0
//                       sets the version from a release tag; a prerelease
//                       such as 0.2.0-rc.1 becomes version 0.2.0,
//                       version_name 0.2.0-rc.1.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

import { packageEntries, storeManifest, withVersion, zip } from "./store.ts";

// A leading `--` (npm-style `pnpm build:store -- --version X`) is ignored.
const { values: args } = parseArgs({
  args: process.argv.slice(2).filter((a) => a !== "--"),
  options: { store: { type: "boolean", default: false }, version: { type: "string" } },
});
const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const out = join(root, args.store ? "dist-store" : "dist");
rmSync(out, { recursive: true, force: true });
const tsc = spawnSync(join(root, "node_modules", ".bin", "tsc"), ["-p", "tsconfig.build.json", "--outDir", out], {
  cwd: root,
  stdio: "inherit",
});
if (tsc.status !== 0) process.exit(tsc.status ?? 1);
cpSync(join(root, "static"), out, { recursive: true });

const manifestPath = join(out, "manifest.json");
let manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
if (args.version) manifest = withVersion(manifest, args.version);
if (args.store) manifest = storeManifest(manifest);
writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
console.log(`built ${out}`);

if (args.store) {
  const name = `dispatcher-extension-${manifest.version_name ?? manifest.version}.zip`;
  const archive = zip(packageEntries(out));
  writeFileSync(join(root, name), archive);
  const sha256 = createHash("sha256").update(archive).digest("hex");
  console.log(`wrote ${join(root, name)} (${archive.length} bytes, sha256 ${sha256})`);
}
