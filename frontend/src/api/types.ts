// Shared types matching the backend (crates/shared/src/models.rs + protocol.rs).
// Keep these in sync when changing Rust structs.

export interface ApiEnvelope<T> {
  code: number;
  message: string;
  data: T | null;
}

export interface User {
  id: number;
  username: string;
  balance: string;
  plan_id: number | null;
  /** v1.0.7: replaces group_id. true = user may use all device groups. */
  all_device_groups: boolean;
  max_rules: number;
  /** @deprecated PLACEHOLDER — stored but never enforced. Do not surface in UI. */
  speed_limit: number;
  /** @deprecated PLACEHOLDER — stored but never enforced. Do not surface in UI. */
  ip_limit: number;
  traffic_used: number;
  traffic_limit: number;
  admin: boolean;
  banned: boolean;
  created_at: string;
  /** v1.0.8: plan expiry ('YYYY-MM-DD HH:MM:SS' UTC, null = no expiry). */
  plan_expire_at?: string | null;
  /** v1.0.8: admin suspension (login allowed; forwarding gated). */
  suspended?: boolean;
}

export interface ForwardRuleTarget {
  id: number;
  rule_id: number;
  host: string;
  port: number;
  position: number;
  enabled: boolean;
  created_at: string;
}

export interface RuleTargetInput {
  host: string;
  port: number;
  enabled: boolean;
}

export interface ForwardRule {
  id: number;
  name: string;
  uid: number;
  paused: boolean;
  listen_port: number;
  protocol: string;
  /** v0.4.0: user-facing ingress transport. "raw" | "ws" | "wss" | "tls_simple".
   *  Legacy "tls" is mapped to "tls_simple" on read. Replaces entry_transport. */
  public_transport?: string;
  /** v0.4.0: the transport the node listens on (derived from public_transport).
   *  "raw" | "ws" | "tls_simple". The node never receives "wss". */
  node_transport?: string;
  /** v0.4.0: forwarding topology. "direct" | "group". (v0.4.7: chain removed.) */
  route_mode?: string;
  /** v0.4.0: WS path override for ws/wss rules. Null/undefined → the node uses
   *  its built-in default ("/relay"). Only meaningful for ws/wss. */
  ws_path?: string | null;
  device_group_in: number;
  device_group_out: number | null;
  forward_mode: string;
  target_addr: string;
  target_port: number;
  targets?: ForwardRuleTarget[];
  /** v0.4.6: multi-target load-balancing strategy.
   *  "first" | "round_robin" | "failover". Defaults to "first". */
  load_balance_strategy?: string;
  /** v0.4.6: per-rule upload cap in Mbps (0 = unlimited). */
  upload_limit_mbps?: number;
  /** v0.4.6: per-rule download cap in Mbps (0 = unlimited). */
  download_limit_mbps?: number;
  /** v0.4.7: bound tunnel profile (source of transport config).
   *  null/undefined = legacy (use public_transport/ws_path). */
  tunnel_profile_id?: number | null;
  /** v1.2.0: cap on concurrent TCP connections, counted PER NODE (0 = unlimited).
   *  A rule served by 3 nodes admits up to 3x this in total. TCP only. */
  max_connections?: number;
  /** v1.2.0: restart the rule every N minutes to shed connections (0 = off).
   *  Non-zero values are floored at MIN_AUTO_RESTART_MINUTES by the API. */
  auto_restart_minutes?: number;
  /** v1.2.15: PROXY protocol header sent to the target (TCP only). */
  proxy_protocol_send?: 'off' | 'v1' | 'v2';
  /** v1.2.15: expect a PROXY protocol header from the previous relay hop. */
  proxy_protocol_accept?: boolean;
  /** v1.2.15: IPs/CIDRs allowed to send that header, comma separated; empty = any. */
  proxy_protocol_trusted?: string;
  /** Optional rule category (trimmed, max 32 chars, case-sensitive; empty = uncategorized). */
  category?: string;
  config: string;
  traffic_used: number;
  status: string;
  created_at: string;
}

/** v1.2.0: one traffic-history bucket. `bucket` is 'YYYY-MM-DD HH:00:00' UTC;
 *  the chart converts to the viewer's timezone. `billed_total` is the exact
 *  number charged against quota in that hour. */
