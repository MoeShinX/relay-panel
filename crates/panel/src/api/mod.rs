use crate::api::system::ReleaseCache;
use crate::config::Config;
use crate::db::repo::Repository;
use axum::Router;
use std::sync::Arc;

pub mod admin;
pub mod announcements;
pub mod audit;
pub mod auth;
pub mod auth_throttle;
pub mod diagnose;
pub mod geoip;
pub mod groups;
pub mod middleware;
pub mod node;
pub mod notify;
pub mod panel_update;
pub mod redeem;
pub mod restart;
pub mod security_headers;
pub mod site;
pub mod stats;
pub mod system;
pub mod ws;

#[derive(Clone)]
pub struct AppState {
    /// v0.4.3: data access goes through the Repository trait, not a raw
    /// `SqlitePool`. PR1 wires `Arc<SqliteRepository>` here; PR2 will switch
    /// this to `Arc<PgRepository>` for the Postgres backend without changing
    /// a single handler.
    pub db: Arc<dyn Repository>,
    pub config: Config,
    pub release_cache: ReleaseCache,
    pub node_connections: ws::NodeConnections,
    /// v0.4.8: in-memory rule-diagnosis task registry (request_id → run).
    pub diagnose: diagnose::DiagnoseRegistry,
    /// v0.4.15: GeoIP concurrent-lookup de-duplication (set of IPs being
    /// fetched right now). Shared across all report_status handlers.
    pub geoip_in_flight: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // Auth
        .route("/auth/login", axum::routing::post(auth::login))
        .route("/auth/register", axum::routing::post(auth::register))
        // v0.4.10 PR3: public (unauthenticated) registration-status probe.
        .route(
            "/auth/registration-status",
            axum::routing::get(auth::registration_status),
        )
        // v1.2.4: site announcements. Reading requires sign-in (the archive is
        // for this operator's users, and the banner was deliberately kept off
        // the login page); writing is admin-only.
        .route(
            "/user/announcements",
            axum::routing::get(announcements::list_for_user),
        )
        .route(
            "/user/announcements/active",
            axum::routing::get(announcements::active_for_user),
        )
        .route(
            "/user/announcements/latest-id",
            axum::routing::get(announcements::latest_id),
        )
        .route(
            "/admin/announcements",
            axum::routing::get(announcements::list_for_admin).post(announcements::create),
        )
        .route(
            "/admin/announcements/{id}",
            axum::routing::put(announcements::update).delete(announcements::delete),
        )
        // v1.2.4: public site branding. Unauthenticated because the login page
        // renders the operator's name before anyone has a token. Carries ONLY
        // name + subtitle — the announcement and support contact are behind
        // /user/site-notice.
        .route("/site", axum::routing::get(site::get_public_site))
        // v1.2.4: the signed-in half of the site config.
        .route(
            "/user/site-notice",
            axum::routing::get(site::get_site_notice),
        )
        // Any authenticated user can change their own password
        .route("/user/password", axum::routing::put(admin::change_password))
        // Any authenticated user can read their own account info (no password)
        .route("/user/me", axum::routing::get(admin::get_me))
        // v1.0.8: self-service plan purchase + order history.
        .route("/user/buy-plan", axum::routing::post(admin::buy_plan))
        .route("/user/orders", axum::routing::get(admin::list_my_orders))
        // v1.2.4: every user's orders, for the plan-management page. Admin-only
        // and paginated — this table only grows.
        .route("/admin/orders", axum::routing::get(admin::list_all_orders))
        // v1.2.0: self-service balance top-up. Scoped to the caller's own id
        // from the token — there is no user_id in the body, so it can never
        // credit another account.
        .route("/user/redeem", axum::routing::post(redeem::redeem_code))
        // v1.2.4: the caller's own top-up history, for the account page. Scoped
        // to the token's uid — there is no id in the path.
        .route(
            "/user/redeem-records",
            axum::routing::get(redeem::list_my_redeem_records),
        )
        // v1.0.8: public plan list (hidden excluded) for the shop.
        .route("/plans", axum::routing::get(admin::list_public_plans))
        // Admin
        .route(
            "/admin/users",
            axum::routing::get(admin::list_users).post(admin::create_user),
        )
        .route(
            "/admin/users/{id}",
            axum::routing::put(admin::update_user).delete(admin::delete_user),
        )
        // v0.3.4: reset a user's traffic_used + all their rules' traffic_used
        // (atomic). Separate POST so a PUT to /{id} can't accidentally zero it.
        .route(
            "/admin/users/{id}/reset-traffic",
            axum::routing::post(admin::reset_user_traffic),
        )
        // v0.4.10 PR4: admin sets a (temporary) password for a user. Separate
        // route so a PUT to /{id} (quota/ban edits) can never touch passwords.
        .route(
            "/admin/users/{id}/password",
            axum::routing::put(admin::reset_user_password),
        )
        // v0.4.10: rules are now owner-scoped and usable by any authenticated
        // user (the handler folds the caller's ResourceScope into every query).
        // Moved out of /admin/* — the path no longer implies an admin guard.
        .route(
            "/rules",
            axum::routing::get(admin::list_rules).post(admin::create_rule),
        )
        .route(
            "/rules/{id}",
            axum::routing::put(admin::update_rule).delete(admin::delete_rule),
        )
        // v0.4.8: rule diagnosis — on-demand probe of a rule's targets from
        // the node's vantage point (side-channel, doesn't count as traffic).
        // v0.4.10: owner-scoped; a user may diagnose only their own rules.
        .route(
            "/rules/{id}/diagnose",
            axum::routing::post(diagnose::diagnose_rule),
        )
        // v1.2.0: drop a rule's live connections and rebuild its listeners.
        // Owner-scoped like diagnose — a user may restart only their own rules.
        // Batch restart is the frontend calling this per rule (same shape as
        // batch pause/resume), so there is deliberately no /rules/restart.
        .route(
            "/rules/{id}/restart",
            axum::routing::post(restart::restart_rule),
        )
        // v1.2.15: zero one rule's own traffic counter (not the owner's quota).
        // Owner-scoped; batch reset is the frontend calling this per rule.
        .route(
            "/rules/{id}/reset-traffic",
            axum::routing::post(admin::reset_rule_traffic),
        )
        // v0.4.12: device groups are admin-only shared infrastructure again.
        // Writes use the AdminOnly guard; the service layer operates with
        // ResourceScope::All rather than owner-scoped mutations.
        .route(
            "/groups",
            axum::routing::get(admin::list_groups).post(admin::create_group),
        )
        .route(
            "/groups/{id}",
            axum::routing::put(admin::update_group).delete(admin::delete_group),
        )
        // The panel-wide display order of the groups (admin drags them on the
        // node-status page). A static segment, so it wins over `/groups/{id}`.
        .route("/groups/order", axum::routing::put(admin::reorder_groups))
        // Rotate a group's node token (revokes the old one; broadcasts
        // config_changed so nodes re-authenticate). Owner-scoped.
        .route(
            "/groups/{id}/rotate-token",
            axum::routing::post(admin::rotate_group_token),
        )
        // v0.4.11 PR3: shared infrastructure — regular users can discover and
        // bind rules to inbound groups owned by an admin.
        .route(
            "/groups/shared",
            axum::routing::get(groups::list_shared_groups),
        )
        // v1.0.7: per-user device-group authorization (replaces user-groups).
        // GET preloads a user's current assignment for the editor; updates go
        // through PUT /users/{id} (update_user) carrying device_group_ids /
        // all_device_groups.
        .route(
            "/admin/users/{id}/device-groups",
            axum::routing::get(admin::get_user_device_groups),
        )
        // v1.0.7: admin manages a user's plan. POST buy-plan charges the user's
        // balance and applies the plan (reuses the shop's buy_plan tx); PUT plan
        // edits the association + expiry without charging (remove / change expiry).
        .route(
            "/admin/users/{id}/buy-plan",
            axum::routing::post(admin::admin_buy_plan_for_user),
        )
        .route(
            "/admin/users/{id}/plan",
            axum::routing::put(admin::admin_set_user_plan),
        )
        .route(
            "/nodes/shared",
            axum::routing::get(groups::list_shared_node_summary),
        )
        // v1.2.11: each node's latest pushed NIC rate, polled by the
        // node-status page while it is open. Same visibility rule as
        // /nodes/shared for regular users; admins see every node.
        .route(
            "/nodes/live-rates",
            axum::routing::get(groups::list_live_rates),
        )
        // v0.4.0: tunnel profile catalog. v0.4.10: the GET list is readable by
        // any authenticated user (admins see all profiles; regular users see
        // only the builtin catalog they can bind to). WRITES stay admin-only on
        // /admin/tunnel-profiles — template authoring is an admin power.
        // v0.4.11 PR1: /tunnel-profiles returns available templates (ws/tls_simple,
        // builtin + admin custom) for rule selection. /admin/tunnel-profiles GET
        // returns only manageable custom templates (is_builtin=false) for the
        // admin management page.
        .route(
            "/tunnel-profiles",
            axum::routing::get(admin::list_tunnel_profiles),
        )
        .route(
            "/admin/tunnel-profiles",
            axum::routing::get(admin::list_admin_tunnel_profiles)
                .post(admin::create_tunnel_profile),
        )
        .route(
            "/admin/tunnel-profiles/{id}",
            axum::routing::put(admin::update_tunnel_profile).delete(admin::delete_tunnel_profile),
        )
        // v1.2.0: redeem-code management. Generation returns the codes once in
        // display form; the list endpoint can always re-read them.
        .route(
            "/admin/redeem-codes",
            axum::routing::get(redeem::list_codes)
                .post(redeem::create_codes)
                .delete(redeem::delete_codes),
        )
        .route(
            "/admin/redeem-codes/{id}/void",
            axum::routing::post(redeem::void_code),
        )
        .route(
            "/admin/plans",
            axum::routing::get(admin::list_plans).post(admin::create_plan),
        )
        .route(
            "/admin/plans/{id}",
            axum::routing::put(admin::update_plan).delete(admin::delete_plan),
        )
        // v0.4.10 PR3: admin-managed registration settings (read + update).
        .route(
            "/admin/settings/registration",
            axum::routing::get(admin::get_registration_settings)
                .put(admin::update_registration_settings),
        )
        // v1.2.4: site identity (name / subtitle / announcement / contact).
        .route(
            "/admin/settings/site",
            axum::routing::get(site::get_site_settings).put(site::update_site_settings),
        )
        // v1.2.0: node-offline notification settings. GET never returns the bot
        // token / SMTP password (only whether one is set); PUT treats an empty
        // credential as "keep the stored one".
        .route(
            "/admin/settings/notify",
            axum::routing::get(notify::get_notify_settings).put(notify::update_notify_settings),
        )
        .route(
            "/admin/settings/notify/history",
            axum::routing::get(notify::get_notify_history),
        )
        // Sends a REAL message on one channel using the stored config, ignoring
        // the master switch — you test before turning it on. Notification
        // config is the classic write-and-forget setting: a typo is otherwise
        // invisible until the night a node actually dies.
        .route(
            "/admin/settings/notify/test",
            axum::routing::post(notify::test_notify),
        )
        // v1.2.21: latency monitor. Configured per device group: the group's
        // target list + probe interval (GET to read, PUT replaces the whole
        // configuration), the groups that have any, the group's node-by-target
        // comparison, and one node's series. Admin-only inside the handlers.
        .route(
            "/admin/groups/{id}/latency/config",
            axum::routing::get(admin::get_group_latency_config)
                .put(admin::put_group_latency_config),
        )
        .route(
            "/admin/groups/{id}/latency",
            axum::routing::get(admin::get_group_latency),
        )
        // Clear a group's latency history (every target, every node); the
        // targets and settings stay.
        .route(
            "/admin/groups/{id}/latency/history",
            axum::routing::delete(admin::delete_group_latency_history),
        )
        .route(
            "/admin/latency/groups",
            axum::routing::get(admin::get_latency_groups),
        )
        .route(
            "/admin/nodes/{node_id}/latency",
            axum::routing::get(admin::get_node_latency),
        )
        // Clear one node's latency history within its group; other nodes and
        // group settings stay.
        .route(
            "/admin/nodes/{node_id}/latency/history",
            axum::routing::delete(admin::delete_node_latency_history),
        )
        // Stats & monitoring
        .route("/stats", axum::routing::get(stats::get_stats))
        // v1.2.0: traffic-history chart data. Owner-scoped inside the handler
        // (non-admins are pinned to their own uid), so it is NOT admin-gated.
        .route(
            "/stats/traffic",
            axum::routing::get(stats::get_traffic_history),
        )
        // v1.2.4: node CPU / memory / connection history. Admin-gated inside
        // the handler (AdminOnly) — unlike traffic, these are properties of the
        // operator's machines, not of any tenant's rules.
        .route(
            "/stats/node-metrics",
            axum::routing::get(stats::get_node_metrics),
        )
        // v1.2.4: admin audit trail (read side). AdminOnly inside the handler,
        // and never owner-scoped — the rows record who acted on whom.
        .route("/admin/audit-log", axum::routing::get(audit::get_audit_log))
        // v0.4.10: node status is owner-scoped (a user sees only nodes for
        // groups they own). Renamed /node_status → /nodes.
        .route("/nodes", axum::routing::get(stats::get_node_status))
        // v0.4.10: manually delete a node status record. Admin-only since
        // v0.4.12; since v1.2.13 the group need not still exist. Renamed
        // /node_status/{id} → /nodes/{id}.
        .route(
            "/nodes/{group_id}",
            axum::routing::delete(stats::delete_node_status),
        )
        // An admin's own name for one machine of a group (empty clears it).
        .route(
            "/nodes/{group_id}/label/{node_id}",
            axum::routing::put(stats::set_node_label),
        )
        // Switch one machine's latency monitor on or off (the panel's side only).
        .route(
            "/nodes/{group_id}/latency/{node_id}",
            axum::routing::put(stats::set_node_latency),
        )
        // v1.0.10: admin triggers a directed self-upgrade on one node.
        .route(
            "/nodes/{group_id}/upgrade/{node_id}",
            axum::routing::post(stats::upgrade_node),
        )
        // System
        .route("/system/version", axum::routing::get(system::get_version))
        // v1.2.11: one-click panel update. The panel only drops a request; a
        // systemd unit on the host does the update (see panel_update.rs).
        .route(
            "/system/panel-update",
            axum::routing::get(panel_update::get_panel_update)
                .post(panel_update::start_panel_update),
        )
        // Public, unauthenticated health probe (status + version only). Used by
        // deploy.sh and external monitors; NOT behind AdminOnly.
        .route("/health", axum::routing::get(system::health))
        // WebSocket (node control channel)
        .route("/node/ws", axum::routing::get(ws::node_ws_handler))
        // Node (polled by relay-node binary)
        .route("/node/config", axum::routing::get(node::get_config))
        .route(
            "/node/report_traffic",
            axum::routing::post(node::report_traffic),
        )
        .route(
            "/node/report_status",
            axum::routing::post(node::report_status),
        )
        // v0.4.8: node reports diagnosis probe results back (authenticated by
        // NODE_TOKEN, same channel as report_status).
        .route(
            "/node/diagnose_result",
            axum::routing::post(diagnose::receive_diagnose_result),
        )
        // v1.2.9: node reports a FAILED self-upgrade (same auth). There is no
        // success counterpart — a successful upgrade exits the process, and the
        // node's new version arrives in the ordinary status report.
        .route(
            "/node/upgrade_result",
            axum::routing::post(stats::receive_upgrade_result),
        )
}
