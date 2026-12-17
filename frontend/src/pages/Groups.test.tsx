import { describe, expect, it, vi, beforeEach } from 'vitest';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const { mockGet, mockPost, mockPut, mockDelete } = vi.hoisted(() => ({
  mockGet: vi.fn(), mockPost: vi.fn(), mockPut: vi.fn(), mockDelete: vi.fn(),
}));
vi.mock('../api/client', () => ({
  default: { get: mockGet, post: mockPost, put: mockPut, delete: mockDelete },
}));
const { mockUseAuth } = vi.hoisted(() => ({ mockUseAuth: vi.fn() }));
vi.mock('../auth/useAuth', () => ({ useAuth: mockUseAuth }));

import Groups from './Groups';

const ok = <T,>(data: T) => ({ code: 0, message: 'ok', data });

function group(over: Record<string, unknown> = {}) {
  return {
    id: 1, name: 'g1', group_type: 'in', token: 'tok-'.padEnd(36, 'x'), uid: 1,
    connect_host: '1.2.3.4', port_range: '10000-65535', rate: 1.0, hidden: false,
    ...over,
  };
}

beforeEach(() => {
  mockGet.mockReset();
  mockPost.mockReset();
  mockPut.mockReset();
  mockUseAuth.mockReset();
  mockUseAuth.mockReturnValue({ isAdmin: true });
  mockGet.mockImplementation((url: string) => {
    if (url === '/groups') return Promise.resolve(ok([group()]));
    return Promise.resolve(ok([]));
  });
});

// ── A failed read reports `code: 500` with `data: null` inside a 200 response,
// so the axios success path runs. Rendering that as an empty table would tell
// an operator their groups are gone, and invite them to recreate groups that
// still exist.
describe('a database error is not an empty group list', () => {
  it('shows a load failure instead of an empty table', async () => {
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') {
        return Promise.resolve({ code: 500, message: '数据库错误', data: null });
      }
      return Promise.resolve(ok([]));
    });
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('loadFailed')).toBeInTheDocument());
    expect(screen.getByText('loadFailedRetry')).toBeInTheDocument();
  });

  it('shows a load failure when the request itself rejects', async () => {
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') return Promise.reject(new Error('network down'));
      return Promise.resolve(ok([]));
    });
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('loadFailed')).toBeInTheDocument());
  });

  it('shows no failure banner on a healthy read', async () => {
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('g1')).toBeInTheDocument());
    expect(screen.queryByText('loadFailed')).toBeNull();
  });
});