export interface TrafficHistoryBucket {
  bucket: string;
  /** v1.2.0: the inbound line (device group) this slice belongs to. 0 =
   *  unknown — pre-column history whose rule has since been deleted. */
  group_id: number;
  /** The line's name, or "#id" once the group is deleted (the history
   *  deliberately outlives it). */
  group_name: string;
  real_upload: number;
  real_download: number;
  billed_total: number;
}

/** v1.2.4: one node's metrics for one bucket. CPU/memory are 0..1 fractions;
 *  connections is a raw count. `*_avg` is the sample-weighted mean of the
 *  bucket, `*_max` its peak — both are kept because an average alone flattens
 *  the spike that caused a stall. */
export interface NodeMetricBucket {
  /** 'YYYY-MM-DD HH:00:00' UTC — the chart converts to the viewer's timezone. */
  bucket: string;
  node_id: string;
  group_id: number;
  /** The line's name, or "#id" once the group is deleted. */
  group_name: string;
  cpu_avg: number;
  cpu_max: number;
  mem_avg: number;
  mem_max: number;
  conn_avg: number;
  conn_max: number;
}

export interface NodeMetricsResponse {
  granularity: string;
  since: string;
  buckets: NodeMetricBucket[];
  /** The admin's names for nodes, keyed `{group_id}:{node_id}`. */
  node_labels?: Record<string, string>;
}

export interface TrafficHistoryResponse {
  granularity: string;
  /** Inclusive UTC lower bound, for zero-filling leading buckets. */
  since: string;
  buckets: TrafficHistoryBucket[];
}

/** v1.2.0: notification settings as returned by the API.
 *
 *  Credentials are NEVER included — only `*_set` booleans saying whether one is
 *  stored. Submitting an empty credential means "keep the stored one", so the
 *  form can round-trip without ever holding the secret. */
export interface NotifyConfigPublic {
  enabled: boolean;
  notify_offline: boolean;
  offline_alert_secs: number;
  notify_recovery: boolean;
  notify_version_outdated: boolean;
  repeat_alert_minutes: number;
  telegram_enabled: boolean;
  telegram_chat_id: string;
  telegram_bot_token_set: boolean;
  email_enabled: boolean;
  smtp_host: string;
  smtp_port: number;
  smtp_username: string;
  smtp_password_set: boolean;
  smtp_from: string;
  smtp_to: string;
  smtp_tls: boolean;
}

export interface NotifyHistoryEntry {
  id: string;
  created_at: string;
  event: 'offline' | 'offline_reminder' | 'recovery' | 'version_outdated' | 'test' | string;
  channel: 'telegram' | 'email' | string;
  status: 'sent' | 'failed' | string;
  node_key?: string | null;
  /** The label the node has now, when it has one. */
  node_label?: string | null;
  detail: string;
}

/** v1.2.0: result of a test send. `ok: false` still arrives as HTTP 200 — the
 *  request worked, the delivery didn't, and `detail` carries the provider's own
 *  words so the operator can actually fix it. */
export interface TestNotifyResult {
  ok: boolean;
  detail: string;
}

/** Minimum offline-alert threshold in seconds. Mirrors
 *  service::notify::MIN_OFFLINE_ALERT_SECS. */
export const MIN_OFFLINE_ALERT_SECS = 60;

/** v1.2.0: a balance top-up code. `code` arrives in DISPLAY form (dashed);
 *  the backend stores it without dashes and normalizes user input, so a user
 *  may type it with or without them, in any case. */
export interface RedeemCode {
  id: number;
  code: string;
  amount: string;
  /** "unused" | "used" | "void" */
  status: string;
  used_by?: number | null;
  /** Redeemer's username, resolved server-side. Null when unused, or when the
   *  account was deleted (used_by kept as the money-in record). */
  used_by_username?: string | null;
  used_at?: string | null;
  /** null = never expires */
  expires_at?: string | null;
  batch_id: string;
  remark: string;
  created_at: string;
}

export interface ListCodesResponse {
  items: RedeemCode[];
  total: number;
}

/** v1.2.4: one of the caller's own redeem-code top-ups. `code` arrives already
 *  masked to the last group — the server never sends the full value here. */
export interface MyRedeemRecord {
  id: number;
  code: string;
  amount: string;
  used_at: string | null;
}

/** v1.2.4: one site announcement. Replaces the single announcement string that
 *  used to live in the site config. */
