import { AutoComplete, Table, Button, Modal, Form, Input, InputNumber, Select, Space, message, Popconfirm, Tag, Alert, Typography, Dropdown, Switch, Tabs, Spin, Tooltip } from 'antd';
import type { MenuProps } from 'antd';
import { PlusOutlined, ReloadOutlined, EditOutlined, ApiOutlined, CopyOutlined, DownloadOutlined, UploadOutlined, PauseCircleOutlined, PlayCircleOutlined, DeleteOutlined, ArrowUpOutlined, ArrowDownOutlined, MedicineBoxOutlined, QuestionCircleOutlined, ThunderboltOutlined, SearchOutlined, CheckCircleFilled, CloseCircleFilled, TagOutlined } from '@ant-design/icons';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import api from '../api/client';
import type { ApiEnvelope, ForwardRule, DeviceGroup, User, UserSelf, RuleTargetInput, DiagnoseResponse, NodeDiagnoseStatus, DiagnoseTargetResult, SharedGroupSummary, RestartResponse } from '../api/types';
import { MAX_RULE_CATEGORY_LEN, MIN_AUTO_RESTART_MINUTES } from '../api/types';
import { useI18n } from '../i18n/context';
import { useTableScroll } from '../hooks/useIsMobile';
import { formatBytes } from '../utils/format';
import { useAuth } from '../auth/useAuth';
import HostSummary from '../components/HostSummary';
import { splitHosts } from '../utils/connectHosts';
import { copyText } from '../utils/clipboard';
import { moveRules } from '../utils/moveRules';
import type { MoveResult } from '../utils/moveRules';
import { asValidatedEntry, buildExportJSON, countUnexportable, exportFileLabel, mergeBulkTargets, parseBatchCreateRules, parseDest, ruleTargets, validateImportEntry } from '../utils/rulesIO';
import type { TargetRow } from '../utils/rulesIO';

const { Text } = Typography;
const { TextArea } = Input;

function formatTargetHostPort(host: string, port: number): string {
  const h = host.trim();
  return h.includes(':') && !h.startsWith('[') ? `[${h}]:${port}` : `${h}:${port}`;
}

function targetSummary(rule: ForwardRule): string {
  const targets = ruleTargets(rule).filter(t => t.enabled);
  const first = targets[0] ?? ruleTargets(rule)[0];
  if (!first) return '-';
  const suffix = targets.length > 1 ? ` (+${targets.length - 1})` : '';
  return `${formatTargetHostPort(first.host, first.port)}${suffix}`;
}

function formTargets(values: { targets?: RuleTargetInput[]; target_addr?: string; target_port?: number }): RuleTargetInput[] {
  const targets = values.targets ?? [];
  return targets.map(t => ({ host: t.host?.trim() ?? '', port: Number(t.port), enabled: t.enabled !== false }));
}

function payloadWithTargets<T extends Record<string, unknown>>(values: T & { targets?: RuleTargetInput[]; target_addr?: string; target_port?: number }) {
  const targets = formTargets(values);
  if (targets.length < 1) {
    throw new Error('targets must have at least one entry');
  }
  const first = targets[0];
  return {
    ...values,
    target_addr: first.host,
    target_port: first.port,
    targets,
  };
}

