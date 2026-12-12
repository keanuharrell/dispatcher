// The Chrome Web Store package: the manifest without `key`, and a zip
// writer (no dependency, deterministic: sorted entries, fixed timestamps).
// Used by build.mjs (`pnpm build:store`) and tested in store.test.ts.

import { readdirSync, readFileSync } from "node:fs";
import { join, relative, sep } from "node:path";
import { crc32, deflateRawSync, inflateRawSync } from "node:zlib";

export type Manifest = Record<string, unknown> & {
  version: string;
  version_name?: string;
  key?: string;
  permissions?: string[];
  host_permissions?: string[];
  optional_host_permissions?: string[];
};

/** Whether `v` is a Chrome extension version: 1 to 4 integers 0–65535, no leading zeros. */
export function isChromeVersion(v: string): boolean {
  const parts = v.split(".");
  return (
    parts.length >= 1 &&
    parts.length <= 4 &&
    parts.every((p) => /^(0|[1-9]\d{0,4})$/.test(p) && Number(p) <= 65535)
  );
}

/**
 * The manifest for a release `version` (a semver such as `0.2.0` or
 * `0.2.0-rc.1`): Chrome's `version` is the numeric part, and a prerelease
 * keeps its full name in `version_name`.
 */
export function withVersion(manifest: Manifest, version: string): Manifest {
  const numeric = version.replace(/^v/, "").split(/[-+]/)[0] ?? "";
  if (!isChromeVersion(numeric)) throw new Error(`not a usable extension version: ${version}`);
  const out: Manifest = { ...manifest, version: numeric };
  const full = version.replace(/^v/, "");
  if (full !== numeric) out.version_name = full;
  else delete out.version_name;
  return out;
}

/**
 * The store manifest: the development `key` removed. The store refuses a
 * key it didn't issue and assigns the extension its own id at the first
 * upload; the development build keeps the key so an unpacked load has a
 * stable id.
 */
export function storeManifest(manifest: Manifest): Manifest {
  const { key: _key, ...rest } = manifest;
  return rest as Manifest;
}

/** Every permission the manifest asks for, host patterns included. */
export function requestedPermissions(manifest: Manifest): string[] {
  return [
    ...(manifest.permissions ?? []),
    ...(manifest.host_permissions ?? []),
    ...(manifest.optional_host_permissions ?? []),
  ];
}

/**
 * The permissions justified in store/listing.md: the `### \`name\``
 * headings under "## Permission justifications".
 */
export function justifiedPermissions(listing: string): string[] {
  const section = listing.split(/^## /m).find((s) => s.startsWith("Permission justifications"));
  if (!section) return [];
  return [...section.matchAll(/^### `([^`]+)`/gm)].map((m) => m[1] ?? "");
}

/** Files under `dir`, as sorted `/`-separated relative paths. */
export function listFiles(dir: string): string[] {
  const out: string[] = [];
  const walk = (d: string) => {
    for (const entry of readdirSync(d, { withFileTypes: true })) {
      // .DS_Store and other dotfiles never belong in the package.
      if (entry.name.startsWith(".")) continue;
      const path = join(d, entry.name);
      if (entry.isDirectory()) walk(path);
      else if (entry.isFile()) out.push(relative(dir, path).split(sep).join("/"));
    }
  };
  walk(dir);
  return out.sort();
}

export interface ZipEntry {
  name: string;
  data: Uint8Array;
}

// 1980-01-01 00:00, the earliest DOS date: a fixed time keeps zips reproducible.
const DOS_TIME = 0;
const DOS_DATE = (0 << 9) | (1 << 5) | 1;

/** A zip archive of `entries` (deflated, in the given order). */
export function zip(entries: readonly ZipEntry[]): Buffer {
  const locals: Buffer[] = [];
  const centrals: Buffer[] = [];
  let offset = 0;
  for (const entry of entries) {
    const name = Buffer.from(entry.name, "utf8");
    const data = Buffer.from(entry.data);
    const deflated = deflateRawSync(data, { level: 9 });
    const stored = deflated.length >= data.length;
    const body = stored ? data : deflated;
    const crc = crc32(data);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4); // version needed
    local.writeUInt16LE(0x0800, 6); // UTF-8 names
    local.writeUInt16LE(stored ? 0 : 8, 8);
    local.writeUInt16LE(DOS_TIME, 10);
    local.writeUInt16LE(DOS_DATE, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(body.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(name.length, 26);
    local.writeUInt16LE(0, 28);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE((3 << 8) | 20, 4); // made by: Unix, 2.0
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x0800, 8);
    central.writeUInt16LE(stored ? 0 : 8, 10);
    central.writeUInt16LE(DOS_TIME, 12);
    central.writeUInt16LE(DOS_DATE, 14);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(body.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE((0o100644 << 16) >>> 0, 38); // -rw-r--r--
    central.writeUInt32LE(offset, 42);
    locals.push(local, name, body);
    centrals.push(central, name);
    offset += local.length + name.length + body.length;
  }
  const centralSize = centrals.reduce((n, b) => n + b.length, 0);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(centralSize, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, ...centrals, end]);
}

/** Reads a zip written by `zip` back into entries (tests). */
export function unzip(archive: Buffer): ZipEntry[] {
  const entries: ZipEntry[] = [];
  const endAt = archive.length - 22;
  const count = archive.readUInt16LE(endAt + 10);
  let at = archive.readUInt32LE(endAt + 16);
  for (let i = 0; i < count; i++) {
    const method = archive.readUInt16LE(at + 10);
    const size = archive.readUInt32LE(at + 20);
    const nameLength = archive.readUInt16LE(at + 28);
    const extra = archive.readUInt16LE(at + 30) + archive.readUInt16LE(at + 32);
    const name = archive.subarray(at + 46, at + 46 + nameLength).toString("utf8");
    const local = archive.readUInt32LE(at + 42);
    const start = local + 30 + archive.readUInt16LE(local + 26) + archive.readUInt16LE(local + 28);
    const body = archive.subarray(start, start + size);
    entries.push({ name, data: method === 8 ? inflateRawSync(body) : body });
    at += 46 + nameLength + extra;
  }
  return entries;
}

/** Reads `dir` into zip entries; refuses source maps and TypeScript. */
export function packageEntries(dir: string): ZipEntry[] {
  return listFiles(dir).map((name) => {
    if (/\.(map|ts)$/.test(name) || name.startsWith("node_modules/")) {
      throw new Error(`refusing to package ${name}`);
    }
    return { name, data: readFileSync(join(dir, name)) };
  });
}
