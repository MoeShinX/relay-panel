use super::SqliteRepository;
use crate::db::error::DbError;
use crate::db::repo::*;
use async_trait::async_trait;
use relay_shared::models::ForwardRule;

// ── RuleRepository ──

#[async_trait]
impl RuleRepository for SqliteRepository {
    async fn list_rules(&self, scope: &ResourceScope) -> Result<Vec<ForwardRule>, DbError> {
        let mut rules: Vec<ForwardRule> = match scope.owner_id() {
            None => sqlx::query_as("SELECT * FROM forward_rules ORDER BY id"),
            Some(uid) => {
                sqlx::query_as("SELECT * FROM forward_rules WHERE uid = ? ORDER BY id").bind(uid)
            }
        }
        .fetch_all(&self.pool)
        .await?;
        if rules.is_empty() {
            return Ok(rules);
        }
        let all_targets: Vec<relay_shared::models::ForwardRuleTarget> = match scope.owner_id() {
            None => {
                sqlx::query_as("SELECT * FROM forward_rule_targets ORDER BY rule_id, position, id")
                    .fetch_all(&self.pool)
                    .await?
            }
            Some(uid) => {
                sqlx::query_as(
                    "SELECT frt.* FROM forward_rule_targets frt \
                 JOIN forward_rules fr ON fr.id = frt.rule_id \
                 WHERE fr.uid = ? ORDER BY frt.rule_id, frt.position, frt.id",
                )
                .bind(uid)
                .fetch_all(&self.pool)
                .await?
            }
        };
        let mut by_rule: std::collections::HashMap<
            i64,
            Vec<relay_shared::models::ForwardRuleTarget>,
        > = std::collections::HashMap::with_capacity(rules.len());
        for t in all_targets {
            by_rule.entry(t.rule_id).or_default().push(t);
        }
        for rule in &mut rules {
            if let Some(ts) = by_rule.remove(&rule.id) {
                rule.targets = ts;
            }
        }
        Ok(rules)
    }

    async fn find_rule_by_id(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
    ) -> Result<Option<ForwardRule>, DbError> {
        let mut rule: Option<ForwardRule> = match scope.owner_id() {
            None => sqlx::query_as("SELECT * FROM forward_rules WHERE id = ?").bind(rule_id),
            Some(uid) => sqlx::query_as("SELECT * FROM forward_rules WHERE id = ? AND uid = ?")
                .bind(rule_id)
                .bind(uid),
        }
        .fetch_optional(&self.pool)
        .await?;
        if let Some(r) = &mut rule {
            r.targets = self.list_rule_targets(r.id, scope).await?;
        }
        Ok(rule)
    }

