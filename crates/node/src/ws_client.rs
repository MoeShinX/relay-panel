use crate::config::NodeConfig;
use crate::forwarder::ForwarderManager;
use crate::poller;
use crate::reporter::{LiveRateSampler, NodeMetrics};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{interval, Instant};
use tokio_tungstenite::tungstenite::Message;

/// Send a Ping every this many seconds. Must be comfortably shorter than the
/// panel's READ_TIMEOUT (120s) and any reverse-proxy/CDN idle timeout (often
/// 60s), so the connection is never seen as idle and dropped.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
/// If no Pong arrives within this many seconds after a Ping, assume the
/// connection is dead and force a reconnect (rather than waiting for the
/// panel's 120s timeout to notice).
const PONG_TIMEOUT: Duration = Duration::from_secs(10);
/// v1.2.6: how long the whole handshake — TCP connect, TLS, HTTP upgrade — may
/// take. The heartbeat only protects a connection once it is established;
/// before this, a handshake whose answer never came (a middlebox that accepts
/// the TCP connection and then drops everything) left `connect_async` waiting
/// forever. Nothing was logged and nothing was retried: a node sat for days
/// with no control channel while its HTTP reporting looked perfectly healthy.
#[cfg(not(test))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Short in tests so the black-hole test below does not sit out 15 s.
#[cfg(test)]
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Derive the WebSocket URL from PANEL_URL (case-insensitive scheme match).
/// http://ip:port -> ws://ip:port/api/v1/node/ws
/// https://domain -> wss://domain/api/v1/node/ws
fn derive_ws_url(panel_url: &str) -> String {
    let url = panel_url.trim().trim_end_matches('/');
    if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        format!("wss://{}/api/v1/node/ws", &url[8..])
    } else if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        format!("ws://{}/api/v1/node/ws", &url[7..])
    } else {
        // No scheme — assume ws://
        format!("ws://{}/api/v1/node/ws", url)
    }
}

/// If a WebSocket session stays connected at least this long before dropping,
/// treat the previous reconnect streak as recovered and reset backoff to 1s.
const HEALTHY_SESSION_THRESHOLD: Duration = Duration::from_secs(15);

/// Apply ±25% jitter to reconnect backoff (`frac` in `0.0..1.0`) so a fleet of
/// nodes disconnected by a panel restart does not stampede back in lockstep.
fn jittered_backoff(backoff_secs: u64, frac: f64) -> Duration {
    let base_ms = backoff_secs.saturating_mul(1000) as f64;
    let factor = 0.75 + 0.5 * frac.clamp(0.0, 1.0);
    Duration::from_millis((base_ms * factor).round().max(1.0) as u64)
}

