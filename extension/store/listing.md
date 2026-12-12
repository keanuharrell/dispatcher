# Chrome Web Store listing

What to paste into the Chrome Web Store developer dashboard for the
Dispatcher extension. Field names follow the dashboard's tabs (Store
listing, Privacy, Distribution). Keep this file in step with
`extension/static/manifest.json`: `scripts/store.test.ts` fails when the
manifest asks for a permission that isn't justified below, or the reverse.

## Store listing

**Name** (from the manifest): Dispatcher

**Summary / short description** (manifest `description`, at most 132
characters; this is the one the store shows):

> Connects your browser to Dispatcher: capture requests, sync cookies of sites you allow, run requests inside a tab.

**Category:** Developer Tools

**Language:** English

**Detailed description:**

```text
Dispatcher is a local, open-source HTTP workbench for developers and their AI agents: requests are plain TOML files in git, secrets live in your OS keychain, and every action is open to the CLI, the desktop app and MCP clients.

This extension connects Chrome to the Dispatcher running on your own machine. It does three things, each only for sites you turn on:

• Capture: record the fetch/XHR requests a site makes while you are recording, then save any of them as a Dispatcher request. Recording shows a REC badge and stops when you stop it.
• Cookie sync: keep the cookies of a site you allow in your OS keychain, so Dispatcher can call that site's API with your session.
• In-page requests: run a Dispatcher request inside an open tab of a site you allow, with that tab's session, exactly as the page itself would.

How it works
The extension talks only to the local Dispatcher, through Chrome's native messaging (no open port, no server). Nothing is sent to us or to anyone else. There is no account, no analytics and no telemetry.

You stay in control
• The extension has no access to any site when you install it. It asks Chrome for access to a site when you enable something for it in the popup, and you can remove that access at any time in Chrome's extension menu.
• Which sites are allowed is stored in a plain file on your machine (browser.toml) and shown in the popup, the CLI (dispatch browser domains) and the app.
• AI agents can't turn on cookie sync or in-page requests; they need your approval to use the browser at all.

Requirements
Dispatcher installed on macOS or Linux (https://dispatche.rs/install), then once: dispatch browser install.

Open source (MIT or Apache-2.0): https://github.com/keanuharrell/dispatcher
Privacy policy: https://dispatche.rs/privacy/
```

**Graphic assets:**

| Asset | File | Notes |
| --- | --- | --- |
| Store icon, 128×128 | `store/icon-128.png` | 96 px artwork, 16 px transparent margin; source `store/icon.svg` |
| Small promo tile, 440×280 | `store/promo-tile-440x280.png` | source `store/promo-tile.html` |
| Screenshot, 1280×800 | to capture, see below | at least one is required |

All PNGs are rendered by `store/render.sh` (rsvg-convert and headless
Chrome; the tile uses Geist from the site's `node_modules`).

### Screenshot to capture (1280×800)

A real screenshot needs a running Dispatcher and a browser, so the
maintainer takes it. Capture at exactly 1280×800 (or 640×400), PNG, no
alpha, square corners, no browser chrome other than the toolbar:

1. Use a clean Chrome profile with only this extension, the dark theme, and
   the extension pinned to the toolbar. Start the daemon
   (`dispatch daemon start`).
2. Open a demo site with a JSON API (for example the Dispatcher example
   workspace's API, `dispatch init --example`, or `https://httpbin.org`).
   No personal accounts, real cookies or private URLs may appear.
3. Turn on "Sync cookies to the keychain" and "Allow in-page requests" for
   the site, grant access, and click "Capture this site". Reload the page
   so a few requests are captured.
4. With the popup open (status "Connected to Dispatcher", the site's
   toggles on, "Recording … · N sent"), take the screenshot of the window.
   Optionally place the Dispatcher app beside it showing the captured
   requests (`dispatch browser captures`).
5. Save it as `extension/store/screenshot-1280x800.png` and upload it.

A second, optional screenshot: the terminal running
`dispatch browser status` and `dispatch browser captures` next to the page.

## Privacy tab

**Single purpose:**

> Connect the user's browser to the Dispatcher developer tool running on the same computer, so that, for the sites the user enables, Dispatcher can capture the site's API requests, use the site's cookies, and run requests inside the site's tab.

## Permission justifications

(Privacy tab, one box per permission.)

### `nativeMessaging`

The extension's only channel is native messaging to the Dispatcher
program installed on the same computer (host `rs.dispatche.dispatcher`,
installed by `dispatch browser install`). It sends captured requests and
allowed sites' cookies there and receives the requests to run in a tab.
Nothing goes to any server.

### `cookies`

When the user turns on "Sync cookies" for a site, the extension reads that
site's cookies with chrome.cookies and sends them to the local Dispatcher,
which stores them in the OS keychain, so Dispatcher's requests to that
site's API use the user's session. Only sites the user enabled (and granted
access to) are read; turning sync off deletes the stored copy.

### `webRequest`

Capture: while the user records a site (popup "Capture this site", shown by
a REC badge), the extension observes that site's fetch/XHR requests
(method, URL, headers, small request bodies, status) with chrome.webRequest,
so the user can save them as Dispatcher requests. Observation only: no
request is blocked or modified, and nothing is recorded when capture is
off.

### `scripting`

In-page requests: for a site where the user turned on "Allow in-page
requests", Dispatcher can ask the extension to run one request inside an
open tab of that site, with chrome.scripting.executeScript (an isolated
world `fetch`), so the request carries the tab's session like the page's
own requests. No script is injected anywhere else, and nothing on the page
is read or changed.

### `activeTab`

The popup reads the current tab's address to show that site's toggles
(cookie sync, in-page requests, capture) when the user opens it. Without
it, the popup couldn't tell which site the user means before access to it
is granted.

### `<all_urls>`

Optional host permission, not granted at install: the extension has no
site access until the user asks for it. When the user enables cookie sync,
in-page requests or capture for a site in the popup, the extension
requests access to that site only (`*://site/*` and `*://*.site/*`) with
chrome.permissions.request. It is declared as `<all_urls>` because the
sites are the user's own choice (any API they develop against, including
localhost), and because a user who records every site must be able to
grant access to all sites explicitly. Access can be removed at any time in
Chrome's extension menu.

## Remote code and data usage

**Remote code:** No, I am not using remote code. All JavaScript is in the
package; `executeScript` runs a function from the package.

### Data usage

What the extension handles, all of it sent only to the Dispatcher program
on the user's own computer, never to the developer or a third party:

| Category (dashboard checkbox) | Check? | What and when |
| --- | --- | --- |
| Personally identifiable information | No | |
| Health information | No | |
| Financial and payment information | No | |
| Authentication information | **Yes** | Cookies of sites the user enabled for cookie sync; captured requests may contain credentials (Dispatcher masks them on arrival). |
| Personal communications | No | |
| Location | No | |
| Web history | **Yes** | URLs of the requests captured while the user records a site. |
| User activity | No | |
| Website content | **Yes** | Captured request and response headers and small request bodies; responses to in-page requests the user ran. |

Certify all three statements:

- I do not sell or transfer user data to third parties, outside of the
  approved use cases.
- I do not use or transfer user data for purposes that are unrelated to my
  item's single purpose.
- I do not use or transfer user data to determine creditworthiness or for
  lending purposes.

**Privacy policy URL:** https://dispatche.rs/privacy/

## Distribution tab

- Visibility: Public (or Unlisted for a first review round).
- Regions: all.
- Payment: free (no in-app purchases).

**Homepage URL:** https://dispatche.rs
**Support URL:** https://github.com/keanuharrell/dispatcher/issues