/** Trigger a browser download of a text file. */
function downloadText(filename: string, text: string) {
  const blob = new Blob([text], { type: 'application/json' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

/** v1.2.15: page sizes for the rules table, and where the choice is kept. */
const RULE_PAGE_SIZES = [20, 50, 100, 200, 500];
const RULE_PAGE_SIZE_KEY = 'relaypanel_rules_page_size';

type RuleTab = 'basic' | 'forward';

/** The fields on the 基础 tab; everything else in the rule form is on 转发. */
const BASIC_TAB_FIELDS = new Set(['name', 'category', 'owner_uid', 'listen_port', 'protocol', 'public_transport', 'forward_mode', 'device_group_in']);

/** Sentinel value for the "Uncategorized" option in the category filter Select.
 *  Uses a NUL prefix so it can never collide with a user-entered category name. */
const UNCATEGORIZED_FILTER = '\u0000uncategorized';

/** Count Unicode characters (matching Rust's `str::chars().count()`). */
function categoryCharLen(raw: string): number {
  return Array.from(raw.trim()).length;
}

/** Where a failed save should look: the tab of the first field that failed. A
 *  field on the tab that is not showing used to fail silently — the button did
 *  nothing and the red text was on a page you could not see. */
function tabOfFirstError(errorFields: { name: (string | number)[] }[]): RuleTab {
  const first = errorFields[0]?.name[0];
  return typeof first === 'string' && BASIC_TAB_FIELDS.has(first) ? 'basic' : 'forward';
}
function storedRulePageSize(): number {
  try {
    const v = Number(localStorage.getItem(RULE_PAGE_SIZE_KEY));
    return RULE_PAGE_SIZES.includes(v) ? v : 20;
  } catch {
    return 20;
  }
}

export default function Rules() {
  const { t } = useI18n();
  const tableScroll = useTableScroll();
  // v1.2.15: the table was given pageSize 20 as a fixed prop, so picking 100
  // in the size changer did nothing. The size is state now (remembered), and
  // up to 500 a page.
  const [rulePageSize, setRulePageSize] = useState<number>(storedRulePageSize);
  const changeRulePageSize = (size: number) => {
    setRulePageSize(size);
    try { localStorage.setItem(RULE_PAGE_SIZE_KEY, String(size)); } catch { /* private mode */ }
  };
  const { isAdmin, user } = useAuth();
  const [searchParams, setSearchParams] = useSearchParams();
  // v0.4.20: admin can manage another user's rules via /rules?owner_uid=X.
  const filterOwnerUid: number | null = isAdmin
    ? (parseInt(searchParams.get('owner_uid') || '') || null)
    : null;
  const [rules, setRules] = useState<ForwardRule[]>([]);
  const [groups, setGroups] = useState<DeviceGroup[]>([]);
  // v0.4.11 PR3: shared inbound groups (admin-owned) for regular users.
  const [sharedGroups, setSharedGroups] = useState<SharedGroupSummary[]>([]);
  // v0.4.12 PR1: true when /groups/shared failed to load (DB error). A regular
  // user then sees a load-failure notice and rule creation is blocked, instead
  // of a misleading empty inbound dropdown.
  const [sharedLoadFailed, setSharedLoadFailed] = useState(false);
  // The backend reports a failed read as `code: 500` inside a 200 response, so
  // the axios success path runs and `res.data` is null. Without this flag
  // `setRules(res.data || [])` renders a database outage as "you have no
  // rules" — the one thing the list must never claim.
  const [listLoadFailed, setListLoadFailed] = useState(false);
  const [users, setUsers] = useState<User[]>([]);
  // v1.0.7: a regular user's own traffic quota (admins read each owner's quota
  // from `users` instead). Used to flag rules whose owner is out of traffic —
  // those rules stop forwarding even though their `paused` flag stays false.
  const [selfQuota, setSelfQuota] = useState<{ used: number; limit: number } | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [editOpen, setEditOpen] = useState(false);
  // Which tab of the create / edit dialog is showing. Held here so a failed save
  // can bring the tab with the error to the front (see onSaveFailed).
  const [createTab, setCreateTab] = useState<RuleTab>('basic');
  const [editTab, setEditTab] = useState<RuleTab>('basic');
  const [importOpen, setImportOpen] = useState(false);
  const [importText, setImportText] = useState('');
  const [importGroupId, setImportGroupId] = useState<number | undefined>(undefined);
  const [importResults, setImportResults] = useState<string[]>([]);
  const [batchCreateOpen, setBatchCreateOpen] = useState(false);
  const [batchGroupId, setBatchGroupId] = useState<number | undefined>(undefined);
  const [batchProtocol, setBatchProtocol] = useState<'tcp_udp' | 'tcp' | 'udp'>('tcp_udp');
  const [batchCategory, setBatchCategory] = useState('');
  const [batchText, setBatchText] = useState('');
  const [batchCreating, setBatchCreating] = useState(false);
  const [batchProgress, setBatchProgress] = useState<{ done: number; total: number } | null>(null);
  const [batchResults, setBatchResults] = useState<{ ok: boolean; text: string }[] | null>(null);
  const [editing, setEditing] = useState<ForwardRule | null>(null);
  const [loading, setLoading] = useState(false);
  const [createForm] = Form.useForm();
  const [editForm] = Form.useForm();
  // v0.4.8: rule diagnosis modal state.
  const [diagnosing, setDiagnosing] = useState<ForwardRule | null>(null);
  const [diagnoseLoading, setDiagnoseLoading] = useState(false);
  const [diagnoseResult, setDiagnoseResult] = useState<DiagnoseResponse | null>(null);
  // v1.2.7: the filters live in the URL, not in component state.
  //
  // They used to be plain useState, so a refresh dropped them and a link to
  // "the rules on the HK line matching 8443" could not be sent to anyone —
  // which is exactly the thing an operator wants to paste into a ticket. The
  // page already read owner_uid from the query string; group and search now
  // join it so the whole filter set is one shareable address.
  //
  // v0.4.9: selectedGroup === null means "all". Explicit null, not
  // !selectedGroup, so a future group id of 0 would not read as falsy.
  const selectedGroup: number | null = parseInt(searchParams.get('group') || '') || null;
  const selectedCategory: string | null = searchParams.get('uncategorized') === '1'
    ? UNCATEGORIZED_FILTER
    : (searchParams.get('category') || null);
  // Client-side filter over the already-loaded rules — /rules returns the whole
  // (owner-scoped) set, so searching needs no round-trip.
  const ruleSearch = searchParams.get('q') || '';
  // Keep a local input value and defer URL writes during IME composition so
  // Chinese / Japanese / Korean input methods are never interrupted mid-word
  // by useSearchParams re-rendering the controlled Input. Only sync URL → input
  // while the box is unfocused so a lagging URL commit on a large rule list
  // never overwrites characters typed right after it.
  const [searchInput, setSearchInput] = useState(ruleSearch);
  const composingRef = useRef(false);
  const searchFocusedRef = useRef(false);
  useEffect(() => {
    if (!searchFocusedRef.current && !composingRef.current) {
      setSearchInput(ruleSearch);
    }
  }, [ruleSearch]);

  /**
   * Write one filter into the query string, preserving the others.
   *
   * `replace` so typing in the search box does not push a history entry per
   * keystroke — Back should leave the page, not walk the search term backwards
   * one character at a time. An empty value drops the key entirely rather than
   * leaving `?q=` behind.
   */
  const setFilter = useCallback((key: 'group' | 'q', value: string | null) => {
    setSearchParams(prev => {
      const next = new URLSearchParams(prev);
      if (value) next.set(key, value);
      else next.delete(key);
      return next;
    }, { replace: true });
  }, [setSearchParams]);

  const setCategoryFilter = useCallback((value: string | null) => {
    setSearchParams(prev => {
      const next = new URLSearchParams(prev);
      next.delete('category');
      next.delete('uncategorized');
      if (value === UNCATEGORIZED_FILTER) next.set('uncategorized', '1');
      else if (value) next.set('category', value);
      return next;
    }, { replace: true });
  }, [setSearchParams]);

  const [selectedRowKeys, setSelectedRowKeys] = useState<number[]>([]);
  // Batch "move to another inbound group": dialog state, then the outcome.
  const [moveOpen, setMoveOpen] = useState(false);
  const [moveTarget, setMoveTarget] = useState<number | undefined>(undefined);
  const [moving, setMoving] = useState(false);
  const [moveResult, setMoveResult] = useState<MoveResult | null>(null);
  // Batch "set category": dialog state.
  const [batchCatOpen, setBatchCatOpen] = useState(false);
  const [batchCatValue, setBatchCatValue] = useState('');
  const [batchCatSaving, setBatchCatSaving] = useState(false);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      // v0.4.10: /admin/users is admin-only and NOT in the main Promise.all —
      // a regular user would 403 and block the whole page load. The owner
      // column / selector are hidden for non-admins (they only ever own their
      // own rules), so the users list is fetched separately and only when
      // isAdmin. A failure here leaves users empty but rules/groups still load.
      // v0.4.20: admin can filter rules by owner_uid.
      // Admin on own page → filter to their own rules; admin viewing another
      // user → use filterOwnerUid; regular user → backend filters automatically.
      const ownerUid = filterOwnerUid ?? (isAdmin ? (user?.id ?? null) : null);
      const rulesUrl = ownerUid ? `/rules?owner_uid=${ownerUid}` : '/rules';
      // allSettled, not all: these are two independent reads and each one's
      // result must survive the other failing. `Promise.all` rejects on the
      // first rejection and discards the sibling's value, so a failed /rules
      // also threw away a perfectly good group list — which is the list the
      // create-rule form needs, leaving an admin with an empty inbound picker
      // on a page whose only problem was the rules query.
      //
      // The rejection is handled here rather than in a `catch` block because
      // this body is inside a useCallback, and wrapping it in try/catch/finally
      // trips react-hooks/preserve-manual-memoization.
      if (isAdmin) {
        const [rulesRes, groupsRes, uRes] = await Promise.allSettled([
          api.get<unknown, ApiEnvelope<ForwardRule[]>>(rulesUrl),
          api.get<unknown, ApiEnvelope<DeviceGroup[]>>('/groups'),
          api.get<unknown, ApiEnvelope<User[]>>('/admin/users'),
        ]);
        const okRules = rulesRes.status === 'fulfilled' && rulesRes.value.code === 0 ? rulesRes.value : null;
        const okGroups = groupsRes.status === 'fulfilled' && groupsRes.value.code === 0 ? groupsRes.value : null;
        if (okRules) setRules(okRules.data || []);
        if (okGroups) setGroups(okGroups.data || []);
        setListLoadFailed(!okRules || !okGroups);
        setUsers(uRes.status === 'fulfilled' && uRes.value.code === 0 ? (uRes.value.data || []) : []);
        setSelfQuota(null);
        setSharedLoadFailed(false);
        setSharedGroups([]);
      } else {
        const [rulesRes, groupsRes, meRes, sgRes] = await Promise.allSettled([
          api.get<unknown, ApiEnvelope<ForwardRule[]>>(rulesUrl),
          api.get<unknown, ApiEnvelope<DeviceGroup[]>>('/groups'),
          api.get<unknown, ApiEnvelope<UserSelf>>('/user/me'),
          api.get<unknown, ApiEnvelope<SharedGroupSummary[]>>('/groups/shared'),
        ]);
        const okRules = rulesRes.status === 'fulfilled' && rulesRes.value.code === 0 ? rulesRes.value : null;
        const okGroups = groupsRes.status === 'fulfilled' && groupsRes.value.code === 0 ? groupsRes.value : null;
        if (okRules) setRules(okRules.data || []);
        if (okGroups) setGroups(okGroups.data || []);
        setListLoadFailed(!okRules || !okGroups);
        setUsers([]);
        setSelfQuota(
          meRes.status === 'fulfilled' && meRes.value.code === 0 && meRes.value.data
            ? { used: meRes.value.data.traffic_used, limit: meRes.value.data.traffic_limit }
            : null,
        );
        if (sgRes.status === 'fulfilled' && sgRes.value.code === 0) {
          setSharedLoadFailed(false);
          setSharedGroups(sgRes.value.data || []);
        } else {
          setSharedLoadFailed(true);
          setSharedGroups([]);
        }
      }
    } finally { setLoading(false); }
  }, [filterOwnerUid, isAdmin, user?.id]);

  useEffect(() => { load(); }, [load]);

  // User lookup map for the "owner" column.
  const userMap = new Map(users.map(u => [u.id, u.username]));
  // v1.0.7: owner-quota lookup for the "traffic exhausted" status tag. Admins
  // resolve each rule's owner from `users`; a regular user uses their own quota
  // (their rules are all self-owned). traffic_limit === 0 means unlimited.
  const userById = useMemo(() => new Map(users.map(u => [u.id, u])), [users]);
  const ruleOverQuota = (r: ForwardRule): boolean => {
    if (isAdmin) {
      const u = userById.get(r.uid);
      return !!u && u.traffic_limit > 0 && u.traffic_used >= u.traffic_limit;
    }
    return !!selfQuota && selfQuota.limit > 0 && selfQuota.used >= selfQuota.limit;
  };
  // v0.4.9: group lookup map for the "group name" column + filter. Memoized so
  // the column render + filter options share one derivation.
  const groupMap = useMemo(() => new Map(groups.map(g => [g.id, g])), [groups]);
  // v1.0.8: group-name + listen-IP lookup for the rule columns. A regular user
  // does NOT own the (admin-owned) device groups, so GET /groups returns none
  // for them and the columns rendered "未知分组 / 未配置". Their AUTHORIZED
  // groups come from /groups/shared (SharedGroupSummary, which carries name +
  // connect_host) — merge both so name/IP resolve for admins and users alike.
  const groupInfo = useMemo(() => {
    const m = new Map<number, { name: string; connect_host: string }>();
    for (const g of groups) m.set(g.id, { name: g.name, connect_host: g.connect_host });
    for (const g of sharedGroups) {
      if (!m.has(g.id)) m.set(g.id, { name: g.name, connect_host: g.connect_host });
    }
    return m;
  }, [groups, sharedGroups]);
  // Existing categories collected directly from the loaded rules (case-sensitive,
  // no extra endpoint needed). Drives both the filter Select and AutoComplete.
  const existingCategories = useMemo(() => {
    const seen = new Set<string>();
    for (const r of rules) {
      const c = r.category?.trim();
      if (c) seen.add(c);
    }
    return Array.from(seen).sort((a, b) => a.localeCompare(b));
  }, [rules]);

  const categoryAutoOptions = useMemo(
    () => existingCategories.map(c => ({ value: c, label: c })),
    [existingCategories],
  );

  // The rules actually shown: the group filter, category filter and search box
  // compose, so "this group, HK, port 443" works. Computed once so the table +
  // count stay in sync.
  //
  // Search matches name, listen port and target address. Targets are read via
  // ruleTargets() rather than target_addr alone: a multi-target rule keeps the
  // first target in that column, and searching for a backup target should still
  // find the rule.
  const visibleRules = useMemo(() => {
    const q = ruleSearch.trim().toLowerCase();
    return rules.filter(r => {
      if (selectedGroup !== null && r.device_group_in !== selectedGroup) return false;
      if (selectedCategory !== null) {
        const cat = r.category?.trim() ?? '';
        if (selectedCategory === UNCATEGORIZED_FILTER) {
          if (cat !== '') return false;
        } else if (cat !== selectedCategory) {
          return false;
        }
      }
      if (!q) return true;
      if (r.name.toLowerCase().includes(q)) return true;
      if ((r.category ?? '').toLowerCase().includes(q)) return true;
      if (String(r.listen_port).includes(q)) return true;
      return ruleTargets(r).some(
        tgt => tgt.host.toLowerCase().includes(q) || String(tgt.port).includes(q),
      );
    });
  }, [rules, selectedGroup, selectedCategory, ruleSearch]);

  const handleCreate = async (values: {
    name: string; category?: string; listen_port: number | null; protocol: string;
    public_transport?: string;
    ws_path?: string;
    device_group_in: number; device_group_out: number | null;
    forward_mode: string;
    target_addr?: string; target_port?: number; targets?: RuleTargetInput[];
    load_balance_strategy?: string;
    upload_limit_mbps?: number;
    download_limit_mbps?: number;
    max_connections?: number;
    auto_restart_minutes?: number;
    tunnel_profile_id?: number | null;
    owner_uid?: number | null;
  }) => {
    // v0.4.20: WS/TLS tunnel hidden — always raw, no profile.
    // v0.4.20: forward_mode always direct, no outbound group.
    // v0.4.20: owner determined by entry point (filterOwnerUid from URL).
    const owner_uid = filterOwnerUid ?? undefined;
    // v0.4.20: reject empty targets before payload generation.
    if (formTargets(values).length < 1) {
      message.error(t('targetRequired'));
      return;
    }
    const payload = payloadWithTargets({
      ...values,
      category: (values.category ?? '').trim(),
      listen_port: values.listen_port || null,
      public_transport: 'raw',
      tunnel_profile_id: null,
      forward_mode: 'direct',
      route_mode: 'direct',
      device_group_out: null,
      owner_uid,
    });
    try {
      const res = await api.post<unknown, ApiEnvelope<null>>('/rules', payload);
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(t('ruleCreated'));
      setCreateOpen(false);
      createForm.resetFields();
      load();
    } catch { message.error(t('failedCreateRule')); }
  };

  const handleEdit = (r: ForwardRule) => {
    setEditing(r);
    editForm.setFieldsValue({
      name: r.name, category: r.category ?? '', listen_port: r.listen_port, protocol: r.protocol,
      device_group_in: r.device_group_in,
      target_addr: r.target_addr, target_port: r.target_port,
      targets: ruleTargets(r),
      load_balance_strategy: r.load_balance_strategy ?? 'first',
      upload_limit_mbps: r.upload_limit_mbps ?? 0,
      download_limit_mbps: r.download_limit_mbps ?? 0,
      max_connections: r.max_connections ?? 0,
      auto_restart_minutes: r.auto_restart_minutes ?? 0,
      proxy_protocol_send: r.proxy_protocol_send ?? 'off',
      proxy_protocol_accept: r.proxy_protocol_accept ?? false,
      proxy_protocol_trusted: r.proxy_protocol_trusted ?? '',
    });
    setEditTab('basic');
    setEditOpen(true);
  };

  /** A save was refused by the form's own checks. Show the tab that has the
   *  problem and say what it is, instead of leaving the dialog looking as if the
   *  button did nothing. */
  const onSaveFailed = (setTab: (tab: RuleTab) => void) =>
    ({ errorFields }: { errorFields: { name: (string | number)[]; errors: string[] }[] }) => {
      if (errorFields.length === 0) return;
      setTab(tabOfFirstError(errorFields));
      message.error(errorFields[0].errors[0] || t('ruleFormInvalid'));
    };

  /** Copy: open the create modal pre-filled with the rule's values, but with
   *  a "-copy" name suffix and no listen_port (auto-assign). */
  const handleCopy = (r: ForwardRule) => {
    setCreateTab('basic');
    setCreateOpen(true);
    queueMicrotask(() => {
      createForm.setFieldsValue({
        name: `${r.name}-copy`,
        category: r.category ?? '',
        listen_port: null,
        protocol: r.protocol,
        device_group_in: r.device_group_in,
        target_addr: r.target_addr,
        target_port: r.target_port,
        targets: ruleTargets(r),
        load_balance_strategy: r.load_balance_strategy ?? 'first',
        upload_limit_mbps: r.upload_limit_mbps ?? 0,
        download_limit_mbps: r.download_limit_mbps ?? 0,
        max_connections: r.max_connections ?? 0,
        auto_restart_minutes: r.auto_restart_minutes ?? 0,
        proxy_protocol_send: r.proxy_protocol_send ?? 'off',
        proxy_protocol_accept: r.proxy_protocol_accept ?? false,
        proxy_protocol_trusted: r.proxy_protocol_trusted ?? '',
      });
    });
  };

  /** After an export: success, or a warning naming how many rules had no
   *  enabled target and so were left out of the file. */
  const notifyExported = (exported: ForwardRule[]) => {
    const skipped = countUnexportable(exported);
    if (skipped > 0) message.warning(t('exportedSkipped').replace('{count}', String(skipped)));
    else message.success(t('exported'));
  };

  /** Export all rules as JSON download. */
  const handleExportAll = () => {
    downloadText(`relaypanel-rules-${new Date().toISOString().slice(0, 10)}.json`, buildExportJSON(rules));
    notifyExported(rules);
  };

  /** v1.2.12: export the rules the current filter shows — one inbound group
   *  (one machine, where each machine has its own group) and/or a search. The
   *  file names no group and import asks for one, so this is also how a new
   *  machine gets an old one's rules: export here, import into its group. */
  const handleExportFiltered = () => {
    if (visibleRules.length === 0) return;
    const label = selectedGroup === null
      ? 'filtered'
      : exportFileLabel(groupMap.get(selectedGroup)?.name ?? '') || `group-${selectedGroup}`;
    downloadText(
      `relaypanel-rules-${label}-${new Date().toISOString().slice(0, 10)}.json`,
      buildExportJSON(visibleRules),
    );
    notifyExported(visibleRules);
  };

  /** Export only the currently-selected rules as JSON download. */
  const handleExportSelected = () => {
    const selected = rules.filter(r => selectedRowKeys.includes(r.id));
    if (selected.length === 0) return;
    downloadText(`relaypanel-rules-selected-${new Date().toISOString().slice(0, 10)}.json`, buildExportJSON(selected));
    notifyExported(selected);
  };

const IMPORT_DEFAULTS = {
  protocol: 'tcp_udp' as const,
  public_transport: 'raw' as const,
  forward_mode: 'direct' as const,
  route_mode: 'direct' as const,
  load_balance_strategy: 'first' as const,
  upload_limit_mbps: 0,
  download_limit_mbps: 0,
};
  const handleImport = async () => {
    if (!importGroupId) {
      message.error(t('selectInboundGroup'));
      return;
    }
    let parsed: unknown;
    try { parsed = JSON.parse(importText); } catch {
      message.error(t('importInvalidJson')); return;
    }
    const entries = Array.isArray(parsed) ? parsed : [parsed];
    if (entries.length === 0) {
      message.error(t('importInvalidFormat')); return;
    }
    const results: string[] = [];
    for (const e of entries) {
      const label = (typeof e === 'object' && e !== null && !Array.isArray(e))
        ? String((e as { name?: unknown })['name'] ?? '?')
        : '?';
      const err = validateImportEntry(e);
      if (err) { results.push(`❌ ${label}: ${err}`); continue; }
      const entry = asValidatedEntry(e);
      const targets = entry.dest.map(d => {
        // validateImportEntry already rejected any unparseable dest above, so
        // parseDest is non-null here; fall back to a safe default defensively.
        const p = parseDest(d) ?? { host: '', port: 0 };
        return { host: p.host, port: p.port, enabled: true };
      });
      const first = targets[0];
      try {
        const res = await api.post<unknown, ApiEnvelope<null>>('/rules', {
          name: entry.name,
          listen_port: entry.listen_port,
          ...IMPORT_DEFAULTS,
          // The file's protocol when it has one; older exports have none.
          ...(entry.protocol ? { protocol: entry.protocol } : {}),
          ...(entry.category ? { category: entry.category } : {}),
          device_group_in: importGroupId,
          target_addr: first.host,
          target_port: first.port,
          targets,
          // v1.0.6: attribute to the target user when an admin imports via the
          // user-management entry (/rules?owner_uid=X); else owner = caller.
          owner_uid: filterOwnerUid ?? undefined,
        });
        if (res.code === 0) results.push(`✅ ${entry.name}:${entry.listen_port}`);
        else results.push(`❌ ${entry.name}: ${res.message}`);
      } catch { results.push(`❌ ${entry.name}: network error`); }
    }
    if (results.length === 0) { message.error(t('importInvalidFormat')); return; }
    setImportResults(results);
    load(); // refresh rules in background
  };

  const batchParsed = useMemo(() => parseBatchCreateRules(batchText), [batchText]);

  const openBatchCreate = () => {
    const allowedIds = new Set((isAdmin ? groups.filter(g => g.group_type === 'in') : sharedGroups.filter(g => g.group_type === 'in')).map(g => g.id));
    const defaultGid = selectedGroup != null && allowedIds.has(selectedGroup)
      ? selectedGroup
      : allowedIds.size === 1
        ? Array.from(allowedIds)[0]
        : undefined;
    setBatchGroupId(defaultGid);
    setBatchProtocol('tcp_udp');
    setBatchCategory(
      selectedCategory && selectedCategory !== UNCATEGORIZED_FILTER ? selectedCategory : '',
    );
    setBatchText('');
    setBatchResults(null);
    setBatchCreateOpen(true);
  };

  const closeBatchCreate = () => {
    if (batchCreating) return;
    setBatchCreateOpen(false);
    setBatchCategory('');
    setBatchText('');
    setBatchResults(null);
  };

  const handleBatchCreate = async () => {
    if (!batchGroupId) {
      message.error(t('selectInboundGroup'));
      return;
    }
    const trimmedBatchCategory = batchCategory.trim();
    if (categoryCharLen(trimmedBatchCategory) > MAX_RULE_CATEGORY_LEN) {
      message.error(t('categoryTooLong').replace('{max}', String(MAX_RULE_CATEGORY_LEN)));
      return;
    }
    const { entries, invalid } = parseBatchCreateRules(batchText);
    if (invalid.length > 0) {
      message.error(
        t('batchCreateRulesInvalid').replace('{lines}', invalid.slice(0, 5).map(i => i.line).join(', ')),
      );
      return;
    }
    if (entries.length === 0) {
      message.error(t('batchCreateRulesEmpty'));
      return;
    }
    setBatchCreating(true);
    setBatchProgress({ done: 0, total: entries.length });
    const results: { ok: boolean; text: string }[] = [];
    try {
      for (let i = 0; i < entries.length; i++) {
        const entry = entries[i];
        const destText = formatTargetHostPort(entry.host, entry.port);
        const portText = entry.listen_port != null ? `:${entry.listen_port}` : t('batchCreateRulesAutoPort');
        try {
          const res = await api.post<unknown, ApiEnvelope<null>>('/rules', {
            name: entry.name,
            ...(trimmedBatchCategory ? { category: trimmedBatchCategory } : {}),
            listen_port: entry.listen_port,
            ...IMPORT_DEFAULTS,
            protocol: batchProtocol,
            tunnel_profile_id: null,
            device_group_in: batchGroupId,
            device_group_out: null,
            target_addr: entry.host,
            target_port: entry.port,
            targets: [{ host: entry.host, port: entry.port, enabled: true }],
            owner_uid: filterOwnerUid ?? undefined,
          });
          if (res.code === 0) results.push({ ok: true, text: `${entry.name} (${portText}) → ${destText}` });
          else results.push({ ok: false, text: `${entry.name}: ${res.message}` });
        } catch {
          results.push({ ok: false, text: `${entry.name}: ${t('batchCreateRulesNetworkError')}` });
        }
        setBatchProgress({ done: i + 1, total: entries.length });
      }
      setBatchResults(results);
      load();
    } finally {
      setBatchCreating(false);
      setBatchProgress(null);
    }
  };
  const handleUpdate = async (values: {
    name?: string; category?: string; listen_port?: number; protocol?: string;
    device_group_in?: number;
    target_addr?: string; target_port?: number; targets?: RuleTargetInput[];
    load_balance_strategy?: string;
    upload_limit_mbps?: number;
    download_limit_mbps?: number;
    max_connections?: number;
    auto_restart_minutes?: number;
    proxy_protocol_send?: string;
    proxy_protocol_accept?: boolean;
    proxy_protocol_trusted?: string;
  }) => {
    if (!editing) return;
    const payload: Record<string, unknown> = {};
    if (values.name !== undefined && values.name !== editing.name) payload.name = values.name;
    const nextCategory = (values.category ?? '').trim();
    if (nextCategory !== (editing.category ?? '').trim()) {
      payload.category = nextCategory;
    }
    if (values.listen_port !== undefined && values.listen_port !== editing.listen_port) payload.listen_port = values.listen_port;
    if (values.protocol !== undefined && values.protocol !== editing.protocol) payload.protocol = values.protocol;
    if (values.device_group_in !== undefined && values.device_group_in !== editing.device_group_in) payload.device_group_in = values.device_group_in;
    const newTargets = formTargets(values);
    const oldTargets = ruleTargets(editing);
    if (JSON.stringify(newTargets) !== JSON.stringify(oldTargets)) {
      if (newTargets.length < 1) {
        message.error(t('targetRequired'));
        return;
      }
      const first = newTargets[0];
      payload.target_addr = first.host;
      payload.target_port = first.port;
      payload.targets = newTargets;
    }
    if (values.load_balance_strategy !== undefined && values.load_balance_strategy !== (editing.load_balance_strategy ?? 'first')) {
      payload.load_balance_strategy = values.load_balance_strategy;
    }
    const newUp = values.upload_limit_mbps ?? 0;
    const newDown = values.download_limit_mbps ?? 0;
    if (newUp !== (editing.upload_limit_mbps ?? 0) || newDown !== (editing.download_limit_mbps ?? 0)) {
      payload.upload_limit_mbps = newUp;
      payload.download_limit_mbps = newDown;
    }
    // v1.2.0: send both together when either changed. The API defaults an
    // omitted one to the rule's current value, so sending a single field is
    // safe — but sending the pair keeps the request self-describing.
    const newMaxConn = values.max_connections ?? 0;
    const newAutoRestart = values.auto_restart_minutes ?? 0;
    if (newMaxConn !== (editing.max_connections ?? 0) || newAutoRestart !== (editing.auto_restart_minutes ?? 0)) {
      payload.max_connections = newMaxConn;
      payload.auto_restart_minutes = newAutoRestart;
    }
    // v1.2.15: only what changed; the API keeps an omitted field as it is.
    if (values.proxy_protocol_send !== undefined && values.proxy_protocol_send !== (editing.proxy_protocol_send ?? 'off')) {
      payload.proxy_protocol_send = values.proxy_protocol_send;
    }
    if (values.proxy_protocol_accept !== undefined && values.proxy_protocol_accept !== (editing.proxy_protocol_accept ?? false)) {
      payload.proxy_protocol_accept = values.proxy_protocol_accept;
    }
    if (values.proxy_protocol_trusted !== undefined && values.proxy_protocol_trusted.trim() !== (editing.proxy_protocol_trusted ?? '')) {
      payload.proxy_protocol_trusted = values.proxy_protocol_trusted.trim();
    }
    if (Object.keys(payload).length === 0) { setEditOpen(false); return; }
    try {
      const res = await api.put<unknown, ApiEnvelope<null>>(`/rules/${editing.id}`, payload);
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(t('ruleUpdated'));
      setEditOpen(false);
      load();
    } catch { message.error(t('failedUpdateRule')); }
  };

  const handleDelete = async (id: number) => {
    // v1.2.12: the API reports errors as HTTP 200 + code != 0; this used to
    // say "deleted" regardless.
    try {
      const res = await api.delete<unknown, ApiEnvelope<null>>(`/rules/${id}`);
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(t('ruleDeleted'));
    } catch { message.error(t('failedDeleteRule')); return; }
    load();
  };

  const handleBatchDelete = async () => {
    const ids = selectedRowKeys as number[];
    if (ids.length === 0) return;
    // v1.0.9: tally per-rule success/failure instead of assuming Promise.all
    // means everything worked — a delete can fail (e.g. 404/permission) and the
    // old code still reported the full count as deleted.
    const results = await Promise.all(ids.map(async id => {
      try {
        const res = await api.delete<unknown, ApiEnvelope<null>>(`/rules/${id}`);
        return res.code === 0;
      } catch { return false; }
    }));
    const ok = results.filter(Boolean).length;
    const fail = results.length - ok;
    if (fail === 0) {
      message.success(t('batchDeleteSuccess').replace('{count}', String(ok)));
    } else {
      message.warning(t('batchPartial').replace('{ok}', String(ok)).replace('{fail}', String(fail)));
    }
    setSelectedRowKeys([]);
    load();
  };

  /** v1.0.7: batch pause/resume. Each rule goes through PUT /rules/{id}
   *  {paused}. Resume can be rejected per-rule (403) when the rule points at a
   *  device group the user is no longer authorized for, so we tally ok/fail
   *  instead of assuming success. */
  const handleBatchSetPaused = async (paused: boolean) => {
    const ids = selectedRowKeys as number[];
    if (ids.length === 0) return;
    const results = await Promise.all(ids.map(async id => {
      try {
        const res = await api.put<unknown, ApiEnvelope<null>>(`/rules/${id}`, { paused });
        return res.code === 0;
      } catch { return false; }
    }));
    const ok = results.filter(Boolean).length;
    const fail = results.length - ok;
    if (fail === 0) {
      message.success((paused ? t('batchPauseSuccess') : t('batchResumeSuccess')).replace('{count}', String(ok)));
    } else {
      message.warning(t('batchPartial').replace('{ok}', String(ok)).replace('{fail}', String(fail)));
    }
    setSelectedRowKeys([]);
    load();
  };

  /** Move the selected rules to another inbound group. A rule whose listen port
   *  is already taken there is skipped and reported (see utils/moveRules). */
  const handleBatchMove = async () => {
    if (moveTarget == null) return;
    const chosen = rules.filter(r => selectedRowKeys.includes(r.id));
    if (chosen.length === 0) return;
    setMoving(true);
    try {
      const result = await moveRules(chosen, moveTarget, (url, body) =>
        api.put<unknown, ApiEnvelope<null>>(url, body));
      setMoveResult(result);
      setMoveOpen(false);
      setSelectedRowKeys([]);
      load();
    } finally {
      setMoving(false);
    }
  };

  /** Batch set/clear category on the selected rules. Sends only `{ category }`
   *  so the backend skips notifying nodes. */
  const handleBatchSetCategory = async () => {
    const ids = selectedRowKeys as number[];
    if (ids.length === 0) return;
    const category = batchCatValue.trim();
    if (categoryCharLen(category) > MAX_RULE_CATEGORY_LEN) {
      message.error(t('categoryTooLong').replace('{max}', String(MAX_RULE_CATEGORY_LEN)));
      return;
    }
    setBatchCatSaving(true);
    try {
      const results = await Promise.all(ids.map(async id => {
        try {
          const res = await api.put<unknown, ApiEnvelope<null>>(`/rules/${id}`, { category });
          return res.code === 0;
        } catch { return false; }
      }));
      const ok = results.filter(Boolean).length;
      const fail = results.length - ok;
      if (fail === 0) {
        message.success(t('batchSetCategorySuccess').replace('{count}', String(ok)));
      } else {
        message.warning(t('batchPartial').replace('{ok}', String(ok)).replace('{fail}', String(fail)));
      }
      setBatchCatOpen(false);
      setSelectedRowKeys([]);
      load();
    } finally {
      setBatchCatSaving(false);
    }
  };

  /** v1.2.0: restart one rule — drop its live connections and rebuild its
   *  listeners on every node of its inbound group. The rule's paused state is
   *  untouched; this is not a pause/resume round-trip.
   *
   *  `restarted` (nodes actually reached) drives the message rather than the
   *  HTTP code: the request can succeed while restarting nothing, e.g. every
   *  node is too old to understand the command. Reporting that as success would
   *  hide exactly the case the user needs to act on. */
  const handleRestart = async (r: ForwardRule) => {
    try {
      const res = await api.post<unknown, ApiEnvelope<RestartResponse>>(`/rules/${r.id}/restart`, {});
      if (res.code !== 0) {
        message.error(res.message || t('restartFailed'));
        return;
      }
      const data = res.data;
      const outdated = (data?.nodes ?? []).filter(n => n.state === 'unsupported').length;
      const offline = (data?.nodes ?? []).filter(n => n.state === 'control_channel_offline').length;
      if ((data?.restarted ?? 0) > 0) {
        let msg = t('restartSuccess').replace('{count}', String(data?.restarted ?? 0));
        if (outdated > 0) msg += ` ${t('restartOutdatedSuffix').replace('{count}', String(outdated))}`;
        if (offline > 0) msg += ` ${t('restartOfflineSuffix').replace('{count}', String(offline))}`;
        if (outdated > 0 || offline > 0) message.warning(msg);
        else message.success(msg);
      } else if (outdated > 0) {
        message.warning(t('restartAllOutdated').replace('{count}', String(outdated)));
      } else if (offline > 0) {
        message.warning(t('restartAllOffline').replace('{count}', String(offline)));
      } else {
        message.warning(t('restartNoNodes'));
      }
    } catch {
      message.error(t('restartFailed'));
    }
  };

  /** v1.2.0: batch restart. Per-rule POST like batch pause/resume — there is no
   *  bulk endpoint. A rule can fail individually (paused → 400, or not owned →
   *  404), so tally ok/fail rather than assuming Promise.all means success. */
  const handleBatchRestart = async () => {
    const ids = selectedRowKeys as number[];
    if (ids.length === 0) return;
    const results = await Promise.all(ids.map(async id => {
      try {
        const res = await api.post<unknown, ApiEnvelope<RestartResponse>>(`/rules/${id}/restart`, {});
        // Reaching zero nodes is not a success worth reporting as one.
        return res.code === 0 && (res.data?.restarted ?? 0) > 0;
      } catch { return false; }
    }));
    const ok = results.filter(Boolean).length;
    const fail = results.length - ok;
    if (fail === 0) {
      message.success(t('batchRestartSuccess').replace('{count}', String(ok)));
    } else {
      // NOT batchPartial: that message blames "unauthorized lines can't be
      // resumed", which is the batch-resume failure mode and has nothing to do
      // with a restart. A restart fails when the rule is paused or every node is
      // old/offline — say that instead of pointing at the wrong cause.
      message.warning(
        t('batchRestartPartial').replace('{ok}', String(ok)).replace('{fail}', String(fail))
      );
    }
    setSelectedRowKeys([]);
  };

  /** v1.2.15: batch reset of the selected rules' own traffic counters, one
   *  POST per rule like batch restart. Only the rules' statistic: the owners'
   *  quota is counted separately and does not move. */
  const handleBatchResetTraffic = async () => {
    const ids = selectedRowKeys as number[];
    if (ids.length === 0) return;
    const results = await Promise.all(ids.map(async id => {
      try {
        const res = await api.post<unknown, ApiEnvelope<null>>(`/rules/${id}/reset-traffic`, {});
        return res.code === 0;
      } catch { return false; }
    }));
    const ok = results.filter(Boolean).length;
    const fail = results.length - ok;
    if (fail === 0) {
      message.success(t('batchResetTrafficSuccess').replace('{count}', String(ok)));
    } else {
      message.warning(t('batchResetTrafficPartial').replace('{ok}', String(ok)).replace('{fail}', String(fail)));
    }
    setSelectedRowKeys([]);
    load();
  };

  /** v0.4.8: run a diagnosis for a rule. The panel fans the probe out to the
   *  rule's inbound-group nodes over WS and waits up to 8s for results. */
  const handleDiagnose = async (r: ForwardRule) => {
    setDiagnosing(r);
    setDiagnoseResult(null);
    setDiagnoseLoading(true);
    try {
      const res = await api.post<unknown, ApiEnvelope<DiagnoseResponse>>(`/rules/${r.id}/diagnose`);
      if (res.code === 0 && res.data) {
        setDiagnoseResult(res.data);
      } else {
        message.error(res.message || t('diagnoseFailed'));
      }
    } catch {
      message.error(t('diagnoseFailed'));
    } finally {
      setDiagnoseLoading(false);
    }
  };

  /** Toggle a rule's paused state via the dedicated paused field on the update
   *  API. Paused rules stay in the DB but the node stops forwarding (get_config
   *  filters WHERE paused = 0). This is the only way to pause a rule — before
   *  v0.3.0 the paused column existed but had no API to flip it. */
  const handleTogglePause = async (r: ForwardRule) => {
    const nextPaused = !r.paused;
    try {
      const res = await api.put<unknown, ApiEnvelope<null>>(`/rules/${r.id}`, { paused: nextPaused });
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(nextPaused ? t('rulePaused') : t('ruleResumed'));
      load();
    } catch { message.error(t('failedUpdateRule')); }
  };

  const protoTags = (p: string) => {
    if (p === 'tcp_udp') return <><Tag color="blue">TCP</Tag><Tag color="purple">UDP</Tag></>;
    if (p === 'udp') return <Tag color="purple">UDP</Tag>;
    return <Tag color="blue">TCP</Tag>;
  };

  const allColumns = [
    { title: t('id'), dataIndex: 'id', key: 'id', width: 60 },
    // v0.4.9: inbound group name. Hidden on small screens (responsive md+) so
    // the mobile view keeps the core columns. Lookup misses → "未知分组 (#ID)".
    {
      title: t('groupName'), key: 'group_name', width: 140, responsive: ['md' as const],
      render: (_: unknown, r: ForwardRule) => {
        const g = groupInfo.get(r.device_group_in);
        return g
          ? <Tag color="cyan">{g.name}</Tag>
          : <Text type="secondary">{t('unknownGroup')} (#{r.device_group_in})</Text>;
      },
    },
    // The name never narrows below a readable block, and the address columns
    // below stay on one line, so a narrow window scrolls the table sideways
    // instead of breaking a name or an IP across lines.
    { title: t('name'), dataIndex: 'name', key: 'name', render: (v: string) => <Text strong className="rp-cell-name">{v}</Text> },
    {
      title: t('category'), dataIndex: 'category', key: 'category', width: 120,
      render: (v: string | undefined) => {
        const cat = v?.trim();
        return cat ? <Tag>{cat}</Tag> : <Text type="secondary">-</Text>;
      },
    },
    {
      title: t('listenIp'), key: 'listen_ip', width: 160,
      render: (_: unknown, r: ForwardRule) => {
        // Several addresses read like several targets: first, "(+N)", all on hover.
        // A small copy button puts "address:port" — what a client connects
        // to — on the clipboard (an IPv6 address in brackets). With several
        // connect addresses it copies the first, the one shown.
        const connectHost = groupInfo.get(r.device_group_in)?.connect_host;
        const first = splitHosts(connectHost)[0];
        const endpoint = first ? formatTargetHostPort(first, r.listen_port) : '';
        return (
          <div className="rp-host-cell">
            <div className="rp-cell-oneline is-host">
              <HostSummary
                value={connectHost}
                empty={<Text type="secondary">{t('notConfigured')}</Text>}
              />
            </div>
            {endpoint && (
              <Tooltip title={t('copyConnectAddress').replace('{addr}', endpoint)}>
                <Button
                  type="text" size="small" className="rp-copy-btn"
                  icon={<CopyOutlined />}
                  aria-label={t('copyConnectAddress').replace('{addr}', endpoint)}
                  onClick={async () => {
                    if (await copyText(endpoint)) message.success(`${t('copied')}: ${endpoint}`);
                    else message.error(t('copyFailed'));
                  }}
                />
              </Tooltip>
            )}
          </div>
        );
      },
    },
    { title: t('listenPort'), dataIndex: 'listen_port', key: 'listen_port', render: (v: number) => <span className="rp-port-pill">{v}</span> },
    {
      title: t('protocol'), dataIndex: 'protocol', key: 'protocol',
      render: (p: string, r: ForwardRule) => (
        <Space size={4}>
          {protoTags(p)}
          {r.proxy_protocol_send && r.proxy_protocol_send !== 'off' && (
            <Tooltip title={t('ppSendHint')}>
              <Tag color="geekblue">{t('ppTagSend').replace('{v}', r.proxy_protocol_send)}</Tag>
            </Tooltip>
          )}
          {r.proxy_protocol_accept && (
            <Tooltip title={t('ppAcceptHint')}>
              <Tag color="geekblue">{t('ppTagAccept')}</Tag>
            </Tooltip>
          )}
          {r.paused && <Tag color="red">{t('paused')}</Tag>}
          {!r.paused && ruleOverQuota(r) && (
            <Tooltip title={t('quotaExhaustedHint')}>
              <Tag color="orange">{t('quotaExhausted')}</Tag>
            </Tooltip>
          )}
        </Space>
      ),
    },
    {
      title: t('target'), key: 'target',
      render: (_: unknown, r: ForwardRule) => {
        // v1.0.9: a multi-target rule shows "first (+N)"; hovering lists every
        // enabled target IP so the admin can see the failover/round-robin pool.
        // The address stays on one line; a long one ends in "…" with the whole
        // value as the title.
        const all = ruleTargets(r).filter(t => t.enabled).map(t => formatTargetHostPort(t.host, t.port));
        const text = targetSummary(r);
        const summary = <span className="rp-mono rp-cell-oneline" title={text}>{text}</span>;
        return (
          <Space size={4} className="rp-cell-oneline-row">
            {all.length > 1 ? (
              <Tooltip title={<div>{all.map((s, i) => <div key={i} className="rp-mono">{s}</div>)}</div>}>
                {summary}
              </Tooltip>
            ) : summary}
            {r.load_balance_strategy && r.load_balance_strategy !== 'first' && (
              <Tag color="cyan">{r.load_balance_strategy === 'round_robin' ? t('lbRoundRobin') : t('lbFailover')}</Tag>
            )}
          </Space>
        );
      },
    },
    {
      // v0.4.14 PR3: owner is the rule's OWN uid — NOT the inbound group's uid.
      // An admin can create a rule on behalf of a user, and a regular user can
      // attach to an admin-owned shared group, so the rule owner and the group
      // owner often differ. Resolve the username from the rule's uid; fall back
      // to "#uid" when the user list isn't available.
      title: t('owner'), key: 'owner', width: 100,
      // v1.2.15: never broken mid-name — the sort arrows on two other columns
      // left this one narrow enough to split "admin" across three lines.
      render: (_: unknown, r: ForwardRule) =>
        <Text style={{ whiteSpace: 'nowrap' }}>{userMap.get(r.uid) ?? `#${r.uid}`}</Text>,
    },
    // v1.2.15: sortable, across every page, so the heaviest rules can be found.
    {
      title: t('traffic'), dataIndex: 'traffic_used', key: 'traffic_used',
      sorter: (a: ForwardRule, b: ForwardRule) => (a.traffic_used ?? 0) - (b.traffic_used ?? 0),
      render: (v: number) => (
        <span className="rp-mono" style={{ whiteSpace: 'nowrap', color: v > 0 ? '#0f766e' : 'var(--rp-text-tertiary)' }}>
          {formatBytes(v)}
        </span>
      ),
    },
    {
      // v1.2.14: no fixed width, and the buttons wrap, as on the users page.
      // Six buttons on one line in a 260px column overflowed it: the table
      // grew past a 1440px window, the owner column was squeezed to one
      // letter per line, and delete went off screen. Now the column gets a
      // full line where there is room and folds the buttons, three to a line,
      // only where the window is narrow. The minimum is the wider English
      // half (Diagnose, Restart, Delete: 244px) — less folds it to three lines.
      title: t('action'), key: 'action',
      // v1.2.7: every action carries an accessible name that names its RULE.
      // The visible text alone ("编辑") is identical on every row, so tabbing
      // this table with a screen reader announced the same word once per rule
      // with nothing to distinguish them — and "delete" is not a button you
      // want to press on faith. The visible label stays short; only the
      // accessible name is qualified.
      render: (_: unknown, r: ForwardRule) => (
        <Space size="small" wrap style={{ minWidth: 250 }}>
          <Button
            size="small" type="text"
            icon={r.paused ? <PlayCircleOutlined /> : <PauseCircleOutlined />}
            aria-label={`${r.paused ? t('resume') : t('pause')} ${r.name}`}
            onClick={() => handleTogglePause(r)}
          >
            {r.paused ? t('resume') : t('pause')}
          </Button>
          <Button size="small" type="text" icon={<EditOutlined />} aria-label={`${t('edit')} ${r.name}`} onClick={() => handleEdit(r)}>{t('edit')}</Button>
          <Button size="small" type="text" icon={<CopyOutlined />} aria-label={`${t('copy')} ${r.name}`} onClick={() => handleCopy(r)}>{t('copy')}</Button>
          {/* v0.4.9: diagnosis is TCP-only — disable for pure-UDP rules. */}
          <Button size="small" type="text" icon={<MedicineBoxOutlined />} disabled={r.protocol === 'udp'} aria-label={`${t('diagnose')} ${r.name}`} onClick={() => handleDiagnose(r)} title={r.protocol === 'udp' ? t('diagnoseUdpUnsupported') : t('diagnose')}>{t('diagnose')}</Button>
          {/* v1.2.0: restart drops every live connection on this rule, so it is
              behind a confirm (diagnose is read-only and isn't). Disabled while
              paused — there are no listeners to restart. */}
          <Popconfirm
            title={t('restartConfirmTitle')}
            description={t('restartConfirmDesc')}
            onConfirm={() => handleRestart(r)}
            okButtonProps={{ danger: true }}
            disabled={r.paused}
          >
            <Button
              size="small"
              type="text"
              icon={<ThunderboltOutlined />}
              disabled={r.paused}
              aria-label={`${t('restart')} ${r.name}`}
              title={r.paused ? t('restartPausedHint') : t('restart')}
            >
              {t('restart')}
            </Button>
          </Popconfirm>
          <Popconfirm title={t('deleteRuleConfirm')} onConfirm={() => handleDelete(r.id)}>
            <Button danger size="small" type="text" aria-label={`${t('delete')} ${r.name}`}>{t('delete')}</Button>
          </Popconfirm>
        </Space>
      ),
    },
  ];
  // v0.4.10: hide the owner column for regular users — they only ever own
  // their own rules, and /admin/users is never fetched for them (so userMap
  // is empty and the column would show "-" everywhere).
  const columns = isAdmin ? allColumns : allColumns.filter(c => c.key !== 'owner');

  const inGroups = groups.filter(g => g.group_type === 'in');
  // v0.4.12 PR1: inbound group selection. Admins pick from their OWN 'in'
  // groups. Regular users pick ONLY from admin-owned shared 'in' groups
  // (/groups/shared) — never their own historical groups, which the backend
  // also rejects. This keeps the UI and the API invariant in lock-step.
  const sharedInGroups = sharedGroups.filter(g => g.group_type === 'in');
  const allInGroups = isAdmin ? inGroups : sharedInGroups;
  const protocolOptions = [
    { value: 'tcp_udp', label: t('tcpUdp') },
    { value: 'tcp', label: 'TCP' },
    { value: 'udp', label: 'UDP' },
  ];
  const strategyOptions = [
    { value: 'first', label: t('lbFirst') },
    { value: 'round_robin', label: t('lbRoundRobin') },
    { value: 'failover', label: t('lbFailover') },
  ];
  const isUdp = (p?: string) => p === 'udp' || p === 'tcp_udp';

  const createGroupId = Form.useWatch('device_group_in', createForm);
  const editGroupId = Form.useWatch('device_group_in', editForm);
  const createProto = Form.useWatch('protocol', createForm);
  const editProto = Form.useWatch('protocol', editForm);

  const hostForForm = (gid?: number) => {
    if (!gid) return '';
    // v1.0.7: a regular user doesn't own the admin device groups, so `groups`
    // is empty for them — resolve the connect host from the merged groupInfo
    // (which also folds in their authorized shared groups) instead.
    return splitHosts(groupInfo.get(gid)?.connect_host).join(', ');
  };
  const renderHostHint = (gid?: number) => {
    const host = hostForForm(gid);
    return (
      <Alert
        type="info" showIcon style={{ marginBottom: 12, padding: '4px 12px' }}
        title={t('currentInboundHost').replace('{host}', host || t('notConfigured'))}
      />
    );
  };

  /** v1.2.0 → v1.3.3: connection cap + scheduled restart, paired side by side.
   *  Standing multi-line prose lives behind the label "?" tooltip so the whole
   *  forwarding tab fits on one screen without scrolling; only the UDP-only
   *  disabled notice stays inline so a disabled box explains itself. */
  const renderConnectionControls = (proto?: string) => {
    const udpOnly = proto === 'udp';
    return (
      <div className="rp-form-grid-2">
        <Form.Item
          name="max_connections"
          label={<LabelWithTip text={t('maxConnections')} tip={t('maxConnectionsHint')} />}
          extra={udpOnly ? t('maxConnectionsUdpUnsupported') : undefined}
          initialValue={0}
        >
          <InputNumber min={0} style={{ width: '100%' }} placeholder="0" disabled={udpOnly} />
        </Form.Item>
        <Form.Item
          name="auto_restart_minutes"
          label={
            <LabelWithTip
              text={t('autoRestart')}
              tip={t('autoRestartHint').replace('{min}', String(MIN_AUTO_RESTART_MINUTES))}
            />
          }
          initialValue={0}
          rules={[{
            // Mirrors the API's floor. 0 = off is always allowed; anything between
            // 1 and the floor would drop connections faster than clients reconnect.
            validator: (_, value) => {
              const v = Number(value ?? 0);
              if (v === 0 || v >= MIN_AUTO_RESTART_MINUTES) return Promise.resolve();
              return Promise.reject(new Error(
                t('autoRestartTooSmall').replace('{min}', String(MIN_AUTO_RESTART_MINUTES))
              ));
            },
          }]}
        >
          <InputNumber min={0} style={{ width: '100%' }} addonAfter={t('minutes')} placeholder="0" />
        </Form.Item>
      </div>
    );
  };

  // Load-balance strategy field. The per-strategy explanation hangs off a "?"
  // on the label — hover to read, out of the way otherwise.
  const renderStrategyField = () => (
    <Form.Item
      name="load_balance_strategy"
      initialValue="first"
      label={
        <LabelWithTip
          text={t('loadBalanceStrategy')}
          maxWidth={360}
          tip={
            <div style={{ fontSize: 12 }}>
              <div style={{ fontWeight: 600, marginBottom: 4 }}>{t('lbStrategyBlockTitle')}</div>
              <div>• {t('lbFirstDesc')}</div>
              <div>• {t('lbRoundRobinDesc')}</div>
              <div>• {t('lbFailoverDesc')}</div>
              <div style={{ marginTop: 8, opacity: 0.75 }}>{t('lbStrategyBlockFooter')}</div>
            </div>
          }
        />
      }
    >
      <Select options={strategyOptions} style={{ width: '100%' }} />
    </Form.Item>
  );

  /** v1.3.3: upload and download caps paired in one two-column row. */
  const renderRateLimitsField = () => (
    <Form.Item
      label={
        <span className="rp-label-with-tip">
          <LabelWithTip
            text={t('rateLimits')}
            tip={<span style={{ whiteSpace: 'pre-line' }}>{t('rateLimitsTooltip')}</span>}
          />
          <span className="rp-label-inline-hint">({t('rateLimitsShortHint')})</span>
        </span>
      }
    >
      <div className="rp-form-grid-2">
        <Form.Item name="upload_limit_mbps" noStyle initialValue={0}>
          <InputNumber min={0} addonBefore={t('uploadLimit')} addonAfter="Mbps" style={{ width: '100%' }} placeholder="0" />
        </Form.Item>
        <Form.Item name="download_limit_mbps" noStyle initialValue={0}>
          <InputNumber min={0} addonBefore={t('downloadLimit')} addonAfter="Mbps" style={{ width: '100%' }} placeholder="0" />
        </Form.Item>
      </div>
    </Form.Item>
  );

  /** Shared forwarding tab body for both create and edit modals. */
  const renderForwardTab = (proto?: string) => (
    <>
      {renderTargetsEditor()}
      <div className="rp-form-grid-2">
        {renderStrategyField()}
      </div>
      {renderRateLimitsField()}
      <div className="rp-rule-form-divider" />
      {renderConnectionControls(proto)}
      <ProxyProtocolFields proto={proto} t={t} />
    </>
  );

  const renderTargetsEditor = () => (
    <Form.List name="targets" initialValue={[{ host: '', port: undefined as unknown as number, enabled: true }]}>
      {(fields, { add, remove, move }) => (
        <div className="rp-targets-block">
          <div className="rp-targets-header">
            <Text strong>{t('targets')}</Text>
            <Space size={6} wrap>
              <Button size="small" icon={<PlusOutlined />} onClick={() => add({ host: '', port: undefined as unknown as number, enabled: true })}>{t('addTarget')}</Button>
              <BulkTargetsButton t={t} />
            </Space>
          </div>
          <div className="rp-targets-cols" aria-hidden="true">
            <span className="is-required">{t('address')}</span>
            <span className="is-required">{t('port')}</span>
            <span />
          </div>
          {fields.map(({ key, name, ...restField }, index) => (
            <div key={key} className="rp-target-row">
              <Form.Item
                {...restField}
                name={[name, 'host']}
                rules={[{ required: true }]}
              >
                <TargetHostInput fieldName={name} placeholder={t('targetAddressOrDest')} ariaLabel={t('address')} />
              </Form.Item>
              <Form.Item
                {...restField}
                name={[name, 'port']}
                rules={[
                  { required: true, message: t('targetPortInvalid') },
                  {
                    validator: (_, v) => {
                      if (v == null || v === '' || !Number.isFinite(Number(v)) || Number(v) < 1 || Number(v) > 65535) {
                        return Promise.reject(new Error(t('targetPortInvalid')));
                      }
                      return Promise.resolve();
                    },
                  },
                ]}
              >
                <InputNumber min={1} max={65535} placeholder={t('targetPort')} aria-label={t('port')} style={{ width: '100%' }} />
              </Form.Item>
              <div className="rp-target-row-actions">
                <Form.Item
                  {...restField}
                  name={[name, 'enabled']}
                  valuePropName="checked"
                  initialValue={true}
                  noStyle
                >
                  <Switch size="small" />
                </Form.Item>
                <Button size="small" icon={<ArrowUpOutlined />} aria-label={t('moveTargetUp')} disabled={index === 0} onClick={() => move(index, index - 1)} />
                <Button size="small" icon={<ArrowDownOutlined />} aria-label={t('moveTargetDown')} disabled={index === fields.length - 1} onClick={() => move(index, index + 1)} />
                <Button size="small" danger icon={<DeleteOutlined />} aria-label={t('deleteTarget')} disabled={fields.length <= 1} onClick={() => remove(name)} />
              </div>
            </div>
          ))}
        </div>
      )}
    </Form.List>
  );

  // v1.2.12: offered once a group filter, category filter or search narrows the list.
  const filterActive = selectedGroup !== null || selectedCategory !== null || ruleSearch.trim() !== '';
  const categoryFilterOptions = [
    ...existingCategories.map(c => ({ value: c, label: c })),
    { value: UNCATEGORIZED_FILTER, label: t('uncategorized') },
  ];
  const categoryFormRules = [{
    validator: (_: unknown, value: unknown) => {
      if (value == null || value === '') return Promise.resolve();
      if (typeof value === 'string' && categoryCharLen(value) <= MAX_RULE_CATEGORY_LEN) {
        return Promise.resolve();
      }
      return Promise.reject(
        new Error(t('categoryTooLong').replace('{max}', String(MAX_RULE_CATEGORY_LEN))),
      );
    },
  }];
  const filterCategoryOption = (inputValue: string, option?: { value?: string }) =>
    (option?.value ?? '').toLowerCase().includes(inputValue.trim().toLowerCase());
  const exportMenuItems: MenuProps['items'] = [
    ...(filterActive
      ? [{
        key: 'export-filtered',
        label: t('exportFiltered').replace('{count}', String(visibleRules.length)),
        icon: <DownloadOutlined />,
        disabled: visibleRules.length === 0,
        onClick: handleExportFiltered,
      }]
      : []),
    { key: 'export-all', label: t('exportAll'), icon: <DownloadOutlined />, onClick: handleExportAll },
    { key: 'import', label: t('import'), icon: <UploadOutlined />, onClick: () => setImportOpen(true) },
  ];

  return (
    <>
      <div className="rp-page-header">
        <h2 className="rp-page-title"><ApiOutlined /> {t('forwardRules')}</h2>
        <Space wrap>
          <Input
            allowClear
            prefix={<SearchOutlined />}
            placeholder={t('searchRulePlaceholder')}
            aria-label={t('searchRulePlaceholder')}
            value={searchInput}
            onFocus={() => { searchFocusedRef.current = true; }}
            onBlur={(e) => {
              searchFocusedRef.current = false;
              if (composingRef.current) {
                composingRef.current = false;
                const v = e.currentTarget.value;
                setSearchInput(v);
                setFilter('q', v);
                setSelectedRowKeys([]);
              }
            }}
            onCompositionStart={() => { composingRef.current = true; }}
            onCompositionEnd={(e) => {
              composingRef.current = false;
              const v = e.currentTarget.value;
              setSearchInput(v);
              setFilter('q', v);
              setSelectedRowKeys([]);
            }}
            onChange={(e) => {
              const v = e.target.value;
              setSearchInput(v);
              if (!composingRef.current) {
                setFilter('q', v);
                setSelectedRowKeys([]);
              }
            }}
            style={{ width: 220 }}
          />
          {/* v0.4.9: filter by inbound group. Only groups that actually have
              rules are offered, so the list stays short for large fleets. */}
          <Select
            style={{ minWidth: 180 }}
            allowClear
            placeholder={t('filterByGroup')}
            aria-label={t('filterByGroup')}
            value={selectedGroup ?? undefined}
            onChange={(v: number | undefined) => { setFilter('group', v == null ? null : String(v)); setSelectedRowKeys([]); }}
            options={Array.from(new Set(rules.map(r => r.device_group_in)))
              .map(gid => {
                const g = groupMap.get(gid);
                return { value: gid, label: g ? g.name : `${t('unknownGroup')} (#${gid})` };
              })}
          />
          <Select
            style={{ minWidth: 150 }}
            allowClear
            placeholder={t('filterByCategory')}
            aria-label={t('filterByCategory')}
            value={selectedCategory ?? undefined}
            onChange={(v: string | undefined) => { setCategoryFilter(v ?? null); setSelectedRowKeys([]); }}
            options={categoryFilterOptions}
          />
          <Button icon={<ReloadOutlined />} onClick={load}>{t('refresh')}</Button>
          <Dropdown menu={{ items: exportMenuItems }}>
            <Button icon={<DownloadOutlined />}>{t('exportImport')}</Button>
          </Dropdown>
          <Button icon={<PlusOutlined />} disabled={!isAdmin && sharedLoadFailed} onClick={openBatchCreate}>{t('batchCreateRules')}</Button>
          <Button type="primary" icon={<PlusOutlined />} disabled={!isAdmin && sharedLoadFailed} onClick={() => { createForm.resetFields(); setCreateTab('basic'); setCreateOpen(true); }}>{t('addRule')}</Button>
        </Space>
      </div>
      {/* v0.4.20: admin viewing another user's rules — show who. */}
      {filterOwnerUid && (
        <Alert type="info" showIcon style={{ marginBottom: 12 }}
          title={t('viewingUserRules').replace('{user}', userMap.get(filterOwnerUid) ?? `#${filterOwnerUid}`)}
        />
      )}
      {/* v0.4.12 PR1: a regular user whose shared-lines fetch failed sees a
          load-failure notice; rule creation is disabled above so they can't
          submit against an empty/unknown inbound list. */}
      {listLoadFailed && (
        <Alert
          type="error"
          showIcon
          style={{ marginBottom: 12 }}
          title={t('loadFailed')}
          description={t('loadFailedRetry')}
        />
      )}
      {!isAdmin && sharedLoadFailed && (
        <Alert
          type="error"
          showIcon
          style={{ marginBottom: 12 }}
          title={t('loadFailed')}
          description={t('loadFailedRetry')}
        />
      )}
      {selectedRowKeys.length > 0 && (
        <div className="rp-selection-bar">
          <Space size={8} wrap>
            <Tag color="blue" style={{ marginInlineEnd: 0 }}>{selectedRowKeys.length}</Tag>
            <Button size="small" icon={<PlayCircleOutlined />} onClick={() => handleBatchSetPaused(false)}>
              {t('batchResume')} ({selectedRowKeys.length})
            </Button>
            <Button size="small" icon={<PauseCircleOutlined />} onClick={() => handleBatchSetPaused(true)}>
              {t('batchPause')} ({selectedRowKeys.length})
            </Button>
            <Button size="small" onClick={() => { setMoveTarget(undefined); setMoveOpen(true); }}>
              {t('batchMove')} ({selectedRowKeys.length})
            </Button>
            <Button size="small" icon={<TagOutlined />} onClick={() => { setBatchCatValue(''); setBatchCatOpen(true); }}>
              {t('batchSetCategory')} ({selectedRowKeys.length})
            </Button>
            <Button size="small" icon={<DownloadOutlined />} onClick={handleExportSelected}>
              {t('batchExport')} ({selectedRowKeys.length})
            </Button>
            <Popconfirm
              title={t('batchRestartConfirm').replace('{count}', String(selectedRowKeys.length))}
              description={t('restartConfirmDesc')}
              onConfirm={handleBatchRestart}
              okButtonProps={{ danger: true }}
            >
              <Button size="small" icon={<ThunderboltOutlined />}>
                {t('batchRestart')} ({selectedRowKeys.length})
              </Button>
            </Popconfirm>
            <Popconfirm
              title={t('batchResetTrafficConfirm').replace('{count}', String(selectedRowKeys.length))}
              description={t('batchResetTrafficDesc')}
              onConfirm={handleBatchResetTraffic}
            >
              <Button size="small">
                {t('batchResetTraffic')} ({selectedRowKeys.length})
              </Button>
            </Popconfirm>
            <Popconfirm
              title={t('batchDeleteConfirm').replace('{count}', String(selectedRowKeys.length))}
              onConfirm={handleBatchDelete}
              okButtonProps={{ danger: true }}
            >
              <Button size="small" danger icon={<DeleteOutlined />}>
                {t('batchDelete')} ({selectedRowKeys.length})
              </Button>
            </Popconfirm>
          </Space>
          <Button size="small" type="text" onClick={() => setSelectedRowKeys([])}>
            {t('cancel')}
          </Button>
        </div>
      )}
      <Table
        rowSelection={{ selectedRowKeys, onChange: (keys) => setSelectedRowKeys(keys as number[]) }}
        dataSource={visibleRules} columns={columns} rowKey="id" loading={loading}
        pagination={{
          pageSize: rulePageSize,
          pageSizeOptions: RULE_PAGE_SIZES,
          showSizeChanger: true,
          onChange: (_page, size) => { if (size !== rulePageSize) changeRulePageSize(size); },
        }}
        scroll={tableScroll}
      />

      <Modal title={t('addRule')} open={createOpen} onCancel={() => setCreateOpen(false)} onOk={() => createForm.submit()} okText={t('create')} cancelText={t('cancel')} width={620}>
        <Form form={createForm} onFinish={handleCreate} onFinishFailed={onSaveFailed(setCreateTab)} layout="vertical" className="rp-rule-form">
          <Tabs activeKey={createTab} onChange={(k) => setCreateTab(k as RuleTab)} items={[
            {
              key: 'basic',
              label: t('tabBasic'),
              children: (<>
                <Form.Item name="name" label={t('name')} rules={[{ required: true }]}><Input placeholder="my-rule" /></Form.Item>
                <Form.Item name="category" label={t('category')} rules={categoryFormRules}>
                  <AutoComplete
                    allowClear
                    options={categoryAutoOptions}
                    filterOption={filterCategoryOption}
                    placeholder={t('categoryPlaceholder')}
                  />
                </Form.Item>
                {/* v0.4.20: owner is determined by the entry point — admins use
                    /rules?owner_uid=X from the user management page; regular
                    users always own their own rules. */}
                {filterOwnerUid && (
                  <Alert type="info" showIcon style={{ marginBottom: 12 }}
                    title={t('creatingRuleFor').replace('{user}', userMap.get(filterOwnerUid) ?? `#${filterOwnerUid}`)}
                  />
                )}
                {renderHostHint(createGroupId)}
                <Form.Item name="listen_port" label={t('listenPort')} extra={t('listenPortHint')}><InputNumber min={1} max={65535} style={{ width: '100%' }} placeholder="auto" /></Form.Item>
                <Form.Item name="protocol" label={t('protocol')} rules={[{ required: true }]} initialValue="tcp_udp"
                  extra={isUdp(createProto) ? t('entryTransportUdpOnlyRaw') : undefined}>
                  <Select
                    options={protocolOptions}
                  />
                </Form.Item>
                {/* v0.4.20: WS/TLS tunnel hidden — public_transport always raw. */}
                <Form.Item name="public_transport" hidden initialValue="raw"><Input /></Form.Item>
                {/* v0.4.20: forward_mode always direct. */}
                <Form.Item name="forward_mode" hidden initialValue="direct"><Input /></Form.Item>
                <Form.Item name="device_group_in" label={t('inboundGroup')} rules={[{ required: true }]}>
                  <Select options={allInGroups.map(g => ({ value: g.id, label: g.name }))} placeholder={allInGroups.length ? t('select') : t('createGroupFirst')} />
                </Form.Item>
              </>),
            },
            {
              key: 'forward',
              forceRender: true,
              label: t('tabForward'),
              children: renderForwardTab(createProto),
            },
          ]} />
        </Form>
      </Modal>

      <Modal title={t('editRule')} open={editOpen} onCancel={() => setEditOpen(false)} onOk={() => editForm.submit()} okText={t('save')} cancelText={t('cancel')} width={540}>
        <Form form={editForm} onFinish={handleUpdate} onFinishFailed={onSaveFailed(setEditTab)} layout="vertical" className="rp-rule-form">
          <Tabs activeKey={editTab} onChange={(k) => setEditTab(k as RuleTab)} items={[
            {
              key: 'basic',
              label: t('tabBasic'),
              children: (<>
                <Form.Item name="name" label={t('name')}><Input /></Form.Item>
                <Form.Item name="category" label={t('category')} rules={categoryFormRules}>
                  <AutoComplete
                    allowClear
                    options={categoryAutoOptions}
                    filterOption={filterCategoryOption}
                    placeholder={t('categoryPlaceholder')}
                  />
                </Form.Item>
                {renderHostHint(editGroupId)}
                <Form.Item name="listen_port" label={t('listenPort')}><InputNumber min={1} max={65535} style={{ width: '100%' }} /></Form.Item>
                <Form.Item name="protocol" label={t('protocol')}
                  extra={isUdp(editProto) ? t('entryTransportUdpOnlyRaw') : undefined}>
                  <Select
                    options={protocolOptions}
                  />
                </Form.Item>
                {/* v0.4.20: WS/TLS tunnel hidden — public_transport always raw. */}
                <Form.Item name="public_transport" hidden initialValue="raw"><Input /></Form.Item>
                {/* v0.4.20: forward_mode always direct. */}
                <Form.Item name="forward_mode" hidden initialValue="direct"><Input /></Form.Item>
                <Form.Item name="device_group_in" label={t('inboundGroup')}><Select options={allInGroups.map(g => ({ value: g.id, label: g.name }))} /></Form.Item>
              </>),
            },
            {
              key: 'forward',
              // v1.0.9: force-render so the targets Form.List mounts even while
              // the Basic tab is active. Without this, editing only a Basic field
              // (e.g. listen_port) and submitting without opening this tab left
              // `values.targets` unregistered — handleUpdate then read it as
              // "targets cleared" and rejected with "add at least one target".
              forceRender: true,
              label: t('tabForward'),
              children: renderForwardTab(editProto),
            },
          ]} />
        </Form>
      </Modal>

      <Modal
        title={t('batchCreateRulesTitle')}
        open={batchCreateOpen}
        onCancel={closeBatchCreate}
        onOk={batchResults ? undefined : handleBatchCreate}
        okText={t('create')}
        cancelText={t('cancel')}
        confirmLoading={batchCreating}
        width={600}
        footer={batchResults ? <Button onClick={closeBatchCreate}>{t('close')}</Button> : undefined}
      >
        {!batchResults ? (
          <>
            {filterOwnerUid && (
              <Alert
                type="info"
                showIcon
                style={{ marginBottom: 12 }}
                title={t('creatingRuleFor').replace('{user}', userMap.get(filterOwnerUid) ?? `#${filterOwnerUid}`)}
              />
            )}
            <div className="rp-form-grid-2">
              <Form.Item label={t('inboundGroup')} required style={{ marginBottom: 12 }}>
                <Select
                  aria-label={t('inboundGroup')}
                  value={batchGroupId}
                  onChange={setBatchGroupId}
                  options={allInGroups.map(g => ({ value: g.id, label: g.name }))}
                  placeholder={allInGroups.length ? t('select') : t('createGroupFirst')}
                  style={{ width: '100%' }}
                />
              </Form.Item>
              <Form.Item label={t('protocol')} required style={{ marginBottom: 12 }}>
                <Select
                  aria-label={t('protocol')}
                  value={batchProtocol}
                  onChange={(v) => setBatchProtocol(v as 'tcp_udp' | 'tcp' | 'udp')}
                  options={protocolOptions}
                  style={{ width: '100%' }}
                />
              </Form.Item>
            </div>
            {renderHostHint(batchGroupId)}
            <Form.Item label={t('category')} style={{ marginBottom: 12 }}>
              <AutoComplete
                allowClear
                aria-label={t('category')}
                value={batchCategory}
                onChange={(v) => setBatchCategory(v ?? '')}
                options={categoryAutoOptions}
                filterOption={filterCategoryOption}
                placeholder={t('categoryPlaceholder')}
                style={{ width: '100%' }}
              />
            </Form.Item>
            <Form.Item label={t('batchCreateRulesLabel')} style={{ marginBottom: 6 }}>
              <TextArea
                rows={8}
                value={batchText}
                onChange={(e) => setBatchText(e.target.value)}
                aria-label={t('batchCreateRulesLabel')}
                placeholder={'HK-1 198.51.100.1:443\nJP-1 example.com:8443 20001\n[2001:db8::1]:443'}
              />
            </Form.Item>
            <Text type="secondary" style={{ display: 'block', fontSize: 12.5 }}>
              {t('batchCreateRulesHint')}
            </Text>
            {batchText.trim() !== '' && (
              <div style={{ marginTop: 8 }}>
                {batchParsed.invalid.length > 0 ? (
                  <Alert
                    type="warning"
                    showIcon
                    title={t('batchCreateRulesInvalid').replace('{lines}', batchParsed.invalid.slice(0, 5).map(i => i.line).join(', '))}
                  />
                ) : (
                  <Text type="secondary" style={{ fontSize: 12.5 }}>
                    {t('batchCreateRulesPreview').replace('{count}', String(batchParsed.entries.length))}
                  </Text>
                )}
              </div>
            )}
            {batchCreating && batchProgress && (
              <div style={{ marginTop: 8 }} aria-live="polite">
                <Text type="secondary" style={{ fontSize: 12.5 }}>
                  {t('batchCreateRulesProgress')
                    .replace('{done}', String(batchProgress.done))
                    .replace('{total}', String(batchProgress.total))}
                </Text>
              </div>
            )}
          </>
        ) : (
          <div aria-live="polite" aria-label={t('batchCreateRulesTitle')}>
            <Alert
              type={batchResults.every(r => r.ok) ? 'success' : 'warning'}
              showIcon
              style={{ marginBottom: 12 }}
              title={t('batchCreateRulesDone')
                .replace('{ok}', String(batchResults.filter(r => r.ok).length))
                .replace('{fail}', String(batchResults.filter(r => !r.ok).length))}
            />
            <div style={{ maxHeight: 300, overflowY: 'auto' }}>
              {batchResults.map((r, i) => (
                <div
                  key={i}
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    gap: 8,
                    fontFamily: 'var(--rp-font-mono)',
                    fontSize: 13,
                    lineHeight: 1.8,
                  }}
                >
                  {r.ok ? (
                    <CheckCircleFilled style={{ color: 'var(--rp-success)', flexShrink: 0 }} />
                  ) : (
                    <CloseCircleFilled style={{ color: 'var(--rp-danger)', flexShrink: 0 }} />
                  )}
                  <span>{r.text}</span>
                </div>
              ))}
            </div>
          </div>
        )}
      </Modal>

      <Modal title={t('import')} open={importOpen} onCancel={() => { setImportOpen(false); setImportText(''); setImportResults([]); }}
        onOk={importResults.length > 0 ? undefined : handleImport}
        okText={importResults.length > 0 ? t('close') : t('import')}
        cancelText={t('cancel')} width={600}
        footer={importResults.length > 0 ? <Button onClick={() => { setImportOpen(false); setImportText(''); setImportResults([]); }}>{t('close')}</Button> : undefined}
      >
        {importResults.length === 0 ? (
          <>
            <Form.Item label={t('selectInboundGroup')}>
              <Select aria-label={t('selectInboundGroup')} value={importGroupId} onChange={setImportGroupId}
                options={(isAdmin ? groups.filter(g => g.group_type === 'in') : sharedGroups)
                  .map(g => ({ value: g.id, label: `${g.name} (#${g.id})` }))}
                placeholder={t('selectDeviceGroups')} style={{ width: '100%' }} />
            </Form.Item>
            <Alert type="info" showIcon style={{ marginBottom: 12 }}
              title={t('importHint')} />
            <TextArea value={importText} onChange={e => setImportText(e.target.value)}
              rows={10} placeholder='[{"dest":["1.2.3.4:8080"],"listen_port":38446,"name":"SK5"}]' />
          </>
        ) : (
          <div style={{ maxHeight: 300, overflowY: 'auto' }} aria-live="polite" aria-label={t('import')}>
            {importResults.map((r, i) => <div key={i} style={{ fontFamily: 'var(--rp-font-mono)', fontSize: 13, lineHeight: 1.8 }}>{r}</div>)}
          </div>
        )}
      </Modal>

      <Modal
        open={batchCatOpen}
        title={t('batchSetCategoryTitle').replace('{count}', String(selectedRowKeys.length))}
        onCancel={() => { if (!batchCatSaving) setBatchCatOpen(false); }}
        onOk={handleBatchSetCategory}
        okText={t('save')}
        cancelText={t('cancel')}
        confirmLoading={batchCatSaving}
      >
        <Form.Item label={t('category')}>
          <AutoComplete
            allowClear
            aria-label={t('category')}
            value={batchCatValue}
            onChange={(v) => setBatchCatValue(v ?? '')}
            options={categoryAutoOptions}
            filterOption={filterCategoryOption}
            placeholder={t('categoryPlaceholder')}
            style={{ width: '100%' }}
          />
        </Form.Item>
        <Alert type="info" showIcon title={t('batchSetCategoryHint')} />
      </Modal>

      <Modal
        open={moveOpen} title={t('batchMoveTitle').replace('{count}', String(selectedRowKeys.length))}
        onCancel={() => setMoveOpen(false)} onOk={handleBatchMove}
        okText={t('batchMoveRun')} cancelText={t('cancel')}
        okButtonProps={{ disabled: moveTarget == null, loading: moving }}
      >
        <Form.Item label={t('batchMoveTarget')}>
          <Select
            aria-label={t('batchMoveTarget')} value={moveTarget} onChange={setMoveTarget}
            options={allInGroups.map(g => ({ value: g.id, label: `${g.name} (#${g.id})` }))}
            placeholder={t('selectDeviceGroups')} style={{ width: '100%' }}
          />
        </Form.Item>
        <Alert type="info" showIcon title={t('batchMoveHint')} />
      </Modal>

      <Modal
        open={moveResult != null} title={t('batchMoveResultTitle')}
        onCancel={() => setMoveResult(null)} footer={<Button onClick={() => setMoveResult(null)}>{t('close')}</Button>}
      >
        {moveResult && (
          <div aria-live="polite">
            <Alert
              type={moveResult.moved.length > 0 ? 'success' : 'warning'} showIcon style={{ marginBottom: 12 }}
              title={moveResult.moved.length > 0
                ? t('batchMoveDone').replace('{count}', String(moveResult.moved.length))
                : t('batchMoveNothing')}
            />
            {moveResult.occupied.length > 0 && (
              <>
                <Text strong>{t('batchMoveOccupied').replace('{count}', String(moveResult.occupied.length))}</Text>
                <div style={{ maxHeight: 200, overflowY: 'auto', margin: '6px 0 12px' }}>
                  {moveResult.occupied.map(r => (
                    <div key={r.id} className="rp-mono">#{r.id} {r.name} — :{r.listen_port}</div>
                  ))}
                </div>
              </>
            )}
            {moveResult.failed.length > 0 && (
              <>
                <Text strong>{t('batchMoveFailed').replace('{count}', String(moveResult.failed.length))}</Text>
                <div style={{ maxHeight: 200, overflowY: 'auto', margin: '6px 0 12px' }}>
                  {moveResult.failed.map(f => (
                    <div key={f.rule.id} className="rp-mono">#{f.rule.id} {f.rule.name} — {f.message}</div>
                  ))}
                </div>
              </>
            )}
            {moveResult.alreadyThere.length > 0 && (
              <Text type="secondary">{t('batchMoveAlready').replace('{count}', String(moveResult.alreadyThere.length))}</Text>
            )}
          </div>
        )}
      </Modal>

      {/* v0.4.8: rule diagnosis modal — three sections: ingress node, target
          egress, and panel dispatch summary. */}
      <Modal
        title={diagnosing ? `${t('diagnoseTitle')} · ${diagnosing.name} (#${diagnosing.id})` : t('diagnoseTitle')}
        open={!!diagnosing}
        onCancel={() => { setDiagnosing(null); setDiagnoseResult(null); }}
        footer={<Button onClick={() => { setDiagnosing(null); setDiagnoseResult(null); }}>{t('close')}</Button>}
        width={720}
      >
        {diagnoseLoading ? (
          <div style={{ textAlign: 'center', padding: 32 }} aria-live="polite" aria-busy="true"><Spin tip={t('diagnoseRunning')} /></div>
        ) : diagnoseResult ? (
          <>
            <Alert type="info" showIcon style={{ marginBottom: 16 }}
              title={t('diagnoseScopeHint')} />
            {/* v0.4.14: only the relay-node's OWN TCP diagnosis is shown — the
                node's listener status + its node→target TCP connectivity/latency.
                The latency is the node→target TCP handshake time, NOT a client
                end-to-end latency. */}
            <Typography.Title level={5}>{t('diagnoseIngress')}</Typography.Title>
            {diagnoseResult.nodes.length === 0 ? (
              <Text type="secondary">{t('diagnoseNoNodes')}</Text>
            ) : (
              <Space orientation="vertical" style={{ width: '100%' }}>
                {diagnoseResult.nodes.map((n, i) => (
                  <DiagnoseNodeRow key={i} node={n} t={t} isAdmin={isAdmin} label={diagnoseResult.node_labels?.[n.node_id]} />
                ))}
              </Space>
            )}
          </>
        ) : (
          <Text type="secondary">{t('diagnoseIdle')}</Text>
        )}
      </Modal>
    </>
  );
}

