import { Table, Button, Modal, Drawer, Form, Input, InputNumber, Select, Space, message, Popconfirm, Typography, Tag, Tooltip, Alert, Switch } from 'antd';
import { PlusOutlined, ReloadOutlined, CopyOutlined, EditOutlined, ClusterOutlined, CodeOutlined, ApiOutlined, SafetyCertificateOutlined, LineChartOutlined, DeleteOutlined, ClearOutlined } from '@ant-design/icons';
import { useCallback, useEffect, useState, type ReactNode } from 'react';
import api from '../api/client';
import type { ApiEnvelope, DeviceGroup, LatencyGroupCount, User, NodeStatus } from '../api/types';
import { useI18n } from '../i18n/context';
import { useTableScroll } from '../hooks/useIsMobile';
import { copyText } from '../utils/clipboard';
import { formatDateTime } from '../utils/format';
import { buildInstallCommand } from '../utils/installCommand';
import { useAuth } from '../auth/useAuth';
import ConnectHostsEditor from '../components/ConnectHostsEditor';
import LatencySettings from '../components/LatencySettings';
import { NodeLabelCell } from '../components/nodes/NodeLabelCell';
import HostSummary from '../components/HostSummary';
import { joinHosts, splitHosts } from '../utils/connectHosts';

const { Text } = Typography;

/** v1.2.5: the forwarding/visibility columns and fields that a monitor-only
 *  group has no use for. It carries no rules and never reaches a regular user,
 *  so connect host, port range, rate and hidden are all inert on it. */
function isMonitorOnly(g: { group_type: string }): boolean {
  return g.group_type === 'monitor';
}

const dash = <span style={{ color: 'var(--rp-text-tertiary)' }}>-</span>;

function isLocalhost(): boolean {
  const h = window.location.hostname;
  return h === 'localhost' || h === '127.0.0.1' || h === '::1';
}