    async fn list_rule_targets(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
    ) -> Result<Vec<relay_shared::models::ForwardRuleTarget>, DbError> {
        let targets = match scope.owner_id() {
            None => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = ? ORDER BY position, id",
            )
            .bind(rule_id),
            Some(uid) => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = ? AND EXISTS \
                 (SELECT 1 FROM forward_rules WHERE id = forward_rule_targets.rule_id AND uid = ?) \
                 ORDER BY position, id",
            )
            .bind(rule_id)
            .bind(uid),
        }
        .fetch_all(&self.pool)
        .await?;
        Ok(targets)
    }

    async fn list_enabled_rule_targets(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
    ) -> Result<Vec<relay_shared::models::ForwardRuleTarget>, DbError> {
        let targets = match scope.owner_id() {
            None => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = ? AND enabled = 1 ORDER BY position, id",
            )
            .bind(rule_id),
            Some(uid) => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = ? AND enabled = 1 AND EXISTS \
                 (SELECT 1 FROM forward_rules WHERE id = forward_rule_targets.rule_id AND uid = ?) \
                 ORDER BY position, id",
            )
            .bind(rule_id)
            .bind(uid),
        }
        .fetch_all(&self.pool)
        .await?;
        Ok(targets)
    }

    async fn replace_rule_targets(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
        targets: &[relay_shared::protocol::RuleTargetRequest],
    ) -> Result<(), DbError> {
        // Scope guard: under Owner scope, no-op unless the rule is owned by uid.
        // Correctness over cleverness — a 0-row DELETE/INSERT under a foreign
        // rule would corrupt the rule's target list, so we bail before the tx.
        if let Some(uid) = scope.owner_id() {
            let owned: Option<(i64,)> =
                sqlx::query_as("SELECT 1 FROM forward_rules WHERE id = ? AND uid = ?")
                    .bind(rule_id)
                    .bind(uid)
                    .fetch_optional(&self.pool)
                    .await?;
            if owned.is_none() {
                return Ok(());
            }
        }
        let mut tx = self.begin_write().await?;
        sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = ?")
            .bind(rule_id)
            .execute(&mut *tx)
            .await?;
        for (idx, target) in targets.iter().enumerate() {
            sqlx::query(
                "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(rule_id)
            .bind(target.host.trim())
            .bind(target.port as i32)
            .bind(idx as i32 + 1)
            .bind(target.enabled)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn set_rule_load_balance_strategy(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
        strategy: &str,
    ) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("UPDATE forward_rules SET load_balance_strategy = ? WHERE id = ?")
                .bind(strategy)
                .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET load_balance_strategy = ? WHERE id = ? AND uid = ?",
            )
            .bind(strategy)
            .bind(rule_id)
            .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn set_rule_rate_limits(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
        upload_limit_mbps: i32,
        download_limit_mbps: i32,
    ) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query(
                "UPDATE forward_rules SET upload_limit_mbps = ?, download_limit_mbps = ? WHERE id = ?",
            )
            .bind(upload_limit_mbps)
            .bind(download_limit_mbps)
            .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET upload_limit_mbps = ?, download_limit_mbps = ? \
                 WHERE id = ? AND uid = ?",
            )
            .bind(upload_limit_mbps)
            .bind(download_limit_mbps)
            .bind(rule_id)
            .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn set_rule_connection_controls(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
        max_connections: i32,
        auto_restart_minutes: i32,
    ) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query(
                "UPDATE forward_rules SET max_connections = ?, auto_restart_minutes = ? WHERE id = ?",
            )
            .bind(max_connections)
            .bind(auto_restart_minutes)
            .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET max_connections = ?, auto_restart_minutes = ? \
                 WHERE id = ? AND uid = ?",
            )
            .bind(max_connections)
            .bind(auto_restart_minutes)
            .bind(rule_id)
            .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn list_auto_restart_rules(&self) -> Result<Vec<(i64, i64, i32)>, DbError> {
        // Paused rules are excluded here rather than at the scheduler: a paused
        // rule has no listener on any node, so restarting it would be a
        // guaranteed no-op that still costs a WS round-trip per node per tick.
        Ok(sqlx::query_as(
            "SELECT id, device_group_in, auto_restart_minutes FROM forward_rules \
             WHERE auto_restart_minutes > 0 AND paused = 0",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn set_rule_tunnel_profile(
        &self,
        rule_id: i64,
        scope: &ResourceScope,
        profile_id: Option<i64>,
    ) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("UPDATE forward_rules SET tunnel_profile_id = ? WHERE id = ?")
                .bind(profile_id)
                .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET tunnel_profile_id = ? WHERE id = ? AND uid = ?",
            )
            .bind(profile_id)
            .bind(rule_id)
            .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn list_group_port_protocols(
        &self,
        device_group_in: i64,
    ) -> Result<Vec<(i32, String)>, DbError> {
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT listen_port, protocol FROM forward_rules WHERE device_group_in = ?",
        )
        .bind(device_group_in)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn group_port_range(&self, group_id: i64) -> Result<Option<String>, DbError> {
        // port_range is TEXT NOT NULL, so the Option here reflects row existence
        // (missing group -> None), not a null column.
        let range: Option<String> =
            sqlx::query_scalar("SELECT port_range FROM device_groups WHERE id = ?")
                .bind(group_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(range)
    }

    async fn count_by_uid(&self, uid: i64) -> Result<i64, DbError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM forward_rules WHERE uid = ?")
            .bind(uid)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    async fn max_rules_for_uid(&self, uid: i64) -> Result<i32, DbError> {
        // COALESCE maps SQL NULL → 0. max_rules is NOT NULL in the schema, but
        // keep COALESCE for defense-in-depth against manual DB edits.
        let max_rules: i32 =
            sqlx::query_scalar("SELECT COALESCE(max_rules, 0) FROM users WHERE id = ?")
                .bind(uid)
                .fetch_one(&self.pool)
                .await?;
        Ok(max_rules)
    }

    async fn insert_quota_guarded(
        &self,
        name: &str,
        uid: i64,
        listen_port: i32,
        protocol: &str,
        public_transport: &str,
        node_transport: &str,
        route_mode: &str,
        entry_transport: &str,
        ws_path: Option<&str>,
        device_group_in: i64,
        device_group_out: Option<i64>,
        forward_mode: &str,
        target_addr: &str,
        target_port: i32,
    ) -> Result<u64, DbError> {
        // v0.4.11 PR4: socket-type the candidate occupies, derived from protocol.
        let needs_tcp = matches!(protocol, "tcp" | "tcp_udp");
        let needs_udp = matches!(protocol, "udp" | "tcp_udp");

        // BEGIN IMMEDIATE acquires the write lock up front, so the
        // port-conflict pre-check and the INSERT are indivisible against a
        // concurrent creator. A plain (deferred) BEGIN would only take the
        // lock at first write, leaving a check-then-insert TOCTOU window. The
        // partial unique indexes are still the authoritative DB-layer backstop.
        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

        // Port-conflict pre-check: same inbound group + same port + an
        // overlapping socket type (TCP-bearing vs TCP-bearing, UDP-bearing vs
        // UDP-bearing). A pure-TCP and a pure-UDP rule do NOT conflict.
        let conflict: Result<Option<(i64,)>, sqlx::Error> = sqlx::query_as(
            "SELECT 1 FROM forward_rules \
             WHERE device_group_in = ? AND listen_port = ? \
               AND ( (? = 1 AND protocol IN ('tcp', 'tcp_udp')) \
                  OR (? = 1 AND protocol IN ('udp', 'tcp_udp')) ) \
             LIMIT 1",
        )
        .bind(device_group_in)
        .bind(listen_port)
        .bind(needs_tcp as i32)
        .bind(needs_udp as i32)
        .fetch_optional(&mut *conn)
        .await;
        match conflict {
            Ok(Some(_)) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                return Err(DbError::PortConflict);
            }
            Ok(None) => {}
            Err(e) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                return Err(e.into());
            }
        }

        // Atomic quota-guarded INSERT: the WHERE clause is evaluated as part of
        // the same statement. max_rules = 0 means unlimited. If the quota is
        // full the SELECT yields no rows → 0 rows affected, which the caller
        // translates to a 400. Parameters are bound in SQL order: first the row
        // values, then the three uid params used by the WHERE subqueries.
        let result = sqlx::query(
            "INSERT INTO forward_rules \
               (name, uid, listen_port, protocol, public_transport, node_transport, \
                route_mode, entry_transport, ws_path, \
                device_group_in, device_group_out, forward_mode, target_addr, target_port) \
             SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? \
             WHERE (SELECT max_rules FROM users WHERE id = ?) = 0 \
                OR (SELECT COUNT(*) FROM forward_rules WHERE uid = ?) \
                   < (SELECT max_rules FROM users WHERE id = ?)",
        )
        .bind(name)
        .bind(uid)
        .bind(listen_port)
        .bind(protocol)
        .bind(public_transport)
        .bind(node_transport)
        .bind(route_mode)
        .bind(entry_transport) // legacy entry_transport mirrors public_transport
        .bind(ws_path)
        .bind(device_group_in)
        .bind(device_group_out)
        .bind(forward_mode)
        .bind(target_addr)
        .bind(target_port)
        .bind(uid) // max_rules subquery (unlimited check)
        .bind(uid) // COUNT(*) subquery
        .bind(uid) // max_rules subquery (limit check)
        .execute(&mut *conn)
        .await;

        match result {
            Ok(r) => {
                sqlx::query("COMMIT").execute(&mut *conn).await?;
                Ok(r.rows_affected())
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                Err(e.into())
            }
        }
    }

    async fn create_rule_full(
        &self,
        name: &str,
        uid: i64,
        listen_port: i32,
        protocol: &str,
        public_transport: &str,
        node_transport: &str,
        route_mode: &str,
        entry_transport: &str,
        ws_path: Option<&str>,
        device_group_in: i64,
        device_group_out: Option<i64>,
        forward_mode: &str,
        target_addr: &str,
        target_port: i32,
        targets: &[relay_shared::protocol::RuleTargetRequest],
        load_balance_strategy: &str,
        upload_limit_mbps: i32,
        download_limit_mbps: i32,
        tunnel_profile_id: Option<i64>,
        check_owner_authorization: bool,
        proxy_protocol: &crate::db::repo::RuleProxyProtocol,
        category: &str,
    ) -> Result<Option<i64>, DbError> {
        // v1.2: atomic create. Same BEGIN IMMEDIATE + conflict pre-check +
        // quota-guarded INSERT shape as insert_quota_guarded, but the INSERT is
        // followed by the targets / LB / rate-limit / tunnel writes INSIDE the
        // same transaction, and the new row's id comes from last_insert_rowid()
        // instead of a post-commit (owner_uid, listen_port) re-lookup (which
        // was wrong when two inbound groups reused a port — see trait docs).

        let needs_tcp = matches!(protocol, "tcp" | "tcp_udp");
        let needs_udp = matches!(protocol, "udp" | "tcp_udp");

        let mut conn = self.pool.acquire().await?;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

        // Convert any sqlx error into a ROLLBACK + DbError early return, so the
        // body stays linear (no per-statement match arms). The macro evaluates
        // to `!` (it always returns), so `try_!(expr)` is well-typed for any
        // sqlx::Error-producing statement.
        macro_rules! try_ {
            ($conn:expr, $expr:expr) => {
                match $expr {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = sqlx::query("ROLLBACK").execute(&mut *$conn).await;
                        return Err(DbError::from(e));
                    }
                }
            };
        }

        // v1.2.12: the owner's authorization for this group, re-checked under
        // the write lock (see the trait docs): a revocation committed after the
        // API's check paused the rules that existed then, not this one.
        if check_owner_authorization {
            let allowed = try_!(
                conn,
                super::user_groups::owner_may_use_group(&mut conn, uid, device_group_in).await
            );
            if !allowed {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                return Err(DbError::GroupNotAuthorized);
            }
        }

        // Port-conflict pre-check (socket-type aware, scoped to the group).
        let conflict: Option<(i64,)> = try_!(
            conn,
            sqlx::query_as(
                "SELECT 1 FROM forward_rules \
                 WHERE device_group_in = ? AND listen_port = ? \
                   AND ( (? = 1 AND protocol IN ('tcp', 'tcp_udp')) \
                      OR (? = 1 AND protocol IN ('udp', 'tcp_udp')) ) \
                 LIMIT 1",
            )
            .bind(device_group_in)
            .bind(listen_port)
            .bind(needs_tcp as i32)
            .bind(needs_udp as i32)
            .fetch_optional(&mut *conn)
            .await
        );
        if conflict.is_some() {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(DbError::PortConflict);
        }

        // Atomic quota-guarded INSERT. 0 rows affected ⇒ quota exhausted.
        let result = try_!(
            conn,
            sqlx::query(
                "INSERT INTO forward_rules \
                   (name, uid, listen_port, protocol, public_transport, node_transport, \
                    route_mode, entry_transport, ws_path, \
                    device_group_in, device_group_out, forward_mode, target_addr, target_port) \
                 SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? \
                 WHERE (SELECT max_rules FROM users WHERE id = ?) = 0 \
                    OR (SELECT COUNT(*) FROM forward_rules WHERE uid = ?) \
                       < (SELECT max_rules FROM users WHERE id = ?)",
            )
            .bind(name)
            .bind(uid)
            .bind(listen_port)
            .bind(protocol)
            .bind(public_transport)
            .bind(node_transport)
            .bind(route_mode)
            .bind(entry_transport)
            .bind(ws_path)
            .bind(device_group_in)
            .bind(device_group_out)
            .bind(forward_mode)
            .bind(target_addr)
            .bind(target_port)
            .bind(uid)
            .bind(uid)
            .bind(uid)
            .execute(&mut *conn)
            .await
        );

        if result.rows_affected() == 0 {
            // Quota exhausted — nothing was inserted. The tx made no writes, so
            // COMMIT it cleanly and report None to the caller.
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            return Ok(None);
        }
        let rule_id = result.last_insert_rowid();

        // Targets: DELETE-then-INSERT keeps the SQL identical to
        // replace_rule_targets (the row is brand new, so there are none).
        try_!(
            conn,
            sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = ?")
                .bind(rule_id)
                .execute(&mut *conn)
                .await
        );
        for (idx, target) in targets.iter().enumerate() {
            try_!(
                conn,
                sqlx::query(
                    "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(rule_id)
                .bind(target.host.trim())
                .bind(target.port as i32)
                .bind(idx as i32 + 1)
                .bind(target.enabled)
                .execute(&mut *conn)
                .await
            );
        }

        // Load-balance strategy: only written when not "first" (the column
        // default), matching the service's pre-v1.2 conditional.
        if load_balance_strategy != "first" {
            try_!(
                conn,
                sqlx::query("UPDATE forward_rules SET load_balance_strategy = ? WHERE id = ?")
                    .bind(load_balance_strategy)
                    .bind(rule_id)
                    .execute(&mut *conn)
                    .await
            );
        }

        // Rate limits: only written when either cap is non-zero (0 = unlimited
        // = the column default).
        // v1.2.15: PROXY protocol, written only when on (the column defaults
        // are off), in the same transaction as the rule.
        if *proxy_protocol != crate::db::repo::RuleProxyProtocol::default() {
            try_!(
                conn,
                sqlx::query(
                    "UPDATE forward_rules SET proxy_protocol_send = ?, proxy_protocol_accept = ?, \
                     proxy_protocol_trusted = ? WHERE id = ?",
                )
                .bind(&proxy_protocol.send)
                .bind(proxy_protocol.accept)
                .bind(&proxy_protocol.trusted)
                .bind(rule_id)
                .execute(&mut *conn)
                .await
            );
        }

        if upload_limit_mbps != 0 || download_limit_mbps != 0 {
            try_!(
                conn,
                sqlx::query(
                    "UPDATE forward_rules SET upload_limit_mbps = ?, download_limit_mbps = ? \
                     WHERE id = ?",
                )
                .bind(upload_limit_mbps)
                .bind(download_limit_mbps)
                .bind(rule_id)
                .execute(&mut *conn)
                .await
            );
        }

        // Tunnel profile: only written when Some (Raw transport rules never
        // reach here with a profile — the service rejects that combination
        // earlier).
        if let Some(pid) = tunnel_profile_id {
            try_!(
                conn,
                sqlx::query("UPDATE forward_rules SET tunnel_profile_id = ? WHERE id = ?")
                    .bind(pid)
                    .bind(rule_id)
                    .execute(&mut *conn)
                    .await
            );
        }

        if !category.is_empty() {
            try_!(
                conn,
                sqlx::query("UPDATE forward_rules SET category = ? WHERE id = ?")
                    .bind(category)
                    .bind(rule_id)
                    .execute(&mut *conn)
                    .await
            );
        }

        sqlx::query("COMMIT").execute(&mut *conn).await?;
        Ok(Some(rule_id))
    }

    async fn find_transport_by_id(
        &self,
        id: i64,
        scope: &ResourceScope,
    ) -> Result<Option<(String, String)>, DbError> {
        let row: Option<(String, String)> = match scope.owner_id() {
            None => {
                sqlx::query_as("SELECT protocol, public_transport FROM forward_rules WHERE id = ?")
                    .bind(id)
            }
            Some(uid) => sqlx::query_as(
                "SELECT protocol, public_transport FROM forward_rules WHERE id = ? AND uid = ?",
            )
            .bind(id)
            .bind(uid),
        }
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn find_device_group_out_by_id(
        &self,
        id: i64,
        scope: &ResourceScope,
    ) -> Result<Option<Option<i64>>, DbError> {
        let row: Option<(Option<i64>,)> = match scope.owner_id() {
            None => {
                sqlx::query_as("SELECT device_group_out FROM forward_rules WHERE id = ?").bind(id)
            }
            Some(uid) => sqlx::query_as(
                "SELECT device_group_out FROM forward_rules WHERE id = ? AND uid = ?",
            )
            .bind(id)
            .bind(uid),
        }
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(v,)| v))
    }

    async fn update_rule_full(
        &self,
        id: i64,
        scope: &ResourceScope,
        u: &RuleUpdate<'_>,
    ) -> Result<u64, DbError> {
        // Build the SET clause from the present fields, in the SAME order the
        // values are bound below. public_transport carries the two derived
        // mirror columns (node_transport, entry_transport) whenever it is set.
        let mut sets: Vec<&str> = Vec::new();
        if u.name.is_some() {
            sets.push("name = ?");
        }
        if u.listen_port.is_some() {
            sets.push("listen_port = ?");
        }
        if u.protocol.is_some() {
            sets.push("protocol = ?");
        }
        if u.public_transport.is_some() {
            sets.push("public_transport = ?");
            sets.push("node_transport = ?");
            sets.push("entry_transport = ?");
        }
        if u.route_mode.is_some() {
            sets.push("route_mode = ?");
        }
        if u.ws_path.is_some() {
            sets.push("ws_path = ?");
        }
        if u.device_group_in.is_some() {
            sets.push("device_group_in = ?");
        }
        if u.device_group_out.is_some() {
            sets.push("device_group_out = ?");
        }
        if u.forward_mode.is_some() {
            sets.push("forward_mode = ?");
        }
        if u.target_addr.is_some() {
            sets.push("target_addr = ?");
        }
        if u.target_port.is_some() {
            sets.push("target_port = ?");
        }
        if u.paused.is_some() {
            sets.push("paused = ?");
            // v1.0.8: an explicit paused write is always a human action (the
            // on/off switch, batch pause/resume) — clear auto_paused so a later
            // buy_plan re-authorization doesn't treat this rule as something IT
            // needs to reconcile.
            sets.push("auto_paused = 0");
        }
        // v1.2.12: columns that used to be written one call each after the
        // main UPDATE — so an edit that failed half-way had already changed
        // some of them. Each is its own column: an omitted one stays as it is.
        if u.load_balance_strategy.is_some() {
            sets.push("load_balance_strategy = ?");
        }
        if u.upload_limit_mbps.is_some() {
            sets.push("upload_limit_mbps = ?");
        }
        if u.download_limit_mbps.is_some() {
            sets.push("download_limit_mbps = ?");
        }
        if u.max_connections.is_some() {
            sets.push("max_connections = ?");
        }
        if u.auto_restart_minutes.is_some() {
            sets.push("auto_restart_minutes = ?");
        }
        if u.tunnel_profile_id.is_some() {
            sets.push("tunnel_profile_id = ?");
        }
        if u.proxy_protocol_send.is_some() {
            sets.push("proxy_protocol_send = ?");
        }
        if u.proxy_protocol_accept.is_some() {
            sets.push("proxy_protocol_accept = ?");
        }
        if u.proxy_protocol_trusted.is_some() {
            sets.push("proxy_protocol_trusted = ?");
        }
        if u.category.is_some() {
            sets.push("category = ?");
        }
        if sets.is_empty() && u.targets.is_none() {
            return Ok(0);
        }

        // BEGIN IMMEDIATE takes SQLite's write lock up front, so nothing read
        // below — paused state, quota count, authorization — can go stale
        // before the write: every other writer, an authorization change
        // included, runs entirely before this transaction or waits for it.
        // A Transaction rolls back on drop, so `?` is safe everywhere below.
        let mut tx = self.begin_write().await?;
        let rule: Option<(i64, bool, i64)> = match scope.owner_id() {
            None => sqlx::query_as(
                "SELECT uid, paused, device_group_in FROM forward_rules WHERE id = ?",
            )
            .bind(id),
            Some(uid) => sqlx::query_as(
                "SELECT uid, paused, device_group_in FROM forward_rules WHERE id = ? AND uid = ?",
            )
            .bind(id)
            .bind(uid),
        }
        .fetch_optional(&mut *tx)
        .await?;
        let Some((uid, is_paused, group_in)) = rule else {
            return Ok(0);
        };

        // v1.2.12: resuming the rule, or moving it to another inbound group,
        // needs the owner's authorization for that group as it is NOW. The API
        // checks before this transaction; an authorization revoked in between
        // paused the owner's rules as they were then, and this one would have
        // come back (or moved) unauthorized.
        if u.check_owner_authorization && (u.paused == Some(false) || u.device_group_in.is_some()) {
            let group = u.device_group_in.unwrap_or(group_in);
            if !super::user_groups::owner_may_use_group(&mut tx, uid, group).await? {
                return Err(DbError::GroupNotAuthorized);
            }
        }

        // A manual resume is a state transition into the same active-rule pool
        // guarded by insert_quota_guarded / create_rule_full.
        if u.paused == Some(false) && is_paused {
            let max_rules: i32 =
                sqlx::query_scalar("SELECT COALESCE(max_rules, 0) FROM users WHERE id = ?")
                    .bind(uid)
                    .fetch_one(&mut *tx)
                    .await?;
            let active_rules: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM forward_rules WHERE uid = ? AND paused = 0",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
            if max_rules > 0 && active_rules >= i64::from(max_rules) {
                return Err(DbError::QuotaExceeded);
            }
        }

        if let Some(targets) = u.targets {
            sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            for (idx, target) in targets.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(id)
                .bind(target.host.trim())
                .bind(target.port as i32)
                .bind(idx as i32 + 1)
                .bind(target.enabled)
                .execute(&mut *tx)
                .await?;
            }
        }

        if !sets.is_empty() {
            // The scope was checked above, in this transaction.
            let sql = format!("UPDATE forward_rules SET {} WHERE id = ?", sets.join(", "));
            let mut q = sqlx::query(&sql);
            if let Some(v) = u.name {
                q = q.bind(v);
            }
            if let Some(v) = u.listen_port {
                q = q.bind(v);
            }
            if let Some(v) = u.protocol {
                q = q.bind(v);
            }
            // public_transport: bind THREE values (public, derived node, legacy mirror).
            if let Some(v) = u.public_transport {
                q = q.bind(v);
                q = q.bind(u.node_transport.unwrap_or(v));
                q = q.bind(u.entry_transport.unwrap_or(v));
            }
            if let Some(v) = u.route_mode {
                q = q.bind(v);
            }
            // ws_path: outer Some → "update this column"; inner None → NULL.
            if let Some(v) = u.ws_path {
                q = q.bind(v);
            }
            if let Some(v) = u.device_group_in {
                q = q.bind(v);
            }
            if let Some(v) = u.device_group_out {
                q = q.bind(v);
            }
            if let Some(v) = u.forward_mode {
                q = q.bind(v);
            }
            if let Some(v) = u.target_addr {
                q = q.bind(v);
            }
            if let Some(v) = u.target_port {
                q = q.bind(v);
            }
            if let Some(v) = u.paused {
                q = q.bind(v);
            }
            if let Some(v) = u.load_balance_strategy {
                q = q.bind(v);
            }
            if let Some(v) = u.upload_limit_mbps {
                q = q.bind(v);
            }
            if let Some(v) = u.download_limit_mbps {
                q = q.bind(v);
            }
            if let Some(v) = u.max_connections {
                q = q.bind(v);
            }
            if let Some(v) = u.auto_restart_minutes {
                q = q.bind(v);
            }
            if let Some(v) = u.tunnel_profile_id {
                q = q.bind(v);
            }
            if let Some(v) = u.proxy_protocol_send {
                q = q.bind(v);
            }
            if let Some(v) = u.proxy_protocol_accept {
                q = q.bind(v);
            }
            if let Some(v) = u.proxy_protocol_trusted {
                q = q.bind(v);
            }
            if let Some(v) = u.category {
                q = q.bind(v);
            }
            q.bind(id).execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(1)
    }

    async fn increment_rule_traffic(
        &self,
        id: i64,
        upload: u64,
        download: u64,
    ) -> Result<(), DbError> {
        // NOTE: this overload is unused by node.rs (which uses apply_traffic_batch
        // for atomicity), but is part of the trait contract for any future
        // single-rule increment use case. Upload/download are added together
        // into the single i64 traffic_used column.
        sqlx::query("UPDATE forward_rules SET traffic_used = traffic_used + ? + ? WHERE id = ?")
            .bind(upload as i64)
            .bind(download as i64)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn find_rule_owner(
        &self,
        rule_id: i64,
        device_group_in: i64,
    ) -> Result<Option<(i64, i64)>, DbError> {
        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT id, uid FROM forward_rules WHERE id = ? AND device_group_in = ?",
        )
        .bind(rule_id)
        .bind(device_group_in)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn delete_rule(&self, id: i64, scope: &ResourceScope) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("DELETE FROM forward_rules WHERE id = ?").bind(id),
            Some(uid) => sqlx::query("DELETE FROM forward_rules WHERE id = ? AND uid = ?")
                .bind(id)
                .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn reset_rule_traffic(&self, id: i64, scope: &ResourceScope) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("UPDATE forward_rules SET traffic_used = 0 WHERE id = ?").bind(id),
            Some(uid) => {
                sqlx::query("UPDATE forward_rules SET traffic_used = 0 WHERE id = ? AND uid = ?")
                    .bind(id)
                    .bind(uid)
            }
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn delete_rules_by_uid(&self, uid: i64) -> Result<u64, DbError> {
        let result = sqlx::query("DELETE FROM forward_rules WHERE uid = ?")
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    async fn list_active_for_config(&self, group_id: i64) -> Result<Vec<ForwardRule>, DbError> {
        // The JOIN on users is the v0.3.5 WS-drift fix: a banned or over-quota
        // user's rules must be filtered from the node's config. The service
        // layer (config.rs) just iterates the result and resolves targets.
        //
        // v0.4.11 PR3 change: REMOVED the cross-owner defense filter. Previously
        // this enforced forward_rules.uid == device_groups(in).uid, which blocked
        // cross-user rules needed for shared inbound/outbound groups. Migration 24
        // (warnings mode) ensures new rules satisfy the invariant at creation time;
        // the defense filter is no longer needed here and would incorrectly reject
        // valid shared-inbound rules.
        // v1.0.8: FOUR gating conditions (banned, suspended, over-quota,
        // expired). suspended stops forwarding WITHOUT bumping token_version
        // (the user stays logged in). plan_expire_at is a TEXT UTC timestamp
        // comparable lexically with datetime('now'). NULL = no expiry.
        let rules: Vec<ForwardRule> = sqlx::query_as(
            "SELECT fr.* FROM forward_rules fr \
             JOIN users u ON fr.uid = u.id \
             WHERE fr.device_group_in = ? AND fr.paused = 0 \
             AND u.banned = 0 \
             AND u.suspended = 0 \
             AND (u.admin = 1 OR u.traffic_limit = 0 OR u.traffic_used < u.traffic_limit) \
             AND (u.admin = 1 OR u.plan_expire_at IS NULL OR u.plan_expire_at > datetime('now'))",
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rules)
    }

    async fn list_enabled_targets_for_group(
        &self,
        group_id: i64,
    ) -> Result<std::collections::HashMap<i64, Vec<relay_shared::models::ForwardRuleTarget>>, DbError>
    {
        let rows: Vec<relay_shared::models::ForwardRuleTarget> = sqlx::query_as(
            "SELECT frt.* FROM forward_rule_targets frt \
             JOIN forward_rules fr ON fr.id = frt.rule_id \
             WHERE fr.device_group_in = ? AND fr.paused = 0 AND frt.enabled = 1 \
             ORDER BY frt.rule_id, frt.position, frt.id",
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await?;
        let mut map: std::collections::HashMap<i64, Vec<relay_shared::models::ForwardRuleTarget>> =
            std::collections::HashMap::new();
        for t in rows {
            map.entry(t.rule_id).or_default().push(t);
        }
        Ok(map)
    }
}
