//! Git→SVN tag sync settings of a pair and the tags it holds (#416).
//!
//! `GET /api/repos/:id/tags` reads the settings, the SVN tags path in use
//! and every tag row with its state and reason; any signed-in user. `PUT`
//! changes the settings; administrators only. A tags path (set or derived)
//! that is, contains or lies inside another pair's SVN branch is refused.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use reposync_core::db::pair_tags::{PairTag, TagSyncSettings};
use reposync_core::db::queries::AuditLogInput;
use reposync_core::tag_sync::{effective_tags_path, tags_path_overlap, tags_path_problem};

use crate::api::auth::{validate_session, validate_session_with_role};
use crate::api::status::AppError;
use crate::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/repos/:id/tags", get(get_tags).put(put_tags))
}

#[derive(Debug, Serialize)]
struct TagSyncView {
    /// Tag sync is on for this pair.
    sync_tags: bool,
    /// The SVN tags path an administrator set; `null` uses the derived one.
    svn_tags_path: Option<String>,
    /// The tags path tag sync uses, when there is one.
    effective_svn_tags_path: Option<String>,
    /// Why there is none (the layout is not standard and none is set).
    svn_tags_path_problem: Option<String>,
    /// Tags held with a reason.
    held_count: i64,
    tags: Vec<PairTag>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TagSyncUpdate {
    sync_tags: bool,
    #[serde(default)]
    svn_tags_path: Option<String>,
}

/// Why `tags_path` overlaps another pair's SVN branch, if it does.
fn overlap(
    db: &reposync_core::db::Database,
    repo: &reposync_core::models::Repository,
    tags_path: &str,
) -> Result<Option<String>, AppError> {
    tags_path_overlap(db, &repo.id, &repo.svn_url, tags_path)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))
}

fn view(state: &AppState, id: &str) -> Result<TagSyncView, AppError> {
    let db = &state.db;
    let repo = db
        .get_repository(id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let settings = db
        .tag_sync_settings(id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    let (effective, problem) =
        match effective_tags_path(&repo.svn_branch, settings.svn_tags_path.as_deref()) {
            Ok(path) => match overlap(db, &repo, &path)? {
                Some(problem) => (None, Some(problem)),
                None => (Some(path), None),
            },
            Err(problem) => (None, Some(problem)),
        };
    Ok(TagSyncView {
        sync_tags: settings.sync_tags,
        svn_tags_path: settings.svn_tags_path,
        effective_svn_tags_path: effective,
        svn_tags_path_problem: problem,
        held_count: db
            .held_pair_tag_count(id)
            .map_err(|e| AppError::Internal(format!("database error: {e}")))?,
        tags: db
            .pair_tags(id)
            .map_err(|e| AppError::Internal(format!("database error: {e}")))?,
    })
}

async fn get_tags(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<TagSyncView>, AppError> {
    validate_session(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    Ok(Json(view(&state, &id)?))
}

async fn put_tags(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<TagSyncUpdate>,
) -> Result<Json<TagSyncView>, AppError> {
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    let db = &state.db;
    let repo = db
        .get_repository(&id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
        .ok_or_else(|| AppError::NotFound("repository not found".into()))?;
    crate::api::repos::repository_settings_writable(db, &id)?;

    let path = body
        .svn_tags_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| path.strip_prefix('/').unwrap_or(path).to_string());
    if let Some(path) = &path {
        if let Some(problem) = tags_path_problem(&repo.svn_branch, path) {
            return Err(AppError::BadRequest(format!("svn_tags_path {problem}")));
        }
        if let Some(problem) = overlap(db, &repo, path)? {
            return Err(AppError::BadRequest(format!(
                "svn_tags_path refused: {problem}"
            )));
        }
    }
    if body.sync_tags {
        let effective =
            effective_tags_path(&repo.svn_branch, path.as_deref()).map_err(|problem| {
                AppError::BadRequest(format!("tag sync cannot be turned on: {problem}"))
            })?;
        if let Some(problem) = overlap(db, &repo, &effective)? {
            return Err(AppError::BadRequest(format!(
                "tag sync cannot be turned on: {problem}"
            )));
        }
    }
    let settings = TagSyncSettings {
        sync_tags: body.sync_tags,
        svn_tags_path: path,
    };
    let before = db
        .tag_sync_settings(&id)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?;
    if !db
        .set_tag_sync_settings(&id, &settings)
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?
    {
        return Err(AppError::NotFound("repository not found".into()));
    }
    if before.as_ref() != Some(&settings) {
        let details = serde_json::json!({
            "sync_tags": settings.sync_tags,
            "svn_tags_path": settings.svn_tags_path,
        })
        .to_string();
        let _ = db.insert_audit_log_with_repo(AuditLogInput {
            action: "tag_sync_settings_changed",
            direction: None,
            svn_rev: None,
            git_sha: None,
            author: Some(&user_id),
            details: Some(&details),
            success: true,
            repo_id: Some(&id),
        });
    }
    Ok(Json(view(&state, &id)?))
}