// ── v1.2.5: a monitor-only group forwards nothing and never reaches a regular
// user, so connect host / port range / rate / hidden are inert on it. The forms
// stop asking for them, and nothing inert gets written to the DB.
describe('monitor-only groups hide the forwarding fields', () => {
  it('drops the forwarding fields from the create form when the type is monitor', async () => {
    const user = userEvent.setup();
    render(<Groups />);
    await user.click(screen.getByRole('button', { name: /addGroup/i }));

    // Inbound is the default: the fields are there to begin with.
    await waitFor(() => expect(screen.getByLabelText('connectHost')).toBeInTheDocument());
    expect(screen.getByLabelText('portRange')).toBeInTheDocument();

    // Switch to monitor-only.
    await user.click(screen.getByLabelText('type'));
    await user.click(await screen.findByTitle('typeMonitor'));

    await waitFor(() => expect(screen.queryByLabelText('connectHost')).toBeNull());
    expect(screen.queryByLabelText('portRange')).toBeNull();
    expect(screen.queryByLabelText('rate')).toBeNull();
    expect(screen.getByText('monitorOnlyNoForwardTitle')).toBeInTheDocument();
  });

  it('sends empty forwarding fields rather than omitting them', async () => {
    // Hiding the Form.Items unregisters them, so they vanish from the submitted
    // values — and CreateGroupRequest declares connect_host/port_range as plain
    // String with no serde default, which turns an omission into a 422. The
    // explicit empty string is what makes creating a monitor group work at all;
    // it also guarantees a host typed before the switch is not carried over.
    const user = userEvent.setup();
    mockPost.mockResolvedValue(ok(group({ group_type: 'monitor' })));
    render(<Groups />);
    await user.click(screen.getByRole('button', { name: /addGroup/i }));

    await user.type(await screen.findByLabelText('name'), 'watch-only');
    await user.type(screen.getByLabelText('connectHost'), '9.9.9.9');

    await user.click(screen.getByLabelText('type'));
    await user.click(await screen.findByTitle('typeMonitor'));
    await user.click(screen.getByRole('button', { name: /^create$/i }));

    await waitFor(() => expect(mockPost).toHaveBeenCalled());
    const [url, body] = mockPost.mock.calls[0];
    expect(url).toBe('/groups');
    expect(body).toMatchObject({
      group_type: 'monitor', connect_host: '', port_range: '', rate: 1.0, hidden: false,
    });
  });

  it('joins several connect addresses, IPs and domain names alike, into the one stored value', async () => {
    const user = userEvent.setup();
    mockPost.mockResolvedValue(ok(group()));
    render(<Groups />);
    await user.click(screen.getByRole('button', { name: /addGroup/i }));

    await user.type(await screen.findByLabelText('name'), 'multi-node');
    await user.type(screen.getByLabelText('connectHost'), '69.165.73.45');
    await user.click(screen.getByRole('button', { name: /addConnection/ }));
    const rows = screen.getAllByLabelText('connectHost');
    expect(rows).toHaveLength(2);
    await user.type(rows[1], 'node.example.com');
    await user.click(screen.getByRole('button', { name: /^create$/i }));

    await waitFor(() => expect(mockPost).toHaveBeenCalled());
    const body = mockPost.mock.calls[0][1];
    expect(body.connect_host).toBe('69.165.73.45,node.example.com');
    expect(body).not.toHaveProperty('connect_hosts');
  });

  it('refuses a malformed address or a missing first address', async () => {
    const user = userEvent.setup();
    render(<Groups />);
    await user.click(screen.getByRole('button', { name: /addGroup/i }));
    await user.type(await screen.findByLabelText('name'), 'bad');

    await user.click(screen.getByRole('button', { name: /^create$/i }));
    expect((await screen.findAllByText('connectHostInvalid')).length).toBeGreaterThan(0);

    await user.type(screen.getByLabelText('connectHost'), '1.2.3.4:8080');
    await user.click(screen.getByRole('button', { name: /^create$/i }));
    await waitFor(() => expect(screen.getAllByText('connectHostInvalid').length).toBeGreaterThan(0));
    expect(mockPost).not.toHaveBeenCalled();
  });

  it('lets a group keep a stored value that is no longer valid, and saves nothing when untouched', async () => {
    const user = userEvent.setup();
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group({ connect_host: 'node_1.example.com' })]) : ok([])));
    mockPut.mockResolvedValue(ok(null));
    render(<Groups />);

    await user.click(await screen.findByRole('button', { name: /edit/i }));
    expect(await screen.findByDisplayValue('node_1.example.com')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /^save$/i }));
    await waitFor(() => expect(screen.queryByText('connectHostInvalid')).toBeNull());
    expect(mockPut).not.toHaveBeenCalled();
  });

  it('names a node of the group: PUT to the node, then the page is read again', async () => {
    const user = userEvent.setup();
    const node = { group_id: 1, node_id: 'abc123def456', online: true, node_version: '1.2.10', last_seen: '2026-10-30T03:18:55Z' };
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok([node]) : ok([])));
    mockPut.mockResolvedValue(ok('蓝希云 1号'));
    render(<Groups />);

    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));
    await user.click(await screen.findByRole('button', { name: 'nodeLabelEdit' }));
    const box = await screen.findByRole('textbox');
    await user.type(box, '蓝希云 1号');
    fireEvent.keyDown(box, { key: 'Enter', keyCode: 13 });
    fireEvent.keyUp(box, { key: 'Enter', keyCode: 13 });

    await waitFor(() => expect(mockPut).toHaveBeenCalledTimes(1));
    expect(mockPut).toHaveBeenCalledWith('/nodes/1/label/abc123def456', { label: '蓝希云 1号' });
    await waitFor(() => expect(mockGet.mock.calls.filter((c) => c[0] === '/nodes').length).toBeGreaterThan(1));
  });

  it('the latency switch reflects latency_enabled; toggling PUTs the flag and reads the page again', async () => {
    const user = userEvent.setup();
    const nodes = [
      { group_id: 1, node_id: 'live000001', online: true, latency_enabled: true },
      { group_id: 1, node_id: 'gone000002', online: false, latency_enabled: false },
      { group_id: 1, node_id: 'old0000003', online: true }, // an older panel's row: no flag, on
    ];
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok(nodes) : ok([])));
    mockPut.mockResolvedValue(ok(false));
    render(<Groups />);
    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));

    const switches = await screen.findAllByRole('switch', { name: 'nodeLatencyColumn' });
    expect(switches).toHaveLength(3);
    expect(switches.map((s) => s.getAttribute('aria-checked'))).toEqual(['true', 'false', 'true']);

    await user.click(switches[0]);
    await waitFor(() => expect(mockPut).toHaveBeenCalledTimes(1));
    expect(mockPut).toHaveBeenCalledWith('/nodes/1/latency/live000001', { enabled: false });
    expect(await screen.findByText('nodeLatencyOff')).toBeInTheDocument();
    await waitFor(() => expect(mockGet.mock.calls.filter((c) => c[0] === '/nodes').length).toBeGreaterThan(1));
  });

  it('turning an off node back on sends enabled: true; a failure is reported and the switch is usable again', async () => {
    const user = userEvent.setup();
    const nodes = [{ group_id: 1, node_id: 'gone000002', online: false, latency_enabled: false }];
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok(nodes) : ok([])));
    mockPut.mockResolvedValueOnce({ code: 404, message: 'status record not found', data: null });
    render(<Groups />);
    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));

    const sw = await screen.findByRole('switch', { name: 'nodeLatencyColumn' });
    await user.click(sw);
    await waitFor(() => expect(mockPut).toHaveBeenCalledWith('/nodes/1/latency/gone000002', { enabled: true }));
    expect(await screen.findByText('status record not found')).toBeInTheDocument();
    await waitFor(() => expect(sw).toBeEnabled());
  });

  it('a regular user does not get the latency switch', async () => {
    const user = userEvent.setup();
    mockUseAuth.mockReturnValue({ isAdmin: false });
    const nodes = [{ group_id: 1, node_id: 'live000001', online: true }];
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok(nodes) : ok([])));
    render(<Groups />);
    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));
    await screen.findByText('nodesInGroup', { exact: false });
    expect(screen.queryByRole('switch', { name: 'nodeLatencyColumn' })).toBeNull();
  });

  it('shows the node\'s address under its name', async () => {
    const user = userEvent.setup();
    const nodes = [
      { group_id: 1, node_id: 'aaa111', online: true, label: 'HK-1', public_ipv4: '160.79.106.22', public_ipv6: '2001:db8::5' },
      { group_id: 1, node_id: 'bbb222', online: true, public_ip: '203.0.113.9' }, // an older node: legacy field only
      { group_id: 1, node_id: 'ccc333', online: true }, // has not reported an address
    ];
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok(nodes) : ok([])));
    render(<Groups />);
    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));

    expect(await screen.findByText('160.79.106.22')).toBeInTheDocument();
    expect(screen.getByText('2001:db8::5')).toBeInTheDocument();
    expect(screen.getByText('203.0.113.9')).toBeInTheDocument();
    // The name stays editable, and an unnamed node still offers to be named.
    expect(screen.getByText('HK-1')).toBeInTheDocument();
    expect(screen.getAllByRole('button', { name: 'nodeLabelEdit' })).toHaveLength(3);
  });

  it('removes an offline node from the group; an online one has no button', async () => {
    const user = userEvent.setup();
    const nodes = [
      { group_id: 1, node_id: 'live000001', online: true, label: 'live' },
      { group_id: 1, node_id: 'gone000002', online: false, label: 'gone' },
    ];
    mockGet.mockImplementation((url: string) =>
      Promise.resolve(url === '/groups' ? ok([group()]) : url === '/nodes' ? ok(nodes) : ok([])));
    mockDelete.mockResolvedValue(ok(null));
    render(<Groups />);
    await user.click(await screen.findByRole('button', { name: /expand|展开/i }));

    const buttons = await screen.findAllByRole('button', { name: 'confirmRemoveNode' });
    expect(buttons).toHaveLength(1);
    await user.click(buttons[0]);
    const pop = (await screen.findByText('removeNodeTitle')).closest('.ant-popover') as HTMLElement;
    await user.click(within(pop).getByRole('button', { name: 'confirmRemoveNode' }));

    await waitFor(() => expect(mockDelete).toHaveBeenCalledWith('/nodes/1?node_id=gone000002'));
    expect(await screen.findByText('nodeRemoved')).toBeInTheDocument();
    await waitFor(() => expect(mockGet.mock.calls.filter((c) => c[0] === '/nodes').length).toBeGreaterThan(1));
  });

  it('leaves the stored forwarding fields alone when converting a group to monitor', async () => {
    // Wiping them would destroy what you need to convert the group back, and
    // flipping the type to look at something has to be a safe round trip.
    const user = userEvent.setup();
    mockPut.mockResolvedValue(ok(null));
    render(<Groups />);

    await user.click(await screen.findByRole('button', { name: /edit/i }));
    await user.click(await screen.findByLabelText('type'));
    await user.click(await screen.findByTitle('typeMonitor'));
    await user.click(screen.getByRole('button', { name: /^save$/i }));

    await waitFor(() => expect(mockPut).toHaveBeenCalled());
    const [, body] = mockPut.mock.calls[0];
    expect(body).toEqual({ group_type: 'monitor' });
    expect(body).not.toHaveProperty('connect_host');
    expect(body).not.toHaveProperty('port_range');
  });

  it('shows the type as a readable label, not the wire value', async () => {
    // The column rendered `group_type.toUpperCase()`, so an otherwise Chinese
    // page showed "IN" / "MONITOR". It now reuses the picker's own strings.
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') {
        return Promise.resolve(ok([group({ id: 1 }), group({ id: 4, name: 'm', group_type: 'monitor' })]));
      }
      return Promise.resolve(ok([]));
    });
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('inboundListener')).toBeInTheDocument());
    expect(screen.getByText('typeMonitor')).toBeInTheDocument();
    expect(screen.queryByText('IN')).toBeNull();
    expect(screen.queryByText('MONITOR')).toBeNull();
  });

  it('falls back to the raw type when no label exists for it', async () => {
    // A legacy or newly added type must still read, rather than rendering an
    // empty tag.
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') return Promise.resolve(ok([group({ group_type: 'chained_outbound' })]));
      return Promise.resolve(ok([]));
    });
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('chained_outbound')).toBeInTheDocument());
  });

  it('shows a dash instead of an inert port range on a monitor row', async () => {
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') {
        return Promise.resolve(ok([group({ group_type: 'monitor', port_range: '10000-65535', connect_host: '1.2.3.4' })]));
      }
      return Promise.resolve(ok([]));
    });
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('g1')).toBeInTheDocument());
    expect(screen.queryByText('10000-65535')).toBeNull();
    expect(screen.queryByText('1.2.3.4')).toBeNull();
  });
});

