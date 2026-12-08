use super::{err, UserPublic};
use crate::api::middleware::AdminOnly;
use crate::api::AppState;
use crate::db::repo::BuyPlanError;
use crate::service::password::PasswordValidationError;
use crate::service::users::CreateUserError;
use axum::{
    extract::{Path, State},
    Json,
};
use relay_shared::protocol::{
    AdminBuyPlanRequest, AdminSetUserPlanRequest, ApiResponse, UpdateUserRequest,
};
// === Users ===
pub async fn list_users(
    _admin: AdminOnly,
    State(state): State<AppState>,
) -> Json<ApiResponse<Vec<UserPublic>>> {
    // SELECT * is safe here — UserPublic has no `password` field, so sqlx
    // simply ignores that column. The hash never reaches the API response.
    match state.db.list_users_public().await {
        Ok(users) => Json(ApiResponse::success(users)),
        Err(e) => {
            tracing::error!("list_users: db error: {}", e);
            Json(err(500, "数据库错误"))
        }
    }
}

/// Admin creates a NON-ADMIN user. Per the v0.4.4 two-tier model, admins can
/// only create regular users (never other admins) — `insert_user` always writes
/// admin=false (the schema default), so privilege escalation is impossible here.
/// The admin supplies the username + initial password.
#[derive(Debug, serde::Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
}

pub async fn create_user(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Json(req): Json<CreateUserRequest>,
) -> Json<ApiResponse<()>> {
    match crate::service::users::create_user(state.db.as_ref(), &req.username, &req.password).await
    {
        Ok(()) => {
            tracing::info!(
                action = "create_user",
                actor_admin_id = _admin.user_id,
                "admin created user {:?}",
                req.username
            );
            crate::service::audit::record(
                &state,
                Some(_admin.user_id),
                "create_user",
                "user",
                &req.username,
                "",
            )
            .await;
            Json(ApiResponse::success(()))
        }
        Err(CreateUserError::InvalidUsername) => Json(err(
            400,
            "Username must be 1-64 chars, ASCII letters/digits/underscore only",
        )),
        Err(CreateUserError::Password(PasswordValidationError::TooShort)) => {
            Json(err(400, "密码至少8个字符"))
        }
        Err(CreateUserError::Password(PasswordValidationError::TooLong)) => {
            Json(err(400, "密码最多72字节"))
        }
        Err(CreateUserError::Hash(e)) => Json(err(500, format!("Failed to hash password: {}", e))),
        Err(CreateUserError::DuplicateUsername) => Json(err(409, "用户名已存在")),
        Err(CreateUserError::DefaultPlanMissing) => {
            tracing::error!(
                "create_user: plan 1 and the registration default plan are both missing; no user created"
            );
            Json(err(
                500,
                "没有可用的默认套餐：1 号套餐已删除，且「注册默认套餐」也不存在。请先在系统设置里选择一个注册默认套餐。",
            ))
        }
        Err(CreateUserError::Database(e)) => {
            tracing::error!("create_user: insert failed for {:?}: {}", req.username, e);
            Json(err(500, "数据库错误"))
        }
    }
}

