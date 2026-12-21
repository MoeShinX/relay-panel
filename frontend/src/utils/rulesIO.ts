/**
 * Rule export/import helpers — extracted from Rules.tsx so the round-trip is
 * unit-testable without mounting the React page.
 *
 * The export format is intentionally MINIMAL (a "share export"): only
 * `dest[]`, `listen_port`, `name` and `protocol`. Its purpose is quick
 * copy/paste and target migration between groups/installs, NOT a full backup
 * (rate limits, load-balance strategy, PROXY protocol, paused state, group,
 * etc. are deliberately dropped — the import path re-applies sensible defaults
 * via IMPORT_DEFAULTS in Rules.tsx). The protocol IS kept: importing a TCP-only
 * or UDP-only rule as TCP+UDP would open a listener it never had.
 * `protocol` is optional on import so files from before it existed still load.
 *
 * The golden property this module guarantees: a rule exported by `buildExportJSON`
 * ALWAYS round-trips back through `validateImportEntry` + `parseDest` into the
 * same enabled targets (host/port/enabled), for IPv4, IPv6, single-target, and
 * multi-target rules. See `rulesIO.test.ts`.
 */
import { MAX_RULE_CATEGORY_LEN, type ForwardRule, type RuleTargetInput } from '../api/types';

/** Mirror of Rules.tsx's ruleTargets(): unfold a rule's targets, falling back
 *  to the legacy target_addr/target_port pair when the targets[] array is empty. */
export function ruleTargets(rule: ForwardRule): RuleTargetInput[] {
  const targets = rule.targets?.length
    ? rule.targets.map(t => ({ host: t.host, port: t.port, enabled: t.enabled }))
    : [{ host: rule.target_addr, port: rule.target_port, enabled: true }];
  return targets;
}

/** Wrap a host:port as a dest string, bracketing IPv6 hosts (`[addr]:port`). */
function formatDest(host: string, port: number): string {
  const h = host.trim();
  const isV6 = h.includes(':') && !h.startsWith('[');
  return isV6 ? `[${h}]:${port}` : `${h}:${port}`;
}

/** The minimal export entry shape. */
export interface ExportEntry {
  dest: string[];
  listen_port: number;
  name: string;
  protocol: string;
  category?: string;
}

/** What the import box accepts for `protocol`. */
export const IMPORT_PROTOCOLS = ['tcp', 'udp', 'tcp_udp'] as const;
export type ImportProtocol = (typeof IMPORT_PROTOCOLS)[number];

/** A rule can be exported only while it has an enabled target: its `dest` would
 *  otherwise be empty, and the import rejects an empty `dest`. */
export function isExportable(rule: ForwardRule): boolean {
  return ruleTargets(rule).some(t => t.enabled);
}

/** How many of `rules` an export leaves out (see isExportable). */
export function countUnexportable(rules: ForwardRule[]): number {
  return rules.filter(r => !isExportable(r)).length;
}

/**
 * Build the compact single-line share-export JSON for a set of rules.
 *
 * - Enabled targets only (disabled ones are dropped — they're not active
 *   forwards).
 * - IPv6 hosts are bracketed so the dest parses back unambiguously.
 * - Always emits a JSON ARRAY (even for a single rule) so the output pastes
 *   straight into the import box (which expects `[{...}]`).
 * - Compact (no pretty-print) so it's the one-line shape shown in the import
 *   hint.
 */
/** A group name made safe for a download's file name: whitespace and the
 *  characters Windows or macOS reject become `-`, trimmed, at most 40
 *  characters. '' when nothing usable is left. */