export interface Announcement {
  id: number;
  title: string;
  content: string;
  /** "info" | "success" | "warning" | "error". */
  kind: string;
  pinned: boolean;
  published_at: string;
  /** null = never auto-hides. */
  expires_at: string | null;
  author_id: number | null;
  /** Snapshot — survives deletion of the admin who posted it. */
  author_name: string;
}

export interface AnnouncementList {
  items: Announcement[];
  total: number;
}

/** v1.2.4: public site branding. No announcement/contact — those are behind
 *  the authenticated /user/site-notice endpoint. */
export interface PublicSite {
  site_name: string;
  subtitle: string;
}

/** v1.2.4: the signed-in half of the site config. */
export interface SiteNotice {
  contact: string;
}

/** v1.2.4: the full site config, as the admin form reads and writes it. */
export interface SiteConfig extends PublicSite, SiteNotice {
  /** Whether regular users see the admin's names for nodes (default off). */
  show_node_labels?: boolean;
}

/** v1.2.4: one recorded admin action. */
export interface AuditEntry {
  id: number;
  ts: string;
  /** Null when the actor's account was deleted or the action was automatic. */
  actor_id: number | null;
  /** Snapshot of the actor's username, stored at write time so it survives
   *  deletion of the account. */
  actor_name: string;
  action: string;
  target_type: string;
  target_id: string;
  /** Free-form context. Never contains a secret — see service::audit. */
  detail: string;
}

export interface AuditLogResponse {
  items: AuditEntry[];
  total: number;
}

export interface CreateCodesResponse {
  batch_id: string;
  /** Rows actually created — a duplicate code is skipped, not fatal. */
  created: number;
  /** The generated codes, display form, returned once at generation time. */
  codes: string[];
}

export interface RedeemResult {
  amount: string;
  balance: string;
}

/** Max codes one generation request may create. Mirrors
 *  relay_shared::models::MAX_REDEEM_BATCH. */
export const MAX_REDEEM_BATCH = 1000;

/** v1.2.0: the API's floor for a non-zero auto_restart_minutes. Mirrors
 *  relay_shared::models::MIN_AUTO_RESTART_MINUTES — the backend rejects
 *  anything between 1 and this, so the form must not offer it. */
export const MIN_AUTO_RESTART_MINUTES = 5;

/** Max length (in Unicode characters) of ForwardRule.category. Mirrors
 *  relay_shared::models::MAX_RULE_CATEGORY_LEN. */
export const MAX_RULE_CATEGORY_LEN = 32;

/** v1.2.0: one node's outcome in a restart response. */
export interface NodeRestartStatus {
  /** "restarted" = the command reached the node's live control channel.
   *  "unsupported" = node too old to understand restart_rule (upgrade it).
   *  "control_channel_offline" = no live WS connection. */
  state: 'restarted' | 'unsupported' | 'control_channel_offline';
  node_id: string;
  group_name: string;
  public_ip?: string | null;
  node_version?: string | null;
}

/** v1.2.0: POST /rules/{id}/restart. `restarted` counts nodes actually reached
 *  — it can be 0 on an otherwise successful request (all nodes old/offline), so
 *  callers must check it rather than only the envelope code. */
export interface RestartResponse {
  rule_id: number;
  restarted: number;
  nodes: NodeRestartStatus[];
  node_labels?: Record<string, string>;
}

/** v0.4.0: a tunnel profile (matches backend TunnelProfile struct). Builtin
 *  profiles (is_builtin) are read-only in the UI. */
export interface TunnelProfile {
  id: number;
  name: string;
  transport: string;
  tls_mode: string;
  ws_path: string;
  host_header: string;
  sni: string;
  cert_id: number | null;
  is_builtin: boolean;
  uid: number;
  created_at: string;
}

export interface DeviceGroup {
  id: number;
  name: string;
  group_type: string;
  token: string;
  uid: number;
  connect_host: string;
  port_range: string;
  fallback_group: number | null;
  config: string;
  /** v1.0.8: traffic billing multiplier (0.1..=100, default 1.0). Users are
   *  charged real bytes * rate; rule/user byte counters stay real. */
  rate: number;
  /** v1.0.7: hidden from regular users' shared views (node status / available
   *  lines). Admins are unaffected. */
  hidden?: boolean;
  created_at: string;
}

