// The public demo API under https://dispatche.rs/demo/api/ (ARCHITECTURE.md
// §12). It exists so the first request anyone sends with Dispatcher works:
// users and todos CRUD, bearer and cookie auth, slow responses, any status,
// an echo, redirects and gzip, plus an OpenAPI document.
//
// It is stateless on purpose: no KV, D1 or Durable Objects, so it costs
// nothing to keep up and there is nothing to abuse or leak. The data is
// seeded (demo-data.ts) and identical in every isolate. Writes validate their
// input and answer as if they had worked, but nothing persists; they carry
// `X-Demo-Persisted: false`. Limits keep every response small: request
// bodies up to 64 KiB, `per_page` up to 100, `/slow` up to 5 s, at most 10
// redirects. An optional rate-limiting binding (DEMO_RATE_LIMITER) caps
// requests per client.
//
// Errors always have the shape { "error": { "code", "message", "details"? } }.

import {
  DEMO_CREDENTIALS,
  LIMITS,
  PREFIX,
  ROLES,
  SESSION_COOKIE,
  TODOS,
  USERS,
  USER_COUNT,
  type Role,
  type Todo,
  type User,
} from './demo-data.ts';
import { openapi } from './demo-openapi.ts';

export { LIMITS, PREFIX, SESSION_COOKIE };

const REALM = 'dispatcher-demo';
// Not a secret: the demo token is public and documented. The HMAC only makes
// it look like a real signed token.
const SIGNING_KEY = 'dispatcher-demo-signing-key (public, not a secret)';

/** The part of the Workers rate-limiting binding this module uses. */
export interface RateLimiter {
  limit(options: { key: string }): Promise<{ success: boolean }>;
}

export interface DemoEnv {
  DEMO_RATE_LIMITER?: RateLimiter;
}

// ---------------------------------------------------------------------------
// Errors and responses

export class ApiError extends Error {
  status: number;
  code: string;
  details: unknown;
  headers: Record<string, string>;

  constructor(
    status: number,
    code: string,
    message: string,
    details?: unknown,
    headers: Record<string, string> = {},
  ) {
    super(message);
    this.status = status;
    this.code = code;
    this.details = details;
    this.headers = headers;
  }
}

const JSON_TYPE = 'application/json; charset=utf-8';

function json(body: unknown, status = 200, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body, null, 2) + '\n', {
    status,
    headers: { 'Content-Type': JSON_TYPE, ...headers },
  });
}

function errorResponse(error: ApiError): Response {
  const body: { code: string; message: string; details?: unknown } = {
    code: error.code,
    message: error.message,
  };
  if (error.details !== undefined) body.details = error.details;
  return json({ error: body }, error.status, error.headers);
}

const WRITE_HEADERS = { 'X-Demo-Persisted': 'false' };

// ---------------------------------------------------------------------------
// Tokens and sessions

