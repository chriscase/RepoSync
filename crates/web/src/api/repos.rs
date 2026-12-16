//! Repository management API endpoints (multi-repo support).

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use reposync_core::db::git_push_operations::GitPushOperationState;
use reposync_core::db::import_operations::{
    resolve_repo_import_baseline, ImportOperation, ImportOperationState, RepoImportBaseline,
    SnapshotPin,
};
use reposync_core::db::late_pair_publish_operations::late_pair_publish_fingerprint;
use reposync_core::db::queries::{
    AuditLogInput, CredentialChainState, RepositorySaveError, RepositorySaveKind,
    RepositorySaveReceipt, RepositorySettingsUpdate,
};
use reposync_core::db::svn_commit_operations::SvnCommitOperationState;
use reposync_core::db::Database;
use reposync_core::errors::{redact_vcs_error_detail, DatabaseError};
use reposync_core::file_policy::FilePolicy;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::{self, ImportConfig, ImportPhase, ImportProgress, ImportRunState};
use reposync_core::late_pair::{
    collect_verified_mappings, evaluate_admission, probe_svn_target, LatePairRequest,
};
use reposync_core::late_pair_publish::{
    publish_admitted_late_pair, resolve_publish_child_id, take_pending_publish_refusal,
    LatePairPublishRefusal, PublishCredentials,
};
use reposync_core::pair_refresh::{
    analyze_git_preview, branch_svn_url, build_preview, execution_requested, parse_operation,
    svn_path_missing, GitLayout, RefreshObservations, RefreshOperation,
};
use reposync_core::skip_commit::{build_skip_context, reason as skip_reason, SkipCommitRequest};
use reposync_core::svn::SvnClient;

use crate::api::auth::{validate_session, validate_session_with_role};
use crate::api::status::AppError;
use crate::AppState;

/// Shared RS-11 resolver for import/resume/status. Revocation never falls
/// through to a global key; read failure is not treated as absence.
fn chain_state(
    db: &Database,
    repo_id: &str,
    key_prefix: &str,
) -> Result<CredentialChainState, AppError> {
    let state = db
        .try_resolve_credential_chain_state(repo_id, key_prefix)
        .map_err(|_| AppError::Internal("failed to read credential chain".into()))?;
    if state.is_read_failure() {
        return Err(AppError::Internal("failed to read credential chain".into()));
    }
    if state.explicitly_revoked {
        return Err(AppError::Forbidden(
            "credential chain is revoked for this repository".into(),
        ));
    }
    Ok(state)
}

fn chain_secret(
    db: &Database,
    repo_id: &str,
    key_prefix: &str,
) -> Result<Option<String>, AppError> {
    Ok(chain_state(db, repo_id, key_prefix)?
        .value
        .filter(|v| !v.is_empty()))
}

fn chain_reports_as_set(db: &Database, repo_id: &str, key_prefix: &str) -> Result<bool, AppError> {
    let state = db
        .try_resolve_credential_chain_state(repo_id, key_prefix)
        .map_err(|_| AppError::Internal("failed to read credential chain".into()))?;
    state
        .reports_as_set()
        .map_err(|_| AppError::Internal("failed to read credential chain".into()))
}

#[cfg(test)]
#[path = "import_failure_persistence.rs"]
mod import_failure_persistence;

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize)]
struct CreateRepoRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_request_id: Option<String>,
    name: String,
    svn_url: String,
    #[serde(default)]
    svn_branch: String,
    #[serde(default)]
    svn_username: String,
    #[serde(default = "default_github")]
    git_provider: String,
    #[serde(default)]
    git_api_url: String,
    #[serde(default)]
    git_repo: String,
    #[serde(default = "default_main")]
    git_branch: String,
    #[serde(default = "default_direct")]
    sync_mode: String,
    #[serde(default = "default_60")]
    poll_interval_secs: i64,
    #[serde(default)]
    lfs_threshold_mb: i64,
    #[serde(default = "default_true")]
    auto_merge: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reposync_core::models::deserialize_path_rule"
    )]
    allowed_paths: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reposync_core::models::deserialize_path_rule"
    )]
    blocked_patterns: Option<Option<String>>,
}

fn default_github() -> String {
    "github".to_string()
}

fn default_main() -> String {
    "main".to_string()
}

fn default_direct() -> String {
    "direct".to_string()
}

fn default_60() -> i64 {
    60
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
struct RepoSummary {
    id: String,
    name: String,
    parent_id: Option<String>,
    svn_url: String,
    svn_branch: String,
    git_provider: String,
    git_repo: String,
    git_branch: String,
    sync_mode: String,
    enabled: bool,
    created_at: String,
    updated_at: String,
    /// Current sync status label, if available.
    status: String,
}

#[derive(Serialize)]
struct RepoDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    save_receipt: Option<RepositorySaveReceipt>,
    id: String,
    name: String,
    parent_id: Option<String>,
    svn_url: String,
    svn_branch: String,
    svn_username: String,
    git_provider: String,
    git_api_url: String,
    git_repo: String,
    git_branch: String,
    sync_mode: String,
    poll_interval_secs: i64,
    lfs_threshold_mb: i64,
    auto_merge: bool,
    enabled: bool,
    created_by: Option<String>,
    created_at: String,
    updated_at: String,
    /// Current sync status label, if available.
    status: String,
    /// True until a verified baseline mapping is recorded.
    initializing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    import_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    starting_revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_boundary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_pin: Option<SnapshotPin>,
    /// Stored path rules, as JSON arrays of strings. The edit form sends
    /// these back on every save, so leaving them out clears them.
    allowed_paths: Option<String>,
    blocked_patterns: Option<String>,
    /// Why scheduled sync would skip this pair as it is stored. Absent
    /// when its stored settings are usable.
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_configuration_problem: Option<String>,
}

impl From<reposync_core::models::Repository> for RepoDetail {
    fn from(r: reposync_core::models::Repository) -> Self {
        let archived = r.sync_status == "archived";
        let sync_configuration_problem = if archived {
            None
        } else {
            r.sync_configuration_problem()
        };
        Self {
            save_receipt: None,
            id: r.id,
            name: r.name,
            parent_id: r.parent_id,
            svn_url: r.svn_url,
            svn_branch: r.svn_branch,
            svn_username: r.svn_username,
            git_provider: r.git_provider,
            git_api_url: r.git_api_url,
            git_repo: r.git_repo,
            git_branch: r.git_branch,
            sync_mode: r.sync_mode,
            poll_interval_secs: r.poll_interval_secs,
            lfs_threshold_mb: r.lfs_threshold_mb,
            auto_merge: r.auto_merge,
            enabled: r.enabled,
            created_by: r.created_by,
            created_at: r.created_at,
            updated_at: r.updated_at,
            status: if !archived && r.last_sync_at.is_none() && r.last_svn_rev == 0 {
                "initializing".to_string()
            } else {
                r.sync_status
            },
            initializing: !archived && r.last_sync_at.is_none() && r.last_svn_rev == 0,
            import_mode: None,
            starting_revision: None,
            history_boundary: None,
            snapshot_pin: None,
            allowed_paths: r.allowed_paths,
            blocked_patterns: r.blocked_patterns,
            sync_configuration_problem,
        }
    }
}

fn enrich_repo_detail(db: &Database, mut detail: RepoDetail) -> Result<RepoDetail, AppError> {
    // Terminal archive is authoritative even without a completed baseline.
    // Preserve historical import metadata below, but never advertise recovery
    // or initialization as the current lifecycle of an immutable archive.
    let archived = detail.status == "archived";
    if !archived {
        match resolve_repo_import_baseline(db, &detail.id)
            .map_err(|e| AppError::Internal(e.to_string()))?
        {
            RepoImportBaseline::Verified { .. } => {
                detail.initializing = false;
            }
            RepoImportBaseline::Pending => {
                detail.initializing = true;
                if detail.status == "unknown" || detail.status == "idle" {
                    detail.status = "initializing".into();
                }
            }
            RepoImportBaseline::ReconciliationRequired { reason, .. } => {
                detail.initializing = true;
                detail.status = reason;
            }
        }
    }

    if let Some(op) = db
        .latest_import_operation(&detail.id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        let mode = if op.snapshot_pin.is_some() || op.operation_type == "snapshot_import" {
            "snapshot"
        } else {
            "full"
        };
        detail.import_mode = Some(mode.into());
        if let Some(pin) = op.snapshot_pin.clone() {
            detail.starting_revision = Some(pin.operative_rev);
            detail.history_boundary = Some(pin.history_boundary());
            detail.snapshot_pin = Some(pin);
        }
        if !archived && (!op.state.is_terminal() || op.state != ImportOperationState::Completed) {
            detail.initializing = true;
            if detail.status == "unknown" || detail.status == "idle" {
                detail.status = "initializing".into();
            }
        }
    }
    Ok(detail)
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Credential request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveCredentialsRequest {
    #[serde(default)]
    save_request_id: Option<String>,
    #[serde(default)]
    expected_updated_at: Option<String>,
    svn_password: Option<String>,
    git_token: Option<String>,
}

#[derive(Serialize)]
struct CredentialStatus {
    svn_password_set: bool,
    git_token_set: bool,
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/repos", get(list_repos))
        .route("/api/repos", post(create_repo))
        .route(
            "/api/repository-save-requests/:request_id",
            get(get_global_save_request),
        )
        .route("/api/repos/:id", get(get_repo))
        .route("/api/repos/:id", put(update_repo))
        .route("/api/repos/:id", delete(delete_repo))
        .route("/api/repos/:id/disable", post(disable_repo))
        .route("/api/repos/:id/remove", post(remove_repo))
        .route("/api/repos/:id/removal/review", post(review_removal_v2))
        .route("/api/repos/:id/removal/approve", post(approve_removal_v2))
        .route("/api/repos/:id/removal/continue", post(continue_removal_v2))
        .route(
            "/api/repos/:id/removal/request",
            get(lookup_removal_request_v2),
        )
        .route("/api/repos/:id/restore", post(restore_repo))
        .route("/api/repos/:id/removal/preview", get(get_removal_preview))
        .route("/api/repos/:id/removal", get(get_removal))
        .route("/api/repos/:id/sync", post(trigger_sync))
        .route("/api/repos/:id/import", post(start_repo_import))
        .route("/api/repos/:id/import/status", get(repo_import_status))
        .route(
            "/api/repos/:id/import/:operation_id/cancel",
            post(cancel_repo_import),
        )
        .route(
            "/api/repos/:id/import/:operation_id/reconcile",
            post(reconcile_repo_import),
        )
        .route(
            "/api/repos/:id/import/:operation_id/resume",
            post(resume_repo_import),
        )
        .route(
            "/api/repos/:id/svn-commit/:operation_id",
            get(svn_commit_status),
        )
        .route(
            "/api/repos/:id/svn-commit/:operation_id/reconcile",
            post(reconcile_svn_commit),
        )
        .route(
            "/api/repos/:id/git-push/:operation_id",
            get(git_push_status),
        )
        .route(
            "/api/repos/:id/git-push/:operation_id/reconcile",
            post(reconcile_git_push),
        )
        .route(
            "/api/repos/:id/import/cancel",
            post(cancel_repo_import_without_id),
        )
        .route("/api/repos/:id/credentials", get(get_credentials))
        .route("/api/repos/:id/credentials", post(save_credentials))
        .route(
            "/api/repos/:id/save-requests/:request_id",
            get(get_save_request),
        )
        .route("/api/repos/:id/branches", post(create_branch_pair))
        .route("/api/repos/:id/branches", get(list_branch_pairs))
        .route("/api/repos/:id/refresh", post(preview_pair_refresh))
        .route("/api/repos/:id/branch-pair", delete(delete_branch_pair))
        .route("/api/repos/:id/test-svn", post(test_repo_svn))
        .route("/api/repos/:id/test-git", post(test_repo_git))
        .route("/api/repos/:id/skip-commit", post(skip_commit))
        .route(
            "/api/repos/:id/skip-commit/context",
            get(skip_commit_context),
        )
        .route("/api/repos/:id/retry", post(retry_repo))
        .route("/api/repos/:id/hooks/pre-commit", get(get_pre_commit_hook))
        .merge(super::repo_tags::routes())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn list_repos(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<RepoSummary>>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;

    let repos = db
        .list_repositories()
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    let summaries: Vec<RepoSummary> = repos
        .into_iter()
        .map(|r| RepoSummary {
            id: r.id,
            name: r.name,
            parent_id: r.parent_id,
            svn_url: r.svn_url,
            svn_branch: r.svn_branch,
            git_provider: r.git_provider,
            git_repo: r.git_repo,
            git_branch: r.git_branch,
            sync_mode: r.sync_mode,
            enabled: r.enabled,
            created_at: r.created_at,
            updated_at: r.updated_at,
            status: if r.sync_status == "archived" {
                "archived".to_string()
            } else {
                "unknown".to_string()
            },
        })
        .collect();

    Ok(Json(summaries))
}

async fn create_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(mut body): Json<CreateRepoRequest>,
) -> Result<Json<RepoDetail>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }

    if body.name.is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }
    if body.svn_url.is_empty() {
        return Err(AppError::BadRequest("svn_url is required".into()));
    }
    require_valid_git_branch(&body.git_branch)?;
    require_valid_lfs_threshold(body.lfs_threshold_mb)?;
    require_usable_svn_address(&body.svn_url, &body.svn_branch)?;
    require_usable_git_api_url(&body.git_api_url)?;
    require_usable_git_repo_name(&body.git_repo)?;
    reposync_core::models::validate_path_rule_edits(
        None,
        &mut body.allowed_paths,
        &mut body.blocked_patterns,
    )
    .map_err(AppError::BadRequest)?;

    let payload = serde_json::to_vec(&body).map_err(|e| AppError::Internal(e.to_string()))?;
    let request_id = body.save_request_id.clone();
    let now = Utc::now().to_rfc3339();
    let repo_id = reposync_core::db::repo_scope_identity::new_human_repository_id();
    reposync_core::db::repo_scope_identity::validate_human_repository_id(&repo_id)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let repo = reposync_core::models::Repository {
        id: repo_id,
        name: body.name,
        svn_url: body.svn_url,
        svn_branch: body.svn_branch,
        svn_username: body.svn_username,
        git_provider: body.git_provider,
        git_api_url: body.git_api_url,
        git_repo: body.git_repo,
        git_branch: body.git_branch,
        sync_mode: body.sync_mode,
        poll_interval_secs: body.poll_interval_secs,
        lfs_threshold_mb: body.lfs_threshold_mb,
        auto_merge: body.auto_merge,
        enabled: body.enabled,
        created_by: Some(user_id.clone()),
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".to_string(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: body.allowed_paths.flatten(),
        blocked_patterns: body.blocked_patterns.flatten(),
        consecutive_errors: 0,
        teams_webhook_url: None,
    };

    let db = &state.db;

    if let Some(request_id) = request_id {
        let receipt = db
            .create_repository_once(&repo, &user_id, &request_id, &payload)
            .map_err(save_error)?;
        let known = db
            .get_repository(&receipt.repo_id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| {
                AppError::Conflict("created registration is no longer available".into())
            })?;
        let mut result = RepoDetail::from(known);
        result.save_receipt = Some(receipt);
        return Ok(Json(result));
    }
    db.insert_repository(&repo)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(Json(RepoDetail::from(repo)))
}

async fn get_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<RepoDetail>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;

    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    Ok(Json(enrich_repo_detail(db, RepoDetail::from(repo))?))
}

/// Refuse an LFS threshold that is negative or too large to convert to bytes.
fn require_valid_lfs_threshold(mb: i64) -> Result<(), AppError> {
    match reposync_core::models::lfs_threshold_mb_problem(mb) {
        None => Ok(()),
        Some(problem) => Err(AppError::BadRequest(format!("lfs_threshold_mb {problem}"))),
    }
}

/// Refuse an SVN address and branch sync could not build a branch URL from.
fn require_usable_svn_address(svn_url: &str, svn_branch: &str) -> Result<(), AppError> {
    match reposync_core::models::svn_branch_address_problem(svn_url, svn_branch) {
        None => Ok(()),
        Some(problem) => Err(AppError::BadRequest(format!(
            "svn_url or svn_branch is not usable: {problem}"
        ))),
    }
}

/// Refuse a Git API address that is not a plain http(s) or file URL. Empty is allowed.
fn require_usable_git_api_url(value: &str) -> Result<(), AppError> {
    match crate::api::setup::git_api_address_problem(value, true) {
        None => Ok(()),
        Some(problem) => Err(AppError::BadRequest(format!("git_api_url {problem}"))),
    }
}

/// Refuse a Git repository name with a space or control character in it.
fn require_usable_git_repo_name(value: &str) -> Result<(), AppError> {
    match crate::api::setup::git_repo_name_problem(value) {
        None => Ok(()),
        Some(problem) => Err(AppError::BadRequest(format!("git_repo {problem}"))),
    }
}

/// Refuse a pair Git branch the engine could not fetch or push.
fn require_valid_git_branch(name: &str) -> Result<(), AppError> {
    match reposync_core::git::git_branch_name_problem(name) {
        None => Ok(()),
        Some(problem) => Err(AppError::BadRequest(format!("git_branch {}", problem))),
    }
}

pub(crate) fn repository_settings_writable(db: &Database, id: &str) -> Result<(), AppError> {
    db.require_repository_import_released(id)
        .map_err(|e| save_error(e.into()))?;
    if db
        .managed_remove_blocks_new_work(id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Err(AppError::BadRequest(
            "repository removal is in progress or completed; the registration cannot be reactivated"
                .into(),
        ));
    }

    Ok(())
}

