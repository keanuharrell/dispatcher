---
title: Privacy policy
description: What the Dispatcher app, CLI and browser extension access, where that data stays, and what is sent anywhere. Short version - everything stays on your machine, and nothing is sent to us.
tableOfContents: true
---

_Last updated: December 12, 2026._

Dispatcher is a local, open-source developer tool: the desktop app, the
`dispatch` CLI and its daemon, and the Chrome extension. This page covers
all of them. The short version: **your data stays on your computer, and
nothing is ever sent to us.** We run no servers that Dispatcher talks to,
and there is no account, no analytics and no telemetry.

The source code is public at
[github.com/keanuharrell/dispatcher](https://github.com/keanuharrell/dispatcher),
so every statement here can be checked.

## What we collect

Nothing. Dispatcher has no telemetry, usage analytics, crash reporting or
update checks that send data to the project or to anyone else. We have
no way to know who uses it or how.

## The desktop app, the CLI and the daemon

Everything Dispatcher stores is on your machine:

- **Workspaces** are plain TOML files in folders you choose (usually a git
  repository). Local state such as request history lives next to them in
  `.dispatcher/`.
- **Secrets** (tokens, passwords, synced cookies) are stored in your
  operating system's keychain (macOS Keychain, or the Secret Service on
  Linux), never in workspace files, logs or outputs.
- **Settings** (`browser.toml`, `policy.toml`, `mcp.toml`, `agent.toml`), the
  audit log of agent and MCP actions, and agent transcripts are files in
  your user's config, data and state directories.

Dispatcher connects to the network only when you ask it to:

- **Your requests** go to the URLs you send them to.
- **The built-in agent** (`dispatch agent`), only if you use it, sends your
  prompts and the results of the actions it runs to the model provider you
  configured (Anthropic or an OpenAI-compatible endpoint), with your own API
  key. That provider's privacy policy applies to that data.
- **MCP servers** you add to `mcp.toml` are started or contacted as you
  configured them.
- **Installing and updating** (Homebrew, the install script, the DMG)
  downloads release files from GitHub.

## The browser extension

The Chrome extension connects your browser to the Dispatcher running on
the same computer. It does three things, each **only for sites you turn
on**:

- **Cookie sync.** For a site where you turn on cookie sync, the extension
  reads that site's cookies and sends them to the local Dispatcher, which
  stores them in your OS keychain so Dispatcher's requests to that site can
  use your session. Turning sync off deletes the stored copy. Cookies of
  other sites are never read.
- **Capture.** Only while you record (the toolbar shows a `REC` badge),
  the extension observes the requests a site makes (method, URL, headers,
  small request bodies, status) and sends them to the local Dispatcher, so
  you can save them as requests. Credentials in captured requests
  (`Cookie`, `Authorization`, API keys, and sensitive body fields) are
  masked by Dispatcher on arrival and never stored. Captures are kept in
  memory only and are gone when the daemon stops.
- **In-page requests.** For a site where you allow them, Dispatcher can ask
  the extension to run a request inside an open tab of that site, with the
  tab's session. The response goes back to the local Dispatcher.

How the data moves and what limits it:

- **Local only.** The extension talks only to the Dispatcher program on
  your computer, through Chrome's native messaging (a direct pipe to a
  local process; no network port, no server). Nothing the extension
  handles is sent to us or to any third party.
- **No site access by default.** The extension is installed without access
  to any website. It asks Chrome for access to a site when you enable
  something for it, and you can remove that access at any time in
  Chrome's extension menu.
- **You decide which sites.** The list of allowed sites is a file on your
  computer (`browser.toml`), visible in the extension's popup, the app and
  `dispatch browser domains`. AI agents and MCP clients can't allow a site;
  they need your approval to use the browser at all.
- The extension stores no data of its own and loads no remote code.

The extension's use of data complies with the
[Chrome Web Store User Data Policy](https://developer.chrome.com/docs/webstore/program-policies/user-data-faq),
including the Limited Use requirements: data is used only to provide the
features above, is never sold or transferred to third parties, and is not
used for advertising, creditworthiness or any other purpose.

## This website

dispatche.rs sets no cookies and runs no analytics or tracking scripts. It
is served by Cloudflare, which processes standard request data (such as
your IP address and browser user agent) to deliver the pages, under
[Cloudflare's privacy policy](https://www.cloudflare.com/privacypolicy/).

## Changes and contact

If this policy changes, this page will say so with a new date, and the
change will be visible in the repository's history.

Questions or concerns: open an issue at
[github.com/keanuharrell/dispatcher/issues](https://github.com/keanuharrell/dispatcher/issues).