function base64url(bytes: Uint8Array): string {
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

const encoder = new TextEncoder();

async function hmac(data: string): Promise<string> {
  const key = await crypto.subtle.importKey(
    'raw',
    encoder.encode(SIGNING_KEY),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  return base64url(new Uint8Array(await crypto.subtle.sign('HMAC', key, encoder.encode(data))));
}

let tokenCache: Promise<string> | undefined;
let sessionCache: Promise<string> | undefined;

/** The demo account's bearer token: a JWT (HS256) that never expires. */
export function demoToken(): Promise<string> {
  tokenCache ??= (async () => {
    const header = base64url(encoder.encode(JSON.stringify({ alg: 'HS256', typ: 'JWT' })));
    const payload = base64url(
      encoder.encode(
        JSON.stringify({
          iss: 'https://dispatche.rs/demo/api',
          sub: '1',
          email: DEMO_CREDENTIALS.email,
          scope: 'demo',
          iat: 1767225600,
        }),
      ),
    );
    return `${header}.${payload}.${await hmac(`${header}.${payload}`)}`;
  })();
  return tokenCache;
}

/** The value of the demo account's session cookie. */
export function demoSession(): Promise<string> {
  sessionCache ??= (async () => {
    const id = base64url(encoder.encode('session:1'));
    return `${id}.${await hmac(id)}`;
  })();
  return sessionCache;
}

function demoUser(): User {
  return USERS[0] as User;
}

async function requireBearer(request: Request): Promise<void> {
  const header = request.headers.get('Authorization') ?? '';
  const match = /^Bearer\s+(\S+)\s*$/i.exec(header);
  if (!match) {
    throw new ApiError(
      401,
      'unauthorized',
      `This route needs "Authorization: Bearer <token>". Get a token from POST ${PREFIX}/auth/login.`,
      undefined,
      { 'WWW-Authenticate': `Bearer realm="${REALM}"` },
    );
  }
  if (match[1] !== (await demoToken())) {
    throw new ApiError(401, 'invalid_token', 'The bearer token is not valid.', undefined, {
      'WWW-Authenticate': `Bearer realm="${REALM}", error="invalid_token"`,
    });
  }
}

function cookies(request: Request): Map<string, string> {
  const out = new Map<string, string>();
  for (const part of (request.headers.get('Cookie') ?? '').split(';')) {
    const eq = part.indexOf('=');
    if (eq > 0) out.set(part.slice(0, eq).trim(), part.slice(eq + 1).trim());
  }
  return out;
}

function sessionCookie(url: URL, value: string, maxAge: number): string {
  const secure = url.protocol === 'https:' ? '; Secure' : '';
  return `${SESSION_COOKIE}=${value}; Path=${PREFIX}; Max-Age=${maxAge}; HttpOnly; SameSite=Lax${secure}`;
}

// ---------------------------------------------------------------------------
// Request bodies

/** Reads the body, refusing more than LIMITS.bodyBytes. */
async function readBody(request: Request): Promise<Uint8Array> {
  const declared = Number(request.headers.get('Content-Length') ?? '0');
  const tooLarge = () =>
    new ApiError(413, 'body_too_large', `Request bodies are limited to ${LIMITS.bodyBytes} bytes.`, {
      limit: LIMITS.bodyBytes,
    });
  if (declared > LIMITS.bodyBytes) throw tooLarge();
  if (!request.body) return new Uint8Array();
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > LIMITS.bodyBytes) {
      await reader.cancel();
      throw tooLarge();
    }
    chunks.push(value);
  }
  const out = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}

function isJson(request: Request): boolean {
  return /\bjson\b/i.test(request.headers.get('Content-Type') ?? '');
}

function isForm(request: Request): boolean {
  return /application\/x-www-form-urlencoded/i.test(request.headers.get('Content-Type') ?? '');
}

/** A JSON object body. 415 for another content type, 400 for bad JSON. */
async function readObject(request: Request): Promise<Record<string, unknown>> {
  if (!isJson(request)) {
    throw new ApiError(415, 'unsupported_media_type', 'Send a JSON body with "Content-Type: application/json".');
  }
  const text = new TextDecoder().decode(await readBody(request));
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch (e) {
    throw new ApiError(400, 'invalid_json', `The body is not valid JSON: ${(e as Error).message}`);
  }
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new ApiError(400, 'invalid_json', 'The body must be a JSON object.');
  }
  return value as Record<string, unknown>;
}

/** Credentials from a JSON or form body. */
async function readCredentials(request: Request): Promise<{ email: unknown; password: unknown }> {
  if (isForm(request)) {
    const form = new URLSearchParams(new TextDecoder().decode(await readBody(request)));
    return { email: form.get('email'), password: form.get('password') };
  }
  const body = await readObject(request);
  return { email: body.email, password: body.password };
}

function checkCredentials({ email, password }: { email: unknown; password: unknown }): User {
  if (typeof email !== 'string' || typeof password !== 'string') {
    throw new ApiError(422, 'validation_failed', 'Send "email" and "password".', [
      ...(typeof email === 'string' ? [] : [{ field: 'email', message: 'required string' }]),
      ...(typeof password === 'string' ? [] : [{ field: 'password', message: 'required string' }]),
    ]);
  }
  if (email.trim().toLowerCase() !== DEMO_CREDENTIALS.email || password !== DEMO_CREDENTIALS.password) {
    throw new ApiError(
      401,
      'invalid_credentials',
      `Wrong email or password. The demo account is ${DEMO_CREDENTIALS.email} / ${DEMO_CREDENTIALS.password}.`,
    );
  }
  return demoUser();
}

// ---------------------------------------------------------------------------
// Validation

type FieldError = { field: string; message: string };

interface FieldSpec {
  type: 'string' | 'boolean' | 'integer';
  min?: number;
  max?: number;
  pattern?: RegExp;
  oneOf?: readonly string[];
}

