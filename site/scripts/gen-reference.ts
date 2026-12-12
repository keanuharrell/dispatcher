/**
 * Turns the exported reference data (generated/*.json, written by
 * `dispatch docs export`, see scripts/docs-export.sh at the repo root) into
 * Starlight pages under src/content/docs/reference/, and copies the
 * workspace file schemas to public/schema/.
 *
 * Both outputs are gitignored: the JSON in generated/ is the source of
 * truth, and CI checks that it matches the code.
 *
 * Runs with Node's built-in type stripping: `node scripts/gen-reference.ts`.
 */

import { cpSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const GENERATED = join(ROOT, 'generated');
// The released version. The export leaves it out so a version bump doesn't
// change generated/; status.json is updated when a release ships.
const STATUS = join(ROOT, 'src/data/status.json');
const OUT = join(ROOT, 'src/content/docs/reference');
const PUBLIC_SCHEMA = join(ROOT, 'public/schema');
const SCHEMA_URL = 'https://dispatche.rs/schema';

// ---------------------------------------------------------------------------
// Input types (the shapes `dispatch docs export` writes)

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

interface Schema {
  type?: string | string[];
  description?: string;
  properties?: Record<string, Schema>;
  required?: string[];
  items?: Schema;
  additionalProperties?: Schema | boolean;
  oneOf?: Schema[];
  anyOf?: Schema[];
  enum?: Json[];
  const?: Json;
  default?: Json;
  examples?: Json[];
  pattern?: string;
  format?: string;
  minimum?: number;
  $ref?: string;
  'x-dispatcher-file'?: string;
  title?: string;
}

interface ActionSpec {
  id: string;
  title: string;
  description: string;
  side_effect: 'read' | 'write' | 'external';
  long_running: boolean;
  input_schema: Schema;
  output_schema: Schema;
}

interface CliArg {
  id: string;
  long: string | null;
  short: string | null;
  positional: boolean;
  required: boolean;
  global: boolean;
  takes_value: boolean;
  multiple: boolean;
  value_names: string[];
  help: string | null;
  long_help: string | null;
  defaults: string[];
  possible_values: { name: string; help: string | null }[];
  env: string | null;
}

interface CliCommand {
  name: string;
  path: string;
  about: string | null;
  long_about: string | null;
  after_help: string | null;
  args: CliArg[];
  subcommands: CliCommand[];
}

function readJson<T>(path: string): T {
  return JSON.parse(readFileSync(path, 'utf8')) as T;
}

// ---------------------------------------------------------------------------
// Markdown helpers

/** Doc comments wrap at ~80 columns: join wrapped lines, keep paragraphs. */
function prose(text: string | null | undefined): string {
  if (!text) return '';
  return text
    .trim()
    .split(/\n\s*\n/)
    .map((p) => p.replace(/\s*\n\s*/g, ' '))
    .join('\n\n');
}

/** clap strips the final period from help text; put it back. */
function sentence(text: string | null | undefined): string {
  const p = prose(text);
  return p && !/[.!?:`]$/.test(p) ? `${p}.` : p;
}

/** Text safe inside a GFM table cell. */
function cell(text: string): string {
  return prose(text).replace(/\|/g, '\\|').replace(/\n\n/g, '<br><br>');
}

/** The first sentence, for page descriptions. */
function firstSentence(text: string): string {
  const flat = prose(text).split('\n\n')[0] ?? '';
  const match = flat.match(/^(.+?[.!?])(\s|$)/);
  return (match?.[1] ?? flat).replace(/`/g, '');
}

/**
 * Splits prose into sentences: at `.`, `!` or `?` followed by a space and a
 * capital, backtick, quote or brace, but not after abbreviations like "e.g.".
 */
function sentences(text: string): string[] {
  const flat = prose(text).replace(/\n\n/g, ' ');
  const out: string[] = [];
  let start = 0;
  const boundary = /[.!?](?=\s+[A-Z`"{])/g;
  for (let m = boundary.exec(flat); m; m = boundary.exec(flat)) {
    const before = flat.slice(Math.max(0, m.index - 4), m.index + 1);
    if (/\b(e\.g|i\.e|etc|vs)\.$/i.test(before)) continue;
    out.push(flat.slice(start, m.index + 1).trim());
    start = m.index + 1;
  }
  const last = flat.slice(start).trim();
  if (last) out.push(last);
  return out;
}

/** Wraps a leading JSON object (`{"op":"set",...} does x`) in a code span. */
function codeLeadingJson(part: string): string {
  if (!part.startsWith('{')) return part;
  let depth = 0;
  for (let i = 0; i < part.length; i++) {
    if (part[i] === '{') depth++;
    else if (part[i] === '}' && --depth === 0) return `\`${part.slice(0, i + 1)}\`${part.slice(i + 1)}`;
  }
  return part;
}

/**
 * One sentence as Markdown. "Label: a; b; c." (two or more `;`-separated
 * parts after a short label) becomes the label and a nested list.
 */
function enumerated(sentence: string, indent: string): string {
  const colon = sentence.indexOf(': ');
  if (colon > 0 && colon <= 80 && !sentence.slice(0, colon).includes('{')) {
    const parts = sentence
      .slice(colon + 2)
      .replace(/\.$/, '')
      .split(/;\s+/);
    if (parts.length >= 3) {
      return [`${sentence.slice(0, colon)}:`, ...parts.map((p) => `${indent}  - ${codeLeadingJson(p)}`)].join('\n');
    }
  }
  return sentence;
}

/** An action description: the first sentence, and the rest as Markdown (bullets when there are several). */
function splitDescription(text: string): { lead: string; details: string } {
  const [lead = '', ...rest] = sentences(text);
  if (rest.length === 0) return { lead, details: '' };
  if (rest.length === 1) return { lead, details: enumerated(rest[0]!, '') };
  return { lead, details: rest.map((s) => `- ${enumerated(s, '')}`).join('\n') };
}

function yamlString(text: string): string {
  return JSON.stringify(text);
}

function frontmatter(fields: Record<string, string | number | boolean | Record<string, string | number>>): string {
  const lines = ['---'];
  for (const [key, value] of Object.entries(fields)) {
    if (typeof value === 'object') {
      lines.push(`${key}:`);
      for (const [k, v] of Object.entries(value)) {
        lines.push(`  ${k}: ${typeof v === 'string' ? yamlString(v) : v}`);
      }
    } else {
      lines.push(`${key}: ${typeof value === 'string' ? yamlString(value) : value}`);
    }
  }
  lines.push('---', '');
  return lines.join('\n');
}

const GENERATED_NOTE =
  '<!-- Generated by site/scripts/gen-reference.ts from site/generated/. Do not edit. -->';

function write(path: string, content: string): void {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, content.endsWith('\n') ? content : `${content}\n`);
}

// ---------------------------------------------------------------------------
// JSON Schema to field tables

function types(schema: Schema): string[] {
  if (schema.type === undefined) return [];
  return Array.isArray(schema.type) ? schema.type : [schema.type];
}

function isNullOnly(schema: Schema): boolean {
  const t = types(schema);
  return t.length === 1 && t[0] === 'null';
}

/** The non-null variants of a union, or undefined if it isn't one. */
function variants(schema: Schema): Schema[] | undefined {
  const list = schema.oneOf ?? schema.anyOf;
  return list?.filter((v) => !isNullOnly(v));
}

/** A union whose variants are all `{type: "string", const: ...}`. */
function constValues(list: Schema[]): Json[] | undefined {
  if (list.length > 0 && list.every((v) => v.const !== undefined)) return list.map((v) => v.const as Json);
  return undefined;
}

/** The tag property of a tagged union (`type`, `op`), if every variant has one. */
function tagOf(list: Schema[]): string | undefined {
  const first = list[0]?.properties;
  if (!first) return undefined;
  for (const key of Object.keys(first)) {
    if (list.every((v) => v.properties?.[key]?.const !== undefined)) return key;
  }
  return undefined;
}

function literal(value: Json): string {
  return JSON.stringify(value);
}

/** A short, human type for a schema: `string`, `integer`, `"a" \| "b"`, `object[]`. */
function typeName(schema: Schema): string {
  if (schema.const !== undefined) return literal(schema.const);
  if (schema.enum) return schema.enum.map(literal).join(' | ');
  const list = variants(schema);
  if (list) {
    const consts = constValues(list);
    if (consts) return consts.map(literal).join(' | ');
    const tag = tagOf(list);
    if (tag) return `object (by ${tag})`;
    if (list.length === 1 && list[0]) return typeName(list[0]);
    return list.map(typeName).join(' | ');
  }
  const t = types(schema).filter((x) => x !== 'null');
  if (t.includes('array')) return `${schema.items ? typeName(schema.items) : 'any'}[]`;
  if (t.includes('object') && !schema.properties && typeof schema.additionalProperties === 'object') {
    return `map of ${typeName(schema.additionalProperties)}`;
  }
  if (t.length === 0) return schema.properties ? 'object' : 'any';
  return t.join(' | ');
}

function nullable(schema: Schema): boolean {
  if (types(schema).includes('null')) return true;
  const list = schema.oneOf ?? schema.anyOf;
  return Boolean(list?.some(isNullOnly));
}

interface Row {
  path: string;
  type: string;
  required: boolean;
  description: string;
}

/** The object schema behind a property, unwrapping `T | null` and arrays. */
function objectBehind(schema: Schema): { schema: Schema; suffix: string } | undefined {
  const list = variants(schema);
  if (list && list.length === 1 && list[0]) return objectBehind(list[0]);
  if (types(schema).includes('array') && schema.items) {
    const inner = objectBehind(schema.items);
    return inner ? { schema: inner.schema, suffix: `[]${inner.suffix}` } : undefined;
  }
  if (schema.properties || (list && tagOf(list))) return { schema, suffix: '' };
  return undefined;
}

function rows(schema: Schema, prefix = '', depth = 0, note = ''): Row[] {
  const out: Row[] = [];
  const props = schema.properties ?? {};
  const required = new Set(schema.required ?? []);
  for (const [name, prop] of Object.entries(props)) {
    const path = `${prefix}${name}`;
    const list = variants(prop);
    let description = prop.description ?? list?.[0]?.description ?? '';
    if (list && constValues(list)) {
      const explained = list.filter((v) => v.description);
      if (explained.length > 0) {
        description += `${description ? ' ' : ''}${explained
          .map((v) => `\`${literal(v.const as Json)}\`: ${prose(v.description)}`)
          .join(' ')}`;
      }
    }
    if (prop.default !== undefined && prop.default !== null) {
      description += `${description ? ' ' : ''}Default: \`${literal(prop.default)}\`.`;
    }
    out.push({
      path,
      type: `${typeName(prop)}${nullable(prop) ? ' (nullable)' : ''}`,
      required: required.has(name) && !nullable(prop),
      description: `${note}${description}`,
    });
    if (depth >= 4) continue;
    const inner = objectBehind(prop);
    if (!inner) continue;
    const base = `${path}${inner.suffix}.`;
    const innerList = variants(inner.schema);
    const tag = innerList ? tagOf(innerList) : undefined;
    if (innerList && tag) {
      const parent = out[out.length - 1];
      const explained = innerList.filter((v) => v.description);
      if (parent && explained.length > 0) {
        parent.description += ` ${explained
          .map((v) => `\`${tag}: ${literal(v.properties?.[tag]?.const as Json)}\`: ${sentence(v.description)}`)
          .join(' ')}`;
      }
      for (const variant of innerList) {
        const value = variant.properties?.[tag]?.const;
        const label = `*When \`${tag}\` is \`${literal(value as Json)}\`:* `;
        const fields: Schema = {
          ...variant,
          properties: Object.fromEntries(Object.entries(variant.properties ?? {}).filter(([k]) => k !== tag)),
        };
        out.push(...rows(fields, base, depth + 1, label));
      }
      continue;
    }
    out.push(...rows(inner.schema, base, depth + 1));
  }
  return out;
}

