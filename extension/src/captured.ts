// The popup's "Captured" list: the daemon's browser.capture.groups output
// (one entry per method and path template, noise left out) turned into
// rows, and the browser.capture.import input and result line for "Save to
// workspace". Pure, so it runs under node:test.

/** One group from browser.capture.groups (no header values or bodies). */
export interface CaptureGroup {
  key: string;
  method: string;
  origin: string;
  host: string;
  path: string;
  count: number;
  capture_id: string;
  statuses: number[];
  query?: string[];
  credentials?: string[];
  has_body: boolean;
  last_ms: number;
}

export interface WorkspaceChoice {
  id: string;
  name: string;
  root: string;
}

export interface GroupsOutput {
  groups: CaptureGroup[];
  total: number;
  noise?: Record<string, number>;
  active: boolean;
  workspaces: WorkspaceChoice[];
}

export interface SavedRequest {
  key: string;
  id?: string;
  name: string;
  method: string;
  url: string;
  browser_cookies: boolean;
  count: number;
  warnings?: string[];
}

export interface ImportOutput {
  saved: SavedRequest[];
  skipped?: { key: string; reason: string; existing?: string }[];
  environment?: { name: string; base_url: string; created: boolean; default: boolean };
  secrets?: { variable: string; source: string; existing: boolean }[];
  dry_run: boolean;
  hints?: string[];
}

/** A row of the list. */
export interface Row {
  key: string;
  /** `GET /api/users/{id}` */
  label: string;
  /** `×3 · 200` */
  detail: string;
  /** Uses a credential header the saved request will reference as a variable. */
  credentials: boolean;
}

export function rows(out: GroupsOutput): Row[] {
  return out.groups.map((g) => {
    const statuses = g.statuses.length ? g.statuses.join(",") : "failed";
    return {
      key: g.key,
      label: `${g.method} ${g.path}`,
      detail: `×${g.count} · ${statuses}`,
      credentials: (g.credentials ?? []).some((c) => c.toLowerCase() !== "cookie"),
    };
  });
}

/** `3 preflight, 2 analytics left out` (empty when nothing was). */
export function noiseNote(noise: Record<string, number> | undefined): string {
  const parts = Object.entries(noise ?? {})
    .filter(([, n]) => n > 0)
    .map(([reason, n]) => `${n} ${reason.replace("_", " ")}`);
  return parts.length ? `${parts.join(", ")} left out` : "";
}

/**
 * The browser.capture.import input for `site`, the keys picked (all of
 * them: no `groups`, so new captures arriving meanwhile are saved too),
 * the workspace and whether to send with the browser session.
 */
export function importInput(opts: {
  site: string;
  picked: readonly string[];
  all: readonly string[];
  workspace?: string;
  useSession: boolean;
}): Record<string, unknown> {
  const input: Record<string, unknown> = {
    site: opts.site,
    cookies: opts.useSession ? "browser" : "auto",
  };
  const everything = opts.all.length > 0 && opts.all.every((k) => opts.picked.includes(k));
  if (!everything) input.groups = [...opts.picked];
  if (opts.workspace) input.workspace = opts.workspace;
  return input;
}

/** What the popup says after a save: a summary line and notes. */
export function importSummary(out: ImportOutput, workspace: string | undefined): { line: string; notes: string[] } {
  const n = out.saved.length;
  const skipped = out.skipped?.length ?? 0;
  const where = workspace ? ` to ${workspace}` : "";
  let line =
    n === 0
      ? skipped
        ? `Already saved (${skipped} endpoint${skipped === 1 ? "" : "s"}).`
        : "Nothing to save."
      : `Saved ${n} request${n === 1 ? "" : "s"}${where}`;
  if (n > 0 && out.environment) {
    line += ` · environment ${out.environment.name}${out.environment.created ? " (new)" : ""}`;
  }
  if (n > 0 && skipped) line += ` · ${skipped} already saved`;
  const notes = [...(out.hints ?? [])];
  const first = out.saved.find((s) => s.id);
  if (first?.id) {
    const env = out.environment && !out.environment.default ? ` in environment ${out.environment.name}` : "";
    notes.push(`Ask your agent: "send ${first.id}${env} with Dispatcher".`);
  }
  return { line, notes };
}