/** Render one node's diagnosis row. v0.4.15: the visible label is
 *  "分组名 · 公网IP" (or "分组名 · IP 未上报"), NEVER the raw node_id. node_id is
 *  admin-only (tooltip for troubleshooting); a regular user sees just the
 *  label. Same shape across all four statuses; the status tag + details differ. */
function DiagnoseNodeRow({ node, t, isAdmin, label: nodeLabel }: { node: NodeDiagnoseStatus; t: (k: string) => string; isAdmin: boolean; label?: string }) {
  const tableScroll = useTableScroll();
  // The admin's name for the machine, when there is one the viewer may see, goes
  // first: "HK-1 · 分组名 · 公网IP".
  const label = `${nodeLabel ? `${nodeLabel} · ` : ''}${node.group_name || '-'} · ${node.public_ip || t('diagnoseIpMissing')}`;
  const labelText = <Text strong>{label}</Text>;
  // node_id is internal — only an admin gets the troubleshooting tooltip.
  const labelWithId = isAdmin
    ? <Tooltip title={t('diagnoseNodeIdLabel') + node.node_id}>{labelText}</Tooltip>
    : labelText;
  return (
    <div>
      <Space wrap align="center">
        {labelWithId}
        {node.status === 'result' && (
          <>
            <Tag color={node.listener_running ? 'green' : 'red'}>
              {node.listener_running ? t('diagnoseListenerRunning') : t('diagnoseListenerStopped')}
            </Tag>
            {node.listen_port ? <Text type="secondary">:{node.listen_port}</Text> : null}
            {node.protocol ? <Tag>{node.protocol}</Tag> : null}
            {node.transport ? <Tag>{node.transport}</Tag> : null}
          </>
        )}
        {node.status === 'unsupported' && (
          <Text type="warning">{t('diagnoseUnsupportedPrefix')}{node.node_version}{t('diagnoseUnsupportedSuffix')}</Text>
        )}
        {node.status === 'control_channel_offline' && (
          <Text type="secondary">{t('diagnoseOffline')}</Text>
        )}
        {node.status === 'timeout' && (
          <Tag color="orange">{t('diagnoseTimeout')}</Tag>
        )}
      </Space>
      {node.status === 'result' && node.results.length > 0 && (
        <Table<DiagnoseTargetResult> size="small" pagination={false} style={{ marginTop: 8 }} scroll={tableScroll}
          dataSource={node.results} rowKey="address"
          columns={[
            { title: t('diagnoseTarget'), dataIndex: 'address', key: 'address', render: (v: string) => <span className="rp-mono">{v}</span> },
            { title: t('diagnoseOutcome'), key: 'outcome', render: (_: unknown, r: DiagnoseTargetResult) => <ProbeOutcomeTag o={r.outcome} t={t} /> },
          ]}
        />
      )}
    </div>
  );
}