/** Validates `body` against `fields`. With `partial`, every field is optional. */
function validate(
  body: Record<string, unknown>,
  fields: Record<string, FieldSpec>,
  required: string[],
  partial: boolean,
): Record<string, unknown> {
  const errors: FieldError[] = [];
  for (const key of Object.keys(body)) {
    if (!(key in fields)) errors.push({ field: key, message: 'unknown field' });
  }
  for (const [name, spec] of Object.entries(fields)) {
    const value = body[name];
    if (value === undefined) {
      if (!partial && required.includes(name)) errors.push({ field: name, message: 'required' });
      continue;
    }
    if (spec.type === 'string') {
      if (typeof value !== 'string') {
        errors.push({ field: name, message: 'must be a string' });
      } else if (value.trim().length < (spec.min ?? 0) || value.length > (spec.max ?? Infinity)) {
        errors.push({ field: name, message: `must be ${spec.min ?? 0} to ${spec.max} characters` });
      } else if (spec.pattern && !spec.pattern.test(value)) {
        errors.push({ field: name, message: 'has an invalid format' });
      } else if (spec.oneOf && !spec.oneOf.includes(value)) {
        errors.push({ field: name, message: `must be one of ${spec.oneOf.join(', ')}` });
      }
    } else if (spec.type === 'boolean') {
      if (typeof value !== 'boolean') errors.push({ field: name, message: 'must be true or false' });
    } else if (
      typeof value !== 'number' ||
      !Number.isInteger(value) ||
      value < (spec.min ?? -Infinity) ||
      value > (spec.max ?? Infinity)
    ) {
      errors.push({ field: name, message: `must be an integer from ${spec.min} to ${spec.max}` });
    }
  }
  if (partial && errors.length === 0 && Object.keys(body).length === 0) {
    errors.push({ field: '', message: 'send at least one field to change' });
  }
  if (errors.length > 0) {
    throw new ApiError(422, 'validation_failed', 'The body has invalid fields.', errors);
  }
  return body;
}

const USER_FIELDS: Record<string, FieldSpec> = {
  name: { type: 'string', min: 1, max: 100 },
  email: { type: 'string', min: 3, max: 200, pattern: /^[^\s@]+@[^\s@]+\.[^\s@]+$/ },
  role: { type: 'string', oneOf: ROLES },
  active: { type: 'boolean' },
};

const TODO_FIELDS: Record<string, FieldSpec> = {
  title: { type: 'string', min: 1, max: 200 },
  completed: { type: 'boolean' },
  user_id: { type: 'integer', min: 1, max: USER_COUNT },
};

function checkEmailFree(email: unknown, except?: number): void {
  if (typeof email !== 'string') return;
  const taken = USERS.find((u) => u.email === email.toLowerCase() && u.id !== except);
  if (taken) {
    throw new ApiError(409, 'conflict', `A user with email ${email} already exists.`, { id: taken.id });
  }
}

// ---------------------------------------------------------------------------
// Pagination and filters

interface Query {
  page: number;
  perPage: number;
}

function intParam(url: URL, name: string, fallback: number, min: number, max: number): number {
  const raw = url.searchParams.get(name);
  if (raw === null || raw === '') return fallback;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < min || n > max) {
    throw new ApiError(400, 'invalid_query', `"${name}" must be an integer from ${min} to ${max}.`, {
      parameter: name,
      value: raw,
    });
  }
  return n;
}

function boolParam(url: URL, name: string): boolean | undefined {
  const raw = url.searchParams.get(name);
  if (raw === null || raw === '') return undefined;
  if (raw === 'true' || raw === '1') return true;
  if (raw === 'false' || raw === '0') return false;
  throw new ApiError(400, 'invalid_query', `"${name}" must be true or false.`, { parameter: name, value: raw });
}

function paging(url: URL): Query {
  return {
    page: intParam(url, 'page', 1, 1, 100_000),
    perPage: intParam(url, 'per_page', LIMITS.perPageDefault, 1, LIMITS.perPageMax),
  };
}

/** A page of `items`, with `X-Total-Count` and a `Link` header (RFC 8288). */
function pageResponse<T>(url: URL, items: readonly T[], { page, perPage }: Query): Response {
  const total = items.length;
  const totalPages = Math.max(1, Math.ceil(total / perPage));
  const data = items.slice((page - 1) * perPage, page * perPage);
  const link = (p: number, rel: string) => {
    const target = new URL(url);
    target.searchParams.set('page', String(p));
    target.searchParams.set('per_page', String(perPage));
    return `<${target.pathname}${target.search}>; rel="${rel}"`;
  };
  const links = [link(1, 'first'), link(totalPages, 'last')];
  if (page > 1) links.push(link(Math.min(page - 1, totalPages), 'prev'));
  if (page < totalPages) links.push(link(page + 1, 'next'));
  return json(
    { data, page, per_page: perPage, total, total_pages: totalPages },
    200,
    { 'X-Total-Count': String(total), Link: links.join(', ') },
  );
}

