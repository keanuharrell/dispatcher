// The Worker in front of dispatche.rs's static assets (site/wrangler.jsonc).
// Static assets answer every request first, except the paths listed in
// `assets.run_worker_first` (`/install`, `/install/`), which come here:
//
//   Accept contains text/html (a browser)  -> the install page, /install/index.html
//   anything else (curl, wget, ...)         -> the install script, text/plain
//
// so `curl -fsSL https://dispatche.rs/install | sh` and a browser visit
// share one URL. `/install.sh` is a plain asset and always the script.
//
// Only the default export and types may be exported: workerd treats every
// other named export as an entrypoint and refuses to start.

/** The part of the static assets binding this Worker uses. */
export interface Env {
  ASSETS: { fetch(request: Request): Promise<Response> };
}

const SCRIPT_PATH = '/install.sh';
const PAGE_PATH = '/install/';

/** True when the client asks for HTML, as browsers do on navigation. */
function wantsHtml(request: Request): boolean {
  return (request.headers.get('Accept') ?? '').toLowerCase().includes('text/html');
}

/** Fetches another asset with the original method and headers. */
function asset(request: Request, env: Env, path: string): Promise<Response> {
  return env.ASSETS.fetch(new Request(new URL(path, request.url), request));
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const { pathname } = new URL(request.url);
    if (pathname !== '/install' && pathname !== '/install/') {
      return env.ASSETS.fetch(request);
    }

    const html = wantsHtml(request);
    const upstream = await asset(request, env, html ? PAGE_PATH : SCRIPT_PATH);
    const response = new Response(upstream.body, upstream);
    // The same URL serves two representations; caches must key on Accept.
    response.headers.append('Vary', 'Accept');
    if (!html && upstream.ok) {
      response.headers.set('Content-Type', 'text/plain; charset=utf-8');
      response.headers.set('Cache-Control', 'public, max-age=300');
    }
    return response;
  },
};
