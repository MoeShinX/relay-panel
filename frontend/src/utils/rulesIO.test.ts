import { describe, expect, it } from 'vitest';
import {
  asValidatedEntry,
  buildExportJSON,
  countUnexportable,
  exportFileLabel,
  mergeBulkTargets,
  parseBatchCreateRules,
  parseDest,
  ruleTargets,
  validateImportEntry,
  type ExportEntry,
  type ImportEntry,
} from './rulesIO';
import type { ForwardRule } from '../api/types';

/** Build a ForwardRule fixture with the minimum fields the export/import code
 *  reads (id, name, listen_port, targets, target_addr/port). */
function mkRule(over: Partial<ForwardRule>): ForwardRule {
  return {
    id: 1,
    name: 'r1',
    uid: 1,
    paused: false,
    listen_port: 10000,
    protocol: 'tcp_udp',
    device_group_in: 1,
    device_group_out: null,
    forward_mode: 'direct',
    target_addr: '1.1.1.1',
    target_port: 80,
    ...over,
  } as ForwardRule;
}

/** Build a ForwardRuleTarget fixture (fills the boilerplate created_at). */
function tgt(host: string, port: number, enabled: boolean, id: number, rule_id: number, position: number) {
  return { id, rule_id, host, port, position, enabled, created_at: '' };
}

describe('ruleTargets', () => {
  it('unfolds the targets[] array when present', () => {
    const r = mkRule({
      targets: [
        tgt('a.com', 1, true, 1, 1, 1),
        tgt('b.com', 2, false, 2, 1, 2),
      ],
    });
    expect(ruleTargets(r)).toEqual([
      { host: 'a.com', port: 1, enabled: true },
      { host: 'b.com', port: 2, enabled: false },
    ]);
  });

  it('falls back to the legacy target_addr/target_port when targets[] is empty', () => {
    const r = mkRule({ targets: [], target_addr: 'legacy.host', target_port: 9999 });
    expect(ruleTargets(r)).toEqual([{ host: 'legacy.host', port: 9999, enabled: true }]);
  });
});

describe('buildExportJSON', () => {
  it('emits a compact single-line JSON array', () => {
    const out = buildExportJSON([mkRule({ name: 'r1', listen_port: 10000, target_addr: '1.1.1.1', target_port: 80 })]);
    // Single line, no pretty-print indentation.
    expect(out).not.toContain('\n');
    expect(out.startsWith('[{')).toBe(true);
    expect(out.endsWith('}]')).toBe(true);
  });

  it('always emits an array even for a single rule (round-trips into the import box)', () => {
    const out = buildExportJSON([mkRule({})]);
    const parsed = JSON.parse(out);
    expect(Array.isArray(parsed)).toBe(true);
    expect(parsed).toHaveLength(1);
  });

  it('drops disabled targets and keeps enabled ones', () => {
    const r = mkRule({
      targets: [
        tgt('keep.com', 1, true, 1, 1, 1),
        tgt('drop.com', 2, false, 2, 1, 2),
        tgt('keep2.com', 3, true, 3, 1, 3),
      ],
    });
    const entry: ExportEntry = JSON.parse(buildExportJSON([r]))[0];
    expect(entry.dest).toEqual(['keep.com:1', 'keep2.com:3']);
  });

  it('wraps IPv6 hosts in brackets, leaves IPv4 bare', () => {
    const r = mkRule({
      targets: [
        tgt('2001:db8::1', 443, true, 1, 1, 1),
        tgt('93.184.216.34', 80, true, 2, 1, 2),
      ],
    });
    const entry: ExportEntry = JSON.parse(buildExportJSON([r]))[0];
    expect(entry.dest).toEqual(['[2001:db8::1]:443', '93.184.216.34:80']);
  });

  it('only carries dest / listen_port / name / protocol (the minimal share shape)', () => {
    const out = JSON.parse(buildExportJSON([mkRule({ name: 'r1', listen_port: 10000, target_addr: '1.1.1.1', target_port: 80 })]));
    expect(Object.keys(out[0]).sort()).toEqual(['dest', 'listen_port', 'name', 'protocol']);
  });

  it('keeps the protocol, so a tcp-only or udp-only rule does not come back as tcp_udp', () => {
    const out = JSON.parse(buildExportJSON([
      mkRule({ id: 1, name: 'a', protocol: 'tcp' }),
      mkRule({ id: 2, name: 'b', protocol: 'udp' }),
      mkRule({ id: 3, name: 'c', protocol: 'tcp_udp' }),
    ]));
    expect(out.map((e: ExportEntry) => e.protocol)).toEqual(['tcp', 'udp', 'tcp_udp']);
    for (const e of out) expect(asValidatedEntry(e).protocol).toBe(e.protocol);
  });

  it('leaves out a rule with no enabled target, since its import would be refused', () => {
    const none = mkRule({ id: 1, name: 'none', targets: [tgt('off.com', 1, false, 1, 1, 1)] });
    const ok = mkRule({ id: 2, name: 'ok' });
    const out = JSON.parse(buildExportJSON([none, ok]));
    expect(out.map((e: ExportEntry) => e.name)).toEqual(['ok']);
    expect(countUnexportable([none, ok])).toBe(1);
    expect(countUnexportable([ok])).toBe(0);
    // And everything that IS exported imports cleanly.
    for (const e of out) expect(validateImportEntry(e)).toBeNull();
  });
});