export interface Plan {
  id: number;
  name: string;
  max_rules: number;
  traffic: number;
  /** @deprecated PLACEHOLDER — stored but never enforced. Do not surface in UI. */
  speed_limit: number;
  /** @deprecated PLACEHOLDER — stored but never enforced. Do not surface in UI. */
  ip_limit: number;
  price: string;
  /** v1.0.8: 'data' = traffic-quota plan, 'time' = time-limited plan. */
  plan_type?: string;
  /** v1.0.8: validity in days (0 = unlimited). */
  duration_days?: number;
  /** v1.0.8: hidden from the public list + not self-purchasable. */
  hidden?: boolean;
  /** v1.0.8: buying resets traffic_used to 0. */
  reset_traffic?: boolean;
  /** v1.0.8: free-form line shown under the plan name. */
  description?: string;
  /** v1.0.9: buying grants ALL inbound groups (sets all_device_groups). */
  grant_all_groups?: boolean;
  /** v1.0.9: device groups this plan grants on purchase (when not grant_all).
   *  Populated by GET /admin/plans and the shop list; sent on create/update. */
  device_group_ids?: number[];
  /** v1.0.9: resolved names for device_group_ids (server-side). The shop shows
   *  these directly — it can't resolve ids for groups the buyer isn't
   *  authorized for yet (the shared-group list only returns visible groups). */
  device_group_names?: string[];
  /** v1.2.21: shop list only, and only on free (price 0) plans: the current
   *  user has already claimed it. Free plans can be self-claimed once. */
  claimed?: boolean;
  created_at: string;
}

/** v1.0.8: a purchase order. plan_name + price are snapshots at buy time. */
export interface Order {
  id: number;
  user_id: number;
  plan_id: number | null;
  plan_name: string;
  price: string;
  created_at: string;
}

/** One listener bind/runtime failure reported by a node. Matches the backend
 *  ListenerError struct in crates/shared/src/protocol.rs. */
export interface ListenerError {
  port: number;
  /** "tcp" | "udp" | "ws" */
  protocol: string;
  /** Human-readable reason, e.g. "Address already in use (os error 98)". */
  error: string;
}

/** One disk filesystem in a node's status (nodes after node-v1.2.9). */
export interface NodeDisk {
  mount: string;
  fs_type: string;
  total: number;
  used: number;
}

export interface NodeStatus {
  group_id: number;
  /** Per-node identity. Null/undefined for legacy single-node status rows. */
  node_id?: string | null;
  /** The admin's name for this machine (see NodeDisplayRow.label). */
  label?: string | null;
  /** Whether the panel records this node's latency (admin /nodes; false = the
   *  admin switched it off in the group's node list). Absent = on. */
  latency_enabled?: boolean;
  /** Present in the API response but not the legacy type; both Nodes and
   *  Dashboard pages render it. Optional for safety on older payloads. */
  group_name?: string;
  /** The group's panel-wide display order (see NodeDisplayRow). */
  group_sort_order?: number;
  /** relay-node binary version; missing on older nodes. */
  node_version?: string | null;
  /** v1.0.10: how the node is run — "systemd" | "docker" | "manual". Gates the
   *  one-click upgrade affordance. Missing on older nodes. */
  install_method?: string | null;
  /** v0.4.0: config-protocol version the node speaks. Missing/old →
   *  "配置协议不兼容，请升级节点". Compared against the panel's current version. */
  config_protocol_version?: number | null;
  /** v0.4.15 PR3: server-computed online flag (status_is_online, 30s window).
   *  The admin /nodes endpoint now stamps this so the frontend never recomputes
   *  an online threshold of its own. Optional for older payloads. */
  online?: boolean;
  ws_connected?: boolean | null;
  cpu: number;
  /** v1.2.13 (node-v1.2.7+): CPU model, e.g. "AMD EPYC 7B13"; null when the
   *  machine names none the node recognises. Missing on older nodes. */
  cpu_model?: string | null;
  /** v1.2.13 (node-v1.2.7+): logical CPU count. */
  cpu_cores?: number | null;
  mem: number;
  /** v1.2.14 (node-v1.2.8+): physical memory in bytes. Missing on older nodes. */
  mem_total?: number | null;
  mem_used?: number | null;
  connections: number;
  /** Admin only (node-v1.3.3+): system-wide TCP connections (Linux /proc/net/snmp CurrEstab). */
  tcp_connections?: number | null;
  /** Admin only (node-v1.3.3+): system-wide UDP sockets (Linux /proc/net/sockstat{,6} inuse). */
  udp_connections?: number | null;
  /** v0.3.2: SYSTEM uptime (since OS boot). Was process uptime before v0.3.2. */
  uptime: number;
  /** v0.3.2: relay-node process uptime (since this binary started). Optional —
   *  older nodes don't report it; renders as "-". */
  process_uptime?: number | null;
  last_seen: string;
  // --- Extended metrics (all optional; "-" is shown when missing/old node) ---
  public_ip?: string | null;
  /** v0.4.15: dual-stack public IPs. public_ipv4 falls back to public_ip for
   *  older nodes. public_ipv6 is null when the node has no IPv6. */
  public_ipv4?: string | null;
  public_ipv6?: string | null;
  /** v0.4.15: node-level GeoIP (resolved by the panel, not the node). */
  ipv4_country_code?: string | null;
  ipv4_country_name?: string | null;
  ipv6_country_code?: string | null;
  ipv6_country_name?: string | null;
  disk_total?: number | null;
  disk_used?: number | null;
  disk_usage_percent?: number | null;
  disk_mount?: string | null;
  /** Every local disk the node lists, root first (nodes after node-v1.2.9).
   *  Empty/missing on older nodes, which report only the primary disk above. */
  disks?: NodeDisk[] | null;
  upload_bps?: number | null;
  download_bps?: number | null;
  boot_upload_bytes?: number | null;
  boot_download_bytes?: number | null;
  /** v0.4.6: interface machine traffic is counted on (e.g. "eth0"). Missing on
   *  older nodes; render "-". */
  network_interface?: string | null;
  /** v0.3.6: listeners that failed to bind on the node (port in use, permission
   *  denied, etc.). Missing/empty = all listeners healthy. Older nodes don't
   *  report it; render "ok" for them. */
  listener_errors?: ListenerError[] | null;
}

