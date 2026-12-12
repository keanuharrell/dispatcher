import assert from "node:assert/strict";
import { test } from "node:test";

import { type GroupsOutput, type ImportOutput, importInput, importSummary, noiseNote, rows } from "./captured.ts";

const groups: GroupsOutput = {
  groups: [
    {
      key: "GET https://app.test/api/session/me",
      method: "GET",
      origin: "https://app.test",
      host: "app.test",
      path: "/api/session/me",
      count: 1,
      capture_id: "c1",
      statuses: [200],
      credentials: ["Cookie"],
      has_body: false,
      last_ms: 1,
    },
    {
      key: "GET https://app.test/api/users/{id}",
      method: "GET",
      origin: "https://app.test",
      host: "app.test",
      path: "/api/users/{id}",
      count: 3,
      capture_id: "c4",
      statuses: [200, 404],
      credentials: ["Authorization"],
      has_body: false,
      last_ms: 4,
    },
  ],
  total: 6,
  noise: { preflight: 1, dev_server: 1 },
  active: true,
  workspaces: [{ id: "w1", name: "Box", root: "/w" }],
};

test("groups become rows with counts and statuses", () => {
  assert.deepEqual(rows(groups), [
    { key: groups.groups[0]!.key, label: "GET /api/session/me", detail: "×1 · 200", credentials: false },
    { key: groups.groups[1]!.key, label: "GET /api/users/{id}", detail: "×3 · 200,404", credentials: true },
  ]);
  assert.equal(noiseNote(groups.noise), "1 preflight, 1 dev server left out");
  assert.equal(noiseNote({}), "");
});

test("the import input names groups only when some are unticked", () => {
  const all = groups.groups.map((g) => g.key);
  assert.deepEqual(importInput({ site: "app.test", picked: all, all, useSession: true }), {
    site: "app.test",
    cookies: "browser",
  });
  assert.deepEqual(
    importInput({ site: "app.test", picked: [all[1]!], all, workspace: "w1", useSession: false }),
    { site: "app.test", cookies: "auto", groups: [all[1]], workspace: "w1" },
  );
});

test("the summary says where requests went and what to ask the agent", () => {
  const out: ImportOutput = {
    saved: [
      {
        key: "k",
        id: "app.test/get-api-session-me",
        name: "GET /api/session/me",
        method: "GET",
        url: "{{base_url}}/api/session/me",
        browser_cookies: true,
        count: 1,
      },
    ],
    skipped: [{ key: "k2", reason: "already saved as x", existing: "x" }],
    environment: { name: "app-test", base_url: "https://app.test", created: true, default: false },
    dry_run: false,
    hints: ["set {{token}}"],
  };
  const { line, notes } = importSummary(out, "Box");
  assert.equal(line, "Saved 1 request to Box · environment app-test (new) · 1 already saved");
  assert.deepEqual(notes, [
    "set {{token}}",
    'Ask your agent: "send app.test/get-api-session-me in environment app-test with Dispatcher".',
  ]);
  assert.equal(importSummary({ saved: [], skipped: out.skipped, dry_run: false }, undefined).line, "Already saved (1 endpoint).");
  assert.equal(importSummary({ saved: [], dry_run: false }, undefined).line, "Nothing to save.");
});
