//! Conflict management API endpoints.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::auth::{validate_session, validate_session_with_role};
use crate::api::status::AppError;
use crate::AppState;
use reposync_core::db::queries::{ConflictDecision, ConflictDecisionOutcome};

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ListConflictsQuery {
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub status: Option<String>,
    pub repo_id: Option<String>,
}

#[derive(Serialize)]
struct ConflictListItem {
    id: String,
    file_path: String,
    conflict_type: String,
    status: String,
    svn_revision: Option<i64>,
    git_hash: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
    repo_id: Option<String>,
}

/// `page` opts into the explicit page envelope. Unpaged legacy callers retain their array shape.
#[derive(Serialize)]
#[serde(untagged)]
enum ConflictListResponse {
    Legacy(Vec<ConflictListItem>),
    Page(reposync_core::models::PaginatedResult<ConflictListItem>),
}

#[derive(Serialize)]
struct ConflictDetail {
    id: String,
    file_path: String,
    conflict_type: String,
    svn_content: Option<String>,
    git_content: Option<String>,
    base_content: Option<String>,
    svn_revision: Option<i64>,
    git_hash: Option<String>,
    status: String,
    resolution: Option<String>,
    resolved_by: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
    repo_id: Option<String>,
    /// The text stored with a `custom` decision. RepoSync has not written it anywhere else.
    resolved_content: Option<String>,
    /// Send back as `expected_version` so a decision is refused if the conflict changed.
    version: String,
    /// Present when the engine was asked to write the decision to the repositories:
    /// `requested`, `applying`, `applied`, `failed`, `unverified` or `superseded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    apply_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    apply_detail: Option<String>,
    /// Whether a decision recorded now would be handed to the engine to apply: the
    /// service allows it and the engine can apply this kind of conflict.
    apply_available: bool,
}

#[derive(Deserialize)]
pub struct ResolveConflictRequest {
    pub resolution: String,
    /// The resolved text for `custom`, stored exactly as sent. An empty string is a
    /// decision that the file is empty; leaving it out is refused.
    #[serde(default, alias = "content")]
    pub merged_content: Option<String>,
    /// The `version` from the read this decision was made on.
    #[serde(default)]
    pub expected_version: Option<String>,
}