async fn update_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(mut body): Json<RepositorySettingsUpdate>,
) -> Result<Json<RepoDetail>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }

    let payload = serde_json::to_vec(&body).map_err(|e| AppError::Internal(e.to_string()))?;
    let db = &state.db;
    // Read holds first, then check the receipt before returning any refusal.
    // A concurrent copy of this request may have committed before the hold.
    let writable = repository_settings_writable(db, &id);
    if let Some(request_id) = &body.save_request_id {
        if let Some(receipt) = db
            .verified_repository_save_receipt(
                &user_id,
                request_id,
                RepositorySaveKind::Configuration,
                Some(&id),
                &payload,
            )
            .map_err(save_error)?
        {
            let current = db
                .get_repository(&id)
                .map_err(|e| AppError::Internal(e.to_string()))?
                .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
            let mut result = RepoDetail::from(current);
            result.save_receipt = Some(receipt);
            return Ok(Json(result));
        }
    }
    writable?;
    // Only a changed branch is checked, so a pair saved before this check
    // with a name Git refuses can still have its other settings edited.
    // The same holds for the LFS threshold, the two addresses and the Git
    // repository name.
    if body.git_branch().is_some()
        || body.lfs_threshold_mb().is_some()
        || body.svn_url().is_some()
        || body.svn_branch().is_some()
        || body.git_api_url().is_some()
        || body.git_repo().is_some()
        || body.allowed_paths.is_some()
        || body.blocked_patterns.is_some()
    {
        let stored = db
            .get_repository(&id)
            .map_err(|e| AppError::Internal(e.to_string()))?;
        reposync_core::models::validate_path_rule_edits(
            stored.as_ref(),
            &mut body.allowed_paths,
            &mut body.blocked_patterns,
        )
        .map_err(AppError::BadRequest)?;
        if let Some(branch) = body.git_branch() {
            if stored.as_ref().map(|r| r.git_branch.as_str()) != Some(branch) {
                require_valid_git_branch(branch)?;
            }
        }
        if let Some(mb) = body.lfs_threshold_mb() {
            if stored.as_ref().map(|r| r.lfs_threshold_mb) != Some(mb) {
                require_valid_lfs_threshold(mb)?;
            }
        }
        if let Some(stored) = stored.as_ref() {
            let svn_url = body.svn_url().unwrap_or(&stored.svn_url);
            let svn_branch = body.svn_branch().unwrap_or(&stored.svn_branch);
            if svn_url != stored.svn_url || svn_branch != stored.svn_branch {
                require_usable_svn_address(svn_url, svn_branch)?;
            }
            if let Some(api) = body.git_api_url() {
                if api != stored.git_api_url {
                    require_usable_git_api_url(api)?;
                }
            }
            if let Some(name) = body.git_repo() {
                if name != stored.git_repo {
                    require_usable_git_repo_name(name)?;
                }
            }
        }
    }

    let (current, receipt) = db
        .save_repository_settings(&id, &user_id, body, &payload)
        .map_err(save_error)?;
    let mut detail = RepoDetail::from(current);
    detail.save_receipt = receipt;
    Ok(Json(detail))
}

async fn delete_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    disable_repo_inner(&state, &headers, &id).await
}

/// Explicit pause/disable for new clients. Same non-destructive contract as legacy DELETE.
async fn disable_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    disable_repo_inner(&state, &headers, &id).await
}

async fn disable_repo_inner(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    id: &str,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }

    // Legacy DELETE stays non-destructive: disable only. Managed removal is
    // POST /api/repos/:id/remove and never runs from this route.
    let disabled = state
        .db
        .legacy_disable_repository(id)
        .map_err(|e| match e {
            DatabaseError::ImportBlocksDisable => AppError::BadRequest(e.to_string()),
            _ => AppError::Internal(format!("database error: {e}")),
        })?;
    if !disabled {
        return Err(AppError::NotFound("repository not found".into()));
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "action": "disable",
        "message": "repository disabled",
        "preservation": "registration, mappings, secrets, local files, and remotes are preserved",
        "enabled": false,
        "remote_git": "untouched",
        "remote_svn": "untouched",
        "managed_removal": false,
    })))
}

fn removal_recovery_payload(
    db: &reposync_core::db::Database,
    repo_id: &str,
) -> Result<Option<serde_json::Value>, AppError> {
    let tombstone = db
        .removal_tombstone(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(tombstone.map(|t| {
        serde_json::json!({
            "operation_id": t.operation_id,
            "name": t.name,
            "svn_url": t.svn_url,
            "svn_branch": t.svn_branch,
            "git_repo": t.git_repo,
            "git_branch": t.git_branch,
            "parent_id": t.parent_id,
            "last_svn_rev": t.last_svn_rev,
            "last_git_sha": t.last_git_sha,
            "commit_map_count": t.commit_map_count,
            "remote_git": t.remote_git,
            "remote_svn": t.remote_svn,
            "restore_supported": t.restore_supported,
            "retention": t.retention,
        })
    }))
}

fn removal_dependency_preview_json(
    db: &reposync_core::db::Database,
    repo_id: &str,
) -> Result<serde_json::Value, AppError> {
    let preview = db
        .removal_dependency_preview(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    serde_json::to_value(preview).map_err(|e| AppError::Internal(e.to_string()))
}

fn parent_removal_blocked_response(
    db: &reposync_core::db::Database,
    repo_id: &str,
    child_count: i64,
) -> Result<axum::response::Response, AppError> {
    let preview = removal_dependency_preview_json(db, repo_id)?;
    let message = format!(
        "parent removal is blocked while {child_count} child registration(s) exist; remove child branch pairs first — children are not removed automatically"
    );
    let body = serde_json::json!({
        "ok": false,
        "action": "managed_remove",
        "state": "blocked",
        "message": message,
        "parent_removal_blocked": true,
        "child_count": child_count,
        "dependency_preview": preview,
        "retryable": false,
        "registration_listed": true,
    });
    Ok((StatusCode::CONFLICT, Json(body)).into_response())
}

fn removal_response(
    db: &reposync_core::db::Database,
    operation: &reposync_core::db::managed_remove::ManagedRemoveOperation,
    registration_listed: bool,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    use reposync_core::db::managed_remove::ManagedRemoveState;
    let status = match operation.state {
        ManagedRemoveState::Completed => StatusCode::OK,
        ManagedRemoveState::Failed | ManagedRemoveState::ReconciliationRequired => {
            StatusCode::CONFLICT
        }
        ManagedRemoveState::Queued
        | ManagedRemoveState::Cancelling
        | ManagedRemoveState::Running => StatusCode::ACCEPTED,
    };
    let retryable = !operation.state.is_terminal_success()
        && operation.reviewed.as_ref().is_none_or(|p| {
            p.git.phase != reposync_core::db::managed_remove::DeletionPhase::ReconciliationRequired
                && p.svn.phase
                    != reposync_core::db::managed_remove::DeletionPhase::ReconciliationRequired
        });
    let message = operation.outcome_detail.clone().unwrap_or_else(|| {
        match operation.state {
            ManagedRemoveState::Completed => {
                if operation.restore_supported {
                    "removed from RepoSync; remote Git and SVN history were not modified; registration can be restored while recovery metadata remains"
                } else {
                    "removed from RepoSync; remote Git and SVN history were not modified; restore is not supported"
                }
            }
            ManagedRemoveState::Cancelling | ManagedRemoveState::Queued | ManagedRemoveState::Running => {
                "removal is waiting for in-flight work to stop; local data was not deleted"
            }
            ManagedRemoveState::Failed => "local cleanup failed; removal was not completed",
            ManagedRemoveState::ReconciliationRequired => {
                "removal is blocked by an unresolved external effect; registration and local data were kept"
            }
        }
        .to_string()
    });
    let recovery = removal_recovery_payload(db, &operation.repo_id)?;
    let partial_cleanup = if matches!(
        operation.state,
        ManagedRemoveState::Failed | ManagedRemoveState::ReconciliationRequired
    ) {
        Some(serde_json::json!({
            "outcome_detail": operation.outcome_detail,
            "registration_listed": registration_listed,
            "remote_git": operation.remote_git,
            "remote_svn": operation.remote_svn,
            "retry_is_local_cleanup_only": operation.reviewed.as_ref().is_none_or(|p|p.git.phase.is_verified()&&p.svn.phase.is_verified()),
        }))
    } else {
        None
    };
    Ok((
        status,
        Json(serde_json::json!({
            "ok": operation.state.is_terminal_success(),
            "action": "managed_remove",
            "archive_pair": operation.archives_pair(),
            "state": operation.state,
            "operation_id": operation.id,
            "updated_at": operation.updated_at,
            "message": message,
            "remote_git": operation.remote_git,
            "remote_svn": operation.remote_svn,
            "restore_supported": operation.restore_supported,
            "retryable": retryable,
            "registration_listed": registration_listed,
            "recovery": recovery,
            "partial_cleanup": partial_cleanup,
            "protocol": operation.version,
            "request_id": (operation.version==2).then_some(&operation.request_id),
            "review_pin": operation.reviewed.as_ref().map(|p|&p.plan.approval_digest),
            "reviewed": operation.reviewed.as_ref().map(|p|serde_json::json!({"git":p.git,"svn":p.svn,"cleanup_started":p.cleanup_started,"cleanup_completed":p.cleanup_completed,"cleanup_errors":p.cleanup_errors})),
        })),
    ))
}

fn registration_listed(db: &Database, repo_id: &str) -> Result<bool, AppError> {
    Ok(db
        .get_repository(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some())
}

async fn signal_import_stop(state: &AppState, repo_id: &str) {
    if let Ok(Some(active)) = state.db.active_import_operation(repo_id) {
        if !active.state.is_terminal() {
            let _ = state.db.request_import_cancel(repo_id, &active.id);
        }
    }
    let progress = state.get_repo_import_progress(repo_id).await;
    let mut progress = progress.write().await;
    progress.cancel_requested = true;
    progress
        .cancel_signal
        .store(true, std::sync::atomic::Ordering::Release);
}

#[derive(Deserialize, Default)]
struct ManagedRemoveQuery {
    #[serde(default)]
    explicit_remote_deletion_opts: bool,
    delete_git: Option<bool>,
    delete_svn: Option<bool>,
}

async fn restore_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<axum::response::Response, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    if reposync_core::managed_remove::validate_repo_id(&id).is_err() {
        return Err(AppError::BadRequest(
            "repository id is not a single safe path component".into(),
        ));
    }
    use reposync_core::db::managed_remove::RestoreAdvance;
    match state.db.restore_managed_registration(&id) {
        Ok(RestoreAdvance::Restored { repo }) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "action": "managed_restore",
                "state": "restored",
                "repo_id": repo.id,
                "enabled": repo.enabled,
                "message": "registration restored from recovery metadata; sync remains disabled until explicitly enabled",
            })),
        )
            .into_response()),
        Ok(RestoreAdvance::AlreadyListed { repo }) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "action": "managed_restore",
                "state": "already_listed",
                "repo_id": repo.id,
                "enabled": repo.enabled,
                "message": "registration is already active",
            })),
        )
            .into_response()),
        Err(reposync_core::errors::DatabaseError::NotFound { .. }) => {
            Err(AppError::NotFound("removal recovery record not found".into()))
        }
        Err(error) => {
            let message = error.to_string();
            Ok((
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "ok": false,
                    "action": "managed_restore",
                    "state": "not_available",
                    "message": message,
                })),
            )
                .into_response())
        }
    }
}

async fn remove_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Query(opts): Query<ManagedRemoveQuery>,
) -> Result<axum::response::Response, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    if reposync_core::managed_remove::validate_repo_id(&id).is_err() {
        return Err(AppError::BadRequest(
            "repository id is not a single safe path component".into(),
        ));
    }
    if reposync_core::db::managed_remove::archived_pair(&state.db.conn(), &id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Ok(removal_v2_refusal(
            "archived pair is terminal; removal and reattachment are not supported",
        ));
    }
    if opts.explicit_remote_deletion_opts
        && (opts.delete_git.unwrap_or(false) || opts.delete_svn.unwrap_or(false))
    {
        return Ok((StatusCode::CONFLICT,Json(serde_json::json!({
            "ok":false,"action":"managed_remove","state":"blocked","remote_git":"untouched","remote_svn":"untouched",
            "registration_listed":registration_listed(&state.db,&id)?,"retryable":false,"review_required":true,
            "message":"Remote deletion requires an exact-target review and explicit approval through /removal/review and /removal/approve. This legacy request performed no remote deletion or local cleanup."
        }))).into_response());
    }
    let request_id = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("managed-remove")
        .to_string();

    let advance = state
        .db
        .prepare_managed_remove(&id, &user_id, &request_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    use reposync_core::db::managed_remove::{RemovalAdvance, RemovalBlocker};
    let operation = match advance {
        RemovalAdvance::NotFound => {
            return Err(AppError::NotFound("repository not found".into()));
        }
        RemovalAdvance::ParentBlocked { child_count } => {
            return parent_removal_blocked_response(&state.db, &id, child_count);
        }
        RemovalAdvance::Completed { operation } => {
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            return Ok((status, body).into_response());
        }
        RemovalAdvance::Waiting { operation, blocker } => {
            if matches!(blocker, RemovalBlocker::ImportRunning) {
                signal_import_stop(&state, &id).await;
            }
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            return Ok((status, body).into_response());
        }
        RemovalAdvance::Cleanup { operation } => operation,
    };

    let progress = state.get_repo_import_progress(&id).await;
    let phase = progress.read().await.phase.clone();
    let memory_active = !matches!(
        phase,
        ImportPhase::Idle | ImportPhase::Completed | ImportPhase::Failed | ImportPhase::Cancelled
    );
    if memory_active || reposync_core::busy::is_busy(&id) {
        signal_import_stop(&state, &id).await;
        let operation = state
            .db
            .note_removal_waiting(
                &id,
                &operation.id,
                "in-process worker still holds the repository; local data was not deleted",
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let listed = registration_listed(&state.db, &id)?;
        let (status, body) = removal_response(&state.db, &operation, listed)?;
        return Ok((status, body).into_response());
    }
    let Some(_busy) = reposync_core::busy::try_acquire(&id) else {
        let operation = state
            .db
            .note_removal_waiting(
                &id,
                &operation.id,
                "in-process worker still holds the repository; local data was not deleted",
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let listed = registration_listed(&state.db, &id)?;
        let (status, body) = removal_response(&state.db, &operation, listed)?;
        return Ok((status, body).into_response());
    };
    let advance = state
        .db
        .prepare_managed_remove(&id, &user_id, &request_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let operation = match advance {
        RemovalAdvance::Cleanup { operation } => operation,
        RemovalAdvance::Completed { operation } => {
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            return Ok((status, body).into_response());
        }
        RemovalAdvance::Waiting { operation, blocker } => {
            if matches!(blocker, RemovalBlocker::ImportRunning) {
                signal_import_stop(&state, &id).await;
            }
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            return Ok((status, body).into_response());
        }
        RemovalAdvance::ParentBlocked { child_count } => {
            return parent_removal_blocked_response(&state.db, &id, child_count);
        }
        RemovalAdvance::NotFound => {
            return Err(AppError::NotFound("repository not found".into()));
        }
    };

    use reposync_core::db::managed_remove::ManagedRemoveRemoteOutcome;
    let remote_outcome = ManagedRemoveRemoteOutcome {
        remote_git: if operation.remote_git.is_empty() {
            "untouched".into()
        } else {
            operation.remote_git.clone()
        },
        remote_svn: if operation.remote_svn.is_empty() {
            "untouched".into()
        } else {
            operation.remote_svn.clone()
        },
    };

    let data_dir = state.config.daemon.data_dir.clone();
    let cleanup = reposync_core::managed_remove::remove_owned_repo_tree(&data_dir, &id);
    if let Err(error) = cleanup {
        let operation = state
            .db
            .fail_managed_remove_with_remote(
                &id,
                &operation.id,
                &error.to_string(),
                Some(&remote_outcome),
            )
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let listed = registration_listed(&state.db, &id)?;
        let (status, body) = removal_response(&state.db, &operation, listed)?;
        return Ok((status, body).into_response());
    }
    match state
        .db
        .complete_managed_remove(&id, &operation.id, &remote_outcome)
    {
        Ok(operation) => {
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            Ok((status, body).into_response())
        }
        Err(error) => {
            let operation = state
                .db
                .fail_managed_remove_with_remote(
                    &id,
                    &operation.id,
                    &error.to_string(),
                    Some(&remote_outcome),
                )
                .map_err(|e| AppError::Internal(e.to_string()))?;
            let listed = registration_listed(&state.db, &id)?;
            let (status, body) = removal_response(&state.db, &operation, listed)?;
            Ok((status, body).into_response())
        }
    }
}

async fn get_removal_preview(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<axum::response::Response, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if reposync_core::managed_remove::validate_repo_id(&id).is_err() {
        return Err(AppError::BadRequest(
            "repository id is not a single safe path component".into(),
        ));
    }
    let preview = removal_dependency_preview_json(&state.db, &id)?;
    let active = state
        .db
        .managed_removal(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let (status, active_removal) = if let Some(operation) = active {
        let listed = registration_listed(&state.db, &id)?;
        let (op_status, op_body) = removal_response(&state.db, &operation, listed)?;
        (op_status, Some(op_body.0))
    } else {
        (StatusCode::OK, None)
    };
    let body = serde_json::json!({
        "ok": true,
        "action": "removal_preview",
        "dependency_preview": preview,
        "active_removal": active_removal,
    });
    Ok((status, Json(body)).into_response())
}

#[derive(Deserialize)]
struct ManagedRemovalStatusQuery {
    operation_id: Option<String>,
}

async fn get_removal(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ManagedRemovalStatusQuery>,
) -> Result<axum::response::Response, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    let operation = if let Some(operation_id) = query.operation_id.as_deref() {
        state
            .db
            .managed_removal_operation(&id, operation_id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| AppError::NotFound("managed removal operation not found".into()))?
    } else {
        state
            .db
            .managed_removal(&id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| AppError::NotFound("managed removal not found".into()))?
    };
    let listed = registration_listed(&state.db, &id)?;
    let (status, body) = removal_response(&state.db, &operation, listed)?;
    Ok((status, body).into_response())
}

/// Why the scheduler would skip this pair for lack of a usable import baseline, if it
/// would. The scheduler asks the same question before every cycle; a request it would
/// skip is not queued, so that it does not run unasked once an import finishes.
fn sync_not_ready_after_import(db: &Database, id: &str) -> Option<(&'static str, &'static str)> {
    match resolve_repo_import_baseline(db, id) {
        Ok(RepoImportBaseline::Verified { .. }) => None,
        Ok(RepoImportBaseline::Pending) => Some((
            "not_imported",
            "This repository has not been imported yet. Run the import first",
        )),
        Ok(RepoImportBaseline::ReconciliationRequired { reason, detail }) => {
            info!(repo_id = %id, %reason, %detail, "manual sync not queued: import baseline not usable");
            Some((
                "import_unfinished",
                "Sync waits until this repository's import is finished or reconciled",
            ))
        }
        Err(error) => {
            warn!(repo_id = %id, %error, "could not read the import baseline for a manual sync request");
            Some((
                "not_checked",
                "Could not check whether this repository is ready to sync. Try again",
            ))
        }
    }
}

/// The name of the user a request's session belongs to, for an audit entry. `None` for
/// the single-password session, which belongs to no user. The session itself was
/// already validated by the caller; this only reads who it is.
fn session_username(db: &Database, headers: &axum::http::HeaderMap) -> Option<String> {
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))?;
    let session = db.get_session(token).ok().flatten()?;
    // A session whose user can no longer be read is still named, by its user id, as the
    // conflict decision record does.
    Some(
        db.get_user(&session.user_id)
            .ok()
            .flatten()
            .map(|user| user.username)
            .unwrap_or(session.user_id),
    )
}

async fn trigger_sync(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    reject_held_import(db, &id)?;
    if db
        .managed_remove_blocks_new_work(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Err(AppError::BadRequest(
            "repository removal is in progress or completed; sync was not started".into(),
        ));
    }

    // Scheduled sync skips a pair whose stored settings it cannot use.
    // Say so here instead of reporting a sync that will not run.
    if let Some(problem) = repo.sync_configuration_problem() {
        return Err(AppError::BadRequest(format!(
            "sync cannot run for this repository until its settings are corrected: {problem}"
        )));
    }

    // Check import progress for this repo to give useful status.
    let progress = state.get_repo_import_progress(&id).await;
    let p = progress.read().await;
    let import_phase = format!("{:?}", p.phase).to_lowercase();

    // Ask the scheduler to sync this pair without waiting out the poll
    // interval, then wake it. A pair with sync turned off is not queued: it
    // would run the moment sync is turned back on.
    use reposync_core::db::queries::ManualSyncRequest;
    let mut retry_after_secs = None;
    // Why the request was not queued, when it was not. A pair that is
    // paused after an error, or held until a write is reconciled, is not
    // queued either: the scheduler skips it, and the request would run
    // unasked once the pause or hold is lifted.
    let not_queued = if !repo.enabled {
        Some(("disabled", "Sync is turned off for this repository"))
    } else if repo.sync_status == "error_paused" {
        Some((
            "paused",
            "Sync is paused after an error. Resume sync for this repository, then ask again",
        ))
    } else if sync_held_for_reconciliation(db, &id)? {
        Some((
            "held",
            "Sync is held until an unconfirmed write is reconciled for this repository",
        ))
    } else if sync_held_by_branch_pair_publish(db, &id, repo.parent_id.as_deref())? {
        Some((
            "publishing",
            "A branch pair is being published for this repository. Sync starts again when \
             that finishes or is reconciled",
        ))
    } else if reposync_core::db::pair_refresh_operations::require_no_pair_refresh_hold(
        &db.conn(),
        Some(&id),
    )
    .is_err()
    {
        // The same read the status page uses. It refuses for a hold and also
        // for a refresh record it cannot validate; the scheduler's writer
        // window refuses the pair in both cases.
        Some((
            "refreshing",
            "A pair refresh holds this repository, or its refresh record needs inspection. \
             Sync starts again when that is finished or reconciled",
        ))
    } else if let Some(not_ready) = sync_not_ready_after_import(db, &id) {
        Some(not_ready)
    } else {
        match db.request_manual_sync(&id) {
            Ok(ManualSyncRequest::Recorded | ManualSyncRequest::AlreadyWaiting) => None,
            Ok(ManualSyncRequest::TooSoon {
                retry_after_secs: wait,
            }) => {
                retry_after_secs = Some(wait);
                Some((
                    "too_soon",
                    "A requested sync for this repository started moments ago",
                ))
            }
            Err(error) => {
                warn!(repo_id = %id, %error, "could not record the manual sync request");
                Some(("not_recorded", "The sync request could not be recorded"))
            }
        }
    };
    let queued = not_queued.is_none();
    if queued {
        // Wakes are folded by the scheduler. Full: a queued inspection will
        // see the request. Closed: the scheduler is stopping, and the stored
        // request expires.
        let _ = state.sync_trigger.try_send(());
    }
    let (reason, message) = match not_queued {
        Some((reason, message)) => (Some(reason), message),
        None => (None, "Sync triggered"),
    };

    // The audit entry says what happened to the request, not only that it was made.
    info!(repo_id = %id, queued, ?reason, "manual sync requested for repository");
    let details = if queued {
        format!("Manual sync triggered for repo '{}' ({})", repo.name, id)
    } else {
        format!(
            "Manual sync asked for repo '{}' ({}) but not queued: {}",
            repo.name, id, message
        )
    };
    // Tagged with the pair, so the Audit page's repository filter finds it, and with
    // the signed-in user when the session belongs to one.
    let asked_by = session_username(db, &headers);
    let _ = db.insert_audit_log_with_repo(reposync_core::db::queries::AuditLogInput {
        action: "sync_trigger",
        direction: Some("api"),
        svn_rev: None,
        git_sha: None,
        author: asked_by.as_deref(),
        details: Some(&details),
        success: true,
        repo_id: Some(&id),
    });

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": message,
        "repo_name": repo.name,
        "enabled": repo.enabled,
        "queued": queued,
        "not_queued_reason": reason,
        "retry_after_secs": retry_after_secs,
        "import_phase": import_phase,
    })))
}

