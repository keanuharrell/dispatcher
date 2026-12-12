// Seeded, deterministic data and constants for the demo API (worker/demo.ts). Every
// isolate builds the same users and todos from a fixed seed, so responses
// are reproducible without any storage. Nothing here is real data: the
// emails use the reserved example.com domain.

export type Role = 'admin' | 'member' | 'viewer';

export interface User {
  id: number;
  name: string;
  email: string;
  role: Role;
  active: boolean;
  created_at: string;
}

export interface Todo {
  id: number;
  user_id: number;
  title: string;
  completed: boolean;
  created_at: string;
}

/** Where the demo API is mounted on dispatche.rs. */
export const PREFIX = '/demo/api';

/** The demo API's limits; they keep responses small and the Worker cheap. */
export const LIMITS = {
  /** Largest request body read, in bytes (413 above). */
  bodyBytes: 64 * 1024,
  perPageDefault: 10,
  perPageMax: 100,
  slowDefaultMs: 1000,
  slowMaxMs: 5000,
  redirectsMax: 10,
} as const;

/** The cookie `POST /session/login` sets and `GET /session/me` requires. */
export const SESSION_COOKIE = 'demo_session';

export const ROLES: readonly Role[] = ['admin', 'member', 'viewer'];
export const USER_COUNT = 50;
export const TODO_COUNT = 200;

/** The account `POST /auth/login` and `POST /session/login` accept. Public on purpose. */
export const DEMO_CREDENTIALS = { email: 'demo@dispatche.rs', password: 'dispatcher' } as const;

const FIRST = [
  'Ada', 'Alan', 'Barbara', 'Claude', 'Dennis', 'Donald', 'Edsger', 'Frances', 'Grace', 'Guido',
  'Hedy', 'Ivan', 'John', 'Katherine', 'Ken', 'Linus', 'Margaret', 'Niklaus', 'Radia', 'Rich',
  'Shafi', 'Sophie', 'Tim', 'Whitfield', 'Yukihiro',
];
const LAST = [
  'Allen', 'Backus', 'Cerf', 'Dijkstra', 'Engelbart', 'Floyd', 'Goldberg', 'Hamilton', 'Hopper',
  'Johnson', 'Kay', 'Knuth', 'Lamport', 'Liskov', 'McCarthy', 'Perlman', 'Ritchie', 'Shannon',
  'Stroustrup', 'Sutherland', 'Thompson', 'Torvalds', 'Turing', 'Wirth', 'Wozniak',
];
const VERBS = [
  'Write', 'Review', 'Refactor', 'Document', 'Test', 'Deploy', 'Benchmark', 'Fix', 'Plan', 'Ship',
];
const OBJECTS = [
  'the login flow', 'the users endpoint', 'pagination', 'the release notes', 'rate limiting',
  'the OpenAPI document', 'error messages', 'the onboarding guide', 'the CI pipeline',
  'cookie handling', 'the retry logic', 'the dashboard', 'request timeouts', 'the cache layer',
];

const BASE_TIME = Date.UTC(2026, 0, 5, 9, 0, 0);
const HOUR = 3_600_000;

/** mulberry32: a tiny, fast PRNG; identical output in every JS runtime. */
function prng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function pick<T>(random: () => number, items: readonly T[]): T {
  return items[Math.floor(random() * items.length)] as T;
}

function buildUsers(): User[] {
  const random = prng(0xd15a7c4);
  const users: User[] = [
    {
      id: 1,
      name: 'Demo User',
      email: DEMO_CREDENTIALS.email,
      role: 'admin',
      active: true,
      created_at: new Date(BASE_TIME).toISOString(),
    },
  ];
  for (let id = 2; id <= USER_COUNT; id++) {
    const first = pick(random, FIRST);
    const last = pick(random, LAST);
    const roll = random();
    users.push({
      id,
      name: `${first} ${last}`,
      email: `${first}.${last}.${id}@example.com`.toLowerCase(),
      role: roll < 0.15 ? 'admin' : roll < 0.75 ? 'member' : 'viewer',
      active: random() > 0.2,
      created_at: new Date(BASE_TIME + id * 37 * HOUR).toISOString(),
    });
  }
  return users;
}

function buildTodos(): Todo[] {
  const random = prng(0x70d05);
  const todos: Todo[] = [];
  for (let id = 1; id <= TODO_COUNT; id++) {
    todos.push({
      id,
      user_id: 1 + Math.floor(random() * USER_COUNT),
      title: `${pick(random, VERBS)} ${pick(random, OBJECTS)}`,
      completed: random() < 0.4,
      created_at: new Date(BASE_TIME + id * 11 * HOUR).toISOString(),
    });
  }
  return todos;
}

/** All seeded users, ids 1..USER_COUNT. User 1 is the demo account. */
export const USERS: readonly User[] = buildUsers();
/** All seeded todos, ids 1..TODO_COUNT. */
export const TODOS: readonly Todo[] = buildTodos();