export function exportFileLabel(name: string): string {
  return name
    .trim()
    .replace(/[\\/:*?"<>|\s]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 40);
}

export function buildExportJSON(rules: ForwardRule[]): string {
  const simplified: ExportEntry[] = rules.filter(isExportable).map(r => {
    const targets = ruleTargets(r).filter(t => t.enabled);
    const dest = targets.map(t => formatDest(t.host, t.port));
    const category = r.category?.trim();
    return {
      dest,
      listen_port: r.listen_port,
      name: r.name,
      protocol: r.protocol,
      ...(category ? { category } : {}),
    };
  });
  return JSON.stringify(simplified);
}

/** The dest regex: `[ipv6]` or a non-colon host, then `:port`. Exported so
 *  parseDest and validateImportEntry share ONE definition. */
const DEST_RE = /^(\[.+?\]|[^:]+):(\d+)$/;

/** Parse a `host:port` / `[ipv6]:port` dest string into {host, port}, or null
 *  when malformed. Strips the brackets from an IPv6 host. */
export function parseDest(d: string): { host: string; port: number } | null {
  const m = d.match(DEST_RE);
  if (!m) return null;
  const host = m[1].replace(/^\[|\]$/g, '');
  const port = parseInt(m[2], 10);
  if (!host || port < 1 || port > 65535) return null;
  return { host, port };
}

/** One target row in the rule form, as the form holds it (a fresh row has an
 *  empty host and no port yet). */
export interface TargetRow {
  host: string;
  port?: number | null;
  enabled?: boolean;
}

/**
 * v1.2.15: merge pasted targets into the rule form's target rows. `text` holds
 * `host:port` / `[ipv6]:port` entries separated by new lines, spaces, commas or
 * semicolons. Rows still blank (a fresh form's first row) give way to the
 * pasted ones; an entry already present — or pasted twice — is skipped.
 * Nothing is merged when any entry is malformed: `invalid` lists them, so the
 * user fixes the paste instead of finding half of it applied.
 */
export function mergeBulkTargets(
  current: TargetRow[],
  text: string,
): { targets: TargetRow[]; added: number; skipped: number; invalid: string[] } {
  const entries = text.split(/[\s,，;；]+/).map((s) => s.trim()).filter(Boolean);
  const invalid: string[] = [];
  const parsed: { host: string; port: number }[] = [];
  for (const e of entries) {
    const d = parseDest(e);
    if (d) parsed.push(d);
    else invalid.push(e);
  }
  if (invalid.length > 0) return { targets: current, added: 0, skipped: 0, invalid };

  const kept = current.filter((r) => (r.host ?? '').trim() !== '' || r.port != null);
  const key = (host: string, port: number) => `${host.toLowerCase()}|${port}`;
  const seen = new Set(kept.filter((r) => r.port != null).map((r) => key(r.host.trim(), Number(r.port))));
  const out = [...kept];
  let added = 0;
  let skipped = 0;
  for (const d of parsed) {
    const k = key(d.host, d.port);
    if (seen.has(k)) { skipped += 1; continue; }
    seen.add(k);
    out.push({ host: d.host, port: d.port, enabled: true });
    added += 1;
  }
  return {
    targets: out.length > 0 ? out : [{ host: '', port: undefined, enabled: true }],
    added,
    skipped,
    invalid,
  };
}

/** One parsed line for the "Batch Create Rules" modal. */
export interface BatchCreateRuleEntry {
  line: number;
  name: string;
  host: string;
  port: number;
  listen_port: number | null;
}

function parsePortStrict(raw: string): number | null {
  if (!/^\d+$/.test(raw)) return null;
  const p = Number(raw);
  return Number.isInteger(p) && p >= 1 && p <= 65535 ? p : null;
}

/**
 * Parse multi-line text for batch-creating independent forwarding rules.
 *
 * Each non-empty line defines one rule. Supported formats:
 * - `name host:port` (or separated by `,`, `，`, `|`, or tab)
 * - `name host:port listen_port` (optional explicit listen port 1-65535)
 * - `host:port name`
 * - `host:port` (bare target; uses the target string as the rule name)
 * - `host:port listen_port` (bare target with an explicit listen port)
 *
 * A pure number right after the target is always read as the listen port, never as
 * a rule name, so `host:port 20001` listens on 20001 (and `host:port 70000` is an error).
 *
 * IPv6 targets must be bracketed (`[2001:db8::1]:443`).
 */
export function parseBatchCreateRules(
  text: string,
): { entries: BatchCreateRuleEntry[]; invalid: { line: number; raw: string }[] } {
  const entries: BatchCreateRuleEntry[] = [];
  const invalid: { line: number; raw: string }[] = [];
  const lines = text.split(/\r?\n/);

  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i].trim();
    if (!raw) continue;
    const line = i + 1;

    let parsed: BatchCreateRuleEntry | null = null;

    if (/[|,，\t]/.test(raw)) {
      const parts = raw.split(/[|,，\t]+/).map((p) => p.trim()).filter(Boolean);
      if (parts.length === 1) {
        const d = parseDest(parts[0]);
        if (d) parsed = { line, name: parts[0], host: d.host, port: d.port, listen_port: null };
      } else if (parts.length === 2) {
        const dRight = parseDest(parts[1]);
        const dLeft = parseDest(parts[0]);
        if (dLeft && /^\d+$/.test(parts[1])) {
          const lp = parsePortStrict(parts[1]);
          if (lp != null) parsed = { line, name: parts[0], host: dLeft.host, port: dLeft.port, listen_port: lp };
        } else if (dRight && parts[0]) {
          parsed = { line, name: parts[0], host: dRight.host, port: dRight.port, listen_port: null };
        } else if (dLeft && parts[1]) {
          parsed = { line, name: parts[1], host: dLeft.host, port: dLeft.port, listen_port: null };
        }
      } else if (parts.length === 3) {
        const dMid = parseDest(parts[1]);
        const lp = parsePortStrict(parts[2]);
        if (parts[0] && dMid && lp != null) {
          parsed = { line, name: parts[0], host: dMid.host, port: dMid.port, listen_port: lp };
        }
      }
    } else {
      const tokens = raw.split(/\s+/).filter(Boolean);
      if (tokens.length === 1) {
        const d = parseDest(tokens[0]);
        if (d) parsed = { line, name: tokens[0], host: d.host, port: d.port, listen_port: null };
      } else {
        const last = tokens[tokens.length - 1];
        const secondLast = tokens[tokens.length - 2];
        const lastPort = tokens.length >= 3 ? parsePortStrict(last) : null;
        const secondLastDest = tokens.length >= 3 ? parseDest(secondLast) : null;
        const lastDest = parseDest(last);
        const firstDest = parseDest(tokens[0]);

        if (tokens.length === 2 && firstDest && /^\d+$/.test(last)) {
          const lp = parsePortStrict(last);
          if (lp != null) parsed = { line, name: tokens[0], host: firstDest.host, port: firstDest.port, listen_port: lp };
        } else if (lastPort != null && secondLastDest) {
          const name = tokens.slice(0, -2).join(' ').trim();
          if (name) {
            parsed = { line, name, host: secondLastDest.host, port: secondLastDest.port, listen_port: lastPort };
          }
        } else if (lastDest) {
          const name = tokens.slice(0, -1).join(' ').trim();
          if (name) {
            parsed = { line, name, host: lastDest.host, port: lastDest.port, listen_port: null };
          }
        } else if (firstDest) {
          const name = tokens.slice(1).join(' ').trim();
          if (name) {
            parsed = { line, name, host: firstDest.host, port: firstDest.port, listen_port: null };
          }
        }
      }
    }

    if (parsed) entries.push(parsed);
    else invalid.push({ line, raw });
  }

  return { entries, invalid };
}

