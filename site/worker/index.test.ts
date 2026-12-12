// Unit tests for the /install content negotiation, with a fake ASSETS
// binding. Run with `pnpm test` (node --test, which strips the types).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import worker, { type Env } from './index.ts';

const SCRIPT = '#!/bin/sh\nmain "$@"\n';
const PAGE = '<!doctype html><title>Install</title>';
const HOME = '<!doctype html><title>Home</title>';

/** Serves a few assets by path, like the static assets binding. */
function fakeEnv(): Env & { seen: string[] } {
  const seen: string[] = [];
  const files: Record<string, [string, string]> = {
    '/install.sh': [SCRIPT, 'application/x-sh'],
    '/install/': [PAGE, 'text/html; charset=utf-8'],
    '/': [HOME, 'text/html; charset=utf-8'],
  };
  return {
    seen,
    ASSETS: {
      async fetch(request: Request): Promise<Response> {
        const { pathname } = new URL(request.url);
        seen.push(`${request.method} ${pathname}`);
        const file = files[pathname];
        if (!file) return new Response('not found', { status: 404 });
        const body = request.method === 'HEAD' ? null : file[0];
        return new Response(body, { headers: { 'Content-Type': file[1] } });
      },
    },
  };
}

function get(path: string, headers: Record<string, string> = {}, method = 'GET'): Request {
  return new Request(`https://dispatche.rs${path}`, { method, headers });
}

test('curl gets the script as text/plain', async () => {
  const env = fakeEnv();
  const res = await worker.fetch(get('/install', { Accept: '*/*', 'User-Agent': 'curl/8.7.1' }), env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get('Content-Type'), 'text/plain; charset=utf-8');
  assert.match(res.headers.get('Vary') ?? '', /Accept/);
  assert.equal(await res.text(), SCRIPT);
  assert.deepEqual(env.seen, ['GET /install.sh']);
});

test('no Accept header (wget, scripts) gets the script', async () => {
  const res = await worker.fetch(get('/install'), fakeEnv());
  assert.equal(await res.text(), SCRIPT);
});

test('a browser gets the install page', async () => {
  const env = fakeEnv();
  const accept = 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8';
  const res = await worker.fetch(get('/install', { Accept: accept }), env);
  assert.equal(res.status, 200);
  assert.equal(res.headers.get('Content-Type'), 'text/html; charset=utf-8');
  assert.match(res.headers.get('Vary') ?? '', /Accept/);
  assert.equal(await res.text(), PAGE);
  assert.deepEqual(env.seen, ['GET /install/']);
});

test('/install/ negotiates too, and HEAD keeps its method', async () => {
  const env = fakeEnv();
  const res = await worker.fetch(get('/install/', {}, 'HEAD'), env);
  assert.equal(res.headers.get('Content-Type'), 'text/plain; charset=utf-8');
  assert.deepEqual(env.seen, ['HEAD /install.sh']);
});

test('other paths pass through untouched', async () => {
  const env = fakeEnv();
  const res = await worker.fetch(get('/', { Accept: 'text/html' }), env);
  assert.equal(await res.text(), HOME);
  assert.equal(res.headers.get('Vary'), null);
  assert.deepEqual(env.seen, ['GET /']);
});