export interface LoginResponse {
  token: string;
  admin: boolean;
}

/** v0.4.9: a user's view of their own account (GET /user/me). Mirrors the
 *  backend UserSelf struct — no password hash, only the fields the account
 *  page renders.
 *  v0.4.10: expanded to the full account projection — plan_id/plan_name,
 *  current_rules (owned rule count), and registered_at (renamed from
 *  created_at). must_change_password is added in PR4. */
export interface UserSelf {
  id: number;
  username: string;
  admin: boolean;
  balance: string;
  plan_id: number | null;
  plan_name: string | null;
  max_rules: number;
  current_rules: number;
  traffic_used: number;
  traffic_limit: number;
  registered_at: string;
  /** v0.4.10 PR4: when true the app redirects to the force-password-change
   *  page (only /user/me + /user/password are reachable until changed). */
  must_change_password: boolean;
  /** v1.0.8: plan expiry (null = no expiry). */
  plan_expire_at?: string | null;
  /** v1.0.8: admin suspension (login allowed; forwarding gated). */
  suspended?: boolean;
  /** v1.0.8: true when unrestricted (admin, or all_device_groups) — every
   *  inbound line is usable. False = `available_groups` lists the specific
   *  lines this user is authorized for. */
  all_groups?: boolean;
  /** v1.0.8: names of the device groups (lines) this user can currently use.
   *  Empty when `all_groups` is true or the user has no authorization. */
  available_groups?: string[];
}

/** v0.4.10 PR4: admin password reset body (PUT /admin/users/{id}/password). */
export interface ResetPasswordRequest {
  new_password: string;
  must_change_password: boolean;
}

/** v0.4.10 PR3 / v0.4.21 PR2: public registration-status response (GET /auth/registration-status). */
export interface RegistrationStatus {
  enabled: boolean;
  default_plan_id: number;
  plans: Plan[];
  default_password_change_required: boolean;
}

/** v0.4.10 PR3 / v0.4.21 PR2: admin-managed registration settings (GET/PUT /admin/settings/registration). */
export interface RegistrationSettings {
  registration_enabled: boolean;
  default_registration_plan_id: number;
  allowed_plan_ids: number[];
}

// === v0.4.8: rule diagnosis ===  === v0.4.9: TCP-only + panel→ingress probe ===

/** Outcome of probing ONE target from the node (TCP-only since v0.4.9).
 *  The old `route_only` variant (UDP route check) is gone — UDP isn't probed. */
export type TargetProbeOutcome =
  | { reachable: { elapsed_ms: number } }
  | { failed: { error: string } }
  | 'timeout';

