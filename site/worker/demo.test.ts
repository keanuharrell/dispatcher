// Unit tests for the demo API (demo.ts), through the Worker's fetch handler.
// Run with `pnpm test` (node --test, which strips the types).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { gunzipSync } from 'node:zlib';

import { LIMITS, PREFIX, ROUTES, demoSession, demoToken } from './demo.ts';
import { TODOS, USERS } from './demo-data.ts';
import worker, { type Env } from './index.ts';

const ORIGIN = 'https://dispatche.rs';

function env(limited = false): Env & { assets: string[]; keys: string[] } {
  const assets: string[] = [];
  const keys: string[] = [];
  return {
    assets,
    keys,
    ASSETS: {
      async fetch(request: Request): Promise<Response> {
        assets.push(new URL(request.url).pathname);
        return new Response('asset');
      },
    },
    DEMO_RATE_LIMITER: {
      async limit({ key }: { key: string }) {
        keys.push(key);
        return { success: !limited };
      },
    },
  };
}

interface Options {
  headers?: Record<string, string>;
  body?: string | Uint8Array<ArrayBuffer>;
  json?: unknown;
  token?: boolean;
}

async function call(method: string, path: string, options: Options = {}, e: Env = env()): Promise<Response> {
  const headers: Record<string, string> = { ...options.headers };
  let body = options.body;
  if (options.json !== undefined) {
    headers['Content-Type'] = 'application/json';
    body = JSON.stringify(options.json);
  }
  if (options.token) headers.Authorization = `Bearer ${await demoToken()}`;
  return worker.fetch(new Request(`${ORIGIN}${PREFIX}${path}`, { method, headers, body }), e);
}

async function json(res: Response): Promise<any> {
  assert.match(res.headers.get('Content-Type') ?? '', /^application\/json/);
  return res.json();
}

async function expectError(res: Response, status: number, code: string): Promise<any> {
  assert.equal(res.status, status);
  const body = await json(res);
  assert.equal(body.error.code, code, JSON.stringify(body));
  assert.equal(typeof body.error.message, 'string');
  return body.error;
}

// --- meta -------------------------------------------------------------------

test('the index lists every route, with and without a trailing slash', async () => {
  for (const path of ['', '/']) {
    const res = await call('GET', path);
    assert.equal(res.status, 200);
    const body = await json(res);
    assert.equal(body.endpoints.length, ROUTES.length);
    assert.ok(body.endpoints.includes(`GET ${PREFIX}/users/:id`));
    assert.deepEqual(body.credentials, { email: 'demo@dispatche.rs', password: 'dispatcher' });
  }
});

test('health, CORS and no-store on GET', async () => {
  const e = env();
  const res = await call('GET', '/health', {}, e);
  assert.deepEqual(await json(res), { status: 'ok' });
  assert.equal(res.headers.get('Access-Control-Allow-Origin'), '*');
  assert.equal(res.headers.get('Cache-Control'), 'no-store');
  assert.deepEqual(e.assets, [], 'the demo API never reaches the assets');
});

test('HEAD answers like GET without a body', async () => {
  const res = await call('HEAD', '/users');
  assert.equal(res.status, 200);
  assert.equal(res.headers.get('X-Total-Count'), '50');
  assert.equal(await res.text(), '');
});

test('preflight allows GET from any origin; writes get no CORS headers', async () => {
  const pre = await call('OPTIONS', '/users', { headers: { Origin: 'https://example.com' } });
  assert.equal(pre.status, 204);
  assert.equal(pre.headers.get('Access-Control-Allow-Origin'), '*');
  assert.match(pre.headers.get('Access-Control-Allow-Methods') ?? '', /GET/);
  assert.match(pre.headers.get('Access-Control-Allow-Headers') ?? '', /Authorization/);
  const post = await call('POST', '/echo', { body: 'x' });
  assert.equal(post.headers.get('Access-Control-Allow-Origin'), null);
});

test('unknown routes are 404 and wrong methods 405, as JSON', async () => {
  await expectError(await call('GET', '/nope'), 404, 'not_found');
  const res = await call('POST', '/health');
  const error = await expectError(res, 405, 'method_not_allowed');
  assert.equal(res.headers.get('Allow'), 'GET, HEAD, OPTIONS');
  assert.deepEqual(error.details.allowed, ['GET', 'HEAD', 'OPTIONS']);
});

