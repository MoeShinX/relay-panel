use super::PgRepository;
use crate::db::error::DbError;
use crate::db::repo::*;
use async_trait::async_trait;
use relay_shared::models::ForwardRule;

// ── RuleRepository ──

#[async_trait]
impl RuleRepository for PgRepository {
    async fn list_rules(&self, scope: &ResourceScope) -> Result<Vec<ForwardRule>, DbError> {
        let mut rules: Vec<ForwardRule> = match scope.owner_id() {
            None => sqlx::query_as("SELECT * FROM forward_rules ORDER BY id"),
            Some(uid) => {
                sqlx::query_as("SELECT * FROM forward_rules WHERE uid = $1 ORDER BY id").bind(uid)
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
                 WHERE fr.uid = $1 ORDER BY frt.rule_id, frt.position, frt.id",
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
            None => sqlx::query_as("SELECT * FROM forward_rules WHERE id = $1").bind(rule_id),
            Some(uid) => sqlx::query_as("SELECT * FROM forward_rules WHERE id = $1 AND uid = $2")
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
                "SELECT * FROM forward_rule_targets WHERE rule_id = $1 ORDER BY position, id",
            )
            .bind(rule_id),
            Some(uid) => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = $1 AND EXISTS \
                 (SELECT 1 FROM forward_rules WHERE id = forward_rule_targets.rule_id AND uid = $2) \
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
                "SELECT * FROM forward_rule_targets WHERE rule_id = $1 AND enabled = TRUE ORDER BY position, id",
            )
            .bind(rule_id),
            Some(uid) => sqlx::query_as(
                "SELECT * FROM forward_rule_targets WHERE rule_id = $1 AND enabled = TRUE AND EXISTS \
                 (SELECT 1 FROM forward_rules WHERE id = forward_rule_targets.rule_id AND uid = $2) \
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
        if let Some(uid) = scope.owner_id() {
            let owned: Option<(i32,)> =
                sqlx::query_as("SELECT 1 FROM forward_rules WHERE id = $1 AND uid = $2")
                    .bind(rule_id)
                    .bind(uid)
                    .fetch_optional(&self.pool)
                    .await?;
            if owned.is_none() {
                return Ok(());
            }
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = $1")
            .bind(rule_id)
            .execute(&mut *tx)
            .await?;
        for (idx, target) in targets.iter().enumerate() {
            sqlx::query(
                "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                 VALUES ($1, $2, $3, $4, $5)",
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
            None => {
                sqlx::query("UPDATE forward_rules SET load_balance_strategy = $1 WHERE id = $2")
                    .bind(strategy)
                    .bind(rule_id)
            }
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET load_balance_strategy = $1 WHERE id = $2 AND uid = $3",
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
                "UPDATE forward_rules SET upload_limit_mbps = $1, download_limit_mbps = $2 WHERE id = $3",
            )
            .bind(upload_limit_mbps)
            .bind(download_limit_mbps)
            .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET upload_limit_mbps = $1, download_limit_mbps = $2 \
                 WHERE id = $3 AND uid = $4",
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
                "UPDATE forward_rules SET max_connections = $1, auto_restart_minutes = $2 WHERE id = $3",
            )
            .bind(max_connections)
            .bind(auto_restart_minutes)
            .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET max_connections = $1, auto_restart_minutes = $2 \
                 WHERE id = $3 AND uid = $4",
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
        // `paused = FALSE` — PG stores paused as a real BOOLEAN, unlike SQLite's
        // INTEGER 0/1. See the exclusion rationale in the SQLite implementation.
        Ok(sqlx::query_as(
            "SELECT id, device_group_in, auto_restart_minutes FROM forward_rules \
             WHERE auto_restart_minutes > 0 AND paused = FALSE",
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
            None => sqlx::query("UPDATE forward_rules SET tunnel_profile_id = $1 WHERE id = $2")
                .bind(profile_id)
                .bind(rule_id),
            Some(uid) => sqlx::query(
                "UPDATE forward_rules SET tunnel_profile_id = $1 WHERE id = $2 AND uid = $3",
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
            "SELECT listen_port, protocol FROM forward_rules WHERE device_group_in = $1",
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
            sqlx::query_scalar("SELECT port_range FROM device_groups WHERE id = $1")
                .bind(group_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(range)
    }

    async fn count_by_uid(&self, uid: i64) -> Result<i64, DbError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM forward_rules WHERE uid = $1")
            .bind(uid)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    async fn max_rules_for_uid(&self, uid: i64) -> Result<i32, DbError> {
        let max_rules: i32 =
            sqlx::query_scalar("SELECT COALESCE(max_rules, 0) FROM users WHERE id = $1")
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
        // v0.4.4: serialize concurrent inserts for the SAME user with a row lock.
        // PostgreSQL's MVCC means two concurrent transactions can both read the
        // same COUNT(*) and both pass the quota check, overshooting max_rules.
        // SQLite avoids this via single-writer serialization; PG needs an
        // explicit lock. We take `SELECT ... FOR UPDATE` on the user row inside a
        // transaction, so a second creator for the same uid blocks until the
        // first commits and then re-evaluates the (now-updated) count.
        //
        // v0.4.11 PR4: ALSO serialize concurrent inserts for the SAME inbound
        // group with a per-group advisory xact lock, so the port-conflict
        // pre-check below is race-safe (two users sharing one group can't both
        // pass the check for the same port). Lock order is ALWAYS advisory(group)
        // then row(user) across every caller, so no deadlock cycle can form.
        //
        // The INSERT keeps its own WHERE guard as the authoritative quota check
        // and the partial unique indexes are the authoritative port backstop;
        // the locks only make the reads stable for the duration.
        let needs_tcp = matches!(protocol, "tcp" | "tcp_udp");
        let needs_udp = matches!(protocol, "udp" | "tcp_udp");

        let mut tx = self.pool.begin().await?;

        // Per-group advisory lock (released automatically at tx end).
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(device_group_in)
            .execute(&mut *tx)
            .await?;

        // Lock the user row. If the user doesn't exist, there's nothing to lock
        // and the INSERT's FK on uid would fail anyway — let it surface naturally.
        sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;

        // Port-conflict pre-check: same inbound group + same port + an
        // overlapping socket type. A pure-TCP and a pure-UDP rule do NOT conflict.
        let conflict: Result<Option<(i32,)>, sqlx::Error> = sqlx::query_as(
            "SELECT 1 FROM forward_rules \
             WHERE device_group_in = $1 AND listen_port = $2 \
               AND ( ($3 AND protocol IN ('tcp', 'tcp_udp')) \
                  OR ($4 AND protocol IN ('udp', 'tcp_udp')) ) \
             LIMIT 1",
        )
        .bind(device_group_in)
        .bind(listen_port)
        .bind(needs_tcp)
        .bind(needs_udp)
        .fetch_optional(&mut *tx)
        .await;
        match conflict {
            Ok(Some(_)) => {
                let _ = tx.rollback().await;
                return Err(DbError::PortConflict);
            }
            Ok(None) => {}
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e.into());
            }
        }

        // 14 row-value binds ($1..$14) + 3 uid binds for the WHERE subqueries
        // ($15..$17). Same atomic quota-guarded INSERT shape as SQLite.
        let result = sqlx::query(
            "INSERT INTO forward_rules \
               (name, uid, listen_port, protocol, public_transport, node_transport, \
                route_mode, entry_transport, ws_path, \
                device_group_in, device_group_out, forward_mode, target_addr, target_port) \
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14 \
             WHERE (SELECT max_rules FROM users WHERE id = $15) = 0 \
                OR (SELECT COUNT(*) FROM forward_rules WHERE uid = $16) \
                   < (SELECT max_rules FROM users WHERE id = $17)",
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
        .execute(&mut *tx)
        .await;

        match result {
            Ok(r) => {
                tx.commit().await?;
                Ok(r.rows_affected())
            }
            Err(e) => {
                // Roll back so the user-row lock is released; map the error
                // (e.g. UNIQUE on listen_port) the same way as elsewhere.
                let _ = tx.rollback().await;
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
        // v1.2: atomic create. Same advisory-xact-lock + user-row FOR UPDATE +
        // conflict pre-check + quota-guarded INSERT shape as
        // insert_quota_guarded, but the INSERT is a RETURNING-id, followed by
        // the targets / LB / rate-limit / tunnel writes INSIDE the same tx.
        // The new id comes from RETURNING (not a post-commit listen_port
        // re-lookup), so two inbound groups reusing a port can't cross-write.

        let needs_tcp = matches!(protocol, "tcp" | "tcp_udp");
        let needs_udp = matches!(protocol, "udp" | "tcp_udp");

        let mut tx = self.pool.begin().await?;

        // Convert any sqlx error into a rollback + DbError early return so the
        // body stays linear. Evaluates to `!`, so `try_!(expr)` is well-typed
        // for any sqlx::Error-producing statement.
        macro_rules! try_ {
            ($tx:expr, $expr:expr) => {
                match $expr {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = $tx.rollback().await;
                        return Err(DbError::from(e));
                    }
                }
            };
        }

        // Lock order: advisory(group) then row(user) — identical to
        // insert_quota_guarded so no deadlock cycle can form.
        try_!(
            tx,
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(device_group_in)
                .execute(&mut *tx)
                .await
        );

        try_!(
            tx,
            sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
        );

        // v1.2.12: the owner's authorization for this group, re-checked with
        // the owner row locked — the row every authorization change locks
        // first — so a revocation is either fully visible here or waits for
        // this rule and then pauses it (see the trait docs).
        if check_owner_authorization {
            let allowed = try_!(
                tx,
                super::user_groups::owner_may_use_group(&mut tx, uid, device_group_in).await
            );
            if !allowed {
                let _ = tx.rollback().await;
                return Err(DbError::GroupNotAuthorized);
            }
        }

        let conflict: Option<(i32,)> = try_!(
            tx,
            sqlx::query_as(
                "SELECT 1 FROM forward_rules \
                 WHERE device_group_in = $1 AND listen_port = $2 \
                   AND ( ($3 AND protocol IN ('tcp', 'tcp_udp')) \
                      OR ($4 AND protocol IN ('udp', 'tcp_udp')) ) \
                 LIMIT 1",
            )
            .bind(device_group_in)
            .bind(listen_port)
            .bind(needs_tcp)
            .bind(needs_udp)
            .fetch_optional(&mut *tx)
            .await
        );
        if conflict.is_some() {
            let _ = tx.rollback().await;
            return Err(DbError::PortConflict);
        }

        // RETURNING id so we get the new row's id directly. The WHERE quota
        // guard is the same as SQLite's; when it matches 0 rows the SELECT
        // yields no id → Option<i64> None → quota exhausted.
        let rule_id: Option<i64> = try_!(
            tx,
            sqlx::query_scalar(
                "INSERT INTO forward_rules \
                   (name, uid, listen_port, protocol, public_transport, node_transport, \
                    route_mode, entry_transport, ws_path, \
                    device_group_in, device_group_out, forward_mode, target_addr, target_port) \
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14 \
                 WHERE (SELECT max_rules FROM users WHERE id = $15) = 0 \
                    OR (SELECT COUNT(*) FROM forward_rules WHERE uid = $16) \
                       < (SELECT max_rules FROM users WHERE id = $17) \
                 RETURNING id",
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
            .fetch_optional(&mut *tx)
            .await
        );

        let Some(rule_id) = rule_id else {
            // Quota exhausted — nothing inserted. Commit the empty tx.
            tx.commit().await?;
            return Ok(None);
        };

        try_!(
            tx,
            sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = $1")
                .bind(rule_id)
                .execute(&mut *tx)
                .await
        );
        for (idx, target) in targets.iter().enumerate() {
            try_!(
                tx,
                sqlx::query(
                    "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(rule_id)
                .bind(target.host.trim())
                .bind(target.port as i32)
                .bind(idx as i32 + 1)
                .bind(target.enabled)
                .execute(&mut *tx)
                .await
            );
        }

        if load_balance_strategy != "first" {
            try_!(
                tx,
                sqlx::query("UPDATE forward_rules SET load_balance_strategy = $1 WHERE id = $2")
                    .bind(load_balance_strategy)
                    .bind(rule_id)
                    .execute(&mut *tx)
                    .await
            );
        }

        // v1.2.15: PROXY protocol, written only when on (the column defaults
        // are off), in the same transaction as the rule.
        if *proxy_protocol != crate::db::repo::RuleProxyProtocol::default() {
            try_!(
                tx,
                sqlx::query(
                    "UPDATE forward_rules SET proxy_protocol_send = $1, proxy_protocol_accept = $2, \
                     proxy_protocol_trusted = $3 WHERE id = $4",
                )
                .bind(&proxy_protocol.send)
                .bind(proxy_protocol.accept)
                .bind(&proxy_protocol.trusted)
                .bind(rule_id)
                .execute(&mut *tx)
                .await
            );
        }

        if upload_limit_mbps != 0 || download_limit_mbps != 0 {
            try_!(
                tx,
                sqlx::query(
                    "UPDATE forward_rules SET upload_limit_mbps = $1, download_limit_mbps = $2 \
                     WHERE id = $3",
                )
                .bind(upload_limit_mbps)
                .bind(download_limit_mbps)
                .bind(rule_id)
                .execute(&mut *tx)
                .await
            );
        }

        if let Some(pid) = tunnel_profile_id {
            try_!(
                tx,
                sqlx::query("UPDATE forward_rules SET tunnel_profile_id = $1 WHERE id = $2")
                    .bind(pid)
                    .bind(rule_id)
                    .execute(&mut *tx)
                    .await
            );
        }

        if !category.is_empty() {
            try_!(
                tx,
                sqlx::query("UPDATE forward_rules SET category = $1 WHERE id = $2")
                    .bind(category)
                    .bind(rule_id)
                    .execute(&mut *tx)
                    .await
            );
        }

        tx.commit().await?;
        Ok(Some(rule_id))
    }

    async fn find_transport_by_id(
        &self,
        id: i64,
        scope: &ResourceScope,
    ) -> Result<Option<(String, String)>, DbError> {
        let row: Option<(String, String)> = match scope.owner_id() {
            None => {
                sqlx::query_as("SELECT protocol, public_transport FROM forward_rules WHERE id = $1")
                    .bind(id)
            }
            Some(uid) => sqlx::query_as(
                "SELECT protocol, public_transport FROM forward_rules WHERE id = $1 AND uid = $2",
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
                sqlx::query_as("SELECT device_group_out FROM forward_rules WHERE id = $1").bind(id)
            }
            Some(uid) => sqlx::query_as(
                "SELECT device_group_out FROM forward_rules WHERE id = $1 AND uid = $2",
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
        // Same field order as SQLite. PG needs numbered placeholders; we walk
        // the SET list twice — once to know which fields are present, once to
        // bind them in order.
        let mut sets: Vec<&str> = Vec::new();
        if u.name.is_some() {
            sets.push("name = ");
        }
        if u.listen_port.is_some() {
            sets.push("listen_port = ");
        }
        if u.protocol.is_some() {
            sets.push("protocol = ");
        }
        if u.public_transport.is_some() {
            sets.push("public_transport = ");
            sets.push("node_transport = ");
            sets.push("entry_transport = ");
        }
        if u.route_mode.is_some() {
            sets.push("route_mode = ");
        }
        if u.ws_path.is_some() {
            sets.push("ws_path = ");
        }
        if u.device_group_in.is_some() {
            sets.push("device_group_in = ");
        }
        if u.device_group_out.is_some() {
            sets.push("device_group_out = ");
        }
        if u.forward_mode.is_some() {
            sets.push("forward_mode = ");
        }
        if u.target_addr.is_some() {
            sets.push("target_addr = ");
        }
        if u.target_port.is_some() {
            sets.push("target_port = ");
        }
        if u.paused.is_some() {
            sets.push("paused = ");
            // v1.0.8: an explicit paused write is always a human action (the
            // on/off switch, batch pause/resume) — clear auto_paused so a later
            // buy_plan re-authorization doesn't treat this rule as something IT
            // needs to reconcile.
            sets.push("auto_paused = ");
        }
        // v1.2.12: columns that used to be written one call each after the
        // main UPDATE — so an edit that failed half-way had already changed
        // some of them. Each is its own column: an omitted one stays as it is.
        if u.load_balance_strategy.is_some() {
            sets.push("load_balance_strategy = ");
        }
        if u.upload_limit_mbps.is_some() {
            sets.push("upload_limit_mbps = ");
        }
        if u.download_limit_mbps.is_some() {
            sets.push("download_limit_mbps = ");
        }
        if u.max_connections.is_some() {
            sets.push("max_connections = ");
        }
        if u.auto_restart_minutes.is_some() {
            sets.push("auto_restart_minutes = ");
        }
        if u.tunnel_profile_id.is_some() {
            sets.push("tunnel_profile_id = ");
        }
        if u.proxy_protocol_send.is_some() {
            sets.push("proxy_protocol_send = ");
        }
        if u.proxy_protocol_accept.is_some() {
            sets.push("proxy_protocol_accept = ");
        }
        if u.proxy_protocol_trusted.is_some() {
            sets.push("proxy_protocol_trusted = ");
        }
        if u.category.is_some() {
            sets.push("category = ");
        }
        if sets.is_empty() && u.targets.is_none() {
            return Ok(0);
        }

        let mut tx = self.pool.begin().await?;
        let owner: Option<(i64,)> = match scope.owner_id() {
            None => {
                sqlx::query_as("SELECT uid FROM forward_rules WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            Some(uid) => {
                sqlx::query_as("SELECT uid FROM forward_rules WHERE id = $1 AND uid = $2")
                    .bind(id)
                    .bind(uid)
                    .fetch_optional(&mut *tx)
                    .await?
            }
        };
        let Some((uid,)) = owner else {
            return Ok(0);
        };

        let resuming = u.paused == Some(false);
        let checks_group = u.check_owner_authorization && (resuming || u.device_group_in.is_some());
        // PostgreSQL has concurrent writers, so a resume — and, v1.2.12, any
        // write that re-checks the owner's authorization — locks the owner row
        // before the rule. Same order as buy_plan and the authorization
        // changes (user → rules), which lock that row first too: this edit
        // runs entirely before or after them, so neither a stale active count
        // nor a stale authorization can be acted on.
        let mut max_rules = 0i32;
        if resuming || checks_group {
            max_rules = sqlx::query_scalar(
                "SELECT COALESCE(max_rules, 0) FROM users WHERE id = $1 FOR UPDATE",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
        }
        let rule: Option<(bool, i64)> = sqlx::query_as(
            "SELECT paused, device_group_in FROM forward_rules \
             WHERE id = $1 AND uid = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(uid)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((is_paused, group_in)) = rule else {
            return Ok(0);
        };

        // v1.2.12: resuming the rule, or moving it to another inbound group,
        // needs the owner's authorization for that group as it is NOW (see the
        // SQLite impl).
        if checks_group {
            let group = u.device_group_in.unwrap_or(group_in);
            if !super::user_groups::owner_may_use_group(&mut tx, uid, group).await? {
                return Err(DbError::GroupNotAuthorized);
            }
        }

        if resuming && is_paused {
            let active_rules: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM forward_rules WHERE uid = $1 AND paused = FALSE",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
            if max_rules > 0 && active_rules >= i64::from(max_rules) {
                return Err(DbError::QuotaExceeded);
            }
        }

        if let Some(targets) = u.targets {
            sqlx::query("DELETE FROM forward_rule_targets WHERE rule_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            for (idx, target) in targets.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO forward_rule_targets (rule_id, host, port, position, enabled) \
                     VALUES ($1, $2, $3, $4, $5)",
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
            // Number the placeholders; id is the last bind. The scope was
            // checked above, in this transaction.
            let mut ph = 1;
            let sets_with_ph: Vec<String> = sets
                .iter()
                .map(|s| {
                    let p = format!("{s}${ph}");
                    ph += 1;
                    p
                })
                .collect();
            let sql = format!(
                "UPDATE forward_rules SET {} WHERE id = ${}",
                sets_with_ph.join(", "),
                ph
            );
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
            if let Some(v) = u.public_transport {
                q = q.bind(v);
                q = q.bind(u.node_transport.unwrap_or(v));
                q = q.bind(u.entry_transport.unwrap_or(v));
            }
            if let Some(v) = u.route_mode {
                q = q.bind(v);
            }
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
                q = q.bind(false); // auto_paused reset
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
        sqlx::query("UPDATE forward_rules SET traffic_used = traffic_used + $1 + $2 WHERE id = $3")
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
            "SELECT id, uid FROM forward_rules WHERE id = $1 AND device_group_in = $2",
        )
        .bind(rule_id)
        .bind(device_group_in)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn delete_rule(&self, id: i64, scope: &ResourceScope) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("DELETE FROM forward_rules WHERE id = $1").bind(id),
            Some(uid) => sqlx::query("DELETE FROM forward_rules WHERE id = $1 AND uid = $2")
                .bind(id)
                .bind(uid),
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn reset_rule_traffic(&self, id: i64, scope: &ResourceScope) -> Result<u64, DbError> {
        let result = match scope.owner_id() {
            None => sqlx::query("UPDATE forward_rules SET traffic_used = 0 WHERE id = $1").bind(id),
            Some(uid) => {
                sqlx::query("UPDATE forward_rules SET traffic_used = 0 WHERE id = $1 AND uid = $2")
                    .bind(id)
                    .bind(uid)
            }
        }
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn delete_rules_by_uid(&self, uid: i64) -> Result<u64, DbError> {
        let result = sqlx::query("DELETE FROM forward_rules WHERE uid = $1")
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    async fn list_active_for_config(&self, group_id: i64) -> Result<Vec<ForwardRule>, DbError> {
        // v0.4.11 PR3: REMOVED cross-owner defense filter. See SQLite impl comment.
        // v1.0.8: FOUR gating conditions (banned, suspended, over-quota,
        // expired). Mirrors the SQLite WHERE clause. PG uses now() for the
        // expiry comparison; plan_expire_at is TEXT UTC 'YYYY-MM-DD HH:MM:SS'.
        let rules: Vec<ForwardRule> = sqlx::query_as(
            "SELECT fr.* FROM forward_rules fr \
             JOIN users u ON fr.uid = u.id \
             WHERE fr.device_group_in = $1 AND fr.paused = FALSE \
             AND u.banned = FALSE \
             AND u.suspended = FALSE \
             AND (u.admin = TRUE OR u.traffic_limit = 0 OR u.traffic_used < u.traffic_limit) \
             AND (u.admin = TRUE OR u.plan_expire_at IS NULL OR u.plan_expire_at > to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))",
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
             WHERE fr.device_group_in = $1 AND fr.paused = FALSE AND frt.enabled = TRUE \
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