// ---------------------------------------------------------------------------
// Per-repo import
// ---------------------------------------------------------------------------

/// Whether the scheduler is skipping this pair until an operator reconciles
/// an unconfirmed git-to-svn commit or svn-to-git push. An unfinished write
/// that is still in flight is not a hold.
fn sync_held_for_reconciliation(db: &Database, repo_id: &str) -> Result<bool, AppError> {
    use reposync_core::db::git_push_operations::GitPushOperationState;
    use reposync_core::db::svn_commit_operations::SvnCommitOperationState;
    let commit_held = db
        .active_svn_commit_operation(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some_and(|op| {
            op.state == SvnCommitOperationState::ReconciliationRequired && !op.resume_authorized
        });
    let push_held = db
        .active_git_push_operation(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some_and(|op| {
            op.state == GitPushOperationState::ReconciliationRequired && !op.resume_authorized
        });
    Ok(commit_held || push_held)
}

/// Whether an unfinished branch-pair publish owns this pair: one it started as
/// the parent, or the one that is creating it as the child. The scheduler
/// skips the pair for as long as that lasts.
fn sync_held_by_branch_pair_publish(
    db: &Database,
    repo_id: &str,
    parent_id: Option<&str>,
) -> Result<bool, AppError> {
    let unfinished = |owner: &str| {
        db.latest_late_pair_publish_operation(owner)
            .map(|op| op.filter(|op| !op.state.is_terminal()))
            .map_err(|e| AppError::Internal(e.to_string()))
    };
    if unfinished(repo_id)?.is_some() {
        return Ok(true);
    }
    Ok(match parent_id {
        Some(parent_id) => {
            unfinished(parent_id)?.is_some_and(|op| op.child_repo_id.as_deref() == Some(repo_id))
        }
        None => false,
    })
}

fn reject_held_import(db: &Database, repo_id: &str) -> Result<(), AppError> {
    if db
        .active_import_operation(repo_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some()
    {
        Err(AppError::BadRequest(
            "repository has active or unresolved import work".into(),
        ))
    } else {
        Ok(())
    }
}

fn import_write_error(error: DatabaseError) -> AppError {
    match error {
        DatabaseError::ImportTargetChanged => AppError::Conflict(error.to_string()),
        DatabaseError::Other(message) => AppError::BadRequest(message),
        other => AppError::Internal(format!("import operation persistence failed: {other}")),
    }
}

/// Record a terminal import outcome on the database that already admitted the
/// operation. Returns the original detail when that write fails. Does not open
/// another database or acquire a lease.
fn persist_admitted_outcome(
    db: &Database,
    repo_id: &str,
    operation_id: &str,
    state: ImportOperationState,
    detail: &str,
) -> Option<String> {
    match db.finish_import_operation(repo_id, operation_id, state, detail) {
        Ok(_) => None,
        Err(error) => {
            error!(
                repo_id,
                first_error = detail,
                error = %error,
                "failure persistence failed"
            );
            Some(detail.to_string())
        }
    }
}

fn note_unpersisted_import_failure(slot: &mut Option<String>, missed: Option<String>) {
    if slot.is_none() {
        *slot = missed;
    }
}

/// Stored by `resume_import_operation` while the resumed run is still
/// non-terminal. It is not a failure, so it must not hide an unpersisted one.
const RESUME_CHECKPOINT_DETAIL: &str = "Resuming import from durable checkpoint";

/// A stored failure detail wins. The resume checkpoint note does not: an
/// unpersisted failure from `errors` is shown instead. `errors` must be this
/// attempt only; resume clears the reused progress list when it starts.
/// Lifecycle on `object` is left unchanged.
fn apply_import_failure_evidence(
    object: &mut serde_json::Map<String, serde_json::Value>,
    outcome_detail: Option<&str>,
    errors: &[String],
) {
    let durable = outcome_detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty());
    let unpersisted = errors
        .iter()
        .map(|detail| detail.trim())
        .find(|detail| !detail.is_empty());
    if let Some(detail) = durable {
        if detail == RESUME_CHECKPOINT_DETAIL {
            if let Some(first) = unpersisted {
                object.insert("outcome_detail".into(), serde_json::json!(first));
                object.insert("error".into(), serde_json::json!(first));
                return;
            }
        }
        object.insert("outcome_detail".into(), serde_json::json!(detail));
        return;
    }
    if let Some(first) = unpersisted {
        object.insert("outcome_detail".into(), serde_json::json!(first));
        object.insert("error".into(), serde_json::json!(first));
    }
}

struct ChildAdmissionIdentity<'a> {
    fingerprint: &'a str,
    git_branch: &'a str,
    svn_branch: &'a str,
}

/// Propagate a child-admission refusal from the admitted handle. A stored
/// first detail is included only when the latest operation matches this
/// request's fingerprint, branches, and non-terminal lifecycle. A missing
/// identity, or a completed operation for another branch, returns only the
/// current refusal. This does not open a database or repair a lease.
fn propagate_child_admission_refusal(
    db: &Database,
    parent_id: &str,
    refusal: &LatePairPublishRefusal,
    identity: Option<ChildAdmissionIdentity<'_>>,
) -> AppError {
    let reported = refusal.error_message();
    let Some(identity) = identity else {
        return AppError::BadRequest(reported);
    };
    if refusal.reason == "database_error" {
        if let Ok(Some(op)) = db.latest_late_pair_publish_operation(parent_id) {
            let same_operation = op.target_fingerprint == identity.fingerprint
                && op.git_branch == identity.git_branch
                && op.svn_branch == identity.svn_branch
                && !op.state.is_terminal();
            if same_operation {
                if let Some(first) = op
                    .outcome_detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|detail| !detail.is_empty())
                {
                    if first != refusal.detail.trim() && !reported.contains(first) {
                        return AppError::BadRequest(format!(
                            "{first}; persistence reported {reported}"
                        ));
                    }
                }
            }
        }
    }
    AppError::BadRequest(reported)
}

struct ImportPreparationGuard<'a> {
    db: &'a Database,
    repo_id: String,
    operation_id: String,
    armed: bool,
    cleanup_unconfirmed: bool,
}

impl Drop for ImportPreparationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let outcome = self
            .db
            .get_import_operation(&self.repo_id, &self.operation_id);
        let (state, detail) = if self.cleanup_unconfirmed {
            (
                ImportOperationState::ReconciliationRequired,
                "preparation command cleanup unconfirmed; inspect local work and target",
            )
        } else {
            match outcome {
                Ok(Some(op))
                    if op.cancel_requested
                        && op.last_local_svn_rev.is_none()
                        && op.intended_git_sha.is_none() =>
                {
                    (
                        ImportOperationState::Cancelled,
                        "cancelled during quiesced preparation",
                    )
                }
                _ => (
                    ImportOperationState::ReconciliationRequired,
                    "preparation stopped before worker start; inspect local work and target",
                ),
            }
        };
        if let Err(e) =
            self.db
                .finish_import_operation(&self.repo_id, &self.operation_id, state, detail)
        {
            error!(repo_id = %self.repo_id, error = %e, "failed to persist import preparation outcome");
        }
    }
}

#[derive(serde::Deserialize, Default)]
struct ImportQuery {
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    import_mode: Option<String>,
    #[serde(default)]
    svn_revision: Option<String>,
}

#[derive(serde::Deserialize, Default)]
struct StartImportBody {
    #[serde(default)]
    import_mode: Option<String>,
    #[serde(default)]
    svn_revision: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TeamImportMode {
    Full,
    Snapshot,
}

fn parse_team_import_mode(raw: Option<&str>) -> Result<TeamImportMode, AppError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("full") | Some("full-history") | Some("full_history") => {
            Ok(TeamImportMode::Full)
        }
        Some("snapshot") => Ok(TeamImportMode::Snapshot),
        Some(other) => Err(AppError::BadRequest(format!(
            "import_mode must be full or snapshot, got {other}"
        ))),
    }
}

