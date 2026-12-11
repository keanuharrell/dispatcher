import assert from "node:assert/strict";
import { test } from "node:test";

import { CaptureRecorder, encodeBody, type RequestDetails } from "./capture.ts";
import type { RawCapture } from "./protocol.ts";

const EXT = "chrome-extension://iomjdcjlfinnfpgcgbhglkopkcahgiok";

function details(over: Partial<RequestDetails> = {}): RequestDetails {
  return {
    requestId: "1",
    url: "https://api.example.com/v1/users",
    method: "POST",
    type: "xmlhttprequest",
    timeStamp: 1000,
    tabId: 3,
    ...over,
  };
}

function recorder(): { rec: CaptureRecorder; batches: RawCapture[][] } {
  const batches: RawCapture[][] = [];
  const rec = new CaptureRecorder((b) => batches.push(b), EXT);
  return { rec, batches };
}

test("nothing is recorded while capture is off", () => {
  const { rec, batches } = recorder();
  rec.onBeforeRequest(details());
  rec.onCompleted(details({ statusCode: 200 }));
  rec.flush();
  assert.equal(batches.length, 0);
});

test("events are correlated into one capture", () => {
  const { rec, batches } = recorder();
  rec.configure({ active: true, domains: ["example.com"], max_body_bytes: 1024 });
  const json = new TextEncoder().encode('{"name":"Ada"}');
  rec.onBeforeRequest(details({ requestBody: { raw: [{ bytes: json.buffer }] } }));
  rec.onSendHeaders(details({ requestHeaders: [{ name: "Content-Type", value: "application/json" }] }));
  rec.onCompleted(
    details({ timeStamp: 1042, statusCode: 201, responseHeaders: [{ name: "X-Id", value: "7" }] }),
    "https://app.example.com",
  );
  rec.flush();
  assert.equal(batches.length, 1);
  const [c] = batches[0] ?? [];
  assert.equal(c?.method, "POST");
  assert.equal(c?.status, 201);
  assert.equal(c?.duration_ms, 42);
  assert.equal(c?.request_body, '{"name":"Ada"}');
  assert.equal(c?.body_encoding, "utf8");
  assert.deepEqual(c?.request_headers, [{ name: "Content-Type", value: "application/json" }]);
  assert.equal(c?.tab_url, "https://app.example.com");
  assert.equal(rec.sent, 1);
});

test("filtered hosts, extension traffic and unfinished requests are skipped", () => {
  const { rec, batches } = recorder();
  rec.configure({ active: true, domains: ["example.com"], max_body_bytes: 1024 });
  rec.onBeforeRequest(details({ requestId: "a", url: "https://other.org/" }));
  rec.onCompleted(details({ requestId: "a", url: "https://other.org/" }));
  rec.onBeforeRequest(details({ requestId: "b", initiator: EXT }));
  rec.onCompleted(details({ requestId: "b", initiator: EXT }));
  rec.onBeforeRequest(details({ requestId: "c" }));
  rec.onErrorOccurred(details({ requestId: "c", error: "net::ERR_FAILED" }));
  rec.onBeforeRequest(details({ requestId: "d" }));
  rec.flush();
  assert.equal(batches.length, 1);
  assert.equal(batches[0]?.length, 1);
  assert.equal(batches[0]?.[0]?.error, "net::ERR_FAILED");
});

test("bodies: forms, binary and oversized", () => {
  assert.deepEqual(encodeBody({ formData: { a: ["1", "2"], b: ["x y"] } }, 100), {
    body: "a=1&a=2&b=x+y",
    encoding: "utf8",
  });
  const binary = new Uint8Array([0xff, 0x00, 0x80]);
  assert.deepEqual(encodeBody({ raw: [{ bytes: binary.buffer }] }, 100), { body: "/wCA", encoding: "base64" });
  assert.deepEqual(encodeBody({ raw: [{ bytes: new Uint8Array(2048).buffer }] }, 1024), {
    omitted: "2048 bytes, larger than the 1 KiB capture limit",
  });
  assert.deepEqual(encodeBody({ raw: [{}] }, 100), { omitted: "it contains a file upload" });
  assert.deepEqual(encodeBody({ error: "Unknown error." }, 100), {
    omitted: "the browser did not provide it (Unknown error.)",
  });
  assert.equal(encodeBody({ raw: [] }, 100), undefined, "no body");
  assert.equal(encodeBody(null, 100), undefined);
});

test("gzip bodies are sent as base64 for the daemon to decode", () => {
  const gzip = new Uint8Array([0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
  assert.deepEqual(encodeBody({ raw: [{ bytes: gzip.buffer }] }, 100), { body: "H4sIAAAAAAA=", encoding: "base64" });
});

test("a body too large to send is reported as omitted", () => {
  const { rec, batches } = recorder();
  rec.configure({ active: true, domains: [], max_body_bytes: 4 });
  rec.onBeforeRequest(details({ requestBody: { raw: [{ bytes: new Uint8Array(10).buffer }] } }));
  rec.onCompleted(details({ statusCode: 200 }));
  rec.flush();
  const [c] = batches[0] ?? [];
  assert.equal(c?.request_body, undefined);
  assert.equal(c?.body_omitted, "10 bytes, larger than the 4-byte capture limit");
});

test("stopping capture drops pending requests and flushes", () => {
  const { rec, batches } = recorder();
  rec.configure({ active: true, domains: [], max_body_bytes: 1024 });
  rec.onBeforeRequest(details({ requestId: "x" }));
  rec.onCompleted(details({ requestId: "x" }));
  rec.onBeforeRequest(details({ requestId: "y" }));
  rec.configure({ active: false, domains: [], max_body_bytes: 1024 });
  assert.equal(batches.length, 1, "the finished one was flushed");
  rec.onCompleted(details({ requestId: "y" }));
  rec.flush();
  assert.equal(batches.length, 1, "the pending one was dropped");
});
