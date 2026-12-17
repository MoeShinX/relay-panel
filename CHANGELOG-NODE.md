# Changelog — relay-node

All notable changes to the **relay-node** binary are documented here. This is a
SEPARATE changelog from `CHANGELOG.md` (which covers the panel + cross-cutting
features): panel and node release on independent version tracks (`node-vX.Y.Z`
tags vs panel `vX.Y.Z` tags), so each has its own history. A node release's
GitHub Release body is extracted from this file by
`scripts/extract-changelog.sh <version> CHANGELOG-NODE.md`.

The format is based on [Keep a Changelog](https://keepachangelog.com/).

---

## [Unreleased]

## [1.3.6] - 2026-12-17

Runs against any current panel (still protocol version 4); the panel does not
need updating for these changes.

### Fixed

- **Reconnecting to the panel could stay slow for good**: after a few dropped
  control connections the node waited 30 seconds before every later reconnect,
  even after long healthy stretches. The wait now goes back to 1 second once a
  connection has stayed up for 15 seconds, and each wait varies by up to ±25%,
  so a fleet does not reconnect all at once when the panel restarts.
- **`PANEL_URL` with an upper-case scheme** (`HTTPS://...`): status reports
  already worked, but the control connection was built from a broken address
  and never connected, so config pushes, diagnosis and remote upgrades did not
  reach the node. It now connects like a lower-case URL.

### Changed

- **Disk usage is re-read once a minute** instead of on every status report,
  so ZFS hosts no longer run `zfs get` every 10 seconds. The panel's disk
  figures may lag by up to a minute.
- Internal: UDP sessions record activity without taking a write lock on every
  packet, and the node checks the message type of diagnose and upgrade
  commands before acting on them.

## [1.3.5] - 2026-12-08

Runs against any current panel (still protocol version 4); the panel does not
need updating for these changes.

### Changed

- **Rate-limit waits are spread out**: connections waiting on the same rule's
  bandwidth limit all computed the same wake-up time, so they woke together and
  all but one went straight back to sleep. Each wait now runs a random 0-20%
  longer, which spreads the wake-ups. The configured limits are unchanged.
- **Installer**: the `UDP_MAX_SESSIONS` note in a new `relay-node.env` now
  states the real default (30720 with the service's `LimitNOFILE=65536`) and
  that the setting can only lower the cap; to allow more sessions, raise
  `LimitNOFILE`.

## [1.3.4] - 2026-12-03

Runs against any current panel (still protocol version 4); the panel does not
need updating for these fixes.

### Fixed

- **ZFS pools read as nearly empty**: a pool whose data lives in child
  datasets (for example everything under `tank/wap`, nothing in `tank`
  itself) showed only the top dataset's own data, such as 1 MB of 39 TB. A ZFS
  pool is now sized as a whole: from `zfs get used,available <pool>` when the
  `zfs` command is there (the same figures as `zfs list`, snapshots
  included), otherwise by adding up its mounted datasets plus the free space
  they share. Other filesystems are unchanged.
- **One UDP client could stall every other client on the same port**: a new
  UDP client's target lookup and connect ran inside the port's single receive
  loop, so a slow or hanging DNS lookup held up everyone else on that port;
  likewise a client over its rule's upload limit made the loop wait. Setting
  up a new UDP session now happens off the receive loop (at most 256 at a time
  per port, one per client address), its DNS lookup gives up after 5 seconds
  and moves on to the next target, and the loop never waits on the limiter.
- **Rate-limit bookkeeping after dropped connections**: a connection that
  closed while waiting for its turn under a rule's bandwidth limit could leave
  debt behind that slowed the rule's other connections. Waiting now happens
  before the bytes are charged, in steps of at most 250 ms, so nothing is
  charged for data that was never sent.
- **TCP forwarding could drop a connection on an interrupted system call**
  (Linux zero-copy path): `splice` now retries on `EINTR`.

### Changed

- **UDP packets over a rule's upload limit are dropped** instead of queued,
  as a router would. UDP packets a new client sends while its session is
  still being set up (usually a few milliseconds) are dropped too.

## [1.3.3] - 2026-11-28

Runs against any current panel (still protocol version 4). The host TCP/UDP
counts show in panel v1.3.6 and later.

### Added

- **Host-level TCP/UDP connection counts (Linux only)**: status reports now
  carry optional `tcp_connections` (from `/proc/net/snmp` `Tcp: CurrEstab`,
  covering IPv4 and IPv6 established/close-wait TCP connections) and
  `udp_connections` (from `/proc/net/sockstat` `UDP: inuse` +
  `/proc/net/sockstat6` `UDP6: inuse`, covering open IPv4 and IPv6 UDP sockets
  such as NTP/DNS and active UDP sessions) alongside `active_connections`
  (relay forwarded connections). Additive fields — no config-protocol version
  bump, and older panels ignore them.

## [1.3.2] - 2026-11-26

Runs against any current panel (still protocol version 4). Upgrade nodes that
run on a CPU without AVX2.

### Fixed

- **The amd64 node runs again on CPUs without AVX2** (for example Intel Ivy
  Bridge and older). node-v1.2.13 to node-v1.3.1 were compiled on a build
  machine whose compiler targets newer CPUs and stop with "invalid opcode" on
  such hosts; node-v1.2.12 and older are not affected. Release builds now pin
  the build machine and the CPU baseline, and the binary is started on an
  emulated CPU without AVX before it can ship.

## [1.3.1] - 2026-11-24

Runs against any current panel (still protocol version 4). The version jumps
from 1.2.14 to 1.3.1 to line up with the panel's 1.3 series; no release was
skipped. Check the `UDP_MAX_SESSIONS` note below if you set it.

### Added

- Optional `TCP_USER_TIMEOUT_MS` environment variable (Linux only, default `0` = disabled, clamped to `10000..=600000` when non-zero) to reap half-open forwarded TCP connections whose transmitted data goes unacknowledged.
- Startup `INFO` summary logging the resolved node-wide fd budget (`nofile`, `reserve`, `budget`, `tcp_max_connections`, `udp_max_sessions`), and a gentle `INFO` notice (printing only the host name, never credentials or full URL) suggesting HTTPS when `PANEL_URL` points to a non-loopback plaintext `http://` host.

### Changed

- Outbound TCP dialing with `OUTBOUND_BIND_IPV4` now tries every resolved IPv4 address in order before falling back to IPv6 addresses, instead of only trying the first resolved address.
- Per-address TCP dial attempts now share the single-target 5-second budget so a stalled first address cannot starve later addresses, and multi-target failover enforces a 12-second total dial budget per connection.
- UDP forwarding now holds a lock-free per-listener traffic counter handle instead of acquiring the global counter lock on every datagram, reducing lock contention under high packet rates while preserving exact traffic accounting across reporting cycles and rule deletion.
- **Shared node-wide file descriptor budget (new node-level TCP cap):** TCP and UDP now draw from one shared fd budget (`reserve = clamp(nofile/8, 256, 4096)` stays free for listeners, panel reporting, and DNS; `budget = nofile - reserve`). TCP has no fixed sub-share and may use the full `budget` (under the installer's default `LimitNOFILE=65536`, `budget = 61,440` fds = up to 10,240 concurrent Linux splice unlimited connections at 6 fds/conn, or 30,720 rate-limited connections at 2 fds/conn when UDP is idle; optional `TCP_MAX_CONNECTIONS` can tighten this further). UDP stays capped at half of `budget` (30,720 sessions under `LimitNOFILE=65536`).
  - **Refusal logs:** When the budget is reached, new TCP connections are closed immediately with a rate-limited `WARN` log (`TCP node fd budget reached (budget=... fds, tcp_max_connections=...); refused ... connection(s) ... Raise LimitNOFILE if this is expected traffic.`), and new UDP sessions drop the datagram with `WARN` (`UDP node fd budget reached (udp_max_sessions=..., shared budget=... fds); refused ... new session(s) ... Raise LimitNOFILE.`).
  - **How to raise the limit:** Increase `LimitNOFILE` for the `relay-node` service (for example, `systemctl edit relay-node` with `[Service]` / `LimitNOFILE=1048576`, followed by `systemctl daemon-reload && systemctl restart relay-node`). The node automatically raises its soft limit up to the hard limit (capped at 1,048,576) at startup.
  - **`UDP_MAX_SESSIONS` tighten-only behavior:** Previously `UDP_MAX_SESSIONS` could be set higher than the default fd-derived cap; it can now only tighten below the safe `budget / 2` cap. Existing deployments configured with a larger `UDP_MAX_SESSIONS` value will be clamped back to `budget / 2` with a startup warning until `LimitNOFILE` is raised.

### Fixed

- After a rule was deleted, a UDP reply still in flight could put the deleted
  rule back into the next traffic report, and the panel then rejected that whole
  report. Late bytes of a deleted rule are now dropped.

## [1.2.14] - 2026-11-22

Runs against any current panel (still protocol version 4). The loopback guard
below needs panel 1.2.25 or newer to switch it on; with an older panel the node
behaves as before.

### Security

- For a regular user's rule the node now refuses to connect to a loopback or
  link-local address, also when the target is a domain name that resolves to
  one. The check runs on the resolved address before every TCP and UDP
  connection and in rule diagnostics. Administrators' rules are not restricted.

### Changed

- When the panel rejects the node's token (HTTP 401 / 403) while fetching the
  configuration, the node keeps forwarding with its cached configuration and
  retries every five minutes instead of every few seconds; the WebSocket closes
  the same way.
- A "config changed" message over the WebSocket now re-fetches the configuration
  in place instead of reconnecting the socket, and is recognised by its message
  type only.
- All requests to the panel share one HTTP client with a five-second connect
  timeout; the DNS cache holds at most 4096 names; expired UDP sessions are
  swept once per node instead of once per listener.

## [1.2.13] - 2026-11-21

### Changed

- The latency monitor counts TCP probes whose handshake finished only after one
  second or more (a retransmitted SYN) separately and reports how many there
  were, their total time and the slowest handshake that was not one, so the
  panel can leave them out of the average and the maximum and show a retransmit
  rate. Round-trip sums, minimum and maximum are unchanged, so an older panel
  keeps working as before. ICMP probes are not affected.

## [1.2.12] - 2026-11-15

Runs against any current panel (still protocol version 4). The feature below
needs panel 1.2.21 or newer to be configured; an older panel simply never
sends the targets, so the node probes nothing.

### Added

- **Latency monitor.** When the panel sends a list of targets (the ones set for
  the node's device group), the node probes
  each one every few seconds (the interval is the group's setting, 5–60 s) and
  reports the latency and packet loss to the panel, one summary per target and
  whole minute, in its normal status report. TCP targets are timed by the
  connect handshake, which is closed straight away; ICMP targets get an echo
  request. At most 8 probes run at once with a 3-second timeout, outside the
  forwarder, so they count no traffic, no connection and no rate. Domain names
  are resolved every 10 minutes at most, IPv4 first. Minutes that could not be
  reported are kept (5 at most) and sent again with the next report. With no
  targets the node probes nothing.
  ICMP needs an ICMP socket: the node tries an unprivileged ping socket, then
  a raw socket, so it works when the node runs as root. In a container without
  `NET_RAW` it cannot, and the node tells the panel so instead of reporting
  100% loss; TCP targets are unaffected.

### Fixed

- **A debug log line could crash the control channel.** With the log level set
  to debug, the node shortened each text message it received to 100 bytes for
  the log by cutting at a fixed byte offset. When that offset landed inside a
  multi-byte character (any Chinese text, for example) the cut panicked, and
  the WebSocket task died and was not restarted. The cut now always falls on a
  character boundary.
- **A crash while saving the config cache could leave the node unable to start
  its listeners.** `config-cache.json` was rewritten in place, so a crash or
  power loss mid-write left a truncated file; a node restarted while the panel
  was unreachable then found no usable cache and started nothing, which is the
  one situation the cache exists for. It is now written to a temporary file in
  the same directory, flushed to disk, and renamed over the old one, so the
  previous good copy is kept until the new one is complete.
- **One source address can no longer fill the UDP session limit.** Every new
  source address and port opens a session with its own socket and a 64 KB
  reply buffer, so a single machine sending one packet from many source ports
  could use up the node's session limit (32768 under the installer's service
  settings). A small-memory VPS could run out of memory, and once the limit
  was full no other UDP rule could open a session. Each source address, across
  all rules on the node, is now limited to 1024 concurrent UDP sessions (an
  IPv6 source counts per /64, an IPv4-mapped IPv6 address as its IPv4
  address). Beyond that, new sessions from that address are refused and its
  existing sessions carry on; the log warns at most once every 10 seconds.
  Set `UDP_MAX_SESSIONS_PER_IP` in `relay-node.env` if many real clients share
  one address (a campus or carrier NAT in front of a game server, say).

## [1.2.11] - 2026-11-02

Runs against any current panel (still protocol version 4). Upgrade only if you
want used space to match `df`; panel 1.2.20 already hides the small partitions
that older nodes report.

### Fixed

- **Used space now matches `df`.** The node counted a disk's used space as
  "total minus what an ordinary user can still write", which includes the space
  a filesystem keeps back for root (5% on a default ext4). An empty 12 GB disk
  showed 0.62 GB in use, an empty 4 TB data disk about 200 GB, and after you
  deleted everything on a disk that much stayed on the page. Used is now the
  blocks that are not free, as `df` shows it, for `/` and every other disk
  alike (they used to be worked out two ways). Block counts are read in the
  filesystem's own fragment size.

### Changed

- **The disk list shows disks, not every partition.** Besides `/`, a filesystem
  is listed only when it is at least 10 GiB: a 20 GB system disk and a 100 GB
  data disk, not a recovery partition or the many 9.75 GB volumes a container
  host mounts. `/` is always listed, whatever its size.

## [1.2.10] - 2026-10-24

Runs against any current panel (still protocol version 4). Panel 1.2.16 and
later show the extra disks; an older panel ignores them and shows the system
disk as before.

### Added

- **Reports every local disk, not just `/`.** The node reads
  `/proc/self/mountinfo` and lists the real disk filesystems — ext2/3/4, xfs,
  btrfs, zfs, f2fs, jfs, reiserfs, bcachefs, ntfs/ntfs3, exfat (and ntfs-3g on
  a block device), and vfat outside `/boot` — with their size and use, `/`
  first. tmpfs, overlay, squashfs, network and FUSE mounts, read-only loop
  images and anything under `/boot` are left out; a disk mounted twice (bind
  mounts, btrfs subvolumes, ZFS datasets of one pool) is listed once, under
  its shortest mount path; at most 16 are sent. The existing system-disk
  figures are unchanged. A disk that hangs on being read cannot stall the
  report or pile up threads: one collection runs at a time and reports carry
  the last finished list meanwhile. A node in Docker only sees the container's
  mounts.

### Changed

- **Installing and upgrading nodes on servers in mainland China.** The node
  installer and the one-click self-upgrade now switch to accelerated downloads
  on their own when GitHub is slow or unreachable. Nothing to configure;
  servers that reach GitHub fine behave as before.

---

## [1.2.9] - 2026-10-22

Runs against any current panel (still protocol version 4). Needed for PROXY
protocol, which panel 1.2.15+ refuses to turn on for a group until every node
in it runs this release; nodes that do not use it lose nothing by waiting.

### Added

- **PROXY protocol (v1 and v2), per rule, TCP only** (panel 1.2.15+). With
  "send" on, the node writes the header to the target before any client
  byte: the real client and the address it dialled. With "accept" on, the
  node reads a header (v1 or v2, assembled across reads, at most 5 s) from
  the start of each inbound connection, from a trusted source when sources
  are set, takes the client from it, and forwards only what follows; a
  connection without a valid header is closed and never reaches the target.
  Client bytes that arrived with the header are forwarded first and billed
  as usual; the header itself is not billed. Mixed address families go out
  as IPv6 with the IPv4 side mapped. Changing the setting restarts the
  rule's listener without dropping live connections.

## [1.2.8] - 2026-10-20

Runs against any current panel (still protocol version 4). Worth taking on
nodes whose rules forward UDP to an IPv6 target, which only now works. The
node also reports its memory in bytes, which panel 1.2.14+ shows; older
panels ignore it.

### Added

- **The node reports its memory in bytes**, total and in use (the two
  figures the percentage it already sends is the ratio of), for the panel's
  tooltip and detail drawer (panel 1.2.14+; older panels ignore them).

### Fixed

- **UDP rules can forward to an IPv6 target.** Every outbound UDP socket was
  IPv4, so a session to an IPv6 address — or to a domain whose first address
  is IPv6 — could never connect, and the log said only "no reachable target".
  An IPv4-only entry in front of an IPv6-only line therefore carried TCP but
  not UDP. The session socket now follows the target's address family. An
  IPv6 target ignores `OUTBOUND_BIND_IPV4` / `OUTBOUND_INTERFACE`, as TCP
  always has. On a host without IPv6 such a target counts as unreachable, so
  a rule with an IPv4 standby fails over to it.

## [1.2.7] - 2026-10-10

Runs against any current panel (still protocol version 4). The node now
reports its CPU model and core count, which panel 1.2.13+ shows in the node
detail drawer; older panels ignore them. Nothing else changed, so there is no
need to hurry: upgrade when convenient.

### Added

- **The node reports its CPU model and core count**, for the panel's node
  detail drawer (panel 1.2.13+; older panels ignore them). Read once from
  `/proc/cpuinfo` at startup. Most arm64 kernels name no model there, so the
  common cloud ARM cores (Neoverse N1/N2/V1/V2, Cortex-A5x/A7x, Ampere-1) are
  recognised from their part codes; an unrecognised one is sent as just its
  vendor, or not at all.

## [1.2.6] - 2026-10-04

Runs against any current panel (still protocol version 4). Traffic reports now
carry a batch id, which panel 1.2.12+ uses to bill a re-sent report once; older
panels ignore it.

Worth taking on nodes with a shaky link to the panel: a stuck control-channel
handshake now retries on its own, and an unanswered report no longer stalls
the node. Nodes installed with `-s <name>` should re-run their install command
once, to get the corrected `start.sh`.

### Fixed

- **A WebSocket handshake that never answers no longer stalls the control
  channel forever.** The connect step — TCP, TLS and HTTP upgrade — had no
  timeout. The heartbeat protects a connection only once it is established, so
  when a middlebox accepted the TCP connection and then dropped everything, the
  node waited on the handshake indefinitely: nothing logged, nothing retried.
  One node spent five days that way, forwarding and reporting normally over
  HTTP while unreachable for remote upgrade. The handshake now gives up after
  15 s, logs why, and retries on the normal backoff.

- **Status and diagnosis reports can no longer hang the node.** Neither HTTP
  call had a timeout, and the status report runs in the main report loop: one
  unanswered request would have stopped the node reporting altogether. Both
  now give up after 15 s. (Traffic reports get a timeout together with
  re-send deduplication, which is what makes giving up on one safe.)

- **UDP sessions no longer leak.** When an idle UDP session expired, only its
  table entry was dropped: the task reading the target's replies kept the
  session's socket and waited forever if the target never answered again. On
  a busy UDP rule this piled up one task and one file descriptor per idle
  client until the node ran out of descriptors. Expiring a session now stops
  its reader at once — also while it is waiting on the rule's rate limit, when
  it used to hold on until the wait ended and then still forward the reply —
  and removing or restarting a UDP rule releases all of its sessions (and the
  rule's cleanup task, which also used to live on).

- **A late error on an expired UDP session could cut off the client's new
  one.** The old session's reader removed "the session for this client" when
  its socket failed — by then possibly the replacement session. It now only
  removes its own.

- **Nodes installed with `-s <name>` ran from the default instance's
  directory.** The generated `start.sh` always changed into `/opt/relay-node`
  and read its `relay-node.env`, and the node kept its id and config cache
  there whenever that directory existed — so a second instance on the same
  host shared the first one's node id and showed up as the same node. Each
  instance now uses its own `/opt/<name>`. Re-run the install command for the
  instance to get the new `start.sh`; the default `relay-node` instance keeps
  its files where they are.

- **A traffic report the panel did not answer is re-sent unchanged, so it is
  never billed twice.** A report that got no definite answer (timeout, dropped
  connection, proxy error) used to be folded into the next report, with a new
  snapshot — and if the panel had in fact recorded it, those bytes were billed
  twice. Now the node sends the same batch again, with the same id and bytes,
  until the panel answers; the panel (1.2.12+) recognises a batch it already
  applied and acknowledges it without billing. Traffic counted meanwhile waits
  for the next batch, so a panel that is unreachable for a while delays
  billing but loses nothing. Only a refusal the panel gives before writing
  anything (400/401/403) sends the bytes again in a fresh batch; a 500 can
  come after the commit went through, so it is re-sent under the same id too.
  Each batch also names the previous, acknowledged one, so the panel can
  stop keeping it for long. With an older panel the id is ignored and reports
  behave as before.

- **A traffic report gives up after 30 seconds.** It had no time limit, and it
  runs in the same loop as the config poll: a request left hanging (a
  half-open connection, a panel stuck on a database lock) stopped config
  updates and all later reports with it. The batch is re-sent afterwards
  under the same id, so giving up never bills twice.

- **Pausing and resuming a rule while a report is in doubt no longer stops
  the node's billing.** Settling the report subtracted its bytes from the
  rule's new counter instead of the one they were read from, wrapping it to
  about 2^64; the panel refused that value, and with it every later report
  from the node, until the node restarted. A report is now settled against
  the counters it was read from.

### Security

- **A flood of forged UDP sources can no longer take the node down.** Every
  new UDP source address opened a socket that stayed open for 60 idle seconds,
  with no limit, so spoofed packets could use up the node's file descriptors —
  after which every rule, TCP included, stopped working while the node still
  showed as online. New UDP sessions are now limited node-wide to half the
  file-descriptor limit (32768 with the installer's service settings); beyond
  that new sessions are refused, existing ones carry on, and the log warns at
  most once a minute. Set `UDP_MAX_SESSIONS` in `relay-node.env` for very busy
  UDP forwarding. Refused packets also no longer add entries to the
  connection count.

- **The installer no longer pastes `-u` / `-t` into `start.sh` unescaped.**
  The values were inserted with `sed`, so a URL or token containing `$(...)`
  would run on every node start, and a `|` or `&` produced a broken file. The
  token, panel URL and service name are now validated, and `start.sh` is
  written with proper shell quoting. The values come from the install command
  the operator pastes, so this was not reachable remotely.

## [1.2.5] - 2026-09-27

Nothing on the wire changed (still protocol version 4), so this node runs
against any current panel; panel 1.2.11+ is what shows its live rate.

Worth taking if you bill by traffic: from this version on, a restart no longer
drops the traffic counted since the last report. The upgrade TO 1.2.5 is still
performed by the old binary and exits the old way — the graceful path applies
from the next restart onward.

### Added

- **Graceful shutdown.** On SIGTERM (`systemctl stop` / `restart`), Ctrl+C, or
  after a one-click upgrade, the node now stops accepting, reports the traffic
  counted so far, gives open TCP connections up to `SHUTDOWN_DRAIN_SECS`
  (default 5, max 60, 0 = no wait) to finish — exiting the moment the last one
  closes — reports again, and exits 0.

  What this fixes, first of all, is billing. Every restart used to throw away
  whatever had been counted since the last report — up to 10 s of forwarded
  traffic, never charged. That is gone.

  What it does NOT do is keep a long-lived connection alive across a restart.
  A tunnel or VPN still open when the window ends is cut, exactly as before;
  the process holding it is the one exiting. And new connections are refused
  during the window, on top of systemd's `RestartSec` — which is why it is
  short and ends early when nothing is open.

- **Live NIC rate over the WebSocket**, every 2 s, for panel 1.2.11+'s
  node-status page. Sampled on its own baseline so the status report's 10 s
  figure is unaffected. An older panel ignores the frames.

### Fixed

- **Two traffic reports can no longer run at once.** A report snapshots the
  counters, uploads, and only then subtracts what the panel acknowledged. Two
  in flight together would both upload the same bytes — billed twice — and then
  both subtract them, wrapping the counter to an enormous value that the next
  report billed again. The regular loop never overlapped itself, so this had
  not happened; the shutdown flush is a second caller that can, so reports are
  now serialized.

### Removed

- **The installer's TLS Simple remnants.** The example `relay-node.env` still
  explained how to "enable TLS Simple ingress", and the installer created
  `/opt/relay-node/certs` for the certificate. That ingress was retired in
  1.0.8 — the forwarder skips WS/TLS listeners, and panel 1.2.9+ refuses to
  save such a rule — so those instructions could only produce a port that never
  listens. Existing nodes keep their files; the installer never rewrites an
  existing env file.

## [1.2.4] - 2026-09-08

Node only. Nothing on the wire changed (still protocol version 4), so this node
runs against any current panel — but the panel only records what it reports
from **1.2.9** onward.

Worth taking if you use the one-click remote upgrade.

### Added

- **A failed self-upgrade is reported to the panel instead of only the local
  log.** Everything that can go wrong in an upgrade goes wrong here — the
  download (routinely, where GitHub is unreachable), the sha256 check, the
  backup, the swap — and every one of those errors used to end at
  `tracing::error!` on a machine nobody is watching. The panel had sent the
  command and heard nothing since, so it could not tell a failed upgrade from a
  slow one, and said so in the audit log for want of anything better.

  The node now POSTs the reason to `/api/v1/node/upgrade_result`, authenticated
  with its existing node token.

  Only failures are reported, and the asymmetry is forced rather than chosen: a
  successful upgrade ends by exiting so the supervisor re-execs the new binary,
  so there is no process left to send a success — and none is needed, since the
  node comes back and reports its new version in the ordinary status report.

  Best-effort by construction: it runs on a path that is already broken, often
  because the network is down, so it gets a short timeout and its own failure is
  logged and dropped. The node keeps forwarding on the binary it still has.

## [1.2.3] - 2026-08-27

Node only. Nothing on the wire changed (still protocol version 4), so this
node runs against any current panel.

**Take this one if you bill by traffic.** Until now a long-lived connection was
not counted until it closed, so it could move any amount of traffic for free.

### Fixed

- **TCP traffic is counted while the connection is open.** Both copy paths
  summed bytes into a local and submitted them only when the copy loop ended —
  i.e. when the connection closed. A long-lived connection therefore
  contributed NOTHING to its rule's usage for as long as it stayed up.

  That is a billing hole, not a reporting delay. The panel stops forwarding by
  comparing reported usage against the plan quota, so a persistent connection —
  a tunnel, a VPN, a long download — could move any amount of traffic while its
  owner's quota still read zero, and nothing ever had a reason to stop it. The
  bytes landed in one lump whenever the connection finally ended, potentially
  long after the user stopped paying for them.

  Both the userspace copy and the Linux zero-copy (splice) path now report each
  chunk as it moves, so the unreported amount is never more than one in-flight
  buffer.

  The previous behaviour was documented as a known limitation; it is closer to
  a defect, and the documentation is updated with this release.

## [1.2.2] - 2026-08-13

Node only. Nothing on the wire changed — the config protocol stays at version
4, so this node runs against any current panel.

Worth taking if you run UDP rules with more than one target.

### Fixed

- **A UDP session now falls through to a standby when the primary target fails.**
  Only the first resolved target was ever attempted, so a target that refused
  the connection dropped the session's first datagram instead of trying the
  backups the rule configures.

- **A local bind failure is no longer blamed on the targets.** Binding the
  outbound socket happens once per session, before target selection. It fails
  when `OUTBOUND_BIND_IPV4` names an address the host no longer has — a NIC
  rename or a changed DHCP lease — which says nothing about any target's health.
  Attempting it per candidate reported that one local fault to the circuit
  breaker once per target and tripped all of them, and replaced the precise
  "failed to bind outbound" diagnostic with a message accusing the targets.

### Changed

- **Targets are resolved lazily**, one at a time as their turn comes, instead of
  all up front. This runs on the listener's receive loop for every new session,
  so a rule with three DNS targets and a healthy primary was paying three
  lookups where one would do — and stalling the whole port on a cold cache for
  two standbys it never used.

## [1.2.1] - 2026-08-02

Node only. Nothing on the wire changed — the config protocol stays at version
4, so this node runs against any current panel, and upgrading is optional
unless the node sits somewhere `api.ipify.org` cannot be reached.

### Changed

- **Public-IP detection no longer uses ipify.** `api.ipify.org` is unreachable
  from mainland China, so on a node there the probe timed out every 30 minutes
  forever and the panel showed no address for it — and therefore no country
  flag and no region — while the node was otherwise perfectly online. The
  defaults are now `api-ipv4.ip.sb` / `api-ipv6.ip.sb`, which answer from both
  sides.

  Both defaults must stay **family-pinned**, and a test now enforces it. The two
  probes validate the address family and discard a mismatch, so a dual-stack
  endpoint — one that replies with whichever family the connection happened to
  use — makes the IPv4 probe intermittently throw its answer away. That failure
  appears only on dual-stack hosts and only sometimes, which is why it is worth
  a test rather than a comment.

  Existing nodes keep working unchanged and can be fixed without upgrading, by
  setting `PUBLIC_IPV4_CHECK_URL` in `/opt/relay-node/relay-node.env` and
  restarting. The installer now writes both variables as commented examples.

## [1.2.0] - 2026-07-21

### Added

- **`restart_rule` control message.** The panel can ask the node to drop one
  rule's connections and rebuild its listeners. The node re-creates listeners
  from its OWN cached config (`ForwarderManager::last_config`), never from
  anything in the message, so a restart cannot be used to inject listener
  config. `node_id` is re-checked on arrival as defence in depth even though
  `send_node` already routed it.

  The WS dispatch arm for this MUST stay above the diagnose arm and MUST check
  `type`: `DiagnoseRuleMessage` defaults its `challenge` field and ignores
  unknown fields, so a `restart_rule` payload deserializes into it cleanly
  (`rule_id` + `request_id` are both present). Ordered after diagnose, every
  restart would silently become a target probe instead. A test in
  `relay-shared` pins the ambiguity.

- **Per-rule concurrent TCP connection cap** (`ListenerConfig.max_connections`,
  None = unlimited). Admission happens in the accept loop, not in the spawned
  connection task: the accept loop is sequential, so check-then-increment there
  is exact, whereas incrementing inside the task would let an unbounded number
  of accepts through before the first increment landed — precisely the
  connection-flood case the cap exists for. Over the cap, the socket is dropped
  immediately (the "at cap" warning is rate-limited to once per 60s per
  listener; a rule sitting at its cap rejects on every accept, and an
  unthrottled warn would itself become the outage).

  The counter lives per RULE, not per listener: a dual-stack rule runs two
  accept loops (IPv4 + IPv6), and a per-listener counter would silently grant
  double the configured cap.

### Fixed

- **Aborting a listener no longer leaves its connections forwarding.**
  Connections run on detached `tokio::spawn` tasks, so an aborted accept loop
  stopped new accepts while every established connection kept relaying —
  verified: a post-abort read/write round-trips fine. Connections now select on
  a per-rule cancellation channel (`forwarder::gate`). Consequences:
  - an explicit `restart_rule` genuinely sheds connections rather than just
    re-binding the port;
  - a rule removed from the node's config now stops forwarding, instead of
    relaying bytes for a rule whose traffic counters `apply_config` already
    pruned.

  `apply_config`'s fingerprint-driven restart (changed targets / rate caps) does
  NOT cancel: editing a rule must not kick everyone off, which has been the
  behaviour since v0.3.6.

- **A UDP-only rule's restart is no longer a silent no-op.** `restart_rule`
  returned early when the rule had no `RuleRuntime` — but only the TCP arm of
  `apply_config` creates one (UDP has no `accept()` and no cancellable
  per-connection tasks), so a UDP-only rule has no runtime while very much
  having a listener. It was never torn down or rebuilt, and its sessions never
  dropped. The panel reports success as soon as the command reaches the node, so
  the operator was told the rule had restarted while nothing happened at all.
  "No runtime" now means only "no connections to cancel"; whether there are
  listeners to rebuild is decided separately.

### Compatibility

- Requires panel **1.2.0+** to be sent `restart_rule` or a connection cap. Both
  additions are backward compatible on the wire (`#[serde(default)]`), so a
  1.2.0 node runs against an older panel unchanged — it simply never receives
  either.

## [1.1.2] - 2026-07-12

### Fixed

- **UDP forwarding now follows DDNS target IP changes.** A UDP rule's domain
  target was resolved ONCE when the listener started (rule push / node boot) and
  the resolved IP was reused forever — so a DDNS target (WireGuard, game relay,
  DNS forwarding) that changed IP kept getting blackholed to the stale address
  until the rule or node was manually restarted. New UDP sessions now resolve
  through the shared 30s DNS cache (same as TCP), so an IP change is picked up
  within the cache TTL; established sessions age out on the 60s idle timeout and
  the next datagram opens a fresh session against the current IP. This also
  removes the old "unresolvable-at-boot kills the listener → restart loop"
  behavior — a transient DNS failure no longer tears down the UDP listener.

## [1.1.1] - 2026-07-08

### Fixed

- **File-descriptor exhaustion under connection churn.** Forwarded TCP sockets
  (both the accepted client side and the dialed target side) now enable TCP
  keepalive (idle 60s, 15s probes, 4 retries). Previously a peer that vanished
  without a FIN/RST — NAT rebind, mobile handoff, cable pull, a firewall that
  drops instead of resets — left the bidirectional copy blocked on `read()`
  forever, holding two fds; under churn these dead half-open connections
  accumulated until the node hit `EMFILE` ("Too many open files", os error 24),
  even at `LimitNOFILE=65536`. Keepalive lets the kernel reap dead peers so the
  copy task ends and releases its fds.
- **Low fd limit on non-systemd launches.** The node now raises its own
  `RLIMIT_NOFILE` soft limit toward the hard limit at startup, so a docker or
  manual (bash/nohup) launch — which inherits the 1024 default instead of the
  systemd unit's `LimitNOFILE=65536` — no longer exhausts descriptors under
  moderate load. The node Docker Compose service also sets `ulimits.nofile` to
  65536 to match.

---

## [1.1.0] - 2026-07-02

The node half of the **one-click remote upgrade** release. (Panel-side changes
for the same feature are in `CHANGELOG.md` under [1.1.0].)

### Added

- **Self-upgrade.** On receiving a directed `upgrade_node` command over the WS
  control channel, a systemd node downloads the official `relay-node` release
  for its architecture from the GitHub release, **verifies the published
  sha256**, backs up its current binary, atomically swaps, and exits so systemd
  restarts it. Safety:
  - **Upgrade-only:** the target must be a valid semver strictly newer than the
    running version, so a compromised panel can't force a downgrade.
  - **Install-aware:** only systemd nodes self-upgrade; docker nodes are told to
    update the image, and manual runs are disabled (nothing would restart them).
  - **Single-flight + mandatory backup:** repeated commands can't corrupt the
    binary, and a failed backup aborts the swap.
- Binaries continue to ship for both **amd64 and arm64** (static musl + rustls).

### Notes

- Assets for 1.1.0 and earlier were published under the joint `v*` tag (panel
  and node shared a release). From 1.1.1 onward, node binaries publish under the
  dedicated `node-v*` tag. The node's self-upgrade download logic falls back to
  the `v*` URL for versions ≤ 1.1.0 so existing 1.1.0 nodes can still reach the
  historical asset; newer versions use `node-v*` exclusively.

---

_The node has no code, forwarding, protocol, or dependency changes in this
round, so no newer `node-v*` version is cut. A node release is only tagged when
something node-side actually changed._