// ── v1.2.12: the API answers "still in use" with HTTP 200 + code 409. The old
// handler only looked for an HTTP error, so it announced the group as deleted
// while it was still there.
describe('deleting a group', () => {
  async function confirmDelete() {
    const user = userEvent.setup();
    render(<Groups />);
    await waitFor(() => expect(screen.getByText('g1')).toBeInTheDocument());
    await user.click(screen.getByRole('button', { name: 'delete' }));
    const pop = (await screen.findByText('deleteGroupConfirm')).closest('.ant-popover') as HTMLElement;
    await user.click(within(pop).getByRole('button', { name: /ok/i }));
  }

  it('shows the in-use refusal instead of claiming success', async () => {
    mockDelete.mockResolvedValue({ code: 409, message: '该分组仍被 3 条规则使用，请先迁移规则。', data: null });
    await confirmDelete();
    expect(await screen.findByText('该分组仍被 3 条规则使用，请先迁移规则。')).toBeInTheDocument();
    expect(screen.queryByText('groupDeleted')).toBeNull();
  });

  it('confirms a real deletion', async () => {
    mockDelete.mockResolvedValue(ok(null));
    await confirmDelete();
    expect(await screen.findByText('groupDeleted')).toBeInTheDocument();
  });
});

// ── v1.2.21: per-group latency monitoring, configured from the group's row ──
describe('latency monitoring on the device group page', () => {
  const config = (targets: number) => ok({
    interval_secs: 10,
    targets: Array.from({ length: targets }, (_, i) => ({
      id: i + 1, group_id: 1, name: `target ${i + 1}`, carrier: 'telecom', kind: 'tcp',
      host: `192.0.2.${i + 1}`, port: 443, sort_order: i, created_at: '',
    })),
  });

  beforeEach(() => {
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') return Promise.resolve(ok([group(), group({ id: 2, name: 'g2', token: 'tok2'.padEnd(36, 'y') })]));
      if (url === '/admin/latency/groups') return Promise.resolve(ok([{ group_id: 2, targets: 3 }]));
      if (url === '/admin/groups/2/latency/config') return Promise.resolve(config(3));
      if (url === '/admin/groups/1/latency/config') return Promise.resolve(config(0));
      return Promise.resolve(ok([]));
    });
  });

  it('every group row has a button, counting the targets it already has', async () => {
    render(<Groups />);
    const withTargets = await screen.findByTestId('latency-config-2');
    expect(withTargets).toHaveTextContent('latencyMonitor (3)');
    expect(screen.getByTestId('latency-config-1')).not.toHaveTextContent('(');
  });

  it('a regular user has no such button', async () => {
    mockUseAuth.mockReturnValue({ isAdmin: false });
    render(<Groups />);
    await screen.findByText('g1');
    expect(screen.queryByTestId('latency-config-1')).toBeNull();
    expect(mockGet).not.toHaveBeenCalledWith('/admin/latency/groups');
  });

  it('opens that group\'s configuration in a drawer, and saving updates the count', async () => {
    const user = userEvent.setup();
    mockPut.mockImplementation((_url: string, body: { interval_secs: number; targets: object[] }) =>
      Promise.resolve(ok({
        interval_secs: body.interval_secs,
        targets: body.targets.map((t, i) => ({ id: i + 1, group_id: 1, sort_order: i, created_at: '', ...t })),
      })));
    render(<Groups />);
    await user.click(await screen.findByTestId('latency-config-1'));
    await waitFor(() => expect(mockGet).toHaveBeenCalledWith('/admin/groups/1/latency/config'));
    // nothing configured yet: add one target and save
    await user.click(await screen.findByRole('button', { name: /latencyAddTarget/ }));
    const row = await screen.findByTestId('latency-row-0');
    fireEvent.change(within(row).getByLabelText('name'), { target: { value: 'Beijing' } });
    fireEvent.change(within(row).getByLabelText('latencyHost'), { target: { value: 'probe.example.com' } });
    await user.click(screen.getByTestId('latency-save'));
    await waitFor(() => expect(mockPut).toHaveBeenCalledTimes(1));
    expect(mockPut.mock.calls[0][0]).toBe('/admin/groups/1/latency/config');
    await waitFor(() => expect(screen.getByTestId('latency-config-1')).toHaveTextContent('latencyMonitor (1)'));
  });

  it('lets an admin clear one node\'s latency history from the expanded node table', async () => {
    const user = userEvent.setup();
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') return Promise.resolve(ok([group({ id: 2, name: 'g2', token: 'tok2'.padEnd(36, 'y') })]));
      if (url === '/admin/latency/groups') return Promise.resolve(ok([{ group_id: 2, targets: 3 }]));
      if (url === '/nodes') {
        return Promise.resolve(ok([
          {
            group_id: 2,
            node_id: 'node-alpha-01',
            label: 'HK-Edge',
            online: true,
            node_version: '1.3.5',
            last_seen: '2026-01-01 00:00:00',
            latency_enabled: true,
          },
        ]));
      }
      return Promise.resolve(ok([]));
    });
    mockDelete.mockResolvedValue(ok({ deleted: 12 }));

    render(<Groups />);
    await screen.findByText('g2');
    const expandBtn = document.querySelector('.ant-table-row-expand-icon') as HTMLElement;
    await user.click(expandBtn);

    const clearBtn = await screen.findByTestId('clear-node-latency-node-alpha-01');
    await user.click(clearBtn);
    const pop = (await screen.findByText('latencyClearNodeHistoryConfirm')).closest('.ant-popover') as HTMLElement;
    await user.click(within(pop).getByRole('button', { name: /latencyClearHistory/ }));

    await waitFor(() =>
      expect(mockDelete).toHaveBeenCalledWith('/admin/nodes/node-alpha-01/latency/history?group_id=2'),
    );
  });

  it('hides the clear-history button in a group that monitors no latency', async () => {
    const user = userEvent.setup();
    mockGet.mockImplementation((url: string) => {
      if (url === '/groups') return Promise.resolve(ok([group({ id: 3, name: 'g3', token: 'tok3'.padEnd(36, 'z') })]));
      if (url === '/admin/latency/groups') return Promise.resolve(ok([]));
      if (url === '/nodes') {
        return Promise.resolve(ok([
          {
            group_id: 3,
            node_id: 'node-beta-01',
            label: 'JP-Edge',
            online: false,
            node_version: '1.3.5',
            last_seen: '2026-01-01 00:00:00',
            latency_enabled: true,
          },
        ]));
      }
      return Promise.resolve(ok([]));
    });

    render(<Groups />);
    await screen.findByText('g3');
    const expandBtn = document.querySelector('.ant-table-row-expand-icon') as HTMLElement;
    await user.click(expandBtn);

    // The offline node's remove button is there, so the row has rendered.
    await screen.findByRole('button', { name: 'confirmRemoveNode' });
    expect(screen.queryByTestId('clear-node-latency-node-beta-01')).toBeNull();
  });
});