async fn start_repo_import(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    axum::extract::Query(import_query): axum::extract::Query<ImportQuery>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let db = &state.db;
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // 1. Load repo config from DB
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    // A pair saved before branch names were checked must not reach Git.
    require_valid_git_branch(&repo.git_branch)?;
    if db
        .managed_remove_blocks_new_work(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Err(AppError::BadRequest(
            "repository removal is in progress or completed; import was not started".into(),
        ));
    }

    // This cancellation increment cannot account for the legacy reset's
    // destructive local cleanup and force-push. Refuse before enrollment or
    // any workdir, credential, checkpoint, mapping, or target mutation.
    if import_query.reset {
        return Err(AppError::BadRequest(
            "Reset & Reimport is unavailable while safe import cancellation is in effect; request a separately reviewed recovery plan".into(),
        ));
    }

    let body: StartImportBody = if body.is_empty() {
        StartImportBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::BadRequest(format!("invalid import request body: {e}")))?
    };
    let import_mode = parse_team_import_mode(
        body.import_mode
            .as_deref()
            .or(import_query.import_mode.as_deref()),
    )?;
    let requested_revision = body
        .svn_revision
        .as_deref()
        .or(import_query.svn_revision.as_deref());
    if import_mode == TeamImportMode::Full && requested_revision.is_some() {
        return Err(AppError::BadRequest(
            "svn_revision is only valid with import_mode=snapshot".into(),
        ));
    }

    // Resolve credentials before any durable import transition or worker claim.
    let svn_password = chain_secret(db, &id, "secret_svn_password")?.unwrap_or_default();
    let git_token_state = chain_state(db, &id, "secret_git_token")?;
    let git_token = git_token_state.value.clone().filter(|v| !v.is_empty());

    if let Some(previous) = db
        .latest_import_operation(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        if previous.request_id == request_id && previous.initiator_id == user_id {
            return Ok(Json(
                serde_json::json!({"ok":true,"message":"Import request already recorded",
                "operation_id":previous.id,"lifecycle":previous.state}),
            ));
        }
    }
    if db
        .active_import_operation(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_some()
    {
        return Err(AppError::BadRequest(
            "repository import is active or held for reconciliation".into(),
        ));
    }
    if !resolve_repo_import_baseline(db, &id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .is_pending()
    {
        return Err(AppError::BadRequest(
            "repository import baseline is not pending; refusing implicit full replay".into(),
        ));
    }
    let registrations = db
        .list_repositories()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if registrations.iter().any(|other| {
        other.id != id
            && other.git_api_url == repo.git_api_url
            && other.git_repo == repo.git_repo
            && other.git_branch == repo.git_branch
    }) {
        return Err(AppError::BadRequest(
            "another repository registration shares this Git target".into(),
        ));
    }

    // 2. Check if an import is already running for this repo
    let progress = state.get_repo_import_progress(&id).await;
    {
        let p = progress.read().await;
        if p.phase == ImportPhase::Importing {
            return Ok(Json(serde_json::json!({
                "ok": false,
                "message": "An import is already running for this repository",
            })));
        }
    }

    // 2b. RS-C07 (#64): acquire exclusive writer ownership before any mutable
    // prep that touches this repo's Git/SVN working tree. If the scheduler is
    // currently in the middle of a cycle we wait briefly for it to finish
    // before starting the import. The guard is moved into the background task
    // and released when the import completes.
    let busy_guard = {
        let mut guard = None;
        for attempt in 0..30 {
            if let Some(active) = db
                .active_import_operation(&id)
                .map_err(|e| AppError::Internal(e.to_string()))?
            {
                if active.request_id == request_id && active.initiator_id == user_id {
                    return Ok(Json(
                        serde_json::json!({"ok":true,"message":"Import request already recorded",
                        "operation_id":active.id,"lifecycle":active.state}),
                    ));
                }
                return Err(AppError::BadRequest(
                    "repository import is active or held".into(),
                ));
            }
            if let Some(g) = reposync_core::busy::try_acquire(&id) {
                guard = Some(g);
                break;
            }
            if attempt == 0 {
                info!(repo_id = %id, "waiting for in-flight sync cycle to finish before import");
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        match guard {
            Some(g) => g,
            None => {
                return Ok(Json(serde_json::json!({
                    "ok": false,
                    "message": "A sync cycle is currently running for this repository. Please retry in a moment.",
                })));
            }
        }
    };

    let workdir = state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(&id)
        .join("git-repo");
    let operation = db
        .create_managed_import_operation(&repo, &user_id, &request_id, &workdir)
        .map_err(import_write_error)?;
    let operation_id = operation.id.clone();
    let mut preparation_guard = ImportPreparationGuard {
        db,
        repo_id: id.clone(),
        operation_id: operation_id.clone(),
        armed: true,
        cleanup_unconfirmed: false,
    };

    // 3. Reset progress only after credentials are known to be usable.
    {
        let mut p = progress.write().await;
        *p = ImportProgress::default();
        p.phase = ImportPhase::Importing;
        p.started_at = Some(chrono::Utc::now().to_rfc3339());
    }
    debug!(
        repo_id = %id,
        git_token_found = git_token.is_some(),
        "resolved import credentials via credential chain"
    );

    // 5. Build SVN import URL
    let svn_import_url = reposync_core::svn::operand::configured_branch_url(
        &repo.svn_url,
        if repo.svn_branch.is_empty() {
            "trunk"
        } else {
            &repo.svn_branch
        },
    )
    .map_err(|error| AppError::BadRequest(redact_vcs_error_detail(&error.to_string())))?;

    info!(repo_id = %id, svn_import_url = %svn_import_url, "starting per-repo import");

    let svn_client = SvnClient::new(&svn_import_url, &repo.svn_username, &svn_password)
        .with_cancel_signal(progress.read().await.cancel_signal.clone());

    // 6. Build the git repo path: {data_dir}/repos/{repo_id}/git-repo
    let data_dir = state.config.daemon.data_dir.clone();
    let git_repo_path = data_dir.join("repos").join(&id).join("git-repo");

    std::fs::create_dir_all(&git_repo_path)
        .map_err(|e| AppError::Internal(format!("failed to create repo dir: {}", e)))?;

    // 7. Build clone URL from repo config
    let clone_url = reposync_core::git::remote_url::derive_git_remote_url(
        &repo.git_api_url,
        None,
        &repo.git_repo,
    );

    let git_client = if git_repo_path.join(".git").exists() {
        GitClient::new(&git_repo_path)
            .map_err(|e| AppError::Internal(format!("failed to open git repo: {}", e)))?
    } else {
        // A missing/unreachable target must never be replaced with a fresh
        // local repository. Supervise the clone and its descendants.
        let mut clone = tokio::process::Command::new("git");
        clone
            .arg("clone")
            .arg("--")
            .arg(&clone_url)
            .arg(&git_repo_path);
        // The token is sent to the clone URL's own origin only.
        reposync_core::git::subprocess_auth::apply_git_http_auth_tokio_optional(
            &mut clone,
            reposync_core::git::GitHttpAuth::for_remote_url_optional(
                git_token.as_deref(),
                &clone_url,
            )
            .as_ref(),
        );
        let signal = progress.read().await.cancel_signal.clone();
        let output =
            reposync_core::process::run(clone, std::time::Duration::from_secs(300), Some(&signal))
                .await
                .map_err(|e| {
                    preparation_guard.cleanup_unconfirmed =
                        reposync_core::process::cleanup_unconfirmed(&e);
                    AppError::Internal(format!("Git clone stopped or timed out: {e}"))
                })?;
        if !output.status.success() {
            return Err(AppError::BadRequest(format!(
                "Git target could not be cloned (exit {:?}); import held for inspection",
                output.status.code()
            )));
        }
        GitClient::new(&git_repo_path)
            .map_err(|e| AppError::Internal(format!("failed to open cloned git repo: {e}")))?
    };

    // An empty bare target often advertises master even when this managed
    // repository is configured for main. Align unborn HEAD before replay.
    git_client
        .ensure_head_on_branch(&repo.git_branch)
        .map_err(|e| AppError::Internal(format!("failed to select import branch: {e}")))?;

    // 8. Configure git remote credentials
    reposync_core::git::apply_git_credential_chain_state(&git_client, "origin", &git_token_state)
        .map_err(|e| AppError::Internal(format!("failed to set git credentials: {}", e)))?;

    {
        let mut inspect = tokio::process::Command::new("git");
        inspect
            .args([
                "ls-remote",
                "--exit-code",
                "origin",
                &format!("refs/heads/{}", repo.git_branch),
            ])
            .current_dir(&git_repo_path);
        reposync_core::git::subprocess_auth::apply_git_http_auth_tokio_optional(
            &mut inspect,
            git_client
                .http_auth_for_remote("origin", git_token_state.value.as_deref())
                .as_ref(),
        );
        let signal = progress.read().await.cancel_signal.clone();
        let remote =
            reposync_core::process::run(inspect, std::time::Duration::from_secs(60), Some(&signal))
                .await
                .map_err(|e| {
                    preparation_guard.cleanup_unconfirmed =
                        reposync_core::process::cleanup_unconfirmed(&e);
                    AppError::Internal(format!("Git target inspection stopped or timed out: {e}"))
                })?;
        match remote.status.code() {
            Some(0) => {
                return Err(AppError::BadRequest(
                    "Git target branch already exists; import baseline requires review".into(),
                ))
            }
            Some(2) => {}
            _ => {
                return Err(AppError::BadRequest(
                    "Git target could not be inspected; import held for review".into(),
                ))
            }
        }
    }

    if reposync_core::snapshot::snapshot_workdir_is_born(&git_repo_path).unwrap_or(false) {
        return Err(AppError::BadRequest(
            "existing non-empty Git workdir refuses import overwrite; choose a new target".into(),
        ));
    }

    let snapshot_pin = if import_mode == TeamImportMode::Snapshot {
        db.mark_snapshot_import_request(&id, &operation_id)
            .map_err(import_write_error)?;
        let requested = match reposync_core::snapshot::SnapshotRevision::parse(requested_revision) {
            Ok(requested) => requested,
            Err(e) => {
                let detail = format!("invalid snapshot revision: {e:#}");
                let _ = db.finish_import_operation(
                    &id,
                    &operation_id,
                    ImportOperationState::Failed,
                    &detail,
                );
                preparation_guard.armed = false;
                return Err(AppError::BadRequest(detail));
            }
        };
        match reposync_core::snapshot::resolve_snapshot_pin(&svn_client, requested).await {
            Ok(pin) => {
                db.pin_snapshot_import(&id, &operation_id, pin.clone())
                    .map_err(import_write_error)?;
                Some(pin)
            }
            Err(e) => {
                let detail = format!("invalid or inaccessible snapshot revision: {e:#}");
                let _ = db.finish_import_operation(
                    &id,
                    &operation_id,
                    ImportOperationState::Failed,
                    &detail,
                );
                preparation_guard.armed = false;
                return Err(AppError::BadRequest(detail));
            }
        }
    } else {
        None
    };

    let git_client = Arc::new(std::sync::Mutex::new(git_client));

    // 9. Create IdentityMapper and FilePolicy (use defaults for per-repo)
    let identity_config = reposync_core::config::IdentityConfig::default();
    let identity_mapper = IdentityMapper::new(&identity_config)
        .map_err(|e| AppError::Internal(format!("failed to init identity mapper: {}", e)))?;

    let lfs_threshold_bytes = repo.lfs_threshold_bytes();
    let file_policy = FilePolicy::with_lfs(0, vec![], lfs_threshold_bytes, &[]);

    // 11. Build ImportConfig from repo settings
    let import_config = ImportConfig {
        committer_name: "RepoSync".into(),
        committer_email: "reposync@localhost".into(),
        remote_name: "origin".into(),
        branch: repo.git_branch.clone(),
        push_token: git_token,
        message_prefix: None,
        trunk_path: repo.svn_branch.clone(),
    };

    let ws_broadcast = Some(state.ws_broadcast.clone());
    let repo_id_clone = id.clone();
    let worker_operation_id = operation_id.clone();
    let cancel_signal = progress.read().await.cancel_signal.clone();
    let worker_pin = snapshot_pin.clone();

    // 12. Spawn the import task (tracked for graceful shutdown).
    // The worker uses the database that admitted this operation.
    let state_for_handle = state.clone();
    let worker_state = state.clone();
    let handle = tokio::spawn(async move {
        let import_db = &worker_state.db;
        // Hold the busy guard for the entire lifetime of the import so
        // the scheduler skips this repo until we're done.
        let _busy_guard = busy_guard;
        let mut unpersisted_detail = None;
        let current = import_db.get_import_operation(&repo_id_clone, &worker_operation_id);
        let result = match current {
            Ok(Some(op)) if op.cancel_requested => {
                Ok(import::ImportOutcome::Cancelled { commits: 0 })
            }
            Ok(Some(_)) => {
                match import_db.start_import_operation(&repo_id_clone, &worker_operation_id) {
                    Ok(started) => {
                        let run_state = ImportRunState {
                            progress: progress.clone(),
                            ws_broadcast: ws_broadcast.clone(),
                            repo_id: Some(repo_id_clone.clone()),
                            operation_id: Some(worker_operation_id.clone()),
                            cancel_signal: Some(cancel_signal),
                        };
                        if let Some(pin) = started.snapshot_pin.or(worker_pin) {
                            import::run_snapshot_import(
                                &svn_client,
                                &git_client,
                                import_db,
                                &file_policy,
                                &import_config,
                                &pin,
                                run_state,
                            )
                            .await
                        } else {
                            import::run_full_import(
                                // Team sync holds SVN content as SVN stores it, links included.
                                &svn_client.for_team_import(),
                                &git_client,
                                &identity_mapper,
                                import_db,
                                &file_policy,
                                &import_config,
                                run_state,
                            )
                            .await
                        }
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Ok(None) => Err(anyhow::anyhow!("operation disappeared before start")),
            Err(e) => Err(e.into()),
        };
        let terminal = match result {
            Ok(import::ImportOutcome::Completed {
                commits,
                svn_rev,
                git_sha,
            }) => {
                match import_db.complete_import_operation(
                    &repo_id_clone,
                    &worker_operation_id,
                    svn_rev,
                    &git_sha,
                ) {
                    Ok(_) => {
                        info!(repo_id = %repo_id_clone, commits, "per-repo import completed and confirmed");
                        ImportPhase::Completed
                    }
                    Err(e) => {
                        error!(repo_id = %repo_id_clone, error = %e, "import finalization failed");
                        let detail = format!("finalization failed: {e}");
                        note_unpersisted_import_failure(
                            &mut unpersisted_detail,
                            persist_admitted_outcome(
                                import_db,
                                &repo_id_clone,
                                &worker_operation_id,
                                ImportOperationState::ReconciliationRequired,
                                &detail,
                            ),
                        );
                        ImportPhase::Failed
                    }
                }
            }
            Ok(import::ImportOutcome::Cancelled { commits }) => {
                let op = import_db
                    .get_import_operation(&repo_id_clone, &worker_operation_id)
                    .ok()
                    .flatten();
                let uncertain = op.as_ref().is_some_and(|o| o.intended_git_sha.is_some());
                let state = if uncertain {
                    ImportOperationState::ReconciliationRequired
                } else {
                    ImportOperationState::Cancelled
                };
                let detail = format!(
                    "stopped after {commits} local commits; published history is not undone"
                );
                if let Some(missed) = persist_admitted_outcome(
                    import_db,
                    &repo_id_clone,
                    &worker_operation_id,
                    state,
                    &detail,
                ) {
                    error!(repo_id = %repo_id_clone, first_error = %detail, "cancel finalization failed");
                    note_unpersisted_import_failure(&mut unpersisted_detail, Some(missed));
                    ImportPhase::Failed
                } else if uncertain {
                    ImportPhase::Failed
                } else {
                    ImportPhase::Cancelled
                }
            }
            Ok(import::ImportOutcome::ReconciliationRequired { reason, .. }) => {
                note_unpersisted_import_failure(
                    &mut unpersisted_detail,
                    persist_admitted_outcome(
                        import_db,
                        &repo_id_clone,
                        &worker_operation_id,
                        ImportOperationState::ReconciliationRequired,
                        &reason,
                    ),
                );
                ImportPhase::Failed
            }
            Err(e) => {
                error!(repo_id = %repo_id_clone, error = %e, "per-repo import failed");
                let detail = format!("import stopped with error; inspect local work: {e:#}");
                note_unpersisted_import_failure(
                    &mut unpersisted_detail,
                    persist_admitted_outcome(
                        import_db,
                        &repo_id_clone,
                        &worker_operation_id,
                        ImportOperationState::Failed,
                        &detail,
                    ),
                );
                ImportPhase::Failed
            }
        };
        let mut p = progress.write().await;
        p.phase = terminal;
        if let Some(detail) = unpersisted_detail {
            if !p.errors.iter().any(|existing| existing == &detail) {
                p.errors.push(detail);
            }
        }
        p.completed_at = Some(chrono::Utc::now().to_rfc3339());

        if let Err(e) = import_db.persist_import_progress(&p) {
            tracing::warn!(
                "failed to persist import progress for repo {}: {}",
                repo_id_clone,
                e
            );
        }

        if let Some(ref sender) = ws_broadcast {
            let json = serde_json::json!({
                "type": "repo_import_progress",
                "repo_id": repo_id_clone,
                "phase": format!("{:?}", p.phase).to_lowercase(),
                "current_rev": p.current_rev,
                "total_revs": p.total_revs,
                "commits_created": p.commits_created,
            });
            let _ = sender.send(json.to_string());
        }
    });

    // Track the import handle so graceful shutdown waits for it
    {
        let mut handles = state_for_handle.import_handles.lock().await;
        // Clean up finished handles
        handles.retain(|h| !h.is_finished());
        handles.push(handle);
    }
    preparation_guard.armed = false;

    let mut started = serde_json::json!({
        "ok": true,
        "message": "Import started",
        "operation_id": operation_id,
        "lifecycle": "queued",
        "import_mode": match import_mode {
            TeamImportMode::Full => "full",
            TeamImportMode::Snapshot => "snapshot",
        },
    });
    if let Some(pin) = snapshot_pin {
        started["starting_revision"] = serde_json::json!(pin.operative_rev);
        started["history_boundary"] = serde_json::json!(pin.history_boundary());
        started["snapshot_pin"] = serde_json::to_value(pin).unwrap_or(serde_json::Value::Null);
    }
    Ok(Json(started))
}

async fn repo_import_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    // Verify the repository exists
    let db = &state.db;
    db.get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    let op = db
        .latest_import_operation(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if role != "admin" && op.as_ref().is_none_or(|o| o.initiator_id != user_id) {
        return Err(AppError::Forbidden(
            "import status requires initiating context or admin".into(),
        ));
    }
    let progress = state.get_repo_import_progress(&id).await;
    let p = progress.read().await;
    let mut value = serde_json::to_value(&*p).map_err(|e| AppError::Internal(e.to_string()))?;
    let can_start = op.is_none()
        && resolve_repo_import_baseline(db, &id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .is_pending();
    value
        .as_object_mut()
        .unwrap()
        .insert("can_start".into(), serde_json::json!(can_start));
    if let Some(op) = op {
        let terminal_phase = match op.state {
            ImportOperationState::Queued
            | ImportOperationState::Running
            | ImportOperationState::CancelRequested
            | ImportOperationState::Cancelling => None,
            ImportOperationState::Completed => Some("completed"),
            ImportOperationState::Cancelled => Some("cancelled"),
            ImportOperationState::Failed | ImportOperationState::ReconciliationRequired => {
                Some("failed")
            }
        };
        let object = value.as_object_mut().unwrap();
        if let Some(phase) = terminal_phase {
            object.insert("phase".into(), serde_json::json!(phase));
        }
        object.insert("operation_id".into(), serde_json::json!(op.id));
        object.insert("lifecycle".into(), serde_json::to_value(&op.state).unwrap());
        object.insert(
            "current_rev".into(),
            serde_json::json!(op.processed_revisions),
        );
        object.insert(
            "total_revs".into(),
            serde_json::json!(op.total_revisions.unwrap_or(0)),
        );
        object.insert(
            "commits_created".into(),
            serde_json::json!(op.local_commits),
        );
        object.insert(
            "batches_pushed".into(),
            serde_json::json!(op.confirmed_batches),
        );
        object.insert(
            "last_local_svn_rev".into(),
            serde_json::json!(op.last_local_svn_rev),
        );
        object.insert(
            "last_local_git_sha".into(),
            serde_json::json!(op.last_local_git_sha),
        );
        object.insert(
            "last_confirmed_svn_rev".into(),
            serde_json::json!(op.last_confirmed_svn_rev),
        );
        object.insert(
            "last_confirmed_git_sha".into(),
            serde_json::json!(op.last_confirmed_git_sha),
        );
        object.insert("intended_ref".into(), serde_json::json!(op.intended_ref));
        object.insert(
            "intended_git_sha".into(),
            serde_json::json!(op.intended_git_sha),
        );
        object.insert(
            "outcome_detail".into(),
            serde_json::json!(op.outcome_detail),
        );
        apply_import_failure_evidence(object, op.outcome_detail.as_deref(), &p.errors);
        object.insert(
            "resume_authorized".into(),
            serde_json::json!(op.resume_authorized),
        );
        object.insert(
            "can_resume".into(),
            serde_json::json!(
                op.resume_authorized
                    && reposync_core::db::import_operations::import_resume_checkpoint(&op)
                        .is_some()
            ),
        );
        let import_mode = if op.snapshot_pin.is_some() || op.operation_type == "snapshot_import" {
            "snapshot"
        } else {
            "full"
        };
        object.insert("import_mode".into(), serde_json::json!(import_mode));
        if let Some(pin) = &op.snapshot_pin {
            object.insert(
                "starting_revision".into(),
                serde_json::json!(pin.operative_rev),
            );
            object.insert(
                "history_boundary".into(),
                serde_json::json!(pin.history_boundary()),
            );
            object.insert(
                "snapshot_pin".into(),
                serde_json::to_value(pin).unwrap_or(serde_json::Value::Null),
            );
            object.insert("earlier_history_imported".into(), serde_json::json!(false));
        } else {
            object.insert("earlier_history_imported".into(), serde_json::json!(true));
        }
        object.insert("started_at".into(), serde_json::json!(op.created_at));
        if op.state.is_terminal() {
            object.insert("completed_at".into(), serde_json::json!(op.updated_at));
        }
    }
    Ok(Json(value))
}

async fn cancel_repo_import(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    state
        .db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let op = state
        .db
        .get_import_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("import operation not found for repository".into()))?;
    if role != "admin" && op.initiator_id != user_id {
        return Err(AppError::Unauthorized(
            "import cancellation requires initiating context or admin".into(),
        ));
    }
    let op = state
        .db
        .request_import_cancel(&id, &operation_id)
        .map_err(import_write_error)?;
    if !op.state.is_terminal() {
        let progress = state.get_repo_import_progress(&id).await;
        let mut p = progress.write().await;
        p.cancel_requested = true;
        p.cancel_signal
            .store(true, std::sync::atomic::Ordering::Release);
    }
    Ok(Json(serde_json::json!({
        "ok": true, "operation_id": operation_id, "lifecycle": op.state,
        "message": if op.state.is_terminal() { "terminal outcome retained" } else { "cancellation durably requested; worker still stopping" },
    })))
}

fn reconciliation_result(
    before: &ImportOperation,
    after: &ImportOperation,
    observed_ref: Option<&str>,
    observed_sha: Option<&str>,
    publication_proved: bool,
    publication_receipt_recorded: bool,
    checkpoint_completed: bool,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "operation_id": before.id,
        "previous_lifecycle": before.state,
        "lifecycle": after.state,
        "recorded_intended_ref": before.intended_ref,
        "recorded_intended_git_sha": before.intended_git_sha,
        "observed_remote_ref": observed_ref,
        "observed_remote_git_sha": observed_sha,
        "last_local_svn_rev": after.last_local_svn_rev,
        "last_local_git_sha": after.last_local_git_sha,
        "last_confirmed_svn_rev": after.last_confirmed_svn_rev,
        "last_confirmed_git_sha": after.last_confirmed_git_sha,
        "publication_proved": publication_proved,
        "publication_receipt_recorded": publication_receipt_recorded,
        "checkpoint_completed": checkpoint_completed,
        "may_resume": after.resume_authorized,
        "resume_authorized": after.resume_authorized,
        "remaining_reason": after.outcome_detail,
    }))
}

async fn reconcile_repo_import(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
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
    // The same slot excludes in-flight import, scheduler, sync and deletion.
    // Waiting lets concurrent exact reconciliation requests converge without
    // turning the second request into a new publication attempt.
    let mut busy_guard = None;
    for _ in 0..100 {
        busy_guard = reposync_core::busy::try_acquire(&id);
        if busy_guard.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _busy_guard = busy_guard.ok_or_else(|| {
        AppError::BadRequest("repository is busy; retry remote verification later".into())
    })?;

    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let requested = db
        .get_import_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("import operation not found for repository".into()))?;
    let active = db
        .active_import_operation(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if active.is_none() && requested.state == ImportOperationState::Completed {
        return Ok(reconciliation_result(
            &requested, &requested, None, None, false, false, true,
        ));
    }
    if active.as_ref().is_none_or(|op| op.id != operation_id)
        || requested.state != ImportOperationState::ReconciliationRequired
        || !matches!(
            requested.operation_type.as_str(),
            "full_import" | "snapshot_import"
        )
    {
        return Err(AppError::BadRequest(
            "operation is not this repository's active reconciliation hold".into(),
        ));
    }
    let workdir = state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(&id)
        .join("git-repo");
    let reconciled =
        match import::apply_import_reconciliation(db, &repo, &operation_id, &workdir).await {
            Ok(reconciled) => reconciled,
            Err(error) => return Err(import_write_error(error)),
        };
    if reconciled.finalized {
        let progress = state.get_repo_import_progress(&id).await;
        let mut progress = progress.write().await;
        progress.phase = ImportPhase::Completed;
        progress.completed_at = Some(chrono::Utc::now().to_rfc3339());
    }
    let publication_proved = matches!(
        reconciled.inspect,
        import::ImportInspect::UniqueMatch { .. }
    );
    Ok(reconciliation_result(
        &requested,
        &reconciled.operation,
        reconciled.observed_ref.as_deref(),
        reconciled.observed_sha.as_deref(),
        publication_proved,
        reconciled.publication_recorded,
        reconciled.finalized,
    ))
}

async fn resume_repo_import(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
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
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    // A pair saved before branch names were checked must not reach Git.
    require_valid_git_branch(&repo.git_branch)?;
    let requested = db
        .get_import_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("import operation not found for repository".into()))?;
    let active = db
        .active_import_operation(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if active.as_ref().is_none_or(|op| op.id != operation_id) {
        return Err(AppError::BadRequest(
            "operation is not this repository's active import hold".into(),
        ));
    }
    if requested.operation_type != "full_import" {
        return Err(AppError::BadRequest(
            "only full-history imports may resume from a checkpoint".into(),
        ));
    }

    let svn_password = chain_secret(db, &id, "secret_svn_password")?.unwrap_or_default();
    let git_token_state = chain_state(db, &id, "secret_git_token")?;
    let git_token = git_token_state.value.clone().filter(|v| !v.is_empty());

    let progress = state.get_repo_import_progress(&id).await;
    {
        let p = progress.read().await;
        if p.phase == ImportPhase::Importing {
            return Ok(Json(serde_json::json!({
                "ok": false,
                "message": "An import is already running for this repository",
            })));
        }
    }

    let busy_guard = {
        let mut guard = None;
        for attempt in 0..30 {
            if let Some(g) = reposync_core::busy::try_acquire(&id) {
                guard = Some(g);
                break;
            }
            if attempt == 0 {
                info!(repo_id = %id, "waiting for in-flight sync cycle to finish before import resume");
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        guard.ok_or_else(|| {
            AppError::BadRequest(
                "A sync cycle is currently running for this repository. Please retry in a moment."
                    .into(),
            )
        })?
    };

    let data_dir = state.config.daemon.data_dir.clone();
    let git_repo_path = data_dir.join("repos").join(&id).join("git-repo");
    if !git_repo_path.join(".git").exists() {
        return Err(AppError::BadRequest(
            "managed Git workdir is unavailable for import resume".into(),
        ));
    }

    let svn_import_url = reposync_core::svn::operand::configured_branch_url(
        &repo.svn_url,
        if repo.svn_branch.is_empty() {
            "trunk"
        } else {
            &repo.svn_branch
        },
    )
    .map_err(|error| AppError::BadRequest(redact_vcs_error_detail(&error.to_string())))?;
    let svn_client = SvnClient::new(&svn_import_url, &repo.svn_username, &svn_password)
        .with_cancel_signal(progress.read().await.cancel_signal.clone());
    let git_client = Arc::new(std::sync::Mutex::new(
        GitClient::new(&git_repo_path)
            .map_err(|e| AppError::Internal(format!("failed to open git repo: {e}")))?,
    ));
    reposync_core::git::apply_git_credential_chain_state(
        &git_client.lock().unwrap_or_else(|p| p.into_inner()),
        "origin",
        &git_token_state,
    )
    .map_err(|e| AppError::Internal(format!("failed to set git credentials: {e}")))?;

    let identity_config = reposync_core::config::IdentityConfig::default();
    let identity_mapper = IdentityMapper::new(&identity_config)
        .map_err(|e| AppError::Internal(format!("failed to init identity mapper: {e}")))?;
    let resumed = db
        .resume_import_operation(&id, &operation_id)
        .map_err(import_write_error)?;

    {
        let mut p = progress.write().await;
        p.phase = ImportPhase::Importing;
        p.started_at = Some(chrono::Utc::now().to_rfc3339());
        p.completed_at = None;
        p.cancel_requested = false;
        p.cancel_signal
            .store(false, std::sync::atomic::Ordering::Release);
        p.total_revs = resumed.total_revisions.unwrap_or(0) as i64;
        p.commits_created = resumed.local_commits;
        p.batches_pushed = resumed.confirmed_batches;
        p.current_rev = resumed.processed_revisions as i64;
        // This Arc outlives the previous attempt. Drop its errors so a healthy
        // resume is not labeled with that history, and so a new unpersisted
        // failure is the first error for this attempt. Durable outcome detail
        // is unchanged here.
        p.errors.clear();
    }

    let lfs_threshold_bytes = repo.lfs_threshold_bytes();
    let file_policy = FilePolicy::with_lfs(0, vec![], lfs_threshold_bytes, &[]);
    let import_config = ImportConfig {
        committer_name: "RepoSync".into(),
        committer_email: "reposync@localhost".into(),
        remote_name: "origin".into(),
        branch: repo.git_branch.clone(),
        push_token: git_token,
        message_prefix: None,
        trunk_path: repo.svn_branch.clone(),
    };

    let ws_broadcast = Some(state.ws_broadcast.clone());
    let repo_id_clone = id.clone();
    let worker_operation_id = operation_id.clone();
    let cancel_signal = progress.read().await.cancel_signal.clone();
    let state_for_handle = state.clone();
    let worker_state = state.clone();

    let handle = tokio::spawn(async move {
        let import_db = &worker_state.db;
        let _busy_guard = busy_guard;
        let mut unpersisted_detail = None;
        let result = {
            let run_state = ImportRunState {
                progress: progress.clone(),
                ws_broadcast: ws_broadcast.clone(),
                repo_id: Some(repo_id_clone.clone()),
                operation_id: Some(worker_operation_id.clone()),
                cancel_signal: Some(cancel_signal),
            };
            import::run_full_import(
                // Team sync holds SVN content as SVN stores it, links included.
                &svn_client.for_team_import(),
                &git_client,
                &identity_mapper,
                import_db,
                &file_policy,
                &import_config,
                run_state,
            )
            .await
        };
        let terminal = match result {
            Ok(import::ImportOutcome::Completed {
                commits,
                svn_rev,
                git_sha,
            }) => {
                match import_db.complete_import_operation(
                    &repo_id_clone,
                    &worker_operation_id,
                    svn_rev,
                    &git_sha,
                ) {
                    Ok(_) => {
                        info!(repo_id = %repo_id_clone, commits, "per-repo import resumed and completed");
                        ImportPhase::Completed
                    }
                    Err(e) => {
                        error!(repo_id = %repo_id_clone, error = %e, "import resume finalization failed");
                        let detail = format!("finalization failed: {e}");
                        note_unpersisted_import_failure(
                            &mut unpersisted_detail,
                            persist_admitted_outcome(
                                import_db,
                                &repo_id_clone,
                                &worker_operation_id,
                                ImportOperationState::ReconciliationRequired,
                                &detail,
                            ),
                        );
                        ImportPhase::Failed
                    }
                }
            }
            Ok(import::ImportOutcome::Cancelled { commits }) => {
                let op = import_db
                    .get_import_operation(&repo_id_clone, &worker_operation_id)
                    .ok()
                    .flatten();
                let uncertain = op.as_ref().is_some_and(|o| o.intended_git_sha.is_some());
                let state = if uncertain {
                    ImportOperationState::ReconciliationRequired
                } else {
                    ImportOperationState::Cancelled
                };
                let detail = format!(
                    "stopped after {commits} local commits; published history is not undone"
                );
                if let Some(missed) = persist_admitted_outcome(
                    import_db,
                    &repo_id_clone,
                    &worker_operation_id,
                    state,
                    &detail,
                ) {
                    note_unpersisted_import_failure(&mut unpersisted_detail, Some(missed));
                    ImportPhase::Failed
                } else if uncertain {
                    ImportPhase::Failed
                } else {
                    ImportPhase::Cancelled
                }
            }
            Ok(import::ImportOutcome::ReconciliationRequired { reason, .. }) => {
                note_unpersisted_import_failure(
                    &mut unpersisted_detail,
                    persist_admitted_outcome(
                        import_db,
                        &repo_id_clone,
                        &worker_operation_id,
                        ImportOperationState::ReconciliationRequired,
                        &reason,
                    ),
                );
                ImportPhase::Failed
            }
            Err(e) => {
                error!(repo_id = %repo_id_clone, error = %e, "per-repo import resume failed");
                let detail = format!("import resume stopped with error: {e:#}");
                note_unpersisted_import_failure(
                    &mut unpersisted_detail,
                    persist_admitted_outcome(
                        import_db,
                        &repo_id_clone,
                        &worker_operation_id,
                        ImportOperationState::Failed,
                        &detail,
                    ),
                );
                ImportPhase::Failed
            }
        };
        let mut p = progress.write().await;
        p.phase = terminal;
        if let Some(detail) = unpersisted_detail {
            if !p.errors.iter().any(|existing| existing == &detail) {
                p.errors.push(detail);
            }
        }
        p.completed_at = Some(chrono::Utc::now().to_rfc3339());
        let _ = import_db.persist_import_progress(&p);
        if let Some(ref sender) = ws_broadcast {
            let json = serde_json::json!({
                "type": "repo_import_progress",
                "repo_id": repo_id_clone,
                "phase": format!("{:?}", p.phase).to_lowercase(),
                "current_rev": p.current_rev,
                "total_revs": p.total_revs,
                "commits_created": p.commits_created,
            });
            let _ = sender.send(json.to_string());
        }
    });

    {
        let mut handles = state_for_handle.import_handles.lock().await;
        handles.retain(|h| !h.is_finished());
        handles.push(handle);
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "Import resume started",
        "operation_id": operation_id,
        "lifecycle": resumed.state,
        "resume_from_svn_rev": resumed.last_confirmed_svn_rev,
        "processed_revisions": resumed.processed_revisions,
        "total_revisions": resumed.total_revisions,
    })))
}

fn svn_commit_status_json(
    op: &reposync_core::db::svn_commit_operations::SvnCommitOperation,
) -> serde_json::Value {
    serde_json::json!({
        "operation_id": op.id,
        "lifecycle": op.state,
        "operation_type": op.operation_type,
        "source_git_sha": op.source_git_sha,
        "source_git_parent": op.source_git_parent,
        "source_git_tree": op.source_git_tree,
        "target_svn_uuid": op.target_svn_uuid,
        "target_svn_path": op.target_svn_path,
        "pre_write_svn_rev": op.pre_write_svn_rev,
        "pre_write_svn_tree": op.pre_write_svn_tree,
        "intended_svn_tree": op.intended_svn_tree,
        "last_confirmed_svn_rev": op.last_confirmed_svn_rev,
        "last_confirmed_svn_tree": op.last_confirmed_svn_tree,
        "resume_authorized": op.resume_authorized,
        "outcome_detail": op.outcome_detail,
    })
}

async fn svn_commit_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }
    state
        .db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let op = state
        .db
        .get_svn_commit_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("git-to-svn commit operation not found".into()))?;
    Ok(Json(svn_commit_status_json(&op)))
}