function escapeHtml(text: string): string {
  return text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

/** Two columns, so long descriptions get the room: name over type, then the description. */
function fieldTable(schema: Schema, empty: string): string {
  const list = rows(schema);
  if (list.length === 0) return empty;
  const lines = ['| Field | Description |', '| --- | --- |'];
  for (const row of list) {
    const type = `<span class="dr-type">${escapeHtml(row.type).replace(/\|/g, '&#124;')}${row.required ? ', required' : ''}</span>`;
    lines.push(`| \`${row.path}\`<br>${type} | ${cell(row.description)} |`);
  }
  return lines.join('\n');
}

/** An example value for a schema: its examples, a const, or a placeholder. */
function exampleValue(name: string, schema: Schema): Json {
  if (schema.examples?.[0] !== undefined) return schema.examples[0];
  if (schema.const !== undefined) return schema.const;
  if (schema.enum?.[0] !== undefined) return schema.enum[0];
  const list = variants(schema);
  if (list) {
    const consts = constValues(list);
    if (consts?.[0] !== undefined) return consts[0];
    const first = list.find((v) => v.properties) ?? list[0];
    if (first) return exampleValue(name, first);
  }
  const t = types(schema);
  if (t.includes('object') || schema.properties) return exampleInput(schema);
  if (t.includes('array')) return [];
  if (t.includes('boolean')) return true;
  if (t.includes('integer') || t.includes('number')) return 1;
  return `<${name}>`;
}

/** An example input with every required field (recursively). */
function exampleInput(schema: Schema): { [key: string]: Json } {
  const out: { [key: string]: Json } = {};
  for (const name of schema.required ?? []) {
    const prop = schema.properties?.[name];
    if (prop) out[name] = exampleValue(name, prop);
  }
  return out;
}

function shellQuote(text: string): string {
  return `'${text.replace(/'/g, `'\\''`)}'`;
}

// ---------------------------------------------------------------------------
// Pages

const EFFECTS: Record<ActionSpec['side_effect'], string> = {
  read: 'Reads state. Never changes files or leaves the machine.',
  write: 'Changes workspace files or local state.',
  external: 'Leaves the machine (network, browser, containers).',
};

function actionPage(spec: ActionSpec, order: number): string {
  const example = exampleInput(spec.input_schema);
  const input = Object.keys(example).length > 0 ? ` --input ${shellQuote(JSON.stringify(example))}` : '';
  const { lead, details } = splitDescription(spec.description);
  const parts = [
    frontmatter({
      title: spec.id,
      description: `${spec.title}: ${firstSentence(spec.description)}`,
      editUrl: false,
      sidebar: { label: spec.id, order },
    }),
    GENERATED_NOTE,
    '',
    `<p class="dr-action-meta"><span class="dr-effect" data-effect="${spec.side_effect}">${spec.side_effect}</span> ${EFFECTS[spec.side_effect]}${
      spec.long_running ? ' Long-running: clients may run it as a background job.' : ''
    }</p>`,
    '',
    `<p class="dr-lead"><strong>${spec.title}.</strong> ${lead.replace(/`([^`]+)`/g, '<code>$1</code>')}</p>`,
    '',
    ...(details ? ['## Details', '', details, ''] : []),
    '## Example',
    '',
    '```sh',
    `dispatch call ${spec.id}${input}`,
    '```',
    '',
    spec.long_running
      ? `Add \`--detach\` to start it as a job in the daemon and get a job id back (see [\`dispatch jobs\`](/reference/cli/jobs/)).\n`
      : '',
    '## Input',
    '',
    fieldTable(spec.input_schema, 'This action takes no input: `{}`.'),
    '',
    '## Output',
    '',
    fieldTable(spec.output_schema, 'This action returns an empty object.'),
    '',
    '## JSON Schemas',
    '',
    'The exact schemas the registry validates against. Agents and MCP clients see these as the tool definition.',
    '',
    '<details>',
    '<summary>Input schema</summary>',
    '',
    '```json',
    JSON.stringify(spec.input_schema, null, 2),
    '```',
    '',
    '</details>',
    '',
    '<details>',
    '<summary>Output schema</summary>',
    '',
    '```json',
    JSON.stringify(spec.output_schema, null, 2),
    '```',
    '',
    '</details>',
  ];
  return parts.join('\n');
}

