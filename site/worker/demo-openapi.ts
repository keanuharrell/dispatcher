// The OpenAPI 3.1 document served at /demo/api/openapi.json. Hand-written to
// read well; demo.test.ts checks that its paths and methods match the
// routes in demo.ts exactly, and that the examples it shows are real.

import { DEMO_CREDENTIALS, LIMITS, PREFIX, ROLES, SESSION_COOKIE, USER_COUNT } from './demo-data.ts';

type Schema = Record<string, unknown>;

const ref = (name: string): Schema => ({ $ref: `#/components/schemas/${name}` });
const jsonContent = (schema: Schema) => ({ 'application/json': { schema } });
const ok = (description: string, schema: Schema) => ({ description, content: jsonContent(schema) });
const error = (description: string) => ({ $ref: `#/components/responses/${description}` });

const idParam = (what: string) => ({
  name: 'id',
  in: 'path',
  required: true,
  description: `The ${what} id.`,
  schema: { type: 'integer', minimum: 1 },
});

const pageParams = [
  { name: 'page', in: 'query', description: 'Page number, from 1.', schema: { type: 'integer', minimum: 1, default: 1 } },
  {
    name: 'per_page',
    in: 'query',
    description: 'Items per page.',
    schema: { type: 'integer', minimum: 1, maximum: LIMITS.perPageMax, default: LIMITS.perPageDefault },
  },
];

const pageHeaders = {
  'X-Total-Count': { description: 'Items matching the filters.', schema: { type: 'integer' } },
  Link: { description: 'first, last, prev and next pages (RFC 8288).', schema: { type: 'string' } },
};

const page = (item: string): Schema => ({
  type: 'object',
  required: ['data', 'page', 'per_page', 'total', 'total_pages'],
  properties: {
    data: { type: 'array', items: ref(item) },
    page: { type: 'integer' },
    per_page: { type: 'integer' },
    total: { type: 'integer' },
    total_pages: { type: 'integer' },
  },
});

const persisted = {
  'X-Demo-Persisted': { description: 'Always "false": writes are never stored.', schema: { type: 'string' } },
};

const bearer = [{ bearer: [] }];
const jsonBody = (schema: Schema, required = true) => ({ required, content: jsonContent(schema) });

const credentialsBody = {
  required: true,
  content: {
    'application/json': { schema: ref('Credentials') },
    'application/x-www-form-urlencoded': { schema: ref('Credentials') },
  },
};

const echoOperation = (method: string) => ({
  summary: 'Return the request',
  description:
    'Returns the method, path, query, headers and body. Credentials (Authorization, Cookie, and headers named like token, secret, password, api key or session) are masked; client addresses and Cloudflare headers are left out.',
  operationId: `echo${method}`,
  tags: ['playground'],
  ...(method === 'Get' || method === 'Delete'
    ? {}
    : { requestBody: { required: false, content: { '*/*': { schema: {} } } } }),
  responses: { '200': ok('The request.', ref('Echo')), '413': error('BodyTooLarge') },
});