fn git_push_status_json(
    op: &reposync_core::db::git_push_operations::GitPushOperation,
) -> serde_json::Value {
    serde_json::json!({
        "operation_id": op.id,
        "lifecycle": op.state,
        "operation_type": op.operation_type,
        "source_svn_rev": op.source_svn_rev,
        "pre_push_git_remote": op.pre_push_git_remote,
        "pre_push_git_branch": op.pre_push_git_branch,
        "pre_push_git_sha": op.pre_push_git_sha,
        "pre_push_git_tree": op.pre_push_git_tree,
        "intended_local_git_sha": op.intended_local_git_sha,
        "intended_local_git_parent": op.intended_local_git_parent,
        "intended_local_git_tree": op.intended_local_git_tree,
        "last_confirmed_git_sha": op.last_confirmed_git_sha,
        "last_confirmed_git_tree": op.last_confirmed_git_tree,
        "resume_authorized": op.resume_authorized,
        "outcome_detail": op.outcome_detail,
    })
}

async fn git_push_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }
    state
        .db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let op = state
        .db
        .get_git_push_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("svn-to-git push operation not found".into()))?;
    Ok(Json(git_push_status_json(&op)))
}

async fn reconcile_git_push(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }
    let mut busy_guard = None;
    for _ in 0..100 {
        busy_guard = reposync_core::busy::try_acquire(&id);
        if busy_guard.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _busy_guard = busy_guard.ok_or_else(|| {
        AppError::BadRequest("repository is busy; retry remote verification later".into())
    })?;

    let db = &state.db;
    let requested = db
        .get_git_push_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("svn-to-git push operation not found".into()))?;
    if requested.state == GitPushOperationState::Completed
        && db
            .active_git_push_operation(&id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .is_none()
    {
        return Ok(Json(serde_json::json!({
            "operation_id": requested.id,
            "previous_lifecycle": requested.state,
            "lifecycle": requested.state,
            "publication_proved": true,
            "checkpoint_completed": true,
            "may_resume": false,
            "remaining_reason": requested.outcome_detail,
        })));
    }

    let workdir = state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(&id)
        .join("git-repo");
    let git = GitClient::new(&workdir)
        .map_err(|e| AppError::Internal(format!("git workdir unavailable: {e}")))?;
    // The origin URL carries no token; the remote observation authenticates
    // through this client's in-memory token.
    let git_token = db.resolve_credential_chain_state(&id, "secret_git_token");
    reposync_core::git::apply_git_credential_chain_state_for_sync(&git, "origin", &git_token)
        .map_err(|e| AppError::Internal(format!("git credentials unavailable: {e}")))?;
    let reconciled =
        reposync_core::git_push::apply_git_push_reconciliation(db, &id, &operation_id, &git)
            .map_err(import_write_error)?;
    Ok(Json(serde_json::json!({
        "operation_id": requested.id,
        "previous_lifecycle": requested.state,
        "lifecycle": reconciled.operation.state,
        "recorded_intended_git_sha": requested.intended_local_git_sha,
        "recorded_pre_push_git_sha": requested.pre_push_git_sha,
        "observed": match &reconciled.inspect {
            reposync_core::git_push::GitPushInspect::UniqueMatch { git_sha, git_tree } => {
                serde_json::json!({"kind":"unique_match","git_sha":git_sha,"git_tree":git_tree})
            }
            reposync_core::git_push::GitPushInspect::AbsentUnchanged => {
                serde_json::json!({"kind":"absent_unchanged"})
            }
            reposync_core::git_push::GitPushInspect::Conflict { reason } => {
                serde_json::json!({"kind":"conflict","reason":reason})
            }
            reposync_core::git_push::GitPushInspect::Unavailable { reason } => {
                serde_json::json!({"kind":"unavailable","reason":reason})
            }
        },
        "publication_proved": reconciled.finalized,
        "checkpoint_completed": reconciled.finalized,
        "may_resume": reconciled.resume_authorized,
        "remaining_reason": reconciled.operation.outcome_detail,
        "resume_authorized": reconciled.operation.resume_authorized,
    })))
}