describe('import protocol', () => {
  const base = { name: 'r', listen_port: 10000, dest: ['1.1.1.1:80'] };
  it('accepts tcp, udp and tcp_udp, and a file with no protocol at all (older exports)', () => {
    for (const protocol of ['tcp', 'udp', 'tcp_udp']) expect(validateImportEntry({ ...base, protocol })).toBeNull();
    expect(validateImportEntry(base)).toBeNull();
    expect(asValidatedEntry(base).protocol).toBeUndefined();
  });
  it('refuses anything else instead of guessing', () => {
    for (const protocol of ['TCP', 'icmp', '', 1, null, true]) {
      expect(validateImportEntry({ ...base, protocol })).toMatch(/protocol/);
    }
  });
});

describe('parseDest', () => {
  it('parses IPv4 host:port', () => {
    expect(parseDest('1.2.3.4:80')).toEqual({ host: '1.2.3.4', port: 80 });
  });
  it('parses a bracketed IPv6 host', () => {
    expect(parseDest('[2001:db8::1]:443')).toEqual({ host: '2001:db8::1', port: 443 });
  });
  it('parses a hostname', () => {
    expect(parseDest('example.com:8080')).toEqual({ host: 'example.com', port: 8080 });
  });
  it('returns null for a bare IPv6 (no brackets, ambiguous colons)', () => {
    expect(parseDest('2001:db8::1:443')).toBeNull();
  });
  it('returns null for out-of-range / missing port', () => {
    expect(parseDest('host:0')).toBeNull();
    expect(parseDest('host:65536')).toBeNull();
    expect(parseDest('host:')).toBeNull();
    expect(parseDest(':80')).toBeNull();
  });
});

describe('validateImportEntry', () => {
  it('accepts a well-formed entry', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: ['1.1.1.1:80'] })).toBeNull();
  });
  it('rejects an empty/missing name', () => {
    expect(validateImportEntry({ name: '', listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
    expect(validateImportEntry({ listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
  });
  it('rejects an out-of-range listen_port', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 0, dest: ['1.1.1.1:80'] })).toMatch(/listen_port/);
    expect(validateImportEntry({ name: 'r1', listen_port: 70000, dest: ['1.1.1.1:80'] })).toMatch(/listen_port/);
  });
  it('rejects an empty dest array', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: [] })).toMatch(/dest/);
  });
  it('rejects a malformed dest', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: ['no-port'] })).toMatch(/dest format/);
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: ['host:0'] })).toMatch(/dest format/);
  });
});

