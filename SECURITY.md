# Security policy

## Reporting a vulnerability

Please **do not open a public issue** for security problems.

Report them privately through GitHub's security advisories:
[Report a vulnerability](https://github.com/keanuharrell/dispatcher/security/advisories/new)
(the "Security" tab of the repository, then "Report a vulnerability").

Include what you found, how to reproduce it, the affected version or commit, and
your platform. You'll get an acknowledgement within a few days. Once a fix is
ready, we publish an advisory and credit you unless you'd rather stay anonymous.

## Supported versions

Dispatcher is pre-1.0 and has no releases yet. Security fixes go to the `main`
branch.

## What we treat as sensitive

Dispatcher handles credentials on your behalf, so the following count as
security issues, not ordinary bugs:

- **Secrets and cookies are credentials.** Tokens, passwords and (from M3)
  browser cookies live only in the OS keychain, or in `DISPATCHER_SECRET_*`
  environment variables in CI. Any path where a secret value ends up in a
  workspace file, a log, `Debug` output, an action output, a response stored
  in history, or an error message is a vulnerability.
- **The daemon socket** must only be reachable by the same OS user (a 0700
  directory and a 0600 socket). Anything that lets another user or a web page
  invoke actions is a vulnerability.
- **Callers are not interchangeable.** An MCP client or agent must never be
  treated as the UI, or bypass the approval policy and audit log.
- Impersonated and in-page send modes (M4, M3) are meant for your own
  applications and authorized testing only.

See [ARCHITECTURE.md §9](ARCHITECTURE.md#9-security-model-forward-looking) for
the security model.