function flagName(arg: CliArg): string {
  // clap's default value name is the id in upper case; a list of choices says more.
  const defaultName = arg.value_names.length === 1 && arg.value_names[0] === arg.id.toUpperCase();
  const names =
    arg.possible_values.length > 0 && defaultName ? [arg.possible_values.map((p) => p.name).join('|')] : arg.value_names;
  const value = arg.takes_value && names.length > 0 ? ` <${names.join(' ')}>` : '';
  if (arg.positional) return `<${arg.value_names[0] ?? arg.id.toUpperCase()}>${arg.multiple ? '...' : ''}`;
  const flags = [arg.short ? `-${arg.short}` : '', arg.long ? `--${arg.long}` : ''].filter(Boolean).join(', ');
  return `${flags}${value}`;
}

function usage(cmd: CliCommand): string {
  const parts = [cmd.path];
  if (cmd.subcommands.length > 0) parts.push('<COMMAND>');
  if (cmd.args.some((a) => !a.positional)) parts.push('[OPTIONS]');
  for (const arg of cmd.args.filter((a) => a.positional)) {
    const name = `<${arg.value_names[0] ?? arg.id.toUpperCase()}>${arg.multiple ? '...' : ''}`;
    parts.push(arg.required ? name : `[${name}]`);
  }
  return parts.join(' ');
}