pub async fn delete_user(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Json<ApiResponse<()>> {
    // Check the target first. Admin users are protected, and their associated
    // rules/groups must be protected too — do not clean anything up until the
    // target is known to be a deletable non-admin user.
    let is_admin = match state.db.is_admin(id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("delete_user {}: is_admin lookup failed: {}", id, e);
            return Json(err(500, "数据库错误"));
        }
    };
    // Also need to confirm the row exists (is_admin returns false for both
    // "non-admin exists" and "doesn't exist" — distinguish via exists_by_id).
    let exists = match state.db.exists_by_id(id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("delete_user {}: exists lookup failed: {}", id, e);
            return Json(err(500, "数据库错误"));
        }
    };
    if !exists || is_admin {
        return Json(err(404, "用户不存在（或为管理员，无法删除）"));
    }

    // Read the target's name BEFORE the cascade — after it, the row is gone and
    // the audit entry could only say "user 47", which is not an answer to
    // "who deleted zhangsan".
    let target_name = match crate::db::repo::UserRepository::find_by_id(state.db.as_ref(), id).await
    {
        Ok(Some(u)) => u.username,
        _ => String::new(),
    };

    // Atomic cascade delete: removes the user's rules, tunnel_profiles and
    // device_groups, then the user row itself, all in ONE transaction with the
    // admin guard baked in. Returns 0 (and rolls back) if the target is an admin
    // or no longer exists — so we never leave a half-deleted account.
    match state.db.delete_user_cascade(id).await {
        Ok(0) => Json(err(404, "用户不存在（或为管理员，无法删除）")),
        Ok(_) => {
            tracing::warn!(
                action = "delete_user",
                target_user_id = id,
                actor_admin_id = _admin.user_id,
                "destructive admin op"
            );
            crate::service::audit::record(
                &state,
                Some(_admin.user_id),
                "delete_user",
                "user",
                id,
                &target_name,
            )
            .await;
            state
                .node_connections
                .broadcast_all(r#"{"type":"config_changed"}"#)
                .await;
            Json(ApiResponse::success(()))
        }
        Err(e) => {
            tracing::error!("delete_user {}: cascade delete failed: {}", id, e);
            Json(err(500, "数据库错误"))
        }
    }
}