test('the rate limiter is consulted per client and answers 429', async () => {
  const e = env(true);
  const res = await call('GET', '/health', { headers: { 'CF-Connecting-IP': '203.0.113.7' } }, e);
  await expectError(res, 429, 'rate_limited');
  assert.equal(res.headers.get('Retry-After'), '60');
  assert.deepEqual(e.keys, ['203.0.113.7']);
});

test('works without a rate limiter binding', async () => {
  const res = await worker.fetch(new Request(`${ORIGIN}${PREFIX}/health`), {
    ASSETS: { fetch: async () => new Response('asset') },
  });
  assert.equal(res.status, 200);
});

// --- OpenAPI ----------------------------------------------------------------

test('openapi.json is OpenAPI 3.1 and matches the routes exactly', async () => {
  const doc = await json(await call('GET', '/openapi.json'));
  assert.equal(doc.openapi, '3.1.0');
  assert.equal(doc.servers[0].url, `${ORIGIN}${PREFIX}`);
  const documented = new Set<string>();
  for (const [path, item] of Object.entries<Record<string, unknown>>(doc.paths)) {
    for (const method of Object.keys(item)) {
      if (method === 'parameters') continue;
      documented.add(`${method.toUpperCase()} ${path}`);
    }
  }
  const routed = new Set(ROUTES.map((r) => `${r.method} ${r.path.replace(/:(\w+)/g, '{$1}')}`));
  assert.deepEqual([...documented].sort(), [...routed].sort());

  // Every $ref resolves.
  const text = JSON.stringify(doc);
  for (const [, kind, name] of text.matchAll(/"#\/components\/(\w+)\/(\w+)"/g)) {
    assert.ok(doc.components[kind as string][name as string], `missing ${kind}/${name}`);
  }
  // Path parameters are declared.
  for (const [path, item] of Object.entries<any>(doc.paths)) {
    for (const [, name] of path.matchAll(/\{(\w+)\}/g)) {
      const declared = [item.parameters ?? [], ...Object.values<any>(item).map((op) => op.parameters ?? [])]
        .flat()
        .some((p: any) => p.in === 'path' && p.name === name);
      assert.ok(declared, `${path} does not declare {${name}}`);
    }
  }
});

test('openapi.json names the local server first under wrangler dev', async () => {
  const res = await worker.fetch(new Request(`http://localhost:8787${PREFIX}/openapi.json`), env());
  const doc = await res.json();
  assert.deepEqual(
    doc.servers.map((s: any) => s.url),
    ['http://localhost:8787/demo/api', 'https://dispatche.rs/demo/api'],
  );
});

// --- auth -------------------------------------------------------------------

test('login with the demo credentials returns the bearer token (JSON or form)', async () => {
  const token = await demoToken();
  assert.match(token, /^[\w-]+\.[\w-]+\.[\w-]+$/);
  const res = await call('POST', '/auth/login', { json: { email: 'demo@dispatche.rs', password: 'dispatcher' } });
  assert.equal(res.status, 200);
  const body = await json(res);
  assert.equal(body.token, token);
  assert.equal(body.token_type, 'Bearer');
  assert.equal(body.user.id, 1);
  const form = await call('POST', '/auth/login', {
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: 'email=DEMO%40dispatche.rs&password=dispatcher',
  });
  assert.equal((await json(form)).token, token);
  // Same token every time and in every isolate: it is deterministic.
  const payload = JSON.parse(Buffer.from(token.split('.')[1] as string, 'base64url').toString());
  assert.equal(payload.email, 'demo@dispatche.rs');
});

test('login failures', async () => {
  await expectError(await call('POST', '/auth/login', { json: { email: 'demo@dispatche.rs', password: 'x' } }), 401, 'invalid_credentials');
  const missing = await expectError(await call('POST', '/auth/login', { json: {} }), 422, 'validation_failed');
  assert.deepEqual(missing.details.map((d: any) => d.field), ['email', 'password']);
  await expectError(await call('POST', '/auth/login', { body: 'email=a' }), 415, 'unsupported_media_type');
  await expectError(
    await call('POST', '/auth/login', { headers: { 'Content-Type': 'application/json' }, body: '{nope' }),
    400,
    'invalid_json',
  );
  await expectError(
    await call('POST', '/auth/login', { headers: { 'Content-Type': 'application/json' }, body: '[1]' }),
    400,
    'invalid_json',
  );
});