fn jitter_fraction() -> f64 {
    use std::hash::BuildHasher;
    let h = std::collections::hash_map::RandomState::new().hash_one(std::time::Instant::now());
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// Decide the sleep base and next backoff after a transient WS exit.
/// If the session was established for at least `HEALTHY_SESSION_THRESHOLD`,
/// reset backoff to 1s instead of reusing a stale 30s ceiling from an old outage.
fn compute_reconnect_backoff(
    current_backoff: u64,
    established_for: Option<Duration>,
) -> (u64, u64) {
    let sleep_base = match established_for {
        Some(d) if d >= HEALTHY_SESSION_THRESHOLD => 1,
        _ => current_backoff,
    };
    let next = (sleep_base * 2).min(30);
    (sleep_base, next)
}

/// Longest prefix of `s` that is at most `max_bytes` long and ends on a char
/// boundary. Slicing a `str` at a fixed byte offset panics when the offset
/// falls inside a multi-byte character (any CJK text), which in the log line
/// below would kill the whole control-channel task.
fn truncate_for_log(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Run the WebSocket control channel with automatic reconnection.
/// Exponential backoff: 1s initial, 30s max for transient errors.
/// Permanent errors (426 protocol mismatch, 401/403 auth) use a 5-minute
/// backoff — polling fast is pointless because the only fix is an upgrade or
/// reconfiguration.
///
/// This runs in a separate tokio task alongside the HTTP poller.
/// If WS fails (panel down, bad reverse proxy, CDN blocking), the node
/// continues forwarding with the last known config.
pub async fn run_ws_loop(
    config: &NodeConfig,
    manager: &Arc<Mutex<ForwarderManager>>,
    node_id: &str,
    metrics: &Arc<NodeMetrics>,
) {
    let ws_url = derive_ws_url(&config.panel_url);
    let mut backoff = 1u64;
    const PERMANENT_BACKOFF_SECS: u64 = 300; // 5 minutes
                                             // Log dedup: avoid re-logging the SAME permanent error every backoff cycle.
                                             // The message is stored; if the next exit is the same, we skip the log.
    let mut last_permanent_msg: Option<String> = None;

    loop {
        tracing::info!("websocket connecting to {} ...", ws_url);

        let (exit, established_for) =
            connect_and_run_tracked(&ws_url, &config.token, config, manager, node_id, metrics)
                .await;
        match exit {
            WsExit::Disconnected => {
                let (sleep_base, next_backoff) =
                    compute_reconnect_backoff(backoff, established_for);
                let delay = jittered_backoff(sleep_base, jitter_fraction());
                tracing::warn!(
                    "websocket disconnected, reconnecting in {:.2}s",
                    delay.as_secs_f64()
                );
                tokio::time::sleep(delay).await;
                backoff = next_backoff;
                last_permanent_msg = None;
            }
            WsExit::PermanentError(msg) => {
                // 426 / 401 / 403: configuration or version problem that won't
                // fix itself. Back off 5 minutes. Dedup the log so it doesn't
                // repeat every cycle.
                if last_permanent_msg.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(
                        "websocket permanent error: {} — backing off {}s (upgrade or reconfigure to fix)",
                        msg,
                        PERMANENT_BACKOFF_SECS
                    );
                    last_permanent_msg = Some(msg);
                }
                tokio::time::sleep(Duration::from_secs(PERMANENT_BACKOFF_SECS)).await;
                // Don't touch `backoff` — it's for transient errors only.
            }
            WsExit::Error(e) => {
                let (sleep_base, next_backoff) =
                    compute_reconnect_backoff(backoff, established_for);
                let delay = jittered_backoff(sleep_base, jitter_fraction());
                tracing::warn!(
                    "websocket error: {}, reconnecting in {:.2}s",
                    e,
                    delay.as_secs_f64()
                );
                tokio::time::sleep(delay).await;
                backoff = next_backoff;
                last_permanent_msg = None;
            }
        }
    }
}

enum WsExit {
    Disconnected,
    /// A permanent error (426 protocol mismatch, 401/403 auth). The node backs
    /// off 5 minutes — the only fix is an upgrade or reconfiguration.
    PermanentError(String),
    /// A transient error (network, 5xx, proxy hiccup). Standard exponential
    /// backoff.
    Error(String),
}

fn is_config_changed_frame(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| {
            v.get("type")
                .and_then(|t| t.as_str())
                .map(|t| t == "config_changed")
        })
        .unwrap_or(false)
}