// === Update user (v0.3.4) ===
/// Admin edits a user's quota / balance / ban status. Deliberately cannot
/// change password, admin role, or id (see UpdateUserRequest doc).
pub async fn update_user(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateUserRequest>,
) -> Json<ApiResponse<()>> {
    // v1.0.7: device-group authorization (all_device_groups / device_group_ids)
    // is handled ALONGSIDE the other fields (not early-return, which would drop
    // any balance/quota/banned submitted in the same request). All fields
    // optional — if nothing provided, bail early.
    if req.balance.is_none()
        && req.max_rules.is_none()
        && req.traffic_limit.is_none()
        && req.banned.is_none()
        && req.suspended.is_none()
        && req.all_device_groups.is_none()
        && req.device_group_ids.is_none()
    {
        return Json(err(400, "无需要更新的字段"));
    }

    // Clamp numeric inputs to sane ranges (prevent overflow / absurd values).
    if let Some(mr) = req.max_rules {
        if !(0..=100_000).contains(&mr) {
            return Json(err(400, "max_rules 必须在 0 到 100000 之间"));
        }
    }
    if let Some(tl) = req.traffic_limit {
        if tl < 0 {
            return Json(err(400, "流量限制必须为非负数"));
        }
    }

    // v0.3.5: balance is still a TEXT column but admins can now edit it via
    // this endpoint. Validate the input shape strictly (non-negative decimal,
    // ≤ 2 fraction digits, ≤ 9999999999.99) and store the canonical form so
    // every row in the DB looks the same regardless of what the caller typed.
    // The check happens before we touch the SQL builder so a rejected value
    // never reaches the DB.
    let canonical_balance: Option<String> = match req.balance.as_deref() {
        None => None,
        Some(raw) => match relay_shared::money::parse_balance(raw) {
            Ok(c) => Some(c),
            Err(reason) => return Json(err(400, reason)),
        },
    };

    // Cannot ban an admin user (privilege protection).
    if req.banned == Some(true) {
        let is_admin = match state.db.is_admin(id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("update_user {}: is_admin lookup failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        };
        if is_admin {
            return Json(err(400, "无法封禁管理员用户"));
        }
    }

    // v1.0.8: cannot suspend an admin user either (same privilege protection).
    if req.suspended == Some(true) {
        let is_admin = match state.db.is_admin(id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("update_user {}: is_admin lookup failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        };
        if is_admin {
            return Json(err(400, "无法暂停管理员用户"));
        }
    }

    // v1.0.4: apply field updates only when field-update args are present
    // (a group_id-only request must NOT hit update_user_fields, whose all-None
    // UPDATE would return 0 rows and be misread as "User not found").
    let has_field_update = req.balance.is_some()
        || req.max_rules.is_some()
        || req.traffic_limit.is_some()
        || req.banned.is_some()
        || req.suspended.is_some();

    if has_field_update {
        match state
            .db
            .update_user_fields(
                id,
                canonical_balance.as_deref(),
                req.max_rules,
                req.traffic_limit,
                req.banned,
                req.suspended,
            )
            .await
        {
            Ok(0) => return Json(err(404, "用户不存在")),
            Ok(_) => {
                if let Some(banned) = req.banned {
                    tracing::warn!(
                        action = if banned { "ban_user" } else { "unban_user" },
                        target_user_id = id,
                        actor_admin_id = _admin.user_id,
                        "destructive admin op"
                    );
                }
                if let Some(suspended) = req.suspended {
                    tracing::warn!(
                        action = if suspended {
                            "suspend_user"
                        } else {
                            "unsuspend_user"
                        },
                        target_user_id = id,
                        actor_admin_id = _admin.user_id,
                        "admin op"
                    );
                }
            }
            Err(e) => {
                tracing::error!("update_user {}: update_user_fields failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        }
    }

    // v1.0.7: device-group authorization change. The per-user all_device_groups
    // flag and/or the explicit device-group assignments are applied here. After
    // re-authorizing, pause any of the user's rules whose inbound group is no
    // longer allowed — the rules + their data are kept so an admin can
    // re-authorize and resume. (The flag is left alone for admins, who are
    // always all-allowed.) v1.2.12: all of it is one transaction, so a failure
    // part-way can no longer leave a revoked group's rules running.
    if req.all_device_groups.is_some() || req.device_group_ids.is_some() {
        match state
            .db
            .update_user_authorization(id, req.all_device_groups, req.device_group_ids.as_deref())
            .await
        {
            Ok(n) if n > 0 => {
                tracing::warn!(
                    "update_user {}: paused {} rule(s) outside new authorization",
                    id,
                    n
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!("update_user {}: authorization change failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        }
    }

    let mut audit_parts = Vec::new();
    if let Some(ref b) = canonical_balance {
        audit_parts.push(format!("余额={b}"));
    }
    if let Some(mr) = req.max_rules {
        audit_parts.push(format!("最大规则数={mr}"));
    }
    if let Some(tl) = req.traffic_limit {
        audit_parts.push(format!("流量限额={tl}"));
    }
    if let Some(banned) = req.banned {
        audit_parts.push(if banned {
            "封禁".into()
        } else {
            "解封".into()
        });
    }
    if let Some(suspended) = req.suspended {
        audit_parts.push(if suspended {
            "暂停".into()
        } else {
            "恢复".into()
        });
    }
    if req.all_device_groups.is_some() || req.device_group_ids.is_some() {
        audit_parts.push("更新设备组授权".into());
    }
    crate::service::audit::record(
        &state,
        Some(_admin.user_id),
        "update_user",
        "user",
        id,
        &audit_parts.join(" / "),
    )
    .await;

    // A field update (ban) or an authorization change (pause) both alter what
    // nodes should forward, so refresh node config once at the end.
    state
        .node_connections
        .broadcast_all(r#"{"type":"config_changed"}"#)
        .await;
    Json(ApiResponse::success(()))
}

// === v1.0.7: per-user device-group authorization ===

/// A user's current device-group authorization, for preloading the admin
/// editor. `all_device_groups` short-circuits `device_group_ids` (when true the
/// user may use every group regardless of the explicit list).
#[derive(Debug, serde::Serialize)]
pub struct UserDeviceGroups {
    pub all_device_groups: bool,
    pub device_group_ids: Vec<i64>,
}

/// GET /users/{id}/device-groups — the explicit assignments + the all flag.
/// Updates go through PUT /users/{id} (update_user).
pub async fn get_user_device_groups(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Json<ApiResponse<UserDeviceGroups>> {
    let all_device_groups =
        match crate::db::repo::UserRepository::find_by_id(state.db.as_ref(), id).await {
            Ok(Some(u)) => u.all_device_groups,
            Ok(None) => return Json(err(404, "用户不存在")),
            Err(e) => {
                tracing::error!("get_user_device_groups {}: find_by_id failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        };
    let device_group_ids = match state.db.list_user_device_groups(id).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!("get_user_device_groups {}: list failed: {}", id, e);
            return Json(err(500, "数据库错误"));
        }
    };
    Json(ApiResponse::success(UserDeviceGroups {
        all_device_groups,
        device_group_ids,
    }))
}

// === v1.0.7: admin manages a user's plan ===

/// POST /admin/users/{id}/buy-plan — admin assigns a plan to a user, charging
/// the user's balance per the normal purchase rules (same atomic transaction as
/// the self-service shop). Unlike the shop, hidden plans ARE purchasable here
/// (an admin may grant an unlisted plan). Admin targets are rejected (a plan on
/// an admin account is meaningless).
pub async fn admin_buy_plan_for_user(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<AdminBuyPlanRequest>,
) -> Json<ApiResponse<()>> {
    // Target must exist and be a non-admin.
    match crate::db::repo::UserRepository::find_by_id(state.db.as_ref(), id).await {
        Ok(Some(u)) if u.admin => return Json(err(400, "无法给管理员用户分配套餐")),
        Ok(Some(_)) => {}
        Ok(None) => return Json(err(404, "用户不存在")),
        Err(e) => {
            tracing::error!("admin_buy_plan_for_user {}: find_by_id failed: {}", id, e);
            return Json(err(500, "数据库错误"));
        }
    }

    let plan = match state.db.find_plan_by_id(req.plan_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return Json(err(404, "套餐不存在")),
        Err(e) => {
            tracing::error!("admin_buy_plan_for_user: plan lookup failed: {}", e);
            return Json(err(500, "数据库错误"));
        }
    };
    if plan.plan_type == "time" && plan.duration_days <= 0 {
        return Json(err(400, "该套餐无有效时长"));
    }

    let price_cents = match relay_shared::money::balance_to_cents(&plan.price) {
        Some(c) => c,
        None => {
            tracing::error!(
                "admin_buy_plan_for_user: plan {} has non-canonical price {:?}",
                plan.id,
                plan.price
            );
            return Json(err(500, "数据库错误"));
        }
    };

    let duration_days = if plan.plan_type == "time" {
        plan.duration_days
    } else {
        0
    };

    let device_group_ids = if plan.grant_all_groups {
        Vec::new()
    } else {
        match state.db.list_plan_device_groups(plan.id).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(
                    "admin_buy_plan_for_user: list_plan_device_groups failed: {}",
                    e
                );
                return Json(err(500, "数据库错误"));
            }
        }
    };

    // v1.0.8: compute the new authorized set (mirrors shop.rs buy_plan).
    let new_authorized_group_ids: Vec<i64> = if plan.grant_all_groups {
        match state.db.list_all_inbound_group_ids().await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(
                    "admin_buy_plan_for_user {}: list_all_inbound_group_ids failed: {}",
                    id,
                    e
                );
                return Json(err(500, "数据库错误"));
            }
        }
    } else {
        device_group_ids.clone()
    };

    match state
        .db
        .buy_plan(
            id,
            plan.id,
            &plan.name,
            price_cents,
            plan.traffic,
            plan.max_rules,
            duration_days,
            plan.reset_traffic,
            plan.grant_all_groups,
            &device_group_ids,
            &new_authorized_group_ids,
        )
        .await
    {
        Ok(()) => {
            tracing::info!(
                action = "admin_buy_plan_for_user",
                target_user_id = id,
                actor_admin_id = _admin.user_id,
                plan_id = plan.id,
                "admin assigned plan to user"
            );
            crate::service::audit::record(
                &state,
                Some(_admin.user_id),
                "admin_buy_plan",
                "user",
                id,
                &format!("套餐 {}", plan.name),
            )
            .await;
            state
                .node_connections
                .broadcast_all(r#"{"type":"config_changed"}"#)
                .await;
            Json(ApiResponse::success(()))
        }
        Err(BuyPlanError::InsufficientBalance) => Json(err(400, "余额不足")),
        // Admin assignment is not limited, so this cannot occur; map it anyway.
        Err(BuyPlanError::FreePlanAlreadyClaimed) => Json(err(409, "免费套餐每人只能领取一次")),
        Err(BuyPlanError::Database(e)) => {
            tracing::error!("admin_buy_plan_for_user {}: db error: {}", id, e);
            Json(err(500, "数据库错误"))
        }
    }
}

/// PUT /admin/users/{id}/plan — admin edits a user's plan association + expiry
/// WITHOUT charging. Used to remove a plan (clear=true → both NULL) or adjust
/// the expiry (clear=false → only plan_expire_at is written, plan_id is left
/// alone, where a null plan_expire_at means "never expires"). Admin targets
/// are rejected (the UPDATE also guards WHERE admin=false).
pub async fn admin_set_user_plan(
    _admin: AdminOnly,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<AdminSetUserPlanRequest>,
) -> Json<ApiResponse<()>> {
    // v1.0.9: the clear path (remove plan) is now ONE atomic op — null the
    // plan, revoke device-group authorization, and system-pause the user's
    // rules together, so a mid-operation failure can't leave a half-revoked
    // user. The non-clear path writes only the new expiry (None = no expiry);
    // it must not write plan_id, or a plan the user bought a moment ago would
    // be reverted to the one read here.
    if req.clear {
        match state.db.clear_user_plan(id).await {
            Ok(0) => return Json(err(404, "用户不存在（或为管理员）")),
            Ok(_) => {}
            Err(e) => {
                tracing::error!("admin_set_user_plan {}: clear_user_plan failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        }
    } else {
        // v1.2.12: expiry is compared as TEXT, so only the canonical form may
        // be stored (see service::timestamps) — a value that merely parses,
        // like `2026-9-1 00:00:00`, sorted after the rest of the month.
        let expire = match req.plan_expire_at.as_deref() {
            None => None,
            Some(raw) => match crate::service::timestamps::canonical_utc(raw) {
                Some(v) => Some(v),
                None => return Json(err(400, "到期时间格式应为 YYYY-MM-DD HH:MM:SS (UTC)")),
            },
        };
        // Read only to tell "is an admin" (400) from "no such user" (404); the
        // UPDATE below re-checks `admin = 0` and the row itself, so a change
        // between the two cannot slip through.
        match crate::db::repo::UserRepository::find_by_id(state.db.as_ref(), id).await {
            Ok(Some(u)) if u.admin => return Json(err(400, "无法修改管理员用户的套餐")),
            Ok(Some(_)) => {}
            Ok(None) => return Json(err(404, "用户不存在")),
            Err(e) => {
                tracing::error!("admin_set_user_plan {}: find_by_id failed: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        }
        match state.db.admin_set_user_plan_expiry(id, expire).await {
            Ok(0) => return Json(err(404, "用户不存在（或为管理员）")),
            Ok(_) => {}
            Err(e) => {
                tracing::error!("admin_set_user_plan {}: db error: {}", id, e);
                return Json(err(500, "数据库错误"));
            }
        }
    }

    tracing::info!(
        action = "admin_set_user_plan",
        target_user_id = id,
        actor_admin_id = _admin.user_id,
        "admin edited user plan (clear={})",
        req.clear
    );
    crate::service::audit::record(
        &state,
        Some(_admin.user_id),
        "admin_set_plan",
        "user",
        id,
        if req.clear {
            "移除套餐"
        } else {
            "调整到期时间"
        },
    )
    .await;
    // Expiry / authorization changes feed list_active_for_config — refresh nodes.
    state
        .node_connections
        .broadcast_all(r#"{"type":"config_changed"}"#)
        .await;
    Json(ApiResponse::success(()))
}