async fn reconcile_svn_commit(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, operation_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }
    let mut busy_guard = None;
    for _ in 0..100 {
        busy_guard = reposync_core::busy::try_acquire(&id);
        if busy_guard.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _busy_guard = busy_guard.ok_or_else(|| {
        AppError::BadRequest("repository is busy; retry remote verification later".into())
    })?;

    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let requested = db
        .get_svn_commit_operation(&id, &operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("git-to-svn commit operation not found".into()))?;
    if requested.state == SvnCommitOperationState::Completed
        && db
            .active_svn_commit_operation(&id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .is_none()
    {
        return Ok(Json(serde_json::json!({
            "operation_id": requested.id,
            "previous_lifecycle": requested.state,
            "lifecycle": requested.state,
            "publication_proved": true,
            "checkpoint_completed": true,
            "may_resume": false,
            "remaining_reason": requested.outcome_detail,
        })));
    }

    let svn_password = chain_secret(db, &id, "secret_svn_password")?.unwrap_or_default();
    let svn = SvnClient::new(&repo.svn_url, &repo.svn_username, &svn_password);
    let allowed_paths: Vec<String> = repo
        .allowed_paths
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let blocked_patterns: Vec<String> = repo
        .blocked_patterns
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let projection = serde_json::json!({
        "allowed_paths": allowed_paths,
        "blocked_patterns": blocked_patterns,
    })
    .to_string();
    let reconciled = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        db,
        &id,
        &operation_id,
        &svn,
        &projection,
    )
    .await
    .map_err(import_write_error)?;
    Ok(Json(serde_json::json!({
        "operation_id": requested.id,
        "previous_lifecycle": requested.state,
        "lifecycle": reconciled.operation.state,
        "recorded_source_git_sha": requested.source_git_sha,
        "recorded_pre_write_svn_rev": requested.pre_write_svn_rev,
        "recorded_target_svn_uuid": requested.target_svn_uuid,
        "observed": match &reconciled.inspect {
            reposync_core::svn_commit::SvnCommitInspect::UniqueMatch { svn_rev, svn_tree, .. } => {
                serde_json::json!({"kind":"unique_match","svn_rev":svn_rev,"svn_tree":svn_tree})
            }
            reposync_core::svn_commit::SvnCommitInspect::AbsentUnchanged => {
                serde_json::json!({"kind":"absent_unchanged"})
            }
            reposync_core::svn_commit::SvnCommitInspect::Conflict { reason } => {
                serde_json::json!({"kind":"conflict","reason":reason})
            }
            reposync_core::svn_commit::SvnCommitInspect::Unavailable { reason } => {
                serde_json::json!({"kind":"unavailable","reason":reason})
            }
        },
        "publication_proved": reconciled.finalized,
        "checkpoint_completed": reconciled.finalized,
        "may_resume": reconciled.resume_authorized,
        "remaining_reason": reconciled.operation.outcome_detail,
        "resume_authorized": reconciled.operation.resume_authorized,
    })))
}

async fn cancel_repo_import_without_id(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(_id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    Err(AppError::BadRequest(
        "exact operation ID required; use /api/repos/{id}/import/{operation_id}/cancel".into(),
    ))
}

async fn get_credentials(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<CredentialStatus>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;

    // Verify repo exists
    let _repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    Ok(Json(CredentialStatus {
        svn_password_set: chain_reports_as_set(db, &id, "secret_svn_password")?,
        git_token_set: chain_reports_as_set(db, &id, "secret_git_token")?,
    }))
}

fn save_error(error: RepositorySaveError) -> AppError {
    match error {
        RepositorySaveError::InvalidRequest => AppError::BadRequest(error.to_string()),
        RepositorySaveError::Conflict => AppError::Conflict(error.to_string()),
        RepositorySaveError::NotFound => AppError::NotFound(error.to_string()),
        RepositorySaveError::Database(DatabaseError::ImportBlocksDisable) => {
            AppError::BadRequest(error.to_string())
        }
        RepositorySaveError::Database(_) => AppError::Internal(error.to_string()),
    }
}

async fn get_global_save_request(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(request_id): Path<String>,
) -> Result<Json<RepositorySaveReceipt>, AppError> {
    let (actor, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    let receipt = state
        .db
        .repository_save_receipt(&actor, &request_id)
        .map_err(save_error)?
        .ok_or_else(|| AppError::NotFound("save request not found".into()))?;
    Ok(Json(receipt))
}

async fn get_save_request(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((id, request_id)): Path<(String, String)>,
) -> Result<Json<RepositorySaveReceipt>, AppError> {
    let (actor, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    let receipt = state
        .db
        .repository_save_receipt(&actor, &request_id)
        .map_err(save_error)?
        .filter(|receipt| receipt.repo_id == id)
        .ok_or_else(|| AppError::NotFound("save request not found".into()))?;
    Ok(Json(receipt))
}

async fn save_credentials(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SaveCredentialsRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (actor, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    let receipt = state
        .db
        .save_repository_credentials(
            &id,
            body.svn_password.as_deref(),
            body.git_token.as_deref(),
            &actor,
            body.save_request_id.as_deref(),
            body.expected_updated_at.as_deref(),
        )
        .map_err(save_error)?;
    // Only field names/counts are returned. Credential bytes and receipt MACs never leave the handler.
    Ok(Json(serde_json::json!({"ok":true,"save_receipt":receipt})))
}

// ---------------------------------------------------------------------------
// Branch pair endpoints
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateBranchPairRequest {
    svn_branch: String,
    git_branch: String,
    #[serde(default)]
    skip_import: bool,
    /// Explicit compatibility flag for the historical skip_import / start-from-now
    /// request. Even when set, publish never applies skip_import watermarks.
    #[serde(default)]
    compatibility_skip_import: bool,
    /// Preview/plan only. Defaults to true; set false to publish/replay.
    #[serde(default = "default_true")]
    dry_run: bool,
    /// Alias for dry_run. When true, forces preview mode.
    #[serde(default)]
    preview: Option<bool>,
    /// Explicit v2 contract; it never falls back to legacy publication.
    #[serde(default)]
    reconciliation: bool,
    #[serde(default)]
    include_parent: bool,
    review_pin: Option<String>,
    operation_id: Option<String>,
    action: Option<String>,
    /// Auto-create the SVN branch via `svn copy` from the parent's branch.
    /// Ignored in preview; this slice does not copy.
    auto_create_svn_branch: Option<bool>,
    /// Auto-create the Git branch via the provider API from the parent's branch.
    /// Ignored in preview; this slice does not create Git refs.
    auto_create_git_branch: Option<bool>,
}

async fn create_branch_pair(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CreateBranchPairRequest>,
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
    reject_held_import(db, &id)?;

    // Load parent repo
    let parent = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound(format!("repository {} not found", id)))?;
    if db
        .managed_remove_blocks_new_work(&id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Err(AppError::BadRequest(
            "parent removal blocks a new child registration".into(),
        ));
    }

    // Check nesting depth (max 4 levels: root + 3 children)
    let ancestors = db
        .resolve_ancestor_chain(&parent.id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
    if ancestors.len() >= 3 {
        return Err(AppError::BadRequest(
            "maximum nesting depth of 4 exceeded".into(),
        ));
    }

    // --- Input validation ---
    let git_branch = body.git_branch.trim().to_string();
    let svn_branch = body.svn_branch.trim().to_string();

    if git_branch.is_empty() {
        return Err(AppError::BadRequest("git_branch is required".into()));
    }
    if svn_branch.is_empty() {
        return Err(AppError::BadRequest("svn_branch is required".into()));
    }

    // Length limits
    if git_branch.len() > 200 {
        return Err(AppError::BadRequest(
            "git_branch exceeds 200 character limit".into(),
        ));
    }
    if svn_branch.len() > 200 {
        return Err(AppError::BadRequest(
            "svn_branch exceeds 200 character limit".into(),
        ));
    }

    // Character validation: alphanumeric, dots, underscores, hyphens, slashes
    let valid_branch_chars = |s: &str| -> bool {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
    };
    if !valid_branch_chars(&git_branch) {
        return Err(AppError::BadRequest(
            "git_branch contains invalid characters (only alphanumeric, '.', '_', '-', '/' allowed)".into(),
        ));
    }
    if !valid_branch_chars(&svn_branch) {
        return Err(AppError::BadRequest(
            "svn_branch contains invalid characters (only alphanumeric, '.', '_', '-', '/' allowed)".into(),
        ));
    }

    // Path traversal prevention
    if git_branch.contains("..") || svn_branch.contains("..") {
        return Err(AppError::BadRequest(
            "branch names must not contain '..'".into(),
        ));
    }

    // Structural validation
    if git_branch.contains("//") || svn_branch.contains("//") {
        return Err(AppError::BadRequest(
            "branch names must not contain '//'".into(),
        ));
    }
    if git_branch.starts_with('/')
        || git_branch.ends_with('/')
        || svn_branch.starts_with('/')
        || svn_branch.ends_with('/')
    {
        return Err(AppError::BadRequest(
            "branch names must not start or end with '/'".into(),
        ));
    }
    if git_branch.starts_with('-') || svn_branch.starts_with('-') {
        return Err(AppError::BadRequest(
            "branch names must not start with '-'".into(),
        ));
    }

    // Git-specific reserved names
    if git_branch.ends_with(".lock") || git_branch == "HEAD" || git_branch.starts_with("refs/") {
        return Err(AppError::BadRequest(
            "git_branch uses a reserved name".into(),
        ));
    }
    // Git's own rules also refuse names the checks above let through, such
    // as a component starting with '.' or ending in '.lock'.
    require_valid_git_branch(&git_branch)?;

    // Parent must be enabled
    if !parent.enabled {
        return Err(AppError::BadRequest(
            "cannot create branch pair from a disabled repository".into(),
        ));
    }

    let existing_children = db
        .list_child_repositories(&parent.id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    // #67 admission/preview: prove SVN-origin lineage before any copy,
    // checkpoint, remote mutation, or scheduler-active child row.
    let dry_run = body.preview.unwrap_or(body.dry_run);
    let request = LatePairRequest {
        parent_id: parent.id.clone(),
        git_branch: git_branch.clone(),
        svn_branch: svn_branch.clone(),
        skip_import: body.skip_import,
        compatibility_skip_import: body.compatibility_skip_import,
        dry_run,
    };
    if body.reconciliation {
        use reposync_core::late_pair_publish as publisher;
        let action = body
            .action
            .as_deref()
            .unwrap_or(if dry_run { "preview" } else { "publish" });
        let svn_password = db
            .resolve_credential_chain(&parent.id, "secret_svn_password")
            .unwrap_or_default();
        let git_workdir = state
            .config
            .daemon
            .data_dir
            .join("repos")
            .join(&parent.id)
            .join("git-repo");
        if matches!(action, "status" | "resume" | "cancel") {
            let operation = match body.operation_id.as_deref() {
                Some(operation_id) => db.get_late_pair_publish_operation(&parent.id, operation_id),
                None if action == "status" => db.latest_late_pair_publish_operation(&parent.id),
                None => return Err(AppError::BadRequest("operation_id is required".into())),
            }
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| AppError::NotFound("late-pair operation not found".into()))?;
            let operation_id = operation.id.clone();
            if operation.version != 2
                || operation.initiator_id != _user_id
                || operation.git_branch != git_branch
                || operation.svn_branch != svn_branch
            {
                return Err(AppError::BadRequest(
                    "late-pair operation actor, version or branch identity differs".into(),
                ));
            }
            let mut action_error = None;
            let current = match action {
                "cancel" => publisher::cancel_reviewed_reconciliation(
                    db,
                    &parent.id,
                    &operation_id,
                    &_user_id,
                )
                .map_err(|e| AppError::BadRequest(redact_vcs_error_detail(&format!("{e:#}"))))?,
                "resume" => {
                    publisher::continue_reviewed_reconciliation(
                        db,
                        &parent.id,
                        &operation_id,
                        &_user_id,
                        body.review_pin.as_deref().unwrap_or(""),
                    )
                    .map_err(|e| {
                        AppError::BadRequest(redact_vcs_error_detail(&format!("{e:#}")))
                    })?;
                    // Errors retain a durable held operation; return its
                    // truthful state instead of inventing a published result.
                    if let Err(error) = publisher::reviewed::run(
                        db,
                        &state.config,
                        &parent,
                        &svn_password,
                        &git_workdir,
                        &operation_id,
                        &_user_id,
                    )
                    .await
                    {
                        action_error = Some(redact_vcs_error_detail(&format!("{error:#}")));
                    }
                    db.get_late_pair_publish_operation(&parent.id, &operation_id)
                        .map_err(|e| AppError::Internal(e.to_string()))?
                        .ok_or_else(|| AppError::Internal("operation disappeared".into()))?
                }
                _ => operation,
            };
            let mut view = late_pair_reconciliation_view(
                &current
                    .reconciliation
                    .as_ref()
                    .ok_or_else(|| AppError::Internal("v2 progress absent".into()))?
                    .plan,
                Some(&current),
            );
            if let Some(error) = action_error {
                view["action_error"] = serde_json::json!(error);
            }
            return Ok(Json(view));
        }
        if !matches!(action, "preview" | "publish") {
            return Err(AppError::BadRequest("unknown late-pair action".into()));
        }
        if existing_children
            .iter()
            .any(|child| child.git_branch == git_branch || child.svn_branch == svn_branch)
        {
            return Err(AppError::BadRequest(
                "branch pair already registered; inspect its existing operation".into(),
            ));
        }
        let mappings = collect_verified_mappings(db, &parent.id)
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let token = db.resolve_credential_chain(&parent.id, "secret_git_token");
        let admission = evaluate_admission(
            &mappings,
            Some(&git_workdir),
            None,
            &request,
            token.as_deref(),
        )
        .map_err(|e| AppError::BadRequest(e.error_message()))?;
        let prepare = || reposync_core::late_pair::reconciliation::PrepareContext {
            db,
            parent: &parent,
            git_workdir: &git_workdir,
            request: &request,
            admission: &admission,
            svn_password: &svn_password,
            actor: &_user_id,
            include_parent: body.include_parent,
        };
        if action == "preview" {
            let plan = reposync_core::late_pair::reconciliation::prepare(prepare())
                .await
                .map_err(|e| AppError::BadRequest(redact_vcs_error_detail(&format!("{e:#}"))))?;
            return Ok(Json(late_pair_reconciliation_view(&plan, None)));
        }
        if dry_run {
            return Err(AppError::BadRequest(
                "publish requires explicit dry_run=false and preview=false".into(),
            ));
        }
        let operation = publisher::begin_reviewed_reconciliation(
            prepare(),
            body.review_pin.as_deref().unwrap_or(""),
            &Uuid::new_v4().to_string(),
        )
        .await
        .map_err(|e| AppError::BadRequest(redact_vcs_error_detail(&format!("{e:#}"))))?;
        let action_error = publisher::reviewed::run(
            db,
            &state.config,
            &parent,
            &svn_password,
            &git_workdir,
            &operation.id,
            &_user_id,
        )
        .await
        .err();
        let current = db
            .get_late_pair_publish_operation(&parent.id, &operation.id)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .ok_or_else(|| AppError::Internal("operation disappeared".into()))?;
        let mut view = late_pair_reconciliation_view(
            &current
                .reconciliation
                .as_ref()
                .ok_or_else(|| AppError::Internal("v2 progress absent".into()))?
                .plan,
            Some(&current),
        );
        if let Some(error) = action_error {
            view["action_error"] =
                serde_json::json!(redact_vcs_error_detail(&format!("{error:#}")));
        }
        return Ok(Json(view));
    }
    let mappings = collect_verified_mappings(db, &parent.id)
        .map_err(|e| AppError::Internal(format!("failed to read verified mappings: {e}")))?;
    let git_workdir = state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(&parent.id)
        .join("git-repo");
    let workdir = git_workdir
        .join(".git")
        .exists()
        .then_some(git_workdir.as_path())
        .or_else(|| {
            git_workdir
                .join("HEAD")
                .exists()
                .then_some(git_workdir.as_path())
        });

    let mut provider_tip = None;
    if workdir.is_none() && !mappings.is_empty() {
        let git_token = db
            .resolve_credential_chain(&parent.id, "secret_git_token")
            .unwrap_or_default();
        let provider = match parent.git_provider.as_str() {
            "gitea" => reposync_core::config::GitProvider::Gitea,
            _ => reposync_core::config::GitProvider::GitHub,
        };
        let github_client = reposync_core::git::github::GitHubClient::new(
            &parent.git_api_url,
            &git_token,
            provider,
        );
        if let Ok(sha) = github_client
            .get_branch_sha(&parent.git_repo, &git_branch)
            .await
        {
            provider_tip = Some(sha);
        }
    }

    let git_http_token = db
        .resolve_credential_chain(&parent.id, "secret_git_token")
        .unwrap_or_default();
    let git_http_token = (!git_http_token.is_empty()).then_some(git_http_token.as_str());
    let admission = evaluate_admission(
        &mappings,
        workdir,
        provider_tip.as_deref(),
        &request,
        git_http_token,
    );
    let mut plan = match admission {
        Ok(plan) => plan,
        Err(refuse) => {
            info!(
                parent_id = %parent.id,
                reason = %refuse.reason,
                "late-pair admission refused before remote mutation"
            );
            return Err(AppError::BadRequest(refuse.error_message()));
        }
    };

    attach_svn_probe(&parent, db, &mut plan).await;

    if dry_run {
        if existing_children
            .iter()
            .any(|c| c.git_branch == git_branch && c.enabled)
        {
            return Err(AppError::BadRequest(format!(
                "a branch pair with git_branch '{}' already exists",
                git_branch
            )));
        }
        if body.auto_create_svn_branch.unwrap_or(true)
            || body.auto_create_git_branch.unwrap_or(true)
        {
            plan.unknowns.push(
                "auto_create_svn_branch / auto_create_git_branch are ignored in preview; publish copies SVN at the verified baseline revision".into(),
            );
        }
        info!(
            parent_id = %parent.id,
            git_branch = %git_branch,
            svn_branch = %svn_branch,
            git_tip = ?plan.git_tip,
            baseline = ?plan.svn_source_revision,
            "late-pair preview admitted; no child row or remote mutation"
        );
        return Ok(Json(serde_json::to_value(&plan).map_err(|e| {
            AppError::Internal(format!("serialization error: {}", e))
        })?));
    }

    let svn_password = db
        .resolve_credential_chain(&parent.id, "secret_svn_password")
        .unwrap_or_default();
    let identity_config = reposync_core::config::IdentityConfig::default();
    let identity_mapper = IdentityMapper::new(&identity_config)
        .map_err(|e| AppError::Internal(format!("failed to init identity mapper: {e}")))?;
    let baseline = plan.verified_baseline.as_ref().ok_or_else(|| {
        AppError::BadRequest("missing_baseline: admitted plan has no verified baseline".into())
    })?;
    let git_tip = plan
        .git_tip
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("missing_git_tip".into()))?;
    let fingerprint = late_pair_publish_fingerprint(
        &parent.id,
        &git_branch,
        &svn_branch,
        git_tip,
        &baseline.git_sha,
        baseline.svn_revision,
    );
    let fallback_child = reposync_core::db::repo_scope_identity::new_human_repository_id();
    let child_id = resolve_publish_child_id(db, &parent.id, &fingerprint, &fallback_child)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?;
    if existing_children
        .iter()
        .any(|c| c.git_branch == git_branch && c.id != child_id)
    {
        return Err(AppError::BadRequest(format!(
            "a branch pair with git_branch '{}' already exists",
            git_branch
        )));
    }
    let request_id = Uuid::new_v4().to_string();
    let probe = plan.existing_svn_target.clone();
    let published = publish_admitted_late_pair(
        db,
        &state.config,
        &PublishCredentials { svn_password },
        &parent,
        &request,
        &plan,
        &probe,
        &child_id,
        &_user_id,
        &request_id,
        &Arc::new(identity_mapper),
    )
    .await
    .map_err(|refuse| {
        propagate_child_admission_refusal(
            db,
            &parent.id,
            &refuse,
            Some(ChildAdmissionIdentity {
                fingerprint: &fingerprint,
                git_branch: &git_branch,
                svn_branch: &svn_branch,
            }),
        )
    })?;
    if let Some(pending) = take_pending_publish_refusal(&parent.id) {
        return Err(AppError::BadRequest(pending.error_message()));
    }

    info!(
        parent_id = %parent.id,
        child_id = %child_id,
        git_branch = %git_branch,
        svn_branch = %svn_branch,
        git_tip = ?published.git_tip,
        "late-pair publish completed with baseline replay"
    );

    Ok(Json(serde_json::to_value(&published).map_err(|e| {
        AppError::Internal(format!("serialization error: {}", e))
    })?))
}

fn late_pair_reconciliation_view(
    plan: &reposync_core::late_pair::reconciliation::PreparedPlan,
    operation: Option<&reposync_core::db::late_pair_publish_operations::LatePairPublishOperation>,
) -> serde_json::Value {
    use reposync_core::db::late_pair_publish_operations::LatePairPublishState;
    let published = operation.is_some_and(|op| op.state == LatePairPublishState::Completed);
    let progress = operation.and_then(|op| op.reconciliation.as_deref());
    serde_json::json!({
        "mode":if published {"published"} else if operation.is_some() {"durable_operation"} else {"review"},
        "published":published,"admitted":plan.conflicts.is_empty(),
        "pair_state":operation.map(|op|serde_json::to_value(&op.state).unwrap_or_default()).unwrap_or(serde_json::json!("preview")),
        "scheduler_active":published,"policy_version":plan.policy,"parent_id":plan.parent_id,
        "git_branch":plan.git_branch,"svn_branch":plan.svn_branch,"git_tip":plan.git_tip,
        "svn_source_revision":plan.parent_revision,"svn_target_revision":progress.and_then(|p|p.svn_revision).or(plan.target_revision),
        "verified_baseline":{"git_sha":plan.baseline_git_sha,"svn_revision":plan.baseline_svn_revision,"evidence":"scoped producer and exact tree"},
        "baseline_missing_reason":null,"inherited_work":[plan.baseline_git_sha],
        "pending_git":{"count":plan.pending_git_shas.len(),"summary":plan.pending_git_shas},
        "pending_svn":{"knowable":true,"parent_head_revision":plan.parent_revision,"baseline_revision":plan.baseline_svn_revision,
            "note":if plan.include_parent {"Parent advancement explicitly included"} else {"Parent advancement remains outside this pairing"}},
        "conflicts":plan.conflicts.iter().map(|c|format!("{}: {}",c.path,c.reason)).collect::<Vec<_>>(),
        "unknowns":operation.and_then(|op|op.outcome_detail.as_ref()).into_iter().collect::<Vec<_>>(),
        "proposed_svn_copy_source_revision":if plan.target_revision.is_none() {Some(plan.baseline_svn_revision)} else {None},
        "existing_svn_target":{"exists":plan.target_revision.is_some(),"equivalent":false,"uuid":plan.svn_uuid,
            "revision":plan.target_revision,"url":plan.target_url,"note":"Independent target work is retained by the pinned reconciliation"},
        "skip_import_requested":false,"skip_import_applied":false,"skip_import_note":"Every pending Git commit is accounted for; no start-from-now acknowledgement",
        "review_pin":plan.review_pin,"include_parent":plan.include_parent,"result_git_sha":plan.intended_git_sha,
        "result_tree_digest":plan.intended_tree_digest,"operation_id":operation.map(|op|&op.id),
        "updated_at":operation.map(|op|&op.updated_at),"observation":if operation.is_some() {"durable state; remote tips are checked before effects"} else {"fresh captured source and result"},
        "handled_steps":progress.map(|p|p.receipts.len()).unwrap_or(0),"total_steps":plan.steps.len(),
    })
}

async fn attach_svn_probe(
    parent: &reposync_core::models::Repository,
    db: &Database,
    plan: &mut reposync_core::late_pair::LatePairPlan,
) {
    let svn_password = db
        .resolve_credential_chain(&parent.id, "secret_svn_password")
        .unwrap_or_default();
    let urls =
        reposync_core::svn::operand::configured_branch_url(&parent.svn_url, &parent.svn_branch)
            .and_then(|parent_url| {
                reposync_core::svn::operand::configured_branch_url(
                    &parent.svn_url,
                    &plan.svn_branch,
                )
                .map(|target_url| (parent_url, target_url))
            });
    let (parent_svn_url, target_url) = match urls {
        Ok(urls) => urls,
        Err(error) => {
            plan.unknowns
                .push(redact_vcs_error_detail(&error.to_string()));
            return;
        }
    };
    let parent_client = SvnClient::new(&parent_svn_url, &parent.svn_username, &svn_password);
    let target_client = SvnClient::new(&target_url, &parent.svn_username, &svn_password);
    let (probe, pending) = probe_svn_target(
        &parent_client,
        &target_client,
        &parent_svn_url,
        &target_url,
        plan.svn_source_revision,
    )
    .await;
    plan.existing_svn_target = probe;
    plan.pending_svn = pending;
    plan.svn_target_revision = plan.existing_svn_target.revision;
    if plan.existing_svn_target.exists {
        plan.unknowns.push(
            "existing SVN target is not treated as equivalent; reconcile/replay is later".into(),
        );
        plan.proposed_svn_copy_source_revision = None;
        plan.conflicts.push(
            "existing SVN target requires lineage/tree verification before any copy or checkpoint"
                .into(),
        );
    }
}

#[derive(Deserialize)]
struct RefreshPreviewRequest {
    #[serde(default)]
    operation: String,
    #[serde(default)]
    execute: bool,
    /// `false` is an execute attempt and is refused. Omitted means preview.
    #[serde(default)]
    dry_run: Option<bool>,
    /// Re-anchor execution requires this digest. Preview never approves the current plan.
    #[serde(default)]
    approval_digest: String,
}

async fn preview_pair_refresh(
    State(state): State<Arc<AppState>>,
    extension: Option<Extension<Arc<reposync_core::pair_refresh::service::RefreshService>>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RefreshPreviewRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Unauthorized("admin access required".into()));
    }

    let operation = parse_operation(&body.operation).map_err(|other| {
        AppError::BadRequest(format!(
            "unknown_refresh_operation: '{other}' is not a refresh mode. Supported operations are update_pair_from_parent and reanchor."
        ))
    })?;
    let publish = body.dry_run != Some(true) && execution_requested(body.execute, body.dry_run);
    if publish {
        if operation == RefreshOperation::Reanchor && body.approval_digest.trim().is_empty() {
            return Err(AppError::BadRequest(
                "reanchor requires an explicit approval digest".into(),
            ));
        }
        let Some(Extension(service)) = extension else {
            return Err(AppError::BadRequest(
                "refresh service is not attached".into(),
            ));
        };
        let bearer = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("");
        let local_operation = if operation == RefreshOperation::Reanchor {
            reposync_core::pair_refresh::local_operations::LocalOperation::Reanchor
        } else {
            reposync_core::pair_refresh::local_operations::LocalOperation::Update
        };
        let receipt = service
            .run_admitted_local(
                bearer,
                &id,
                reposync_core::pair_refresh::local_operations::LocalRequest {
                    request_id: format!("v1:{id}:{}", body.operation),
                    approval_digest: body.approval_digest.clone(),
                    operation: local_operation,
                    same_name: false,
                    retire: false,
                    approve_current: operation != RefreshOperation::Reanchor,
                    stop_after: None,
                },
            )
            .await
            .map_err(|error| AppError::BadRequest(error.to_string()))?;
        return Ok(Json(
            serde_json::to_value(receipt).map_err(|error| AppError::Internal(error.to_string()))?,
        ));
    }

    let db = &state.db;
    let pair = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound(format!("repository {id} not found")))?;
    let parent_id = pair.parent_id.clone().ok_or_else(|| {
        AppError::BadRequest(
            "not_a_branch_pair: coordinated refresh applies to an existing child pair; this repository has no parent"
                .into(),
        )
    })?;
    let parent = db
        .get_repository(&parent_id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound(format!("parent repository {parent_id} not found")))?;

    let pair_mappings = collect_verified_mappings(db, &pair.id)
        .map_err(|e| AppError::Internal(format!("failed to read pair mappings: {e}")))?;
    let parent_mappings = collect_verified_mappings(db, &parent.id)
        .map_err(|e| AppError::Internal(format!("failed to read parent mappings: {e}")))?;
    let parent_dir = pair_refresh_git_dir(&state, &parent.id);
    let pair_dir = pair_refresh_git_dir(&state, &pair.id);
    let same_remote = pair.git_repo == parent.git_repo && pair.git_api_url == parent.git_api_url;
    let parent_git_token = db
        .resolve_credential_chain(&parent.id, "secret_git_token")
        .unwrap_or_default();
    let pair_git_token = db
        .resolve_credential_chain(&pair.id, "secret_git_token")
        .unwrap_or_default();
    let parent_git_token = (!parent_git_token.is_empty()).then_some(parent_git_token.as_str());
    let pair_git_token = (!pair_git_token.is_empty()).then_some(pair_git_token.as_str());
    let facts = analyze_git_preview(
        GitLayout {
            parent_dir: parent_dir.as_deref(),
            pair_dir: pair_dir.as_deref(),
            same_remote,
        },
        &pair_mappings,
        &parent_mappings,
        &pair.git_branch,
        &parent.git_branch,
        reposync_core::pair_refresh::GitPreviewAuth {
            parent_token: parent_git_token,
            pair_token: pair_git_token,
        },
    );

    let parent_password = db
        .resolve_credential_chain(&parent.id, "secret_svn_password")
        .unwrap_or_default();
    let pair_password = db
        .resolve_credential_chain(&pair.id, "secret_svn_password")
        .unwrap_or_default();
    let parent_url = branch_svn_url(&parent.svn_url, &parent.svn_branch)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let pair_url = branch_svn_url(&pair.svn_url, &pair.svn_branch)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let parent_client = SvnClient::new(&parent_url, &parent.svn_username, &parent_password);
    let pair_client = SvnClient::new(&pair_url, &pair.svn_username, &pair_password);
    let parent_pin = read_svn_pin(
        parent_client.info().await,
        parent_client.last_changed_revision().await,
    );
    let pair_pin = read_svn_pin(
        pair_client.info().await,
        pair_client.last_changed_revision().await,
    );
    let (parent_revision, parent_uuid, parent_missing, parent_svn_note) = parent_pin;
    let (pair_revision, pair_uuid, pair_missing, pair_svn_note) = pair_pin;
    let mut notes = facts.notes;
    if let Some(note) = parent_svn_note {
        notes.push(format!("parent SVN info: {note}"));
    }
    if let Some(note) = pair_svn_note {
        notes.push(format!("pair SVN info: {note}"));
    }

    let observations = RefreshObservations {
        pair_id: pair.id.clone(),
        parent_id: parent.id.clone(),
        pair_git_branch: pair.git_branch.clone(),
        parent_git_branch: parent.git_branch.clone(),
        pair_git_tip: facts.pair.remote_tip.clone(),
        parent_git_tip: facts.parent.remote_tip.clone(),
        pair_local_tip: facts.pair.local_tip.clone(),
        parent_local_tip: facts.parent.local_tip.clone(),
        pair_baseline: facts.pair_baseline.clone(),
        parent_baseline: facts.parent_baseline.clone(),
        pair_pending_git: facts.pair_pending.clone(),
        parent_pending_git: facts.parent_pending.clone(),
        svn_uuid: parent_uuid.clone(),
        pair_svn_uuid: pair_uuid,
        pair_svn_path: pair.svn_branch.clone(),
        parent_svn_path: parent.svn_branch.clone(),
        pair_svn_url: pair_url,
        parent_svn_url: parent_url,
        pair_svn_revision: pair_revision,
        parent_svn_revision: parent_revision,
        pair_svn_missing: pair_missing,
        parent_svn_missing: parent_missing,
        pair_local_ahead: facts.pair.local_ahead.clone(),
        parent_local_ahead: facts.parent.local_ahead.clone(),
        pair_local_ahead_complete: facts.pair.local_ahead_complete,
        parent_local_ahead_complete: facts.parent.local_ahead_complete,
        pair_local_diverged: facts.pair.local_diverged,
        parent_local_diverged: facts.parent.local_diverged,
        notes,
    };
    let plan = build_preview(&observations);
    info!(
        pair_id = %pair.id,
        parent_id = %parent.id,
        plan_digest = %plan.plan_digest,
        pins_complete = plan.pins_complete,
        "pair refresh preview; no durable job and no external write"
    );
    Ok(Json(serde_json::to_value(&plan).map_err(|e| {
        AppError::Internal(format!("serialization error: {e}"))
    })?))
}