// ── Robustness against malformed/anomalous input. validateImportEntry takes
// `unknown` (straight from JSON.parse) and must NEVER crash on wrong-typed
// fields — it returns a clean error string instead. These are the cases that
// used to throw (.trim is not a function, .length of undefined, etc.).
describe('validateImportEntry — anomalous input does not crash', () => {
  it('rejects a non-object entry (primitive / null / array)', () => {
    expect(validateImportEntry(null)).toMatch(/object/);
    expect(validateImportEntry(42)).toMatch(/object/);
    expect(validateImportEntry('not-an-object')).toMatch(/object/);
    expect(validateImportEntry([1, 2, 3])).toMatch(/object/);
    expect(validateImportEntry(undefined)).toMatch(/object/);
  });

  it('rejects a numeric name without crashing on .trim()', () => {
    expect(validateImportEntry({ name: 123, listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
  });

  it('rejects a non-string name (bool / object / null)', () => {
    expect(validateImportEntry({ name: true, listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
    expect(validateImportEntry({ name: { x: 1 }, listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
    expect(validateImportEntry({ name: null, listen_port: 10000, dest: ['1.1.1.1:80'] })).toMatch(/name/);
  });

  it('rejects a string listen_port (does not silently coerce "80")', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: '80', dest: ['1.1.1.1:80'] })).toMatch(/listen_port/);
    expect(validateImportEntry({ name: 'r1', listen_port: true, dest: ['1.1.1.1:80'] })).toMatch(/listen_port/);
    expect(validateImportEntry({ name: 'r1', listen_port: NaN, dest: ['1.1.1.1:80'] })).toMatch(/listen_port/);
  });

  it('rejects a string dest (was crashing on .length of a string)', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: '1.1.1.1:80' })).toMatch(/dest/);
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: { host: 'x' } })).toMatch(/dest/);
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: null })).toMatch(/dest/);
  });

  it('rejects a non-string element inside dest', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: [123] })).toMatch(/dest format/);
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: [null] })).toMatch(/dest format/);
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: [{ host: 'x', port: 1 }] })).toMatch(/dest format/);
  });

  it('still accepts a well-formed entry (sanity)', () => {
    expect(validateImportEntry({ name: 'r1', listen_port: 10000, dest: ['1.1.1.1:80', '[2001:db8::1]:443'] })).toBeNull();
  });
});

describe('asValidatedEntry', () => {
  it('coerces a validated entry to its typed form', () => {
    const e = { name: 'r1', listen_port: 10000, dest: ['1.1.1.1:80'] };
    expect(validateImportEntry(e)).toBeNull();
    const typed = asValidatedEntry(e);
    expect(typed.name).toBe('r1');
    expect(typed.listen_port).toBe(10000);
    expect(typed.dest).toEqual(['1.1.1.1:80']);
  });
});

// ── THE golden round-trip: an export from buildExportJSON must always re-import
// cleanly (every entry validates, and the parsed targets match the original
// enabled targets exactly). This is the property PR3 pins.
describe('export → import round-trip', () => {
  const cases: Array<{ name: string; rule: ForwardRule; expectedTargets: { host: string; port: number }[] }> = [
    {
      name: 'single IPv4 target',
      rule: mkRule({ name: 'a', listen_port: 10000, target_addr: '1.1.1.1', target_port: 80 }),
      expectedTargets: [{ host: '1.1.1.1', port: 80 }],
    },
    {
      name: 'multiple IPv4 targets',
      rule: mkRule({
        name: 'b',
        listen_port: 10001,
        targets: [
          tgt('a.com', 1, true, 1, 1, 1),
          tgt('b.com', 2, true, 2, 1, 2),
          tgt('c.com', 3, true, 3, 1, 3),
        ],
      }),
      expectedTargets: [{ host: 'a.com', port: 1 }, { host: 'b.com', port: 2 }, { host: 'c.com', port: 3 }],
    },
    {
      name: 'IPv6 target (bracketed on export, unbracketed on import)',
      rule: mkRule({
        name: 'c',
        listen_port: 10002,
        targets: [tgt('2001:db8::1', 443, true, 1, 1, 1)],
      }),
      expectedTargets: [{ host: '2001:db8::1', port: 443 }],
    },
    {
      name: 'mixed IPv4 + IPv6 targets',
      rule: mkRule({
        name: 'd',
        listen_port: 10003,
        targets: [
          tgt('93.184.216.34', 80, true, 1, 1, 1),
          tgt('2001:db8::9', 443, true, 2, 1, 2),
        ],
      }),
      expectedTargets: [{ host: '93.184.216.34', port: 80 }, { host: '2001:db8::9', port: 443 }],
    },
    {
      name: 'disabled targets are dropped (only enabled round-trips)',
      rule: mkRule({
        name: 'e',
        listen_port: 10004,
        targets: [
          tgt('on.com', 1, true, 1, 1, 1),
          tgt('off.com', 2, false, 2, 1, 2),
        ],
      }),
      expectedTargets: [{ host: 'on.com', port: 1 }],
    },
    {
      name: 'host with surrounding spaces is trimmed',
      rule: mkRule({
        name: 'f',
        listen_port: 10005,
        targets: [tgt('  spaced.com  ', 8080, true, 1, 1, 1)],
      }),
      expectedTargets: [{ host: 'spaced.com', port: 8080 }],
    },
  ];

  for (const { name, rule, expectedTargets } of cases) {
    it(`round-trips: ${name}`, () => {
      // 1. Export the rule.
      const exported = buildExportJSON([rule]);
      // 2. Parse the export back into entries (what the import box does).
      const entries = JSON.parse(exported) as ImportEntry[];
      expect(entries).toHaveLength(1);
      // 3. EVERY exported entry must pass import validation.
      const err = validateImportEntry(entries[0]);
      expect(err, `exported entry failed validation: ${err}`).toBeNull();
      // 4. The parsed dest targets must match the original ENABLED targets
      //    (host + port), order preserved.
      const parsed = (entries[0].dest ?? []).map(d => parseDest(d));
      expect(parsed.every(p => p !== null)).toBe(true);
      expect(parsed.map(p => (p as { host: string; port: number })).map(p => ({ host: p.host, port: p.port })))
        .toEqual(expectedTargets);
      // 5. The name + listen_port survive intact.
      expect(entries[0].name).toBe(rule.name);
      expect(entries[0].listen_port).toBe(rule.listen_port);
    });
  }

  it('round-trips a mixed set of rules in one export array', () => {
    const rules = [
      mkRule({ id: 1, name: 'first', listen_port: 10000, target_addr: '1.1.1.1', target_port: 80 }),
      mkRule({
        id: 2, name: 'second', listen_port: 10001,
        targets: [
          tgt('a.com', 1, true, 1, 2, 1),
          tgt('b.com', 2, true, 2, 2, 2),
        ],
      }),
      mkRule({
        id: 3, name: 'third', listen_port: 10002,
        targets: [tgt('2001:db8::1', 443, true, 1, 3, 1)],
      }),
    ];
    const exported = buildExportJSON(rules);
    const entries = JSON.parse(exported) as ImportEntry[];
    expect(entries).toHaveLength(3);
    // Every entry validates.
    for (const e of entries) {
      expect(validateImportEntry(e), `entry ${e.name} failed`).toBeNull();
    }
    // Names + ports survived in order.
    expect(entries.map(e => e.name)).toEqual(['first', 'second', 'third']);
    expect(entries.map(e => e.listen_port)).toEqual([10000, 10001, 10002]);
    // The second rule's two targets round-trip into two dests.
    expect(entries[1].dest).toEqual(['a.com:1', 'b.com:2']);
  });
});

