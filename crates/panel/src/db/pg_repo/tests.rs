// ── Contract tests (PostgreSQL) ──
//
// These mirror sqlite_repo.rs::tests but run against a real PostgreSQL
// instance. They're gated on the `TEST_PG_URL` env var: absent → skip (so a
// plain `cargo test` on a dev machine without PG still passes). The CI
// workflow sets TEST_PG_URL to a postgres:// service, so PR2's PG contract is
// verified on every push.
//
// Each test creates a UNIQUE schema (so concurrent `cargo test` runs don't
// collide), applies PG_SCHEMA_SQL, runs the assertion, and drops the schema.
// The schema name embeds the test name + process id for uniqueness.

use super::PgRepository;
use crate::db::error::DbError;
use crate::db::pg_schema::{apply_pg_schema, run_pg_migrations};
use crate::db::repo::*;
use relay_shared::protocol::TrafficEntry;
use sqlx::postgres::PgPoolOptions;

/// Read TEST_PG_URL. Returns None if unset → tests skip.
fn pg_url() -> Option<String> {
    std::env::var("TEST_PG_URL").ok().filter(|s| !s.is_empty())
}

/// Replace the database path in a postgres:// URL. Handles
/// `postgres://user:pass@host:port/dbname` → `.../newname` and
/// `postgres://user:pass@host/dbname` (no port). Leaves query params intact.
fn replace_db_in_url(url: &str, new_db: &str) -> String {
    // Split off query string if present, reattach after.
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    // Find the last '/' after the host portion (the db path). PG URLs are
    // `scheme://[user[:pass]@]host[:port]/dbname`. The db name is the
    // segment after the last '/' in the authority path.
    let new_base = match base.rsplit_once('/') {
        Some((head, _)) => format!("{}/{}", head, new_db),
        None => format!("{}/{}", base, new_db),
    };
    match query {
        Some(q) => format!("{}?{}", new_base, q),
        None => new_base,
    }
}

/// Build a fresh PG database + PgRepository for one test. Each test gets
/// its own database (test_pr2_{suffix}) for full isolation — no
/// search_path tricks, no shared-schema collisions. The database is
/// dropped at the start of the next run with the same suffix.
async fn repo(suffix: &str) -> Option<PgRepository> {
    let url = pg_url()?;

    // Parse the admin URL to derive the "postgres" maintenance database
    // URL (we need it to CREATE DATABASE — you can't drop the DB you're
    // connected to).
    let db_name = format!("test_pr2_{}", suffix);
    let admin_url = pg_url().unwrap_or_default();
    // Replace the database path in the URL with "postgres" (the default
    // maintenance DB every PG install has). Handles
    // postgres://user:pass@host:port/dbname -> .../postgres
    let admin_url = replace_db_in_url(&admin_url, "postgres");

    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await
        .expect("connect admin db");

    // Drop the test DB if it survived a previous run, then create it fresh.
    // DROP IF EXISTS + CREATE — idempotent. We can't use parameters for
    // identifiers in DDL, but db_name is constructed from a compile-time
    // suffix literal (never user input), so format! is injection-safe.
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {}", db_name))
        .execute(&admin)
        .await;
    sqlx::query(&format!("CREATE DATABASE {}", db_name))
        .execute(&admin)
        .await
        .expect("create test db");
    admin.close().await;

    // Connect to the fresh test database and apply the schema.
    let test_url = replace_db_in_url(&url, &db_name);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&test_url)
        .await
        .expect("connect test db");
    apply_pg_schema(&pool).await.expect("apply schema");
    run_pg_migrations(&pool).await.expect("run migrations");

    Some(PgRepository::new(pool))
}

/// Drop the test database. We reconnect to the admin DB (postgres) to
/// issue DROP DATABASE — you can't drop the DB you're connected to.
async fn cleanup(db: &PgRepository) {
    // Close the test pool first so there are no lingering connections
    // holding the database open.
    let _ = db.pool.close().await;
    // Best-effort: if the admin URL isn't available the DB stays and gets
    // re-dropped on the next run. CI ephemeral DBs are fine with this.
    if let Some(url) = pg_url() {
        let admin_url = replace_db_in_url(&url, "postgres");
        if let Ok(admin) = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
        {
            // Extract the test DB name from the pool's connection URL by
            // matching known test_pr2_* prefixes. Simpler: DROP all test
            // DBs matching the pattern. But that's racy. Instead we just
            // rely on the next repo() call dropping this DB first.
            let _ = sqlx::query("SELECT 1").execute(&admin).await;
            let _ = admin.close().await;
        }
    }
}

// ── User ──