function ProbeOutcomeTag({ o, t }: { o: DiagnoseTargetResult['outcome']; t: (k: string) => string }) {
  // v0.4.9: 'route_only' variant removed — diagnosis is TCP-only.
  if (o === 'timeout') return <Tag color="orange">{t('diagnoseOutcomeTimeout')}</Tag>;
  if ('reachable' in o) return <Tag color="green">{t('diagnoseOutcomeReachable')} {o.reachable.elapsed_ms}ms</Tag>;
  if ('failed' in o) return <Tag color="red">{t('diagnoseOutcomeFailed')}: {o.failed.error}</Tag>;
  return <Tag>?</Tag>;
}

function LabelWithTip({ text, tip, maxWidth = 340 }: { text: string; tip: React.ReactNode; maxWidth?: number }) {
  return (
    <span className="rp-label-with-tip">
      <span>{text}</span>
      <Tooltip title={tip} styles={{ root: { maxWidth } }}>
        <QuestionCircleOutlined aria-hidden="true" className="rp-label-tip-icon" />
      </Tooltip>
    </span>
  );
}

/** v1.2.15: the target host box also takes `host:port`. "1.2.3.4:443",
 *  "example.com:8443" or "[2001:db8::1]:443" splits on blur into the host and
 *  port boxes of the same row. A bare IPv6 address is left alone — the dest
 *  grammar needs brackets around one before a port. */