/// Classify a tungstenite connect error into PermanentError (426/401/403) or
/// transient Error. 426 = config protocol mismatch; 401/403 = auth. These
/// won't fix themselves on retry, so the caller backs off 5 minutes. 5xx and
/// network errors are transient (standard exponential backoff).
fn classify_ws_connect_error(e: tokio_tungstenite::tungstenite::Error) -> WsExit {
    use tokio_tungstenite::tungstenite::http::StatusCode;
    use tokio_tungstenite::tungstenite::Error;

    if let Error::Http(resp) = &e {
        let status = resp.status();
        match status {
            StatusCode::UPGRADE_REQUIRED => {
                // Try to parse the structured body for a better message.
                let required = resp
                    .body()
                    .as_ref()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
                    .as_ref()
                    .and_then(|d| d.get("required"))
                    .and_then(|v| v.as_u64());
                WsExit::PermanentError(format!(
                    "config protocol mismatch (panel requires v{:?}, node has v{}) — upgrade relay-node",
                    required,
                    relay_shared::protocol::CONFIG_PROTOCOL_VERSION
                ))
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => WsExit::PermanentError(format!(
                "authentication rejected (HTTP {}): invalid or revoked token",
                status.as_u16()
            )),
            _ => WsExit::Error(format!("connect: HTTP {} from panel", status.as_u16())),
        }
    } else {
        WsExit::Error(format!("connect: {}", e))
    }
}

#[cfg(test)]
async fn connect_and_run(
    ws_url: &str,
    token: &str,
    config: &NodeConfig,
    manager: &Arc<Mutex<ForwarderManager>>,
    node_id: &str,
    metrics: &Arc<NodeMetrics>,
) -> WsExit {
    connect_and_run_tracked(ws_url, token, config, manager, node_id, metrics)
        .await
        .0
}

async fn connect_and_run_tracked(
    ws_url: &str,
    token: &str,
    config: &NodeConfig,
    manager: &Arc<Mutex<ForwarderManager>>,
    node_id: &str,
    metrics: &Arc<NodeMetrics>,
) -> (WsExit, Option<Duration>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    // Build the WebSocket handshake request from the URL. `IntoClientRequest`
    // (implemented for &str/String) generates ALL the standard handshake
    // headers tungstenite requires: Host, Upgrade, Connection,
    // Sec-WebSocket-Key, Sec-WebSocket-Version. We must NOT set any of those
    // manually — overriding them (especially the per-request random
    // Sec-WebSocket-Key) is exactly what produced
    //   "WebSocket protocol error: Missing, duplicated or incorrect header
    //    sec-websocket-key"
    // against the OpenResty reverse proxy. Only add our app-level headers.
    let mut request = match ws_url.into_client_request() {
        Ok(req) => req,
        Err(e) => return (WsExit::Error(format!("request build: {}", e)), None),
    };

    // Authorization: Bearer <token> is REQUIRED by the panel's
    // node_ws_handler; without it the upgrade returns 401.
    if let Ok(v) = format!("Bearer {}", token).parse() {
        request.headers_mut().insert("Authorization", v);
    }
    // v0.4.0: config-protocol version gate. The panel refuses the upgrade
    // (426) if this is absent or mismatches, so an old node keeps its cached
    // config instead of receiving fields it can't deserialize.
    if let Ok(v) = relay_shared::protocol::CONFIG_PROTOCOL_VERSION
        .to_string()
        .parse()
    {
        request.headers_mut().insert("X-Config-Protocol-Version", v);
    }
    if let Ok(v) = "relay-node-ws".parse() {
        request.headers_mut().insert("User-Agent", v);
    }
    // v0.4.14: optional per-node identity so the panel can target diagnosis at a
    // SPECIFIC node (not the whole group). This is an OPTIONAL extension — it
    // does NOT change the config structure, so CONFIG_PROTOCOL_VERSION is
    // unchanged. An older node that omits this still connects fine; it just
    // can't be targeted by directed diagnosis (the panel surfaces "upgrade").
    if !node_id.is_empty() {
        if let Ok(v) = node_id.parse() {
            request.headers_mut().insert("X-Node-ID", v);
        }
    }

    let ws_result = match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request)).await {
        Ok(r) => r,
        // Transient: retried on the normal backoff, and — unlike the hang it
        // replaces — visible in the log.
        Err(_) => {
            return (
                WsExit::Error(format!(
                    "connect: no handshake within {}s",
                    CONNECT_TIMEOUT.as_secs()
                )),
                None,
            )
        }
    };

    let (mut ws_stream, _response) = match ws_result {
        Ok(c) => {
            tracing::info!("websocket connected");
            c
        }
        Err(e) => {
            // v0.4.0: distinguish permanent HTTP errors (426/401/403) from
            // transient ones. tungstenite gives us the HTTP response for non-101
            // upgrades via Error::Http(response).
            return (classify_ws_connect_error(e), None);
        }
    };

    // ── Heartbeat state ──
    // All timestamps are millis relative to `session_start` (a monotonic
    // Instant captured once per connection). We avoid SystemTime (can jump
    // backwards on NTP sync) and Instant::now() confusion. AtomicU64 so the
    // heartbeat arm and message arm read/write without a lock.
    let session_start = Instant::now();
    let now_ms = || session_start.elapsed().as_millis() as u64;
    let last_pong = AtomicU64::new(now_ms()); // last time we got a Pong
    let last_ping = AtomicU64::new(0u64); // last time we sent a Ping; 0 = none outstanding
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    // Don't fire immediately on the first tick (we just connected).
    heartbeat.reset();

    // v1.2.5: live NIC rate for the node-status page. Primed now so the first
    // tick already has a baseline and reports a rate, instead of spending one
    // whole interval establishing it. Per connection, so a reconnect starts a
    // fresh baseline rather than averaging across the time it was down.
    let mut rate_sampler = LiveRateSampler::new();
    let _ = rate_sampler.sample(metrics).await;
    let mut rate_tick = interval(Duration::from_secs(
        relay_shared::protocol::LIVE_RATE_INTERVAL_SECS,
    ));
    rate_tick.reset();

    loop {
        tokio::select! {
            // ── Incoming messages ──
            msg_result = ws_stream.next() => {
                let Some(msg_result) = msg_result else {
                    // Stream ended (server closed without a Close frame).
                    return (WsExit::Disconnected, Some(session_start.elapsed()));
                };
                match msg_result {
                    Ok(Message::Text(text)) => {
                        if let Ok(resp) =
                            serde_json::from_str::<relay_shared::protocol::NodeConfigResponse>(&text)
                        {
                            tracing::info!(
                                "websocket: received config ({} listeners), applying",
                                resp.listeners.len()
                            );
                            let mut mgr = manager.lock().await;
                            mgr.apply_config(&resp).await;
                            tracing::info!("websocket: config applied");
                        } else if is_config_changed_frame(&text) {
                            tracing::info!("websocket: config_changed received, re-fetching");
                            match poller::fetch_config(config).await {
                                poller::FetchResult::Ok(resp) => {
                                    let mut mgr = manager.lock().await;
                                    mgr.apply_config(&resp).await;
                                    tracing::info!("websocket: config applied after config_changed");
                                }
                                poller::FetchResult::ProtocolMismatch => {
                                    tracing::warn!("websocket: config fetch returned protocol mismatch; keeping cached config");
                                }
                                poller::FetchResult::AuthRejected => {
                                    tracing::warn!("websocket: config fetch rejected auth; closing socket");
                                    return (
                                        WsExit::PermanentError("authentication rejected (HTTP 401): invalid or revoked token".into()),
                                        Some(session_start.elapsed()),
                                    );
                                }
                                poller::FetchResult::Transient => {
                                    tracing::warn!("websocket: config fetch failed transiently; keeping cached config");
                                }
                            }
                        } else if let Some(rm) =
                            serde_json::from_str::<relay_shared::protocol::RestartRuleMessage>(&text)
                                .ok()
                                .filter(|rm| rm.msg_type == "restart_rule")
                        {
                            // v1.2.0: restart ONE rule's listeners and drop its
                            // connections.
                            //
                            // This arm MUST stay ABOVE the diagnose arm, and MUST
                            // check msg_type. DiagnoseRuleMessage defaults its
                            // `challenge` field and ignores unknown fields, so a
                            // restart_rule payload deserializes into it cleanly
                            // (rule_id + request_id are both present) — order it
                            // after diagnose and every restart silently becomes a
                            // target probe instead.
                            //
                            // send_node already routed this to us; re-check as
                            // defence in depth (same as upgrade_node below).
                            if rm.node_id != node_id {
                                tracing::warn!(
                                    "websocket: ignoring restart of rule {} for node {} (I am {})",
                                    rm.rule_id,
                                    rm.node_id,
                                    node_id
                                );
                            } else {
                                tracing::info!(
                                    "websocket: restart_rule request_id={} rule_id={}",
                                    rm.request_id,
                                    rm.rule_id
                                );
                                // Held across the restart: apply_config takes the
                                // same lock, so a concurrent config push cannot
                                // interleave with the teardown/rebuild.
                                let mut mgr = manager.lock().await;
                                let (dropped, restarted) = mgr.restart_rule(rm.rule_id).await;
                                tracing::info!(
                                    "websocket: restart_rule request_id={} rule_id={} done \
                                     ({} connection(s) dropped, {} listener(s) rebuilt)",
                                    rm.request_id,
                                    rm.rule_id,
                                    dropped,
                                    restarted
                                );
                            }
                        } else if let Some(dm) =
                            serde_json::from_str::<relay_shared::protocol::DiagnoseRuleMessage>(&text)
                                .ok()
                                .filter(|dm| dm.msg_type == "diagnose_rule")
                        {
                            // v0.4.8: rule diagnosis request from the panel.
                            // Run the probe on a detached task so the WS loop
                            // keeps draining messages; the result is POSTed back
                            // over HTTP by diagnose::run_and_report.
                            // v0.4.9: the message carries a per-run `challenge`
                            // the node MUST echo back verbatim; the panel rejects
                            // a result without an exact match.
                            tracing::info!(
                                "websocket: diagnose_rule request_id={} rule_id={}",
                                dm.request_id,
                                dm.rule_id
                            );
                            let cfg = config.clone();
                            let mgr = manager.clone();
                            let nid = node_id.to_string();
                            let req_id = dm.request_id.clone();
                            let rid = dm.rule_id;
                            let challenge = dm.challenge.clone();
                            tokio::spawn(async move {
                                crate::diagnose::run_and_report(
                                    &mgr, &cfg, &nid, req_id, rid, challenge,
                                )
                                .await;
                            });
                        } else if let Some(um) = serde_json::from_str::<
                            relay_shared::protocol::UpgradeNodeMessage,
                        >(&text)
                        .ok()
                        .filter(|um| um.msg_type == "upgrade_node")
                        {
                            // v1.0.10: directed self-upgrade command. send_node
                            // already routed this to only this node; re-check the
                            // node_id as defence in depth, then run the upgrade on
                            // a detached task so the WS loop keeps draining. On
                            // success the task exits the process → systemd restarts
                            // into the new binary; on failure the node keeps running.
                            if um.node_id != node_id {
                                tracing::warn!(
                                    "websocket: ignoring upgrade for {} (I am {})",
                                    um.node_id,
                                    node_id
                                );
                            } else {
                                let version = um.version.clone();
                                tracing::warn!(
                                    "websocket: self-upgrade to v{} requested; starting",
                                    version
                                );
                                // v1.2.4: owned copies for the detached task, so
                                // it can report a failure back to the panel after
                                // the WS loop has moved on (or reconnected).
                                let panel_url = config.panel_url.clone();
                                let token = config.token.clone();
                                let my_node_id = node_id.to_string();
                                tokio::spawn(async move {
                                    match crate::updater::self_upgrade(&version).await {
                                        Ok(()) => {
                                            // v1.2.5: leave through the graceful path
                                            // rather than exiting on the spot, so the
                                            // traffic counted so far is billed and
                                            // in-flight requests can finish.
                                            tracing::warn!(
                                                "self-upgrade done; shutting down gracefully to restart into the new binary"
                                            );
                                            crate::shutdown::request();
                                        }
                                        Err(e) => {
                                            tracing::error!(
                                                "self-upgrade failed: {} (keeping current binary)",
                                                e
                                            );
                                            // The local log was previously the
                                            // ONLY record of this. Tell the panel
                                            // too, so the operator who pressed
                                            // the button learns it didn't work.
                                            crate::updater::report_failure(
                                                &panel_url,
                                                &token,
                                                &my_node_id,
                                                &version,
                                                &e,
                                            )
                                            .await;
                                        }
                                    }
                                });
                            }
                        } else {
                            tracing::debug!("websocket: received text: {}", truncate_for_log(&text, 100));
                        }
                    }
                    Ok(Message::Pong(_)) => {
                        // Server replied to our Ping — connection is alive.
                        last_pong.store(now_ms(), Ordering::Relaxed);
                        last_ping.store(0, Ordering::Relaxed);
                        tracing::debug!("websocket: pong received");
                    }
                    Ok(Message::Ping(_)) => {
                        // tungstenite auto-responds to server pings with a pong.
                    }
                    Ok(Message::Close(_)) => {
                        return (WsExit::Disconnected, Some(session_start.elapsed()));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return (
                            WsExit::Error(format!("stream: {}", e)),
                            Some(session_start.elapsed()),
                        );
                    }
                }
            }

            // ── Live rate (every LIVE_RATE_INTERVAL_SECS) ──
            _ = rate_tick.tick() => {
                // Nothing is sent while the NIC can't be read: an absent value
                // lets the panel fall back to the status report's rate, where a
                // zero would claim the link is idle.
                if let Some((up, down)) = rate_sampler.sample(metrics).await {
                    let msg = relay_shared::protocol::NodeRateMessage::new(up, down);
                    if let Ok(text) = serde_json::to_string(&msg) {
                        if let Err(e) = ws_stream.send(Message::Text(text.into())).await {
                            return (
                                WsExit::Error(format!("rate send: {}", e)),
                                Some(session_start.elapsed()),
                            );
                        }
                    }
                }
            }

            // ── Heartbeat tick (every HEARTBEAT_INTERVAL) ──
            _ = heartbeat.tick() => {
                // Before sending this ping, check if the PREVIOUS ping is still
                // unanswered past PONG_TIMEOUT. We capture the old last_ping
                // value BEFORE overwriting it with the new one.
                let prev_ping = last_ping.load(Ordering::Relaxed);
                let last_pong_val = last_pong.load(Ordering::Relaxed);
                let now = now_ms();

                if prev_ping != 0
                    && last_pong_val < prev_ping
                    && now.saturating_sub(prev_ping) > PONG_TIMEOUT.as_millis() as u64
                {
                    // The previous ping (sent HEARTBEAT_INTERVAL ago) never got
                    // a Pong within PONG_TIMEOUT — the connection is dead.
                    tracing::warn!(
                        "websocket: heartbeat timeout (no pong within {}s), reconnecting",
                        PONG_TIMEOUT.as_secs()
                    );
                    return (WsExit::Disconnected, Some(session_start.elapsed()));
                }

                // Send a fresh Ping and record when we sent it.
                if let Err(e) = ws_stream.send(Message::Ping(Vec::new().into())).await {
                    return (
                        WsExit::Error(format!("ping send: {}", e)),
                        Some(session_start.elapsed()),
                    );
                }
                last_ping.store(now, Ordering::Relaxed);
                tracing::debug!("websocket: ping sent");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{derive_ws_url, truncate_for_log};

    /// v0.4.16: the WSS control-channel URL is derived from PANEL_URL. The
    /// https→wss mapping is the half that crosses the TLS provider, so pin it
    /// — a regression here would make every WSS node fail to connect even with
    /// the provider fixed.
    #[test]
    fn derive_ws_url_maps_schemes() {
        assert_eq!(
            derive_ws_url("https://panel.example.com"),
            "wss://panel.example.com/api/v1/node/ws"
        );
        assert_eq!(
            derive_ws_url("https://panel.example.com/"),
            "wss://panel.example.com/api/v1/node/ws"
        );
        assert_eq!(
            derive_ws_url("http://127.0.0.1:18888"),
            "ws://127.0.0.1:18888/api/v1/node/ws"
        );
        // No scheme → assume ws:// (matches the node's default PANEL_URL).
        assert_eq!(
            derive_ws_url("127.0.0.1:18888"),
            "ws://127.0.0.1:18888/api/v1/node/ws"
        );
        // Mixed-case schemes match main.rs's case-insensitive PANEL_URL handling.
        assert_eq!(
            derive_ws_url("HTTPS://panel.example.com/"),
            "wss://panel.example.com/api/v1/node/ws"
        );
        assert_eq!(
            derive_ws_url("HtTp://127.0.0.1:18888"),
            "ws://127.0.0.1:18888/api/v1/node/ws"
        );
    }

    #[test]
    fn reconnect_backoff_resets_after_healthy_session_and_jitters_within_bounds() {
        use super::{compute_reconnect_backoff, jittered_backoff, HEALTHY_SESSION_THRESHOLD};
        use std::time::Duration;

        // Failed handshake (None) or short drop keeps growing up to 30s.
        assert_eq!(compute_reconnect_backoff(1, None), (1, 2));
        assert_eq!(
            compute_reconnect_backoff(16, Some(Duration::from_secs(2))),
            (16, 30)
        );
        assert_eq!(compute_reconnect_backoff(30, None), (30, 30));

        // Long-lived healthy session resets backoff back to 1s.
        assert_eq!(
            compute_reconnect_backoff(30, Some(HEALTHY_SESSION_THRESHOLD)),
            (1, 2)
        );

        // ±25% jitter bounds.
        assert_eq!(jittered_backoff(10, 0.0), Duration::from_millis(7500));
        assert_eq!(jittered_backoff(10, 0.5), Duration::from_millis(10000));
        assert_eq!(jittered_backoff(10, 1.0), Duration::from_millis(12500));
    }

    /// v1.2.6: THE regression test for a node that sat for days without a
    /// control channel. The server accepts the TCP connection and then says
    /// nothing — the handshake's answer never comes. Before the timeout,
    /// connect_async waited on it forever: no error, no log, no retry.
    #[tokio::test]
    async fn a_handshake_that_never_answers_gives_up_instead_of_hanging() {
        use super::{connect_and_run, WsExit};
        use crate::config::NodeConfig;
        use crate::forwarder::ForwarderManager;
        use crate::reporter::{ConnectionTracker, NodeMetrics, TrafficCounter};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new(); // keep sockets open, answer nothing
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let config = NodeConfig {
            panel_url: format!("http://{addr}"),
            token: "t".into(),
            poll_interval: 10,
            tls_cert_path: None,
            tls_key_path: None,
            network_interface: "auto".into(),
            listen_ipv4: "0.0.0.0".into(),
            listen_ipv6: "::".into(),
            outbound_interface: "auto".into(),
            outbound_bind_ipv4: None,
            shutdown_drain_secs: 5,
        };
        let manager = Arc::new(Mutex::new(ForwarderManager::new(
            Arc::new(TrafficCounter::new()),
            Arc::new(ConnectionTracker::new()),
        )));
        let metrics = Arc::new(NodeMetrics::new(&config.network_interface));
        let url = super::derive_ws_url(&config.panel_url);

        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connect_and_run(&url, &config.token, &config, &manager, "n1", &metrics),
        )
        .await
        .expect("connect must give up on its own, not hang");
        match exit {
            WsExit::Error(msg) => assert!(msg.contains("no handshake"), "unexpected error: {msg}"),
            _ => panic!("expected a timeout error"),
        }
    }

    #[test]
    fn truncate_for_log_respects_char_boundaries() {
        // Each CJK char is 3 bytes; byte 100 lands inside the 34th char
        // (bytes 99..102), so a naive `[..100]` slice would panic.
        let cjk = "中".repeat(50);
        let cut = truncate_for_log(&cjk, 100);
        assert_eq!(cut.len(), 99);
        assert_eq!(cut, "中".repeat(33));

        // Shorter than the limit: returned untouched.
        assert_eq!(truncate_for_log("hello", 100), "hello");
        assert_eq!(truncate_for_log("", 100), "");

        // Pure ASCII: cut exactly at the limit.
        let ascii = "a".repeat(250);
        assert_eq!(truncate_for_log(&ascii, 100).len(), 100);

        // Exactly on a boundary and exactly at the limit.
        let exact = "中".repeat(10);
        assert_eq!(truncate_for_log(&exact, 30), exact);
        assert_eq!(truncate_for_log(&exact, 9), "中".repeat(3));
    }
}