function idParam(raw: string | undefined, what: string): number {
  const id = Number(raw);
  if (!Number.isInteger(id) || id < 1 || String(id) !== raw) {
    throw new ApiError(400, 'invalid_id', `${what} ids are positive integers.`);
  }
  return id;
}

function findUser(raw: string | undefined): User {
  const id = idParam(raw, 'User');
  const user = USERS[id - 1];
  if (!user) throw new ApiError(404, 'not_found', `No user with id ${id}.`, { id });
  return user;
}

function findTodo(raw: string | undefined): Todo {
  const id = idParam(raw, 'Todo');
  const todo = TODOS[id - 1];
  if (!todo) throw new ApiError(404, 'not_found', `No todo with id ${id}.`, { id });
  return todo;
}

function textMatch(q: string | null, ...fields: string[]): boolean {
  if (!q) return true;
  const needle = q.toLowerCase();
  return fields.some((f) => f.toLowerCase().includes(needle));
}

// ---------------------------------------------------------------------------
// Echo

const SENSITIVE_HEADER = /^(authorization|proxy-authorization|cookie|set-cookie)$|token|secret|password|api[-_]?key|session/i;
// Client addresses and Cloudflare internals are not echoed.
const DROPPED_HEADER = /^(cf-|x-forwarded-|x-real-ip$|true-client-ip$|cdn-loop$)/i;

/** A header value with its secret part replaced by `****`. */
export function maskHeader(name: string, value: string): string {
  const lower = name.toLowerCase();
  if (lower === 'cookie') {
    return value
      .split(';')
      .map((part) => {
        const eq = part.indexOf('=');
        return eq > 0 ? `${part.slice(0, eq).trim()}=****` : part.trim();
      })
      .join('; ');
  }
  const scheme = /^(\w+)\s+\S/.exec(value);
  if ((lower === 'authorization' || lower === 'proxy-authorization') && scheme) {
    return `${scheme[1]} ****`;
  }
  return '****';
}

async function echo(request: Request, url: URL): Promise<Response> {
  const headers: Record<string, string> = {};
  for (const [name, value] of [...request.headers].sort(([a], [b]) => a.localeCompare(b))) {
    if (DROPPED_HEADER.test(name)) continue;
    headers[name] = SENSITIVE_HEADER.test(name) ? maskHeader(name, value) : value;
  }
  const query: Record<string, string | string[]> = {};
  for (const key of new Set(url.searchParams.keys())) {
    const values = url.searchParams.getAll(key);
    query[key] = values.length === 1 ? (values[0] as string) : values;
  }
  const bytes = await readBody(request);
  const text = new TextDecoder('utf-8', { fatal: false }).decode(bytes);
  let parsed: unknown;
  if (bytes.length > 0 && isJson(request)) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = undefined;
    }
  }
  const body: Record<string, unknown> = { size: bytes.length };
  if (bytes.length > 0) body.text = text;
  if (parsed !== undefined) body.json = parsed;
  if (isForm(request)) body.form = Object.fromEntries(new URLSearchParams(text));
  return json({
    method: request.method,
    path: url.pathname,
    query,
    headers,
    body,
  });
}

// ---------------------------------------------------------------------------
// Routes

type Handler = (cx: { request: Request; url: URL; params: Record<string, string> }) => Promise<Response> | Response;

export interface Route {
  method: string;
  /** Path under PREFIX; `:name` segments are parameters. */
  path: string;
  summary: string;
  handler: Handler;
}

const STATUS_TEXT: Record<number, string> = {
  200: 'OK', 201: 'Created', 202: 'Accepted', 204: 'No Content', 301: 'Moved Permanently',
  302: 'Found', 304: 'Not Modified', 307: 'Temporary Redirect', 308: 'Permanent Redirect',
  400: 'Bad Request', 401: 'Unauthorized', 403: 'Forbidden', 404: 'Not Found',
  405: 'Method Not Allowed', 409: 'Conflict', 410: 'Gone', 413: 'Content Too Large',
  415: 'Unsupported Media Type', 418: "I'm a teapot", 422: 'Unprocessable Content',
  429: 'Too Many Requests', 500: 'Internal Server Error', 501: 'Not Implemented',
  502: 'Bad Gateway', 503: 'Service Unavailable', 504: 'Gateway Timeout',
};