test('/me needs a valid bearer token', async () => {
  const res = await call('GET', '/me');
  await expectError(res, 401, 'unauthorized');
  assert.match(res.headers.get('WWW-Authenticate') ?? '', /^Bearer realm=/);
  const bad = await call('GET', '/me', { headers: { Authorization: 'Bearer nope' } });
  await expectError(bad, 401, 'invalid_token');
  assert.match(bad.headers.get('WWW-Authenticate') ?? '', /invalid_token/);
  const ok = await call('GET', '/me', { token: true });
  assert.equal((await json(ok)).email, 'demo@dispatche.rs');
});

// --- users ------------------------------------------------------------------

test('seeded data is deterministic and well formed', () => {
  assert.equal(USERS.length, 50);
  assert.equal(TODOS.length, 200);
  assert.equal(new Set(USERS.map((u) => u.email)).size, 50);
  assert.equal(USERS[1]?.email, USERS[1]?.email.toLowerCase());
  assert.ok(TODOS.every((t) => t.user_id >= 1 && t.user_id <= 50));
});

test('list users: pagination, Link and X-Total-Count', async () => {
  const res = await call('GET', '/users?page=2&per_page=20');
  const body = await json(res);
  assert.equal(body.page, 2);
  assert.equal(body.per_page, 20);
  assert.equal(body.total, 50);
  assert.equal(body.total_pages, 3);
  assert.deepEqual(body.data.map((u: any) => u.id), Array.from({ length: 20 }, (_, i) => i + 21));
  assert.equal(res.headers.get('X-Total-Count'), '50');
  const link = res.headers.get('Link') ?? '';
  assert.match(link, /page=3&per_page=20>; rel="next"/);
  assert.match(link, /page=1&per_page=20>; rel="prev"/);
  assert.match(link, /rel="last"/);

  const defaults = await json(await call('GET', '/users'));
  assert.equal(defaults.per_page, LIMITS.perPageDefault);
  const beyond = await json(await call('GET', '/users?page=99'));
  assert.deepEqual(beyond.data, []);
});

test('list users: filters', async () => {
  const admins = await json(await call('GET', '/users?role=admin&per_page=100'));
  assert.ok(admins.total > 0);
  assert.ok(admins.data.every((u: any) => u.role === 'admin'));
  const inactive = await json(await call('GET', '/users?active=false&per_page=100'));
  assert.ok(inactive.data.every((u: any) => u.active === false));
  const q = await json(await call('GET', '/users?q=DEMO'));
  assert.deepEqual(q.data.map((u: any) => u.id), [1]);
});

test('list users: invalid queries and the per_page cap', async () => {
  await expectError(await call('GET', `/users?per_page=${LIMITS.perPageMax + 1}`), 400, 'invalid_query');
  await expectError(await call('GET', '/users?page=0'), 400, 'invalid_query');
  await expectError(await call('GET', '/users?page=abc'), 400, 'invalid_query');
  await expectError(await call('GET', '/users?role=owner'), 400, 'invalid_query');
  await expectError(await call('GET', '/users?active=maybe'), 400, 'invalid_query');
  const max = await json(await call('GET', `/users?per_page=${LIMITS.perPageMax}`));
  assert.equal(max.data.length, 50);
});

test('get a user', async () => {
  assert.deepEqual(await json(await call('GET', '/users/7')), USERS[6]);
  await expectError(await call('GET', '/users/51'), 404, 'not_found');
  await expectError(await call('GET', '/users/abc'), 400, 'invalid_id');
  await expectError(await call('GET', '/users/007'), 400, 'invalid_id');
});

test('create a user: validated, needs a token, not persisted', async () => {
  const input = { name: 'Ada Lovelace', email: 'Ada@Example.org' };
  await expectError(await call('POST', '/users', { json: input }), 401, 'unauthorized');
  const res = await call('POST', '/users', { json: input, token: true });
  assert.equal(res.status, 201);
  assert.equal(res.headers.get('Location'), `${PREFIX}/users/51`);
  assert.equal(res.headers.get('X-Demo-Persisted'), 'false');
  const user = await json(res);
  assert.equal(user.id, 51);
  assert.equal(user.email, 'ada@example.org');
  assert.equal(user.role, 'member');
  assert.equal(user.active, true);
  // Nothing was stored.
  await expectError(await call('GET', '/users/51'), 404, 'not_found');

  const invalid = await expectError(
    await call('POST', '/users', { json: { name: '', email: 'nope', role: 'owner', extra: 1 }, token: true }),
    422,
    'validation_failed',
  );
  assert.deepEqual(invalid.details.map((d: any) => d.field).sort(), ['email', 'extra', 'name', 'role']);
  await expectError(
    await call('POST', '/users', { json: { name: 'Dup', email: 'demo@dispatche.rs' }, token: true }),
    409,
    'conflict',
  );
  await expectError(await call('POST', '/users', { body: 'name=x', token: true }), 415, 'unsupported_media_type');
});