fn pair_refresh_git_dir(state: &AppState, repo_id: &str) -> Option<std::path::PathBuf> {
    let path = state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(repo_id)
        .join("git-repo");
    (path.join(".git").exists() || path.join("HEAD").exists()).then_some(path)
}

fn read_svn_pin(
    info: Result<reposync_core::svn::SvnInfo, reposync_core::errors::SvnError>,
    last_changed: Result<i64, reposync_core::errors::SvnError>,
) -> (Option<i64>, Option<String>, bool, Option<String>) {
    match info {
        Ok(info) => {
            let (revision, note) = match last_changed {
                Ok(revision) => (Some(revision), None),
                Err(err) => (
                    Some(info.latest_rev),
                    Some(format!(
                        "last-changed revision unreadable ({err}); pinned repository HEAD instead"
                    )),
                ),
            };
            (revision, Some(info.uuid), false, note)
        }
        Err(err) => {
            let text = err.to_string();
            let missing = svn_path_missing(&text);
            (None, None, missing, Some(text))
        }
    }
}

async fn list_branch_pairs(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<serde_json::Value>>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;

    let children = db
        .list_child_repositories(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;

    let result: Vec<serde_json::Value> = children
        .into_iter()
        .map(|r| serde_json::to_value(r).unwrap_or(serde_json::Value::Null))
        .collect();

    Ok(Json(result))
}

#[derive(Deserialize)]
struct DeleteBranchPairQuery {
    /// When true, omitted `delete_git` / `delete_svn` default to false (new UI contract).
    #[serde(default)]
    explicit_remote_deletion_opts: bool,
    delete_git: Option<bool>,
    delete_svn: Option<bool>,
}

fn remote_deletion_flags(
    explicit_remote_deletion_opts: bool,
    delete_git: Option<bool>,
    delete_svn: Option<bool>,
) -> (bool, bool) {
    if explicit_remote_deletion_opts {
        (delete_git.unwrap_or(false), delete_svn.unwrap_or(false))
    } else {
        (delete_git.unwrap_or(true), delete_svn.unwrap_or(true))
    }
}

fn branch_pair_remote_delete_flags(opts: &DeleteBranchPairQuery) -> (bool, bool) {
    remote_deletion_flags(
        opts.explicit_remote_deletion_opts,
        opts.delete_git,
        opts.delete_svn,
    )
}

async fn delete_branch_pair(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Query(opts): Query<DeleteBranchPairQuery>,
) -> Result<axum::response::Response, AppError> {
    let (_, role) = validate_session_with_role(
        &state,
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"admin access required"})),
        )
            .into_response());
    }
    let repo = state
        .db
        .get_repository(&id)
        .map_err(|error| AppError::Internal(error.to_string()))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    if repo.parent_id.is_none() {
        return Err(AppError::BadRequest(
            "only branch pairs can be deleted (this is a root repository)".into(),
        ));
    }
    let (delete_git, delete_svn) = branch_pair_remote_delete_flags(&opts);
    // Legacy callers retain their documented option interpretation, but never
    // bypass the durable ownership, confinement, outcome and tombstone path.
    let response = remove_repo(
        State(state),
        headers,
        Path(id),
        Query(ManagedRemoveQuery {
            explicit_remote_deletion_opts: true,
            delete_git: Some(delete_git),
            delete_svn: Some(delete_svn),
        }),
    )
    .await?;
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1_048_576)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let mut value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| AppError::Internal(e.to_string()))?;
    value["remote_deletion"] = serde_json::json!({"delete_git_requested":delete_git,"delete_svn_requested":delete_svn,"explicit_opts":opts.explicit_remote_deletion_opts});
    Ok((parts.status, Json(value)).into_response())
}

/// Optional form-value overrides for the SVN test endpoint.
/// When supplied, these take precedence over whatever is in the database so
/// that the user can test unsaved edits.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TestRepoSvnBody {
    svn_url: Option<String>,
    svn_branch: Option<String>,
    svn_username: Option<String>,
    svn_password: Option<String>,
}

/// Optional form-value overrides for the Git test endpoint.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TestRepoGitBody {
    git_api_url: Option<String>,
    git_repo: Option<String>,
    git_token: Option<String>,
}