function argTable(args: CliArg[]): string {
  if (args.length === 0) return '';
  const lines = ['| Argument | Description |', '| --- | --- |'];
  for (const arg of args) {
    let description = sentence(arg.long_help ?? arg.help ?? '');
    if (arg.possible_values.length > 0) {
      description += ` One of: ${arg.possible_values
        .map((p) => `\`${p.name}\`${p.help ? ` (${prose(p.help)})` : ''}`)
        .join(', ')}.`;
    }
    if (arg.defaults.length > 0) description += ` Default: \`${arg.defaults.join(', ')}\`.`;
    if (arg.env) description += ` Environment variable: \`${arg.env}\`.`;
    if (arg.multiple && !arg.positional && !/repeatable/i.test(description)) description += ' Repeatable.';
    if (arg.required && !arg.positional) description += ' Required.';
    lines.push(`| \`${flagName(arg).replace(/\|/g, '\\|')}\` | ${cell(description)} |`);
  }
  return lines.join('\n');
}

function commandSection(cmd: CliCommand, level: number): string[] {
  const hashes = '#'.repeat(level);
  const out: string[] = [];
  if (level >= 2) {
    out.push(`${hashes} \`${cmd.path}\``, '');
    const about = sentence(cmd.long_about ?? cmd.about);
    if (about) out.push(about, '');
  }
  out.push('```sh', usage(cmd), '```', '');
  const table = argTable(cmd.args);
  if (table) out.push(table, '');
  if (cmd.after_help) out.push('```text', cmd.after_help.trimEnd(), '```', '');
  for (const sub of cmd.subcommands) out.push(...commandSection(sub, Math.min(level + 1, 4)));
  return out;
}