/** The document, with `origin` (where it was fetched from) as the first server. */
export function openapi(origin: string): Schema {
  const servers = [{ url: `${origin}${PREFIX}`, description: 'This server' }];
  if (origin !== 'https://dispatche.rs') {
    servers.push({ url: `https://dispatche.rs${PREFIX}`, description: 'Public demo' });
  }
  return {
    openapi: '3.1.0',
    info: {
      title: 'Dispatcher demo API',
      version: '1.0.0',
      summary: 'A public, stateless API to try Dispatcher against.',
      description: `Seeded users and todos, bearer and cookie auth, slow responses, any status, an echo, redirects and gzip. Writes are validated and answered but never persist. Demo account: ${DEMO_CREDENTIALS.email} / ${DEMO_CREDENTIALS.password}. Request bodies are limited to ${LIMITS.bodyBytes} bytes. Errors have the shape {"error": {"code", "message", "details"?}}.`,
    },
    externalDocs: { description: 'Demo API guide', url: 'https://dispatche.rs/demo-api/' },
    servers,
    tags: [
      { name: 'meta' },
      { name: 'auth' },
      { name: 'users' },
      { name: 'todos' },
      { name: 'session', description: `Cookie auth with ${SESSION_COOKIE}, for browser cookie sync.` },
      { name: 'playground' },
    ],
    paths: {
      '/': {
        get: {
          summary: 'Index',
          operationId: 'index',
          tags: ['meta'],
          responses: { '200': ok('Links, demo credentials, limits and endpoints.', { type: 'object' }) },
        },
      },
      '/openapi.json': {
        get: {
          summary: 'This document',
          operationId: 'openapi',
          tags: ['meta'],
          responses: { '200': ok('The OpenAPI 3.1 document.', { type: 'object' }) },
        },
      },
      '/health': {
        get: {
          summary: 'Liveness check',
          operationId: 'health',
          tags: ['meta'],
          responses: {
            '200': ok('Up.', {
              type: 'object',
              required: ['status'],
              properties: { status: { const: 'ok' } },
            }),
          },
        },
      },
      '/auth/login': {
        post: {
          summary: 'Get a bearer token',
          description: `Only the demo account works. The token never expires and is the same for everyone.`,
          operationId: 'login',
          tags: ['auth'],
          requestBody: credentialsBody,
          responses: {
            '200': ok('Signed in.', ref('Token')),
            '401': error('InvalidCredentials'),
            '422': error('ValidationFailed'),
          },
        },
      },
      '/me': {
        get: {
          summary: 'The signed-in user',
          operationId: 'me',
          tags: ['auth'],
          security: bearer,
          responses: { '200': ok('The demo user.', ref('User')), '401': error('Unauthorized') },
        },
      },
      '/users': {
        get: {
          summary: 'List users',
          operationId: 'listUsers',
          tags: ['users'],
          parameters: [
            ...pageParams,
            { name: 'role', in: 'query', schema: { type: 'string', enum: ROLES } },
            { name: 'active', in: 'query', schema: { type: 'boolean' } },
            { name: 'q', in: 'query', description: 'Substring of the name or email.', schema: { type: 'string' } },
          ],
          responses: {
            '200': { ...ok('A page of users.', page('User')), headers: pageHeaders },
            '400': error('InvalidQuery'),
          },
        },
        post: {
          summary: 'Create a user',
          operationId: 'createUser',
          tags: ['users'],
          security: bearer,
          requestBody: jsonBody(ref('NewUser')),
          responses: {
            '201': {
              ...ok('The user that would have been created.', ref('User')),
              headers: { ...persisted, Location: { schema: { type: 'string' } } },
            },
            '401': error('Unauthorized'),
            '409': error('Conflict'),
            '422': error('ValidationFailed'),
          },
        },
      },
      '/users/{id}': {
        parameters: [idParam('user')],
        get: {
          summary: 'Get a user',
          operationId: 'getUser',
          tags: ['users'],
          responses: { '200': ok('The user.', ref('User')), '404': error('NotFound') },
        },
        put: {
          summary: 'Replace a user',
          operationId: 'replaceUser',
          tags: ['users'],
          security: bearer,
          requestBody: jsonBody(ref('NewUser')),
          responses: {
            '200': { ...ok('The user as it would be.', ref('User')), headers: persisted },
            '401': error('Unauthorized'),
            '404': error('NotFound'),
            '409': error('Conflict'),
            '422': error('ValidationFailed'),
          },
        },
        patch: {
          summary: 'Change some fields of a user',
          operationId: 'updateUser',
          tags: ['users'],
          security: bearer,
          requestBody: jsonBody(ref('UserPatch')),
          responses: {
            '200': { ...ok('The user as it would be.', ref('User')), headers: persisted },
            '401': error('Unauthorized'),
            '404': error('NotFound'),
            '409': error('Conflict'),
            '422': error('ValidationFailed'),
          },
        },
        delete: {
          summary: 'Delete a user',
          operationId: 'deleteUser',
          tags: ['users'],
          security: bearer,
          responses: {
            '204': { description: 'Would have been deleted.', headers: persisted },
            '401': error('Unauthorized'),
            '404': error('NotFound'),
          },
        },
      },
      '/users/{id}/todos': {
        get: {
          summary: "A user's todos",
          operationId: 'listUserTodos',
          tags: ['users', 'todos'],
          parameters: [idParam('user'), ...pageParams],
          responses: {
            '200': { ...ok('A page of todos.', page('Todo')), headers: pageHeaders },
            '404': error('NotFound'),
          },
        },
      },
      '/todos': {
        get: {
          summary: 'List todos',
          operationId: 'listTodos',
          tags: ['todos'],
          parameters: [
            ...pageParams,
            { name: 'user_id', in: 'query', schema: { type: 'integer', minimum: 1, maximum: USER_COUNT } },
            { name: 'completed', in: 'query', schema: { type: 'boolean' } },
            { name: 'q', in: 'query', description: 'Substring of the title.', schema: { type: 'string' } },
          ],
          responses: {
            '200': { ...ok('A page of todos.', page('Todo')), headers: pageHeaders },
            '400': error('InvalidQuery'),
          },
        },
        post: {
          summary: 'Create a todo',
          operationId: 'createTodo',
          tags: ['todos'],
          security: bearer,
          requestBody: jsonBody(ref('NewTodo')),
          responses: {
            '201': {
              ...ok('The todo that would have been created.', ref('Todo')),
              headers: { ...persisted, Location: { schema: { type: 'string' } } },
            },
            '401': error('Unauthorized'),
            '422': error('ValidationFailed'),
          },
        },
      },
      '/todos/{id}': {
        parameters: [idParam('todo')],
        get: {
          summary: 'Get a todo',
          operationId: 'getTodo',
          tags: ['todos'],
          responses: { '200': ok('The todo.', ref('Todo')), '404': error('NotFound') },
        },
        patch: {
          summary: 'Change some fields of a todo',
          operationId: 'updateTodo',
          tags: ['todos'],
          security: bearer,
          requestBody: jsonBody(ref('TodoPatch')),
          responses: {
            '200': { ...ok('The todo as it would be.', ref('Todo')), headers: persisted },
            '401': error('Unauthorized'),
            '404': error('NotFound'),
            '422': error('ValidationFailed'),
          },
        },
        delete: {
          summary: 'Delete a todo',
          operationId: 'deleteTodo',
          tags: ['todos'],
          security: bearer,
          responses: {
            '204': { description: 'Would have been deleted.', headers: persisted },
            '401': error('Unauthorized'),
            '404': error('NotFound'),
          },
        },
      },
      '/session/login': {
        get: {
          summary: 'Session login form',
          description: 'An HTML form for browsers; it posts to the same URL.',
          operationId: 'sessionLoginForm',
          tags: ['session'],
          responses: { '200': { description: 'The form.', content: { 'text/html': { schema: { type: 'string' } } } } },
        },
        post: {
          summary: 'Sign in with a cookie',
          description: `Sets the ${SESSION_COOKIE} cookie. A form post from a browser (Accept: text/html) is redirected to /session/me.`,
          operationId: 'sessionLogin',
          tags: ['session'],
          requestBody: credentialsBody,
          responses: {
            '200': {
              ...ok('Signed in.', {
                type: 'object',
                required: ['user'],
                properties: { user: ref('User') },
              }),
              headers: { 'Set-Cookie': { schema: { type: 'string' } } },
            },
            '303': { description: 'Signed in; continue to /session/me.' },
            '401': error('InvalidCredentials'),
            '422': error('ValidationFailed'),
          },
        },
      },
      '/session/me': {
        get: {
          summary: 'The signed-in user (cookie)',
          operationId: 'sessionMe',
          tags: ['session'],
          security: [{ session: [] }],
          responses: {
            '200': ok('The demo user.', {
              type: 'object',
              required: ['user', 'authenticated_by'],
              properties: { user: ref('User'), authenticated_by: { const: 'cookie' } },
            }),
            '401': error('Unauthorized'),
          },
        },
      },
      '/session/logout': {
        post: {
          summary: 'Clear the session cookie',
          operationId: 'sessionLogout',
          tags: ['session'],
          responses: { '204': { description: 'Signed out.' } },
        },
      },
      '/slow': {
        get: {
          summary: 'A slow response',
          operationId: 'slow',
          tags: ['playground'],
          parameters: [
            {
              name: 'ms',
              in: 'query',
              description: 'How long to wait, in milliseconds.',
              schema: { type: 'integer', minimum: 0, maximum: LIMITS.slowMaxMs, default: LIMITS.slowDefaultMs },
            },
          ],
          responses: {
            '200': ok('Waited.', {
              type: 'object',
              required: ['waited_ms'],
              properties: { waited_ms: { type: 'integer' } },
            }),
            '400': error('InvalidQuery'),
          },
        },
      },
      '/status/{code}': {
        get: {
          summary: 'Any status',
          description: '204, 205 and 304 have no body; every other status has {status, description}.',
          operationId: 'status',
          tags: ['playground'],
          parameters: [
            { name: 'code', in: 'path', required: true, schema: { type: 'integer', minimum: 200, maximum: 599 } },
          ],
          responses: {
            default: ok('The status asked for.', {
              type: 'object',
              properties: { status: { type: 'integer' }, description: { type: 'string' } },
            }),
          },
        },
      },
      '/echo': {
        get: echoOperation('Get'),
        post: echoOperation('Post'),
        put: echoOperation('Put'),
        patch: echoOperation('Patch'),
        delete: echoOperation('Delete'),
      },
      '/redirect/{n}': {
        get: {
          summary: 'Redirect n times',
          operationId: 'redirect',
          tags: ['playground'],
          parameters: [
            {
              name: 'n',
              in: 'path',
              required: true,
              schema: { type: 'integer', minimum: 0, maximum: LIMITS.redirectsMax },
            },
          ],
          responses: {
            '200': ok('Every redirect followed (n = 0).', { type: 'object' }),
            '302': { description: 'Redirect to /redirect/{n - 1}.', headers: { Location: { schema: { type: 'string' } } } },
            '400': error('InvalidQuery'),
          },
        },
      },
      '/gzip': {
        get: {
          summary: 'A gzip-compressed response',
          description: 'Compressed with Content-Encoding: gzip when Accept-Encoding allows it.',
          operationId: 'gzip',
          tags: ['playground'],
          responses: {
            '200': ok('Fifty todos.', {
              type: 'object',
              required: ['gzipped', 'todos'],
              properties: { gzipped: { type: 'boolean' }, todos: { type: 'array', items: ref('Todo') } },
            }),
          },
        },
      },
    },
    components: {
      securitySchemes: {
        bearer: { type: 'http', scheme: 'bearer', bearerFormat: 'JWT', description: 'From POST /auth/login.' },
        session: { type: 'apiKey', in: 'cookie', name: SESSION_COOKIE, description: 'From POST /session/login.' },
      },
      schemas: {
        User: {
          type: 'object',
          required: ['id', 'name', 'email', 'role', 'active', 'created_at'],
          properties: {
            id: { type: 'integer' },
            name: { type: 'string' },
            email: { type: 'string', format: 'email' },
            role: { type: 'string', enum: ROLES },
            active: { type: 'boolean' },
            created_at: { type: 'string', format: 'date-time' },
          },
        },
        NewUser: {
          type: 'object',
          additionalProperties: false,
          required: ['name', 'email'],
          properties: {
            name: { type: 'string', minLength: 1, maxLength: 100 },
            email: { type: 'string', format: 'email', maxLength: 200 },
            role: { type: 'string', enum: ROLES, default: 'member' },
            active: { type: 'boolean', default: true },
          },
        },
        UserPatch: {
          type: 'object',
          additionalProperties: false,
          minProperties: 1,
          properties: {
            name: { type: 'string', minLength: 1, maxLength: 100 },
            email: { type: 'string', format: 'email', maxLength: 200 },
            role: { type: 'string', enum: ROLES },
            active: { type: 'boolean' },
          },
        },
        Todo: {
          type: 'object',
          required: ['id', 'user_id', 'title', 'completed', 'created_at'],
          properties: {
            id: { type: 'integer' },
            user_id: { type: 'integer' },
            title: { type: 'string' },
            completed: { type: 'boolean' },
            created_at: { type: 'string', format: 'date-time' },
          },
        },
        NewTodo: {
          type: 'object',
          additionalProperties: false,
          required: ['title'],
          properties: {
            title: { type: 'string', minLength: 1, maxLength: 200 },
            completed: { type: 'boolean', default: false },
            user_id: { type: 'integer', minimum: 1, maximum: USER_COUNT, default: 1 },
          },
        },
        TodoPatch: {
          type: 'object',
          additionalProperties: false,
          minProperties: 1,
          properties: {
            title: { type: 'string', minLength: 1, maxLength: 200 },
            completed: { type: 'boolean' },
            user_id: { type: 'integer', minimum: 1, maximum: USER_COUNT },
          },
        },
        Credentials: {
          type: 'object',
          required: ['email', 'password'],
          properties: {
            email: { type: 'string', examples: [DEMO_CREDENTIALS.email] },
            password: { type: 'string', examples: [DEMO_CREDENTIALS.password] },
          },
        },
        Token: {
          type: 'object',
          required: ['token', 'token_type', 'user'],
          properties: {
            token: { type: 'string' },
            token_type: { const: 'Bearer' },
            user: ref('User'),
          },
        },
        Echo: {
          type: 'object',
          required: ['method', 'path', 'query', 'headers', 'body'],
          properties: {
            method: { type: 'string' },
            path: { type: 'string' },
            query: {
              type: 'object',
              additionalProperties: { oneOf: [{ type: 'string' }, { type: 'array', items: { type: 'string' } }] },
            },
            headers: { type: 'object', additionalProperties: { type: 'string' } },
            body: {
              type: 'object',
              required: ['size'],
              properties: {
                size: { type: 'integer' },
                text: { type: 'string' },
                json: {},
                form: { type: 'object', additionalProperties: { type: 'string' } },
              },
            },
          },
        },
        Error: {
          type: 'object',
          required: ['error'],
          properties: {
            error: {
              type: 'object',
              required: ['code', 'message'],
              properties: { code: { type: 'string' }, message: { type: 'string' }, details: {} },
            },
          },
        },
      },
      responses: Object.fromEntries(
        [
          ['Unauthorized', 'Missing or invalid credentials (codes unauthorized, invalid_token, no_session, invalid_session).'],
          ['InvalidCredentials', 'Wrong email or password.'],
          ['NotFound', 'No such resource.'],
          ['Conflict', 'The email is taken.'],
          ['ValidationFailed', 'Invalid fields; details lists them as {field, message}.'],
          ['InvalidQuery', 'An invalid query or path parameter.'],
          ['BodyTooLarge', `The body is over ${LIMITS.bodyBytes} bytes.`],
        ].map(([name, description]) => [name, { description, content: jsonContent(ref('Error')) }]),
      ),
    },
  };
}