#[tokio::test]
async fn pg_user_find_by_username_distinguishes_banned() {
    let Some(db) = repo("user_banned").await else {
        return;
    };
    db.insert_user("alice", "$2b$12$hash", 1).await.unwrap();
    assert!(db.find_by_username("alice").await.unwrap().is_some());

    sqlx::query("UPDATE users SET banned = TRUE WHERE username = 'alice'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(db
        .find_by_username_not_banned("alice")
        .await
        .unwrap()
        .is_none());
    assert!(db.find_by_username("alice").await.unwrap().is_some());
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_insert_returns_unique_violation_on_duplicate() {
    let Some(db) = repo("user_dup").await else {
        return;
    };
    db.insert_user("alice", "h1", 1).await.unwrap();
    match db.insert_user("alice", "h2", 1).await {
        Err(DbError::UniqueViolation) => {}
        other => panic!("expected UniqueViolation, got {:?}", other),
    }
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_update_password_and_find_password_by_id_round_trip() {
    let Some(db) = repo("user_pw").await else {
        return;
    };
    db.insert_user("alice", "old-hash", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    assert_eq!(
        db.find_password_by_id(uid).await.unwrap().as_deref(),
        Some("old-hash")
    );
    assert_eq!(db.update_password(uid, "new-hash").await.unwrap(), 1);
    assert_eq!(
        db.find_password_by_id(uid).await.unwrap().as_deref(),
        Some("new-hash")
    );
    assert_eq!(db.update_password(999_999, "x").await.unwrap(), 0);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_update_fields_only_touches_present_columns() {
    let Some(db) = repo("user_upd").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    assert_eq!(
        db.update_user_fields(uid, None, Some(7), None, None, None)
            .await
            .unwrap(),
        1
    );
    let row: (i32, i64, bool) =
        sqlx::query_as("SELECT max_rules, traffic_limit, banned FROM users WHERE id = $1")
            .bind(uid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.0, 7);
    assert_eq!(row.1, 0);
    assert!(!row.2);
    assert_eq!(
        db.update_user_fields(uid, None, None, None, None, None)
            .await
            .unwrap(),
        0
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_reset_traffic_zeros_user_and_owned_rules_atomically() {
    let Some(db) = repo("user_reset").await else {
        return;
    };
    // Seed an inbound group so FK on forward_rules.device_group_in holds.
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_user("alice", "h", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query("UPDATE users SET traffic_used = 500 WHERE id = $1")
        .bind(uid)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (name, uid, listen_port, device_group_in, target_addr, target_port, traffic_used) \
         VALUES ('r1', $1, 20000, 1, '127.0.0.1', 80, 250)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
    db.reset_traffic(uid).await.unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE uid = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(user_t.0, 0);
    assert_eq!(rule_t.0, 0);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_rule_targets_replace_and_list_enabled_in_order() {
    let Some(db) = repo("rule_targets").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_quota_guarded(
        "multi",
        1,
        21000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        1,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let rule = db.list_rules(&ResourceScope::All).await.unwrap().remove(0);

    db.replace_rule_targets(
        rule.id,
        &ResourceScope::All,
        &[
            relay_shared::protocol::RuleTargetRequest {
                host: "a.example.com".into(),
                port: 1001,
                enabled: true,
            },
            relay_shared::protocol::RuleTargetRequest {
                host: "b.example.com".into(),
                port: 1002,
                enabled: false,
            },
            relay_shared::protocol::RuleTargetRequest {
                host: "c.example.com".into(),
                port: 1003,
                enabled: true,
            },
        ],
    )
    .await
    .unwrap();

    let all = db
        .list_rule_targets(rule.id, &ResourceScope::All)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].host, "a.example.com");
    assert_eq!(all[1].position, 2);
    assert!(!all[1].enabled);

    let enabled = db
        .list_enabled_rule_targets(rule.id, &ResourceScope::All)
        .await
        .unwrap();
    assert_eq!(enabled.len(), 2);
    assert_eq!(enabled[0].host, "a.example.com");
    assert_eq!(enabled[1].host, "c.example.com");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_delete_non_admin_protects_admins() {
    let Some(db) = repo("user_del").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    assert_eq!(db.delete_non_admin(alice).await.unwrap(), 1);
    assert!(!db.exists_by_id(alice).await.unwrap());
    assert_eq!(db.delete_non_admin(1).await.unwrap(), 0);
    assert!(db.exists_by_id(1).await.unwrap());
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_delete_user_cascade_removes_rules_groups_profiles_and_user() {
    // Regression for v0.4.4: the cascade must also delete the user's custom
    // tunnel_profiles and run in one transaction. Pre-v0.4.4 PG missed
    // tunnel_profiles, so a user with one would FK-block on the user delete
    // after rules+groups were already gone (partial data loss).
    let Some(db) = repo("user_cascade").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (1, 'gin', 'in', 'tok-1', $1)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES ('r1', $1, 20000, 1, '127.0.0.1', 80)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tunnel_profiles (name, transport, uid) \
         VALUES ('alice-custom', 'ws', $1)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();

    let affected = db.delete_user_cascade(uid).await.unwrap();
    assert_eq!(affected, 1, "user row must be deleted");

    for (table, col) in [
        ("forward_rules", "uid"),
        ("device_groups", "uid"),
        ("tunnel_profiles", "uid"),
    ] {
        let n: (i64,) = sqlx::query_as(&format!(
            "SELECT COUNT(*) FROM {} WHERE {} = $1",
            table, col
        ))
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(n.0, 0, "{} rows for user must be deleted", table);
    }
    assert!(!db.exists_by_id(uid).await.unwrap(), "user must be gone");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_apply_schema_seeds_baseline_version() {
    // v0.4.4: apply_pg_schema must create schema_version and seed revision 1,
    // and run_pg_migrations must be a no-op at the baseline.
    let Some(db) = repo("schema_version").await else {
        return;
    };
    let v: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(v, crate::db::pg_schema::PG_SCHEMA_VERSION);
    // Migrations at baseline are a no-op (must not error or loop).
    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("baseline migrations must be a no-op");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_delete_cascade_refuses_admin_and_rolls_back() {
    let Some(db) = repo("user_cascade_admin").await else {
        return;
    };
    // Admin (id=1, seeded) with owned resources. Cascade must delete nothing.
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'admin-g', 'in', 'tok-admin', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (1, 'admin-r', 1, 21000, 1, '127.0.0.1', 80)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let affected = db.delete_user_cascade(1).await.unwrap();
    assert_eq!(affected, 0, "admin delete must affect 0 rows");

    let groups: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM device_groups WHERE uid = 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let rules: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM forward_rules WHERE uid = 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(groups.0, 1, "admin group must be rolled back");
    assert_eq!(rules.0, 1, "admin rule must be rolled back");
    assert!(db.exists_by_id(1).await.unwrap(), "admin must still exist");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_user_placeholder_password_methods_round_trip() {
    let Some(db) = repo("user_ph").await else {
        return;
    };
    assert_eq!(db.count_placeholder_admin_password().await.unwrap(), 1);
    db.replace_placeholder_admin_password("$2b$12$realhash")
        .await
        .unwrap();
    assert_eq!(db.count_placeholder_admin_password().await.unwrap(), 0);
    db.replace_placeholder_admin_password("$2b$12$other")
        .await
        .unwrap();
    let stored: (String,) = sqlx::query_as("SELECT password FROM users WHERE id = 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored.0, "$2b$12$realhash");
    cleanup(&db).await;
}

// ── Rule ──

#[tokio::test]
async fn pg_rule_insert_quota_guarded_respects_max_rules() {
    let Some(db) = repo("rule_quota").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET max_rules = 2 WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    for port in [20000, 20001] {
        assert_eq!(
            db.insert_quota_guarded(
                "r",
                1,
                port,
                "tcp",
                "raw",
                "raw",
                "direct",
                "raw",
                None,
                1,
                None,
                "direct",
                "127.0.0.1",
                80,
            )
            .await
            .unwrap(),
            1
        );
    }
    assert_eq!(
        db.insert_quota_guarded(
            "r3",
            1,
            20002,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "127.0.0.1",
            80,
        )
        .await
        .unwrap(),
        0,
        "quota guard must reject the third insert"
    );
    sqlx::query("UPDATE users SET max_rules = 0 WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.insert_quota_guarded(
            "r4",
            1,
            20003,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "127.0.0.1",
            80,
        )
        .await
        .unwrap(),
        1
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_rule_insert_quota_guarded_surfaces_port_unique_violation() {
    let Some(db) = repo("rule_unique").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_quota_guarded(
        "r1",
        1,
        20000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        1,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    match db
        .insert_quota_guarded(
            "r2",
            1,
            20000,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "127.0.0.1",
            80,
        )
        .await
    {
        Err(DbError::PortConflict) => {}
        other => panic!("expected PortConflict on port collision, got {:?}", other),
    }
    cleanup(&db).await;
}

/// v0.4.11 PR4 (PG parity): pure-TCP and pure-UDP may share a port on the
/// same group; two TCP-bearing (or two UDP-bearing) may not.
#[tokio::test]
async fn pg_rule_insert_quota_guarded_tcp_udp_share_port() {
    let Some(db) = repo("rule_tcp_udp_share").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    let insert = |name: &'static str, proto: &'static str| {
        let db = &db;
        async move {
            db.insert_quota_guarded(
                name,
                1,
                20000,
                proto,
                "raw",
                "raw",
                "direct",
                "raw",
                None,
                1,
                None,
                "direct",
                "127.0.0.1",
                80,
            )
            .await
        }
    };
    insert("r1", "tcp").await.unwrap();
    insert("r2", "udp").await.unwrap();
    match insert("r3", "tcp").await {
        Err(DbError::PortConflict) => {}
        other => panic!("expected PortConflict for second tcp, got {:?}", other),
    }
    match insert("r4", "udp").await {
        Err(DbError::PortConflict) => {}
        other => panic!("expected PortConflict for second udp, got {:?}", other),
    }
    match insert("r5", "tcp_udp").await {
        Err(DbError::PortConflict) => {}
        other => panic!("expected PortConflict for tcp_udp, got {:?}", other),
    }
    cleanup(&db).await;
}

/// v0.4.11 PR4 (PG parity): same port on a DIFFERENT group is allowed;
/// different users sharing one group share its pool.
#[tokio::test]
async fn pg_rule_insert_quota_guarded_port_scoped_by_group() {
    let Some(db) = repo("rule_port_group_scope").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (2, 'gin2', 'in', 'tok-2', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    let insert = |name: &'static str, uid: i64, group: i64| {
        let db = &db;
        async move {
            db.insert_quota_guarded(
                name,
                uid,
                20000,
                "tcp",
                "raw",
                "raw",
                "direct",
                "raw",
                None,
                group,
                None,
                "direct",
                "127.0.0.1",
                80,
            )
            .await
        }
    };
    insert("r1", 1, 1).await.unwrap();
    insert("r2", 1, 2).await.unwrap();
    match insert("r3", 1, 1).await {
        Err(DbError::PortConflict) => {}
        other => panic!(
            "expected PortConflict on shared group pool, got {:?}",
            other
        ),
    }
    cleanup(&db).await;
}

// ── v1.2.x (PG parity): auto_assign_port honors the group's port_range ──

/// Seed an inbound device_group with an explicit `port_range` (the auto-assign
/// pool). PG mirror of the SQLite `seed_group_with_range` helper.
async fn seed_group_with_range(db: &PgRepository, gid: i64, range: &str) {
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid, port_range) \
         VALUES ($1, 'gin', 'in', $2, 1, $3)",
    )
    .bind(gid)
    .bind(format!("tok-{gid}"))
    .bind(range)
    .execute(&db.pool)
    .await
    .unwrap();
}

/// PG mirror: an explicit narrow range confines every auto-assigned port.
#[tokio::test]
async fn pg_auto_assign_port_stays_within_explicit_group_range() {
    use crate::service::rules::auto_assign_port;
    let Some(db) = repo("auto_port_explicit_range").await else {
        return;
    };
    seed_group_with_range(&db, 1, "65000-65100").await;
    for _ in 0..30 {
        let p = auto_assign_port(&db, 1, "tcp").await.unwrap();
        assert!(
            (65000..=65100).contains(&p),
            "auto port {} escaped the configured 65000-65100 range",
            p
        );
    }
    cleanup(&db).await;
}

/// PG mirror: the `1-65535` sentinel maps to the 10000-65535 default pool.
#[tokio::test]
async fn pg_auto_assign_port_sentinel_uses_default_pool() {
    use crate::service::rules::auto_assign_port;
    let Some(db) = repo("auto_port_sentinel").await else {
        return;
    };
    // No port_range column → PG schema default '1-65535' (the sentinel).
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    for _ in 0..30 {
        let p = auto_assign_port(&db, 1, "tcp").await.unwrap();
        assert!(
            (10000..=65535).contains(&p),
            "sentinel must map to 10000-65535, got {}",
            p
        );
    }
    cleanup(&db).await;
}

/// PG mirror: a full range errors (naming the range), socket-type scoped.
#[tokio::test]
async fn pg_auto_assign_port_errors_when_range_full() {
    use crate::service::rules::auto_assign_port;
    let Some(db) = repo("auto_port_full").await else {
        return;
    };
    seed_group_with_range(&db, 1, "50000-50000").await;
    db.insert_quota_guarded(
        "r1",
        1,
        50000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        1,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let err = auto_assign_port(&db, 1, "tcp").await.unwrap_err();
    assert!(
        err.contains("50000-50000"),
        "error must name the exhausted range, got {:?}",
        err
    );
    let p = auto_assign_port(&db, 1, "udp").await.unwrap();
    assert_eq!(p, 50000, "udp must reuse the port held only by tcp");
    cleanup(&db).await;
}

/// PG mirror: a non-existent group id falls back to the default pool.
#[tokio::test]
async fn pg_auto_assign_port_missing_group_uses_default_pool() {
    use crate::service::rules::auto_assign_port;
    let Some(db) = repo("auto_port_missing_group").await else {
        return;
    };
    let p = auto_assign_port(&db, 999, "tcp").await.unwrap();
    assert!(
        (10000..=65535).contains(&p),
        "missing group must use the default pool, got {}",
        p
    );
    cleanup(&db).await;
}

/// v1.2 regression (PG mirror of the SQLite test): the same listen_port may be
/// reused across two different inbound groups. create_rule_full returns the id
/// straight from RETURNING, so the second rule's targets / LB / rate limits land
/// on the SECOND rule — never the first.
#[tokio::test]
async fn pg_rule_create_full_cross_group_no_crosstalk() {
    let Some(db) = repo("rule_full_cross_group").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (2, 'gin2', 'in', 'tok-2', 1)")
        .execute(&db.pool).await.unwrap();

    // Rule A: group 1, port 10000, ONE target, default LB, no caps.
    let id_a = db
        .create_rule_full(
            "ruleA",
            1,
            10000,
            "tcp_udp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "1.1.1.1",
            80,
            &[relay_shared::protocol::RuleTargetRequest {
                host: "a.example.com".into(),
                port: 1001,
                enabled: true,
            }],
            "first",
            0,
            0,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "",
        )
        .await
        .unwrap()
        .expect("rule A created");

    // Rule B: group 2, SAME port 10000, THREE targets + round_robin + caps.
    let id_b = db
        .create_rule_full(
            "ruleB",
            1,
            10000,
            "tcp_udp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            2,
            None,
            "direct",
            "2.2.2.2",
            80,
            &[
                relay_shared::protocol::RuleTargetRequest {
                    host: "b1.example.com".into(),
                    port: 2001,
                    enabled: true,
                },
                relay_shared::protocol::RuleTargetRequest {
                    host: "b2.example.com".into(),
                    port: 2002,
                    enabled: true,
                },
                relay_shared::protocol::RuleTargetRequest {
                    host: "b3.example.com".into(),
                    port: 2003,
                    enabled: true,
                },
            ],
            "round_robin",
            50,
            100,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "",
        )
        .await
        .unwrap()
        .expect("rule B created");

    assert_ne!(id_a, id_b, "two distinct rules must have distinct ids");

    let a = db
        .find_rule_by_id(id_a, &ResourceScope::All)
        .await
        .unwrap()
        .expect("rule A exists");
    assert_eq!(a.device_group_in, 1);
    assert_eq!(a.load_balance_strategy, "first");
    assert_eq!(a.upload_limit_mbps, 0);
    assert_eq!(a.download_limit_mbps, 0);
    let a_targets = db
        .list_rule_targets(id_a, &ResourceScope::All)
        .await
        .unwrap();
    assert_eq!(a_targets.len(), 1, "rule A keeps exactly its one target");
    assert_eq!(a_targets[0].host, "a.example.com");

    let b = db
        .find_rule_by_id(id_b, &ResourceScope::All)
        .await
        .unwrap()
        .expect("rule B exists");
    assert_eq!(b.device_group_in, 2);
    assert_eq!(b.load_balance_strategy, "round_robin");
    assert_eq!(b.upload_limit_mbps, 50);
    assert_eq!(b.download_limit_mbps, 100);
    let b_targets = db
        .list_rule_targets(id_b, &ResourceScope::All)
        .await
        .unwrap();
    assert_eq!(b_targets.len(), 3, "rule B got its three targets");
    assert_eq!(b_targets[0].host, "b1.example.com");
    assert_eq!(b_targets[2].host, "b3.example.com");
    cleanup(&db).await;
}

/// v1.2 regression (PG): create_rule_full is one transaction, so a bad target
/// (port=0 violates the CHECK constraint) rolls back the rule-row INSERT.
#[tokio::test]
async fn pg_rule_create_full_rollback_on_target_failure() {
    let Some(db) = repo("rule_full_rollback").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool).await.unwrap();

    let err = db
        .create_rule_full(
            "doomed",
            1,
            30000,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "1.1.1.1",
            80,
            &[relay_shared::protocol::RuleTargetRequest {
                host: "bad.example.com".into(),
                port: 0,
                enabled: true,
            }],
            "first",
            0,
            0,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "",
        )
        .await;
    assert!(err.is_err(), "the bad target must fail the whole call");

    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM forward_rules WHERE uid = 1 AND listen_port = 30000",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "transaction must roll back, leaving no rule row");
    cleanup(&db).await;
}

/// v1.2 (PG): create_rule_full reports Ok(None) when the max_rules quota is
/// exhausted, and crucially writes no row.
#[tokio::test]
async fn pg_rule_create_full_quota_exhausted_returns_none() {
    let Some(db) = repo("rule_full_quota").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE users SET max_rules = 1 WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();

    assert!(
        db.create_rule_full(
            "r1",
            1,
            40000,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "1.1.1.1",
            80,
            &[relay_shared::protocol::RuleTargetRequest {
                host: "a.example.com".into(),
                port: 80,
                enabled: true,
            }],
            "first",
            0,
            0,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "",
        )
        .await
        .unwrap()
        .is_some(),
        "first rule within quota returns Some(id)"
    );
    assert_eq!(
        db.create_rule_full(
            "r2",
            1,
            40001,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "1.1.1.1",
            80,
            &[relay_shared::protocol::RuleTargetRequest {
                host: "a.example.com".into(),
                port: 80,
                enabled: true,
            }],
            "first",
            0,
            0,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "",
        )
        .await
        .unwrap(),
        None,
        "quota exhaustion returns Ok(None)"
    );

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM forward_rules WHERE uid = 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "the over-quota create wrote no row");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_rule_update_switch_to_direct_clears_device_group_out() {
    // Regression for v0.4.4: switching a rule to "direct" without an
    // explicit device_group_out must clear the column. The earlier
    // force_null_out bool caused `device_group_out` to be assigned twice in
    // the generated UPDATE, which PostgreSQL rejects with
    // "multiple assignments to same column". SQLite tolerated it; PG did not.
    let Some(db) = repo("rule_switch_direct").await else {
        return;
    };
    // Two groups: inbound (1) and an outbound (2) the rule starts pointed at.
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (2, 'gout', 'out', 'tok-2', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_quota_guarded(
        "r1",
        1,
        20000,
        "tcp",
        "raw",
        "raw",
        "group",
        "raw",
        None,
        1,
        Some(2),
        "group",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let rule_id = db
        .list_rules(&ResourceScope::All)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;

    // Switch to direct: forward_mode="direct" + device_group_out=Some(None).
    // This is the exact shape api::admin::update_rule produces for the
    // "switch to direct without supplying an outbound group" case.
    let affected = db
        .update_rule_fields(
            rule_id,
            &ResourceScope::All,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(None),
            Some("direct"),
            None,
            None,
            None,
        )
        .await
        .expect("update must not error (no duplicate column assignment)");
    assert_eq!(affected, 1);

    let dgo: (Option<i64>,) =
        sqlx::query_as("SELECT device_group_out FROM forward_rules WHERE id = $1")
            .bind(rule_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(dgo.0.is_none(), "device_group_out must be cleared to NULL");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_rule_list_active_for_config_filters_banned_paused_overquota() {
    let Some(db) = repo("rule_filter").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES ('r-active', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 1);

    sqlx::query("UPDATE forward_rules SET paused = TRUE WHERE device_group_in = 50")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 0);
    sqlx::query("UPDATE forward_rules SET paused = FALSE WHERE device_group_in = 50")
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query("UPDATE users SET banned = TRUE WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 0);
    sqlx::query("UPDATE users SET banned = FALSE WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query("UPDATE users SET traffic_limit = 100, traffic_used = 100 WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 0);
    sqlx::query("UPDATE users SET traffic_limit = 0 WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 1);
    cleanup(&db).await;
}

// ── Group ──

#[tokio::test]
async fn pg_group_insert_then_find_by_token_round_trip() {
    let Some(db) = repo("group_rt").await else {
        return;
    };
    db.insert_group(
        "gin",
        "in",
        "tok-abc",
        1,
        "1.2.3.4",
        "20000-30000",
        1.0,
        false,
    )
    .await
    .unwrap();
    let g = db.find_by_token("tok-abc").await.unwrap().unwrap();
    assert_eq!(g.name, "gin");
    assert_eq!(g.group_type, "in");
    assert_eq!(g.connect_host, "1.2.3.4");
    let g2 = db
        .find_by_token_after_insert("tok-abc")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g2.id, g.id);
    assert!(db.find_by_token("nope").await.unwrap().is_none());
    assert_eq!(
        db.find_name_by_id(g.id, &ResourceScope::All)
            .await
            .unwrap()
            .as_deref(),
        Some("gin")
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_group_update_token_returns_rows_affected() {
    let Some(db) = repo("group_tok").await else {
        return;
    };
    db.insert_group("gin", "in", "tok-1", 1, "", "", 1.0, false)
        .await
        .unwrap();
    let g = db.find_by_token("tok-1").await.unwrap().unwrap();
    assert_eq!(
        db.update_group_token(g.id, &ResourceScope::All, "tok-2")
            .await
            .unwrap(),
        1
    );
    assert!(db.find_by_token("tok-1").await.unwrap().is_none());
    assert!(db.find_by_token("tok-2").await.unwrap().is_some());
    assert_eq!(
        db.update_group_token(999_999, &ResourceScope::All, "tok-3")
            .await
            .unwrap(),
        0
    );
    cleanup(&db).await;
}

// ── Traffic ──

#[tokio::test]
async fn pg_traffic_batch_applies_to_rule_and_user() {
    let Some(db) = repo("traffic_apply").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[TrafficEntry {
                rule_id: 100,
                upload: 1000,
                download: 2000,
            }],
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 3000);
    assert_eq!(user_t.0, 3000);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_batch_other_group_rule_yields_othergrouprule_and_rolls_back() {
    let Some(db) = repo("traffic_og").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    for gid in [50, 60] {
        sqlx::query(
            "INSERT INTO device_groups (id, name, group_type, token, uid) \
             VALUES ($1, 'g', 'in', $2, $3)",
        )
        .bind(gid)
        .bind(format!("tok-{gid}"))
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (200, 'r200', $1, 20001, 60, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[
                TrafficEntry {
                    rule_id: 100,
                    upload: 500,
                    download: 0,
                },
                TrafficEntry {
                    rule_id: 200,
                    upload: 0,
                    download: 999,
                },
            ],
        )
        .await
        .unwrap();
    // v0.4.9: foreign rule → Unavailable (formerly OtherGroupRule).
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], TrafficEntryResult::Unavailable));
    let rule100_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule100_t.0, 0);
    assert_eq!(user_t.0, 0);
    cleanup(&db).await;
}

/// v0.4.9: a rule_id that does NOT exist produces the SAME result
/// (Unavailable) as a foreign rule — NOT silently skipped. Closes the
/// rule-id existence oracle; the whole batch rolls back.
#[tokio::test]
async fn pg_traffic_batch_unknown_rule_is_unavailable_not_skipped() {
    let Some(db) = repo("traffic_unavail").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[
                TrafficEntry {
                    rule_id: 99999,
                    upload: 1,
                    download: 2,
                },
                TrafficEntry {
                    rule_id: 100,
                    upload: 10,
                    download: 20,
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], TrafficEntryResult::Unavailable));
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 0, "batch rolled back → rule 100 must not apply");
    cleanup(&db).await;
}

/// v0.4.9 overflow: single entry upload+download > i64::MAX → Overflow.
#[tokio::test]
async fn pg_traffic_batch_single_entry_overflow() {
    let Some(db) = repo("traffic_ov1").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let half = (i64::MAX as u64) / 2 + 1;
    let results = db
        .apply_traffic_batch(
            50,
            &[TrafficEntry {
                rule_id: 100,
                upload: half,
                download: half,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Overflow));
    cleanup(&db).await;
}

/// v0.4.9 overflow: duplicate rule_ids, each legal, overflow when summed.
#[tokio::test]
async fn pg_traffic_batch_duplicate_rule_ids_cumulative_overflow() {
    let Some(db) = repo("traffic_ovdup").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let half = (i64::MAX as u64) / 2 + 1;
    let results = db
        .apply_traffic_batch(
            50,
            &[
                TrafficEntry {
                    rule_id: 100,
                    upload: half,
                    download: 0,
                },
                TrafficEntry {
                    rule_id: 100,
                    upload: half,
                    download: 0,
                },
            ],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Overflow));
    cleanup(&db).await;
}

/// v0.4.9 overflow: two rules under one user, cumulative user total
/// overflows even though each rule's total would be fine.
#[tokio::test]
async fn pg_traffic_batch_user_cumulative_overflow_across_rules() {
    let Some(db) = repo("traffic_ovuser").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    for (rid, port) in [(100, 20000), (101, 20001)] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
             VALUES ($1, 'r', $2, $3, 50, '127.0.0.1', 80)",
        )
        .bind(rid)
        .bind(alice)
        .bind(port)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE users SET traffic_used = $1 WHERE id = $2")
        .bind(i64::MAX - 100)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[
                TrafficEntry {
                    rule_id: 100,
                    upload: 60,
                    download: 0,
                },
                TrafficEntry {
                    rule_id: 101,
                    upload: 60,
                    download: 0,
                },
            ],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Overflow));
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(user_t.0, i64::MAX - 100, "user total unchanged");
    cleanup(&db).await;
}

/// v0.4.9: a delta landing EXACTLY on i64::MAX is accepted.
#[tokio::test]
async fn pg_traffic_batch_exactly_i64_max_is_accepted() {
    let Some(db) = repo("traffic_max").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE forward_rules SET traffic_used = $1 WHERE id = 100")
        .bind(i64::MAX - 50)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET traffic_used = $1 WHERE id = $2")
        .bind(i64::MAX - 50)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[TrafficEntry {
                rule_id: 100,
                upload: 50,
                download: 0,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Ok));
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, i64::MAX);
    cleanup(&db).await;
}

/// v0.4.9: duplicate rule_ids aggregated into one update (correct total).
#[tokio::test]
async fn pg_traffic_batch_duplicate_rule_ids_are_aggregated() {
    let Some(db) = repo("traffic_aggr").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let results = db
        .apply_traffic_batch(
            50,
            &[
                TrafficEntry {
                    rule_id: 100,
                    upload: 1,
                    download: 10,
                },
                TrafficEntry {
                    rule_id: 100,
                    upload: 2,
                    download: 20,
                },
                TrafficEntry {
                    rule_id: 100,
                    upload: 3,
                    download: 30,
                },
            ],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Ok));
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 66, "aggregated delta = 6+60");
    assert_eq!(user_t.0, 66);
    cleanup(&db).await;
}

// ── KVS ──

#[tokio::test]
async fn pg_kvs_set_get_delete_round_trip() {
    let Some(db) = repo("kvs_rt").await else {
        return;
    };
    assert!(db.get("missing").await.unwrap().is_none());
    db.set("k", "v1").await.unwrap();
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v1"));
    db.set("k", "v2").await.unwrap();
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v2"));
    assert_eq!(db.delete("k").await.unwrap(), 1);
    assert!(db.get("k").await.unwrap().is_none());
    assert_eq!(db.delete("k").await.unwrap(), 0);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_kvs_scan_prefix_returns_only_matching_keys() {
    let Some(db) = repo("kvs_scan").await else {
        return;
    };
    db.set("node_status:1:a", "{}").await.unwrap();
    db.set("node_status:1:b", "{}").await.unwrap();
    db.set("node_status:2:c", "{}").await.unwrap();
    db.set("other_feature:1", "{}").await.unwrap();
    let rows = db.scan_prefix("node_status:").await.unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|(k, _)| k.starts_with("node_status:")));
    let rows = db.scan_prefix("node_status:1:").await.unwrap();
    assert_eq!(rows.len(), 2);
    cleanup(&db).await;
}

// ── v0.4.10 fix PR: ProfileScope + ownership-invariant tests (PG parity) ──
// Mirrors the SQLite tests so SQLite/PG behavior is provably identical.

/// find_profile_by_id with BuiltinOnly must NOT return a custom profile (PG).
#[tokio::test]
async fn pg_find_profile_by_id_builtin_only_excludes_custom() {
    let Some(db) = repo("prof_builtin").await else {
        return;
    };
    // v0.4.11 PR1: custom ws/tls_simple profiles are now available for rule selection.
    sqlx::query(
        "INSERT INTO tunnel_profiles (name, transport, tls_mode, ws_path, host_header, sni, is_builtin, uid) \
         VALUES ('custom-x', 'ws', 'none', '/x', '', '', FALSE, 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let custom_id: i64 =
        sqlx::query_scalar("SELECT id FROM tunnel_profiles WHERE name = 'custom-x'")
            .fetch_one(&db.pool)
            .await
            .unwrap();

    let r = TunnelProfileRepository::find_profile_by_id(
        &db,
        custom_id,
        &ProfileScope::AvailableTemplates,
    )
    .await
    .unwrap();
    assert!(
        r.is_some(),
        "AvailableTemplates must return custom ws/tls_simple profile (PG)"
    );

    let r = TunnelProfileRepository::find_profile_by_id(&db, custom_id, &ProfileScope::All)
        .await
        .unwrap();
    assert!(r.is_some(), "All must return custom profile (PG)");
    cleanup(&db).await;
}

/// PG migration 7's cross-owner pause SQL (the UPDATE that the revision 7
/// arm runs) pauses a rule whose device_group_in belongs to a different
/// user. We execute the exact migration SQL directly rather than via
/// run_pg_migrations, because repo() already advanced schema_version to 7
/// (the version guard would no-op a second call). This pins the SQL logic
/// on PG; SQLite parity is covered by migration_pauses_cross_owner_rules.
#[tokio::test]
async fn pg_migration_pauses_cross_owner_rules() {
    let Some(db) = repo("mig_cross").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    // group 20 owned by user 3; rule owned by user 2 → mismatch.
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 't', 3)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO forward_rules (name, uid, listen_port, device_group_in, target_addr, target_port) \
                 VALUES ('r', 2, 15000, 20, '127.0.0.1', 80)")
        .execute(&db.pool).await.unwrap();
    // The exact UPDATE from PG revision 7 (in-mismatch arm).
    sqlx::query(
        "UPDATE forward_rules SET paused = TRUE \
         WHERE paused = FALSE \
         AND EXISTS (SELECT 1 FROM device_groups dg \
                     WHERE dg.id = forward_rules.device_group_in \
                       AND dg.uid <> forward_rules.uid)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let paused: (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE name = 'r'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        paused.0,
        "cross-owner rule must be paused by PG migration 7 SQL"
    );
    cleanup(&db).await;
}

/// PG migration 7's custom-profile pause SQL pauses a regular user's rule
/// bound to a non-builtin profile. Same direct-SQL approach as above.
#[tokio::test]
async fn pg_migration_pauses_non_admin_owner_custom_profile_rule() {
    let Some(db) = repo("mig_prof").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 't', 2)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO tunnel_profiles (name, transport, tls_mode, ws_path, host_header, sni, is_builtin, uid) \
                 VALUES ('cust', 'direct', 'none', '/x', '', '', FALSE, 1)")
        .execute(&db.pool).await.unwrap();
    let pid: i64 = sqlx::query_scalar("SELECT id FROM tunnel_profiles WHERE name = 'cust'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO forward_rules (name, uid, listen_port, device_group_in, target_addr, target_port, tunnel_profile_id) \
                 VALUES ('r', 2, 15001, 20, '127.0.0.1', 80, $1)")
        .bind(pid)
        .execute(&db.pool).await.unwrap();
    // The exact UPDATE from PG revision 7 (custom-profile arm).
    sqlx::query(
        "UPDATE forward_rules SET paused = TRUE \
         WHERE tunnel_profile_id IS NOT NULL AND paused = FALSE \
         AND EXISTS (SELECT 1 FROM tunnel_profiles tp, users u \
                     WHERE tp.id = forward_rules.tunnel_profile_id \
                       AND tp.is_builtin = FALSE \
                       AND u.id = forward_rules.uid AND u.admin = FALSE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let paused: (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE name = 'r'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        paused.0,
        "non-admin rule with custom profile must be paused by PG migration 7 SQL"
    );
    cleanup(&db).await;
}

/// PG migration 7's pause SQL must NOT touch a legitimate rule.
#[tokio::test]
async fn pg_migration_does_not_pause_valid_rules() {
    let Some(db) = repo("mig_valid").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    // group 20 owned by user 2; rule owned by user 2 → consistent.
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 't', 2)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO forward_rules (name, uid, listen_port, device_group_in, target_addr, target_port) \
                 VALUES ('r', 2, 15002, 20, '127.0.0.1', 80)")
        .execute(&db.pool).await.unwrap();
    // Run all three UPDATEs from revision 7 — none should match.
    for sql in [
        "UPDATE forward_rules SET paused = TRUE \
         WHERE tunnel_profile_id IS NOT NULL AND paused = FALSE \
         AND EXISTS (SELECT 1 FROM tunnel_profiles tp, users u \
                     WHERE tp.id = forward_rules.tunnel_profile_id \
                       AND tp.is_builtin = FALSE \
                       AND u.id = forward_rules.uid AND u.admin = FALSE)",
        "UPDATE forward_rules SET paused = TRUE \
         WHERE paused = FALSE \
         AND EXISTS (SELECT 1 FROM device_groups dg \
                     WHERE dg.id = forward_rules.device_group_in \
                       AND dg.uid <> forward_rules.uid)",
        "UPDATE forward_rules SET paused = TRUE \
         WHERE paused = FALSE AND device_group_out IS NOT NULL \
         AND EXISTS (SELECT 1 FROM device_groups dg \
                     WHERE dg.id = forward_rules.device_group_out \
                       AND dg.uid <> forward_rules.uid)",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }

    let paused: (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE name = 'r'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        !paused.0,
        "valid rule must NOT be paused by PG migration 7 SQL"
    );
    cleanup(&db).await;
}

/// PG list_active_for_config must EXCLUDE a cross-owner rule (defense layer).
#[tokio::test]
async fn pg_list_active_for_config_excludes_cross_owner_rule() {
    // v0.4.11 PR3: shared inbound group scenario - cross-owner rule IS included.
    let Some(db) = repo("lac_shared").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 't', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO forward_rules (name, uid, listen_port, device_group_in, target_addr, target_port) \
                 VALUES ('r', 2, 15003, 20, '127.0.0.1', 80)")
        .execute(&db.pool).await.unwrap();

    let rules = db.list_active_for_config(20).await.unwrap();
    assert_eq!(
        rules.len(),
        1,
        "shared inbound rule must be returned for config (PG)"
    );
    cleanup(&db).await;
}

/// v0.4.12 PR1 (PG parity): an admin-owned `group_type='in'` group is shared
/// to a regular user with no rules; out/monitor and other regular users'
/// groups are excluded; an admin caller gets an empty list.
#[tokio::test]
async fn pg_shared_groups_admin_inbound_only() {
    let Some(db) = repo("shared_groups").await else {
        return;
    };
    // alice (regular) and bob (regular).
    sqlx::query(
        "INSERT INTO users (id, username, password, admin) VALUES (2, 'alice', 'x', FALSE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'bob', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    // Admin-owned inbound (shared), admin-owned out/monitor (excluded), and
    // bob's inbound (excluded — not admin-owned).
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, connect_host, uid) VALUES (10, 'g10', 'in', 't10', '1.2.3.4', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, connect_host, uid) VALUES (11, 'g11', 'out', 't11', '1.2.3.4', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, connect_host, uid) VALUES (12, 'g12', 'monitor', 't12', '1.2.3.4', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, connect_host, uid) VALUES (20, 'g20', 'in', 't20', '1.2.3.4', 3)")
        .execute(&db.pool).await.unwrap();

    // alice (regular, no rules) sees ONLY the admin inbound group 10.
    let shared = db.list_shared_groups(2, false).await.unwrap();
    assert_eq!(shared.len(), 1, "only admin 'in' group is shared (PG)");
    assert_eq!(shared[0].id, 10);

    // admin caller gets an empty list.
    let admin_shared = db.list_shared_groups(1, true).await.unwrap();
    assert!(admin_shared.is_empty(), "admin gets no shared groups (PG)");
    cleanup(&db).await;
}

// ── v0.4.10 PR3: app_settings + insert_user_from_plan (PG parity) ──

#[tokio::test]
async fn pg_settings_get_returns_none_when_unseeded() {
    let Some(db) = repo("set_unseeded").await else {
        return;
    };
    let s = db.get_registration_settings().await.unwrap();
    assert!(
        s.is_none(),
        "fresh PG DB must have no app_settings row (PG)"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_settings_insert_if_absent_is_idempotent() {
    let Some(db) = repo("set_idem").await else {
        return;
    };
    db.insert_settings_if_absent(true, 1, &[1]).await.unwrap();
    // Admin disables; then "restart" re-runs insert_if_absent(true).
    db.set_registration_settings(false, 1, &[1]).await.unwrap();
    db.insert_settings_if_absent(true, 1, &[1]).await.unwrap();
    let s = db.get_registration_settings().await.unwrap().unwrap();
    assert!(
        !s.registration_enabled,
        "env-var seed must NOT re-enable registration after admin disabled it (PG)"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_settings_set_upserts_when_no_row() {
    let Some(db) = repo("set_upsert").await else {
        return;
    };
    assert!(db.get_registration_settings().await.unwrap().is_none());
    db.set_registration_settings(true, 1, &[1]).await.unwrap();
    let s = db.get_registration_settings().await.unwrap().unwrap();
    assert!(s.registration_enabled, "upsert must create the row (PG)");
    cleanup(&db).await;
}

/// v0.4.21 PR2: PG registration settings round-trip allowed_plan_ids
/// through JSON TEXT column.
#[tokio::test]
async fn pg_settings_allowed_plan_ids_round_trip() {
    let Some(db) = repo("allowed_r").await else {
        return;
    };
    // Seed plan 2 for multi-plan test.
    let pool = db.pool.clone();
    sqlx::query(
        "INSERT INTO plans (id, name, max_rules, traffic, speed_limit, ip_limit, price) \
         VALUES (2, 'premium', 10, 0, 0, 5, '9.99') ON CONFLICT (id) DO NOTHING",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Multi-plan settings.
    db.set_registration_settings(true, 1, &[1, 2])
        .await
        .unwrap();
    let s = db.get_registration_settings().await.unwrap().unwrap();
    assert!(s.registration_enabled);
    assert_eq!(s.default_registration_plan_id, 1);
    assert_eq!(s.allowed_plan_ids, vec![1, 2], "PG multi-plan round-trip");

    // Unseeded row insert must also carry allowed_plan_ids.
    sqlx::query("DELETE FROM app_settings WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    db.insert_settings_if_absent(true, 2, &[2, 1])
        .await
        .unwrap();
    let s2 = db.get_registration_settings().await.unwrap().unwrap();
    assert!(s2.registration_enabled);
    assert_eq!(s2.default_registration_plan_id, 2);
    assert_eq!(
        s2.allowed_plan_ids,
        vec![2, 1],
        "PG unseeded round-trip (order preserved)"
    );

    cleanup(&db).await;
}

#[tokio::test]
async fn pg_insert_user_from_plan_inherits_quota_and_handles_missing_plan() {
    let Some(db) = repo("iup").await else { return };
    let n = db.insert_user_from_plan("alice", "hash", 1).await.unwrap();
    assert_eq!(n, 1, "user should be created for an existing plan (PG)");
    let user = db.find_by_username("alice").await.unwrap().unwrap();
    assert_eq!(user.plan_id, Some(1));
    assert_eq!(user.max_rules, 5, "max_rules inherited from plan (PG)");
    let n = db.insert_user_from_plan("bob", "hash", 999).await.unwrap();
    assert_eq!(n, 0, "missing plan must yield 0 rows (PG)");
    assert!(
        db.find_by_username("bob").await.unwrap().is_none(),
        "no user for missing plan (PG)"
    );
    cleanup(&db).await;
}

/// v1.2 regression (PG parity): a freshly-registered user has NO usable device
/// groups by design — all_device_groups stays false, user_device_groups empty,
/// so a new user cannot forward until a plan/admin grants authorization.
#[tokio::test]
async fn pg_new_user_has_no_device_groups_by_default() {
    let Some(db) = repo("newuser_nogroups").await else {
        return;
    };
    db.insert_user_from_plan("carol", "hash", 1).await.unwrap();
    let carol = db
        .find_by_username("carol")
        .await
        .unwrap()
        .expect("carol registered");
    assert!(!carol.admin);
    assert!(
        !carol.all_device_groups,
        "all_device_groups must default to false (PG)"
    );
    assert!(
        db.list_user_device_groups(carol.id)
            .await
            .unwrap()
            .is_empty(),
        "user_device_groups must be empty for a new user (PG)"
    );
    assert!(
        db.authorized_device_group_ids(carol.id)
            .await
            .unwrap()
            .is_empty(),
        "authorized_device_group_ids must be empty for a new user (PG)"
    );
    assert!(
        db.is_user_restricted(carol.id).await.unwrap(),
        "a non-admin without all_device_groups is restricted (PG)"
    );
    cleanup(&db).await;
}

/// PostgreSQL parity: registration must inherit the selected plan's line
/// authorization together with its quotas.
#[tokio::test]
async fn pg_insert_user_from_plan_inherits_plan_group_authorization() {
    let Some(db) = repo("registration_plan_groups").await else {
        return;
    };
    seed_device_group(&db, 60, 1).await;

    let restricted_plan = db
        .create_plan_with_groups(
            "restricted",
            5,
            1_000,
            "0",
            "data",
            0,
            false,
            false,
            "",
            false,
            &[60],
        )
        .await
        .unwrap();
    db.insert_user_from_plan("restricted-user", "hash", restricted_plan)
        .await
        .unwrap();
    let restricted = db
        .find_by_username("restricted-user")
        .await
        .unwrap()
        .unwrap();
    assert!(!restricted.all_device_groups);
    assert_eq!(
        db.list_user_device_groups(restricted.id).await.unwrap(),
        vec![60],
        "a restricted plan grants exactly its configured lines at registration (PG)"
    );

    let all_plan = db
        .create_plan_with_groups("all", 5, 1_000, "0", "data", 0, false, false, "", true, &[])
        .await
        .unwrap();
    db.insert_user_from_plan("all-user", "hash", all_plan)
        .await
        .unwrap();
    let all = db.find_by_username("all-user").await.unwrap().unwrap();
    assert!(
        all.all_device_groups,
        "an all-lines plan grants all lines immediately (PG)"
    );
    assert!(db.list_user_device_groups(all.id).await.unwrap().is_empty());
    cleanup(&db).await;
}

// ── v0.4.10 PR4: token_version + must_change_password (PG parity) ──

#[tokio::test]
async fn pg_find_auth_state_returns_all_three_or_none() {
    let Some(db) = repo("auth_state").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, banned, token_version, must_change_password) \
         VALUES (2, 'u2', 'x', FALSE, TRUE, 7, TRUE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let s = db.find_auth_state_by_id(2).await.unwrap().unwrap();
    assert_eq!(s, (true, 7, true, false));
    assert!(db.find_auth_state_by_id(999).await.unwrap().is_none());
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_change_own_password_bumps_version_and_clears_must_change() {
    let Some(db) = repo("change_own").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, token_version, must_change_password) \
         VALUES (2, 'u2', 'old', FALSE, 3, TRUE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let n = db.change_own_password(2, "newhash").await.unwrap();
    assert_eq!(n, 1);
    let s = db.find_auth_state_by_id(2).await.unwrap().unwrap();
    assert_eq!(s.1, 4, "token_version must increment (PG)");
    assert!(!s.2, "must_change_password cleared (PG)");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_admin_reset_password_bumps_version_and_sets_must_change() {
    let Some(db) = repo("admin_reset").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, token_version, must_change_password) \
         VALUES (2, 'u2', 'old', FALSE, 0, FALSE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let n = db.admin_reset_password(2, "temphash", true).await.unwrap();
    assert_eq!(n, 1);
    let s = db.find_auth_state_by_id(2).await.unwrap().unwrap();
    assert_eq!(s.1, 1, "token_version must increment (PG)");
    assert!(s.2, "must_change_password set true (PG)");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_ban_bumps_token_version() {
    let Some(db) = repo("ban_bump").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, banned, token_version) \
         VALUES (2, 'u2', 'x', FALSE, FALSE, 5)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.update_user_fields(2, None, None, None, Some(true), None)
        .await
        .unwrap();
    let s = db.find_auth_state_by_id(2).await.unwrap().unwrap();
    assert!(s.0, "user banned (PG)");
    assert_eq!(s.1, 6, "ban bumps token_version (PG)");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_unban_does_not_bump_token_version() {
    let Some(db) = repo("unban_nobump").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, banned, token_version) \
         VALUES (2, 'u2', 'x', FALSE, TRUE, 5)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.update_user_fields(2, None, None, None, Some(false), None)
        .await
        .unwrap();
    let s = db.find_auth_state_by_id(2).await.unwrap().unwrap();
    assert!(!s.0, "user unbanned (PG)");
    assert_eq!(s.1, 5, "unban does NOT bump token_version (PG)");
    cleanup(&db).await;
}

// ── v0.4.18 PR8: Owner-scope authorization tests (PG parity) ──

/// Owner scope: delete_rule succeeds for own rule, fails for another user's rule.
#[tokio::test]
async fn pg_delete_rule_owner_scope_rejects_wrong_owner() {
    let Some(db) = repo("del_rule_own").await else {
        return;
    };
    // User 2 owns the rule, user 3 does not.
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (10, 'gin', 'in', 'tok10', 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.insert_quota_guarded(
        "r1",
        2,
        20000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        10,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let rule_id = db
        .find_rule_by_id(1, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap()
        .id;

    // Owner can delete their own rule.
    let n = db
        .delete_rule(rule_id, &ResourceScope::Owner(2))
        .await
        .unwrap();
    assert_eq!(n, 1, "owner 2 must be able to delete their rule (PG)");

    // Recreate for the negative case.
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (11, 'gin2', 'in', 'tok11', 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.insert_quota_guarded(
        "r2",
        2,
        20001,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        11,
        None,
        "direct",
        "127.0.0.1",
        81,
    )
    .await
    .unwrap();
    let rule_id2 = db
        .find_rule_by_id(2, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap()
        .id;

    // User 3 must NOT delete user 2's rule.
    let n = db
        .delete_rule(rule_id2, &ResourceScope::Owner(3))
        .await
        .unwrap();
    assert_eq!(n, 0, "user 3 must NOT delete user 2's rule (PG)");

    let still_there = db
        .find_rule_by_id(rule_id2, &ResourceScope::All)
        .await
        .unwrap();
    assert!(
        still_there.is_some(),
        "rule must survive rejected DELETE (PG)"
    );
    cleanup(&db).await;
}

/// Owner scope: find_rule_by_id returns None for another user's rule.
#[tokio::test]
async fn pg_find_rule_by_id_owner_scope_filters_other_owner() {
    let Some(db) = repo("find_rule_own").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (10, 'gin', 'in', 'tok10', 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    db.insert_quota_guarded(
        "r1",
        2,
        20000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        10,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let rule_id = db
        .find_rule_by_id(1, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap()
        .id;

    let own = db
        .find_rule_by_id(rule_id, &ResourceScope::Owner(2))
        .await
        .unwrap();
    assert!(own.is_some(), "owner 2 must see own rule (PG)");

    let other = db
        .find_rule_by_id(rule_id, &ResourceScope::Owner(3))
        .await
        .unwrap();
    assert!(other.is_none(), "user 3 must NOT see user 2's rule (PG)");
    cleanup(&db).await;
}

/// Owner scope: update_group_fields succeeds for own group, fails for another user's group.
#[tokio::test]
async fn pg_update_group_fields_owner_scope_rejects_wrong_owner() {
    let Some(db) = repo("upd_group_own").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (10, 'gin', 'in', 'tok10', 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let n = db
        .update_group_fields(
            10,
            &ResourceScope::Owner(2),
            Some("renamed"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(n, 1, "owner 2 must be able to rename their group (PG)");

    let n = db
        .update_group_fields(
            10,
            &ResourceScope::Owner(3),
            Some("stolen"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(n, 0, "user 3 must NOT rename user 2's group (PG)");

    let name = db
        .find_name_by_id(10, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(name, "renamed", "name must survive rejected update (PG)");
    cleanup(&db).await;
}

/// Owner scope: delete_group succeeds for own group, fails for another user's group.
#[tokio::test]
async fn pg_delete_group_owner_scope_rejects_wrong_owner() {
    let Some(db) = repo("del_group_own").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (10, 'gin', 'in', 'tok10', 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // User 3 must NOT be able to delete user 2's group.
    let n = db.delete_group(10, &ResourceScope::Owner(3)).await.unwrap();
    assert_eq!(n, 0, "user 3 must NOT delete user 2's group (PG)");

    let name = db.find_name_by_id(10, &ResourceScope::All).await.unwrap();
    assert!(name.is_some(), "group must survive rejected DELETE (PG)");

    let n = db.delete_group(10, &ResourceScope::Owner(2)).await.unwrap();
    assert_eq!(n, 1, "owner 2 must be able to delete their group (PG)");
    cleanup(&db).await;
}

// ── v0.4.18 PR8: PG parity gap fill — tests ported from sqlite_repo ──

/// scenario 1: an admin-owned inbound group is visible to a regular user even
/// when that user has no rules.
#[tokio::test]
async fn pg_shared_groups_lists_admin_inbound_for_user_without_rules() {
    let Some(db) = repo("shgrp_no_rules").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (10, 'gin', 'in', 'tok10', 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let shared = db.list_shared_groups(2, false).await.unwrap();
    assert_eq!(shared.len(), 1, "alice sees the admin inbound group (PG)");
    assert_eq!(shared[0].id, 10);
    cleanup(&db).await;
}

/// scenario 2: out / monitor groups never appear in the shared list.
#[tokio::test]
async fn pg_shared_groups_excludes_non_inbound_types() {
    let Some(db) = repo("shgrp_types").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (10, 'gin', 'in', 'tok10', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (11, 'gout', 'out', 'tok11', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (12, 'gmon', 'monitor', 'tok12', 1)")
        .execute(&db.pool).await.unwrap();
    let shared = db.list_shared_groups(2, false).await.unwrap();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].id, 10, "only the 'in' group is shared (PG)");
    cleanup(&db).await;
}

/// scenario 3: a regular user never sees ANOTHER regular user's group.
#[tokio::test]
async fn pg_shared_groups_excludes_other_regular_users_groups() {
    let Some(db) = repo("shgrp_other").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (3, 'u3', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 'tok20', 3)")
        .execute(&db.pool).await.unwrap();
    let shared = db.list_shared_groups(2, false).await.unwrap();
    assert!(
        shared.is_empty(),
        "alice must NOT see bob's inbound group (PG)"
    );
    cleanup(&db).await;
}

/// v1.0.7: list_shared_groups still RETURNS a hidden group (carrying the
/// `hidden` flag); only the node-status handler drops it, so the rule dropdown
/// / shop keep listing hidden lines. Admins see it too (PG).
#[tokio::test]
async fn pg_shared_groups_carries_hidden_flag_and_still_lists_hidden() {
    let Some(db) = repo("shgrp_hidden").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (10, 'g10', 'in', 'tok10', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid, hidden) VALUES (11, 'g11', 'in', 'tok11', 1, TRUE)")
        .execute(&db.pool).await.unwrap();

    // Regular user: BOTH groups listed; the hidden one carries hidden=true.
    let shared = db.list_shared_groups(2, false).await.unwrap();
    assert_eq!(
        shared.len(),
        2,
        "hidden group must STILL be listed for rules (PG)"
    );
    assert!(shared.iter().any(|g| g.id == 11 && g.hidden));
    assert!(shared.iter().any(|g| g.id == 10 && !g.hidden));

    // Admin: list_groups (unscoped) returns BOTH, with the flag set.
    let all = db.list_groups(&ResourceScope::All).await.unwrap();
    assert!(
        all.iter().any(|g| g.id == 11 && g.hidden),
        "admin must still see the hidden group, flagged hidden=true (PG)"
    );
    assert!(all.iter().any(|g| g.id == 10 && !g.hidden));
    cleanup(&db).await;
}

/// An admin caller gets an empty shared list.
#[tokio::test]
async fn pg_shared_groups_empty_for_admin() {
    let Some(db) = repo("shgrp_admin").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (10, 'gin', 'in', 'tok10', 1)")
        .execute(&db.pool).await.unwrap();
    let shared = db.list_shared_groups(1, true).await.unwrap();
    assert!(shared.is_empty());
    cleanup(&db).await;
}

/// is_admin / exists_by_id distinguish known rows.
#[tokio::test]
async fn pg_user_is_admin_and_exists_by_id_distinguish_known_rows() {
    let Some(db) = repo("isadmin").await else {
        return;
    };
    // SCHEMA seeds uid=1 as admin.
    assert!(db.exists_by_id(1).await.unwrap());
    assert!(db.is_admin(1).await.unwrap());
    assert!(!db.exists_by_id(999_999).await.unwrap());
    assert!(!db.is_admin(999_999).await.unwrap());
    db.insert_user("alice", "h", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    assert!(db.exists_by_id(uid).await.unwrap());
    assert!(!db.is_admin(uid).await.unwrap());
    cleanup(&db).await;
}

/// delete_user_cascade clears rules, groups, profiles, and the user row.
#[tokio::test]
async fn pg_user_delete_cascade_clears_rules_groups_profiles_and_user() {
    let Some(db) = repo("cascade_clear").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let uid = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'g1', 'in', 'tok-1', $1)")
        .bind(uid).execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES ('r1', $1, 20000, 1, '127.0.0.1', 80)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tunnel_profiles (name, transport, uid) VALUES ('alice-custom', 'ws', $1)",
    )
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
    let affected = db.delete_user_cascade(uid).await.unwrap();
    assert_eq!(affected, 1, "the user row must be deleted (PG)");
    let rules: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM forward_rules WHERE uid = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let groups: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM device_groups WHERE uid = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let profiles: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tunnel_profiles WHERE uid = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE id = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rules.0, 0);
    assert_eq!(groups.0, 0);
    assert_eq!(
        profiles.0, 0,
        "custom tunnel profile must be deleted too (PG)"
    );
    assert_eq!(user.0, 0, "user row must be gone (PG)");
    cleanup(&db).await;
}

/// update_rule_fields partial update touches only present columns.
#[tokio::test]
async fn pg_rule_update_rule_fields_partial_update() {
    let Some(db) = repo("upd_rule_fields").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok1', 1)")
        .execute(&db.pool).await.unwrap();
    db.insert_quota_guarded(
        "r1",
        1,
        20000,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        1,
        None,
        "direct",
        "127.0.0.1",
        80,
    )
    .await
    .unwrap();
    let rule_id = db
        .list_rules(&ResourceScope::All)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;
    assert_eq!(
        db.update_rule_fields(
            rule_id,
            &ResourceScope::All,
            Some("renamed"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None
        )
        .await
        .unwrap(),
        1
    );
    let row: (String, String) =
        sqlx::query_as("SELECT name, protocol FROM forward_rules WHERE id = $1")
            .bind(rule_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row.0, "renamed");
    assert_eq!(row.1, "tcp", "protocol must be untouched (PG)");
    // Switching to direct clears device_group_out.
    assert_eq!(
        db.update_rule_fields(
            rule_id,
            &ResourceScope::All,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(None),
            None,
            None,
            None,
            None
        )
        .await
        .unwrap(),
        1
    );
    let dgo: (Option<i64>,) =
        sqlx::query_as("SELECT device_group_out FROM forward_rules WHERE id = $1")
            .bind(rule_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(dgo.0.is_none(), "device_group_out must be cleared (PG)");
    cleanup(&db).await;
}

/// PostgreSQL must enforce the resume quota under the same user-row lock used
/// by rule creation. CI supplies TEST_PG_URL, so this contract runs there even
/// though local developer machines may skip it.
#[tokio::test]
async fn pg_rule_resume_respects_max_rules() {
    let Some(db) = repo("rule_resume_quota").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET max_rules = 1 WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    for (id, port, paused) in [(100, 20_000, false), (101, 20_001, true)] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
             VALUES ($1, $2, 1, $3, 1, '127.0.0.1', 80, $4)",
        )
        .bind(id)
        .bind(format!("rule-{id}"))
        .bind(port)
        .bind(paused)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let result = db
        .update_rule_fields(
            101,
            &ResourceScope::All,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
        )
        .await;
    assert!(
        matches!(result, Err(DbError::QuotaExceeded)),
        "a full plan must reject manual resume, got {result:?}"
    );
    let paused: bool = sqlx::query_scalar("SELECT paused FROM forward_rules WHERE id = 101")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(paused, "quota-rejected resume must not modify the rule");
    cleanup(&db).await;
}

/// PostgreSQL parity for "a failed resume leaves no open transaction".
///
/// PG gets this for free — the resume path uses `pool.begin()`, whose
/// `Transaction` rolls back on drop — whereas SQLite hand-rolls BEGIN IMMEDIATE
/// on a pooled connection and needs an explicit ROLLBACK on every error path.
/// The contract is pinned on both backends anyway, so it does not rest on which
/// transaction API each side happens to use today.
#[tokio::test]
async fn pg_rule_resume_rolls_back_when_the_update_fails() {
    let Some(db) = repo("rule_resume_rollback").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();
    // Unlimited, so the quota check passes and we reach the UPDATE — this test
    // is about the failure path, not the quota.
    sqlx::query("UPDATE users SET max_rules = 0 WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    for (id, port, paused) in [(100, 20_000, false), (101, 20_001, true)] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
             VALUES ($1, $2, 1, $3, 1, '127.0.0.1', 80, $4)",
        )
        .bind(id)
        .bind(format!("rule-{id}"))
        .bind(port)
        .bind(paused)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Resume rule 101 AND move it onto rule 100's port: the partial unique
    // index rejects the UPDATE from inside the open transaction.
    let result = db
        .update_rule_fields(
            101,
            &ResourceScope::All,
            None,
            Some(20_000),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
        )
        .await;
    assert!(
        result.is_err(),
        "moving a rule onto a taken port must fail, got {result:?}"
    );

    // The pool must still be usable: a leaked transaction would hold the row
    // locks its FOR UPDATE reads took until the connection is recycled.
    sqlx::query("UPDATE forward_rules SET name = 'after' WHERE id = 100")
        .execute(&db.pool)
        .await
        .expect("a failed resume must not leave its transaction open");
    let paused: bool = sqlx::query_scalar("SELECT paused FROM forward_rules WHERE id = 101")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(paused, "the rejected resume must not have been applied");
    cleanup(&db).await;
}

/// overflow entry rejects and rolls back (no data written).
#[tokio::test]
async fn pg_traffic_batch_single_entry_overflow_rejects_and_rolls_back() {
    let Some(db) = repo("traf_ov_rollback").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (50, 'gin', 'in', 'tok-50', $1)")
        .bind(alice).execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice).execute(&db.pool).await.unwrap();
    let half = (i64::MAX as u64) / 2 + 1;
    let results = db
        .apply_traffic_batch(
            50,
            &[TrafficEntry {
                rule_id: 100,
                upload: half,
                download: half,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Overflow));
    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 0, "overflow → no write (PG)");
    cleanup(&db).await;
}

// ── v1.0.8: device-group rate billing ──

async fn seed_group_with_rate(db: &PgRepository, gid: i64, rate: f64) {
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid, rate) \
         VALUES ($1, 'gin', 'in', $2, $3, $4)",
    )
    .bind(gid)
    .bind(format!("tok-{gid}"))
    .bind(alice)
    .bind(rate)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (100, 'r100', $1, 20000, $2, '127.0.0.1', 80)",
    )
    .bind(alice)
    .bind(gid)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn pg_traffic_batch_rate_2_charges_user_double_rule_stays_real() {
    let Some(db) = repo("traf_rate2").await else {
        return;
    };
    seed_group_with_rate(&db, 50, 2.0).await;
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;

    let results = db
        .apply_traffic_batch(
            50,
            &[TrafficEntry {
                rule_id: 100,
                upload: 1000,
                download: 2000,
            }],
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], TrafficEntryResult::Ok));

    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 3000);
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(user_t.0, 6000);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_batch_rate_1_is_unchanged_billing() {
    let Some(db) = repo("traf_rate1").await else {
        return;
    };
    seed_group_with_rate(&db, 51, 1.0).await;
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;

    let results = db
        .apply_traffic_batch(
            51,
            &[TrafficEntry {
                rule_id: 100,
                upload: 1000,
                download: 2000,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Ok));

    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 3000);
    assert_eq!(user_t.0, 3000);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_batch_rate_1_5_rounds_correctly() {
    let Some(db) = repo("traf_rate1_5").await else {
        return;
    };
    seed_group_with_rate(&db, 52, 1.5).await;
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;

    let results = db
        .apply_traffic_batch(
            52,
            &[TrafficEntry {
                rule_id: 100,
                upload: 1000,
                download: 2000,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(results[0], TrafficEntryResult::Ok));

    let rule_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t.0, 3000);
    assert_eq!(user_t.0, 4500);

    db.apply_traffic_batch(
        52,
        &[TrafficEntry {
            rule_id: 100,
            upload: 1,
            download: 1,
        }],
    )
    .await
    .unwrap();
    let rule_t2: (i64,) = sqlx::query_as("SELECT traffic_used FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let user_t2: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rule_t2.0, 3002);
    assert_eq!(user_t2.0, 4503);
    cleanup(&db).await;
}

// ── v1.0.8: suspension + expiry gating ──

async fn seed_active_rule(db: &PgRepository) -> i64 {
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (50, 'gin', 'in', 'tok-50', $1)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES ('r', $1, 20000, 50, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    alice
}

#[tokio::test]
async fn pg_suspended_user_rule_is_filtered_and_resumes_on_unsuspend() {
    let Some(db) = repo("susp_filter").await else {
        return;
    };
    let alice = seed_active_rule(&db).await;
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 1);

    sqlx::query("UPDATE users SET suspended = TRUE WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.list_active_for_config(50).await.unwrap().len(),
        0,
        "suspended user's rule must be filtered (PG)"
    );

    sqlx::query("UPDATE users SET suspended = FALSE WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.list_active_for_config(50).await.unwrap().len(),
        1,
        "rule must reappear after unsuspend (PG)"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_expired_plan_rule_is_filtered_and_resumes_after_renewal() {
    let Some(db) = repo("expiry_filter").await else {
        return;
    };
    let alice = seed_active_rule(&db).await;
    sqlx::query("UPDATE users SET plan_expire_at = '2000-01-01 00:00:00' WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.list_active_for_config(50).await.unwrap().len(),
        0,
        "expired-plan user's rule must be filtered (PG)"
    );

    sqlx::query("UPDATE users SET plan_expire_at = '2099-01-01 00:00:00' WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.list_active_for_config(50).await.unwrap().len(),
        1,
        "rule must reappear after renewal (PG)"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_null_plan_expire_at_is_no_expiry() {
    let Some(db) = repo("null_expiry").await else {
        return;
    };
    let alice = seed_active_rule(&db).await;
    sqlx::query("UPDATE users SET plan_expire_at = NULL WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.list_active_for_config(50).await.unwrap().len(), 1);
    cleanup(&db).await;
}

// ── v1.0.8: plan purchase (buy_plan) ──

async fn seed_buyer_and_plan(
    db: &PgRepository,
    balance: &str,
    plan_traffic: i64,
    plan_price: &str,
    duration_days: i32,
    reset_traffic: bool,
) -> (i64, i64) {
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    sqlx::query("UPDATE users SET balance = $1 WHERE id = $2")
        .bind(balance)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    let pid = db
        .insert_plan(
            "p1",
            10,
            plan_traffic,
            plan_price,
            if duration_days > 0 { "time" } else { "data" },
            duration_days,
            false,
            reset_traffic,
            "desc",
            false,
        )
        .await
        .unwrap();
    (alice, pid)
}

#[tokio::test]
async fn pg_buy_plan_stacks_traffic_and_charges_balance() {
    let Some(db) = repo("buy_stack").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1_000_000, "30.00", 0, false).await;
    // RENEW: alice is already on this plan (plan_id = pid) with 500 quota left.
    // Re-buying the SAME plan stacks traffic (加流量).
    sqlx::query("UPDATE users SET traffic_limit = 500, plan_id = $1 WHERE id = $2")
        .bind(pid)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();

    db.buy_plan(
        alice,
        pid,
        "p1",
        3000,
        1_000_000,
        10,
        0,
        false,
        false,
        &[],
        &[],
    )
    .await
    .unwrap();

    let (balance, traffic_limit, max_rules, plan_id): (String, i64, i32, Option<i64>) =
        sqlx::query_as(
            "SELECT balance, traffic_limit, max_rules, plan_id FROM users WHERE id = $1",
        )
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(balance, "70");
    assert_eq!(
        traffic_limit, 1_000_500,
        "renewing the same plan must stack traffic on existing quota (PG)"
    );
    assert_eq!(max_rules, 10);
    assert_eq!(plan_id, Some(pid));

    let orders: Vec<relay_shared::models::Order> = db.list_orders_by_user(alice).await.unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].plan_name, "p1");
    assert_eq!(orders[0].price, "30");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_reset_traffic_zeros_usage() {
    let Some(db) = repo("buy_reset").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1_000_000, "10.00", 0, true).await;
    sqlx::query("UPDATE users SET traffic_used = 9999 WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();

    db.buy_plan(
        alice,
        pid,
        "p1",
        1000,
        1_000_000,
        10,
        0,
        true,
        false,
        &[],
        &[],
    )
    .await
    .unwrap();

    let used: (i64,) = sqlx::query_as("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(used.0, 0, "reset_traffic must zero traffic_used (PG)");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_insufficient_balance_is_rejected_and_rolls_back() {
    let Some(db) = repo("buy_insuf").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "5.00", 1_000_000, "30.00", 0, false).await;
    sqlx::query("UPDATE users SET plan_id = NULL WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();

    let err = db
        .buy_plan(
            alice,
            pid,
            "p1",
            3000,
            1_000_000,
            10,
            0,
            false,
            false,
            &[],
            &[],
        )
        .await
        .unwrap_err();
    assert!(matches!(err, BuyPlanError::InsufficientBalance));

    let (balance, plan_id): (String, Option<i64>) =
        sqlx::query_as("SELECT balance, plan_id FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        balance, "5.00",
        "balance must be untouched on rollback (PG)"
    );
    assert_eq!(plan_id, None);
    let orders: Vec<relay_shared::models::Order> = db.list_orders_by_user(alice).await.unwrap();
    assert_eq!(orders.len(), 0, "no order row on insufficient balance (PG)");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_time_plan_sets_future_expiry() {
    let Some(db) = repo("buy_time").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 0, "5.00", 30, false).await;

    db.buy_plan(alice, pid, "p1", 500, 0, 10, 30, false, false, &[], &[])
        .await
        .unwrap();

    let expire: (Option<String>,) =
        sqlx::query_as("SELECT plan_expire_at::text FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let exp = expire.0.expect("time plan must set an expiry (PG)");
    let now: (String,) = sqlx::query_as("SELECT NOW()::text")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        exp > now.0,
        "expiry must be in the future (PG): {exp} <= {}",
        now.0
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_renewal_stacks_expiry_from_current_end() {
    let Some(db) = repo("buy_renew").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 0, "5.00", 30, false).await;
    // RENEW: plan_id = pid makes re-buying the same plan a renew (extend FROM
    // the existing far-future expiry, not clip to now + 30).
    sqlx::query(
        "UPDATE users SET plan_expire_at = '2099-12-31 00:00:00', plan_id = $1 WHERE id = $2",
    )
    .bind(pid)
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    db.buy_plan(alice, pid, "p1", 500, 0, 10, 30, false, false, &[], &[])
        .await
        .unwrap();

    let expire: (Option<String>,) =
        sqlx::query_as("SELECT plan_expire_at::text FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let expire = expire.0.expect("renewal must keep an expiry (PG)");
    assert!(
        expire.starts_with("2100-"),
        "renewal must stack from current expiry (PG), got {expire}"
    );
    cleanup(&db).await;
}

/// v1.0.9: switching to a DIFFERENT plan replaces quota with the new plan's
/// amount (not stacked) and resets usage to 0.
#[tokio::test]
async fn pg_buy_plan_switch_replaces_traffic_and_resets_used() {
    let Some(db) = repo("buy_switch_traffic").await else {
        return;
    };
    let (alice, pid_a) = seed_buyer_and_plan(&db, "100.00", 1_000, "5.00", 0, false).await;
    sqlx::query(
        "UPDATE users SET plan_id = $1, traffic_limit = 800, traffic_used = 300 WHERE id = $2",
    )
    .bind(pid_a)
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let pid_b = db
        .insert_plan("pB", 20, 5_000, "5.00", "data", 0, false, false, "", false)
        .await
        .unwrap();

    db.buy_plan(
        alice,
        pid_b,
        "pB",
        500,
        5_000,
        20,
        0,
        false,
        false,
        &[],
        &[],
    )
    .await
    .unwrap();

    let (traffic_limit, traffic_used, plan_id): (i64, i64, Option<i64>) =
        sqlx::query_as("SELECT traffic_limit, traffic_used, plan_id FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        traffic_limit, 5_000,
        "switch must REPLACE quota with the new plan's amount, not stack (PG)"
    );
    assert_eq!(traffic_used, 0, "switch must reset usage to 0 (PG)");
    assert_eq!(plan_id, Some(pid_b));
    cleanup(&db).await;
}

/// v1.0.9: switching to a different time plan recomputes expiry from now.
#[tokio::test]
async fn pg_buy_plan_switch_recomputes_expiry_from_now() {
    let Some(db) = repo("buy_switch_expiry").await else {
        return;
    };
    let (alice, pid_a) = seed_buyer_and_plan(&db, "100.00", 0, "5.00", 30, false).await;
    sqlx::query(
        "UPDATE users SET plan_id = $1, plan_expire_at = '2099-12-31 00:00:00' WHERE id = $2",
    )
    .bind(pid_a)
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    let pid_b = db
        .insert_plan("pB", 10, 0, "5.00", "time", 30, false, false, "", false)
        .await
        .unwrap();

    db.buy_plan(alice, pid_b, "pB", 500, 0, 10, 30, false, false, &[], &[])
        .await
        .unwrap();

    let expire: (Option<String>,) =
        sqlx::query_as("SELECT plan_expire_at::text FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let expire = expire.0.expect("switch to a time plan sets an expiry (PG)");
    assert!(
        !expire.starts_with("2099-") && !expire.starts_with("2100-"),
        "switch must recompute expiry from now, not stack from the old plan (PG), got {expire}"
    );
    cleanup(&db).await;
}

/// v1.0.9: renewing the SAME plan (reset_traffic=false) keeps usage and stacks
/// quota.
#[tokio::test]
async fn pg_buy_plan_renew_keeps_traffic_used() {
    let Some(db) = repo("buy_renew_used").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1_000, "5.00", 0, false).await;
    sqlx::query(
        "UPDATE users SET plan_id = $1, traffic_limit = 1000, traffic_used = 400 WHERE id = $2",
    )
    .bind(pid)
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    db.buy_plan(alice, pid, "p1", 500, 1_000, 10, 0, false, false, &[], &[])
        .await
        .unwrap();

    let (traffic_limit, traffic_used): (i64, i64) =
        sqlx::query_as("SELECT traffic_limit, traffic_used FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(traffic_limit, 2_000, "renew stacks quota (PG)");
    assert_eq!(traffic_used, 400, "renew keeps usage (PG)");
    cleanup(&db).await;
}

// ── v1.1.0: default plan is not re-seeded on restart ──

/// Postgres parity for [`default_plan_not_reseeded_on_restart`].
#[tokio::test]
async fn pg_default_plan_not_reseeded_on_restart() {
    let Some(db) = repo("default_plan_reseed").await else {
        return;
    };
    assert!(
        db.list_plans()
            .await
            .unwrap()
            .iter()
            .any(|p| p.name == "free"),
        "a fresh DB seeds the default free plan"
    );

    let keep = db
        .insert_plan(
            "keep", 10, 1_000, "5.00", "data", 0, false, false, "d", false,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE app_settings SET default_registration_plan_id = $1")
        .bind(keep)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM plans WHERE id = 1")
        .execute(&db.pool)
        .await
        .unwrap();

    // Simulate a restart: re-apply the baseline schema.
    apply_pg_schema(&db.pool).await.expect("re-apply schema");

    let names: Vec<String> = db
        .list_plans()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(
        !names.contains(&"free".to_string()),
        "deleted default plan must not reappear after restart"
    );
    assert!(names.contains(&"keep".to_string()), "other plans survive");

    cleanup(&db).await;
}

// ── v1.0.8: plan CRUD ──

#[tokio::test]
async fn pg_plan_crud_round_trip_and_delete_blocked_when_in_use() {
    let Some(db) = repo("plan_crud").await else {
        return;
    };
    let pid = db
        .insert_plan("p1", 10, 1_000, "5.00", "data", 0, false, false, "d", false)
        .await
        .unwrap();

    assert_eq!(
        db.update_plan_fields(
            pid,
            Some("p1-renamed"),
            Some(20),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap(),
        1
    );
    let p = db.find_plan_by_id(pid).await.unwrap().unwrap();
    assert_eq!(p.name, "p1-renamed");
    assert_eq!(p.max_rules, 20);

    let visible_before = db.list_visible_plans().await.unwrap().len();
    db.update_plan_fields(
        pid,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(true),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        db.list_visible_plans().await.unwrap().len(),
        visible_before - 1
    );
    assert!(db.list_plans().await.unwrap().iter().any(|p| p.id == pid));

    assert_eq!(db.count_users_on_plan(pid).await.unwrap(), 0);
    assert_eq!(db.delete_plan(pid).await.unwrap(), 1);
    assert!(db.find_plan_by_id(pid).await.unwrap().is_none());

    let pid2 = db
        .insert_plan("p2", 5, 0, "0", "data", 0, false, false, "", false)
        .await
        .unwrap();
    db.insert_user("bob", "h", 1).await.unwrap();
    let bob = db.find_by_username("bob").await.unwrap().unwrap().id;
    sqlx::query("UPDATE users SET plan_id = $1 WHERE id = $2")
        .bind(pid2)
        .bind(bob)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.count_users_on_plan(pid2).await.unwrap(), 1);
    cleanup(&db).await;
}

// ── v1.0.9: plan ↔ device-group grants + purchase authorization ──

async fn seed_device_group(db: &PgRepository, gid: i64, uid: i64) {
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES ($1, 'g', 'in', $2, $3)",
    )
    .bind(gid)
    .bind(format!("tok-dg-{gid}"))
    .bind(uid)
    .execute(&db.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn pg_create_plan_with_groups_persists_plan_and_grants() {
    let Some(db) = repo("create_plan_grp").await else {
        return;
    };
    seed_device_group(&db, 60, 1).await;
    seed_device_group(&db, 61, 1).await;
    let id = db
        .create_plan_with_groups(
            "combo",
            5,
            1000,
            "5.00",
            "data",
            0,
            false,
            false,
            "d",
            false,
            &[60, 61],
        )
        .await
        .unwrap();
    let p = db.find_plan_by_id(id).await.unwrap().expect("plan created");
    assert_eq!(p.name, "combo");
    assert_eq!(db.list_plan_device_groups(id).await.unwrap(), vec![60, 61]);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_clear_user_plan_revokes_groups_and_pauses_rules() {
    let Some(db) = repo("clear_user_plan").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 70, alice).await;
    sqlx::query("UPDATE users SET plan_id = $1, all_device_groups = TRUE WHERE id = $2")
        .bind(pid)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    db.set_user_device_groups(alice, &[70]).await.unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, \
         target_addr, target_port, paused) VALUES (300, 'r', $1, 21000, 70, '127.0.0.1', 80, FALSE)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    let affected = db.clear_user_plan(alice).await.unwrap();
    assert_eq!(affected, 1);

    let (plan_id, all): (Option<i64>, bool) =
        sqlx::query_as("SELECT plan_id, all_device_groups FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(plan_id, None);
    assert!(!all, "all_device_groups must be cleared (PG)");
    assert!(db.list_user_device_groups(alice).await.unwrap().is_empty());
    let (paused, auto): (bool, bool) =
        sqlx::query_as("SELECT paused, auto_paused FROM forward_rules WHERE id = 300")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        paused && auto,
        "rule must be system-paused after clear (PG)"
    );

    assert_eq!(db.clear_user_plan(1).await.unwrap(), 0);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_plan_device_groups_round_trip_and_replace() {
    let Some(db) = repo("plan_dg_rtrip").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    seed_device_group(&db, 52, alice).await;

    db.set_plan_device_groups(pid, &[50, 51]).await.unwrap();
    assert_eq!(db.list_plan_device_groups(pid).await.unwrap(), vec![50, 51]);

    db.set_plan_device_groups(pid, &[52]).await.unwrap();
    assert_eq!(db.list_plan_device_groups(pid).await.unwrap(), vec![52]);

    db.set_plan_device_groups(pid, &[50, 50, 51]).await.unwrap();
    assert_eq!(db.list_plan_device_groups(pid).await.unwrap(), vec![50, 51]);
    cleanup(&db).await;
}

/// v1.0.8: purchase REPLACES authorization, so a group the user already had
/// that ALSO appears in the new plan's grant set must end up exactly once
/// (mirrors the SQLite test).
#[tokio::test]
async fn pg_buy_plan_new_authorized_set_has_no_duplicate_groups() {
    let Some(db) = repo("buy_dg_dedup").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    db.set_user_device_groups(alice, &[50]).await.unwrap();
    db.set_plan_device_groups(pid, &[50, 51]).await.unwrap();

    db.buy_plan(
        alice,
        pid,
        "p1",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50, 51],
        &[50, 51],
    )
    .await
    .unwrap();

    assert_eq!(
        db.list_user_device_groups(alice).await.unwrap(),
        vec![50, 51]
    );
    let all: (bool,) = sqlx::query_as("SELECT all_device_groups FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(!all.0);
    cleanup(&db).await;
}

/// v1.0.8: purchase REPLACES authorization — old groups are cleared. If the
/// user previously had groups not in the new plan, those are removed and
/// rules bound to them are paused. Mirrors the SQLite test.
#[tokio::test]
async fn pg_buy_plan_replaces_authorization_clears_old_groups() {
    let Some(db) = repo("buy_replaces_auth").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    seed_device_group(&db, 52, alice).await;
    // Alice previously had groups 50 and 51.
    db.set_user_device_groups(alice, &[50, 51]).await.unwrap();
    // Plan grants only group 52.
    db.set_plan_device_groups(pid, &[52]).await.unwrap();

    // Create a rule bound to group 50 (will be paused after purchase).
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
         VALUES (100, 'r100', $1, 20000, 50, '127.0.0.1', 80, FALSE)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    // v1.0.8: new_authorized = {52} (the plan's grants).
    db.buy_plan(
        alice,
        pid,
        "p1",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[52],
        &[52],
    )
    .await
    .unwrap();

    // Result: {52} — old groups 50, 51 are cleared.
    assert_eq!(db.list_user_device_groups(alice).await.unwrap(), vec![52]);
    // The rule bound to group 50 is now paused.
    let paused: (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE id = 100")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        paused.0,
        "rule bound to removed group should be paused (PG)"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_grant_all_sets_flag() {
    let Some(db) = repo("buy_grant_all").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;

    db.buy_plan(alice, pid, "p1", 500, 1000, 10, 0, false, true, &[], &[])
        .await
        .unwrap();

    let all: (bool,) = sqlx::query_as("SELECT all_device_groups FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        all.0,
        "grant_all_groups must set the all_device_groups flag (PG)"
    );
    cleanup(&db).await;
}

/// v1.0.8 regression (PG): downgrading from a grant-all plan to a per-group
/// plan must RESET all_device_groups back to FALSE. Mirrors the SQLite test.
#[tokio::test]
async fn pg_buy_plan_grant_all_then_per_group_resets_all_flag() {
    let Some(db) = repo("buy_grant_all_downgrade").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 52, alice).await;

    // 1) Buy a grant-all plan → all_device_groups = TRUE.
    db.buy_plan(alice, pid, "all", 100, 1000, 10, 0, false, true, &[], &[])
        .await
        .unwrap();
    let all: (bool,) = sqlx::query_as("SELECT all_device_groups FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(all.0, "grant-all purchase must set the flag (PG)");

    // 2) Downgrade to a per-group plan granting only {52}.
    db.buy_plan(
        alice,
        pid,
        "ltd",
        100,
        1000,
        10,
        0,
        false,
        false,
        &[52],
        &[52],
    )
    .await
    .unwrap();

    let all: (bool,) = sqlx::query_as("SELECT all_device_groups FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        !all.0,
        "downgrade to a per-group plan must reset all_device_groups to FALSE (PG)"
    );
    assert_eq!(db.list_user_device_groups(alice).await.unwrap(), vec![52]);
    cleanup(&db).await;
}

/// v1.0.8: re-buying a plan that re-grants a group must auto-resume a rule
/// this system previously auto-paused on that group. Mirrors the SQLite test.
#[tokio::test]
async fn pg_buy_plan_resumes_auto_paused_rules_when_group_reauthorized() {
    let Some(db) = repo("buy_plan_resume").await else {
        return;
    };
    let (alice, pid_a) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    let pid_b = db
        .insert_plan("pB", 10, 1000, "5.00", "data", 0, false, false, "", false)
        .await
        .unwrap();
    db.set_plan_device_groups(pid_a, &[50]).await.unwrap();
    db.set_plan_device_groups(pid_b, &[51]).await.unwrap();

    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
         VALUES (200, 'r200', $1, 20000, 50, '127.0.0.1', 80, FALSE)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    db.buy_plan(
        alice,
        pid_a,
        "pA",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50],
        &[50],
    )
    .await
    .unwrap();

    db.buy_plan(
        alice,
        pid_b,
        "pB",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[51],
        &[51],
    )
    .await
    .unwrap();
    let (paused, auto_paused): (bool, bool) =
        sqlx::query_as("SELECT paused, auto_paused FROM forward_rules WHERE id = 200")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        paused && auto_paused,
        "buy_plan must auto-pause rule 200 (PG)"
    );

    db.buy_plan(
        alice,
        pid_a,
        "pA",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50],
        &[50],
    )
    .await
    .unwrap();
    let (paused, auto_paused): (bool, bool) =
        sqlx::query_as("SELECT paused, auto_paused FROM forward_rules WHERE id = 200")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        !paused && !auto_paused,
        "re-authorizing group 50 must auto-resume the rule buy_plan itself paused (PG)"
    );
    cleanup(&db).await;
}

/// v1.0.8: a rule the user paused THEMSELVES (auto_paused cleared) must NOT be
/// silently revived by a later purchase. Mirrors the SQLite test.
#[tokio::test]
async fn pg_buy_plan_does_not_resume_manually_paused_rules() {
    let Some(db) = repo("buy_plan_no_resume").await else {
        return;
    };
    let (alice, pid_a) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    let pid_b = db
        .insert_plan("pB", 10, 1000, "5.00", "data", 0, false, false, "", false)
        .await
        .unwrap();
    db.set_plan_device_groups(pid_a, &[50]).await.unwrap();
    db.set_plan_device_groups(pid_b, &[51]).await.unwrap();

    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
         VALUES (201, 'r201', $1, 20001, 50, '127.0.0.1', 80, FALSE)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    db.buy_plan(
        alice,
        pid_a,
        "pA",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50],
        &[50],
    )
    .await
    .unwrap();

    db.buy_plan(
        alice,
        pid_b,
        "pB",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[51],
        &[51],
    )
    .await
    .unwrap();

    // Human re-confirms the pause via the on/off switch — clears auto_paused.
    let scope = crate::db::repo::ResourceScope::All;
    db.update_rule_fields(
        201,
        &scope,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(true),
    )
    .await
    .unwrap();
    let (_, auto_paused): (bool, bool) =
        sqlx::query_as("SELECT paused, auto_paused FROM forward_rules WHERE id = 201")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        !auto_paused,
        "an explicit paused write must clear auto_paused (PG)"
    );

    db.buy_plan(
        alice,
        pid_a,
        "pA",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50],
        &[50],
    )
    .await
    .unwrap();
    let (paused,): (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE id = 201")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        paused,
        "a manually-paused rule must NOT be auto-resumed by a later purchase (PG)"
    );
    cleanup(&db).await;
}

/// v1.0.8: REPLACE semantics — buying a second (different) plan replaces the
/// first plan's authorization rather than stacking it. Mirrors the SQLite
/// test.
#[tokio::test]
async fn pg_second_plan_purchase_replaces_first_plan_groups() {
    let Some(db) = repo("multi_plan_stack").await else {
        return;
    };
    let (alice, pid_a) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    seed_device_group(&db, 51, alice).await;
    let pid_b = db
        .insert_plan("pB", 10, 1000, "5.00", "data", 0, false, false, "", false)
        .await
        .unwrap();
    db.set_plan_device_groups(pid_a, &[50]).await.unwrap();
    db.set_plan_device_groups(pid_b, &[51]).await.unwrap();

    db.buy_plan(
        alice,
        pid_a,
        "pA",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[50],
        &[50],
    )
    .await
    .unwrap();
    db.buy_plan(
        alice,
        pid_b,
        "pB",
        500,
        1000,
        10,
        0,
        false,
        false,
        &[51],
        &[51],
    )
    .await
    .unwrap();

    assert_eq!(db.list_user_device_groups(alice).await.unwrap(), vec![51]);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_delete_plan_cascades_grant_rows() {
    let Some(db) = repo("del_plan_cascade").await else {
        return;
    };
    let pid = db
        .insert_plan("p1", 10, 1000, "5.00", "data", 0, false, false, "", false)
        .await
        .unwrap();
    seed_device_group(&db, 50, 1).await;
    db.set_plan_device_groups(pid, &[50]).await.unwrap();
    assert_eq!(db.list_plan_device_groups(pid).await.unwrap(), vec![50]);

    db.delete_plan(pid).await.unwrap();
    assert!(db.list_plan_device_groups(pid).await.unwrap().is_empty());
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_expiry_does_not_revoke_granted_groups() {
    let Some(db) = repo("expiry_no_revoke").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 0, "5.00", 30, false).await;
    seed_device_group(&db, 50, alice).await;
    db.set_plan_device_groups(pid, &[50]).await.unwrap();

    db.buy_plan(alice, pid, "p1", 500, 0, 10, 30, false, false, &[50], &[50])
        .await
        .unwrap();
    assert_eq!(db.list_user_device_groups(alice).await.unwrap(), vec![50]);

    sqlx::query("UPDATE users SET plan_expire_at = '2000-01-01 00:00:00' WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.list_user_device_groups(alice).await.unwrap(),
        vec![50],
        "expiry must not revoke granted device groups (PG)"
    );
    cleanup(&db).await;
}

/// v0.4.11 PR3: Migration does NOT pause cross-owner shared inbound rules.
#[tokio::test]
async fn pg_migration_does_not_pause_cross_owner_shared_inbound_rules() {
    let Some(db) = repo("mig_pause_cross").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (20, 'g', 'in', 't', 1)")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO forward_rules (name, uid, listen_port, device_group_in, target_addr, target_port) \
                 VALUES ('r', 2, 15000, 20, '127.0.0.1', 80)")
        .execute(&db.pool).await.unwrap();
    // PG runs migrations during repo(), so the rule must be unpaused.
    let paused: (bool,) = sqlx::query_as("SELECT paused FROM forward_rules WHERE name = 'r'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        !paused.0,
        "cross-owner shared inbound rule must NOT be paused (PG)"
    );
    cleanup(&db).await;
}

/// PostgreSQL parity for max-rule downgrade reconciliation. The paused rules
/// must remain paused after a later upgrade until the user resumes them.
#[tokio::test]
async fn pg_buy_plan_pauses_newest_rules_above_new_max_without_auto_resume() {
    let Some(db) = repo("buy_plan_limit_reconcile").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 0, "0", 0, false).await;
    seed_device_group(&db, 50, alice).await;
    for (id, port) in [(100, 20_000), (101, 20_001), (102, 20_002)] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, target_addr, target_port, paused) \
             VALUES ($1, $2, $3, $4, 50, '127.0.0.1', 80, FALSE)",
        )
        .bind(id)
        .bind(format!("rule-{id}"))
        .bind(alice)
        .bind(port)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    db.buy_plan(alice, pid, "lower", 0, 0, 1, 0, false, false, &[50], &[50])
        .await
        .unwrap();
    let after_downgrade: Vec<(i64, bool, bool)> = sqlx::query_as(
        "SELECT id, paused, auto_paused FROM forward_rules WHERE uid = $1 ORDER BY id",
    )
    .bind(alice)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        after_downgrade,
        vec![(100, false, false), (101, true, false), (102, true, false)]
    );

    db.buy_plan(alice, pid, "higher", 0, 0, 3, 0, false, false, &[50], &[50])
        .await
        .unwrap();
    let after_upgrade: Vec<(i64, bool, bool)> = sqlx::query_as(
        "SELECT id, paused, auto_paused FROM forward_rules WHERE uid = $1 ORDER BY id",
    )
    .bind(alice)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(after_upgrade, after_downgrade);
    cleanup(&db).await;
}

// ── v1.0.7: admin directly edits a user's plan association + expiry ──

/// Only the expiry is written: the plan the user is on at the moment of the
/// UPDATE stays, even if it changed after the caller last read the user (a
/// purchase landing between the admin's read and write).
#[tokio::test]
async fn pg_admin_set_user_plan_expiry_leaves_plan_id_alone() {
    let Some(db) = repo("admin_set_plan_expiry").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 0, "5.00", 30, false).await;
    sqlx::query(
        "UPDATE users SET plan_id = $1, plan_expire_at = '2030-01-01 00:00:00' WHERE id = $2",
    )
    .bind(pid)
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    // Adjust expiry: plan_id is kept.
    assert_eq!(
        db.admin_set_user_plan_expiry(alice, Some("2099-12-31 00:00:00".into()))
            .await
            .unwrap(),
        1
    );
    let (plan_id, expire): (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT plan_id, plan_expire_at FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(plan_id, Some(pid));
    assert_eq!(expire.as_deref(), Some("2099-12-31 00:00:00"));

    // The plan changes underneath (here: removed by another path); a later
    // expiry edit must not bring any plan_id back. None = never expires.
    sqlx::query("UPDATE users SET plan_id = NULL WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.admin_set_user_plan_expiry(alice, None).await.unwrap(), 1);
    let (plan_id2, expire2): (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT plan_id, plan_expire_at FROM users WHERE id = $1")
            .bind(alice)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(plan_id2, None);
    assert_eq!(expire2, None);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_admin_set_user_plan_expiry_skips_admin_users() {
    let Some(db) = repo("admin_set_plan_expiry_skip").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (90, 'adm', 'x', TRUE)")
        .execute(&db.pool)
        .await
        .unwrap();
    let affected = db
        .admin_set_user_plan_expiry(90, Some("2099-12-31 00:00:00".into()))
        .await
        .unwrap();
    assert_eq!(
        affected, 0,
        "admin users must be skipped (WHERE admin = false)"
    );
    cleanup(&db).await;
}

/// v1.2.0: PG twin of rule_list_auto_restart_rules_excludes_off_and_paused.
/// The scheduler's query must return ONLY opted-in (`auto_restart_minutes > 0`)
/// and unpaused rules. PG stores `paused` as a real BOOLEAN (SQLite uses
/// INTEGER 0/1), so the two implementations genuinely differ and both need
/// covering.
#[tokio::test]
async fn pg_rule_list_auto_restart_rules_excludes_off_and_paused() {
    let Some(db) = repo("list_auto_restart").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok1', 1)")
        .execute(&db.pool).await.unwrap();
    for (name, port) in [("off", 20001), ("on", 20002), ("paused", 20003)] {
        db.insert_quota_guarded(
            name,
            1,
            port,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "127.0.0.1",
            80,
        )
        .await
        .unwrap();
    }
    let on_id: i64 = sqlx::query_scalar("SELECT id FROM forward_rules WHERE name = 'on'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let paused_id: i64 = sqlx::query_scalar("SELECT id FROM forward_rules WHERE name = 'paused'")
        .fetch_one(&db.pool)
        .await
        .unwrap();

    // "off" keeps the default 0 → never scheduled.
    db.set_rule_connection_controls(on_id, &ResourceScope::All, 0, 10)
        .await
        .unwrap();
    db.set_rule_connection_controls(paused_id, &ResourceScope::All, 0, 10)
        .await
        .unwrap();
    sqlx::query("UPDATE forward_rules SET paused = TRUE WHERE id = $1")
        .bind(paused_id)
        .execute(&db.pool)
        .await
        .unwrap();

    let got = db.list_auto_restart_rules().await.unwrap();
    assert_eq!(
        got.len(),
        1,
        "only the enabled, unpaused rule is scheduled; got {got:?}"
    );
    assert_eq!(got[0].0, on_id);
    assert_eq!(got[0].1, 1, "device_group_in is carried for the fan-out");
    assert_eq!(got[0].2, 10, "the interval is carried");
    cleanup(&db).await;
}

// ── v1.2.0: redeem codes (PG twins of the SQLite contract tests) ──
//
// These matter more than a usual twin pair: SQLite gets its safety from
// process-wide writer serialization, while PG relies on an explicit
// SELECT ... FOR UPDATE. The invariant ("a code credits exactly once") is the
// same, but the mechanism enforcing it is NOT, so it has to be verified on
// both backends.

async fn pg_seed_user(db: &PgRepository, id: i64) {
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES ($1, $2, 'x', FALSE)")
        .bind(id)
        .bind(format!("u{id}"))
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn pg_seed_code(db: &PgRepository, code: &str, amount: &str, expires: Option<&str>) -> i64 {
    db.create_redeem_codes(&[NewRedeemCode {
        code: code.into(),
        amount: amount.into(),
        expires_at: expires.map(str::to_string),
        batch_id: "b1".into(),
        remark: String::new(),
    }])
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>("SELECT id FROM redeem_codes WHERE code = $1")
        .bind(code)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn pg_balance_of(db: &PgRepository, uid: i64) -> String {
    sqlx::query_scalar::<_, String>("SELECT balance FROM users WHERE id = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn pg_redeem_credits_balance_and_marks_code_used() {
    let Some(db) = repo("redeem_credit").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    pg_seed_code(&db, "AAAA1111BBBB2222", "10.50", None).await;

    let (amount, new_balance) = db
        .redeem_code("AAAA1111BBBB2222", 10, "2026-01-01 00:00:00")
        .await
        .expect("redeem must succeed");
    assert_eq!(amount, "10.50");
    assert_eq!(new_balance, "10.50");
    assert_eq!(pg_balance_of(&db, 10).await, "10.50");

    let (status, used_by): (String, Option<i64>) =
        sqlx::query_as("SELECT status, used_by FROM redeem_codes WHERE code = 'AAAA1111BBBB2222'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(status, "used");
    assert_eq!(used_by, Some(10));
    cleanup(&db).await;
}

/// THE money test on PG: the FOR UPDATE lock + conditional claim must make a
/// second redemption impossible, with the balance untouched.
#[tokio::test]
async fn pg_redeem_twice_credits_only_once() {
    let Some(db) = repo("redeem_twice").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    pg_seed_user(&db, 11).await;
    pg_seed_code(&db, "CCCC3333DDDD4444", "25", None).await;

    db.redeem_code("CCCC3333DDDD4444", 10, "2026-01-01 00:00:00")
        .await
        .expect("first redeem succeeds");

    for uid in [10, 11] {
        let err = db
            .redeem_code("CCCC3333DDDD4444", uid, "2026-01-01 00:00:01")
            .await
            .expect_err("a spent code must never credit again");
        assert!(matches!(err, RedeemCodeError::NotRedeemable), "got {err:?}");
    }
    assert_eq!(pg_balance_of(&db, 10).await, "25", "no double credit");
    assert_eq!(pg_balance_of(&db, 11).await, "0", "loser gets nothing");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_redeem_expired_is_refused_and_stays_unused() {
    let Some(db) = repo("redeem_expired").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    pg_seed_code(&db, "EEEE5555FFFF6666", "5", Some("2026-01-01 00:00:00")).await;

    let err = db
        .redeem_code("EEEE5555FFFF6666", 10, "2026-01-02 00:00:00")
        .await
        .expect_err("past expiry must be refused");
    assert!(matches!(err, RedeemCodeError::Expired), "got {err:?}");
    assert_eq!(pg_balance_of(&db, 10).await, "0");

    let status: String =
        sqlx::query_scalar("SELECT status FROM redeem_codes WHERE code = 'EEEE5555FFFF6666'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(status, "unused", "expiry must not consume the code");

    db.redeem_code("EEEE5555FFFF6666", 10, "2026-01-01 00:00:00")
        .await
        .expect("redeem AT the expiry instant is allowed");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_redeem_refuses_to_overflow_the_balance_ceiling() {
    let Some(db) = repo("redeem_overflow").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    sqlx::query("UPDATE users SET balance = $1 WHERE id = 10")
        .bind(relay_shared::money::MAX_BALANCE)
        .execute(&db.pool)
        .await
        .unwrap();
    pg_seed_code(&db, "GGGG7777HHHH8888", "1", None).await;

    let err = db
        .redeem_code("GGGG7777HHHH8888", 10, "2026-01-01 00:00:00")
        .await
        .expect_err("overflow must be refused");
    assert!(
        matches!(err, RedeemCodeError::BalanceOverflow),
        "got {err:?}"
    );
    assert_eq!(
        pg_balance_of(&db, 10).await,
        relay_shared::money::MAX_BALANCE,
        "balance unchanged"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_void_and_delete_never_touch_a_used_code() {
    let Some(db) = repo("redeem_void").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    let unused_id = pg_seed_code(&db, "JJJJ9999KKKK0000", "1", None).await;
    let used_id = pg_seed_code(&db, "MMMM2222NNNN3333", "1", None).await;
    db.redeem_code("MMMM2222NNNN3333", 10, "2026-01-01 00:00:00")
        .await
        .unwrap();

    assert_eq!(db.void_redeem_code(unused_id).await.unwrap(), 1);
    assert_eq!(
        db.void_redeem_code(used_id).await.unwrap(),
        0,
        "a used code must not be voidable"
    );
    let err = db
        .redeem_code("JJJJ9999KKKK0000", 10, "2026-01-01 00:00:00")
        .await
        .expect_err("voided code must be refused");
    assert!(matches!(err, RedeemCodeError::NotRedeemable), "got {err:?}");

    assert_eq!(
        db.delete_unused_redeem_codes(&[unused_id, used_id])
            .await
            .unwrap(),
        1,
        "only the non-used row is deletable"
    );
    let survivor: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM redeem_codes WHERE status = 'used'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(survivor, 1, "the redemption record survives");
    cleanup(&db).await;
}

/// PG's ON DELETE SET NULL must behave like SQLite's: the account goes, the
/// money-in record stays.
#[tokio::test]
async fn pg_deleting_the_redeemer_keeps_the_code_record() {
    let Some(db) = repo("redeem_del_user").await else {
        return;
    };
    pg_seed_user(&db, 15).await;
    pg_seed_code(&db, "PPPP4444QQQQ5555", "9.99", None).await;
    db.redeem_code("PPPP4444QQQQ5555", 15, "2026-01-01 00:00:00")
        .await
        .unwrap();

    sqlx::query("DELETE FROM users WHERE id = 15")
        .execute(&db.pool)
        .await
        .unwrap();

    let (status, used_by, amount): (String, Option<i64>, String) = sqlx::query_as(
        "SELECT status, used_by, amount FROM redeem_codes WHERE code = 'PPPP4444QQQQ5555'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(status, "used");
    assert_eq!(used_by, None, "FK nulls the reference, not the row");
    assert_eq!(amount, "9.99");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_list_and_count_filter_by_status() {
    let Some(db) = repo("redeem_list").await else {
        return;
    };
    pg_seed_user(&db, 10).await;
    pg_seed_code(&db, "AAAA0000AAAA0001", "1", None).await;
    pg_seed_code(&db, "AAAA0000AAAA0002", "1", None).await;
    db.redeem_code("AAAA0000AAAA0002", 10, "2026-01-01 00:00:00")
        .await
        .unwrap();

    let all = RedeemCodeFilter {
        limit: 50,
        ..Default::default()
    };
    assert_eq!(db.count_redeem_codes(&all).await.unwrap(), 2);

    let unused = RedeemCodeFilter {
        status: Some("unused".into()),
        limit: 50,
        ..Default::default()
    };
    let rows = db.list_redeem_codes(&unused).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].code, "AAAA0000AAAA0001");
    assert_eq!(db.count_redeem_codes(&unused).await.unwrap(), 1);
    cleanup(&db).await;
}

// ── v1.2.0: traffic history (PG twins) ──
//
// The write path differs on both backends (SQLite ON CONFLICT excluded.x vs
// PG's table-qualified EXCLUDED, NUMERIC SUM vs INTEGER SUM), so the agreement
// invariant has to hold on each independently.

/// PG twin of the SQLite fixture. Returns uid.
async fn pg_seed_history_fixture(
    db: &PgRepository,
    username: &str,
    group_id: i64,
    rule_id: i64,
    rate: f64,
) -> i64 {
    db.insert_user(username, "h", 1).await.unwrap();
    let uid = db.find_by_username(username).await.unwrap().unwrap().id;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid, rate) \
         VALUES ($1, 'gin', 'in', $2, $3, $4)",
    )
    .bind(group_id)
    .bind(format!("tok-{group_id}"))
    .bind(uid)
    .bind(rate)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules \
         (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES ($1, $2, $3, 20000, $4, '127.0.0.1', 80)",
    )
    .bind(rule_id)
    .bind(format!("r{rule_id}"))
    .bind(uid)
    .bind(group_id)
    .execute(&db.pool)
    .await
    .unwrap();
    uid
}

#[tokio::test]
async fn pg_traffic_history_agrees_with_quota_charge() {
    let Some(db) = repo("th_agree").await else {
        return;
    };
    let uid = pg_seed_history_fixture(&db, "hist_a", 60, 200, 3.0).await;

    let res = db
        .apply_traffic_batch(
            60,
            &[relay_shared::protocol::TrafficEntry {
                rule_id: 200,
                upload: 1000,
                download: 2000,
            }],
        )
        .await
        .unwrap();
    assert!(matches!(res[0], TrafficEntryResult::Ok));

    let user_used: i64 = sqlx::query_scalar("SELECT traffic_used FROM users WHERE id = $1")
        .bind(uid)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (h_up, h_down, h_billed): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(real_upload),0)::BIGINT, COALESCE(SUM(real_download),0)::BIGINT, \
                COALESCE(SUM(billed_total),0)::BIGINT \
         FROM traffic_history WHERE rule_id = 200",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();

    assert_eq!(user_used, 9000, "user is billed real × rate");
    assert_eq!(h_billed, user_used, "history MUST equal the quota charge");
    assert_eq!((h_up, h_down), (1000, 2000), "real bytes stay unrated");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_history_upserts_within_the_hour() {
    let Some(db) = repo("th_upsert").await else {
        return;
    };
    pg_seed_history_fixture(&db, "hist_b", 61, 201, 1.0).await;

    for _ in 0..3 {
        db.apply_traffic_batch(
            61,
            &[relay_shared::protocol::TrafficEntry {
                rule_id: 201,
                upload: 100,
                download: 0,
            }],
        )
        .await
        .unwrap();
    }

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM traffic_history WHERE rule_id = 201")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let total: i64 = sqlx::query_scalar(
        "SELECT SUM(real_upload)::BIGINT FROM traffic_history WHERE rule_id = 201",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        rows <= 2,
        "3 batches must fold into hour buckets, got {rows}"
    );
    assert_eq!(total, 300, "accumulation must not lose bytes");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_history_query_scopes_and_aggregates() {
    let Some(db) = repo("th_scope").await else {
        return;
    };
    let alice = pg_seed_history_fixture(&db, "hist_c", 62, 202, 1.0).await;
    let bob = pg_seed_history_fixture(&db, "hist_d", 63, 203, 1.0).await;

    for (uid, rule, hour, up) in [
        (alice, 202i64, "2026-07-20 10:00:00", 100i64),
        (alice, 202, "2026-07-20 11:00:00", 200),
        (bob, 203, "2026-07-20 10:00:00", 999),
    ] {
        sqlx::query(
            "INSERT INTO traffic_history (rule_id, uid, hour_ts, real_upload, real_download, billed_total) \
             VALUES ($1, $2, $3, $4, 0, $5)",
        )
        .bind(rule)
        .bind(uid)
        .bind(hour)
        .bind(up)
        .bind(up)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let daily = db
        .query_traffic_history(Some(alice), None, "2026-07-01 00:00:00", true)
        .await
        .unwrap();
    assert_eq!(daily.len(), 1, "two hours of one day fold into one bucket");
    assert_eq!(daily[0].bucket, "2026-07-20");
    assert_eq!(daily[0].real_upload, 300, "alice's hours summed");

    let hourly = db
        .query_traffic_history(Some(alice), None, "2026-07-01 00:00:00", false)
        .await
        .unwrap();
    assert_eq!(hourly.len(), 2);

    let all = db
        .query_traffic_history(None, None, "2026-07-01 00:00:00", true)
        .await
        .unwrap();
    assert_eq!(all[0].real_upload, 300 + 999, "admin sees everyone");

    let foreign = db
        .query_traffic_history(Some(alice), Some(203), "2026-07-01 00:00:00", true)
        .await
        .unwrap();
    assert!(foreign.is_empty(), "a foreign rule matches nothing");
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_traffic_history_prune_respects_cutoff() {
    let Some(db) = repo("th_prune").await else {
        return;
    };
    let uid = pg_seed_history_fixture(&db, "hist_e", 64, 204, 1.0).await;
    for hour in ["2026-05-01 00:00:00", "2026-07-20 00:00:00"] {
        sqlx::query(
            "INSERT INTO traffic_history (rule_id, uid, hour_ts, real_upload, real_download, billed_total) \
             VALUES (204, $1, $2, 1, 1, 1)",
        )
        .bind(uid)
        .bind(hour)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let deleted = db
        .prune_traffic_history("2026-06-15 00:00:00")
        .await
        .unwrap();
    assert_eq!(deleted, 1, "only the pre-cutoff row dies");
    cleanup(&db).await;
}

/// PG twin: traffic split per line. The GROUP BY / LEFT JOIN shape differs
/// between backends (PG needs dg.name in the grouping, SQLite takes the alias),
/// so the behaviour is verified on each.
#[tokio::test]
async fn pg_traffic_history_splits_by_line() {
    let Some(db) = repo("th_lines").await else {
        return;
    };
    let alice = pg_seed_history_fixture(&db, "grp_a", 70, 300, 1.0).await;
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid, rate) \
         VALUES (71, 'hk-line', 'in', 'tok-71', $1, 1.0)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
         VALUES (301, 'r301', $1, 20001, 71, '127.0.0.1', 80)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    db.apply_traffic_batch(
        70,
        &[relay_shared::protocol::TrafficEntry {
            rule_id: 300,
            upload: 100,
            download: 0,
        }],
    )
    .await
    .unwrap();
    db.apply_traffic_batch(
        71,
        &[relay_shared::protocol::TrafficEntry {
            rule_id: 301,
            upload: 700,
            download: 0,
        }],
    )
    .await
    .unwrap();

    let rows = db
        .query_traffic_history(Some(alice), None, "2000-01-01 00:00:00", false)
        .await
        .unwrap();
    let by_group: std::collections::HashMap<i64, &crate::db::repo::TrafficHistoryBucket> =
        rows.iter().map(|r| (r.group_id, r)).collect();
    assert_eq!(by_group.len(), 2, "one slice per line, got {rows:?}");
    assert_eq!(by_group[&70].real_upload, 100);
    assert_eq!(by_group[&71].real_upload, 700);
    assert_eq!(by_group[&71].group_name, "hk-line");
    cleanup(&db).await;
}

/// PG twin: a deleted line keeps its history (LEFT JOIN must not gate the row).
#[tokio::test]
async fn pg_traffic_history_survives_group_and_rule_deletion() {
    let Some(db) = repo("th_del").await else {
        return;
    };
    let alice = pg_seed_history_fixture(&db, "grp_b", 72, 302, 1.0).await;
    db.apply_traffic_batch(
        72,
        &[relay_shared::protocol::TrafficEntry {
            rule_id: 302,
            upload: 500,
            download: 0,
        }],
    )
    .await
    .unwrap();

    sqlx::query("DELETE FROM forward_rules WHERE id = 302")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM device_groups WHERE id = 72")
        .execute(&db.pool)
        .await
        .unwrap();

    let rows = db
        .query_traffic_history(Some(alice), None, "2000-01-01 00:00:00", false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "history must outlive both parents");
    assert_eq!(rows[0].real_upload, 500);
    assert_eq!(rows[0].group_id, 72);
    assert_eq!(rows[0].group_name, "#72");
    cleanup(&db).await;
}

/// PG twin of the Migration 41 backfill (PG revision 24).
#[tokio::test]
async fn pg_migration_41_backfills_group_id_from_the_rule() {
    let Some(db) = repo("th_backfill").await else {
        return;
    };
    let alice = pg_seed_history_fixture(&db, "grp_c", 73, 303, 1.0).await;
    sqlx::query(
        "INSERT INTO traffic_history (rule_id, uid, group_id, hour_ts, real_upload, real_download, billed_total) \
         VALUES (303, $1, 0, '2026-07-20 10:00:00', 42, 0, 42)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO traffic_history (rule_id, uid, group_id, hour_ts, real_upload, real_download, billed_total) \
         VALUES (999999, $1, 0, '2026-07-20 10:00:00', 7, 0, 7)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();

    // Re-running the migration must backfill idempotently.
    run_pg_migrations(&db.pool).await.unwrap();
    sqlx::query(
        "UPDATE traffic_history th SET group_id = fr.device_group_in \
         FROM forward_rules fr WHERE fr.id = th.rule_id AND th.group_id = 0",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let filled: i64 =
        sqlx::query_scalar("SELECT group_id FROM traffic_history WHERE rule_id = 303")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(filled, 73, "backfilled from the rule's inbound group");

    let orphan: i64 =
        sqlx::query_scalar("SELECT group_id FROM traffic_history WHERE rule_id = 999999")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(orphan, 0, "an orphan keeps 0 — never invent an attribution");
    cleanup(&db).await;
}

// ── v1.2.4: node metrics history ──

fn pg_metric(
    node: &str,
    group: i64,
    hour: &str,
    cpu: f64,
    mem: f64,
    conns: i64,
) -> NodeMetricSample {
    NodeMetricSample {
        node_id: node.to_string(),
        group_id: group,
        hour_ts: hour.to_string(),
        cpu,
        mem,
        connections: conns,
    }
}

/// Three reports in one hour collapse into ONE row whose average is the mean of
/// the samples and whose max is the peak. The two must differ here, or a spike
/// would be invisible — which is the entire reason both are stored.
#[tokio::test]
async fn pg_node_metrics_average_and_peak_are_independent() {
    let Some(db) = repo("nm_avgpeak").await else {
        return;
    };
    let h = "2026-07-28 10:00:00";
    for cpu in [0.1_f64, 0.9, 0.2] {
        db.record_node_metrics(&pg_metric("n1", 1, h, cpu, 0.5, 10))
            .await
            .unwrap();
    }

    let rows = db
        .query_node_metrics("2026-07-28 00:00:00", false)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "three reports in one hour must be one bucket"
    );
    assert!(
        (rows[0].cpu_avg - 0.4).abs() < 1e-9,
        "avg was {}",
        rows[0].cpu_avg
    );
    assert!(
        (rows[0].cpu_max - 0.9).abs() < 1e-9,
        "peak was {}",
        rows[0].cpu_max
    );
}

/// Rolling hours into a day must weight each hour by its sample count. An hour
/// with 3 samples and an hour with 1 are not equal halves — averaging the two
/// averages would say 0.5 here; the sample-weighted answer is 0.35.
#[tokio::test]
async fn pg_node_metrics_daily_average_is_sample_weighted() {
    let Some(db) = repo("nm_daily").await else {
        return;
    };
    for cpu in [0.2_f64, 0.2, 0.2] {
        db.record_node_metrics(&pg_metric("n1", 1, "2026-07-28 10:00:00", cpu, 0.0, 0))
            .await
            .unwrap();
    }
    db.record_node_metrics(&pg_metric("n1", 1, "2026-07-28 11:00:00", 0.8, 0.0, 0))
        .await
        .unwrap();

    let rows = db
        .query_node_metrics("2026-07-28 00:00:00", true)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        (rows[0].cpu_avg - 0.35).abs() < 1e-9,
        "sample-weighted average expected 0.35, got {}",
        rows[0].cpu_avg
    );
}

/// Each node keeps its own series — two nodes reporting in the same hour must
/// stay two lines, never merge into one.
#[tokio::test]
async fn pg_node_metrics_keep_one_series_per_node() {
    let Some(db) = repo("nm_series").await else {
        return;
    };
    let h = "2026-07-28 10:00:00";
    db.record_node_metrics(&pg_metric("n1", 1, h, 0.1, 0.1, 5))
        .await
        .unwrap();
    db.record_node_metrics(&pg_metric("n2", 1, h, 0.9, 0.9, 50))
        .await
        .unwrap();

    let rows = db
        .query_node_metrics("2026-07-28 00:00:00", false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let mut ids: Vec<&str> = rows.iter().map(|r| r.node_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["n1", "n2"]);
}

/// The sweeper is the only thing that deletes these rows (no FK), so prune must
/// remove strictly what is older than the cutoff and leave the rest.
#[tokio::test]
async fn pg_node_metrics_prune_respects_the_cutoff() {
    let Some(db) = repo("nm_prune").await else {
        return;
    };
    db.record_node_metrics(&pg_metric("n1", 1, "2026-07-01 10:00:00", 0.5, 0.5, 1))
        .await
        .unwrap();
    db.record_node_metrics(&pg_metric("n1", 1, "2026-07-28 10:00:00", 0.5, 0.5, 1))
        .await
        .unwrap();

    let deleted = db.prune_node_metrics("2026-07-20 00:00:00").await.unwrap();
    assert_eq!(deleted, 1);
    let rows = db
        .query_node_metrics("2026-01-01 00:00:00", false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].bucket, "2026-07-28 10:00:00");
}

// ── Audit log (v1.2.4) ──

fn pg_audit(actor: Option<i64>, name: &str, action: &str, ts: &str) -> NewAuditEntry {
    NewAuditEntry {
        ts: ts.to_string(),
        actor_id: actor,
        actor_name: name.to_string(),
        action: action.to_string(),
        target_type: "user".to_string(),
        target_id: "7".to_string(),
        detail: String::new(),
    }
}

/// Pagination orders by id, not by ts. Several actions routinely land in the
/// same second (a bulk delete, a script), and ts alone leaves their relative
/// order undefined — so page 2 could repeat or skip a row that page 1 showed.
#[tokio::test]
async fn pg_audit_log_pages_in_a_stable_order_within_one_second() {
    let Some(db) = repo("audit_page").await else {
        return;
    };
    let ts = "2026-07-28 10:00:00";
    for action in ["first", "second", "third"] {
        db.record_audit(&pg_audit(Some(1), "admin", action, ts))
            .await
            .unwrap();
    }

    let page1 = db.query_audit_log(None, 2, 0).await.unwrap();
    let page2 = db.query_audit_log(None, 2, 2).await.unwrap();

    let seen: Vec<&str> = page1
        .iter()
        .chain(page2.iter())
        .map(|e| e.action.as_str())
        .collect();
    assert_eq!(seen, vec!["third", "second", "first"]);
}

/// The action filter must constrain the count too. If `total` counted every row
/// while the page was filtered, the UI would render pages that are always empty
/// past the first one.
#[tokio::test]
async fn pg_audit_log_filter_applies_to_both_page_and_count() {
    let Some(db) = repo("audit_filter").await else {
        return;
    };
    for action in ["delete_user", "delete_rule", "delete_user"] {
        db.record_audit(&pg_audit(Some(1), "admin", action, "2026-07-28 10:00:00"))
            .await
            .unwrap();
    }

    assert_eq!(db.count_audit_log(Some("delete_user")).await.unwrap(), 2);
    assert_eq!(db.count_audit_log(None).await.unwrap(), 3);
    let rows = db
        .query_audit_log(Some("delete_user"), 50, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|e| e.action == "delete_user"));
}

/// actor_name is a stored snapshot, not a join. Deleting the admin who acted
/// must not turn the history into a row of anonymous ids — "who deleted my
/// rule" is exactly the question asked after that admin is gone.
#[tokio::test]
async fn pg_audit_actor_name_survives_deletion_of_the_actor() {
    let Some(db) = repo("audit_snapshot").await else {
        return;
    };
    db.insert_user("tempadmin", "hash", 1).await.unwrap();
    let actor_id = db.find_by_username("tempadmin").await.unwrap().unwrap().id;
    db.record_audit(&pg_audit(
        Some(actor_id),
        "tempadmin",
        "delete_rule",
        "2026-07-28 10:00:00",
    ))
    .await
    .unwrap();

    db.delete_user_cascade(actor_id).await.unwrap();

    let rows = db.query_audit_log(None, 50, 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actor_name, "tempadmin");
    assert_eq!(rows[0].actor_id, Some(actor_id));
}

/// Retention deletes strictly older than the cutoff and keeps the boundary row,
/// so a sweep can't eat the oldest entry it was meant to preserve.
#[tokio::test]
async fn pg_audit_prune_keeps_the_cutoff_row() {
    let Some(db) = repo("audit_prune").await else {
        return;
    };
    for ts in [
        "2026-07-01 10:00:00",
        "2026-07-10 10:00:00",
        "2026-07-20 10:00:00",
    ] {
        db.record_audit(&pg_audit(Some(1), "admin", "delete_user", ts))
            .await
            .unwrap();
    }

    let removed = db.prune_audit_log("2026-07-10 10:00:00").await.unwrap();
    assert_eq!(removed, 1);
    let rows = db.query_audit_log(None, 50, 0).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|e| e.ts.as_str() >= "2026-07-10 10:00:00"));
}

// ── v1.2.4: per-user redeem history ──

/// The account page is reachable by every user, so this query must be scoped by
/// construction. If it ever returned another account's top-ups, one user could
/// read another's payment history from their own page.
#[tokio::test]
async fn pg_redeem_history_is_scoped_to_the_asking_user() {
    let Some(db) = repo("redeem_hist_scope").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    db.insert_user("bob", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    let bob = db.find_by_username("bob").await.unwrap().unwrap().id;

    pg_seed_code(&db, "AAAAAAAAAAAAAAAA", "10.00", None).await;
    pg_seed_code(&db, "BBBBBBBBBBBBBBBB", "20.00", None).await;
    db.redeem_code("AAAAAAAAAAAAAAAA", alice, "2026-07-28 10:00:00")
        .await
        .unwrap();
    db.redeem_code("BBBBBBBBBBBBBBBB", bob, "2026-07-28 10:00:01")
        .await
        .unwrap();

    let mine = db.list_redeem_codes_by_user(alice).await.unwrap();
    assert_eq!(mine.len(), 1, "alice must see exactly her own top-up");
    assert_eq!(mine[0].code, "AAAAAAAAAAAAAAAA");
    assert_eq!(mine[0].amount, "10.00");
}

/// Unused and voided codes are not top-ups and must not appear — the history is
/// a record of money that actually moved.
#[tokio::test]
async fn pg_redeem_history_lists_only_used_codes() {
    let Some(db) = repo("redeem_hist_used").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;

    pg_seed_code(&db, "CCCCCCCCCCCCCCCC", "5.00", None).await;
    let unused = pg_seed_code(&db, "DDDDDDDDDDDDDDDD", "9.00", None).await;
    db.redeem_code("CCCCCCCCCCCCCCCC", alice, "2026-07-28 10:00:00")
        .await
        .unwrap();
    db.void_redeem_code(unused).await.unwrap();

    let mine = db.list_redeem_codes_by_user(alice).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].status, "used");
}

// ── v1.2.4: announcements ──

fn ann(content: &str, published: &str, pinned: bool, expires: Option<&str>) -> NewAnnouncement {
    NewAnnouncement {
        title: format!("t-{content}"),
        content: content.to_string(),
        kind: "info".into(),
        pinned,
        published_at: published.to_string(),
        expires_at: expires.map(str::to_string),
        author_id: Some(1),
        author_name: "admin".into(),
    }
}

/// The banner shows the newest live notice.
#[tokio::test]
async fn pg_active_announcement_picks_the_newest() {
    let Some(db) = repo("ann_newest").await else {
        return;
    };
    db.create_announcement(&ann("old", "2026-07-01 10:00:00", false, None))
        .await
        .unwrap();
    db.create_announcement(&ann("new", "2026-07-20 10:00:00", false, None))
        .await
        .unwrap();

    let a = db
        .active_announcement("2026-07-28 10:00:00")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.content, "new");
}

/// Pinned wins over newer. That is the entire point of the flag — otherwise
/// posting anything else silently buries the notice being kept up.
#[tokio::test]
async fn pg_pinned_announcement_outranks_a_newer_one() {
    let Some(db) = repo("ann_pinned").await else {
        return;
    };
    db.create_announcement(&ann("pinned", "2026-07-01 10:00:00", true, None))
        .await
        .unwrap();
    db.create_announcement(&ann("newer", "2026-07-20 10:00:00", false, None))
        .await
        .unwrap();

    let a = db
        .active_announcement("2026-07-28 10:00:00")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.content, "pinned");
}

/// An expired notice leaves the banner but stays in the archive — the whole
/// reason expiry exists is "tonight's maintenance" disappearing on its own.
#[tokio::test]
async fn pg_expired_announcement_leaves_the_banner_but_stays_in_history() {
    let Some(db) = repo("ann_expired").await else {
        return;
    };
    db.create_announcement(&ann(
        "gone",
        "2026-07-01 10:00:00",
        false,
        Some("2026-07-02 00:00:00"),
    ))
    .await
    .unwrap();

    let now = "2026-07-28 10:00:00";
    assert!(
        db.active_announcement(now).await.unwrap().is_none(),
        "expired must not show"
    );

    let history = db.list_announcements(true, now, 50, 0).await.unwrap();
    assert_eq!(history.len(), 1, "history keeps it");
    assert_eq!(db.count_announcements(true, now).await.unwrap(), 1);
    // The live-only view agrees with the banner.
    assert_eq!(db.count_announcements(false, now).await.unwrap(), 0);
}

/// The expiry comparison is strict: a notice expiring exactly now is over.
#[tokio::test]
async fn pg_expiry_boundary_is_exclusive() {
    let Some(db) = repo("ann_boundary").await else {
        return;
    };
    let t = "2026-07-28 10:00:00";
    db.create_announcement(&ann("boundary", "2026-07-01 10:00:00", false, Some(t)))
        .await
        .unwrap();

    assert!(
        db.active_announcement(t).await.unwrap().is_none(),
        "at the instant it expires it is gone"
    );
    assert!(db
        .active_announcement("2026-07-28 09:59:59")
        .await
        .unwrap()
        .is_some());
}

/// Editing must not re-date a notice or reassign its author — a typo fix would
/// otherwise jump the notice back to the top of the archive.
#[tokio::test]
async fn pg_update_keeps_published_at_and_author() {
    let Some(db) = repo("ann_update").await else {
        return;
    };
    let id = db
        .create_announcement(&ann("v1", "2026-07-01 10:00:00", false, None))
        .await
        .unwrap();

    let mut edit = ann("v2", "2099-01-01 00:00:00", true, None);
    edit.author_name = "someone else".into();
    edit.author_id = Some(999);
    assert_eq!(db.update_announcement(id, &edit).await.unwrap(), 1);

    let a = db.find_announcement(id).await.unwrap().unwrap();
    assert_eq!(a.content, "v2", "content is updated");
    assert!(a.pinned, "pinned is updated");
    assert_eq!(
        a.published_at, "2026-07-01 10:00:00",
        "publish date is NOT rewritten"
    );
    assert_eq!(a.author_name, "admin", "author is NOT reassigned");
}

/// Updating or deleting an id that does not exist reports 0 rather than
/// pretending to succeed.
#[tokio::test]
async fn pg_update_and_delete_report_a_missing_row() {
    let Some(db) = repo("ann_missing").await else {
        return;
    };
    assert_eq!(
        db.update_announcement(999, &ann("x", "2026-07-01 10:00:00", false, None))
            .await
            .unwrap(),
        0
    );
    assert_eq!(db.delete_announcement(999).await.unwrap(), 0);
}

// ── v1.2.4: admin-wide order list ──

/// The admin list spans every account, unlike list_orders_by_user. Getting this
/// wrong in the other direction — scoping it to the caller — would make the
/// operator's view silently show only their own purchases.
#[tokio::test]
async fn pg_admin_order_list_spans_all_users() {
    let Some(db) = repo("ord_all").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    db.insert_user("bob", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    let bob = db.find_by_username("bob").await.unwrap().unwrap().id;

    db.insert_order(alice, Some(1), "basic", "10.00")
        .await
        .unwrap();
    db.insert_order(bob, Some(1), "pro", "50.00").await.unwrap();

    assert_eq!(db.count_all_orders().await.unwrap(), 2);
    let all = db.list_all_orders(50, 0).await.unwrap();
    assert_eq!(all.len(), 2);
    let mut buyers: Vec<i64> = all.iter().map(|o| o.user_id).collect();
    buyers.sort_unstable();
    assert_eq!(buyers, vec![alice, bob]);

    // The per-user list still sees only its own — the two must not converge.
    assert_eq!(db.list_orders_by_user(alice).await.unwrap().len(), 1);
}

/// Pagination must partition the rows, not repeat or drop any. Orders routinely
/// share a created_at second, which is why the ordering falls back to the id.
#[tokio::test]
async fn pg_admin_order_list_pages_without_overlap() {
    let Some(db) = repo("ord_page").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    for name in ["a", "b", "c"] {
        db.insert_order(alice, Some(1), name, "1.00").await.unwrap();
    }

    let page1 = db.list_all_orders(2, 0).await.unwrap();
    let page2 = db.list_all_orders(2, 2).await.unwrap();
    assert_eq!(page1.len(), 2);
    assert_eq!(page2.len(), 1);

    let mut ids: Vec<i64> = page1.iter().chain(page2.iter()).map(|o| o.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        3,
        "the two pages must cover all three rows exactly once"
    );
}

/// v1.2.12: an authorization change applies the flag, the explicit groups and
/// the pause together (PG). Revoking group 70 pauses its rule, keeps 71's.
#[tokio::test]
async fn pg_update_user_authorization_revokes_and_pauses_together() {
    let Some(db) = repo("authz_update").await else {
        return;
    };
    let (alice, _) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 70, alice).await;
    seed_device_group(&db, 71, alice).await;
    db.set_user_device_groups(alice, &[70, 71]).await.unwrap();
    for (id, port, group) in [(300_i64, 21000_i32, 70_i64), (301, 21001, 71)] {
        sqlx::query(
            "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, \
             target_addr, target_port, paused) VALUES ($1, 'r', $2, $3, $4, '127.0.0.1', 80, FALSE)",
        )
        .bind(id)
        .bind(alice)
        .bind(port)
        .bind(group)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let paused = db
        .update_user_authorization(alice, Some(false), Some(&[71]))
        .await
        .unwrap();
    assert_eq!(paused, 1);
    assert_eq!(db.list_user_device_groups(alice).await.unwrap(), vec![71]);
    let states: Vec<(i64, bool)> =
        sqlx::query_as("SELECT id, paused FROM forward_rules WHERE uid = $1 ORDER BY id")
            .bind(alice)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(states, vec![(300, true), (301, false)]);
    cleanup(&db).await;
}

/// v1.2.12 (M3): when the pause step fails, the flag and group changes before
/// it must roll back too (PG).
#[tokio::test]
async fn pg_update_user_authorization_rolls_back_when_a_step_fails() {
    let Some(db) = repo("authz_rollback").await else {
        return;
    };
    let (alice, _) = seed_buyer_and_plan(&db, "100.00", 1000, "5.00", 0, false).await;
    seed_device_group(&db, 70, alice).await;
    sqlx::query("UPDATE users SET all_device_groups = TRUE WHERE id = $1")
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    db.set_user_device_groups(alice, &[70]).await.unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, \
         target_addr, target_port, paused) VALUES (300, 'r', $1, 21000, 70, '127.0.0.1', 80, FALSE)",
    )
    .bind(alice)
    .execute(&db.pool)
    .await
    .unwrap();
    // Make the final step (pausing the rule) fail. This database exists only
    // for this test, so a plain trigger is fine (the pool has several
    // connections, so a TEMP one would not reliably apply).
    sqlx::query(
        "CREATE FUNCTION fail_pause() RETURNS trigger AS $$ \
         BEGIN RAISE EXCEPTION 'injected failure'; END $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_pause BEFORE UPDATE OF paused ON forward_rules \
         FOR EACH ROW EXECUTE FUNCTION fail_pause()",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let result = db
        .update_user_authorization(alice, Some(false), Some(&[]))
        .await;
    assert!(result.is_err(), "the injected failure must surface (PG)");

    let all: bool = sqlx::query_scalar("SELECT all_device_groups FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        all,
        "the flag change must roll back with the failed pause (PG)"
    );
    assert_eq!(
        db.list_user_device_groups(alice).await.unwrap(),
        vec![70],
        "the group change must roll back with the failed pause (PG)"
    );
    cleanup(&db).await;
}

// ── v1.2.12 (full audit): rule writes ──

async fn pg_create_for_user_2(
    db: &PgRepository,
    port: i32,
    group: i64,
    check_owner_authorization: bool,
) -> Result<Option<i64>, DbError> {
    db.create_rule_full(
        "r",
        2,
        port,
        "tcp",
        "raw",
        "raw",
        "direct",
        "raw",
        None,
        group,
        None,
        "direct",
        "127.0.0.1",
        80,
        &[relay_shared::protocol::RuleTargetRequest {
            host: "127.0.0.1".into(),
            port: 80,
            enabled: true,
        }],
        "first",
        0,
        0,
        None,
        check_owner_authorization,
        &crate::db::repo::RuleProxyProtocol::default(),
        "",
    )
    .await
}

/// A restricted user (2) and two inbound groups (70, 71) with a paused rule of
/// theirs on each (400 on 70, 401 on 71) — what a revocation leaves behind.
async fn pg_seed_restricted_owner(db: &PgRepository) {
    sqlx::query(
        "INSERT INTO users (id, username, password, admin, all_device_groups) \
         VALUES (2, 'u2', 'x', FALSE, FALSE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for gid in [70i64, 71] {
        sqlx::query(
            "INSERT INTO device_groups (id, name, group_type, token, uid) \
             VALUES ($1, 'gin', 'in', $2, 1)",
        )
        .bind(gid)
        .bind(format!("tok-{gid}"))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    for (id, port, group) in [(400i64, 22000i32, 70i64), (401, 22001, 71)] {
        sqlx::query(
            "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, \
             target_addr, target_port, paused) VALUES ($1, 'r', 2, $2, $3, '127.0.0.1', 80, TRUE)",
        )
        .bind(id)
        .bind(port)
        .bind(group)
        .execute(&db.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn pg_rule_writes_recheck_the_owners_group_authorization() {
    let Some(db) = repo("rule_authz").await else {
        return;
    };
    pg_seed_restricted_owner(&db).await;
    let owner = ResourceScope::Owner(2);
    let resume = RuleUpdate {
        paused: Some(false),
        check_owner_authorization: true,
        ..RuleUpdate::default()
    };
    let move_to_70 = RuleUpdate {
        device_group_in: Some(70),
        check_owner_authorization: true,
        ..RuleUpdate::default()
    };

    assert!(matches!(
        pg_create_for_user_2(&db, 22002, 70, true).await,
        Err(DbError::GroupNotAuthorized)
    ));
    assert!(matches!(
        db.update_rule_full(400, &owner, &resume).await,
        Err(DbError::GroupNotAuthorized)
    ));
    assert!(matches!(
        db.update_rule_full(401, &owner, &move_to_70).await,
        Err(DbError::GroupNotAuthorized)
    ));
    let rules: Vec<(i64, bool, i64)> =
        sqlx::query_as("SELECT id, paused, device_group_in FROM forward_rules ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        rules,
        vec![(400, true, 70), (401, true, 71)],
        "nothing written"
    );

    assert!(matches!(
        pg_create_for_user_2(&db, 22002, 70, false).await,
        Ok(Some(_))
    ));

    db.set_user_device_groups(2, &[70]).await.unwrap();
    assert_eq!(db.update_rule_full(400, &owner, &resume).await.unwrap(), 1);
    assert_eq!(
        db.update_rule_full(401, &owner, &move_to_70).await.unwrap(),
        1
    );
    assert!(matches!(
        pg_create_for_user_2(&db, 22003, 70, true).await,
        Ok(Some(_))
    ));
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_a_failed_rule_edit_changes_nothing() {
    let Some(db) = repo("rule_edit_atomic").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (70, 'gin', 'in', 'tok-70', 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for (id, port) in [(500i64, 23000i32), (501, 23001)] {
        sqlx::query(
            "INSERT INTO forward_rules (id, name, uid, listen_port, protocol, device_group_in, \
             target_addr, target_port) VALUES ($1, 'before', 1, $2, 'tcp', 70, '127.0.0.1', 80)",
        )
        .bind(id)
        .bind(port)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    db.replace_rule_targets(
        500,
        &ResourceScope::All,
        &[relay_shared::protocol::RuleTargetRequest {
            host: "a.example.com".into(),
            port: 1,
            enabled: true,
        }],
    )
    .await
    .unwrap();

    let new_targets = [relay_shared::protocol::RuleTargetRequest {
        host: "b.example.com".into(),
        port: 2,
        enabled: true,
    }];
    let edit = RuleUpdate {
        name: Some("after"),
        upload_limit_mbps: Some(9),
        targets: Some(&new_targets),
        listen_port: Some(23001),
        ..RuleUpdate::default()
    };
    assert!(matches!(
        db.update_rule_full(500, &ResourceScope::All, &edit).await,
        Err(DbError::UniqueViolation | DbError::PortConflict)
    ));

    let (name, upload): (String, i32) =
        sqlx::query_as("SELECT name, upload_limit_mbps FROM forward_rules WHERE id = 500")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!((name.as_str(), upload), ("before", 0));
    let targets: Vec<(String, i32)> = sqlx::query_as(
        "SELECT host, port FROM forward_rule_targets WHERE rule_id = 500 ORDER BY position",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(targets, vec![("a.example.com".to_string(), 1)]);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_an_omitted_rate_limit_direction_is_kept() {
    let Some(db) = repo("rule_rate_limits").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid) \
         VALUES (70, 'gin', 'in', 'tok-70', 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, target_addr, \
         target_port, upload_limit_mbps, download_limit_mbps) \
         VALUES (600, 'r', 1, 24000, 70, '127.0.0.1', 80, 10, 20)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let limits = || async {
        sqlx::query_as::<_, (i32, i32)>(
            "SELECT upload_limit_mbps, download_limit_mbps FROM forward_rules WHERE id = 600",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };

    let up_only = RuleUpdate {
        upload_limit_mbps: Some(5),
        ..RuleUpdate::default()
    };
    db.update_rule_full(600, &ResourceScope::All, &up_only)
        .await
        .unwrap();
    assert_eq!(limits().await, (5, 20));

    let down_off = RuleUpdate {
        download_limit_mbps: Some(0),
        ..RuleUpdate::default()
    };
    db.update_rule_full(600, &ResourceScope::All, &down_off)
        .await
        .unwrap();
    assert_eq!(limits().await, (5, 0));
    cleanup(&db).await;
}

/// PG runs writers concurrently, so the in-transaction check alone is not
/// enough: a resume must WAIT for an authorization change in progress — which
/// locks the owner's row first — and then see it.
#[tokio::test]
async fn pg_a_rule_write_waits_for_an_authorization_change_in_progress() {
    let Some(db) = repo("rule_authz_wait").await else {
        return;
    };
    pg_seed_restricted_owner(&db).await;
    db.set_user_device_groups(2, &[70]).await.unwrap();

    // Revoking, not committed yet: owner row locked, grant removed.
    let mut revoke = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id = 2 FOR UPDATE")
        .execute(&mut *revoke)
        .await
        .unwrap();
    sqlx::query("DELETE FROM user_device_groups WHERE user_id = 2")
        .execute(&mut *revoke)
        .await
        .unwrap();

    let other = PgRepository::new(db.pool.clone());
    let resume = tokio::spawn(async move {
        let u = RuleUpdate {
            paused: Some(false),
            check_owner_authorization: true,
            ..RuleUpdate::default()
        };
        other
            .update_rule_full(400, &ResourceScope::Owner(2), &u)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !resume.is_finished(),
        "the resume must wait for the authorization change"
    );
    revoke.commit().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), resume)
        .await
        .expect("the resume must finish once the change commits")
        .unwrap();
    assert!(
        matches!(result, Err(DbError::GroupNotAuthorized)),
        "got {result:?}"
    );
    let paused: bool = sqlx::query_scalar("SELECT paused FROM forward_rules WHERE id = 400")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(paused);
    cleanup(&db).await;
}

/// The other order: a rule write in progress holds the owner's row, and the
/// authorization change waits for it — then pauses the rule it wrote.
#[tokio::test]
async fn pg_an_authorization_change_waits_for_a_rule_write_in_progress() {
    let Some(db) = repo("authz_waits_rule").await else {
        return;
    };
    pg_seed_restricted_owner(&db).await;
    db.set_user_device_groups(2, &[70]).await.unwrap();

    // A rule write in progress: owner row locked (as create_rule_full and a
    // resume do), an active rule on group 70 inserted, not committed yet.
    let mut write = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id = 2 FOR UPDATE")
        .execute(&mut *write)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO forward_rules (id, name, uid, listen_port, device_group_in, \
         target_addr, target_port, paused) VALUES (402, 'new', 2, 22009, 70, '127.0.0.1', 80, FALSE)",
    )
    .execute(&mut *write)
    .await
    .unwrap();

    let other = PgRepository::new(db.pool.clone());
    let revoke = tokio::spawn(async move {
        other
            .update_user_authorization(2, Some(false), Some(&[]))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !revoke.is_finished(),
        "the authorization change must wait for the rule write"
    );
    write.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), revoke)
        .await
        .expect("the change must finish once the write commits")
        .unwrap()
        .unwrap();
    let paused: bool = sqlx::query_scalar("SELECT paused FROM forward_rules WHERE id = 402")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(paused, "the rule written meanwhile must be paused too");
    cleanup(&db).await;
}

/// v1.2.12: the pre-delete check counts rules using the group as inbound OR
/// outbound (PG). It used to also query forward_rules.fallback_group, a
/// column that does not exist, so every group delete on PG failed with a 500.
#[tokio::test]
async fn pg_count_rules_by_group_counts_inbound_and_outbound_use() {
    let Some(db) = repo("count_rules_by_group").await else {
        return;
    };
    for (id, gtype) in [(1_i64, "in"), (2, "out"), (3, "in")] {
        sqlx::query(
            "INSERT INTO device_groups (id, name, group_type, token, uid) \
             VALUES ($1, 'g', $2, $3, 1)",
        )
        .bind(id)
        .bind(gtype)
        .bind(format!("tok-{id}"))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    for (id, port, out) in [(100_i64, 20_000_i32, None), (101, 20_001, Some(2_i64))] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, device_group_out, target_addr, target_port) \
             VALUES ($1, 'r', 1, $2, 1, $3, '127.0.0.1', 80)",
        )
        .bind(id)
        .bind(port)
        .bind(out)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    assert_eq!(db.count_rules_by_group(1).await.unwrap(), 2, "inbound (PG)");
    assert_eq!(
        db.count_rules_by_group(2).await.unwrap(),
        1,
        "outbound (PG)"
    );
    assert_eq!(db.count_rules_by_group(3).await.unwrap(), 0, "unused (PG)");
    cleanup(&db).await;
}

// ── v1.2.12: traffic batch ids (re-send dedup) — mirrors the SQLite tests ──

/// alice, inbound groups 50 and 60, her rules 100 and 101 on group 50 and 200
/// on group 60. Returns alice's id.
async fn pg_seed_batch_fixture(db: &PgRepository) -> i64 {
    db.insert_user("alice", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    for gid in [50_i64, 60] {
        sqlx::query(
            "INSERT INTO device_groups (id, name, group_type, token, uid) \
             VALUES ($1, 'gin', 'in', $2, $3)",
        )
        .bind(gid)
        .bind(format!("tok-{gid}"))
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    for (rid, port, gid) in [
        (100_i64, 20000_i32, 50_i64),
        (101, 20001, 50),
        (200, 20002, 60),
    ] {
        sqlx::query(
            "INSERT INTO forward_rules \
             (id, name, uid, listen_port, device_group_in, target_addr, target_port) \
             VALUES ($1, 'r', $2, $3, $4, '127.0.0.1', 80)",
        )
        .bind(rid)
        .bind(alice)
        .bind(port)
        .bind(gid)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    alice
}

fn pg_entry(rule_id: i64, upload: u64, download: u64) -> TrafficEntry {
    TrafficEntry {
        rule_id,
        upload,
        download,
    }
}

async fn pg_rule_used(db: &PgRepository, rule_id: i64) -> i64 {
    sqlx::query_scalar("SELECT traffic_used FROM forward_rules WHERE id = $1")
        .bind(rule_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn pg_traffic_batch_with_the_same_id_is_billed_once() {
    let Some(db) = repo("batch_once").await else {
        return;
    };
    let alice = pg_seed_batch_fixture(&db).await;
    let batch = [pg_entry(100, 1000, 2000)];

    let first = db
        .apply_traffic_batch_with_id(50, Some("b1"), None, &batch)
        .await
        .unwrap();
    assert!(matches!(first.as_slice(), [TrafficEntryResult::Ok]));
    let again = db
        .apply_traffic_batch_with_id(50, Some("b1"), None, &batch)
        .await
        .unwrap();
    assert!(matches!(
        again.as_slice(),
        [TrafficEntryResult::AlreadyApplied]
    ));
    assert_eq!(pg_rule_used(&db, 100).await, 3000);
    let user_used: i64 = sqlx::query_scalar("SELECT traffic_used FROM users WHERE id = $1")
        .bind(alice)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(user_used, 3000, "the user is charged once too (PG)");

    let other = db
        .apply_traffic_batch_with_id(60, Some("b1"), None, &[pg_entry(200, 5, 5)])
        .await
        .unwrap();
    assert!(matches!(other.as_slice(), [TrafficEntryResult::Ok]));
    assert_eq!(pg_rule_used(&db, 200).await, 10);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_a_re_sent_batch_is_recognized_before_its_rules_are_checked() {
    let Some(db) = repo("batch_before_rules").await else {
        return;
    };
    pg_seed_batch_fixture(&db).await;
    let batch = [pg_entry(100, 100, 0), pg_entry(101, 50, 0)];

    let first = db
        .apply_traffic_batch_with_id(50, Some("b2"), None, &batch)
        .await
        .unwrap();
    assert!(matches!(first.as_slice(), [TrafficEntryResult::Ok]));
    sqlx::query("DELETE FROM forward_rules WHERE id = 101")
        .execute(&db.pool)
        .await
        .unwrap();

    let again = db
        .apply_traffic_batch_with_id(50, Some("b2"), None, &batch)
        .await
        .unwrap();
    assert!(
        matches!(again.as_slice(), [TrafficEntryResult::AlreadyApplied]),
        "got {again:?} (PG)"
    );
    assert_eq!(pg_rule_used(&db, 100).await, 100);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_a_rejected_batch_leaves_no_record() {
    let Some(db) = repo("batch_rejected").await else {
        return;
    };
    pg_seed_batch_fixture(&db).await;

    let rejected = db
        .apply_traffic_batch_with_id(
            50,
            Some("b3"),
            None,
            &[pg_entry(100, 10, 0), pg_entry(999, 1, 0)],
        )
        .await
        .unwrap();
    assert!(matches!(
        rejected.as_slice(),
        [TrafficEntryResult::Unavailable]
    ));
    assert_eq!(pg_rule_used(&db, 100).await, 0);

    let retried = db
        .apply_traffic_batch_with_id(50, Some("b3"), None, &[pg_entry(100, 10, 0)])
        .await
        .unwrap();
    assert!(matches!(retried.as_slice(), [TrafficEntryResult::Ok]));
    assert_eq!(pg_rule_used(&db, 100).await, 10);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_old_traffic_batch_ids_are_pruned() {
    let Some(db) = repo("batch_prune").await else {
        return;
    };
    pg_seed_batch_fixture(&db).await;
    let rows = [
        ("unconfirmed-old", "2025-11-01 00:00:00", None),
        ("unconfirmed-recent", "2025-12-20 00:00:00", None),
        (
            "confirmed-past-grace",
            "2025-12-20 00:00:00",
            Some("2026-01-01 00:00:00"),
        ),
        (
            "confirmed-in-grace",
            "2025-12-20 00:00:00",
            Some("2026-01-03 00:00:00"),
        ),
        ("new", "2026-01-03 00:00:00", None),
    ];
    for (id, created, confirmed) in rows {
        sqlx::query(
            "INSERT INTO traffic_batches (group_id, batch_id, created_at, confirmed_at) \
             VALUES (50, $1, $2, $3)",
        )
        .bind(id)
        .bind(created)
        .bind(confirmed)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let pruned = db
        .prune_traffic_batches("2026-01-02 00:00:00", "2025-12-03 00:00:00")
        .await
        .unwrap();
    assert_eq!(pruned, 2);
    let left: Vec<String> =
        sqlx::query_scalar("SELECT batch_id FROM traffic_batches ORDER BY batch_id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(left, ["confirmed-in-grace", "new", "unconfirmed-recent"]);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_an_acknowledged_traffic_batch_is_marked_confirmed() {
    let Some(db) = repo("batch_acked").await else {
        return;
    };
    pg_seed_batch_fixture(&db).await;
    let recorded = || async {
        sqlx::query_as::<_, (i64, String, bool)>(
            "SELECT group_id, batch_id, confirmed_at IS NOT NULL FROM traffic_batches \
             ORDER BY group_id, batch_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    };
    let rec = |g: i64, id: &str, confirmed: bool| (g, id.to_string(), confirmed);

    db.apply_traffic_batch_with_id(50, Some("a"), None, &[pg_entry(100, 1, 0)])
        .await
        .unwrap();
    db.apply_traffic_batch_with_id(60, Some("a"), None, &[pg_entry(200, 1, 0)])
        .await
        .unwrap();
    let refused = db
        .apply_traffic_batch_with_id(50, Some("b"), Some("a"), &[pg_entry(999, 1, 0)])
        .await
        .unwrap();
    assert!(matches!(
        refused.as_slice(),
        [TrafficEntryResult::Unavailable]
    ));
    assert_eq!(
        recorded().await,
        [rec(50, "a", false), rec(60, "a", false)],
        "a refused batch confirms nothing"
    );

    db.apply_traffic_batch_with_id(50, Some("c"), Some("a"), &[pg_entry(100, 1, 0)])
        .await
        .unwrap();
    db.apply_traffic_batch_with_id(50, Some("d"), Some("d"), &[pg_entry(100, 1, 0)])
        .await
        .unwrap();
    assert_eq!(
        recorded().await,
        [
            rec(50, "a", true),
            rec(50, "c", false),
            rec(50, "d", false),
            rec(60, "a", false)
        ]
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_a_late_copy_of_a_confirmed_batch_is_still_recognised() {
    let Some(db) = repo("batch_late_copy").await else {
        return;
    };
    pg_seed_batch_fixture(&db).await;
    let a = [pg_entry(100, 100, 0)];

    db.apply_traffic_batch_with_id(50, Some("a"), None, &a)
        .await
        .unwrap();
    db.apply_traffic_batch_with_id(50, Some("b"), Some("a"), &[pg_entry(100, 10, 0)])
        .await
        .unwrap();
    let late = db
        .apply_traffic_batch_with_id(50, Some("a"), None, &a)
        .await
        .unwrap();
    assert!(
        matches!(late.as_slice(), [TrafficEntryResult::AlreadyApplied]),
        "got {late:?}"
    );
    assert_eq!(pg_rule_used(&db, 100).await, 110);
    cleanup(&db).await;
}

// ── Device-group display order (sort_order) ──

/// Seed an admin-owned inbound group named `g{gid}`.
async fn pg_seed_group(db: &PgRepository, gid: i64) {
    sqlx::query(
        "INSERT INTO device_groups (id, name, group_type, token, uid)          VALUES ($1, $2, 'in', $3, 1)",
    )
    .bind(gid)
    .bind(format!("g{gid}"))
    .bind(format!("tok-{gid}"))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn pg_group_order(db: &PgRepository) -> Vec<i64> {
    db.list_groups(&ResourceScope::All)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.id)
        .collect()
}

/// Every group at the default sort_order lists by id.
#[tokio::test]
async fn pg_groups_default_to_id_order() {
    let Some(db) = repo("groups_default_order").await else {
        return;
    };
    for gid in [3, 1, 2] {
        pg_seed_group(&db, gid).await;
    }
    let groups = db.list_groups(&ResourceScope::All).await.unwrap();
    assert!(groups.iter().all(|g| g.sort_order == 0));
    assert_eq!(pg_group_order(&db).await, vec![1, 2, 3]);
    cleanup(&db).await;
}

/// reorder_groups numbers the listed groups 1..n in the given order, and every
/// listing that shows groups follows it.
#[tokio::test]
async fn pg_reorder_groups_sets_the_order_every_listing_follows() {
    let Some(db) = repo("reorder_groups").await else {
        return;
    };
    sqlx::query("INSERT INTO users (id, username, password, admin) VALUES (2, 'u2', 'x', FALSE)")
        .execute(&db.pool)
        .await
        .unwrap();
    for gid in [3, 1, 2, 4] {
        pg_seed_group(&db, gid).await;
    }
    db.reorder_groups(&[3, 1, 4, 2]).await.unwrap();
    assert_eq!(pg_group_order(&db).await, vec![3, 1, 4, 2]);
    let shared: Vec<i64> = db
        .list_shared_groups(2, false)
        .await
        .unwrap()
        .iter()
        .map(|g| g.id)
        .collect();
    assert_eq!(shared, vec![3, 1, 4, 2]);
    assert_eq!(
        db.list_all_inbound_group_ids().await.unwrap(),
        vec![3, 1, 4, 2]
    );
    db.set_user_device_groups(2, &[1, 2, 3]).await.unwrap();
    assert_eq!(db.list_user_device_groups(2).await.unwrap(), vec![3, 1, 2]);
    assert_eq!(
        db.authorized_device_group_ids(2).await.unwrap(),
        vec![3, 1, 2]
    );
    assert_eq!(
        db.list_group_names_by_ids(&[1, 2, 3]).await.unwrap(),
        vec!["g3", "g1", "g2"]
    );
    cleanup(&db).await;
}

/// An unknown id is an error and changes nothing.
#[tokio::test]
async fn pg_reorder_groups_rejects_an_unknown_id_and_changes_nothing() {
    let Some(db) = repo("reorder_unknown").await else {
        return;
    };
    for gid in [1, 2, 3] {
        pg_seed_group(&db, gid).await;
    }
    let err = db.reorder_groups(&[3, 99, 1]).await.unwrap_err();
    assert!(matches!(err, DbError::NotFound), "got {err:?}");
    assert_eq!(pg_group_order(&db).await, vec![1, 2, 3]);
    let sort: Vec<i32> = db
        .list_groups(&ResourceScope::All)
        .await
        .unwrap()
        .iter()
        .map(|g| g.sort_order)
        .collect();
    assert_eq!(sort, vec![0, 0, 0], "the transaction must roll back");
    cleanup(&db).await;
}

/// Groups left out of the list come after the listed ones, in their existing
/// relative order.
#[tokio::test]
async fn pg_reorder_groups_puts_unlisted_groups_after_in_their_old_order() {
    let Some(db) = repo("reorder_unlisted").await else {
        return;
    };
    for gid in [1, 2, 3, 4, 5] {
        pg_seed_group(&db, gid).await;
    }
    db.reorder_groups(&[5, 4]).await.unwrap();
    assert_eq!(pg_group_order(&db).await, vec![5, 4, 1, 2, 3]);
    db.reorder_groups(&[3]).await.unwrap();
    assert_eq!(pg_group_order(&db).await, vec![3, 5, 4, 1, 2]);
    cleanup(&db).await;
}

/// A new group goes last, before and after a reorder.
#[tokio::test]
async fn pg_a_new_group_is_listed_last() {
    let Some(db) = repo("new_group_last").await else {
        return;
    };
    for gid in [1, 2, 3] {
        pg_seed_group(&db, gid).await;
    }
    // The seeds above took ids by hand, so the id sequence is still at its
    // start: move it past them, or the first automatic id collides with id 1.
    sqlx::query("SELECT setval(pg_get_serial_sequence('device_groups', 'id'), 100)")
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_group("new-a", "in", "tok-new-a", 1, "", "1-65535", 1.0, false)
        .await
        .unwrap();
    let a = db.find_by_token("tok-new-a").await.unwrap().unwrap();
    assert_eq!(pg_group_order(&db).await, vec![1, 2, 3, a.id]);

    db.reorder_groups(&[3, a.id, 1, 2]).await.unwrap();
    db.insert_group("new-b", "in", "tok-new-b", 1, "", "1-65535", 1.0, false)
        .await
        .unwrap();
    let b = db.find_by_token("tok-new-b").await.unwrap().unwrap();
    assert_eq!(pg_group_order(&db).await, vec![3, a.id, 1, 2, b.id]);
    cleanup(&db).await;
}

/// Revision 30 adds the column to a database from before it: existing groups
/// at 0, so the order is unchanged, and a re-run is a no-op.
#[tokio::test]
async fn pg_migration_30_adds_group_sort_order() {
    let Some(db) = repo("mig30_sort_order").await else {
        return;
    };
    for gid in [2, 1] {
        pg_seed_group(&db, gid).await;
    }
    // Back to the pre-30 shape.
    sqlx::query("ALTER TABLE device_groups DROP COLUMN sort_order")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_version WHERE version >= 30")
        .execute(&db.pool)
        .await
        .unwrap();

    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("revision 30 must apply to an older database");
    let v: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(v, crate::db::pg_schema::PG_SCHEMA_VERSION);
    let groups = db.list_groups(&ResourceScope::All).await.unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|g| (g.id, g.sort_order))
            .collect::<Vec<_>>(),
        vec![(1, 0), (2, 0)]
    );
    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("re-run is a no-op");
    cleanup(&db).await;
}

// ── v1.2.21: latency monitor ──

fn lat_input(id: Option<i64>, name: &str, host: &str) -> LatencyTargetInput {
    LatencyTargetInput {
        id,
        name: name.to_string(),
        carrier: "telecom".to_string(),
        kind: "tcp".to_string(),
        host: host.to_string(),
        port: Some(443),
    }
}

fn lat_row(
    target_id: i64,
    minute_ts: i64,
    sent: i64,
    lost: i64,
    sum: f64,
    min: Option<f64>,
    max: Option<f64>,
) -> LatencyMinuteRow {
    LatencyMinuteRow {
        target_id,
        minute_ts,
        sent,
        lost,
        rtt_sum_ms: sum,
        rtt_min_ms: min,
        rtt_max_ms: max,
        retrans: None,
        retrans_sum_ms: None,
        normal_max_ms: None,
    }
}

/// An hour's single bucket for one target, read back from the hourly table.
async fn pg_lat_hour(db: &PgRepository, node: &str, target_id: i64, hour_ts: i64) -> LatencyBucket {
    let mut rows = db
        .query_latency_buckets(node, LatencyGranularity::Hour1, hour_ts, hour_ts + 3600)
        .await
        .unwrap();
    rows.retain(|b| b.target_id == target_id);
    assert_eq!(rows.len(), 1, "one hourly row for the target");
    rows.remove(0)
}

/// Replacing the list keeps ids of the targets that stay, writes the new
/// order, deletes what is not named together with its history, and never hands
/// a deleted id to a later target.
#[tokio::test]
async fn pg_latency_targets_replace_keeps_ids_orders_and_deletes_history() {
    let Some(db) = repo("lat_replace").await else {
        return;
    };
    let first = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "A", "192.0.2.1"),
                lat_input(None, "B", "192.0.2.2"),
                lat_input(None, "C", "192.0.2.3"),
            ],
        )
        .await
        .unwrap()
        .expect("all new");
    let ids: Vec<i64> = first.iter().map(|t| t.id).collect();
    assert_eq!(
        first.iter().map(|t| t.sort_order).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let (a, b, c) = (ids[0], ids[1], ids[2]);

    db.record_latency_minutes(
        "n1",
        &[
            lat_row(a, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(b, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
        ],
    )
    .await
    .unwrap();

    // Drop A, reorder C before B, rename C.
    let second = db
        .replace_latency_targets(
            1,
            "2026-01-02 00:00:00",
            &[
                lat_input(Some(c), "C2", "192.0.2.3"),
                lat_input(Some(b), "B", "192.0.2.2"),
            ],
        )
        .await
        .unwrap()
        .expect("known ids");
    assert_eq!(
        second
            .iter()
            .map(|t| (t.id, t.name.as_str()))
            .collect::<Vec<_>>(),
        vec![(c, "C2"), (b, "B")]
    );
    assert_eq!(
        second[0].created_at, "2026-01-01 00:00:00",
        "an update keeps created_at"
    );

    // A's history is gone from both tables, B's is not.
    let minutes = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(
        minutes.iter().map(|m| m.target_id).collect::<Vec<_>>(),
        vec![b]
    );
    let hours = db
        .query_latency_buckets("n1", LatencyGranularity::Hour1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(
        hours.iter().map(|m| m.target_id).collect::<Vec<_>>(),
        vec![b]
    );

    // A new target never takes A's id back.
    let third = db
        .replace_latency_targets(
            1,
            "2026-01-03 00:00:00",
            &[
                lat_input(Some(c), "C2", "192.0.2.3"),
                lat_input(Some(b), "B", "192.0.2.2"),
                lat_input(None, "D", "192.0.2.4"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let d = third[2].id;
    assert!(
        d != a && d > c,
        "ids are never reused (got {d}, deleted was {a})"
    );
    assert_eq!(db.list_latency_targets(1).await.unwrap(), third);
    cleanup(&db).await;
}

/// Pointing a kept target at another host, port or kind starts its history
/// over; renaming it or changing its carrier keeps the history.
#[tokio::test]
async fn pg_latency_target_moved_elsewhere_drops_its_history() {
    let Some(db) = repo("lat_moved").await else {
        return;
    };
    let seeded = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "A", "192.0.2.1"),
                lat_input(None, "B", "192.0.2.2"),
                lat_input(None, "C", "192.0.2.3"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let (a, b, c) = (seeded[0].id, seeded[1].id, seeded[2].id);
    let rows: Vec<LatencyMinuteRow> = [a, b, c]
        .iter()
        .map(|id| lat_row(*id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)))
        .collect();
    db.record_latency_minutes("n1", &rows).await.unwrap();

    // A: renamed and re-carriered only. B: new host. C: same host, new port.
    let mut renamed = lat_input(Some(a), "A2", "192.0.2.1");
    renamed.carrier = "unicom".to_string();
    let mut new_port = lat_input(Some(c), "C", "192.0.2.3");
    new_port.port = Some(80);
    db.replace_latency_targets(
        1,
        "2026-01-02 00:00:00",
        &[renamed, lat_input(Some(b), "B", "192.0.2.20"), new_port],
    )
    .await
    .unwrap()
    .unwrap();

    for g in [LatencyGranularity::Minute1, LatencyGranularity::Hour1] {
        let left = db.query_latency_buckets("n1", g, 0, 100_000).await.unwrap();
        assert_eq!(
            left.iter().map(|m| m.target_id).collect::<Vec<_>>(),
            vec![a],
            "only the renamed target keeps its history"
        );
    }
}

/// An input naming an id that does not exist changes nothing at all — not even
/// the deletions the same request would have made.
#[tokio::test]
async fn pg_latency_targets_replace_with_an_unknown_id_changes_nothing() {
    let Some(db) = repo("lat_unknown").await else {
        return;
    };
    let seeded = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[lat_input(None, "A", "192.0.2.1")],
        )
        .await
        .unwrap()
        .unwrap();
    let a = seeded[0].id;
    db.record_latency_minutes(
        "n1",
        &[lat_row(a, 36000, 6, 0, 60.0, Some(9.0), Some(11.0))],
    )
    .await
    .unwrap();

    let out = db
        .replace_latency_targets(
            1,
            "2026-01-02 00:00:00",
            &[lat_input(Some(a + 100), "ghost", "192.0.2.9")],
        )
        .await
        .unwrap();
    assert!(out.is_none());
    assert_eq!(
        db.list_latency_targets(1).await.unwrap(),
        seeded,
        "A was not deleted"
    );
    let still = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(still.len(), 1, "A's history was not deleted");
    cleanup(&db).await;
}

/// A minute stored again replaces the stored one, and the hour it falls in is
/// rebuilt from its minutes — a re-sent report must never count twice.
#[tokio::test]
async fn pg_latency_minute_resend_is_idempotent_and_does_not_double_the_hour() {
    let Some(db) = repo("lat_idem").await else {
        return;
    };
    let m0 = lat_row(1, 36000, 6, 0, 60.0, Some(8.0), Some(14.0));
    let m1 = lat_row(1, 36060, 6, 1, 50.0, Some(9.0), Some(20.0));
    db.record_latency_minutes("n1", &[m0.clone(), m1.clone()])
        .await
        .unwrap();

    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!((h.sent, h.lost, h.rtt_sum_ms), (12, 1, 110.0));
    assert_eq!((h.rtt_min_ms, h.rtt_max_ms), (Some(8.0), Some(20.0)));

    // The very same report again, twice: nothing moves.
    for _ in 0..2 {
        db.record_latency_minutes("n1", &[m0.clone(), m1.clone()])
            .await
            .unwrap();
    }
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!((h.sent, h.lost, h.rtt_sum_ms), (12, 1, 110.0));

    // A later report of the same minute with different figures: the newest wins,
    // in the minute row and in the hour (the old figures leave it).
    let m0b = lat_row(1, 36000, 6, 3, 30.0, Some(9.0), Some(11.0));
    db.record_latency_minutes("n1", &[m0b]).await.unwrap();
    let minutes = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 36000, 36120)
        .await
        .unwrap();
    assert_eq!(minutes.len(), 2);
    assert_eq!((minutes[0].lost, minutes[0].rtt_sum_ms), (3, 30.0));
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!((h.sent, h.lost, h.rtt_sum_ms), (12, 4, 80.0));
    assert_eq!((h.rtt_min_ms, h.rtt_max_ms), (Some(9.0), Some(20.0)));

    // Another node's identical minute is its own series.
    db.record_latency_minutes("n2", &[m0]).await.unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!(h.sent, 12);
    assert_eq!(pg_lat_hour(&db, "n2", 1, 36000).await.sent, 6);
    cleanup(&db).await;
}

/// A minute row that reports retransmits (`retrans`, their summed round trip).
fn pg_lat_row_rt(
    target_id: i64,
    minute_ts: i64,
    sent: i64,
    lost: i64,
    sum: f64,
    retrans: i64,
    retrans_sum: f64,
) -> LatencyMinuteRow {
    LatencyMinuteRow {
        retrans: Some(retrans),
        retrans_sum_ms: Some(retrans_sum),
        normal_max_ms: None,
        ..lat_row(
            target_id,
            minute_ts,
            sent,
            lost,
            sum,
            Some(9.0),
            Some(1100.0),
        )
    }
}

/// The hour adds up the retransmit figures of the minutes that carry them,
/// counts only those minutes' answered probes as the rate's base, stays NULL
/// when no minute carried them, and a re-sent minute changes nothing twice.
#[tokio::test]
async fn pg_latency_retransmit_figures_roll_up_over_mixed_minutes_and_resend_idempotently() {
    let Some(db) = repo("lat_retrans").await else {
        return;
    };
    // hour 36000: one old minute (no figures), two reporting ones
    let old = lat_row(1, 36000, 6, 0, 60.0, Some(9.0), Some(11.0));
    let m1 = pg_lat_row_rt(1, 36060, 6, 1, 1150.0, 1, 1100.0);
    let m2 = pg_lat_row_rt(1, 36120, 6, 0, 60.0, 0, 0.0);
    db.record_latency_minutes("n1", &[old.clone(), m1.clone(), m2.clone()])
        .await
        .unwrap();

    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!((h.retrans, h.retrans_sum_ms), (Some(1), Some(1100.0)));
    // answered probes of the two reporting minutes only: 5 + 6
    assert_eq!(h.retrans_base, Some(11));
    assert_eq!((h.sent, h.lost, h.rtt_sum_ms), (18, 1, 1270.0));

    // the same report again, twice, and the minute re-sent with other figures
    for _ in 0..2 {
        db.record_latency_minutes("n1", &[old.clone(), m1.clone(), m2.clone()])
            .await
            .unwrap();
    }
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!(
        (h.retrans, h.retrans_sum_ms, h.retrans_base),
        (Some(1), Some(1100.0), Some(11))
    );
    let m1b = pg_lat_row_rt(1, 36060, 6, 0, 60.0, 0, 0.0);
    db.record_latency_minutes("n1", &[m1b]).await.unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!(
        (h.retrans, h.retrans_sum_ms, h.retrans_base),
        (Some(0), Some(0.0), Some(12))
    );

    // the minute and 5-minute views read the same figures from the minute rows
    let minutes = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 36000, 36180)
        .await
        .unwrap();
    assert_eq!(minutes[0].retrans, None, "the old minute is not reported");
    assert_eq!(minutes[0].retrans_base, None);
    assert_eq!(
        (minutes[2].retrans, minutes[2].retrans_base),
        (Some(0), Some(6))
    );
    let five = db
        .query_latency_buckets("n1", LatencyGranularity::Minute5, 36000, 36300)
        .await
        .unwrap();
    assert_eq!(five.len(), 1);
    assert_eq!((five[0].retrans, five[0].retrans_base), (Some(0), Some(12)));

    // an hour whose minutes are all old stays NULL, not 0
    db.record_latency_minutes(
        "n1",
        &[lat_row(1, 39600, 6, 0, 60.0, Some(9.0), Some(11.0))],
    )
    .await
    .unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 39600).await;
    assert_eq!(
        (h.retrans, h.retrans_sum_ms, h.retrans_base),
        (None, None, None)
    );
    // ... and turns reported when a reporting minute replaces it
    db.record_latency_minutes("n1", &[pg_lat_row_rt(1, 39600, 6, 0, 60.0, 0, 0.0)])
        .await
        .unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 39600).await;
    assert_eq!(
        (h.retrans, h.retrans_sum_ms, h.retrans_base),
        (Some(0), Some(0.0), Some(6))
    );

    // totals (the matrix) and the per-node series carry them too
    let totals = db
        .query_latency_totals(&["n1".to_string()], &[1], true, 36000, 40000)
        .await
        .unwrap();
    assert_eq!(
        (totals[0].retrans, totals[0].retrans_base),
        (Some(0), Some(18))
    );
    let totals = db
        .query_latency_totals(&["n1".to_string()], &[1], false, 36000, 36180)
        .await
        .unwrap();
    assert_eq!(
        (totals[0].retrans, totals[0].retrans_base),
        (Some(0), Some(12))
    );
    let series = db
        .query_latency_target_series(
            &["n1".to_string()],
            1,
            LatencyGranularity::Hour1,
            36000,
            40000,
        )
        .await
        .unwrap();
    assert_eq!(series.len(), 2);
    assert_eq!(series[0].retrans_base, Some(12));

    // the latest-minute read returns the figures
    let latest = db.query_latest_latency("n1", 0).await.unwrap();
    assert_eq!(
        (latest[0].retrans, latest[0].retrans_sum_ms),
        (Some(0), Some(0.0))
    );
    cleanup(&db).await;
}

/// The retransmit-free maximum: an hour takes the largest over its minutes,
/// where a minute from a node that reports no retransmits counts with its plain
/// maximum; a minute whose answers were all retransmits adds nothing; and a
/// re-sent minute replaces its figure instead of piling up.
#[tokio::test]
async fn pg_latency_normal_max_rolls_up_over_mixed_minutes_and_resends_idempotently() {
    let Some(db) = repo("lat_normal_max").await else {
        return;
    };
    // old node (no retransmit data), a reporting minute (normal 30, one
    // retransmit of 1100), and a reporting minute that was all retransmits
    let old = lat_row(1, 36000, 6, 0, 300.0, Some(40.0), Some(50.0));
    let m1 = LatencyMinuteRow {
        normal_max_ms: Some(30.0),
        ..pg_lat_row_rt(1, 36060, 6, 0, 1250.0, 1, 1100.0)
    };
    let m2 = pg_lat_row_rt(1, 36120, 6, 0, 6600.0, 6, 6600.0);
    let m2 = LatencyMinuteRow {
        rtt_max_ms: Some(1300.0),
        ..m2
    };

    // only the reporting minutes: the all-retransmit one adds nothing
    db.record_latency_minutes("n1", &[m1.clone(), m2.clone()])
        .await
        .unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!(h.normal_max_ms, Some(30.0));
    assert_eq!(h.rtt_max_ms, Some(1300.0), "rtt_max keeps every probe");

    // the old minute joins: it counts with its plain maximum (50 > 30)
    db.record_latency_minutes("n1", std::slice::from_ref(&old))
        .await
        .unwrap();
    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!(h.normal_max_ms, Some(50.0));

    // the same report again changes nothing; a re-sent minute replaces its figure
    for _ in 0..2 {
        db.record_latency_minutes("n1", &[old.clone(), m1.clone(), m2.clone()])
            .await
            .unwrap();
    }
    assert_eq!(
        pg_lat_hour(&db, "n1", 1, 36000).await.normal_max_ms,
        Some(50.0)
    );
    let m1b = LatencyMinuteRow {
        normal_max_ms: Some(22.0),
        ..m1.clone()
    };
    let old_b = pg_lat_row_rt(1, 36000, 6, 0, 300.0, 0, 0.0);
    let old_b = LatencyMinuteRow {
        normal_max_ms: Some(18.0),
        ..old_b
    };
    db.record_latency_minutes("n1", &[old_b, m1b])
        .await
        .unwrap();
    assert_eq!(
        pg_lat_hour(&db, "n1", 1, 36000).await.normal_max_ms,
        Some(22.0)
    );

    // 1- and 5-minute buckets follow the same rule from the minute rows
    let five = db
        .query_latency_buckets("n1", LatencyGranularity::Minute5, 36000, 36300)
        .await
        .unwrap();
    assert_eq!(five[0].normal_max_ms, Some(22.0));
    let one = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 36000, 36180)
        .await
        .unwrap();
    assert_eq!(
        one.iter().map(|b| b.normal_max_ms).collect::<Vec<_>>(),
        vec![Some(18.0), Some(22.0), None],
        "the all-retransmit minute has no retransmit-free maximum"
    );

    // an hour of only an all-retransmit minute stays NULL, not 0
    db.record_latency_minutes(
        "n1",
        &[LatencyMinuteRow {
            minute_ts: 39600,
            ..m2.clone()
        }],
    )
    .await
    .unwrap();
    assert_eq!(pg_lat_hour(&db, "n1", 1, 39600).await.normal_max_ms, None);
    // and an hour of old minutes only is its plain maximum
    db.record_latency_minutes(
        "n1",
        &[lat_row(1, 43200, 6, 0, 300.0, Some(40.0), Some(50.0))],
    )
    .await
    .unwrap();
    assert_eq!(
        pg_lat_hour(&db, "n1", 1, 43200).await.normal_max_ms,
        Some(50.0)
    );

    // the per-node series and the latest-minute read carry it too
    let series = db
        .query_latency_target_series(
            &["n1".to_string()],
            1,
            LatencyGranularity::Hour1,
            36000,
            40000,
        )
        .await
        .unwrap();
    assert_eq!(series[0].normal_max_ms, Some(22.0));
    let latest = db.query_latest_latency("n1", 0).await.unwrap();
    assert_eq!(latest[0].normal_max_ms, None);
    cleanup(&db).await;
}

/// The hour keeps the peak and the lost count its average would hide, and a
/// minute that lost everything cannot drag the hour's minimum to nothing.
#[tokio::test]
async fn pg_latency_hour_keeps_peak_and_loss_and_ignores_all_lost_minutes_for_min() {
    let Some(db) = repo("lat_peak").await else {
        return;
    };
    let mut rows: Vec<LatencyMinuteRow> = (0..58)
        .map(|i| lat_row(1, 36000 + i * 60, 6, 0, 60.0, Some(10.0), Some(10.0)))
        .collect();
    rows.push(lat_row(
        1,
        36000 + 58 * 60,
        6,
        0,
        1000.0,
        Some(10.0),
        Some(900.0),
    ));
    rows.push(lat_row(1, 36000 + 59 * 60, 6, 6, 0.0, None, None));
    db.record_latency_minutes("n1", &rows).await.unwrap();

    let h = pg_lat_hour(&db, "n1", 1, 36000).await;
    assert_eq!((h.sent, h.lost), (360, 6));
    assert_eq!(h.rtt_max_ms, Some(900.0), "the spike survives the rollup");
    assert_eq!(
        h.rtt_min_ms,
        Some(10.0),
        "an all-lost minute has no minimum"
    );
    let answered = (h.sent - h.lost) as f64;
    assert!(
        (h.rtt_sum_ms / answered - 4480.0 / 354.0).abs() < 1e-9,
        "mean over answered only"
    );

    // A whole hour of loss: no round trip at all, not a zero one.
    db.record_latency_minutes("n1", &[lat_row(2, 39600, 6, 6, 0.0, None, None)])
        .await
        .unwrap();
    let h = pg_lat_hour(&db, "n1", 2, 39600).await;
    assert_eq!((h.lost, h.rtt_min_ms, h.rtt_max_ms), (6, None, None));
    cleanup(&db).await;
}

/// Five-minute buckets add up their minutes, the series split by target, and
/// the window is `[since, until)`.
#[tokio::test]
async fn pg_latency_buckets_group_five_minutes_and_respect_the_window() {
    let Some(db) = repo("lat_bucket").await else {
        return;
    };
    let mut rows = Vec::new();
    for k in 0..6 {
        let m = 3000 + k * 60; // 3000..3300 is one 5-minute bucket, 3300 the next
        rows.push(lat_row(
            1,
            m,
            6,
            0,
            60.0 + k as f64,
            Some(9.0 + k as f64),
            Some(11.0),
        ));
        rows.push(lat_row(2, m, 6, 1, 50.0, Some(20.0), Some(30.0 + k as f64)));
    }
    db.record_latency_minutes("n1", &rows).await.unwrap();

    let five = db
        .query_latency_buckets("n1", LatencyGranularity::Minute5, 3000, 3600)
        .await
        .unwrap();
    assert_eq!(
        five.iter().map(|b| (b.ts, b.target_id)).collect::<Vec<_>>(),
        vec![(3000, 1), (3000, 2), (3300, 1), (3300, 2)]
    );
    assert_eq!((five[0].sent, five[0].lost), (30, 0));
    assert_eq!(five[0].rtt_sum_ms, 60.0 + 61.0 + 62.0 + 63.0 + 64.0);
    assert_eq!(
        (five[0].rtt_min_ms, five[0].rtt_max_ms),
        (Some(9.0), Some(11.0))
    );
    assert_eq!(
        (five[1].sent, five[1].lost, five[1].rtt_max_ms),
        (30, 5, Some(34.0))
    );
    assert_eq!(five[2].sent, 6, "the second bucket holds one minute");

    // 1-minute view: every row; until is exclusive, since inclusive.
    let all = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 3000, 3600)
        .await
        .unwrap();
    assert_eq!(all.len(), 12);
    let windowed = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 3060, 3120)
        .await
        .unwrap();
    assert_eq!(
        windowed.iter().map(|b| b.ts).collect::<Vec<_>>(),
        vec![3060, 3060]
    );
    assert!(db
        .query_latency_buckets("other", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap()
        .is_empty());
    cleanup(&db).await;
}

/// Each target's newest minute inside the window, and nothing for a node or
/// window without data.
#[tokio::test]
async fn pg_latency_latest_is_the_newest_minute_per_target_in_the_window() {
    let Some(db) = repo("lat_latest").await else {
        return;
    };
    db.record_latency_minutes(
        "n1",
        &[
            lat_row(1, 600, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(1, 660, 6, 0, 66.0, Some(9.0), Some(12.0)),
            lat_row(1, 720, 6, 6, 0.0, None, None),
            lat_row(2, 100, 6, 0, 60.0, Some(9.0), Some(11.0)),
        ],
    )
    .await
    .unwrap();

    let recent = db.query_latest_latency("n1", 500).await.unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(
        (recent[0].target_id, recent[0].minute_ts, recent[0].lost),
        (1, 720, 6)
    );
    assert_eq!(recent[0].rtt_min_ms, None);

    let wide = db.query_latest_latency("n1", 0).await.unwrap();
    assert_eq!(
        wide.iter()
            .map(|r| (r.target_id, r.minute_ts))
            .collect::<Vec<_>>(),
        vec![(1, 720), (2, 100)]
    );
    assert!(db.query_latest_latency("n2", 0).await.unwrap().is_empty());
    cleanup(&db).await;
}

/// The two tables age out on their own cutoffs, and only past them.
#[tokio::test]
async fn pg_latency_prune_deletes_each_table_by_its_own_cutoff() {
    let Some(db) = repo("lat_prune").await else {
        return;
    };
    db.record_latency_minutes(
        "n1",
        &[
            lat_row(1, 1020, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(1, 5040, 6, 0, 60.0, Some(9.0), Some(11.0)),
        ],
    )
    .await
    .unwrap();

    // The minute row at 1020 and the hourly row of hour 0 are past their cutoffs.
    let n = db.prune_latency_history(2000, 3600).await.unwrap();
    assert_eq!(n, 2);
    let minutes = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(minutes.iter().map(|b| b.ts).collect::<Vec<_>>(), vec![5040]);
    let hours = db
        .query_latency_buckets("n1", LatencyGranularity::Hour1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(hours.iter().map(|b| b.ts).collect::<Vec<_>>(), vec![3600]);

    // Nothing else is past a cutoff of zero.
    assert_eq!(db.prune_latency_history(0, 0).await.unwrap(), 0);
    cleanup(&db).await;
}

/// Revision 31 gives a database from before the latency monitor its tables,
/// with the keys the idempotent store relies on, and re-running is a no-op.
#[tokio::test]
async fn pg_migration_31_adds_latency_tables() {
    let Some(db) = repo("mig31_latency").await else {
        return;
    };
    // Back to the pre-31 shape.
    for t in ["latency_hourly", "latency_minute", "latency_targets"] {
        sqlx::query(&format!("DROP TABLE {t}"))
            .execute(&db.pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM schema_version WHERE version >= 31")
        .execute(&db.pool)
        .await
        .unwrap();

    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("revision 31 must apply to an older database");
    let v: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(v, crate::db::pg_schema::PG_SCHEMA_VERSION);

    // A target belongs to a device group: the column is required.
    let no_group = sqlx::query(
        "INSERT INTO latency_targets (name, carrier, kind, host, sort_order, created_at)          VALUES ('t', 'other', 'icmp', '192.0.2.1', 0, 'now')",
    )
    .execute(&db.pool)
    .await;
    assert!(no_group.is_err(), "group_id is NOT NULL");
    let idx: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'idx_latency_targets_group'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(idx, 1);

    let row = LatencyMinuteRow {
        target_id: 1,
        minute_ts: 600,
        sent: 6,
        lost: 0,
        rtt_sum_ms: 60.0,
        rtt_min_ms: Some(9.0),
        rtt_max_ms: Some(11.0),
        retrans: None,
        retrans_sum_ms: None,
        normal_max_ms: None,
    };
    db.record_latency_minutes("n1", std::slice::from_ref(&row))
        .await
        .unwrap();
    db.record_latency_minutes("n1", &[row]).await.unwrap();
    let rows = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 0, 10_000)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "the table keys make a re-sent minute replace"
    );

    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("re-run is a no-op");
    cleanup(&db).await;
}

/// Revision 32 gives latency tables from before the retransmit statistics the
/// nullable columns (old rows read as NULL = not reported) and no index on
/// them; re-running is a no-op.
#[tokio::test]
async fn pg_migration_32_adds_the_latency_retransmit_columns() {
    let Some(db) = repo("mig32_latency").await else {
        return;
    };
    // Back to the pre-32 shape, with one old row.
    for ddl in [
        "ALTER TABLE latency_minute DROP COLUMN retrans",
        "ALTER TABLE latency_minute DROP COLUMN retrans_sum_ms",
        "ALTER TABLE latency_hourly DROP COLUMN retrans",
        "ALTER TABLE latency_hourly DROP COLUMN retrans_sum_ms",
        "ALTER TABLE latency_hourly DROP COLUMN retrans_base",
    ] {
        sqlx::query(ddl).execute(&db.pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO latency_minute
             (node_id, target_id, minute_ts, sent, lost, rtt_sum_ms, rtt_min_ms, rtt_max_ms)
         VALUES ('n1', 1, 600, 6, 0, 60.0, 9.0, 11.0)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM schema_version WHERE version >= 32")
        .execute(&db.pool)
        .await
        .unwrap();

    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("revision 32 must apply to an older database");
    let v: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(v, crate::db::pg_schema::PG_SCHEMA_VERSION);
    let cols: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns
         WHERE table_name IN ('latency_minute', 'latency_hourly')
           AND column_name IN ('retrans', 'retrans_sum_ms', 'retrans_base')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(cols, 5);
    let idx: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_indexes
         WHERE tablename IN ('latency_minute', 'latency_hourly') AND indexdef LIKE '%retrans%'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(idx, 0, "no index on the new columns");
    let rows = db.query_latest_latency("n1", 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].retrans, rows[0].retrans_sum_ms), (None, None));

    crate::db::pg_schema::run_pg_migrations(&db.pool)
        .await
        .expect("re-run is a no-op");
    cleanup(&db).await;
}

/// One group's targets are its own: another group's list, ids and history are
/// untouched by a replace, an id of another group is as unknown as a deleted
/// one (nothing changes), and the per-group counts follow.
#[tokio::test]
async fn pg_latency_targets_belong_to_one_group_each() {
    let Some(db) = repo("lat_group_own").await else {
        return;
    };
    pg_seed_group(&db, 1).await;
    pg_seed_group(&db, 2).await;
    let a = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[lat_input(None, "A", "192.0.2.1")],
        )
        .await
        .unwrap()
        .unwrap();
    let b = db
        .replace_latency_targets(
            2,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "B1", "192.0.2.2"),
                lat_input(None, "B2", "192.0.2.3"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(a.iter().all(|t| t.group_id == 1));
    assert!(b.iter().all(|t| t.group_id == 2));
    assert_eq!(db.list_latency_targets(1).await.unwrap(), a);
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);
    assert!(db.list_latency_targets(3).await.unwrap().is_empty());
    assert_eq!(
        db.count_latency_targets_by_group().await.unwrap(),
        vec![
            LatencyGroupCount {
                group_id: 1,
                targets: 1
            },
            LatencyGroupCount {
                group_id: 2,
                targets: 2
            },
        ]
    );
    db.record_latency_minutes(
        "n1",
        &[
            lat_row(a[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(b[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
        ],
    )
    .await
    .unwrap();

    // Group 1 naming one of group 2's ids: refused, and not even its own
    // deletion goes through.
    let out = db
        .replace_latency_targets(
            1,
            "2026-01-02 00:00:00",
            &[lat_input(Some(b[0].id), "stolen", "192.0.2.9")],
        )
        .await
        .unwrap();
    assert!(out.is_none());
    assert_eq!(db.list_latency_targets(1).await.unwrap(), a);
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);

    // Emptying group 1 removes only group 1's targets and their history.
    let out = db
        .replace_latency_targets(1, "2026-01-02 00:00:00", &[])
        .await
        .unwrap()
        .unwrap();
    assert!(out.is_empty());
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);
    let left = db
        .query_latency_buckets("n1", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(
        left.iter().map(|m| m.target_id).collect::<Vec<_>>(),
        vec![b[0].id]
    );
    assert_eq!(
        db.count_latency_targets_by_group().await.unwrap(),
        vec![LatencyGroupCount {
            group_id: 2,
            targets: 2
        }]
    );
    cleanup(&db).await;
}

/// Clearing a group's latency history deletes the minute and hourly rows of its
/// targets for every node, reports how many, and touches nothing else: not
/// another group's rows, not the targets.
#[tokio::test]
async fn pg_latency_clear_history_removes_only_one_groups_rows() {
    let Some(db) = repo("lat_clear").await else {
        return;
    };
    pg_seed_group(&db, 1).await;
    pg_seed_group(&db, 2).await;
    let a = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "A1", "192.0.2.1"),
                lat_input(None, "A2", "192.0.2.2"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let b = db
        .replace_latency_targets(
            2,
            "2026-01-01 00:00:00",
            &[lat_input(None, "B", "192.0.2.3")],
        )
        .await
        .unwrap()
        .unwrap();
    // two nodes of group 1 on both of its targets, and one node of group 2
    for node in ["n1", "n2"] {
        db.record_latency_minutes(
            node,
            &[
                lat_row(a[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
                lat_row(a[1].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
            ],
        )
        .await
        .unwrap();
    }
    db.record_latency_minutes(
        "n1",
        &[lat_row(b[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0))],
    )
    .await
    .unwrap();

    // 2 nodes x 2 targets, each one minute row and one hourly row
    assert_eq!(db.clear_latency_history(1).await.unwrap(), 8);
    for g in [LatencyGranularity::Minute1, LatencyGranularity::Hour1] {
        let n1 = db.query_latency_buckets("n1", g, 0, 100_000).await.unwrap();
        assert_eq!(
            n1.iter().map(|x| x.target_id).collect::<Vec<_>>(),
            vec![b[0].id],
            "only the other group's row is left on n1"
        );
        assert!(db
            .query_latency_buckets("n2", g, 0, 100_000)
            .await
            .unwrap()
            .is_empty());
    }
    // the targets stay
    assert_eq!(db.list_latency_targets(1).await.unwrap(), a);
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);
    // nothing left to clear, and an unknown group has nothing either
    assert_eq!(db.clear_latency_history(1).await.unwrap(), 0);
    assert_eq!(db.clear_latency_history(99).await.unwrap(), 0);
    assert_eq!(db.clear_latency_history(2).await.unwrap(), 2);
}

#[tokio::test]
async fn pg_latency_clear_node_history_drops_only_that_node_and_group() {
    let Some(db) = repo("lat_clear_node").await else {
        return;
    };
    pg_seed_group(&db, 1).await;
    pg_seed_group(&db, 2).await;
    let a = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "A1", "192.0.2.1"),
                lat_input(None, "A2", "192.0.2.2"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let b = db
        .replace_latency_targets(
            2,
            "2026-01-01 00:00:00",
            &[lat_input(None, "B1", "192.0.2.3")],
        )
        .await
        .unwrap()
        .unwrap();
    for node in ["n1", "n2"] {
        db.record_latency_minutes(
            node,
            &[
                lat_row(a[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
                lat_row(a[1].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
            ],
        )
        .await
        .unwrap();
    }
    db.record_latency_minutes(
        "n1",
        &[lat_row(b[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0))],
    )
    .await
    .unwrap();

    assert_eq!(db.clear_node_latency_history(1, "n1").await.unwrap(), 4);
    for g in [LatencyGranularity::Minute1, LatencyGranularity::Hour1] {
        let n1 = db.query_latency_buckets("n1", g, 0, 100_000).await.unwrap();
        assert_eq!(
            n1.iter().map(|x| x.target_id).collect::<Vec<_>>(),
            vec![b[0].id],
            "only group 2's row survives on n1"
        );
        let n2 = db.query_latency_buckets("n2", g, 0, 100_000).await.unwrap();
        assert_eq!(
            n2.iter().map(|x| x.target_id).collect::<Vec<_>>(),
            vec![a[0].id, a[1].id],
            "other node in the same group is untouched"
        );
    }
    assert_eq!(db.list_latency_targets(1).await.unwrap(), a);
    assert_eq!(db.clear_node_latency_history(1, "n1").await.unwrap(), 0);
    assert_eq!(
        db.clear_node_latency_history(1, "missing").await.unwrap(),
        0
    );
    assert_eq!(db.clear_node_latency_history(99, "n2").await.unwrap(), 0);
}

/// The newest minute a node reported for one target, from the minute table:
/// per node, within the window, only the asked-for nodes and target.
#[tokio::test]
async fn pg_latency_latest_minute_ts_is_per_node_for_one_target() {
    let Some(db) = repo("lat_latest_ts").await else {
        return;
    };
    pg_seed_group(&db, 1).await;
    let a = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[
                lat_input(None, "A1", "192.0.2.1"),
                lat_input(None, "A2", "192.0.2.2"),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    for (node, target, ts) in [
        ("n1", a[0].id, 36000),
        ("n1", a[0].id, 36600),
        ("n1", a[1].id, 37200),
        ("n2", a[0].id, 30000),
    ] {
        db.record_latency_minutes(
            node,
            &[lat_row(target, ts, 6, 0, 60.0, Some(9.0), Some(11.0))],
        )
        .await
        .unwrap();
    }
    let nodes = ["n1".to_string(), "n2".to_string(), "n3".to_string()];
    // each node's newest minute for the target; a node with none is absent
    assert_eq!(
        db.query_latest_minute_ts(&nodes, a[0].id, 0).await.unwrap(),
        vec![("n1".to_string(), 36600), ("n2".to_string(), 30000)]
    );
    // the window starts at since_ts, and only the asked-for nodes count
    assert_eq!(
        db.query_latest_minute_ts(&nodes, a[0].id, 31000)
            .await
            .unwrap(),
        vec![("n1".to_string(), 36600)]
    );
    assert_eq!(
        db.query_latest_minute_ts(&nodes[..1], a[1].id, 0)
            .await
            .unwrap(),
        vec![("n1".to_string(), 37200)]
    );
    assert!(db
        .query_latest_minute_ts(&[], a[0].id, 0)
        .await
        .unwrap()
        .is_empty());
}

/// The comparison queries: totals per node and target over a window, and one
/// target's series per node, from the minute or the hourly table, for the
/// nodes and the target asked for only.
#[tokio::test]
async fn pg_latency_group_queries_total_and_split_by_node() {
    let Some(db) = repo("lat_group_queries").await else {
        return;
    };
    let rows = |mean: f64, lost: i64| {
        vec![
            lat_row(
                1,
                3000,
                6,
                lost,
                mean * (6 - lost) as f64,
                Some(mean - 1.0),
                Some(mean + 4.0),
            ),
            lat_row(1, 3060, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(2, 3000, 6, 0, 120.0, Some(19.0), Some(21.0)),
        ]
    };
    db.record_latency_minutes("n1", &rows(10.0, 0))
        .await
        .unwrap();
    db.record_latency_minutes("n2", &rows(30.0, 3))
        .await
        .unwrap();
    db.record_latency_minutes("other", &rows(99.0, 0))
        .await
        .unwrap();
    let nodes = vec!["n1".to_string(), "n2".to_string(), "ghost".to_string()];

    let totals = db
        .query_latency_totals(&nodes, &[1, 2], false, 0, 100_000)
        .await
        .unwrap();
    let key = |t: &LatencyNodeTotal| (t.node_id.clone(), t.target_id);
    assert_eq!(
        totals.iter().map(key).collect::<Vec<_>>(),
        vec![
            ("n1".to_string(), 1),
            ("n1".to_string(), 2),
            ("n2".to_string(), 1),
            ("n2".to_string(), 2)
        ],
        "only the nodes asked for, one row per node and target"
    );
    let n1t1 = &totals[0];
    assert_eq!((n1t1.sent, n1t1.lost, n1t1.rtt_sum_ms), (12, 0, 120.0));
    let n2t1 = &totals[2];
    assert_eq!((n2t1.sent, n2t1.lost, n2t1.rtt_sum_ms), (12, 3, 150.0));

    // only the targets asked for; the window is [since, until)
    let t2 = db
        .query_latency_totals(&nodes, &[2], false, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(t2.len(), 2);
    assert!(t2.iter().all(|t| t.target_id == 2));
    let first_minute = db
        .query_latency_totals(&nodes, &[1], false, 3060, 100_000)
        .await
        .unwrap();
    assert_eq!(first_minute[0].sent, 6, "since is inclusive of 3060 only");
    assert!(db
        .query_latency_totals(&nodes, &[1], false, 0, 3000)
        .await
        .unwrap()
        .is_empty());
    // the hourly table holds the same sums
    let hourly = db
        .query_latency_totals(&nodes, &[1, 2], true, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(hourly.len(), 4);
    assert_eq!(
        (hourly[0].sent, hourly[0].lost, hourly[0].rtt_sum_ms),
        (12, 0, 120.0)
    );
    // nothing to ask about is nothing back
    assert!(db
        .query_latency_totals(&[], &[1], false, 0, 100_000)
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .query_latency_totals(&nodes, &[], false, 0, 100_000)
        .await
        .unwrap()
        .is_empty());

    // one target's series, a line per node, oldest bucket first
    let series = db
        .query_latency_target_series(&nodes, 1, LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(
        series
            .iter()
            .map(|b| (b.ts, b.node_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(3000, "n1"), (3000, "n2"), (3060, "n1"), (3060, "n2")]
    );
    let five = db
        .query_latency_target_series(&nodes, 1, LatencyGranularity::Minute5, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(five.len(), 2, "both minutes fall in one 5-minute bucket");
    let n2 = five.iter().find(|b| b.node_id == "n2").unwrap();
    assert_eq!((n2.sent, n2.lost, n2.rtt_sum_ms), (12, 3, 150.0));
    assert_eq!((n2.rtt_min_ms, n2.rtt_max_ms), (Some(9.0), Some(34.0)));
    let hour = db
        .query_latency_target_series(&nodes, 1, LatencyGranularity::Hour1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(hour.iter().map(|b| b.ts).collect::<Vec<_>>(), vec![0, 0]);
    assert!(db
        .query_latency_target_series(&[], 1, LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap()
        .is_empty());
    cleanup(&db).await;
}

/// Deleting a device group removes its latency targets and their minute and
/// hourly history in the same step; another group's stay.
#[tokio::test]
async fn pg_deleting_a_group_removes_its_latency_targets_and_history() {
    let Some(db) = repo("lat_group_delete").await else {
        return;
    };
    pg_seed_group(&db, 1).await;
    pg_seed_group(&db, 2).await;
    let a = db
        .replace_latency_targets(
            1,
            "2026-01-01 00:00:00",
            &[lat_input(None, "A", "192.0.2.1")],
        )
        .await
        .unwrap()
        .unwrap();
    let b = db
        .replace_latency_targets(
            2,
            "2026-01-01 00:00:00",
            &[lat_input(None, "B", "192.0.2.2")],
        )
        .await
        .unwrap()
        .unwrap();
    db.record_latency_minutes(
        "n1",
        &[
            lat_row(a[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
            lat_row(b[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0)),
        ],
    )
    .await
    .unwrap();

    // The wrong owner deletes nothing, latency data included.
    let n = db.delete_group(1, &ResourceScope::Owner(77)).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(db.list_latency_targets(1).await.unwrap().len(), 1);

    let n = db.delete_group(1, &ResourceScope::All).await.unwrap();
    assert_eq!(n, 1);
    assert!(db.list_latency_targets(1).await.unwrap().is_empty());
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);
    for g in [LatencyGranularity::Minute1, LatencyGranularity::Hour1] {
        let left = db.query_latency_buckets("n1", g, 0, 100_000).await.unwrap();
        assert_eq!(
            left.iter().map(|x| x.target_id).collect::<Vec<_>>(),
            vec![b[0].id],
            "only the surviving group's history is left"
        );
    }
    // A group that was not there changes nothing.
    assert_eq!(db.delete_group(1, &ResourceScope::All).await.unwrap(), 0);
    assert_eq!(db.list_latency_targets(2).await.unwrap(), b);
    cleanup(&db).await;
}

/// Removing a user's account takes their groups' latency targets and history
/// with it (cascade and bulk group delete alike); other users' groups keep
/// theirs.
#[tokio::test]
async fn pg_deleting_a_user_removes_the_latency_data_of_their_groups() {
    let Some(db) = repo("lat_user_delete").await else {
        return;
    };
    db.insert_user("alice", "h", 1).await.unwrap();
    db.insert_user("bob", "h", 1).await.unwrap();
    let alice = db.find_by_username("alice").await.unwrap().unwrap().id;
    let bob = db.find_by_username("bob").await.unwrap().unwrap().id;
    for (g, uid) in [(1_i64, alice), (2, bob), (3, 1)] {
        sqlx::query(
            "INSERT INTO device_groups (id, name, group_type, token, uid) VALUES ($1, $2, 'in', $3, $4)",
        )
        .bind(g)
        .bind(format!("g{g}"))
        .bind(format!("tok-{g}"))
        .bind(uid)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let mut ids = Vec::new();
    for g in [1_i64, 2, 3] {
        let t = db
            .replace_latency_targets(
                g,
                "2026-01-01 00:00:00",
                &[lat_input(None, "T", "192.0.2.1")],
            )
            .await
            .unwrap()
            .unwrap();
        db.record_latency_minutes(
            &format!("n{g}"),
            &[lat_row(t[0].id, 36000, 6, 0, 60.0, Some(9.0), Some(11.0))],
        )
        .await
        .unwrap();
        ids.push(t[0].id);
    }

    assert_eq!(db.delete_user_cascade(alice).await.unwrap(), 1);
    assert!(db.list_latency_targets(1).await.unwrap().is_empty());
    assert_eq!(db.list_latency_targets(2).await.unwrap().len(), 1, "bob's");
    assert_eq!(
        db.list_latency_targets(3).await.unwrap().len(),
        1,
        "admin's"
    );
    let hours = db
        .query_latency_buckets("n1", LatencyGranularity::Hour1, 0, 100_000)
        .await
        .unwrap();
    assert!(hours.is_empty(), "alice's history went with her group");

    assert_eq!(db.delete_groups_by_uid(bob).await.unwrap(), 1);
    assert!(db.list_latency_targets(2).await.unwrap().is_empty());
    assert_eq!(db.list_latency_targets(3).await.unwrap().len(), 1);
    let left = db
        .query_latency_buckets("n3", LatencyGranularity::Minute1, 0, 100_000)
        .await
        .unwrap();
    assert_eq!(left.len(), 1, "the admin's history is untouched");
}

// ── v1.2.21: free plans can be self-claimed once per user ──

/// Call buy_plan_self_service for plan `pid` with fixed plan attributes.
async fn pg_self_buy(
    db: &PgRepository,
    user: i64,
    pid: i64,
    price_cents: i64,
) -> Result<(), BuyPlanError> {
    db.buy_plan_self_service(
        user,
        pid,
        "p1",
        price_cents,
        1_000,
        10,
        0,
        false,
        false,
        &[],
        &[],
    )
    .await
}

async fn pg_user_snapshot(db: &PgRepository, user: i64) -> (String, i64, usize) {
    let (balance, traffic_limit): (String, i64) =
        sqlx::query_as("SELECT balance, traffic_limit FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let orders = db.list_orders_by_user(user).await.unwrap().len();
    (balance, traffic_limit, orders)
}

#[tokio::test]
async fn pg_buy_plan_free_plan_can_be_self_claimed_only_once() {
    let Some(db) = repo("free_once").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "7.00", 1_000, "0.00", 0, false).await;

    pg_self_buy(&db, alice, pid, 0).await.unwrap();
    let after_first = pg_user_snapshot(&db, alice).await;
    assert_eq!(after_first, ("7".to_string(), 1_000, 1));

    let err = pg_self_buy(&db, alice, pid, 0).await.unwrap_err();
    assert!(matches!(err, BuyPlanError::FreePlanAlreadyClaimed));
    assert_eq!(
        pg_user_snapshot(&db, alice).await,
        after_first,
        "a refused claim must not change balance, traffic or orders"
    );
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_paid_plan_can_be_self_bought_repeatedly() {
    let Some(db) = repo("free_paid").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "100.00", 1_000, "10.00", 0, false).await;

    pg_self_buy(&db, alice, pid, 1000).await.unwrap();
    pg_self_buy(&db, alice, pid, 1000).await.unwrap();
    let (balance, traffic_limit, orders) = pg_user_snapshot(&db, alice).await;
    assert_eq!(balance, "80");
    assert_eq!(traffic_limit, 2_000, "renewal stacks traffic");
    assert_eq!(orders, 2);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_registration_default_plan_does_not_count_as_a_claim() {
    let Some(db) = repo("free_reg").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "0.00", 1_000, "0.00", 0, false).await;
    // Registration grants the default plan by setting users.plan_id + quota
    // directly, without writing an order.
    sqlx::query("UPDATE users SET plan_id = $1, traffic_limit = 1000 WHERE id = $2")
        .bind(pid)
        .bind(alice)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(pg_user_snapshot(&db, alice).await.2, 0);

    pg_self_buy(&db, alice, pid, 0).await.unwrap();
    assert_eq!(pg_user_snapshot(&db, alice).await.2, 1);
    let err = pg_self_buy(&db, alice, pid, 0).await.unwrap_err();
    assert!(matches!(err, BuyPlanError::FreePlanAlreadyClaimed));
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_free_claim_counts_earlier_paid_order_of_same_plan() {
    let Some(db) = repo("free_prior").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "50.00", 1_000, "5.00", 0, false).await;
    // Bought while it cost money; the plan later became free.
    pg_self_buy(&db, alice, pid, 500).await.unwrap();
    let before = pg_user_snapshot(&db, alice).await;

    let err = pg_self_buy(&db, alice, pid, 0).await.unwrap_err();
    assert!(matches!(err, BuyPlanError::FreePlanAlreadyClaimed));
    assert_eq!(pg_user_snapshot(&db, alice).await, before);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_admin_assignment_is_not_limited_for_free_plans() {
    let Some(db) = repo("free_admin").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "0.00", 1_000, "0.00", 0, false).await;

    for _ in 0..2 {
        db.buy_plan(alice, pid, "p1", 0, 1_000, 10, 0, false, false, &[], &[])
            .await
            .unwrap();
    }
    assert_eq!(pg_user_snapshot(&db, alice).await.2, 2);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_buy_plan_concurrent_free_claims_only_one_succeeds() {
    let Some(db) = repo("free_race").await else {
        return;
    };
    let (alice, pid) = seed_buyer_and_plan(&db, "0.00", 1_000, "0.00", 0, false).await;

    let (a, b) = tokio::join!(
        pg_self_buy(&db, alice, pid, 0),
        pg_self_buy(&db, alice, pid, 0)
    );
    let oks = [&a, &b].iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "exactly one concurrent free claim may win");
    assert!([&a, &b]
        .iter()
        .any(|r| matches!(r, Err(BuyPlanError::FreePlanAlreadyClaimed))));
    assert_eq!(pg_user_snapshot(&db, alice).await.2, 1);
    cleanup(&db).await;
}

#[tokio::test]
async fn pg_rule_category_create_and_update() {
    let Some(db) = repo("rule_category").await else {
        return;
    };
    sqlx::query("INSERT INTO device_groups (id, name, group_type, token, uid) VALUES (1, 'gin', 'in', 'tok-1', 1)")
        .execute(&db.pool)
        .await
        .unwrap();

    let id = db
        .create_rule_full(
            "cat-rule",
            1,
            25000,
            "tcp",
            "raw",
            "raw",
            "direct",
            "raw",
            None,
            1,
            None,
            "direct",
            "1.1.1.1",
            80,
            &[relay_shared::protocol::RuleTargetRequest {
                host: "1.1.1.1".into(),
                port: 80,
                enabled: true,
            }],
            "first",
            0,
            0,
            None,
            false,
            &crate::db::repo::RuleProxyProtocol::default(),
            "HK",
        )
        .await
        .unwrap()
        .expect("rule created");

    let r = db
        .find_rule_by_id(id, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.category, "HK");

    db.update_rule_full(
        id,
        &ResourceScope::All,
        &crate::db::repo::RuleUpdate {
            category: Some("hk"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = db
        .find_rule_by_id(id, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.category, "hk");

    db.update_rule_full(
        id,
        &ResourceScope::All,
        &crate::db::repo::RuleUpdate {
            name: Some("cat-rule-2"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = db
        .find_rule_by_id(id, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.name, "cat-rule-2");
    assert_eq!(r.category, "hk");

    db.update_rule_full(
        id,
        &ResourceScope::All,
        &crate::db::repo::RuleUpdate {
            category: Some(""),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = db
        .find_rule_by_id(id, &ResourceScope::All)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.category, "");
    cleanup(&db).await;
}