/** The loose entry shape the import box accepts (every field optional, validated
 *  by validateImportEntry before use). */
export interface ImportEntry {
  name?: string;
  listen_port?: number;
  dest?: string[];
  protocol?: string;
  category?: string;
}

/**
 * Is `x` a plain, non-null object? Guards against the JSON being a bare
 * primitive / null / array at the entry position (e.g. the user pasted `42` or
 * `"[1,2,3]"`). Arrays are objects in JS, so exclude them explicitly — an entry
 * must be a `{...}` record.
 */
export function isImportEntry(x: unknown): x is Record<string, unknown> {
  return typeof x === 'object' && x !== null && !Array.isArray(x);
}

/**
 * Validate a single import entry. Returns a human-readable error string, or
 * null when the entry is well-formed.
 *
 * The input is `unknown` (straight from `JSON.parse`), so EVERY field is
 * runtime-type-checked before its value is inspected — a malformed paste like
 * `{"name": 123, "listen_port": "80", "dest": "1.2.3.4:80"}` must produce a
 * clean "invalid" verdict, NOT a `.trim() is not a function` crash. (The earlier
 * version assumed the fields were already the right type and crashed on
 * wrong-typed JSON.)
 */
export function validateImportEntry(e: unknown): string | null {
  if (!isImportEntry(e)) return 'entry must be an object';
  // name: required, must be a non-empty string after trim.
  const name = e['name'];
  if (typeof name !== 'string' || name.trim() === '') return 'name is required';
  // listen_port: required, must be an integer in the valid range. A numeric
  // string like "80" is rejected (the export emits a real number; accepting
  // strings would silently let "80abc" through Number() later).
  const port = e['listen_port'];
  if (typeof port !== 'number' || !Number.isFinite(port) || port < 1 || port > 65535)
    return 'listen_port must be 1-65535';
  // dest: required, must be a non-empty array of strings.
  const dest = e['dest'];
  if (!Array.isArray(dest) || dest.length === 0) return 'dest must not be empty';
  for (const d of dest) {
    if (typeof d !== 'string') return `invalid dest format: ${String(d)}`;
    if (!parseDest(d)) return `invalid dest format: ${d}`;
  }
  // protocol: optional (older exports have none); when present it must be real.
  const protocol = e['protocol'];
  if (protocol !== undefined && !(IMPORT_PROTOCOLS as readonly unknown[]).includes(protocol))
    return `protocol must be one of ${IMPORT_PROTOCOLS.join(', ')}`;
  // category: optional; when present (and non-null) must be a string within the char cap.
  const category = e['category'];
  if (category !== undefined && category !== null) {
    if (typeof category !== 'string') return 'category must be a string';
    if (Array.from(category.trim()).length > MAX_RULE_CATEGORY_LEN)
      return `category must be at most ${MAX_RULE_CATEGORY_LEN} characters`;
  }
  return null;
}

/**
 * Coerce a validated entry to its typed form. ONLY safe to call after
 * `validateImportEntry(e) === null`; the caller MUST have validated first.
 * Centralises the `as` cast so the consuming code (handleImport) doesn't lie
 * about types in multiple places.
 */
export function asValidatedEntry(e: unknown): { name: string; listen_port: number; dest: string[]; protocol?: ImportProtocol; category?: string } {
  // validateImportEntry already checked the runtime types; re-assert here only
  // to satisfy TS. This never throws for an entry that passed validation.
  const o = e as Record<string, unknown>;
  const rawCategory = typeof o['category'] === 'string' ? o['category'].trim() : '';
  return {
    name: o['name'] as string,
    listen_port: o['listen_port'] as number,
    dest: o['dest'] as string[],
    protocol: o['protocol'] as ImportProtocol | undefined,
    ...(rawCategory ? { category: rawCategory } : {}),
  };
}
