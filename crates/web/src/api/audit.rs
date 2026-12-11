//! Audit log API endpoints.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::auth::validate_session_with_role;
use crate::api::status::AppError;
use crate::AppState;
use reposync_core::db::queries::AuditLogEntry;

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct AuditQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub page: Option<u32>,
    pub success: Option<bool>,
    pub action: Option<String>,
    pub repo_id: Option<String>,
}

#[derive(Serialize)]
struct AuditEntryView {
    id: i64,
    created_at: String,
    action: String,
    details: Option<String>,
    author: Option<String>,
    direction: Option<String>,
    svn_rev: Option<i64>,
    git_sha: Option<String>,
    success: bool,
    repo_id: Option<String>,
}

#[derive(Serialize)]
struct AuditListResponse {
    entries: Vec<AuditEntryView>,
    total: u64,
    page: Option<u64>,
    per_page: u32,
    total_pages: u64,
    offset: u64,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/audit", get(list_audit))
        .route("/api/audit/sign-in", get(list_sign_in_audit))
}

/// The page a query asks for, after the checks both lists make.
fn page_of(query: &AuditQuery) -> Result<(u32, u64), AppError> {
    if query.page == Some(0) || query.limit == Some(0) || query.repo_id.as_deref() == Some("") {
        return Err(AppError::BadRequest(
            "page/limit must be positive and repo_id must not be empty".into(),
        ));
    }
    let limit = query.limit.unwrap_or(50).min(500);
    // An explicit page takes precedence; legacy offset requests keep their actual offset in the envelope.
    let offset = query
        .page
        .map(|page| u64::from(page - 1) * u64::from(limit))
        .unwrap_or(u64::from(query.offset.unwrap_or(0)));
    Ok((limit, offset))
}

fn page_response(
    entries: Vec<AuditLogEntry>,
    total: u64,
    limit: u32,
    offset: u64,
) -> Json<AuditListResponse> {
    let entries = entries
        .into_iter()
        .map(|e| AuditEntryView {
            id: e.id,
            created_at: e.created_at,
            action: e.action,
            details: e.details,
            author: e.author,
            direction: e.direction,
            svn_rev: e.svn_rev,
            git_sha: e.git_sha,
            success: e.success,
            repo_id: e.repo_id,
        })
        .collect();
    Json(AuditListResponse {
        entries,
        total,
        page: offset
            .is_multiple_of(u64::from(limit))
            .then_some(offset / u64::from(limit) + 1),
        per_page: limit,
        total_pages: total.div_ceil(u64::from(limit)),
        offset,
    })
}

/// The synchronization history, for every signed-in user. Sign-in entries
/// are not in it: they are in their own table with their own ids
/// (`/api/audit/sign-in`), so a sign-in attempt changes no id, total or
/// row of this list.
async fn list_audit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<AuditListResponse>, AppError> {
    validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    let (limit, offset) = page_of(&query)?;
    let (entries, total) = state
        .db
        .list_audit_log_filtered(
            query.repo_id.as_deref(),
            query.success,
            query.action.as_deref().filter(|s| !s.is_empty()),
            limit,
            offset,
        )
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?;
    Ok(page_response(entries, total, limit, offset))
}

/// The sign-in log: refusals, local sign-ins beside the directory, sign-in
/// source changes and directory attribute choices. They name accounts and
/// say which names the directory has, so only administrators read them.
/// Sign-in entries belong to no repository: a repository filter matches
/// none.
async fn list_sign_in_audit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<AuditListResponse>, AppError> {
    let (_user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    let (limit, offset) = page_of(&query)?;
    if query.repo_id.is_some() {
        return Ok(page_response(Vec::new(), 0, limit, offset));
    }
    let (entries, total) = state
        .db
        .list_sign_in_audit(
            query.success,
            query.action.as_deref().filter(|s| !s.is_empty()),
            limit,
            offset,
        )
        .map_err(|e| AppError::Internal(format!("database error: {e}")))?;
    Ok(page_response(entries, total, limit, offset))
}