export default function Groups() {
  const tableScroll = useTableScroll();
  const { t } = useI18n();
  const { isAdmin } = useAuth();
  const [groups, setGroups] = useState<DeviceGroup[]>([]);
  const [users, setUsers] = useState<User[]>([]);
  const [nodes, setNodes] = useState<NodeStatus[]>([]);
  const [loading, setLoading] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [editOpen, setEditOpen] = useState(false);
  const [cmdModalOpen, setCmdModalOpen] = useState(false);
  const [cmdModalContent, setCmdModalContent] = useState<{ title: ReactNode; body: ReactNode }>({ title: null, body: null });
  const [editing, setEditing] = useState<DeviceGroup | null>(null);
  // v1.2.3: node-token rotation. `rotating` is the target group; `confirmName`
  // is the typed group name that unlocks the button — rotation kicks every node
  // in the group offline until each is re-enrolled, so it must not be one
  // careless click away.
  const [rotating, setRotating] = useState<DeviceGroup | null>(null);
  const [confirmName, setConfirmName] = useState('');
  const [rotateBusy, setRotateBusy] = useState(false);
  // v1.2.21: the group whose latency monitoring is open in the drawer, and how
  // many targets each group has (shown on the button; absent = none).
  const [latencyGroup, setLatencyGroup] = useState<DeviceGroup | null>(null);
  const [latencyCounts, setLatencyCounts] = useState<Map<number, number>>(new Map());
  // The nodes whose latency switch has a request in flight (`group:node`).
  const [latencyBusy, setLatencyBusy] = useState<Set<string>>(new Set());
  // The nodes whose latency history clear has a request in flight (`group:node`).
  const [clearHistoryBusy, setClearHistoryBusy] = useState<Set<string>>(new Set());
  // See load(): a failed read must not be shown as an empty group list.
  const [loadFailed, setLoadFailed] = useState(false);
  const [createForm] = Form.useForm();
  const [editForm] = Form.useForm();

  // v1.2.5: a monitor-only group reports node status to admins and nothing
  // else — no forwarding rule is ever bound to it, and list_shared_groups
  // filters to group_type='in', so it never reaches a regular user's lines or
  // node-status page either. Connect host, port range, rate and hidden are all
  // dead for it, so the forms stop asking. Hidden rather than disabled: a
  // greyed-out field still takes up the space and sends you looking for what
  // would enable it, when the honest answer is that it does not apply at all.
  const createType = Form.useWatch('group_type', createForm) ?? 'in';
  const editType = Form.useWatch('group_type', editForm) ?? editing?.group_type;
  const createIsMonitor = createType === 'monitor';
  const editIsMonitor = editType === 'monitor';

  const load = useCallback(async () => {
    setLoading(true);
    try {
      if (isAdmin) {
        const [gRes, uRes, nRes, lRes] = await Promise.allSettled([
          api.get<unknown, ApiEnvelope<DeviceGroup[]>>('/groups'),
          api.get<unknown, ApiEnvelope<User[]>>('/admin/users'),
          api.get<unknown, ApiEnvelope<NodeStatus[]>>('/nodes'),
          api.get<unknown, ApiEnvelope<LatencyGroupCount[]>>('/admin/latency/groups'),
        ]);
        if (gRes.status === 'fulfilled' && gRes.value.code === 0) {
          setLoadFailed(false);
          setGroups(gRes.value.data || []);
        } else {
          setLoadFailed(true);
        }
        setUsers(uRes.status === 'fulfilled' && uRes.value.code === 0 ? (uRes.value.data || []) : []);
        setNodes(nRes.status === 'fulfilled' && nRes.value.code === 0 ? (nRes.value.data || []) : []);
        setLatencyCounts(
          new Map(
            lRes.status === 'fulfilled' && lRes.value.code === 0
              ? (lRes.value.data || []).map((c) => [c.group_id, c.targets])
              : [],
          ),
        );
      } else {
        const [gRes, nRes] = await Promise.allSettled([
          api.get<unknown, ApiEnvelope<DeviceGroup[]>>('/groups'),
          api.get<unknown, ApiEnvelope<NodeStatus[]>>('/nodes/shared'),
        ]);
        if (gRes.status === 'fulfilled' && gRes.value.code === 0) {
          setLoadFailed(false);
          setGroups(gRes.value.data || []);
        } else {
          setLoadFailed(true);
        }
        setUsers([]);
        setNodes(nRes.status === 'fulfilled' && nRes.value.code === 0 ? (nRes.value.data || []) : []);
      }
    } catch {
      setLoadFailed(true);
    } finally { setLoading(false); }
  }, [isAdmin]);

  useEffect(() => { load(); }, [load]);

  // ── Node helpers ──
  const nodesByGroup = useCallback((groupId: number): NodeStatus[] => {
    return nodes.filter(n => n.group_id === groupId);
  }, [nodes]);

  const nodeCount = useCallback((groupId: number) => nodesByGroup(groupId).length, [nodesByGroup]);
  const onlineCount = useCallback((groupId: number) => nodesByGroup(groupId).filter(n => n.online).length, [nodesByGroup]);

  const handleCreate = async (values: { name: string; group_type: string; connect_hosts?: string[]; port_range: string; rate?: number; hidden?: boolean; owner_uid?: number | null }) => {
    try {
      // v1.0.8: rate defaults to 1.0 on the server when omitted; send it
      // explicitly so the value the admin picked is what gets persisted.
      // The addresses are several inputs but one column: join them. The API
      // wants the key even when empty (an omitted field is a 422).
      const { connect_hosts, ...rest } = values;
      const payload = { ...rest, connect_host: joinHosts(connect_hosts ?? []), rate: values.rate ?? 1.0, hidden: values.hidden ?? false, owner_uid: values.owner_uid || undefined };
      // v1.2.5: a monitor-only group forwards nothing, so the forwarding fields
      // are neutralised explicitly.
      //
      // Not merely cosmetic: hiding the Form.Items unregisters them, so `values`
      // arrives with no connect_host/port_range at all — and CreateGroupRequest
      // declares both as plain `String` with no serde default, which makes an
      // omission a 422 rather than an empty string. Empty IS a first-class value
      // for both columns (`NOT NULL DEFAULT ''`, and resolve_auto_port_range
      // reads empty as the default pool), so send it.
      if (values.group_type === 'monitor') {
        payload.connect_host = '';
        payload.port_range = '';
        payload.rate = 1.0;
        payload.hidden = false;
      }
      const res = await api.post<unknown, ApiEnvelope<DeviceGroup>>('/groups', payload);
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(t('groupCreated'));
      setCreateOpen(false);
      createForm.resetFields();
      load();
    } catch { message.error(t('failedCreateGroup')); }
  };

  const handleEdit = (g: DeviceGroup) => {
    setEditing(g);
    editForm.setFieldsValue({ name: g.name, group_type: g.group_type, connect_hosts: splitHosts(g.connect_host).length ? splitHosts(g.connect_host) : [''], port_range: g.port_range, rate: g.rate, hidden: !!g.hidden });
    setEditOpen(true);
  };

  const handleUpdate = async (values: { name?: string; group_type?: string; connect_hosts?: string[]; port_range?: string; rate?: number; hidden?: boolean }) => {
    if (!editing) return;
    const payload: Record<string, unknown> = {};
    if (values.name !== undefined && values.name !== editing.name) payload.name = values.name;
    if (values.group_type !== undefined && values.group_type !== editing.group_type) payload.group_type = values.group_type;
    // v1.2.5: converting a group to monitor-only must leave its stored
    // forwarding fields ALONE. They do nothing while the group is a monitor,
    // but wiping them would destroy what you need to convert it back, and
    // "switch the type to look at something, switch it back" has to be a safe
    // round trip. No special case is needed here: hiding those Form.Items
    // unregisters them, so they arrive undefined and the `!== undefined` guards
    // below already skip them. Groups.test.tsx pins that round trip.
    if (values.connect_hosts !== undefined) {
      const joined = joinHosts(values.connect_hosts);
      if (joined !== joinHosts(splitHosts(editing.connect_host))) payload.connect_host = joined;
    }
    if (values.port_range !== undefined && values.port_range !== editing.port_range) payload.port_range = values.port_range;
    // v1.0.8: only send rate when it actually changed (avoid no-op 400s and
    // keep the diff-based payload pattern used for the other fields).
    if (values.rate !== undefined && values.rate !== editing.rate) payload.rate = values.rate;
    // v1.0.7: only send hidden when it actually changed.
    if (values.hidden !== undefined && values.hidden !== !!editing.hidden) payload.hidden = values.hidden;
    if (Object.keys(payload).length === 0) { setEditOpen(false); return; }
    try {
      const res = await api.put<unknown, ApiEnvelope<null>>(`/groups/${editing.id}`, payload);
      if (res.code !== 0) { message.error(res.message); return; }
      message.success(t('groupUpdated'));
      setEditOpen(false);
      load();
    } catch { message.error(t('failedUpdateGroup')); }
  };

  const handleDelete = async (id: number) => {
    // v1.2.12: "still in use" comes back as HTTP 200 + code 409, not as an
    // HTTP error, so the old catch-only check reported it as deleted.
    try {
      const res = await api.delete<unknown, ApiEnvelope<null>>(`/groups/${id}`);
      if (res.code !== 0) {
        message.error(res.message || (res.code === 409 ? t('groupInUse') : t('failedDeleteGroup')));
        return;
      }
      message.success(t('groupDeleted'));
      load();
    } catch { message.error(t('failedDeleteGroup')); }
  };

  const doCopy = async (text: string, successMsg: string) => {
    if (!text || text.length < 20) { message.error(t('copyFailed')); return; }
    const ok = await copyText(text);
    if (ok) {
      message.success(successMsg);
    } else {
      message.error(t('copyFailed'));
    }
  };

  const panelUrlRef = async (): Promise<string> => {
    try {
      const resp = await api.get<unknown, { public_panel_url?: string }>("/system/version");
      if (resp.public_panel_url) return resp.public_panel_url;
    } catch { /* ignore */ }
    return window.location.origin;
  };

  const showInstallCommand = async (g: DeviceGroup) => {
    const panelUrl = await panelUrlRef();
    const cmd = buildInstallCommand(g.token, panelUrl);
    setCmdModalContent({
      title: <span>{t('installCommandTitle')}</span>,
      body: (
        <>
          {(isLocalhost() || panelUrl.includes("127.0.0.1") || panelUrl.includes("localhost") || panelUrl.includes("0.0.0.0")) && (
            <Alert type="warning" showIcon style={{ marginBottom: 12 }} title={t('localhostWarning')} />
          )}
          <Input.TextArea value={cmd} readOnly autoSize={{ minRows: 3, maxRows: 5 }} style={{ fontFamily: 'var(--rp-font-mono)', fontSize: 12 }} />
          <div style={{ textAlign: 'right', marginTop: 8 }}>
            <Button type="primary" icon={<CopyOutlined />} onClick={() => doCopy(cmd, t('installCommandCopied'))}>
              {t('copyInstallCommand')}
            </Button>
          </div>
        </>
      ),
    });
    setCmdModalOpen(true);
  };

  /**
   * Rotate the group's node token. The backend invalidates the old token and
   * force-closes this group's live WS connections (a node that reconnected with
   * the revoked token used to fetch an empty config and tear down all its
   * listeners), so every node here is offline until re-enrolled.
   *
   * The new token is shown once, together with the ready-to-paste enrollment
   * command — this is the moment the operator needs it, and hunting for it
   * afterwards while nodes are down is the wrong time to go looking.
   */
  const handleRotateToken = async () => {
    if (!rotating) return;
    setRotateBusy(true);
    try {
      const res = await api.post<unknown, ApiEnvelope<{ token: string }>>(
        `/groups/${rotating.id}/rotate-token`,
      );
      if (res.code !== 0 || !res.data) { message.error(res.message || t('tokenRotateFailed')); return; }
      const newToken = res.data.token;
      const panelUrl = await panelUrlRef();
      const cmd = buildInstallCommand(newToken, panelUrl);
      setRotating(null);
      setConfirmName('');
      load();
      setCmdModalContent({
        title: <span>{t('tokenRotated')}</span>,
        body: (
          <>
            <Alert type="warning" showIcon style={{ marginBottom: 12 }} title={t('tokenRotatedHint')} />
            <div style={{ marginBottom: 6 }}><Text strong>{t('nodeToken')}</Text></div>
            <Input value={newToken} readOnly style={{ fontFamily: 'var(--rp-font-mono)', fontSize: 12, marginBottom: 12 }} />
            <div style={{ marginBottom: 6 }}><Text strong>{t('installCommandTitle')}</Text></div>
            <Input.TextArea value={cmd} readOnly autoSize={{ minRows: 3, maxRows: 5 }} style={{ fontFamily: 'var(--rp-font-mono)', fontSize: 12 }} />
            <div style={{ textAlign: 'right', marginTop: 8 }}>
              <Button type="primary" icon={<CopyOutlined />} onClick={() => doCopy(cmd, t('installCommandCopied'))}>
                {t('copyInstallCommand')}
              </Button>
            </div>
          </>
        ),
      });
      setCmdModalOpen(true);
    } catch {
      message.error(t('tokenRotateFailed'));
    } finally {
      setRotateBusy(false);
    }
  };

  const typeColor = (gt: string) => {
    switch (gt) {
      case 'in': return 'green';
      case 'out': return 'cyan';
      case 'monitor': return 'default';
      default: return 'default';
    }
  };

  /**
   * v1.2.5: the type column's label.
   *
   * `in` / `out` / `monitor` are wire values, not something to show an operator
   * — the column rendered `gt.toUpperCase()`, so it read "IN" / "MONITOR" on an
   * otherwise Chinese page. Reuses the same strings as the form's picker, so
   * the label an admin picked is the label the row shows back.
   *
   * An unrecognised value falls back to the raw string rather than an empty
   * tag, so a type added on the backend before its label lands still reads.
   */
  const typeLabel = (gt: string) => {
    switch (gt) {
      case 'in': return t('inboundListener');
      case 'out': return t('outboundEgress');
      case 'monitor': return t('typeMonitor');
      default: return gt;
    }
  };

  // v1.0.4: create form only shows in/monitor (no out/egress).
  // v1.0.9: the edit form uses the same set — outbound/egress groups are no
  // longer offered anywhere in the UI.
  const groupTypeOptions = [
    { value: 'in', label: t('inboundListener') },
    { value: 'monitor', label: t('typeMonitor') },
  ];

  const columns = [
    { title: t('id'), dataIndex: 'id', key: 'id', width: 60 },
    // A floor on the width: with the table's other columns the name was squeezed
    // to a few characters and wrapped one character per line.
    { title: t('name'), dataIndex: 'name', key: 'name', width: 160, ellipsis: { showTitle: true }, render: (v: string) => <Text strong>{v}</Text> },
    {
      title: t('type'), dataIndex: 'group_type', key: 'group_type',
      render: (gt: string) => <Tag color={typeColor(gt)}>{typeLabel(gt)}</Tag>,
    },
    {
      title: t('nodes'), key: 'nodes', width: 100,
      render: (_: unknown, g: DeviceGroup) => {
        const total = nodeCount(g.id);
        const online = onlineCount(g.id);
        if (total <= 0) return <span style={{ color: 'var(--rp-text-tertiary)' }}>-</span>;
        return (
          <Tag color={online > 0 ? 'green' : undefined} style={{ marginInlineEnd: 0 }}>
            <span className="rp-mono">{online}/{total}</span>
          </Tag>
        );
      },
    },
    {
      title: t('nodeToken'), dataIndex: 'token', key: 'token',
      render: (tk: string, g: DeviceGroup) => (
        <Space>
          {/* 150, not 180: with the wrapping actions this lets the table fit a
              1280px window (the ellipsis still shows ~17 characters). */}
          <Text code style={{ maxWidth: 150 }} ellipsis>{tk}</Text>
          <Tooltip title={t('copyInstallCommand')}>
            <Button size="small" type="text" icon={<CodeOutlined />} aria-label={t('copyInstallCommand')} onClick={() => showInstallCommand(g)} />
          </Tooltip>
        </Space>
      ),
    },
    // v1.2.5: these four say nothing about a monitor-only group — it forwards
    // nothing and is never shown to a user — so it reads "-" rather than a
    // stored value that looks like configuration but is inert. The value itself
    // is kept in the DB; see handleUpdate.
    { title: t('connectHost'), dataIndex: 'connect_host', key: 'connect_host', render: (v: string, g: DeviceGroup) => isMonitorOnly(g) ? dash : <HostSummary value={v} empty={dash} /> },
    { title: t('portRange'), dataIndex: 'port_range', key: 'port_range', render: (v: string, g: DeviceGroup) => isMonitorOnly(g) ? dash : <span className="rp-port-pill">{v}</span> },
    {
      // v1.0.8: billing rate. Only show a tag when it differs from 1.0 — a 1x
      // column on every row is noise. The tag color reflects the multiplier
      // direction (gold = premium line, no tag = bill-as-used).
      title: t('rate'), dataIndex: 'rate', key: 'rate', width: 80,
      render: (rate: number, g: DeviceGroup) => {
        if (isMonitorOnly(g)) return dash;
        const r = typeof rate === 'number' ? rate : 1.0;
        if (Math.abs(r - 1.0) < 1e-9) return <span style={{ color: 'var(--rp-text-tertiary)' }}>1x</span>;
        // Trim trailing zeros: 2.0 → "2x", 1.5 → "1.5x".
        const label = Number.isInteger(r) ? `${r}x` : `${r}x`;
        return <Tag color="gold">{label}</Tag>;
      },
    },
    {
      // v1.0.7: hidden flag — only tag when hidden, to keep the column quiet.
      title: t('groupHidden'), dataIndex: 'hidden', key: 'hidden', width: 80,
      render: (hidden: boolean, g: DeviceGroup) =>
        hidden && !isMonitorOnly(g) ? <Tag>{t('yes')}</Tag> : dash,
    },
    {
      // v1.2.13: no fixed width, and the buttons wrap — one line where there is
      // room, folded on a narrow window instead of pushing the page wider than
      // a 1280px laptop. (A fixed width would fold them even on a wide screen;
      // the minimum keeps a fold to two lines rather than one button each.)
      title: t('action'), key: 'action',
      render: (_: unknown, g: DeviceGroup) => (
        <Space size={0} wrap style={{ minWidth: 150 }}>
          <Button size="small" type="text" icon={<EditOutlined />} onClick={() => handleEdit(g)}>{t('edit')}</Button>
          {isAdmin && (
            <Tooltip title={t('latencyMonitorHint')}>
              <Button
                size="small"
                type="text"
                icon={<LineChartOutlined />}
                data-testid={`latency-config-${g.id}`}
                onClick={() => setLatencyGroup(g)}
              >
                {t('latencyMonitor')}
                {latencyCounts.get(g.id) ? ` (${latencyCounts.get(g.id)})` : ''}
              </Button>
            </Tooltip>
          )}
          <Tooltip title={t('rotateTokenHint')}>
            <Button
              size="small"
              type="text"
              icon={<SafetyCertificateOutlined />}
              onClick={() => { setConfirmName(''); setRotating(g); }}
            >
              {t('rotateToken')}
            </Button>
          </Tooltip>
          <Popconfirm title={t('deleteGroupConfirm')} onConfirm={() => handleDelete(g.id)}>
            <Button danger size="small" type="text">{t('delete')}</Button>
          </Popconfirm>
        </Space>
      ),
    },
  ];

  // Name one machine of a group ('' clears the name). Resolves whether it was
  // saved, so the cell can leave its edit state either way; the reason it was
  // not (too long, a control character) is the server's message.
  const handleSetNodeLabel = async (row: { group_id: number; node_id?: string | null }, label: string): Promise<boolean> => {
    if (!row.node_id) return false;
    try {
      const res = await api.put<unknown, ApiEnvelope<string | null>>(
        `/nodes/${row.group_id}/label/${encodeURIComponent(row.node_id)}`,
        { label },
      );
      if (res.code !== 0) { message.error(res.message || t('nodeLabelSaveFailed')); return false; }
      message.success(t('nodeLabelSaved'));
      load();
      return true;
    } catch {
      message.error(t('nodeLabelSaveFailed'));
      return false;
    }
  };

  // Switch one machine's latency monitor on or off. Only the panel's side: off
  // means it stops recording and showing that machine (the node may keep
  // probing), and what was stored stays. The switch is disabled while its own
  // request is in flight.
  const handleSetNodeLatency = async (n: NodeStatus, enabled: boolean) => {
    if (!n.node_id) return;
    const key = `${n.group_id}:${n.node_id}`;
    setLatencyBusy((s) => new Set(s).add(key));
    try {
      const res = await api.put<unknown, ApiEnvelope<boolean>>(
        `/nodes/${n.group_id}/latency/${encodeURIComponent(n.node_id)}`,
        { enabled },
      );
      if (res.code !== 0) { message.error(res.message || t('nodeLatencySaveFailed')); return; }
      message.success(t(enabled ? 'nodeLatencyOn' : 'nodeLatencyOff'));
      load();
    } catch {
      message.error(t('nodeLatencySaveFailed'));
    } finally {
      setLatencyBusy((s) => { const next = new Set(s); next.delete(key); return next; });
    }
  };

  const handleClearNodeLatency = async (n: NodeStatus) => {
    if (!n.node_id) return;
    const key = `${n.group_id}:${n.node_id}`;
    setClearHistoryBusy((s) => new Set(s).add(key));
    try {
      const res = await api.delete<unknown, ApiEnvelope<{ deleted: number }>>(
        `/admin/nodes/${encodeURIComponent(n.node_id)}/latency/history?group_id=${n.group_id}`,
      );
      if (res.code !== 0) {
        message.error(res.message || t('latencyClearFailed'));
        return;
      }
      const count = res.data?.deleted;
      message.success(
        count == null
          ? t('latencyHistoryCleared')
          : t('latencyHistoryClearedN').replace('{n}', String(count)),
      );
    } catch {
      message.error(t('latencyClearFailed'));
    } finally {
      setClearHistoryBusy((s) => { const next = new Set(s); next.delete(key); return next; });
    }
  };

  // Drop one machine's record from the group (after it was uninstalled, say):
  // the same call as the remove button on Node Status, so the machine leaves
  // both lists. Offered on offline rows only — a running node reports again
  // within seconds and would simply reappear.
  const handleRemoveNode = async (n: NodeStatus) => {
    try {
      const qs = n.node_id ? `?node_id=${encodeURIComponent(n.node_id)}` : '';
      const res = await api.delete<unknown, ApiEnvelope<null>>(`/nodes/${n.group_id}${qs}`);
      if (res.code !== 0) { message.error(res.message || t('nodeRemoveFailed')); return; }
      message.success(t('nodeRemoved'));
      load();
    } catch {
      message.error(t('nodeRemoveFailed'));
    }
  };

  const expandedRowRender = (g: DeviceGroup) => {
    const groupNodes = nodesByGroup(g.id);
    if (groupNodes.length === 0) {
      return (
        <div style={{ padding: '8px 0', color: 'var(--rp-text-tertiary)', fontSize: 13 }}>
          {t('noNodesInGroup')}
          <Button size="small" type="link" icon={<ApiOutlined />} style={{ marginLeft: 12 }} onClick={() => showInstallCommand(g)}>
            {t('addNode')}
          </Button>
        </div>
      );
    }
    return (
      <div style={{ padding: 4 }}>
        <div style={{ marginBottom: 8, display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
          <Text type="secondary" style={{ fontSize: 12 }}>{t('nodesInGroup')} ({groupNodes.length})</Text>
          <Button size="small" icon={<ApiOutlined />} onClick={() => showInstallCommand(g)}>{t('addNode')}</Button>
        </div>
        <Table
          dataSource={groupNodes}
          rowKey={(n: NodeStatus) => n.node_id ?? `${n.public_ipv4 ?? n.public_ip}-${n.last_seen}`}
          pagination={false}
          scroll={tableScroll}
          size="small"
          columns={[
            // The admin's name for the machine (edited right here, in this column) leads;
            // the id stays for matching it to a node's own node-id file.
            { title: t('nodeLabel'), dataIndex: 'label', key: 'label', width: 200, render: (_: unknown, n: NodeStatus) => (
              <div>
                <NodeLabelCell row={n} t={t} onSave={handleSetNodeLabel} />
                {/* The address under the name: with a dozen machines in a group the
                    name alone is not always enough to tell which box is which. */}
                <NodeAddresses node={n} />
              </div>
            ) },
            { title: 'ID', dataIndex: 'node_id', key: 'node_id', width: 120, render: (v: string | undefined) => v ? <Text code style={{ fontSize: 11 }}>{v.slice(0, 8)}...{v.slice(-4)}</Text> : '-' },
            { title: t('status'), dataIndex: 'online', key: 'online', width: 80, render: (v: boolean) => <Tag color={v ? 'green' : 'default'}>{v ? t('online') : t('offline')}</Tag> },
            { title: t('nodeVersion'), dataIndex: 'node_version', key: 'version', width: 90, render: (v: string | undefined) => v ? <span className="rp-mono" style={{ fontSize: 12 }}>{v}</span> : '-' },
            { title: t('lastSeen'), dataIndex: 'last_seen', key: 'last_seen', width: 120, render: (v: string | undefined) => <span className="rp-mono" style={{ fontSize: 12, whiteSpace: 'nowrap' }}>{formatDateTime(v)}</span> },
            ...(isAdmin ? [{
              title: t('nodeLatencyColumn'), key: 'latency_enabled', width: 100,
              render: (_: unknown, n: NodeStatus) => n.node_id ? (
                <Switch
                  size="small"
                  aria-label={t('nodeLatencyColumn')}
                  checked={n.latency_enabled !== false}
                  loading={latencyBusy.has(`${n.group_id}:${n.node_id}`)}
                  disabled={latencyBusy.has(`${n.group_id}:${n.node_id}`)}
                  onChange={(checked) => handleSetNodeLatency(n, checked)}
                />
              ) : dash,
            }] : []),
            ...(isAdmin ? [{
              title: t('actions'), key: 'remove', width: 96,
              render: (_: unknown, n: NodeStatus) => {
                const clearKey = n.node_id ? `${n.group_id}:${n.node_id}` : '';
                const clearName = n.label?.trim() || (n.node_id ? n.node_id.slice(0, 8) : '');
                return (
                  <Space size={4}>
                    {/* Only where the group monitors latency: elsewhere there is
                        no history to clear. */}
                    {n.node_id && (latencyCounts.get(n.group_id) ?? 0) > 0 && (
                      <Popconfirm
                        title={t('latencyClearNodeHistoryConfirm').replace('{name}', clearName)}
                        okText={t('latencyClearHistory')}
                        cancelText={t('cancel')}
                        okButtonProps={{ danger: true, loading: clearHistoryBusy.has(clearKey) }}
                        onConfirm={() => handleClearNodeLatency(n)}
                      >
                        <Tooltip title={t('latencyClearNodeHistory')} placement="left">
                          <Button
                            size="small"
                            type="text"
                            danger
                            icon={<ClearOutlined />}
                            loading={clearHistoryBusy.has(clearKey)}
                            disabled={clearHistoryBusy.has(clearKey)}
                            aria-label={t('latencyClearNodeHistory')}
                            data-testid={`clear-node-latency-${n.node_id}`}
                          />
                        </Tooltip>
                      </Popconfirm>
                    )}
                    {!n.online && (
                      <Popconfirm
                        title={t('removeNodeTitle')}
                        description={t('removeNodeHint')}
                        okText={t('confirmRemoveNode')}
                        cancelText={t('cancel')}
                        okButtonProps={{ danger: true }}
                        onConfirm={() => handleRemoveNode(n)}
                      >
                        <Tooltip title={t('confirmRemoveNode')} placement="left">
                          <Button size="small" type="text" danger icon={<DeleteOutlined />} aria-label={t('confirmRemoveNode')} />
                        </Tooltip>
                      </Popconfirm>
                    )}
                  </Space>
                );
              },
            }] : []),
          ]}
        />
      </div>
    );
  };

  return (
    <>
      <div className="rp-page-header">
        <h2 className="rp-page-title"><ClusterOutlined /> {t('deviceGroups')}</h2>
        <Space>
          <Button icon={<ReloadOutlined />} onClick={load}>{t('refresh')}</Button>
          <Button type="primary" icon={<PlusOutlined />} onClick={() => setCreateOpen(true)}>{t('addGroup')}</Button>
        </Space>
      </div>
      {loadFailed && (
        <Alert
          type="error"
          showIcon
          style={{ marginBottom: 12 }}
          title={t('loadFailed')}
          description={t('loadFailedRetry')}
        />
      )}
      <Table
        dataSource={groups}
        columns={columns}
        rowKey="id"
        loading={loading}
        pagination={{ pageSize: 20 }}
        scroll={tableScroll}
        expandable={{
          expandedRowRender,
          rowExpandable: () => true,
        }}
      />

      <Modal title={t('addGroup')} open={createOpen} onCancel={() => setCreateOpen(false)} onOk={() => createForm.submit()} okText={t('create')} cancelText={t('cancel')}>
        <Form form={createForm} onFinish={handleCreate} layout="vertical">
          <Form.Item name="name" label={t('name')} rules={[{ required: true }]}><Input placeholder="tokyo-node-1" /></Form.Item>
          {isAdmin && (
            <Form.Item name="owner_uid" label={t('owner')} extra={t('ownerHint')}>
              <Select allowClear placeholder={t('ownerSelf')} options={users.map(u => ({ value: u.id, label: u.username }))} />
            </Form.Item>
          )}
          {/* v1.0.4: new groups cannot be type 'out' (egress). */}
          <Form.Item name="group_type" label={t('type')} rules={[{ required: true }]} initialValue="in">
            <Select options={groupTypeOptions} />
          </Form.Item>
          {createIsMonitor ? (
            <Alert
              type="info"
              showIcon
              title={t('monitorOnlyNoForwardTitle')}
              description={t('monitorOnlyNoForwardDesc')}
            />
          ) : (
            <>
              <ConnectHostsEditor t={t} />
              <Form.Item name="port_range" label={t('portRange')} rules={[{ required: true }]} initialValue="10000-65535"><Input placeholder="10000-65535" /></Form.Item>
              {/* v1.0.8: billing rate. Users are charged real bytes × rate; the
                  rule/user byte counters keep real bytes. 1.0 = bill as used. */}
              <Form.Item name="rate" label={t('rate')} initialValue={1.0} extra={t('rateHint')} rules={[{ required: true }]}>
                <InputNumber min={0.1} max={100} step={0.1} style={{ width: '100%' }} />
              </Form.Item>
              {/* v1.0.7: hide this group from regular users' node-status / available
                  lines. Admins always see it. */}
              <Form.Item name="hidden" label={t('groupHidden')} valuePropName="checked" initialValue={false} extra={t('groupHiddenHint')}>
                <Switch />
              </Form.Item>
            </>
          )}
        </Form>
      </Modal>

      <Modal title={t('editGroup')} open={editOpen} onCancel={() => setEditOpen(false)} onOk={() => editForm.submit()} okText={t('save')} cancelText={t('cancel')}>
        <Form form={editForm} onFinish={handleUpdate} layout="vertical">
          <Form.Item name="name" label={t('name')}><Input /></Form.Item>
          <Form.Item name="group_type" label={t('type')}><Select options={groupTypeOptions} /></Form.Item>
          {editIsMonitor ? (
            <Alert
              type="info"
              showIcon
              title={t('monitorOnlyNoForwardTitle')}
              description={`${t('monitorOnlyNoForwardDesc')} ${t('monitorOnlyEditKeepsFields')}`}
            />
          ) : (
            <>
              {/* A legacy outbound group's address is a real forwarding target, so it stays
                  a single value; and what it already holds (maybe a hostname) stays valid. */}
              <ConnectHostsEditor t={t} legacy={splitHosts(editing?.connect_host)} canAdd={editType !== 'out'} />
              <Form.Item name="port_range" label={t('portRange')}><Input /></Form.Item>
              <Form.Item name="rate" label={t('rate')} extra={t('rateHint')}>
                <InputNumber min={0.1} max={100} step={0.1} style={{ width: '100%' }} />
              </Form.Item>
              <Form.Item name="hidden" label={t('groupHidden')} valuePropName="checked" extra={t('groupHiddenHint')}>
                <Switch />
              </Form.Item>
            </>
          )}
        </Form>
      </Modal>

      {/* v1.2.21: the group's latency targets and probe interval. Remounted per
          group (and on every open) so it always starts from what is saved. */}
      <Drawer
        title={latencyGroup ? `${t('latencyMonitor')} · ${latencyGroup.name}` : t('latencyMonitor')}
        open={latencyGroup !== null}
        onClose={() => setLatencyGroup(null)}
        size={760}
        destroyOnHidden
      >
        {latencyGroup && (
          <LatencySettings
            key={latencyGroup.id}
            groupId={latencyGroup.id}
            copySources={groups
              .filter((g) => g.id !== latencyGroup.id && (latencyCounts.get(g.id) ?? 0) > 0)
              .map((g) => ({ id: g.id, name: g.name, targets: latencyCounts.get(g.id) ?? 0 }))}
            onSaved={(count) => setLatencyCounts((cur) => {
              const next = new Map(cur);
              if (count > 0) next.set(latencyGroup.id, count); else next.delete(latencyGroup.id);
              return next;
            })}
          />
        )}
      </Drawer>

      <Modal title={cmdModalContent.title} open={cmdModalOpen} onCancel={() => setCmdModalOpen(false)} footer={null} width={580}>
        {cmdModalContent.body}
      </Modal>

      {/* v1.2.3: rotate confirmation. Deliberately heavier than a Popconfirm —
          this disconnects every node in the group until each one is manually
          re-enrolled, so it states the node count and requires the group name
          to be typed. */}
      <Modal
        title={t('rotateTokenConfirmTitle')}
        open={!!rotating}
        onCancel={() => { setRotating(null); setConfirmName(''); }}
        onOk={handleRotateToken}
        okText={t('rotateTokenConfirmOk')}
        cancelText={t('cancel')}
        confirmLoading={rotateBusy}
        okButtonProps={{ danger: true, disabled: confirmName.trim() !== (rotating?.name ?? '') }}
      >
        {rotating && (
          <>
            <Alert
              type="warning"
              showIcon
              style={{ marginBottom: 12 }}
              title={t('rotateTokenWarnTitle').replace('{count}', String(nodeCount(rotating.id)))}
              description={t('rotateTokenWarnDesc')}
            />
            <div style={{ marginBottom: 6 }}>
              {t('rotateTokenTypeName').replace('{name}', rotating.name)}
            </div>
            <Input
              value={confirmName}
              onChange={(e) => setConfirmName(e.target.value)}
              placeholder={rotating.name}
              autoComplete="off"
            />
          </>
        )}
      </Modal>
    </>
  );
}

/** A node's public address(es), small and grey under its name: IPv4 first, then
 *  IPv6 when it has one. Nothing when the node has not reported an address yet. */
function NodeAddresses({ node }: { node: { public_ipv4?: string | null; public_ip?: string | null; public_ipv6?: string | null } }) {
  const addrs = [node.public_ipv4 ?? node.public_ip, node.public_ipv6].filter((a): a is string => !!a);
  if (addrs.length === 0) return null;
  return (
    <div className="rp-mono" style={{ fontSize: 11, lineHeight: '16px', color: 'var(--rp-text-tertiary)' }}>
      {addrs.map((a) => <div key={a}>{a}</div>)}
    </div>
  );
}