/// The signed-in user's name, for the decision record.
async fn deciding_user(state: &Arc<AppState>, headers: &HeaderMap) -> Result<String, AppError> {
    let (user_id, _role) = validate_session_with_role(
        state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    Ok(state
        .db
        .get_user(&user_id)
        .ok()
        .flatten()
        .map(|user| user.username)
        .unwrap_or(user_id))
}

/// Turn a decision that was not recorded into the reply that says why. For a recorded one,
/// say whether the engine was asked to apply it.
fn decision_recorded(id: &str, outcome: ConflictDecisionOutcome) -> Result<bool, AppError> {
    match outcome {
        ConflictDecisionOutcome::Recorded { apply_requested } => Ok(apply_requested),
        ConflictDecisionOutcome::NotFound => {
            Err(AppError::NotFound(format!("conflict '{id}' not found")))
        }
        ConflictDecisionOutcome::AlreadyDecided {
            status,
            resolution,
            resolved_by,
        } => Err(AppError::Conflict(format!(
            "conflict '{id}' is already {status}{}{}; nothing was changed",
            resolution
                .map(|value| format!(" as {value}"))
                .unwrap_or_default(),
            resolved_by
                .map(|value| format!(" by {value}"))
                .unwrap_or_default(),
        ))),
        ConflictDecisionOutcome::Changed => Err(AppError::Conflict(format!(
            "conflict '{id}' changed after it was read; read it again before deciding"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/conflicts", get(list_conflicts))
        .route("/api/conflicts/:id", get(get_conflict))
        .route("/api/conflicts/:id/resolve", post(resolve_conflict))
        .route("/api/conflicts/:id/defer", post(defer_conflict))
}

async fn list_conflicts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ListConflictsQuery>,
) -> Result<Json<ConflictListResponse>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    if query.page == Some(0) || query.per_page == Some(0) || query.repo_id.as_deref() == Some("") {
        return Err(AppError::BadRequest(
            "page/per_page must be positive and repo_id must not be empty".into(),
        ));
    }
    let pagination = reposync_core::models::Pagination {
        page: query.page.unwrap_or(1),
        per_page: query.per_page.unwrap_or(20).min(100),
    };
    let result = state
        .db
        .list_conflict_page(
            query.status.as_deref().filter(|s| !s.is_empty()),
            query.repo_id.as_deref(),
            &pagination,
        )
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?;
    let items = result
        .items
        .into_iter()
        .map(|c| ConflictListItem {
            id: c.id,
            file_path: c.file_path,
            conflict_type: c.conflict_type,
            status: c.status,
            svn_revision: c.svn_rev,
            git_hash: c.git_sha,
            created_at: c.created_at,
            resolved_at: c.resolved_at,
            repo_id: c.repo_id,
        })
        .collect();
    Ok(Json(if query.page.is_some() {
        ConflictListResponse::Page(reposync_core::models::PaginatedResult {
            items,
            total: result.total,
            page: result.page,
            per_page: result.per_page,
            total_pages: result.total_pages,
        })
    } else {
        ConflictListResponse::Legacy(items)
    }))
}

async fn get_conflict(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConflictDetail>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let db = &state.db;
    let conflict = db
        .get_conflict(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?
        .ok_or_else(|| AppError::NotFound(format!("conflict '{}' not found", id)))?;
    let resolved_content = db
        .conflict_resolved_content(&id)
        .map_err(|e| AppError::Internal(format!("database error: {}", e)))?;
    let version = reposync_core::db::Database::conflict_version(&conflict);

    let apply = match conflict.repo_id.as_deref() {
        Some(repo_id) => db
            .conflict_apply(repo_id, &id)
            .map_err(|e| AppError::Internal(format!("database error: {}", e)))?,
        None => None,
    };

    let apply_available = state.config.sync.apply_conflict_decisions
        && reposync_core::db::Database::conflict_decision_can_be_applied(&conflict);

    Ok(Json(ConflictDetail {
        resolved_content,
        version,
        apply_available,
        apply_state: apply.as_ref().map(|apply| apply.state.as_str()),
        apply_detail: apply.and_then(|apply| apply.detail),
        id: conflict.id,
        file_path: conflict.file_path,
        conflict_type: conflict.conflict_type,
        svn_content: conflict.svn_content,
        git_content: conflict.git_content,
        base_content: conflict.base_content,
        svn_revision: conflict.svn_rev,
        git_hash: conflict.git_sha,
        status: conflict.status,
        resolution: conflict.resolution,
        resolved_by: conflict.resolved_by,
        created_at: conflict.created_at,
        resolved_at: conflict.resolved_at,
        repo_id: conflict.repo_id,
    }))
}

async fn resolve_conflict(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ResolveConflictRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = deciding_user(&state, &headers).await?;

    let resolution = match body.resolution.as_str() {
        "accept_svn" | "accept_git" | "custom" => body.resolution.as_str(),
        other => {
            return Err(AppError::BadRequest(format!(
                "invalid resolution '{}': must be accept_svn, accept_git, or custom",
                other
            )));
        }
    };
    let content = match (resolution, body.merged_content.as_deref()) {
        ("custom", None) => {
            return Err(AppError::BadRequest(
                "a custom resolution needs merged_content; send an empty string for an empty file"
                    .into(),
            ));
        }
        ("custom", Some(content)) => Some(content),
        (_, Some(_)) => {
            return Err(AppError::BadRequest(
                "merged_content is only accepted with a custom resolution".into(),
            ));
        }
        (_, None) => None,
    };

    let outcome = state
        .db
        .record_conflict_decision(
            &id,
            ConflictDecision {
                status: "resolved",
                resolution,
                resolved_by: &user,
                content,
                expected_version: body.expected_version.as_deref(),
                request_apply: state.config.sync.apply_conflict_decisions,
            },
        )
        .map_err(|e| AppError::Internal(format!("failed to resolve conflict: {}", e)))?;
    let apply_requested = decision_recorded(&id, outcome)?;

    // Broadcast update via WebSocket
    let update = serde_json::json!({
        "type": "conflict_resolved",
        "conflict_id": id,
        "resolution": body.resolution,
    });
    let _ = state.ws_broadcast.send(update.to_string());

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": if apply_requested {
            format!(
                "conflict {id} recorded as resolved; RepoSync will write the resolution to SVN and Git when the next sync cycle sees the same conflict"
            )
        } else {
            format!(
                "conflict {id} recorded as resolved; RepoSync did not write the resolution to SVN or Git"
            )
        },
        "applied": false,
        "apply_requested": apply_requested,
        "content_stored": content.is_some(),
        "resolved_by": user,
    })))
}

async fn defer_conflict(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = deciding_user(&state, &headers).await?;

    let outcome = state
        .db
        .record_conflict_decision(
            &id,
            ConflictDecision {
                status: "deferred",
                resolution: "deferred",
                resolved_by: &user,
                content: None,
                expected_version: None,
                request_apply: false,
            },
        )
        .map_err(|e| AppError::Internal(format!("failed to defer conflict: {}", e)))?;
    decision_recorded(&id, outcome)?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "message": format!("conflict {} deferred", id),
    })))
}