export interface DiagnoseTargetResult {
  address: string;
  outcome: TargetProbeOutcome;
}

export interface DiagnoseResult {
  type: string;
  request_id: string;
  rule_id: number;
  node_id: string;
  /** v0.4.9: per-run challenge echoed back from the node. The backend verifies
   *  it's non-empty and matches what it sent; the UI doesn't render it. */
  challenge?: string;
  listener_running: boolean;
  listen_port: number;
  protocol: string;
  transport: string;
  results: DiagnoseTargetResult[];
}

/** One node's diagnosis view. Mirrors the backend NodeDiagnoseStatus enum
 *  (serde tag="status", rename_all snake_case; the Result variant flattens its
 *  DiagnoseResult fields onto the same object as `status`).
 *
 *  v0.4.9: `unsupported` covers nodes < 0.4.9 — they either have the diagnose
 *  feature but NOT the secure-challenge protocol (0.4.8), or have no diagnose
 *  at all (<0.4.8). The panel never sent them a probe; the UI shows
 *  "诊断协议过旧，请升级". */
/** v0.4.15: group_name + public_ip are PANEL-supplied display fields on every
 *  variant (the node's diagnose wire message is unchanged). The frontend shows
 *  "分组名 · 公网IP" as the node label; node_id stays in a tooltip only and is
 *  never rendered as a visible label. */
export type NodeDiagnoseStatus =
  | ({ status: 'result'; group_name: string; public_ip?: string | null } & DiagnoseResult)
  | { status: 'unsupported'; node_id: string; node_version: string; group_name: string; public_ip?: string | null }
  | { status: 'control_channel_offline'; node_id: string; group_name: string; public_ip?: string | null }
  | { status: 'timeout'; node_id: string; group_name: string; public_ip?: string | null };

export interface DiagnoseResponse {
  request_id: string;
  rule_id: number;
  nodes: NodeDiagnoseStatus[];
  /** The admin's names for this group's nodes, by node id — only what the
   *  caller may see. Absent from an older panel. */
  node_labels?: Record<string, string>;
}

/** v0.4.11 PR3: inbound groups owned by an admin that are available for
 *  regular users to attach their rules to. Mirrors DeviceGroup shape so the
 *  same picker component can render both. */
export interface SharedGroupSummary {
  id: number;
  name: string;
  group_type: string;
  connect_host: string;
  capabilities: string;
  region?: string | null;
  line_type?: string | null;
}

/** v0.4.13 PR2 / v0.4.14 PR1: per-NODE availability + load metrics for a shared
 *  (admin-owned) inbound group, visible to regular users. One row per node; a
 *  group with no reporting node still yields one placeholder row (node_id empty,
 *  online false, metrics null). Group metadata repeats per node row.
 *  v0.4.14: node_id and public_ip ARE exposed to regular users (product
 *  requirement). Still NEVER exposed: token, config, listener_errors, internal
 *  DB fields, install commands, cert/key material. */
export interface SharedNodeSummary {
  group_id: number;
  group_name: string;
  /** The admin's name for this machine; only present when the site setting
   *  shows node labels to users. */
  label?: string | null;
  /** The group's panel-wide display order (see NodeDisplayRow). */
  group_sort_order?: number;
  connect_host: string;
  capabilities: string;
  region?: string | null;
  line_type?: string | null;
  node_id: string;
  online: boolean;
  public_ip?: string | null;
  /** v0.4.15: dual-stack public IPs + node-level GeoIP. */
  public_ipv4?: string | null;
  public_ipv6?: string | null;
  ipv4_country_code?: string | null;
  ipv4_country_name?: string | null;
  ipv6_country_code?: string | null;
  ipv6_country_name?: string | null;
  node_version?: string | null;
  config_protocol_version?: number | null;
  connections: number;
  uptime?: number | null;
  process_uptime?: number | null;
  network_interface?: string | null;
  cpu?: number | null;
  mem?: number | null;
  disk_mount?: string | null;
  disk_usage_percent?: number | null;
  disk_used?: number | null;
  disk_total?: number | null;
  upload_bps?: number | null;
  download_bps?: number | null;
  boot_upload_bytes?: number | null;
  boot_download_bytes?: number | null;
  last_seen?: string | null;
}