function TargetHostInput({ fieldName, value, onChange, placeholder, ariaLabel }: {
  fieldName: number;
  value?: string;
  onChange?: (e: React.ChangeEvent<HTMLInputElement>) => void;
  placeholder?: string;
  ariaLabel?: string;
}) {
  const form = Form.useFormInstance();
  const split = () => {
    const parsed = parseDest((value ?? '').trim());
    if (!parsed) return;
    form.setFieldValue(['targets', fieldName, 'host'], parsed.host);
    form.setFieldValue(['targets', fieldName, 'port'], parsed.port);
    form.validateFields([['targets', fieldName, 'port']]).catch(() => {});
  };
  return (
    <Input value={value} onChange={onChange} onBlur={split} placeholder={placeholder}
      aria-label={ariaLabel} style={{ width: '100%' }} />
  );
}

/** v1.2.15: paste many targets at once instead of one "add target" per row. */
function BulkTargetsButton({ t }: { t: (k: string) => string }) {
  const form = Form.useFormInstance();
  const [open, setOpen] = useState(false);
  const [text, setText] = useState('');
  const apply = () => {
    const current = (form.getFieldValue('targets') ?? []) as TargetRow[];
    const r = mergeBulkTargets(current, text);
    if (r.invalid.length > 0) {
      message.error(t('bulkTargetsInvalid').replace('{entries}', r.invalid.slice(0, 5).join(', ')));
      return;
    }
    form.setFieldValue('targets', r.targets);
    message.success(t('bulkTargetsAdded').replace('{added}', String(r.added)).replace('{skipped}', String(r.skipped)));
    setOpen(false);
    setText('');
  };
  return (
    <>
      <Button size="small" icon={<PlusOutlined />} onClick={() => setOpen(true)}>{t('bulkAddTargets')}</Button>
      <Modal title={t('bulkAddTargets')} open={open} onOk={apply} onCancel={() => setOpen(false)}
        okText={t('add')} cancelText={t('cancel')} destroyOnHidden>
        <Input.TextArea rows={8} value={text} onChange={(e) => setText(e.target.value)}
          placeholder={'1.2.3.4:443\nexample.com:8443\n[2001:db8::1]:443'} aria-label={t('bulkAddTargets')} />
        <Text type="secondary" style={{ display: 'block', marginTop: 8 }}>{t('bulkAddTargetsHint')}</Text>
      </Modal>
    </>
  );
}