function cliCommandPage(cmd: CliCommand, order: number): string {
  const subs =
    cmd.subcommands.length > 0
      ? [
          '| Command | Description |',
          '| --- | --- |',
          ...cmd.subcommands.map((s) => `| [\`${s.path}\`](#${s.path.replace(/ /g, '-')}) | ${cell(sentence(s.about))} |`),
          '',
        ]
      : [];
  return [
    frontmatter({
      title: cmd.path,
      description: prose(cmd.about ?? cmd.path),
      editUrl: false,
      sidebar: { label: cmd.path, order },
    }),
    GENERATED_NOTE,
    '',
    sentence(cmd.long_about ?? cmd.about),
    '',
    ...subs,
    ...commandSection(cmd, 1),
    'The [global options](/reference/cli/dispatch/#global-options) work with every command.',
  ].join('\n');
}

function cliRootPage(root: CliCommand, version: string): string {
  return [
    frontmatter({
      title: 'dispatch',
      description: 'The dispatch command line: every command and the options they share.',
      editUrl: false,
      sidebar: { label: 'dispatch', order: 0 },
    }),
    GENERATED_NOTE,
    '',
    `${prose(root.about)}. This reference is for version ${version}.`,
    '',
    '```sh',
    usage(root),
    '```',
    '',
    '## Commands',
    '',
    '| Command | Description |',
    '| --- | --- |',
    ...root.subcommands.map((s) => `| [\`${s.path}\`](/reference/cli/${s.name}/) | ${cell(sentence(s.about))} |`),
    '',
    '## Global options',
    '',
    'These work with every command, before or after the command name.',
    '',
    argTable(root.args),
    '',
    '## Exit codes',
    '',
    '| Code | Meaning |',
    '| --- | --- |',
    '| `0` | Success. |',
    '| `1` | A request or action failed: a status at or above `--fail-on-status`, or a network error. |',
    '| `2` | A usage or workspace problem: bad flags, no workspace, unknown target, missing variable. |',
    '| `3` | The daemon is not running (`daemon status`, `daemon stop`, `jobs`). |',
  ].join('\n');
}