/// Test SVN connection using form overrides (if provided) or stored credentials.
async fn test_repo_svn(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<TestRepoSvnBody>>,
) -> Result<Json<serde_json::Value>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("db error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repo not found".into()))?;

    let overrides = body.map(|Json(b)| b).unwrap_or_default();

    // Prefer form-supplied values; fall back to saved values.
    let svn_url_base = overrides
        .svn_url
        .filter(|s| !s.is_empty())
        .unwrap_or(repo.svn_url);
    let svn_branch = overrides
        .svn_branch
        .filter(|s| !s.is_empty())
        .unwrap_or(repo.svn_branch);
    let svn_username = overrides
        .svn_username
        .filter(|s| !s.is_empty())
        .unwrap_or(repo.svn_username);

    // Password: prefer form value, then the shared scoped chain. Revocation
    // never falls through to a global key.
    let password = match overrides.svn_password.filter(|v| !v.is_empty()) {
        Some(value) => value,
        None => chain_secret(db, &id, "secret_svn_password")?.unwrap_or_default(),
    };

    let svn_url = match reposync_core::svn::operand::configured_branch_url(
        &svn_url_base,
        &svn_branch,
    ) {
        Ok(url) => url,
        Err(error) => {
            return Ok(Json(
                serde_json::json!({"ok":false,"message":redact_vcs_error_detail(&error.to_string())}),
            ))
        }
    };

    let result = reposync_core::svn::SvnClient::new(&svn_url, &svn_username, &password)
        .info()
        .await;

    match result {
        Ok(info) => Ok(Json(
            serde_json::json!({"ok":true,"message":format!("Repository Root: {}",info.root_url)}),
        )),
        Err(error) => Ok(Json(
            serde_json::json!({"ok":false,"message":redact_vcs_error_detail(&error.to_string())}),
        )),
    }
}

/// Test Git connection using form overrides (if provided) or stored credentials.
async fn test_repo_git(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<TestRepoGitBody>>,
) -> Result<Json<serde_json::Value>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("db error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repo not found".into()))?;

    let overrides = body.map(|Json(b)| b).unwrap_or_default();

    let git_api_url = overrides
        .git_api_url
        .filter(|s| !s.is_empty())
        .unwrap_or(repo.git_api_url);
    let git_repo = overrides
        .git_repo
        .filter(|s| !s.is_empty())
        .unwrap_or(repo.git_repo);

    // Token: prefer form value, then the shared scoped chain. Revocation
    // never falls through to a global key.
    let token = match overrides.git_token.filter(|v| !v.is_empty()) {
        Some(value) => Some(value),
        None => chain_secret(db, &id, "secret_git_token")?,
    };

    let check_url = format!("{}/repos/{}", git_api_url.trim_end_matches('/'), git_repo);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| AppError::Internal(format!("http client error: {}", e)))?;

    let mut req = client.get(&check_url);
    if let Some(ref tok) = token {
        req = req.header("Authorization", format!("token {}", tok));
    }

    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                let name = json
                    .get("full_name")
                    .or_else(|| json.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&git_repo);
                Ok(Json(
                    serde_json::json!({"ok": true, "message": format!("Repository found: {}", name)}),
                ))
            } else {
                Ok(Json(
                    serde_json::json!({"ok": true, "message": "Repository is accessible"}),
                ))
            }
        }
        Ok(resp) => {
            let status = resp.status();
            Ok(Json(
                serde_json::json!({"ok": false, "message": format!("HTTP {} — check credentials and URL", status)}),
            ))
        }
        Err(e) => Ok(Json(
            serde_json::json!({"ok": false, "message": format!("Connection failed: {}", e)}),
        )),
    }
}

// ---------------------------------------------------------------------------
// Skip Commit — exact per-commit disposition (#66 / RS-C04)
// ---------------------------------------------------------------------------

fn repo_git_workdir(state: &AppState, repo_id: &str) -> std::path::PathBuf {
    state
        .config
        .daemon
        .data_dir
        .join("repos")
        .join(repo_id)
        .join("git-repo")
}

fn workdir_ready(path: &std::path::Path) -> bool {
    path.join(".git").exists() || path.join("HEAD").exists()
}

async fn observed_remote_tip(
    repo: &reposync_core::models::Repository,
    db: &Database,
    workdir: Option<&std::path::Path>,
) -> Result<Option<String>, AppError> {
    let git_token = db
        .resolve_credential_chain(&repo.id, "secret_git_token")
        .unwrap_or_default();
    let provider = match repo.git_provider.as_str() {
        "gitea" => reposync_core::config::GitProvider::Gitea,
        _ => reposync_core::config::GitProvider::GitHub,
    };
    let github_client =
        reposync_core::git::github::GitHubClient::new(&repo.git_api_url, &git_token, provider);
    match github_client
        .get_branch_sha(&repo.git_repo, &repo.git_branch)
        .await
    {
        Ok(sha) => Ok(Some(sha)),
        Err(e) => {
            warn!(
                repo_id = %repo.id,
                error = %e,
                "could not fetch remote tip for skip-commit; falling back to local workdir"
            );
            if let Some(workdir) = workdir {
                if workdir_ready(workdir) {
                    return reposync_core::skip_commit::git_success(
                        workdir,
                        &["rev-parse", "HEAD"],
                    )
                    .map(|output| {
                        Some(
                            String::from_utf8_lossy(&output.stdout)
                                .trim()
                                .to_ascii_lowercase(),
                        )
                    })
                    .map_err(|refuse| AppError::Conflict(refuse.message()));
                }
            }
            Ok(None)
        }
    }
}

async fn skip_commit_context(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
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
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    let workdir = repo_git_workdir(&state, &id);
    if !workdir_ready(&workdir) {
        return Err(AppError::Conflict(format!(
            "{}: local Git workdir is unavailable for exact skip planning",
            skip_reason::WORKDIR_UNAVAILABLE
        )));
    }

    let remote_tip = observed_remote_tip(&repo, db, Some(&workdir)).await?;
    let context = build_skip_context(db, &id, &workdir, remote_tip.as_deref())
        .map_err(|refuse| AppError::Conflict(refuse.message()))?;
    Ok(Json(serde_json::json!({ "ok": true, "context": context })))
}

async fn acquire_skip_commit_writer<'db>(
    db: &'db Database,
    id: &str,
) -> Result<
    (
        reposync_core::busy::BusyGuard,
        reposync_core::db::ordinary_writer_windows::OrdinaryWriterWindow<'db>,
    ),
    AppError,
> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        reposync_core::db::pair_refresh_operations::require_no_pair_refresh_hold(
            &db.conn(),
            Some(id),
        )
        .map_err(|error| AppError::Conflict(error.to_string()))?;
        if let Some(busy) = reposync_core::busy::try_acquire(id) {
            reposync_core::db::late_pair_publish_operations::require_no_reconciliation_hold(
                &db.conn(),
                id,
            )
            .map_err(AppError::Conflict)?;
            if let Some(window) = db
                .try_begin_ordinary_writer_window(Some(id))
                .map_err(|error| AppError::Conflict(error.to_string()))?
            {
                return Ok((busy, window));
            }
            // Release this attempt before waiting for the existing writer.
            drop(busy);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::Conflict(format!(
                "{}: existing writer has not released its scope",
                skip_reason::WRITER_HELD
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn skip_commit(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SkipCommitRequest>,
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
    reject_held_import(db, &id)?;
    let (_busy, writer_window) = acquire_skip_commit_writer(db, &id).await?;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    let workdir = repo_git_workdir(&state, &id);
    if !workdir_ready(&workdir) {
        return Err(AppError::Conflict(format!(
            "{}: local Git workdir is unavailable; exact skip requires proven ancestry",
            skip_reason::WORKDIR_UNAVAILABLE
        )));
    }

    let remote_tip = observed_remote_tip(&repo, db, Some(&workdir))
        .await?
        .ok_or_else(|| {
            AppError::Conflict(format!(
                "{}: remote tip could not be observed for exact skip",
                skip_reason::TIP_MISMATCH
            ))
        })?;

    let bridge_tip = reposync_core::skip_commit::git_success(&workdir, &["rev-parse", "HEAD"])
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .to_ascii_lowercase()
        })
        .ok();

    let outcome = reposync_core::skip_commit::execute_exact_skip_with_writer_window(
        db,
        &id,
        &workdir,
        &remote_tip,
        bridge_tip.as_deref(),
        &body,
        writer_window,
    )
    .map_err(|refuse| AppError::Conflict(refuse.message()))?;

    let _ = db.reset_consecutive_errors(&id);
    let _ = db.conn().execute(
        "UPDATE repositories SET sync_status = 'idle' WHERE id = ?1",
        rusqlite::params![&id],
    );

    let excluded_summary = outcome
        .excluded_commits
        .iter()
        .map(|sha| sha.chars().take(8).collect::<String>())
        .collect::<Vec<_>>()
        .join(", ");
    let _ = db.insert_audit_log_with_repo(AuditLogInput {
        action: "skip_commit",
        direction: Some("git_to_svn"),
        svn_rev: None,
        git_sha: Some(&outcome.new_cursor),
        author: None,
        details: Some(&format!(
            "Exact skip from {} to {} excluded [{}]; {} pending commit(s) remain",
            &outcome.old_cursor[..8.min(outcome.old_cursor.len())],
            &outcome.new_cursor[..8.min(outcome.new_cursor.len())],
            excluded_summary,
            outcome.remaining_pending.len()
        )),
        success: true,
        repo_id: Some(&id),
    });

    info!(
        repo_id = %id,
        old_cursor = %outcome.old_cursor,
        new_cursor = %outcome.new_cursor,
        excluded = outcome.excluded_commits.len(),
        remaining_pending = outcome.remaining_pending.len(),
        "exact skip-commit accepted"
    );

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "Selected commits excluded; frontier advanced without adopting live HEAD",
        "old_sha": outcome.old_cursor,
        "new_sha": outcome.new_cursor,
        "excluded_commits": outcome.excluded_commits,
        "remaining_pending": outcome.remaining_pending,
    })))
}

// ---------------------------------------------------------------------------
// Retry — resume a circuit-broken repo
// ---------------------------------------------------------------------------

async fn retry_repo(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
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
    reject_held_import(db, &id)?;
    let _ = db.reset_consecutive_errors(&id);
    let _ = db.conn().execute(
        "UPDATE repositories SET sync_status = 'idle' WHERE id = ?1",
        rusqlite::params![&id],
    );

    info!(repo_id = %id, "retry: circuit breaker reset, sync resumed");

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "Sync resumed",
    })))
}

// ---------------------------------------------------------------------------
// Git Hook Download — serve a pre-commit hook script
// ---------------------------------------------------------------------------

async fn get_pre_commit_hook(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<axum::response::Response, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;

    let allowed: Vec<String> = repo
        .allowed_paths
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let blocked: Vec<String> = repo
        .blocked_patterns
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let script = reposync_core::path_projection::render_pre_commit_hook_script(&allowed, &blocked);

    Ok(axum::response::Response::builder()
        .status(200)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Content-Disposition", "attachment; filename=\"pre-commit\"")
        .body(axum::body::Body::from(script))
        .unwrap())
}

// #65 additive reviewed-removal API. DTOs do not accept a client-authored plan,
// actor, remote endpoint, result receipt or cleanup-completed flag.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewRemovalV2 {
    #[serde(default)]
    archive_pair: bool,
    #[serde(default)]
    delete_git: bool,
    #[serde(default)]
    delete_svn: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveRemovalV2 {
    #[serde(default)]
    archive_pair: bool,
    delete_git: bool,
    delete_svn: bool,
    review_pin: String,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueRemovalV2 {
    operation_id: String,
}

async fn removal_actor_v2(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Result<Result<String, axum::response::Response>, AppError> {
    let (actor, role) = validate_session_with_role(
        state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Ok(Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"admin access required"})),
        )
            .into_response()));
    }
    Ok(Ok(actor))
}

fn removal_v2_refusal(error: impl std::fmt::Display) -> axum::response::Response {
    (StatusCode::CONFLICT,Json(serde_json::json!({"ok":false,"action":"managed_remove","state":"blocked","registration_listed":null,"error":reposync_core::errors::redact_vcs_error_detail(&error.to_string())}))).into_response()
}

async fn review_removal_v2(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ReviewRemovalV2>,
) -> Result<axum::response::Response, AppError> {
    let actor = match removal_actor_v2(&state, &headers).await? {
        Ok(actor) => actor,
        Err(response) => return Ok(response),
    };
    let choices = reposync_core::db::managed_remove::RemovalChoices {
        delete_git: body.delete_git,
        delete_svn: body.delete_svn,
        archive_pair: body.archive_pair,
    };
    let plan = match reposync_core::managed_remove::reviewed::capture(
        &state.db,
        &state.config.daemon.data_dir,
        &id,
        &actor,
        choices,
    )
    .await
    {
        Ok(plan) => plan,
        Err(error) => return Ok(removal_v2_refusal(error)),
    };
    let mut dependency = removal_dependency_preview_json(&state.db, &id)?;
    if plan.choices.archive_pair {
        if let Some(credentials) = dependency
            .get_mut("credentials")
            .and_then(|v| v.as_array_mut())
        {
            for credential in credentials {
                credential["action"] = serde_json::json!("retain_for_archive");
            }
        }
    }
    Ok(Json(serde_json::json!({"ok":true,"action":"reviewed_removal","protocol":2,"repo_id":id,"review_pin":plan.approval_digest,"delete_git":plan.choices.delete_git,"delete_svn":plan.choices.delete_svn,"archive_pair":plan.choices.archive_pair,"git":plan.git,"svn":plan.svn,"dependency_preview":dependency,"retention":if plan.choices.archive_pair { "Terminal archived pair: surviving branch, registration, local data, audit and mappings retained indefinitely. Sync and restore are blocked." } else { "Indefinite tombstone, audit and mapping retention; no automatic purge. Restore returns a disabled registration and does not recreate deleted remote branches." }})).into_response())
}

async fn run_removal_v2(
    state: &Arc<AppState>,
    id: &str,
    actor: &str,
    op: reposync_core::db::managed_remove::ManagedRemoveOperation,
) -> Result<axum::response::Response, AppError> {
    let progress = state.get_repo_import_progress(id).await;
    let phase = progress.read().await.phase.clone();
    if !matches!(
        phase,
        ImportPhase::Idle | ImportPhase::Completed | ImportPhase::Failed | ImportPhase::Cancelled
    ) {
        signal_import_stop(state, id).await;
        let (code, body) = removal_response(&state.db, &op, registration_listed(&state.db, id)?)?;
        return Ok((code, body).into_response());
    }
    match reposync_core::managed_remove::reviewed::run(
        &state.db,
        &state.config.daemon.data_dir,
        id,
        actor,
        &op.id,
    )
    .await
    {
        Ok(operation) => {
            let (code, body) =
                removal_response(&state.db, &operation, registration_listed(&state.db, id)?)?;
            Ok((code, body).into_response())
        }
        Err(error) => {
            let Some(current) = state
                .db
                .managed_removal_operation(id, &op.id)
                .map_err(|e| AppError::Internal(e.to_string()))?
            else {
                return Ok(removal_v2_refusal("the operation document is unavailable; retain the original request and do not infer completion"));
            };
            let (_, mut body) =
                removal_response(&state.db, &current, registration_listed(&state.db, id)?)?;
            body.0["ok"] = serde_json::json!(false);
            body.0["message"] = serde_json::json!(reposync_core::errors::redact_vcs_error_detail(
                &error.to_string()
            ));
            Ok((StatusCode::CONFLICT, body).into_response())
        }
    }
}

async fn approve_removal_v2(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ApproveRemovalV2>,
) -> Result<axum::response::Response, AppError> {
    let actor = match removal_actor_v2(&state, &headers).await? {
        Ok(actor) => actor,
        Err(response) => return Ok(response),
    };
    let choices = reposync_core::db::managed_remove::RemovalChoices {
        delete_git: body.delete_git,
        delete_svn: body.delete_svn,
        archive_pair: body.archive_pair,
    };
    let op = match reposync_core::managed_remove::reviewed::begin(
        &state.db,
        &state.config.daemon.data_dir,
        &id,
        &actor,
        choices,
        &body.review_pin,
        &body.request_id,
    )
    .await
    {
        Ok(op) => op,
        Err(error) => {
            // A failed claim response may itself be uncertain. Read the real
            // durable identity before telling the browser it may retire its
            // pending request. This branch never launches native effects.
            match state.db.managed_removal(&id) {
                Ok(Some(op)) if op.version==2 && op.initiator_id==actor && op.request_id==body.request_id && op.target_fingerprint==body.review_pin && !op.state.is_terminal_success()=>{
                    let (code,body)=removal_response(&state.db,&op,registration_listed(&state.db,&id)?)?;
                    return Ok((code,body).into_response());
                },
                Ok(_)=>return Ok((StatusCode::CONFLICT,Json(serde_json::json!({"ok":false,"action":"managed_remove","state":"blocked","request_rejected":true,"registration_listed":registration_listed(&state.db,&id)?,"error":reposync_core::errors::redact_vcs_error_detail(&error.to_string())}))).into_response()),
                Err(_)=>return Ok(removal_v2_refusal("removal admission could not be confirmed; retain the original request for operation lookup")),
            }
        }
    };
    run_removal_v2(&state, &id, &actor, op).await
}

async fn continue_removal_v2(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ContinueRemovalV2>,
) -> Result<axum::response::Response, AppError> {
    let actor = match removal_actor_v2(&state, &headers).await? {
        Ok(actor) => actor,
        Err(response) => return Ok(response),
    };
    let op = state
        .db
        .managed_removal_operation(&id, &body.operation_id)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("removal operation not found".into()))?;
    if op.version != 2 || op.initiator_id != actor {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"this removal belongs to another actor or protocol"})),
        )
            .into_response());
    }
    run_removal_v2(&state, &id, &actor, op).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupRemovalRequestV2 {
    request_id: String,
    review_pin: String,
}

async fn lookup_removal_request_v2(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<LookupRemovalRequestV2>,
) -> Result<axum::response::Response, AppError> {
    let actor = match removal_actor_v2(&state, &headers).await? {
        Ok(actor) => actor,
        Err(response) => return Ok(response),
    };
    match state
        .db
        .reviewed_removal_request(&id, &actor, &query.request_id, &query.review_pin)
    {
        Ok(Some(op)) => {
            let (code, body) =
                removal_response(&state.db, &op, registration_listed(&state.db, &id)?)?;
            Ok((code, body).into_response())
        }
        Ok(None) => Err(AppError::NotFound(
            "no matching removal request has a retained operation receipt".into(),
        )),
        Err(error) => Ok(removal_v2_refusal(error)),
    }
}