/** v0.4.15 PR3: the unified row the node-status board components render. It is
 *  the loose superset of NodeStatus (admin /nodes) and SharedNodeSummary
 *  (user /nodes/shared) — every metric field is optional + nullable so BOTH
 *  source rows assign to it directly, and the components stay `any`-free.
 *
 *  Field availability differs by source (admin sees node_id, config protocol,
 *  network_interface, disk_mount, listener_errors; users get region/line_type),
 *  hence the broad optionality. `online` is always server-supplied now. */
/** v1.2.11: GET /nodes/live-rates — a node's latest pushed NIC rate (bytes/s).
 *  Only nodes with a fresh reading appear; the page keeps the status report's
 *  figure for the rest. */
export interface NodeLiveRate {
  group_id: number;
  node_id: string;
  upload_bps: number;
  download_bps: number;
}

export interface NodeDisplayRow {
  group_id: number;
  group_name?: string | null;
  /** The admin's own name for this machine ("HK-1 备用"). The admin always gets
   *  it; a regular user only when the site setting "show node labels to users"
   *  is on. Absent when the node has none. */
  label?: string | null;
  /** Whether the panel records this node's latency (admin /nodes). false hides
   *  the latency icon; absent = on. */
  latency_enabled?: boolean;
  /** The group's panel-wide display order (lower first; ties fall back to
   *  group_id). Absent for a status record whose group no longer exists. */
  group_sort_order?: number | null;
  node_id?: string | null;
  online?: boolean;
  /** v1.2.12 (admin /nodes only): whether the WS control channel is up. An
   *  online node can report over HTTP with no WS at all, and then nothing can
   *  be pushed to it. null/undefined = unknown (legacy row, or the user view). */
  ws_connected?: boolean | null;
  node_version?: string | null;
  /** v1.0.10: "systemd" | "docker" | "manual" — gates one-click upgrade. */
  install_method?: string | null;
  config_protocol_version?: number | null;
  connections?: number | null;
  tcp_connections?: number | null;
  udp_connections?: number | null;
  cpu?: number | null;
  /** v1.2.13 (admin /nodes, node-v1.2.7+): CPU model and logical CPU count. */
  cpu_model?: string | null;
  cpu_cores?: number | null;
  mem?: number | null;
  /** v1.2.14 (admin /nodes, node-v1.2.8+): physical memory in bytes. */
  mem_total?: number | null;
  mem_used?: number | null;
  uptime?: number | null;
  process_uptime?: number | null;
  last_seen?: string | null;
  public_ip?: string | null;
  public_ipv4?: string | null;
  public_ipv6?: string | null;
  ipv4_country_code?: string | null;
  ipv4_country_name?: string | null;
  ipv6_country_code?: string | null;
  ipv6_country_name?: string | null;
  disk_total?: number | null;
  disk_used?: number | null;
  disk_usage_percent?: number | null;
  disk_mount?: string | null;
  /** Every local disk (admin /nodes, nodes after node-v1.2.9). */
  disks?: NodeDisk[] | null;
  upload_bps?: number | null;
  download_bps?: number | null;
  boot_upload_bytes?: number | null;
  boot_download_bytes?: number | null;
  network_interface?: string | null;
  listener_errors?: ListenerError[] | null;
  /** Shared-group-only metadata (user view). */
  region?: string | null;
  line_type?: string | null;
}

// ── Latency monitor (v1.2.21) ──

/** One probe target of a device group (GET /admin/groups/{id}/latency/config). */
export interface LatencyTarget {
  id: number;
  group_id: number;
  name: string;
  carrier: 'telecom' | 'unicom' | 'mobile' | 'other';
  kind: 'tcp' | 'icmp';
  host: string;
  port: number | null;
  sort_order: number;
  created_at: string;
}

export interface LatencyConfig {
  interval_secs: number;
  targets: LatencyTarget[];
}

/** One bucket of a series. `avg`/`min`/`max` are null when every probe in the
 *  bucket was lost; `loss` is a percentage (0–100). `ts` is unix seconds. */
export interface LatencyPoint {
  ts: number;
  /** Mean round trip of the answered probes, leaving out slow handshakes
   *  (TCP connects of a second or more) where the node reported them. */
  avg: number | null;
  /** The same mean with every answered probe in it, slow handshakes included. */
  raw_avg?: number | null;
  min: number | null;
  max: number | null;
  /** The slowest answered probe, slow handshakes included (`max` leaves them out). */
  raw_max?: number | null;
  loss: number;
  /** Percent of the answered TCP probes that were slow handshakes, 0-100; null /
   *  absent when the data does not carry the figure (an older node, ICMP). The
   *  field keeps the name it had as "retransmit rate". */
  retrans_rate?: number | null;
}