const LOGIN_FORM = `<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Demo API session login</title>
<style>body{font:16px system-ui,sans-serif;background:#0a0b0d;color:#e8e9ec;max-width:28rem;margin:4rem auto;padding:0 1rem}input,button{font:inherit;display:block;width:100%;margin:.25rem 0 1rem;padding:.5rem;border-radius:6px;border:1px solid #23252b;background:#121317;color:inherit}button{background:#f2b705;color:#0a0b0d;border:0;font-weight:600}</style>
<h1>Demo API session</h1>
<p>Signs in to the Dispatcher demo API and sets the <code>${SESSION_COOKIE}</code> cookie, for trying browser cookie sync and capture. Nothing here is real.</p>
<section id="app" hidden>
<p id="who"></p>
<p>This page calls the API with your session cookie, like an internal tool would. Capture it with the Dispatcher extension, then click:</p>
<button id="load" type="button">Load my profile and three users</button>
<pre id="out"></pre>
<button id="logout" type="button">Sign out</button>
</section>
<div id="login">
<form method="post" action="${PREFIX}/session/login">
<label>Email <input name="email" type="email" value="${DEMO_CREDENTIALS.email}"></label>
<label>Password <input name="password" type="password" value="${DEMO_CREDENTIALS.password}"></label>
<button type="submit">Sign in</button>
</form>
</div>
<script>
const api = '${PREFIX}';
const get = (path) => fetch(api + path, { headers: { Accept: 'application/json' } });
async function show() {
  const me = await get('/session/me');
  if (!me.ok) return;
  const { user } = await me.json();
  document.getElementById('who').textContent = 'Signed in as ' + user.name + ' (' + user.email + ').';
  document.getElementById('app').hidden = false;
  document.getElementById('login').hidden = true;
}
document.getElementById('load').addEventListener('click', async () => {
  const out = [];
  for (const path of ['/session/me', '/users/1', '/users/2', '/users/3']) {
    const res = await get(path);
    out.push('GET ' + api + path + ' → ' + res.status);
  }
  document.getElementById('out').textContent = out.join('\\n');
});
document.getElementById('logout').addEventListener('click', async () => {
  await fetch(api + '/session/logout', { method: 'POST' });
  location.reload();
});
show();
</script>
`;

