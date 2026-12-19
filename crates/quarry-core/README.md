# quarry-core

**Quarry** is a codename. This crate is a spike from the Windlass plan
([`docs/plans/windlass.md`](../../docs/plans/windlass.md)): a database client
(SQLite and Postgres through `sqlx`) whose every capability is an action on
the kernel's registry, so people, the `quarry` CLI and coding agents use the
same path, with the same approval policy and audit log.

It depends only on `windlass-core`, the kernel, with its own `Product`
(`Quarry`: event type, approval texts, `QUARRY_SECRET_` prefix) and no
`dispatcher-*` crate. The kernel provides the rule engine, the
environment and keychain secret stores, the audit file and the CLI
conventions (`windlass-keychain`, `windlass-cli`); Quarry adds its rule
conditions, resolvers, prompts and SQL masking. Every place the kernel felt HTTP- or
Dispatcher-shaped is listed in
[`docs/plans/quarry-friction.md`](../../docs/plans/quarry-friction.md).

Not released: `publish = false`, and release-plz skips it.

- Workspace: `quarry.toml`, `connections/<name>.toml`, `queries/**/*.sql`.
  Passwords only in the secret store (`secret.set`, `quarry connection
  password <name>`: the OS keychain), or for CI in the read-only
  `QUARRY_SECRET_<CONNECTION>` environment variable (the connection name
  uppercased, other characters `_`).
- Actions: `connection.list`, `connection.add`, `connection.test`,
  `schema.describe`, `query.run`, `query.explain`, `query.list`,
  `query.save`, `secret.set`, `secret.delete`, `workspace.init`,
  `workspace.add`, `policy.rules`, `policy.test`, and the approval actions.
  Agents may run `query.list`; `query.save` asks (a session grant covers
  later saves); `connection.add` asks every time and never takes a
  password.
- Safety: statements are classified with `sqlparser` (read, write, DDL,
  unknown); reads run read-only; row limit and statement timeout by default;
  agents may read, writes/DDL/unknown ask, connections tagged `prod` always
  ask.

## Safety, in layers

1. **Classification** (`classify.rs`). Each statement is read, write, DDL
   or unknown. A statement that calls a built-in function with side effects
   (`classify::DANGEROUS_FUNCTIONS`: `pg_terminate_backend`,
   `pg_cancel_backend`, `pg_reload_conf`, `set_config`, `lo_import`,
   `lo_export`, `pg_read_file`, `dblink*`, `nextval`, `setval`, advisory
   locks, `load_extension`, ...) is unknown, so agents are asked every time.
2. **Read-only execution** (`engine.rs`). Reads run in `BEGIN READ ONLY` on
   a session with `default_transaction_read_only` (Postgres) or on a file
   opened read-only with `PRAGMA query_only` (SQLite), so a misjudged write
   fails.
3. **The approval policy** (`policy/`). Rules on the kernel's engine:
   agents may read; writes and DDL ask (a session grant covers that
   connection and kind); unknown statements ask every time; anything on a
   connection tagged `prod` asks every time; `secret.*`, `approval.*`,
   `policy.*` and `workspace.add` are the user's. The fixed and built-in
   rules are data (`policy/fixed.toml`, `policy/builtin.toml`); `quarry
   policy rules` lists them and `quarry policy test` explains a decision.
   Agents may only use **known workspaces** (`known.rs`): ones the user
   created (`quarry init`) or approved (`quarry workspace add`), recorded
   as id plus canonical path in `<config dir>/quarry/workspaces.json`
   (`$QUARRY_WORKSPACES_FILE`), outside every workspace; the list is the
   kernel's `KnownRoots`. A workspace an agent wrote, or a copy of an
   approved `quarry.toml` elsewhere (same id, so the same keychain
   passwords), is refused before any connection or password is touched.
4. **Limits.** Rows are capped on the server: Postgres reads go through a
   cursor that fetches at most the limit plus one row (`truncated: true`
   when it was hit); SQLite stops stepping when the limit is reached.
   Statements time out (`statement_timeout` on Postgres, a progress handler
   that interrupts SQLite in `query.run`, `query.explain` and
   `schema.describe`).

What these layers can't see: functions defined in your own schemas or in
extensions the list doesn't name may write, call out or take locks, and a
`SELECT` that calls one classifies as a read. Layers 2 and 3 are the
defense there, and the best one is the database's own: **give agents a
connection that logs in as a read-only role.** For Postgres:

```sql
CREATE ROLE agent_ro LOGIN PASSWORD '...';
GRANT pg_read_all_data TO agent_ro;  -- Postgres 14+; or GRANT SELECT per schema
ALTER ROLE agent_ro SET default_transaction_read_only = on;
```

```toml
# connections/app-readonly.toml
engine = "postgres"
host = "db.internal"
database = "app"
user = "agent_ro"   # a read-only role: what the database refuses, no prompt can approve
tags = ["prod"]
```

## Your own rules

Rules in `<config dir>/quarry/policy.toml` (or `$QUARRY_POLICY_FILE`) are
checked after the fixed rules and before the built-in ones; the first that
matches an agent's call decides. Besides `id`, `note`, `caller`, `action`,
`effect`, `decision` and `allow_session`, a rule can match `connection`
(names, `*` wildcards), `kind` (`read`, `write`, `ddl`, `unknown`), `tags`
(any of them, case-insensitive), `workspace` (`approved`, `unapproved`) and
`resolved`. The file is re-read when it changes.

```toml
[[rule]]
id = "scratch-writes"
connection = "scratch"
kind = ["write", "ddl"]
decision = "allow"
note = "a throwaway database"

[[rule]]
caller = "mcp"
tags = ["customer-data"]
decision = "deny"
```

```sh
quarry policy rules
quarry policy test --caller mcp:cursor query.run '{"connection": "scratch", "sql": "DROP TABLE t"}'
```

## Audit log

Every call is appended to `<state dir>/quarry/audit.jsonl` (or
`$QUARRY_AUDIT_LOG`) by the kernel's `FileAudit`, inputs masked
(`secret.*` entirely). The string and number literals of SQL are replaced
by `?`, so `ALTER ROLE app PASSWORD 'x'` is logged as `ALTER ROLE app
PASSWORD ?` (approvals still show the SQL as written). Before a line would
take the file past 10 MB it rotates to `audit.jsonl.1`, `.1` to `.2` and so
on; three old files are kept.

## Daemon, approvals and MCP

`quarry-daemon` puts Quarry on the Windlass kernel's daemon and MCP crates
(identity `QUARRY`: socket `quarry.sock` in the `quarry` directory, its own
lock and log, `QUARRY_*` variables); `quarry-cli` uses the kernel's CLI
wiring (`windlass-cli`: daemon start/stop/status, the approvals console,
backend selection, MCP client configs). One daemon serves every workspace
of the user: the CLI and `quarry mcp` name the workspace around their
current directory (or `-w`) once, as the client root of their daemon
connection. Workspace-scoped actions also take an optional `workspace`
(the absolute path of the directory holding `quarry.toml`), which wins;
over MCP HTTP, which has no client root, the tools take it.

```sh
quarry daemon start              # or: quarry daemon run -v (foreground); restart, status, stop
quarry approvals watch           # answer agents' writes as they come (--rex: in a Rex split)
quarry approvals allow <id>      # or one at a time (list, deny, grants, revoke)
quarry mcp                       # MCP over stdio (proxies to the daemon; --no-daemon embeds)
quarry mcp config --client claude-code --apply   # diff, then merge (or `claude mcp add`)
quarry setup                     # the same for every coding agent found (--yes, --print)
quarry daemon run --mcp-http     # also MCP over streamable HTTP on 127.0.0.1:7378
quarry mcp config --client cursor --http         # an HTTP client's config (URL and token)
```

Commands use a running daemon, else run in-process (`--daemon` starts
one, `--no-daemon` forces in-process, `$CI` means in-process). In the
daemon an agent's write waits for `quarry approvals`; with nobody watching
it is denied after a few seconds and `quarry` exits 3, as it does
in-process. `approval.*`, `secret.*`, `policy.*` and `workspace.add` are
never offered to agents or MCP clients. MCP tools: `core` (`connection.list`, `schema.describe`,
`query.run`, `query.explain`, `query.list`, the default) and `extra`
(`--tools all`).

MCP over HTTP (`quarry daemon run --mcp-http [ADDR]`, loopback only,
default `127.0.0.1:7378`; Dispatcher's daemon has 7377) needs the bearer
token in `mcp-token` next to the socket (created 0600 on first start) and
refuses non-loopback `Origin`s. It keeps the daemon running (no idle
timeout unless `--idle-timeout` is given).