interface FileSchema {
  name: string;
  schema: Schema;
}

const FILE_ORDER = ['manifest', 'request', 'environment', 'local'];

function filePage(file: FileSchema, order: number): string {
  const path = file.schema['x-dispatcher-file'] ?? file.name;
  const url = `${SCHEMA_URL}/${file.name}.json`;
  return [
    frontmatter({
      title: path,
      description: prose(file.schema.description ?? path),
      editUrl: false,
      sidebar: { label: path, order },
    }),
    GENERATED_NOTE,
    '',
    prose(file.schema.description),
    '',
    'See [Workspaces and files](/guides/workspaces/) for examples and how the files fit together.',
    '',
    '## Fields',
    '',
    fieldTable(file.schema, 'This file has no fields.'),
    '',
    '## JSON Schema',
    '',
    `The schema is published at [${url}](${url}). Editors with a TOML language server (Taplo, Even Better TOML) validate and complete the file when its first line points at it:`,
    '',
    '```toml',
    `#:schema ${url}`,
    '```',
  ].join('\n');
}

// ---------------------------------------------------------------------------

function main(): void {
  const actions = readJson<ActionSpec[]>(join(GENERATED, 'actions.json'));
  const cli = readJson<CliCommand>(join(GENERATED, 'cli.json'));
  const { version } = readJson<{ version: string }>(STATUS);
  const schemaFiles = readdirSync(join(GENERATED, 'schemas'))
    .filter((f) => f.endsWith('.json'))
    .sort();
  const files: FileSchema[] = schemaFiles.map((f) => ({
    name: f.replace(/\.json$/, ''),
    schema: readJson<Schema>(join(GENERATED, 'schemas', f)),
  }));

  rmSync(OUT, { recursive: true, force: true });
  rmSync(PUBLIC_SCHEMA, { recursive: true, force: true });

  actions.forEach((spec, i) => {
    const [namespace, ...rest] = spec.id.split('.');
    write(join(OUT, 'actions', namespace ?? 'misc', `${rest.join('-') || 'index'}.md`), actionPage(spec, i));
  });

  write(join(OUT, 'cli', 'dispatch.md'), cliRootPage(cli, version));
  cli.subcommands.forEach((cmd, i) => {
    write(join(OUT, 'cli', `${cmd.name}.md`), cliCommandPage(cmd, i + 1));
  });

  for (const file of files) {
    const order = FILE_ORDER.indexOf(file.name);
    write(join(OUT, 'files', `${file.name}.md`), filePage(file, order === -1 ? FILE_ORDER.length : order));
  }

  mkdirSync(PUBLIC_SCHEMA, { recursive: true });
  for (const f of schemaFiles) cpSync(join(GENERATED, 'schemas', f), join(PUBLIC_SCHEMA, f));

  console.log(
    `gen-reference: ${actions.length} actions, ${cli.subcommands.length + 1} CLI pages, ${files.length} file schemas`,
  );
}

main();