export interface LatencySeries {
  target_id: number;
  name: string;
  carrier: LatencyTarget['carrier'];
  kind: LatencyTarget['kind'];
  points: LatencyPoint[];
}

export interface LatencySummary {
  target_id: number;
  /** The newest minute's mean (null: it lost everything, or the node never
   *  reported the target in the last 48 hours) and when it started. That minute
   *  may be old: a node that stopped reporting keeps its last one here, and the
   *  page greys it by its age (`latest_ts`, LATENCY_STALE_SECS). */
  latest: number | null;
  latest_ts: number | null;
  latest_loss: number | null;
  /** The newest minute's share of slow handshakes. */
  latest_retrans_rate?: number | null;
  /** The newest minute's mean with slow handshakes included. */
  latest_raw_avg?: number | null;
  /** Over the whole range. */
  avg: number | null;
  /** The range's mean with slow handshakes included. */
  raw_avg?: number | null;
  loss: number | null;
  /** Percent of answered TCP probes that were slow handshakes over the range. */
  retrans_rate?: number | null;
  /** The fastest answered probe of the range, and the slowest one that was not
   *  a slow handshake (every answer slow: the plain slowest); null when none
   *  was answered. */
  min?: number | null;
  max?: number | null;
  /** The slowest answered probe of the range, slow handshakes included. */
  raw_max?: number | null;
}

/** GET /admin/nodes/{node_id}/latency. The targets are those of the node's own
 *  device group. */
export interface NodeLatencyResponse {
  node_id: string;
  group_id: number;
  group_name: string | null;
  node_version: string | null;
  /** false: the node's version is older than node-v1.2.12. */
  supported: boolean;
  interval_secs: number;
  range: string;
  granularity: '1m' | '5m' | '1h';
  bucket_secs: number;
  since: number;
  until: number;
  series: LatencySeries[];
  summary: LatencySummary[];
  /** Targets this node reported it cannot probe (ICMP without privilege). */
  unsupported_targets: number[];
  /** The admin switched this node's latency monitor off: the panel no longer
   *  records it, and the series are what was stored before. */
  monitoring_off?: boolean;
}

/** GET /admin/latency/groups: a device group that has targets, and how many. */
export interface LatencyGroupCount {
  group_id: number;
  targets: number;
}

/** One node of a group on the comparison page. */
export interface GroupLatencyNode {
  node_id: string;
  /** The admin's name for the node, when it has one. */
  label: string | null;
  public_ip: string | null;
  node_version: string | null;
  /** false: the node's version is older than node-v1.2.12. */
  supported: boolean;
  /** The group's targets this node reported it cannot probe. */
  unsupported_targets: number[];
  last_seen: string | null;
}

/** One cell of the comparison table; a pair with no data has none. */
export interface GroupLatencyCell {
  node_id: string;
  target_id: number;
  /** Mean over the answered probes of the range; null when all were lost. */
  avg: number | null;
  /** The same mean with slow handshakes included. */
  raw_avg?: number | null;
  /** Percent lost over the range, 0-100. */
  loss: number;
  /** Percent of answered TCP probes that were slow handshakes; null when the
   *  data of the range does not carry the figure. */
  retrans_rate?: number | null;
  sent: number;
}

/** One node's line for the selected target. */
export interface GroupLatencySeries {
  node_id: string;
  /** The newest minute (unix seconds) the node reported for the chosen target:
   *  the real sample time of its current reading, whatever the chart's bucket.
   *  null / absent: none within the 48 hours of minute rows. */
  latest_ts?: number | null;
  points: LatencyPoint[];
}

/** GET /admin/groups/{id}/latency. */
export interface GroupLatencyResponse {
  group_id: number;
  group_name: string;
  interval_secs: number;
  range: string;
  granularity: '1m' | '5m' | '1h';
  bucket_secs: number;
  since: number;
  until: number;
  targets: LatencyTarget[];
  nodes: GroupLatencyNode[];
  matrix: GroupLatencyCell[];
  /** The target `series` is for; null when the group has none. */
  target_id: number | null;
  series: GroupLatencySeries[];
}