describe('exportFileLabel', () => {
  it('keeps an ordinary group name', () => {
    expect(exportFileLabel('hk-line')).toBe('hk-line');
    expect(exportFileLabel('香港 01')).toBe('香港-01');
  });

  it('replaces characters a file name cannot hold', () => {
    expect(exportFileLabel('a/b\\c:d*e?f"g<h>i|j')).toBe('a-b-c-d-e-f-g-h-i-j');
    expect(exportFileLabel('  //HK  line//  ')).toBe('HK-line');
  });

  it('is empty when nothing usable is left, and capped at 40', () => {
    expect(exportFileLabel(' /:* ')).toBe('');
    expect(exportFileLabel('x'.repeat(60))).toHaveLength(40);
  });
});

// v1.2.15: pasting many targets at once into the rule form.
describe('mergeBulkTargets', () => {
  const blank = [{ host: '', port: undefined, enabled: true }];

  it('replaces the blank first row with the pasted targets, in order', () => {
    const r = mergeBulkTargets(blank, '1.2.3.4:443\nexample.com:8443\n[2001:db8::1]:53');
    expect(r.invalid).toEqual([]);
    expect(r.added).toBe(3);
    expect(r.targets).toEqual([
      { host: '1.2.3.4', port: 443, enabled: true },
      { host: 'example.com', port: 8443, enabled: true },
      { host: '2001:db8::1', port: 53, enabled: true },
    ]);
  });

  it('takes spaces, commas and semicolons as separators too', () => {
    const r = mergeBulkTargets(blank, '1.1.1.1:53, 8.8.8.8:53；9.9.9.9:53  1.0.0.1:53');
    expect(r.targets.map((t) => t.host)).toEqual(['1.1.1.1', '8.8.8.8', '9.9.9.9', '1.0.0.1']);
  });

  it('keeps the targets already there and skips duplicates, pasted or existing', () => {
    const current = [{ host: 'Example.com', port: 443, enabled: false }];
    const r = mergeBulkTargets(current, 'example.com:443\n2.2.2.2:80\n2.2.2.2:80');
    expect(r.added).toBe(1);
    expect(r.skipped).toBe(2);
    expect(r.targets).toEqual([
      { host: 'Example.com', port: 443, enabled: false },
      { host: '2.2.2.2', port: 80, enabled: true },
    ]);
  });

  it('applies nothing when any entry is malformed, and names them', () => {
    const current = [{ host: '1.2.3.4', port: 443, enabled: true }];
    const r = mergeBulkTargets(current, '2.2.2.2:80\nexample.com\n3.3.3.3:99999\n2001:db8::1');
    expect(r.invalid).toEqual(['example.com', '3.3.3.3:99999', '2001:db8::1']);
    expect(r.targets).toBe(current);
    expect(r.added).toBe(0);
  });

  it('leaves one blank row when there is nothing at all', () => {
    expect(mergeBulkTargets(blank, '   ').targets).toEqual([{ host: '', port: undefined, enabled: true }]);
  });
});