/** v1.2.15 → v1.3.3: a rule's PROXY protocol settings, paired side by side.
 *  TCP only: on a UDP rule the controls are disabled and say why. Long prose
 *  lives in the label "?" tooltip so the modal stays compact; trusted sources
 *  appear below only once accepting is turned on. */
function ProxyProtocolFields({ proto, t }: { proto?: string; t: (k: string) => string }) {
  const form = Form.useFormInstance();
  const accept = Form.useWatch('proxy_protocol_accept', form);
  const udpOnly = proto === 'udp';
  return (
    <>
      <div className="rp-form-grid-2">
        <Form.Item
          name="proxy_protocol_send"
          label={<LabelWithTip text={t('ppSend')} tip={t('ppSendHint')} />}
          extra={udpOnly ? t('ppUdpUnsupported') : undefined}
          initialValue="off"
        >
          <Select
            disabled={udpOnly}
            style={{ width: '100%' }}
            options={[
              { value: 'off', label: t('ppOff') },
              { value: 'v1', label: t('ppV1') },
              { value: 'v2', label: t('ppV2') },
            ]}
          />
        </Form.Item>
        <Form.Item
          name="proxy_protocol_accept"
          label={<LabelWithTip text={t('ppAccept')} tip={t('ppAcceptHint')} />}
          valuePropName="checked"
          initialValue={false}
        >
          <Switch disabled={udpOnly} />
        </Form.Item>
      </div>
      {accept && !udpOnly && (
        <Form.Item
          name="proxy_protocol_trusted"
          label={<LabelWithTip text={t('ppTrusted')} tip={t('ppTrustedHint')} />}
          initialValue=""
        >
          <Input placeholder="203.0.113.7, 10.0.0.0/8" />
        </Form.Item>
      )}
    </>
  );
}
