//! Authentication endpoints (multi-user with backward-compatible single-password fallback).

use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use reposync_core::login_route::{login_route, LdapOutcome, LoginRoute, RefusalReason};
use reposync_core::models::AuthSource;
use tracing::info;

use crate::api::status::AppError;
use crate::AppState;

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct LoginRequest {
    /// Username for multi-user login. Optional for backward compat with
    /// single-password mode.
    pub username: Option<String>,
    pub password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    token: String,
    expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<UserInfo>,
}

#[derive(Serialize, Clone)]
pub struct UserInfo {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub role: String,
    /// `"ldap"`: the account signs in with the directory password.
    pub auth_source: AuthSource,
}

#[derive(Deserialize)]
pub struct LogoutRequest {
    pub token: String,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/verify", post(verify))
        .route("/api/auth/me", get(me))
        .route("/api/auth/info", get(auth_info))
}

/// Public (no auth) endpoint returning login page context: whether LDAP is
/// enabled and the domain so users know which credentials to enter.
async fn auth_info(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let db = &state.db;
    let ldap_enabled = db.is_ldap_enabled().unwrap_or(false);
    let ldap_domain = if ldap_enabled {
        db.load_ldap_config().ok().flatten().map(|cfg| {
            // Extract domain from base_dn: "dc=mgc,dc=mentorg,dc=com" → "mgc.mentorg.com"
            cfg.base_dn
                .split(',')
                .filter_map(|part| {
                    let part = part.trim();
                    if part.to_lowercase().starts_with("dc=") {
                        Some(part[3..].to_string())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join(".")
        })
    } else {
        None
    };
    Json(serde_json::json!({
        "ldap_enabled": ldap_enabled,
        "ldap_domain": ldap_domain,
    }))
}

async fn login(
    State(state): State<Arc<AppState>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(body): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, AppError> {
    // Rate limiting: max 10 login attempts per IP per 60 seconds
    {
        let ip = addr.ip().to_string();
        let mut attempts = state
            .login_attempts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (count, window_start) = attempts.entry(ip).or_insert((0, std::time::Instant::now()));
        if window_start.elapsed() > std::time::Duration::from_secs(60) {
            *count = 0;
            *window_start = std::time::Instant::now();
        }
        *count += 1;
        if *count > 10 {
            return Err(AppError::BadRequest(
                "too many login attempts, please try again later".into(),
            ));
        }
    }

    // Check if any users exist in the database (multi-user mode).
    let has_users = {
        let db = &state.db;
        db.count_users()
            .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
            > 0
    };

    if has_users {
        // Multi-user mode: require username
        // Spaces around the name are dropped: the directory ignores them
        // when it compares names, so " alice" would otherwise be the
        // directory's alice and a new local row at once. Stored names never
        // have any (the users API refuses them).
        let username = body.username.as_deref().unwrap_or("").trim();
        if username.is_empty() {
            return Err(AppError::BadRequest("username is required".into()));
        }

        // An empty password signs nobody in, and is never sent to the
        // directory: a simple bind with an empty password is an
        // unauthenticated bind, which many servers answer with success.
        if body.password.is_empty() {
            return Err(refused(&body.password).await);
        }

        let database_error = |e| AppError::Internal(format!("database error: {}", e));
        let ldap_enabled = state.db.is_ldap_enabled().map_err(database_error)?;
        let ldap_config = if ldap_enabled {
            state
                .db
                .load_ldap_config()
                .map_err(|e| AppError::Internal(format!("ldap config error: {}", e)))?
        } else {
            None
        };

        // The stored account is read first, without regard to case, so
        // the attribute choice can keep what is stored and case variants
        // of one name reach one row. Its sign-in source is one of the three
        // facts the route is decided from.
        let (local_user, attribute_context) = ldap_attribute_context(
            &state.db,
            username,
            state.config.identity.email_domain.as_deref(),
        )?;

        // -------------------------------------------------------------------
        // Ask the directory first (if enabled)
        // -------------------------------------------------------------------
        // `directory_names`: the entry's own names, when the directory found
        // the entry and refused the password.
        let (ldap_outcome, ldap_user, directory_names) = match (ldap_enabled, ldap_config.as_ref())
        {
            (false, _) => (LdapOutcome::NotAttempted, None, Vec::new()),
            // Switched on without a server to ask.
            (true, None) => (LdapOutcome::Unavailable, None, Vec::new()),
            (true, Some(ldap_config)) => {
                tracing::info!(
                    "Attempting LDAP auth for '{}' against {}",
                    username,
                    ldap_config.url
                );
                // LDAP auth with a 5-second timeout to prevent blocking the
                // tokio runtime when the LDAP server is slow or unreachable.
                let result = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    ldap_config.authenticate(username, &body.password, &attribute_context),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(reposync_core::ldap_auth::LdapAuthError::ConnectionFailed(
                        "LDAP connection timed out after 5 seconds".into(),
                    )),
                };
                let outcome = LdapOutcome::from_result(&result);
                match result {
                    Ok(ldap_user) => (outcome, Some(ldap_user), Vec::new()),
                    Err(e) => {
                        tracing::warn!("LDAP auth failed for '{}': {}", username, e);
                        let names = match e {
                            reposync_core::ldap_auth::LdapAuthError::InvalidCredentials {
                                directory_names,
                            } => directory_names,
                            _ => Vec::new(),
                        };
                        (outcome, None, names)
                    }
                }
            }
        };

        let route = login_route(
            ldap_enabled,
            ldap_outcome,
            local_user.as_ref().map(|u| u.auth_source),
        );
        let user = match (route, ldap_user) {
            (LoginRoute::AcceptDirectory, Some(ldap_user)) => {
                // The directory signed the user in: create or update the
                // one local account, which is a directory account from now.
                let user = provision_ldap_user(&state.db, local_user, &ldap_user)?;
                // The directory accepted the password, so saying why is
                // safe here.
                if !user.enabled {
                    return Err(AppError::Unauthorized("account is disabled".into()));
                }
                user
            }
            (LoginRoute::AcceptDirectory, None) => {
                return Err(AppError::Internal(
                    "directory sign-in accepted without a directory user".into(),
                ));
            }
            (LoginRoute::Refuse(reason), _) => {
                tracing::warn!(
                    "login refused for '{}' without trying a local password: {}",
                    username,
                    reason.as_str()
                );
                // Same answer and comparable time as an ordinary wrong
                // password, so a refusal does not reveal which names the
                // directory or the local database has.
                spend_password_check_time(body.password.clone()).await?;
                // The directory has this name: from now on no local account
                // of that name, in any case, signs in with a stored
                // password, also while the directory is down.
                // That holds for the typed name and for the entry's own
                // names, which differ when the filter matched an alias.
                if reason == RefusalReason::DirectoryRejected {
                    let mut names = vec![username];
                    names.extend(directory_names.iter().map(String::as_str));
                    close_local_passwords(&state.db, &names, "directory_rejected")?;
                }
                // Only a stored account's name is written. A typed name
                // that matches no account is not recorded, even when the
                // directory has it: the log is not a list of the
                // directory's names.
                if let Some(user) = &local_user {
                    record_login_audit(
                        &state.db,
                        "login_refused_directory",
                        &user.username,
                        serde_json::json!({
                            "reason": reason.as_str(),
                            "directory": ldap_outcome.as_str(),
                            "account_source": user.auth_source.as_str(),
                        }),
                    );
                }
                return Err(bad_credentials());
            }
            (LoginRoute::TryLocal { fallback }, _) => {
                // ---------------------------------------------------------------
                // Local bcrypt authentication
                // ---------------------------------------------------------------
                // The local password belongs to the account spelled exactly
                // as typed, as it always has. The row is read again: the
                // directory round trip took time, and a concurrent sign-in
                // may have made the account a directory one meanwhile.
                let candidate = match local_user.filter(|user| user.username == username) {
                    Some(user) => {
                        state
                            .db
                            .get_user(&user.id)
                            .map_err(database_error)?
                            .filter(|user| {
                                user.username == username && user.auth_source == AuthSource::Local
                            })
                    }
                    None => None,
                };
                // One comparison whether or not there is an account, so
                // every refusal costs the same and answers the same.
                let password_valid = check_password(
                    &body.password,
                    candidate.as_ref().map(|user| user.password_hash.clone()),
                )
                .await?;
                let user = match candidate {
                    Some(user) if password_valid => user,
                    _ => return Err(bad_credentials()),
                };
                // Only after a correct password: a disabled account is not
                // told apart from a wrong password otherwise.
                if !user.enabled {
                    return Err(AppError::Unauthorized("account is disabled".into()));
                }
                if fallback {
                    record_login_audit(
                        &state.db,
                        "login_local_fallback",
                        &user.username,
                        serde_json::json!({ "directory": ldap_outcome.as_str() }),
                    );
                }
                user
            }
        };

        // Create DB session
        let token = Uuid::new_v4().to_string();
        let now = Utc::now();
        let expires_at = now + Duration::hours(24);

        let session = reposync_core::models::Session {
            token: token.clone(),
            user_id: user.id.clone(),
            expires_at: expires_at.to_rfc3339(),
            created_at: now.to_rfc3339(),
        };

        state.db.insert_session(&session).map_err(database_error)?;

        let user_info = UserInfo {
            id: user.id,
            username: user.username,
            display_name: user.display_name,
            email: user.email,
            role: user.role,
            auth_source: user.auth_source,
        };

        // The session lives in the database only. The in-memory list is for
        // the single-password mode: a copy there would outlive the database
        // row, which ends when the account becomes a directory account or
        // signs out.

        Ok(Json(LoginResponse {
            token,
            expires_at: expires_at.to_rfc3339(),
            user: Some(user_info),
        }))
    } else {
        // Backward-compatible single-password mode
        let configured_password = admin_password(&state)?.unwrap_or_default();
        let configured_password = configured_password.as_str();

        if configured_password.is_empty() {
            return Err(AppError::BadRequest(
                "authentication is not configured (no admin password set and no users created)"
                    .into(),
            ));
        }

        // Check if the stored value is a bcrypt hash (starts with "$2")
        let password_matches = if configured_password.starts_with("$2") {
            // bcrypt hash comparison (constant-time internally)
            reposync_core::crypto::verify_password(&body.password, configured_password)
                .unwrap_or(false)
        } else {
            // Legacy plaintext — constant-time comparison
            use subtle::ConstantTimeEq;
            let matches: bool = if body.password.len() == configured_password.len() {
                body.password
                    .as_bytes()
                    .ct_eq(configured_password.as_bytes())
                    .into()
            } else {
                false
            };
            // Auto-migrate to bcrypt if match succeeds
            if matches {
                if let Ok(hash) = reposync_core::crypto::hash_password(&body.password) {
                    let _ = state.db.set_state("secret_admin_password_hash", &hash);
                    let _ = state.db.set_state("secret_admin_password", "");
                    info!("auto-migrated admin password to bcrypt hash");
                }
            }
            matches
        };

        if !password_matches {
            return Err(AppError::Unauthorized("invalid password".into()));
        }

        let token = Uuid::new_v4().to_string();
        let expires_at = Utc::now() + Duration::hours(24);

        {
            let mut sessions = state.sessions.write().await;
            sessions.insert(token.clone(), expires_at);
        }

        Ok(Json(LoginResponse {
            token,
            expires_at: expires_at.to_rfc3339(),
            user: None,
        }))
    }
}

/// The one answer to a sign-in that is not accepted, whatever the cause.
fn bad_credentials() -> AppError {
    AppError::Unauthorized("invalid username or password".into())
}

thread_local! {
    static PASSWORD_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many password comparisons sign-in attempts handled on this thread
/// have made. A test seam: in a current-thread runtime every request runs on
/// the test's thread, so a test can check that each refusal made exactly one.
#[doc(hidden)]
pub fn password_checks_on_this_thread() -> u64 {
    PASSWORD_CHECKS.with(std::cell::Cell::get)
}

/// Compare `password` with a stored bcrypt `hash`. Without one, compare it
/// with a reference hash of a random value and answer `false`. Either way
/// one comparison of the same cost is made, so a sign-in refused without an
/// account to compare with takes as long as one refused after comparing.
/// A stored hash that cannot be read is a failed comparison.
async fn check_password(password: &str, hash: Option<String>) -> Result<bool, AppError> {
    static REFERENCE_HASH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PASSWORD_CHECKS.with(|checks| checks.set(checks.get() + 1));
    let password = password.to_string();
    // bcrypt is intentionally CPU-heavy: run it on a blocking thread.
    tokio::task::spawn_blocking(move || match hash {
        Some(hash) => {
            reposync_core::crypto::verify_password(&password, &hash).unwrap_or_else(|e| {
                tracing::warn!("password verification error: {}", e);
                false
            })
        }
        None => {
            let reference = REFERENCE_HASH.get_or_init(|| {
                reposync_core::crypto::hash_password(&Uuid::new_v4().to_string()).ok()
            });
            if let Some(hash) = reference {
                let _ = reposync_core::crypto::verify_password(&password, hash);
            }
            false
        }
    })
    .await
    .map_err(|e| AppError::Internal(format!("spawn_blocking: {}", e)))
}

/// Do the work of one password comparison and discard the result.
async fn spend_password_check_time(password: String) -> Result<(), AppError> {
    check_password(&password, None).await.map(|_| ())
}

/// The ordinary refusal, after the time of one password comparison.
async fn refused(password: &str) -> AppError {
    match spend_password_check_time(password.to_string()).await {
        Ok(()) => bad_credentials(),
        Err(e) => e,
    }
}

/// Record a sign-in decision in the audit log. `details` never holds a
/// password. The entry is informational (`success`), so a mistyped password
/// does not show up as a synchronization error.
fn record_login_audit(
    db: &reposync_core::db::Database,
    action: &str,
    username: &str,
    details: serde_json::Value,
) {
    if let Err(e) = db.insert_audit_log(
        action,
        None,
        None,
        None,
        Some(username),
        Some(&details.to_string()),
        true,
    ) {
        tracing::warn!("could not record {}: {}", action, e);
    }
}

/// The directory said it has these names (it accepted the sign-in, or found
/// the entry and refused the password; the typed name and the entry's own
/// names): every local account of one of them, in any letter case, becomes a
/// directory account, so its stored password no longer signs it in, also
/// while the directory is down, and its sessions end. Each change is
/// recorded as `login_source_changed`.
///
/// The last enabled local administrator is the exception: it stays local, so
/// someone can still sign in while the directory is down, and that is
/// recorded as `login_source_kept`.
///
/// `cause` is written in the audit entry: `directory_sign_in` or
/// `directory_rejected`.
pub fn close_local_passwords(
    db: &reposync_core::db::Database,
    names: &[&str],
    cause: &str,
) -> Result<(), AppError> {
    let mark = db
        .mark_directory_names(names)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
    for user in &mark.changed {
        record_login_audit(
            db,
            "login_source_changed",
            &user.username,
            serde_json::json!({
                "from": AuthSource::Local.as_str(),
                "to": AuthSource::Ldap.as_str(),
                "cause": cause,
            }),
        );
    }
    for user in &mark.kept {
        tracing::warn!(
            "the directory has the name '{}', which is the last enabled local administrator; it stays local",
            user.username
        );
        record_login_audit(
            db,
            "login_source_kept",
            &user.username,
            serde_json::json!({
                "source": AuthSource::Local.as_str(),
                "reason": "last_local_administrator",
            }),
        );
    }
    Ok(())
}

/// Read the local account for an LDAP login and describe it to the attribute
/// selection: what is stored, and the identity email domain.
///
/// The account is looked up without regard to case. A new account will be
/// stored under the lower-cased name.
pub fn ldap_attribute_context(
    db: &reposync_core::db::Database,
    username: &str,
    email_domain: Option<&str>,
) -> Result<
    (
        Option<reposync_core::models::User>,
        reposync_core::ldap_auth::AttributeContext,
    ),
    AppError,
> {
    let local_user = db
        .get_user_by_username_ignore_case(username)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
    let context = reposync_core::ldap_auth::AttributeContext {
        local_username: local_user
            .as_ref()
            .map(|u| u.username.clone())
            .unwrap_or_else(|| username.to_lowercase()),
        stored_email: local_user.as_ref().map(|u| u.email.clone()),
        stored_display_name: local_user.as_ref().map(|u| u.display_name.clone()),
        email_domain: email_domain.map(str::to_string),
    };
    Ok((local_user, context))
}

/// Create or update the one local account of an authenticated LDAP user and
/// record every attribute choice in the audit log.
///
/// `local_user` is the row [`ldap_attribute_context`] found. An existing row
/// keeps its name, role and enabled flag. A new row is stored under the
/// lower-cased login name with role `user`.
///
/// The account is a directory account from this sign-in on
/// (`auth_source = 'ldap'`): the directory has the name, so only the
/// directory password signs it in. That also holds for every row that was
/// local until now under that name in any case (see
/// [`close_local_passwords`]). Stored hashes are kept and never used again.
pub fn provision_ldap_user(
    db: &reposync_core::db::Database,
    local_user: Option<reposync_core::models::User>,
    ldap_user: &reposync_core::ldap_auth::LdapUser,
) -> Result<reposync_core::models::User, AppError> {
    let database_error = |e| AppError::Internal(format!("database error: {}", e));
    // Not best effort: a sign-in that could not be recorded as a directory
    // one would leave the local password usable.
    let mut names = vec![ldap_user.username.as_str()];
    names.extend(ldap_user.directory_names.iter().map(String::as_str));
    close_local_passwords(db, &names, "directory_sign_in")?;
    let update = |existing: reposync_core::models::User| {
        // Update display_name and email from LDAP; role and enabled flag
        // are an administrator's, and are not written back.
        let _ = db.update_user_profile(&existing.id, &ldap_user.display_name, &ldap_user.email);
        db.get_user(&existing.id)
            .map(|found| found.unwrap_or(existing))
    };

    let user = if let Some(existing) = local_user {
        update(existing).map_err(database_error)?
    } else {
        // Auto-provision new user from LDAP attributes
        let random_hash = reposync_core::crypto::hash_password(&Uuid::new_v4().to_string())
            .map_err(|e| AppError::Internal(format!("password hashing error: {}", e)))?;

        let now = Utc::now().to_rfc3339();
        let new_user = reposync_core::models::User {
            id: Uuid::new_v4().to_string(),
            username: ldap_user.username.to_lowercase(),
            display_name: ldap_user.display_name.clone(),
            email: ldap_user.email.clone(),
            password_hash: random_hash,
            auth_source: AuthSource::Ldap,
            role: "user".to_string(),
            enabled: true,
            created_at: now.clone(),
            updated_at: now,
        };

        match db.insert_user(&new_user) {
            Ok(()) => new_user,
            Err(insert_error) => {
                // Another login of the same person created the row first.
                match db
                    .get_user_by_username_ignore_case(&ldap_user.username)
                    .map_err(database_error)?
                {
                    Some(existing) => update(existing).map_err(database_error)?,
                    None => return Err(database_error(insert_error)),
                }
            }
        }
    };

    for choice in &ldap_user.choices {
        let details = serde_json::json!({
            "attribute": choice.attribute,
            "values": choice.values,
            "chosen": choice.chosen,
            "reason": choice.reason.as_str(),
        })
        .to_string();
        if let Err(e) = db.insert_audit_log(
            "ldap_attribute_choice",
            None,
            None,
            None,
            Some(&user.username),
            Some(&details),
            true,
        ) {
            tracing::warn!("could not record LDAP attribute choice: {}", e);
        }
    }

    Ok(user)
}

async fn logout(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LogoutRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Remove from DB sessions first
    let _ = state.db.delete_session(&body.token);

    // Remove from in-memory sessions
    {
        let mut sessions = state.sessions.write().await;
        sessions.remove(&body.token);
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "logged out",
    })))
}

#[derive(Deserialize)]
pub struct VerifyRequest {
    pub token: String,
}

async fn verify(
    State(state): State<Arc<AppState>>,
    Json(body): Json<VerifyRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Check DB sessions first
    let db_result = {
        let db = &state.db;
        if let Ok(Some(session)) = db.get_session(&body.token) {
            if let Ok(Some(user)) = db.get_user(&session.user_id) {
                Some(serde_json::json!({
                    "valid": true,
                    "expires_at": session.expires_at,
                    "user": {
                        "id": user.id,
                        "username": user.username,
                        "display_name": user.display_name,
                        "email": user.email,
                        "role": user.role,
                    }
                }))
            } else {
                Some(serde_json::json!({
                    "valid": true,
                    "expires_at": session.expires_at,
                }))
            }
        } else {
            None
        }
    };

    if let Some(result) = db_result {
        return Ok(Json(result));
    }

    // Fallback to in-memory sessions (backward compat)
    let sessions = state.sessions.read().await;
    if let Some(expires_at) = sessions.get(&body.token) {
        if *expires_at > Utc::now() {
            return Ok(Json(serde_json::json!({
                "valid": true,
                "expires_at": expires_at.to_rfc3339(),
            })));
        }
    }

    Ok(Json(serde_json::json!({
        "valid": false,
    })))
}

async fn me(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::Unauthorized("missing or invalid Authorization header".into()))?;

    // Check DB session
    let db_result = {
        let db = &state.db;
        if let Ok(Some(session)) = db.get_session(token) {
            if let Ok(Some(user)) = db.get_user(&session.user_id) {
                Some(serde_json::json!({
                    "id": user.id,
                    "username": user.username,
                    "display_name": user.display_name,
                    "email": user.email,
                    "role": user.role,
                    "auth_source": user.auth_source,
                }))
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(user_json) = db_result {
        return Ok(Json(user_json));
    }

    // Fallback: if in-memory session exists (legacy mode), return minimal info
    let sessions = state.sessions.read().await;
    if let Some(expires_at) = sessions.get(token) {
        if *expires_at > Utc::now() {
            return Ok(Json(serde_json::json!({
                "id": "legacy",
                "username": "admin",
                "display_name": "Admin",
                "email": "",
                "role": "admin",
            })));
        }
    }

    Err(AppError::Unauthorized("session expired or invalid".into()))
}

/// The single administrator password: the server configuration's when set,
/// otherwise the one the setup wizard saved in the database (a bcrypt hash).
/// The database is read on every call, so a password saved during first run
/// applies without a restart. A configuration value still wins over the
/// database until the next restart, so a password changed through the wizard
/// on a server that already had one takes effect after a restart.
///
/// A database read error is returned rather than treated as "no password", so
/// callers that gate the first-run window fail closed.
pub(crate) fn admin_password(state: &AppState) -> Result<Option<String>, AppError> {
    if let Some(p) = state
        .config
        .web
        .admin_password
        .as_ref()
        .filter(|p| !p.is_empty())
    {
        return Ok(Some(p.clone()));
    }
    for key in ["secret_admin_password_hash", "secret_admin_password"] {
        let value = state
            .db
            .get_state(key)
            .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// Whether sign-in is required: an administrator password exists or any
/// account does. While neither exists, the setup wizard's first-run window is
/// open; it closes as soon as either is saved.
pub(crate) fn sign_in_required(state: &AppState) -> Result<bool, AppError> {
    if admin_password(state)?.is_some() {
        return Ok(true);
    }
    Ok(state
        .db
        .count_users()
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        > 0)
}

/// Middleware helper to validate a session token from the Authorization header.
///
/// Call this from handlers that require authentication. Returns `Ok(())` if
/// the token is valid, or `Err(AppError::Unauthorized)` otherwise.
///
/// Also opportunistically prunes expired sessions to prevent unbounded growth.
pub async fn validate_session(
    state: &Arc<AppState>,
    auth_header: Option<&str>,
) -> Result<(), AppError> {
    // If no admin password is configured AND no users exist, require setup first.
    // Setup endpoints handle their own auth bypass for fresh instances.
    if !sign_in_required(state)? {
        return Err(AppError::Forbidden(
            "initial setup required — please complete the setup wizard".into(),
        ));
    }

    let token = auth_header
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::Unauthorized("missing or invalid Authorization header".into()))?;

    // Check DB sessions first
    {
        let db = &state.db;
        if let Ok(Some(_session)) = db.get_session(token) {
            // Valid DB session — also prune expired sessions opportunistically
            let _ = db.prune_expired_sessions();
            return Ok(());
        }
    }

    // Fallback to in-memory sessions (backward compat)
    let now = Utc::now();
    let sessions = state.sessions.read().await;
    if let Some(expires_at) = sessions.get(token) {
        if *expires_at > now {
            return Ok(());
        }
    }
    // Don't prune here — let login/logout handle pruning

    Err(AppError::Unauthorized("session expired or invalid".into()))
}

/// Validate a session and return the user's role. Returns `None` for legacy
/// single-password sessions (treated as admin).
pub async fn validate_session_with_role(
    state: &Arc<AppState>,
    auth_header: Option<&str>,
) -> Result<(String, String), AppError> {
    // If no admin password is configured AND no users exist, require setup first.
    if !sign_in_required(state)? {
        return Err(AppError::Forbidden(
            "initial setup required — please complete the setup wizard".into(),
        ));
    }

    let token = auth_header
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::Unauthorized("missing or invalid Authorization header".into()))?;

    // Check DB sessions first
    {
        let db = &state.db;
        if let Ok(Some(session)) = db.get_session(token) {
            if let Ok(Some(user)) = db.get_user(&session.user_id) {
                if user.enabled {
                    return Ok((user.id, user.role));
                }
                return Err(AppError::Unauthorized("user disabled".into()));
            }
            return Err(AppError::Unauthorized("session user unavailable".into()));
        }
    }

    // Fallback to in-memory sessions (backward compat — treat as admin)
    if state
        .db
        .count_users()
        .map_err(|e| AppError::Internal(e.to_string()))?
        > 0
    {
        return Err(AppError::Unauthorized("session expired or invalid".into()));
    }
    let sessions = state.sessions.read().await;
    if let Some(expires_at) = sessions.get(token) {
        if *expires_at > Utc::now() {
            return Ok(("legacy".into(), "admin".into()));
        }
    }

    Err(AppError::Unauthorized("session expired or invalid".into()))
}