describe('parseBatchCreateRules', () => {
  it('parses name + target, optional listen port, reversed order, bare target, and delimiters', () => {
    const input = [
      'HK-1 198.51.100.1:443',
      'JP-1 example.com:8443 20001',
      '香港 1 号 [2001:db8::1]:443',
      '新加坡,198.51.100.2:8080,20002',
      '美国|198.51.100.3:80',
      '198.51.100.4:53 DNS-备用',
      '198.51.100.5:443',
      '',
    ].join('\n');
    const r = parseBatchCreateRules(input);
    expect(r.invalid).toEqual([]);
    expect(r.entries).toEqual([
      { line: 1, name: 'HK-1', host: '198.51.100.1', port: 443, listen_port: null },
      { line: 2, name: 'JP-1', host: 'example.com', port: 8443, listen_port: 20001 },
      { line: 3, name: '香港 1 号', host: '2001:db8::1', port: 443, listen_port: null },
      { line: 4, name: '新加坡', host: '198.51.100.2', port: 8080, listen_port: 20002 },
      { line: 5, name: '美国', host: '198.51.100.3', port: 80, listen_port: null },
      { line: 6, name: 'DNS-备用', host: '198.51.100.4', port: 53, listen_port: null },
      { line: 7, name: '198.51.100.5:443', host: '198.51.100.5', port: 443, listen_port: null },
    ]);
  });

  it('reads a number after a bare target as the listen port, not a rule name', () => {
    const r = parseBatchCreateRules(
      ['example.com:443 20001', '198.51.100.1:80,20002', '198.51.100.2:443 70000', '1 198.51.100.3:443'].join('\n'),
    );
    expect(r.entries).toEqual([
      { line: 1, name: 'example.com:443', host: 'example.com', port: 443, listen_port: 20001 },
      { line: 2, name: '198.51.100.1:80', host: '198.51.100.1', port: 80, listen_port: 20002 },
      { line: 4, name: '1', host: '198.51.100.3', port: 443, listen_port: null },
    ]);
    expect(r.invalid.map((i) => i.line)).toEqual([3]);
  });

  it('reports line numbers for malformed lines', () => {
    const r = parseBatchCreateRules('ok 198.51.100.1:443\nbad-only-name\nbad-port 198.51.100.1:443 70000\nbad-dest 198.51.100.1');
    expect(r.entries).toHaveLength(1);
    expect(r.invalid.map((i) => i.line)).toEqual([2, 3, 4]);
  });
});

describe('rule category in export/import', () => {
  it('omits category when empty and preserves trimmed case-sensitive category on round-trip', () => {
    const uncategorized = mkRule({ name: 'plain', listen_port: 10001, category: '' });
    const categorized = mkRule({ name: 'tagged', listen_port: 10002, category: '  HK  ' });
    const raw = buildExportJSON([uncategorized, categorized]);
    const parsed = JSON.parse(raw) as Record<string, unknown>[];
    expect(parsed[0]).not.toHaveProperty('category');
    expect(parsed[1].category).toBe('HK');

    expect(validateImportEntry(parsed[0])).toBeNull();
    expect(validateImportEntry(parsed[1])).toBeNull();
    expect(asValidatedEntry(parsed[0]).category).toBeUndefined();
    expect(asValidatedEntry(parsed[1]).category).toBe('HK');
  });

  it('rejects non-string or overlong category on import', () => {
    const base = { name: 'r', listen_port: 10001, dest: ['1.2.3.4:80'] };
    expect(validateImportEntry({ ...base, category: 123 })).toMatch(/string/);
    expect(validateImportEntry({ ...base, category: '分'.repeat(33) })).toMatch(/32/);
    expect(validateImportEntry({ ...base, category: '分'.repeat(32) })).toBeNull();
    expect(validateImportEntry({ ...base, category: null })).toBeNull();
  });
});
