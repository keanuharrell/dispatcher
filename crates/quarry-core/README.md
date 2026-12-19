# quarry-core

**Quarry** is a codename. This crate is a spike from the Windlass plan
([`docs/plans/windlass.md`](../../docs/plans/windlass.md)): a database client
(SQLite and Postgres through `sqlx`) whose every capability is an action on
the kernel's registry, so people, the `quarry` CLI and coding agents use the
same path, with the same approval policy and audit log.

It depends only on the public API of `dispatcher-core` (the kernel-to-be,
moving to `windlass-core`). Every place that API felt HTTP- or
Dispatcher-shaped is listed in
[`docs/plans/quarry-friction.md`](../../docs/plans/quarry-friction.md).

Not released: `publish = false`, and release-plz skips it.

- Workspace: `quarry.toml`, `connections/<name>.toml`, `queries/**/*.sql`.
  Passwords only in the secret store (`secret.set`).
- Actions: `connection.list`, `connection.test`, `schema.describe`,
  `query.run`, `query.explain`, `secret.set`, `secret.delete`,
  `workspace.init`.
- Safety: statements are classified with `sqlparser` (read, write, DDL,
  unknown); reads run read-only; row limit and statement timeout by default;
  agents may read, writes/DDL/unknown ask, connections tagged `prod` always
  ask.