export const ROUTES: Route[] = [
  {
    method: 'GET',
    path: '/',
    summary: 'This index: links and the list of endpoints',
    handler: ({ url }) =>
      json({
        name: 'Dispatcher demo API',
        description:
          'A public, stateless API to try Dispatcher against. Seeded data; writes are validated but never persist.',
        docs: 'https://dispatche.rs/demo-api/',
        openapi: `${url.origin}${PREFIX}/openapi.json`,
        credentials: DEMO_CREDENTIALS,
        limits: LIMITS,
        endpoints: ROUTES.map((r) => `${r.method} ${PREFIX}${r.path === '/' ? '' : r.path}`),
      }),
  },
  {
    method: 'GET',
    path: '/openapi.json',
    summary: 'The OpenAPI 3.1 document for this API',
    handler: ({ url }) => json(openapi(url.origin)),
  },
  {
    method: 'GET',
    path: '/health',
    summary: 'Liveness check',
    handler: () => json({ status: 'ok' }),
  },
  {
    method: 'POST',
    path: '/auth/login',
    summary: 'Exchange the demo credentials for a bearer token',
    handler: async ({ request }) => {
      const user = checkCredentials(await readCredentials(request));
      return json({ token: await demoToken(), token_type: 'Bearer', user });
    },
  },
  {
    method: 'GET',
    path: '/me',
    summary: 'The signed-in user (bearer token)',
    handler: async ({ request }) => {
      await requireBearer(request);
      return json(demoUser());
    },
  },
  {
    method: 'GET',
    path: '/users',
    summary: 'List users, paginated, filtered by role, active or q',
    handler: ({ url }) => {
      const query = paging(url);
      const role = url.searchParams.get('role');
      if (role && !ROLES.includes(role as Role)) {
        throw new ApiError(400, 'invalid_query', `"role" must be one of ${ROLES.join(', ')}.`, {
          parameter: 'role',
          value: role,
        });
      }
      const active = boolParam(url, 'active');
      const q = url.searchParams.get('q');
      const users = USERS.filter(
        (u) =>
          (!role || u.role === role) &&
          (active === undefined || u.active === active) &&
          textMatch(q, u.name, u.email),
      );
      return pageResponse(url, users, query);
    },
  },
  {
    method: 'POST',
    path: '/users',
    summary: 'Create a user (bearer token; not persisted)',
    handler: async ({ request }) => {
      await requireBearer(request);
      const body = validate(await readObject(request), USER_FIELDS, ['name', 'email'], false);
      checkEmailFree(body.email);
      const id = USER_COUNT + 1;
      const user: User = {
        id,
        name: body.name as string,
        email: (body.email as string).toLowerCase(),
        role: (body.role as Role | undefined) ?? 'member',
        active: (body.active as boolean | undefined) ?? true,
        created_at: new Date().toISOString(),
      };
      return json(user, 201, { ...WRITE_HEADERS, Location: `${PREFIX}/users/${id}` });
    },
  },
  {
    method: 'GET',
    path: '/users/:id',
    summary: 'Get a user',
    handler: ({ params }) => json(findUser(params.id)),
  },
  {
    method: 'PUT',
    path: '/users/:id',
    summary: 'Replace a user (bearer token; not persisted)',
    handler: async ({ request, params }) => {
      await requireBearer(request);
      const user = findUser(params.id);
      const body = validate(await readObject(request), USER_FIELDS, ['name', 'email'], false);
      checkEmailFree(body.email, user.id);
      return json(
        {
          id: user.id,
          name: body.name,
          email: (body.email as string).toLowerCase(),
          role: body.role ?? 'member',
          active: body.active ?? true,
          created_at: user.created_at,
        },
        200,
        WRITE_HEADERS,
      );
    },
  },
  {
    method: 'PATCH',
    path: '/users/:id',
    summary: 'Change some fields of a user (bearer token; not persisted)',
    handler: async ({ request, params }) => {
      await requireBearer(request);
      const user = findUser(params.id);
      const body = validate(await readObject(request), USER_FIELDS, [], true);
      checkEmailFree(body.email, user.id);
      const email = typeof body.email === 'string' ? body.email.toLowerCase() : user.email;
      return json({ ...user, ...body, email }, 200, WRITE_HEADERS);
    },
  },
  {
    method: 'DELETE',
    path: '/users/:id',
    summary: 'Delete a user (bearer token; not persisted)',
    handler: async ({ request, params }) => {
      await requireBearer(request);
      findUser(params.id);
      return new Response(null, { status: 204, headers: WRITE_HEADERS });
    },
  },
  {
    method: 'GET',
    path: '/users/:id/todos',
    summary: "A user's todos, paginated",
    handler: ({ url, params }) => {
      const user = findUser(params.id);
      return pageResponse(
        url,
        TODOS.filter((t) => t.user_id === user.id),
        paging(url),
      );
    },
  },
  {
    method: 'GET',
    path: '/todos',
    summary: 'List todos, paginated, filtered by user_id, completed or q',
    handler: ({ url }) => {
      const query = paging(url);
      const userId = url.searchParams.has('user_id') ? intParam(url, 'user_id', 0, 1, USER_COUNT) : undefined;
      const completed = boolParam(url, 'completed');
      const q = url.searchParams.get('q');
      const todos = TODOS.filter(
        (t) =>
          (userId === undefined || t.user_id === userId) &&
          (completed === undefined || t.completed === completed) &&
          textMatch(q, t.title),
      );
      return pageResponse(url, todos, query);
    },
  },
  {
    method: 'POST',
    path: '/todos',
    summary: 'Create a todo (bearer token; not persisted)',
    handler: async ({ request }) => {
      await requireBearer(request);
      const body = validate(await readObject(request), TODO_FIELDS, ['title'], false);
      const id = TODOS.length + 1;
      const todo: Todo = {
        id,
        user_id: (body.user_id as number | undefined) ?? demoUser().id,
        title: body.title as string,
        completed: (body.completed as boolean | undefined) ?? false,
        created_at: new Date().toISOString(),
      };
      return json(todo, 201, { ...WRITE_HEADERS, Location: `${PREFIX}/todos/${id}` });
    },
  },
  {
    method: 'GET',
    path: '/todos/:id',
    summary: 'Get a todo',
    handler: ({ params }) => json(findTodo(params.id)),
  },
  {
    method: 'PATCH',
    path: '/todos/:id',
    summary: 'Change some fields of a todo (bearer token; not persisted)',
    handler: async ({ request, params }) => {
      await requireBearer(request);
      const todo = findTodo(params.id);
      const body = validate(await readObject(request), TODO_FIELDS, [], true);
      return json({ ...todo, ...body }, 200, WRITE_HEADERS);
    },
  },
  {
    method: 'DELETE',
    path: '/todos/:id',
    summary: 'Delete a todo (bearer token; not persisted)',
    handler: async ({ request, params }) => {
      await requireBearer(request);
      findTodo(params.id);
      return new Response(null, { status: 204, headers: WRITE_HEADERS });
    },
  },
  {
    method: 'GET',
    path: '/session/login',
    summary: 'An HTML form that signs in with a cookie (for browsers)',
    handler: () =>
      new Response(LOGIN_FORM, { headers: { 'Content-Type': 'text/html; charset=utf-8' } }),
  },
  {
    method: 'POST',
    path: '/session/login',
    summary: 'Sign in with the demo credentials and get a session cookie',
    handler: async ({ request, url }) => {
      const form = isForm(request);
      const user = checkCredentials(await readCredentials(request));
      const cookie = sessionCookie(url, await demoSession(), 86_400);
      // A browser posting the HTML form lands on /session/me.
      if (form && (request.headers.get('Accept') ?? '').includes('text/html')) {
        return new Response(null, {
          status: 303,
          headers: { Location: `${PREFIX}/session/me`, 'Set-Cookie': cookie },
        });
      }
      return json({ user }, 200, { 'Set-Cookie': cookie });
    },
  },
  {
    method: 'GET',
    path: '/session/me',
    summary: `The signed-in user (${SESSION_COOKIE} cookie)`,
    handler: async ({ request }) => {
      const value = cookies(request).get(SESSION_COOKIE);
      if (!value) {
        throw new ApiError(
          401,
          'no_session',
          `This route needs the ${SESSION_COOKIE} cookie. Get one from POST ${PREFIX}/session/login.`,
        );
      }
      if (value !== (await demoSession())) {
        throw new ApiError(401, 'invalid_session', `The ${SESSION_COOKIE} cookie is not valid.`);
      }
      return json({ user: demoUser(), authenticated_by: 'cookie' });
    },
  },
  {
    method: 'POST',
    path: '/session/logout',
    summary: 'Clear the session cookie',
    handler: ({ url }) =>
      new Response(null, { status: 204, headers: { 'Set-Cookie': sessionCookie(url, '', 0) } }),
  },
  {
    method: 'GET',
    path: '/slow',
    summary: `Wait ?ms= milliseconds (default ${LIMITS.slowDefaultMs}, at most ${LIMITS.slowMaxMs}), then answer`,
    handler: async ({ url }) => {
      const ms = intParam(url, 'ms', LIMITS.slowDefaultMs, 0, LIMITS.slowMaxMs);
      await new Promise((resolve) => setTimeout(resolve, ms));
      return json({ waited_ms: ms });
    },
  },
  {
    method: 'GET',
    path: '/status/:code',
    summary: 'Answer with any status from 200 to 599',
    handler: ({ params }) => {
      const code = Number(params.code);
      if (!Number.isInteger(code) || code < 200 || code > 599 || String(code) !== params.code) {
        throw new ApiError(400, 'invalid_status', 'The status must be an integer from 200 to 599.');
      }
      if (code === 204 || code === 205 || code === 304) return new Response(null, { status: code });
      return json({ status: code, description: STATUS_TEXT[code] ?? 'Unknown' }, code);
    },
  },
  ...['GET', 'POST', 'PUT', 'PATCH', 'DELETE'].map(
    (method): Route => ({
      method,
      path: '/echo',
      summary: 'Return the request: method, query, headers (secrets masked) and body',
      handler: ({ request, url }) => echo(request, url),
    }),
  ),
  {
    method: 'GET',
    path: '/redirect/:n',
    summary: `Redirect n times (at most ${LIMITS.redirectsMax}), then answer`,
    handler: ({ params }) => {
      const n = Number(params.n);
      if (!Number.isInteger(n) || n < 0 || n > LIMITS.redirectsMax || String(n) !== params.n) {
        throw new ApiError(400, 'invalid_redirect', `n must be an integer from 0 to ${LIMITS.redirectsMax}.`);
      }
      if (n === 0) return json({ redirected: true, message: 'You followed every redirect.' });
      return new Response(null, { status: 302, headers: { Location: `${PREFIX}/redirect/${n - 1}` } });
    },
  },
  {
    method: 'GET',
    path: '/gzip',
    summary: 'A JSON body sent gzip-compressed when the client accepts it',
    handler: async ({ request }) => {
      const accepts = /\bgzip\b/i.test(request.headers.get('Accept-Encoding') ?? '');
      const body = JSON.stringify({ gzipped: accepts, todos: TODOS.slice(0, 50) }, null, 2) + '\n';
      if (!accepts) return json(JSON.parse(body), 200, { Vary: 'Accept-Encoding' });
      const stream = new Blob([body]).stream().pipeThrough(new CompressionStream('gzip'));
      // encodeBody: 'manual' tells workerd the body is already compressed.
      const init = {
        headers: { 'Content-Type': JSON_TYPE, 'Content-Encoding': 'gzip', Vary: 'Accept-Encoding' },
        encodeBody: 'manual',
      } as ResponseInit;
      return new Response(stream, init);
    },
  },
];