test('replace, update and delete a user', async () => {
  const put = await call('PUT', '/users/2', { json: { name: 'New Name', email: 'new@example.com' }, token: true });
  assert.equal(put.status, 200);
  assert.deepEqual(await json(put), {
    id: 2,
    name: 'New Name',
    email: 'new@example.com',
    role: 'member',
    active: true,
    created_at: USERS[1]?.created_at,
  });
  await expectError(await call('PUT', '/users/2', { json: { name: 'x' }, token: true }), 422, 'validation_failed');

  const patch = await call('PATCH', '/users/2', { json: { role: 'admin' }, token: true });
  assert.equal(patch.headers.get('X-Demo-Persisted'), 'false');
  assert.deepEqual(await json(patch), { ...USERS[1], role: 'admin' });
  await expectError(await call('PATCH', '/users/2', { json: {}, token: true }), 422, 'validation_failed');
  await expectError(await call('PATCH', '/users/2', { json: { active: 'yes' }, token: true }), 422, 'validation_failed');
  await expectError(await call('PATCH', '/users/99', { json: { role: 'admin' }, token: true }), 404, 'not_found');
  await expectError(await call('PATCH', '/users/2', { json: { role: 'admin' } }), 401, 'unauthorized');

  const del = await call('DELETE', '/users/2', { token: true });
  assert.equal(del.status, 204);
  assert.equal(await del.text(), '');
  await expectError(await call('DELETE', '/users/99', { token: true }), 404, 'not_found');
  await expectError(await call('DELETE', '/users/2'), 401, 'unauthorized');
});

test("a user's todos", async () => {
  const body = await json(await call('GET', '/users/3/todos?per_page=100'));
  const expected = TODOS.filter((t) => t.user_id === 3);
  assert.equal(body.total, expected.length);
  assert.deepEqual(body.data, expected);
  await expectError(await call('GET', '/users/99/todos'), 404, 'not_found');
});

// --- todos ------------------------------------------------------------------

test('list todos with filters', async () => {
  const all = await json(await call('GET', '/todos'));
  assert.equal(all.total, 200);
  assert.equal(all.data.length, 10);
  const done = await json(await call('GET', '/todos?completed=true&user_id=1&per_page=100'));
  assert.ok(done.data.every((t: any) => t.completed && t.user_id === 1));
  assert.equal(done.total, TODOS.filter((t) => t.completed && t.user_id === 1).length);
  const q = await json(await call('GET', '/todos?q=pagination&per_page=100'));
  assert.ok(q.data.length > 0 && q.data.every((t: any) => t.title.includes('pagination')));
  await expectError(await call('GET', '/todos?user_id=0'), 400, 'invalid_query');
  await expectError(await call('GET', '/todos?completed=x'), 400, 'invalid_query');
});

test('todo CRUD', async () => {
  assert.deepEqual(await json(await call('GET', '/todos/5')), TODOS[4]);
  await expectError(await call('GET', '/todos/201'), 404, 'not_found');

  const created = await call('POST', '/todos', { json: { title: 'Try Dispatcher' }, token: true });
  assert.equal(created.status, 201);
  assert.equal(created.headers.get('Location'), `${PREFIX}/todos/201`);
  const todo = await json(created);
  assert.deepEqual({ ...todo, created_at: undefined }, {
    id: 201,
    user_id: 1,
    title: 'Try Dispatcher',
    completed: false,
    created_at: undefined,
  });
  await expectError(await call('POST', '/todos', { json: { title: 'x', user_id: 51 }, token: true }), 422, 'validation_failed');
  await expectError(await call('POST', '/todos', { json: { title: 'x' } }), 401, 'unauthorized');

  const patched = await json(await call('PATCH', '/todos/5', { json: { completed: true }, token: true }));
  assert.deepEqual(patched, { ...TODOS[4], completed: true });
  const del = await call('DELETE', '/todos/5', { token: true });
  assert.equal(del.status, 204);
  await expectError(await call('PUT', '/todos/5', { json: {}, token: true }), 405, 'method_not_allowed');
});

