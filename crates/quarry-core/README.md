# quarry-core

**Quarry** is a codename. This crate is a spike from the Windlass plan
([`docs/plans/windlass.md`](../../docs/plans/windlass.md)): a database client
(SQLite and Postgres through `sqlx`) whose every capability is an action on
the kernel's registry, so people, the `quarry` CLI and coding agents use the
same path, with the same approval policy and audit log.

It depends only on `windlass-core`, the kernel, with its own `Product`
(`Quarry`: event type, approval texts, `QUARRY_SECRET_` prefix) and no
`dispatcher-*` crate. Every place the kernel felt HTTP- or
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
  `query.save`, `secret.set`, `secret.delete`, `workspace.init`.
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
3. **The approval policy** (`policy.rs`). Agents may read; writes, DDL and
   unknown statements ask; anything on a connection tagged `prod` asks.
   Agents may only use **known workspaces** (`known.rs`): ones the user
   created (`quarry init`) or approved (`quarry workspace add`), recorded
   as id plus canonical path in `<config dir>/quarry/workspaces.json`,
   outside every workspace. A workspace an agent wrote, or a copy of an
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

## Audit log

Every call is appended to `<state dir>/quarry/audit.jsonl` (or
`$QUARRY_AUDIT_LOG`), inputs masked (`secret.*` entirely). At 10 MB the file
rotates to `audit.jsonl.1`, `.1` to `.2` and so on; three old files are
kept.

## Daemon, approvals and MCP

`quarry-daemon` puts Quarry on the Windlass kernel's daemon and MCP crates
(identity `QUARRY`: socket `quarry.sock` in the `quarry` directory, its own
lock and log, `QUARRY_*` variables). One daemon serves every workspace of
the user, so workspace-scoped actions take an optional `workspace` (the
absolute path of the directory holding `quarry.toml`); the CLI and
`quarry mcp` fill it in from their current directory.

```sh
quarry daemon start              # or: quarry daemon run -v (foreground)
quarry approvals watch           # answer agents' writes as they come
quarry approvals allow <id>      # or one at a time (list, deny, grants, revoke)
quarry mcp                       # MCP over stdio (proxies to the daemon; --no-daemon embeds)
quarry mcp config --client claude-code
```

Commands use a running daemon, else run in-process (`--daemon` starts
one, `--no-daemon` forces in-process, `$CI` means in-process). In the
daemon an agent's write waits for `quarry approvals`; with nobody watching
it is denied after a few seconds and `quarry` exits 3, as it does
in-process. `approval.*` and `secret.*` are never offered to agents or MCP
clients. MCP tools: `core` (`connection.list`, `schema.describe`,
`query.run`, `query.explain`, `query.list`, the default) and `extra`
(`--tools all`).