function match(pattern: string, path: string): Record<string, string> | undefined {
  const want = pattern.split('/');
  const have = path.split('/');
  if (want.length !== have.length) return undefined;
  const params: Record<string, string> = {};
  for (let i = 0; i < want.length; i++) {
    const w = want[i] as string;
    const h = have[i] as string;
    if (w.startsWith(':')) {
      if (h === '') return undefined;
      params[w.slice(1)] = decodeURIComponent(h);
    } else if (w !== h) {
      return undefined;
    }
  }
  return params;
}

const CORS_GET = {
  'Access-Control-Allow-Origin': '*',
  'Access-Control-Expose-Headers': 'Link, X-Total-Count',
};

function clientKey(request: Request): string {
  return request.headers.get('CF-Connecting-IP') ?? 'unknown';
}

/** Answers a request under PREFIX. */
export async function handleDemo(request: Request, env: DemoEnv): Promise<Response> {
  const url = new URL(request.url);
  let path = url.pathname.slice(PREFIX.length) || '/';
  if (path.length > 1 && path.endsWith('/')) path = path.slice(0, -1);
  const method = request.method.toUpperCase();

  if (method === 'OPTIONS') {
    return new Response(null, {
      status: 204,
      headers: {
        'Access-Control-Allow-Origin': '*',
        'Access-Control-Allow-Methods': 'GET, HEAD, OPTIONS',
        'Access-Control-Allow-Headers': 'Authorization, Content-Type',
        'Access-Control-Max-Age': '86400',
      },
    });
  }

  let response: Response;
  try {
    if (env.DEMO_RATE_LIMITER) {
      const { success } = await env.DEMO_RATE_LIMITER.limit({ key: clientKey(request) });
      if (!success) {
        throw new ApiError(429, 'rate_limited', 'Too many requests; try again in a minute.', undefined, {
          'Retry-After': '60',
        });
      }
    }
    const lookup = method === 'HEAD' ? 'GET' : method;
    const candidates = ROUTES.map((route) => ({ route, params: match(route.path, path) })).filter(
      (c) => c.params !== undefined,
    );
    const found = candidates.find((c) => c.route.method === lookup);
    if (!found) {
      if (candidates.length === 0) {
        throw new ApiError(404, 'not_found', `No route ${method} ${url.pathname}. See ${PREFIX}/ for the list.`);
      }
      const allowed = [...new Set(candidates.map((c) => c.route.method))];
      if (allowed.includes('GET')) allowed.push('HEAD');
      allowed.push('OPTIONS');
      throw new ApiError(405, 'method_not_allowed', `${method} is not allowed on ${url.pathname}.`, { allowed }, {
        Allow: allowed.join(', '),
      });
    }
    response = await found.route.handler({ request, url, params: found.params ?? {} });
  } catch (e) {
    if (e instanceof ApiError) {
      response = errorResponse(e);
    } else {
      console.error('demo api error', e);
      response = errorResponse(new ApiError(500, 'internal', 'Something went wrong.'));
    }
  }

  const headers = new Headers(response.headers);
  headers.set('Cache-Control', 'no-store');
  if (method === 'GET' || method === 'HEAD') {
    for (const [name, value] of Object.entries(CORS_GET)) headers.set(name, value);
  }
  const init = {
    status: response.status,
    headers,
    // Keep a pre-compressed body as is (see /gzip).
    encodeBody: headers.has('Content-Encoding') ? 'manual' : 'automatic',
  } as ResponseInit;
  return new Response(method === 'HEAD' ? null : response.body, init);
}