// --- session cookie ---------------------------------------------------------

test('session login sets a cookie that /session/me accepts', async () => {
  const res = await call('POST', '/session/login', { json: { email: 'demo@dispatche.rs', password: 'dispatcher' } });
  assert.equal(res.status, 200);
  const cookie = res.headers.get('Set-Cookie') ?? '';
  assert.match(cookie, /^demo_session=[\w.-]+; Path=\/demo\/api; Max-Age=86400; HttpOnly; SameSite=Lax; Secure$/);
  const value = cookie.split(';')[0] as string;
  assert.equal(value, `demo_session=${await demoSession()}`);

  const me = await call('GET', '/session/me', { headers: { Cookie: `theme=dark; ${value}` } });
  const body = await json(me);
  assert.equal(body.user.id, 1);
  assert.equal(body.authenticated_by, 'cookie');

  await expectError(await call('GET', '/session/me'), 401, 'no_session');
  await expectError(await call('GET', '/session/me', { headers: { Cookie: 'demo_session=nope' } }), 401, 'invalid_session');
  await expectError(await call('POST', '/session/login', { json: { email: 'x', password: 'y' } }), 401, 'invalid_credentials');
});

test('session cookie is not Secure on plain http (wrangler dev)', async () => {
  const res = await worker.fetch(
    new Request(`http://localhost:8787${PREFIX}/session/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ email: 'demo@dispatche.rs', password: 'dispatcher' }),
    }),
    env(),
  );
  assert.doesNotMatch(res.headers.get('Set-Cookie') ?? '', /Secure/);
});

test('a browser gets a form, and its post is redirected to /session/me', async () => {
  const form = await call('GET', '/session/login');
  assert.match(form.headers.get('Content-Type') ?? '', /text\/html/);
  assert.match(await form.text(), /<form method="post" action="\/demo\/api\/session\/login">/);
  const post = await call('POST', '/session/login', {
    headers: { 'Content-Type': 'application/x-www-form-urlencoded', Accept: 'text/html' },
    body: 'email=demo%40dispatche.rs&password=dispatcher',
  });
  assert.equal(post.status, 303);
  assert.equal(post.headers.get('Location'), `${PREFIX}/session/me`);
  assert.match(post.headers.get('Set-Cookie') ?? '', /^demo_session=/);
});

test('logout clears the cookie', async () => {
  const res = await call('POST', '/session/logout');
  assert.equal(res.status, 204);
  assert.match(res.headers.get('Set-Cookie') ?? '', /^demo_session=; .*Max-Age=0/);
});

// --- playground -------------------------------------------------------------

test('slow waits and caps ms', async () => {
  const started = Date.now();
  const body = await json(await call('GET', '/slow?ms=50'));
  assert.deepEqual(body, { waited_ms: 50 });
  assert.ok(Date.now() - started >= 45);
  await expectError(await call('GET', `/slow?ms=${LIMITS.slowMaxMs + 1}`), 400, 'invalid_query');
  await expectError(await call('GET', '/slow?ms=-1'), 400, 'invalid_query');
});

test('status returns any code from 200 to 599', async () => {
  const teapot = await call('GET', '/status/418');
  assert.equal(teapot.status, 418);
  assert.deepEqual(await json(teapot), { status: 418, description: "I'm a teapot" });
  const created = await call('GET', '/status/201');
  assert.equal(created.status, 201);
  const empty = await call('GET', '/status/204');
  assert.equal(empty.status, 204);
  assert.equal(await empty.text(), '');
  const odd = await call('GET', '/status/599');
  assert.equal((await json(odd)).description, 'Unknown');
  for (const bad of ['199', '600', 'abc', '2000']) {
    await expectError(await call('GET', `/status/${bad}`), 400, 'invalid_status');
  }
});

test('echo returns the request with secrets masked and addresses dropped', async () => {
  const res = await call('POST', '/echo?a=1&a=2&b=x', {
    headers: {
      Authorization: 'Bearer abc.def',
      Cookie: 'sid=123; theme=dark',
      'X-Api-Key': 'k',
      'X-Custom': 'visible',
      'CF-Connecting-IP': '203.0.113.7',
      'X-Forwarded-For': '203.0.113.7',
    },
    json: { hello: 'world' },
  });
  const body = await json(res);
  assert.equal(body.method, 'POST');
  assert.equal(body.path, `${PREFIX}/echo`);
  assert.deepEqual(body.query, { a: ['1', '2'], b: 'x' });
  assert.equal(body.headers.authorization, 'Bearer ****');
  assert.equal(body.headers.cookie, 'sid=****; theme=****');
  assert.equal(body.headers['x-api-key'], '****');
  assert.equal(body.headers['x-custom'], 'visible');
  assert.equal(body.headers['cf-connecting-ip'], undefined);
  assert.equal(body.headers['x-forwarded-for'], undefined);
  assert.deepEqual(body.body, { size: 17, text: '{"hello":"world"}', json: { hello: 'world' } });

  const form = await json(
    await call('PUT', '/echo', { headers: { 'Content-Type': 'application/x-www-form-urlencoded' }, body: 'x=1&y=2' }),
  );
  assert.deepEqual(form.body.form, { x: '1', y: '2' });
  for (const method of ['GET', 'PATCH', 'DELETE']) {
    assert.equal((await json(await call(method, '/echo'))).method, method);
  }
  const get = await json(await call('GET', '/echo'));
  assert.deepEqual(get.body, { size: 0 });
});

test('request bodies over the limit are refused with 413', async () => {
  const big = new Uint8Array(LIMITS.bodyBytes + 1).fill(97);
  await expectError(await call('POST', '/echo', { body: big }), 413, 'body_too_large');
  // Without a Content-Length too (a stream): the reader stops at the limit.
  const stream = new ReadableStream({
    start(controller) {
      for (let i = 0; i < 3; i++) controller.enqueue(new Uint8Array(LIMITS.bodyBytes / 2));
      controller.close();
    },
  });
  const res = await worker.fetch(
    new Request(`${ORIGIN}${PREFIX}/echo`, { method: 'POST', body: stream, duplex: 'half' } as RequestInit),
    env(),
  );
  await expectError(res, 413, 'body_too_large');
  const exact = await json(await call('POST', '/echo', { body: new Uint8Array(LIMITS.bodyBytes).fill(97) }));
  assert.equal(exact.body.size, LIMITS.bodyBytes);
});

test('redirect chains end in JSON, and n is capped', async () => {
  const res = await call('GET', '/redirect/3');
  assert.equal(res.status, 302);
  assert.equal(res.headers.get('Location'), `${PREFIX}/redirect/2`);
  assert.deepEqual(await json(await call('GET', '/redirect/0')), {
    redirected: true,
    message: 'You followed every redirect.',
  });
  await expectError(await call('GET', `/redirect/${LIMITS.redirectsMax + 1}`), 400, 'invalid_redirect');
});

test('gzip compresses when the client accepts it', async () => {
  const res = await call('GET', '/gzip', { headers: { 'Accept-Encoding': 'gzip, br' } });
  assert.equal(res.headers.get('Content-Encoding'), 'gzip');
  assert.match(res.headers.get('Vary') ?? '', /Accept-Encoding/);
  const body = JSON.parse(gunzipSync(Buffer.from(await res.arrayBuffer())).toString());
  assert.equal(body.gzipped, true);
  assert.equal(body.todos.length, 50);
  const plain = await call('GET', '/gzip', { headers: { 'Accept-Encoding': 'identity' } });
  assert.equal(plain.headers.get('Content-Encoding'), null);
  assert.equal((await json(plain)).gzipped, false);
});

test('responses stay small', async () => {
  for (const path of ['/users?per_page=100', '/todos?per_page=100', '/openapi.json', '/gzip']) {
    const res = await call('GET', path);
    const size = (await res.arrayBuffer()).byteLength;
    assert.ok(size < 64 * 1024, `${path} is ${size} bytes`);
  }
});

test('paths outside the prefix still go to the assets', async () => {
  const e = env();
  const res = await worker.fetch(new Request(`${ORIGIN}/demo/apis`), e);
  assert.equal(await res.text(), 'asset');
  assert.deepEqual(e.assets, ['/demo/apis']);
  assert.deepEqual(e.keys, []);
});
