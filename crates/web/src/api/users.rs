//! User management and credential storage endpoints.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use reposync_core::models::AuthSource;

use crate::api::auth::validate_session_with_role;
use crate::api::status::AppError;
use crate::AppState;

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub password: String,
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "user".to_string()
}

#[derive(Deserialize)]
pub struct UpdateUserRequest {
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub role: Option<String>,
    pub enabled: Option<bool>,
    pub password: Option<String>,
    /// Administrators only, and only `"local"`, together with `password`:
    /// turns a directory account into a local one with that new password.
    pub auth_source: Option<String>,
}

#[derive(Serialize)]
struct UserResponse {
    id: String,
    username: String,
    display_name: String,
    email: String,
    role: String,
    enabled: bool,
    /// `"ldap"`: signs in with the directory password. `"local"`: with the
    /// password stored here.
    auth_source: AuthSource,
    created_at: String,
    updated_at: String,
}

impl From<reposync_core::models::User> for UserResponse {
    fn from(u: reposync_core::models::User) -> Self {
        Self {
            id: u.id,
            username: u.username,
            display_name: u.display_name,
            email: u.email,
            role: u.role,
            enabled: u.enabled,
            auth_source: u.auth_source,
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}

#[derive(Deserialize)]
pub struct CreateCredentialRequest {
    pub service: String,
    pub server_url: String,
    pub username: String,
    pub value: String,
}

#[derive(Serialize)]
struct CredentialSummary {
    id: String,
    service: String,
    server_url: String,
    username: String,
    created_at: String,
    updated_at: String,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/users", get(list_users))
        .route("/api/users", post(create_user))
        .route("/api/users/:id", get(get_user))
        .route("/api/users/:id", put(update_user))
        .route("/api/users/:id", delete(disable_user))
        .route("/api/users/:id/credentials", get(list_credentials))
        .route("/api/users/:id/credentials", post(create_credential))
        .route(
            "/api/users/:id/credentials/:cred_id",
            delete(delete_credential),
        )
        // LDAP administration
        .route("/api/admin/ldap", get(get_ldap_config))
        .route("/api/admin/ldap", put(save_ldap_config))
        .route("/api/admin/ldap/test", post(test_ldap_connection))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn list_users(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<UserResponse>>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let db = &state.db;

    let users = db
        .list_users()
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    Ok(Json(users.into_iter().map(UserResponse::from).collect()))
}

async fn create_user(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<CreateUserRequest>,
) -> Result<Json<UserResponse>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    if body.username.is_empty() {
        return Err(AppError::BadRequest("username is required".into()));
    }
    if body.password.is_empty() {
        return Err(AppError::BadRequest("password is required".into()));
    }
    if body.password.len() < 8 {
        return Err(AppError::BadRequest(
            "password must be at least 8 characters".into(),
        ));
    }
    if body.password.len() > 72 {
        return Err(AppError::BadRequest(
            "password must not exceed 72 characters".into(),
        ));
    }
    if !matches!(body.role.as_str(), "admin" | "user") {
        return Err(AppError::BadRequest(
            "role must be 'admin' or 'user'".into(),
        ));
    }

    // One name is one account, whatever its case: the directory does not
    // tell `Bob` from `bob`, so a local `Bob` beside a directory `bob` would
    // be a second password for the same person.
    if let Some(existing) = state
        .db
        .get_user_by_username_ignore_case(&body.username)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
    {
        return Err(AppError::Conflict(match existing.auth_source {
            AuthSource::Ldap => format!(
                "a directory account named '{}' already exists; it signs in with the directory password",
                existing.username
            ),
            AuthSource::Local => format!("a user named '{}' already exists", existing.username),
        }));
    }

    let password_hash = reposync_core::crypto::hash_password(&body.password)
        .map_err(|e| AppError::Internal(format!("password hashing error: {}", e)))?;

    let now = Utc::now().to_rfc3339();
    let user = reposync_core::models::User {
        id: Uuid::new_v4().to_string(),
        username: body.username,
        display_name: body.display_name,
        email: body.email,
        password_hash,
        auth_source: AuthSource::Local,
        role: body.role,
        enabled: true,
        created_at: now.clone(),
        updated_at: now,
    };

    let db = &state.db;

    db.insert_user(&user)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    Ok(Json(UserResponse::from(user)))
}

async fn get_user(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<UserResponse>, AppError> {
    let (caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    // Admin can view anyone; users can only view themselves
    if role != "admin" && caller_id != id {
        return Err(AppError::Unauthorized("access denied".into()));
    }

    let db = &state.db;

    let user = db
        .get_user(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("user not found".into()))?;

    Ok(Json(UserResponse::from(user)))
}

async fn update_user(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<UpdateUserRequest>,
) -> Result<Json<UserResponse>, AppError> {
    let (caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    // Admin can update anyone; users can only update themselves
    if role != "admin" && caller_id != id {
        return Err(AppError::Unauthorized("access denied".into()));
    }

    // Non-admins cannot change role or enabled status
    if role != "admin" && (body.role.is_some() || body.enabled.is_some()) {
        return Err(AppError::Unauthorized(
            "only admins can change role or enabled status".into(),
        ));
    }

    if let Some(ref r) = body.role {
        if !matches!(r.as_str(), "admin" | "user") {
            return Err(AppError::BadRequest(
                "role must be 'admin' or 'user'".into(),
            ));
        }
    }

    let db = &state.db;

    let existing = db
        .get_user(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("user not found".into()))?;

    // Only an administrator changes how an account signs in. A directory
    // account becomes local with a new password, given here. A local account
    // becomes a directory one here, or by itself when the directory says it
    // has the name; its stored password is then never used again.
    let requested_source =
        match body.auth_source.as_deref() {
            None => None,
            Some(value) => Some(AuthSource::parse(value).ok_or_else(|| {
                AppError::BadRequest("auth_source must be 'local' or 'ldap'".into())
            })?),
        };
    if requested_source.is_some() && role != "admin" {
        return Err(AppError::Unauthorized(
            "only admins can change how an account signs in".into(),
        ));
    }
    let make_local =
        requested_source == Some(AuthSource::Local) && existing.auth_source == AuthSource::Ldap;
    let make_directory =
        requested_source == Some(AuthSource::Ldap) && existing.auth_source == AuthSource::Local;
    if make_local && body.password.is_none() {
        return Err(AppError::BadRequest(
            "a new password is required to make a directory account local".into(),
        ));
    }
    if make_directory && body.password.is_some() {
        return Err(AppError::BadRequest(
            "a directory account signs in with the directory password; a local password cannot be set with it".into(),
        ));
    }
    let source_after = requested_source.unwrap_or(existing.auth_source);
    keep_a_local_administrator(
        db,
        &existing,
        body.role.as_deref().unwrap_or(&existing.role),
        body.enabled.unwrap_or(existing.enabled),
        source_after,
    )?;
    if make_directory {
        db.set_user_auth_source(&id, AuthSource::Ldap)
            .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
        record_source_change(db, &existing.username, AuthSource::Local, AuthSource::Ldap);
    }

    // Update password if provided
    if let Some(ref new_password) = body.password {
        if new_password.is_empty() {
            return Err(AppError::BadRequest("password cannot be empty".into()));
        }
        if existing.auth_source == AuthSource::Ldap && !make_local {
            return Err(AppError::BadRequest(
                "this account signs in with the directory password; a local password cannot be set. Change the password in the directory".into(),
            ));
        }
        let hash = reposync_core::crypto::hash_password(new_password)
            .map_err(|e| AppError::Internal(format!("password hashing error: {}", e)))?;
        if make_local {
            db.make_user_local_with_password(&id, &hash)
                .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
            record_source_change(db, &existing.username, AuthSource::Ldap, AuthSource::Local);
        } else {
            db.update_user_password(&id, &hash)
                .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
        }
    }

    // Update other fields
    let display_name = body
        .display_name
        .as_deref()
        .unwrap_or(&existing.display_name);
    let email = body.email.as_deref().unwrap_or(&existing.email);
    let user_role = body.role.as_deref().unwrap_or(&existing.role);
    let enabled = body.enabled.unwrap_or(existing.enabled);

    db.update_user(&id, display_name, email, user_role, enabled)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    // Re-fetch the updated user
    let updated = db
        .get_user(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::Internal("user disappeared after update".into()))?;

    Ok(Json(UserResponse::from(updated)))
}

async fn disable_user(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let db = &state.db;

    let existing = db
        .get_user(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("user not found".into()))?;
    keep_a_local_administrator(db, &existing, &existing.role, false, existing.auth_source)?;

    db.disable_user(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "user disabled",
    })))
}

/// Refuse a change that takes away the last enabled administrator with a
/// local password while directory sign-in is on: during a directory outage
/// that administrator is the only way in. `role`, `enabled` and `source` are
/// the account's values after the change. Making an account a directory one
/// is refused on the same terms also while directory sign-in is off, when a
/// directory account cannot sign in at all.
fn keep_a_local_administrator(
    db: &reposync_core::db::Database,
    existing: &reposync_core::models::User,
    role: &str,
    enabled: bool,
    source: AuthSource,
) -> Result<(), AppError> {
    let database_error = |e| AppError::Internal(format!("database error: {}", e));
    let is_local_admin = |role: &str, enabled: bool, source: AuthSource| {
        role == "admin" && enabled && source == AuthSource::Local
    };
    if !is_local_admin(&existing.role, existing.enabled, existing.auth_source)
        || is_local_admin(role, enabled, source)
    {
        return Ok(());
    }
    if !db.is_ldap_enabled().map_err(database_error)? && source != AuthSource::Ldap {
        return Ok(());
    }
    if db.count_enabled_local_admins().map_err(database_error)? > 1 {
        return Ok(());
    }
    Err(AppError::Conflict(format!(
        "'{}' is the last enabled administrator who signs in with a local password. Without one, nobody can sign in while the directory is unreachable. Make another administrator with a local password first",
        existing.username
    )))
}

/// Record an administrator's change of an account's sign-in source.
fn record_source_change(
    db: &reposync_core::db::Database,
    username: &str,
    from: AuthSource,
    to: AuthSource,
) {
    let details = serde_json::json!({
        "from": from.as_str(),
        "to": to.as_str(),
        "cause": "administrator",
    })
    .to_string();
    if let Err(e) = db.insert_audit_log(
        "login_source_changed",
        None,
        None,
        None,
        Some(username),
        Some(&details),
        true,
    ) {
        tracing::warn!("could not record login_source_changed: {}", e);
    }
}

// ---------------------------------------------------------------------------
// Credential handlers
// ---------------------------------------------------------------------------

async fn list_credentials(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<CredentialSummary>>, AppError> {
    let (caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" && caller_id != id {
        return Err(AppError::Unauthorized("access denied".into()));
    }

    let db = &state.db;

    let creds = db
        .list_user_credentials(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    let summaries: Vec<CredentialSummary> = creds
        .into_iter()
        .map(|c| CredentialSummary {
            id: c.id,
            service: c.service,
            server_url: c.server_url,
            username: c.username,
            created_at: c.created_at,
            updated_at: c.updated_at,
        })
        .collect();

    Ok(Json(summaries))
}

async fn create_credential(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CreateCredentialRequest>,
) -> Result<Json<CredentialSummary>, AppError> {
    let (caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" && caller_id != id {
        return Err(AppError::Unauthorized("access denied".into()));
    }

    if body.service.is_empty() || body.server_url.is_empty() || body.username.is_empty() {
        return Err(AppError::BadRequest(
            "service, server_url, and username are required".into(),
        ));
    }

    let db = &state.db;

    // Get encryption key
    let enc_key = reposync_core::crypto::get_or_create_encryption_key(db)
        .map_err(|e| AppError::Internal(format!("encryption key error: {}", e)))?;

    // Encrypt the credential value
    let (encrypted_value, nonce) = reposync_core::crypto::encrypt_credential(&body.value, &enc_key)
        .map_err(|e| AppError::Internal(format!("encryption error: {}", e)))?;

    let now = Utc::now().to_rfc3339();
    let cred = reposync_core::models::UserCredential {
        id: Uuid::new_v4().to_string(),
        user_id: id,
        service: body.service.clone(),
        server_url: body.server_url.clone(),
        username: body.username.clone(),
        encrypted_value,
        nonce,
        created_at: now.clone(),
        updated_at: now.clone(),
    };

    db.insert_user_credential(&cred)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    Ok(Json(CredentialSummary {
        id: cred.id,
        service: body.service,
        server_url: body.server_url,
        username: body.username,
        created_at: now.clone(),
        updated_at: now,
    }))
}

async fn delete_credential(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, cred_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (caller_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" && caller_id != id {
        return Err(AppError::Unauthorized("access denied".into()));
    }

    let db = &state.db;

    // Verify the credential belongs to the user
    let cred = db
        .get_user_credential(&cred_id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("credential not found".into()))?;

    if cred.user_id != id {
        return Err(AppError::NotFound("credential not found".into()));
    }

    db.delete_user_credential(&cred_id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "credential deleted",
    })))
}

// ---------------------------------------------------------------------------
// LDAP configuration handlers
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct LdapConfigResponse {
    enabled: bool,
    url: String,
    base_dn: String,
    search_filter: String,
    display_name_attr: String,
    email_attr: String,
    group_attr: String,
    bind_dn: String,
    bind_password_set: bool,
}

#[derive(Deserialize)]
struct SaveLdapConfigRequest {
    enabled: bool,
    url: String,
    base_dn: String,
    search_filter: String,
    display_name_attr: String,
    email_attr: String,
    group_attr: String,
    bind_dn: Option<String>,
    bind_password: Option<String>,
    tls_verify: Option<bool>,
}

#[derive(Deserialize)]
struct TestLdapRequest {
    url: String,
    base_dn: String,
    search_filter: String,
    display_name_attr: String,
    email_attr: String,
    group_attr: String,
    bind_dn: Option<String>,
    bind_password: Option<String>,
    tls_verify: Option<bool>,
}

async fn get_ldap_config(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<LdapConfigResponse>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let db = &state.db;

    let enabled = db.is_ldap_enabled().unwrap_or(false);
    let config = db
        .load_ldap_config()
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    let resp = if let Some(cfg) = config {
        LdapConfigResponse {
            enabled,
            url: cfg.url,
            base_dn: cfg.base_dn,
            search_filter: cfg.search_filter,
            display_name_attr: cfg.display_name_attr,
            email_attr: cfg.email_attr,
            group_attr: cfg.group_attr,
            bind_dn: cfg.bind_dn.unwrap_or_default(),
            bind_password_set: cfg.bind_password.is_some(),
        }
    } else {
        LdapConfigResponse {
            enabled: false,
            url: String::new(),
            base_dn: String::new(),
            search_filter: "(&(objectClass=user)(name={0}))".to_string(),
            display_name_attr: "displayname".to_string(),
            email_attr: "mail".to_string(),
            group_attr: "memberOf".to_string(),
            bind_dn: String::new(),
            bind_password_set: false,
        }
    };

    Ok(Json(resp))
}

async fn save_ldap_config(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SaveLdapConfigRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let db = &state.db;

    // If no password provided in the request, keep the existing one
    let bind_password = if body.bind_password.as_deref().is_some_and(|p| !p.is_empty()) {
        body.bind_password
    } else {
        // Preserve existing password
        db.load_ldap_config()
            .ok()
            .flatten()
            .and_then(|c| c.bind_password)
    };

    let config = reposync_core::ldap_auth::LdapConfig {
        url: body.url,
        base_dn: body.base_dn,
        search_filter: body.search_filter,
        display_name_attr: body.display_name_attr,
        email_attr: body.email_attr,
        group_attr: body.group_attr,
        bind_dn: body.bind_dn.filter(|s| !s.is_empty()),
        bind_password,
        tls_verify: body.tls_verify.unwrap_or(true),
    };

    // Directory accounts cannot sign in while directory sign-in is off, and
    // their stored hashes are never used. Switching it off with no local
    // administrator left would lock every administrator out.
    let database_error = |e| AppError::Internal(format!("database error: {}", e));
    if !body.enabled
        && db.is_ldap_enabled().map_err(database_error)?
        && db.count_users().map_err(database_error)? > 0
        && db.count_enabled_local_admins().map_err(database_error)? == 0
    {
        return Err(AppError::Conflict(
            "directory sign-in cannot be switched off: no enabled administrator has a local password, and directory accounts cannot sign in without the directory. Create a local administrator first".into(),
        ));
    }

    db.save_ldap_config(&config, body.enabled)
        .map_err(database_error)?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "LDAP configuration saved",
    })))
}

async fn test_ldap_connection(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<TestLdapRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    // If bind_password is empty, try to use the stored one
    let bind_password = if body.bind_password.as_deref().is_some_and(|p| !p.is_empty()) {
        body.bind_password
    } else {
        let db = &state.db;
        db.load_ldap_config()
            .ok()
            .flatten()
            .and_then(|c| c.bind_password)
    };

    let config = reposync_core::ldap_auth::LdapConfig {
        url: body.url,
        base_dn: body.base_dn,
        search_filter: body.search_filter,
        display_name_attr: body.display_name_attr,
        email_attr: body.email_attr,
        group_attr: body.group_attr,
        bind_dn: body.bind_dn.filter(|s| !s.is_empty()),
        bind_password,
        tls_verify: body.tls_verify.unwrap_or(true),
    };

    match config.test_connection().await {
        Ok(msg) => Ok(Json(serde_json::json!({
            "ok": true,
            "message": msg,
        }))),
        Err(e) => Ok(Json(serde_json::json!({
            "ok": false,
            "message": format!("LDAP connection test failed: {}", e),
        }))),
    }
}
