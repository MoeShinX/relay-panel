use crate::db::error::DbError;
use crate::db::repo::Repository;
use crate::service::password::{hash_password, validate_password, PasswordValidationError};

pub const DEFAULT_ADMIN_CREATED_USER_PLAN_ID: i64 = 1;

#[derive(Debug)]
pub enum CreateUserError {
    InvalidUsername,
    Password(PasswordValidationError),
    Hash(String),
    DuplicateUsername,
    DefaultPlanMissing,
    Database(DbError),
}

impl PartialEq for CreateUserError {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::InvalidUsername, Self::InvalidUsername)
                | (
                    Self::Password(PasswordValidationError::TooShort),
                    Self::Password(PasswordValidationError::TooShort)
                )
                | (
                    Self::Password(PasswordValidationError::TooLong),
                    Self::Password(PasswordValidationError::TooLong)
                )
                | (Self::DuplicateUsername, Self::DuplicateUsername)
                | (Self::DefaultPlanMissing, Self::DefaultPlanMissing)
        )
    }
}

impl Eq for CreateUserError {}

pub fn validate_username(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= 64
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub async fn create_user(
    db: &dyn Repository,
    username: &str,
    password: &str,
) -> Result<(), CreateUserError> {
    if !validate_username(username) {
        return Err(CreateUserError::InvalidUsername);
    }
    validate_password(password).map_err(CreateUserError::Password)?;

    let hashed = hash_password(password).map_err(|e| CreateUserError::Hash(e.to_string()))?;

    // Plan 1 first, as always. v1.3.8: plan 1 can be deleted once nothing
    // references it, which used to break "Add user" for good; fall back to the
    // public-registration default plan, which cannot be deleted while it is
    // the default.
    let inserted = |plan_id: i64| {
        let hashed = &hashed;
        async move {
            match db.insert_user_from_plan(username, hashed, plan_id).await {
                Ok(1) => Ok(true),
                Ok(_) => Ok(false), // that plan does not exist
                Err(DbError::UniqueViolation) => Err(CreateUserError::DuplicateUsername),
                Err(e) => Err(CreateUserError::Database(e)),
            }
        }
    };
    if inserted(DEFAULT_ADMIN_CREATED_USER_PLAN_ID).await? {
        return Ok(());
    }
    let fallback = crate::service::settings::get_registration_settings(db)
        .await
        .map_err(CreateUserError::Database)?
        .default_registration_plan_id;
    if fallback != DEFAULT_ADMIN_CREATED_USER_PLAN_ID && inserted(fallback).await? {
        return Ok(());
    }
    Err(CreateUserError::DefaultPlanMissing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_validation_matches_admin_create_policy() {
        assert!(validate_username("alice_123"));
        assert!(validate_username(&"a".repeat(64)));
        assert!(!validate_username(""));
        assert!(!validate_username(&"a".repeat(65)));
        assert!(!validate_username("bad name"));
        assert!(!validate_username("bad-name"));
        assert!(!validate_username("中文"));
    }
}
