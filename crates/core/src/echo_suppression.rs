//! Receipt-backed echo classification for team-mode sync (RS-05).
//!
//! Marker text (`[reposync]`) is diagnostic only; skip decisions require an
//! exact repository-scoped operation receipt.

use rusqlite::params;
use tracing::{debug, warn};

use crate::db::git_push_operations::GitPushOperationState;
use crate::db::svn_commit_operations::SvnCommitOperationState;
use crate::db::Database;
use crate::echo_receipt_scope::{
    read_git_no_target_receipt, read_svn_no_target_receipt, receipt_generation_accepted,
    repo_echo_generation,
};
use crate::errors::{DatabaseError, SyncError};
use crate::history_inspect::is_full_git_oid;

pub const SYNC_MARKER: &str = "[reposync]";

/// How an incoming change should be treated during team-mode fetch/apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoDisposition {
    /// RepoSync already produced or handled this change for this repository.
    SkipEcho,
    /// Apply once; marker was present without a matching receipt.
    ApplyGenuineWithMarkerHint,
    /// Apply once; no marker and no receipt.
    ApplyGenuine,
    /// Incoming change matches a Running journal without a finalized receipt.
    DeferPendingJournal,
}

pub struct TeamEchoContext<'a> {
    pub db: &'a Database,
    pub repo_id: &'a str,
    pub no_target_projection: &'a str,
}

/// Result of validating a stored no-target receipt against admission scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoTargetReceiptVerdict {
    Accepted,
    RepoOrShaMismatch,
    ProjectionMismatch,
    UnverifiedOutcome,
    StaleGeneration,
}

/// Validate a Git no-target receipt with the same scoping the admission writer binds.
/// A prior-generation Git no-target receipt may prove an SVN-emitted column tip
/// only when it carries verified outcome bytes for that SHA and projection.
pub(crate) fn stale_generation_receipt_proves_emitted_git_column(
    record: &serde_json::Value,
    repo_id: &str,
    column_sha: &str,
    current_generation: i64,
    expected_scope_uuid: Option<&str>,
) -> bool {
    if record["repo_id"] != repo_id
        || record["git_sha"] != column_sha
        || !is_full_git_oid(column_sha)
    {
        return false;
    }
    if let Some(expected) = expected_scope_uuid {
        if record.get("scope_uuid").and_then(|value| value.as_str()) != Some(expected) {
            return false;
        }
    }
    if receipt_generation_accepted(record, current_generation) {
        return false;
    }
    let projection = record["projection"].as_str().unwrap_or("");
    if projection.is_empty() {
        return false;
    }
    git_no_target_outcome_is_verified(record)
}

pub(crate) fn verify_no_target_receipt(
    record: &serde_json::Value,
    repo_id: &str,
    sha: &str,
    projection: &str,
    current_generation: i64,
    expected_scope_uuid: Option<&str>,
) -> NoTargetReceiptVerdict {
    if record["repo_id"] != repo_id || record["git_sha"] != sha || !is_full_git_oid(sha) {
        return NoTargetReceiptVerdict::RepoOrShaMismatch;
    }
    if let Some(expected) = expected_scope_uuid {
        match record.get("scope_uuid").and_then(|value| value.as_str()) {
            Some(found) if found == expected => {}
            _ => return NoTargetReceiptVerdict::UnverifiedOutcome,
        }
    }
    if record["projection"] != projection {
        return NoTargetReceiptVerdict::ProjectionMismatch;
    }
    if !git_no_target_outcome_is_verified(record) {
        return NoTargetReceiptVerdict::UnverifiedOutcome;
    }
    if !receipt_generation_accepted(record, current_generation) {
        return NoTargetReceiptVerdict::StaleGeneration;
    }
    NoTargetReceiptVerdict::Accepted
}

/// Validate an SVN no-target receipt with the same scoping the admission writer binds.
pub(crate) fn verify_svn_no_target_receipt(
    record: &serde_json::Value,
    repo_id: &str,
    svn_rev: i64,
    projection: &str,
    current_generation: i64,
    expected_scope_uuid: Option<&str>,
) -> NoTargetReceiptVerdict {
    if record["repo_id"] != repo_id
        || record["svn_revision"].as_i64() != Some(svn_rev)
        || svn_rev <= 0
    {
        return NoTargetReceiptVerdict::RepoOrShaMismatch;
    }
    if let Some(expected) = expected_scope_uuid {
        match record.get("scope_uuid").and_then(|value| value.as_str()) {
            Some(found) if found == expected => {}
            _ => return NoTargetReceiptVerdict::UnverifiedOutcome,
        }
    }
    if record["projection"] != projection {
        return NoTargetReceiptVerdict::ProjectionMismatch;
    }
    if !svn_no_target_outcome_is_verified(record) {
        return NoTargetReceiptVerdict::UnverifiedOutcome;
    }
    if !receipt_generation_accepted(record, current_generation) {
        return NoTargetReceiptVerdict::StaleGeneration;
    }
    NoTargetReceiptVerdict::Accepted
}

pub(crate) fn git_no_target_outcome_is_verified(record: &serde_json::Value) -> bool {
    match (record["version"].as_u64(), record["outcome"].as_str()) {
        (Some(1), Some("empty_commit" | "filtered")) => true,
        (Some(3), Some("no_svn_delta")) => {
            let target = &record["target"];
            target["svn_revision"].as_i64().is_some_and(|rev| rev > 0)
                && target["svn_uuid"].as_str().is_some_and(|v| !v.is_empty())
                && target["svn_url"].as_str().is_some_and(|v| !v.is_empty())
                && target["semantic_projection"] == "regular_file_bytes_no_properties_v1"
                && target["paths"].as_object().is_some_and(|paths| {
                    !paths.is_empty()
                        && paths.values().all(|entry| {
                            entry.is_null()
                                || (entry["sha256"].as_str().is_some_and(is_full_git_oid)
                                    && ((entry["git_mode"] == 33188
                                        && entry["svn_executable"] == false)
                                        || (entry["git_mode"] == 33261
                                            && entry["svn_executable"] == true)
                                        || (entry["git_mode"] == 40960
                                            && entry["svn_special"] == true)))
                        })
                })
        }
        _ => false,
    }
}

fn svn_no_target_outcome_is_verified(record: &serde_json::Value) -> bool {
    matches!(
        (record["version"].as_u64(), record["outcome"].as_str()),
        (Some(1), Some("no_git_content"))
    )
}

/// Classify an incoming SVN revision for team mode.
pub fn classify_incoming_svn_revision(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
    message: &str,
) -> Result<EchoDisposition, DatabaseError> {
    let has_marker = message.contains(SYNC_MARKER);
    if ctx.db.has_repo_emitted_svn_revision(ctx.repo_id, svn_rev)? {
        debug!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "skipping echo SVN revision (repo-scoped git_to_svn receipt)"
        );
        return Ok(EchoDisposition::SkipEcho);
    }
    if verified_svn_no_target_receipt(ctx, svn_rev)? {
        debug!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "skipping handled SVN revision (repo-scoped no-target receipt)"
        );
        return Ok(EchoDisposition::SkipEcho);
    }
    if running_journal_claims_pending_svn_echo(ctx, svn_rev)? {
        warn!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "SVN revision matches a Running git-to-SVN journal without receipt; deferring"
        );
        return Ok(EchoDisposition::DeferPendingJournal);
    }
    if has_marker {
        warn!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "SVN revision carries [reposync] marker without repo-scoped receipt; treating as genuine"
        );
        Ok(EchoDisposition::ApplyGenuineWithMarkerHint)
    } else {
        Ok(EchoDisposition::ApplyGenuine)
    }
}

/// Classify an incoming SVN revision for personal mode (scope key + legacy reads).
pub fn classify_incoming_svn_revision_personal(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
    message: &str,
) -> Result<EchoDisposition, DatabaseError> {
    let has_marker = message.contains(SYNC_MARKER);
    if ctx.db.has_personal_emitted_svn_revision(svn_rev)? {
        debug!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "skipping echo SVN revision (personal-scoped git_to_svn receipt)"
        );
        return Ok(EchoDisposition::SkipEcho);
    }
    if verified_svn_no_target_receipt_personal(ctx, svn_rev)? {
        debug!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "skipping handled SVN revision (personal-scoped no-target receipt)"
        );
        return Ok(EchoDisposition::SkipEcho);
    }
    if running_journal_claims_pending_svn_echo_personal(ctx, svn_rev)? {
        warn!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "SVN revision matches a Running personal git-to-SVN journal without receipt; deferring"
        );
        return Ok(EchoDisposition::DeferPendingJournal);
    }
    if has_marker {
        warn!(
            repo_id = ctx.repo_id,
            rev = svn_rev,
            "SVN revision carries [reposync] marker without personal-scoped receipt; treating as genuine"
        );
        Ok(EchoDisposition::ApplyGenuineWithMarkerHint)
    } else {
        Ok(EchoDisposition::ApplyGenuine)
    }
}

/// Classify an incoming Git commit for personal mode (scope key + legacy reads).
pub fn classify_incoming_git_commit_personal(
    ctx: &TeamEchoContext<'_>,
    git_sha: &str,
    message: &str,
) -> Result<Result<EchoDisposition, SyncError>, DatabaseError> {
    let has_marker = message.contains(SYNC_MARKER);
    if ctx.db.has_personal_emitted_git_commit(git_sha)? {
        debug!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "skipping echo Git commit (personal-scoped svn_to_git receipt)"
        );
        return Ok(Ok(EchoDisposition::SkipEcho));
    }
    if verified_git_no_target_receipt_personal(ctx, git_sha)? {
        debug!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "skipping handled Git commit (personal-scoped no-target receipt)"
        );
        return Ok(Ok(EchoDisposition::SkipEcho));
    }
    if running_journal_claims_pending_git_echo_personal(ctx, git_sha)? {
        warn!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "Git commit matches a Running personal svn-to-Git journal without receipt; deferring"
        );
        return Ok(Ok(EchoDisposition::DeferPendingJournal));
    }
    if has_marker {
        warn!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "Git commit carries [reposync] marker without personal-scoped receipt; treating as genuine"
        );
        Ok(Ok(EchoDisposition::ApplyGenuineWithMarkerHint))
    } else {
        Ok(Ok(EchoDisposition::ApplyGenuine))
    }
}

/// Classify an incoming Git commit for team mode.
pub fn classify_incoming_git_commit(
    ctx: &TeamEchoContext<'_>,
    git_sha: &str,
    message: &str,
) -> Result<Result<EchoDisposition, SyncError>, DatabaseError> {
    let has_marker = message.contains(SYNC_MARKER);
    if ctx.db.has_repo_emitted_git_commit(ctx.repo_id, git_sha)? {
        debug!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "skipping echo Git commit (repo-scoped svn_to_git receipt)"
        );
        return Ok(Ok(EchoDisposition::SkipEcho));
    }
    if has_repo_applied_git_to_svn_commit(ctx, git_sha)? {
        debug!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "skipping already-applied Git commit (repo-scoped git_to_svn receipt)"
        );
        return Ok(Ok(EchoDisposition::SkipEcho));
    }
    if verified_git_no_target_receipt(ctx, git_sha)? {
        debug!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "skipping handled Git commit (repo-scoped no-target receipt)"
        );
        return Ok(Ok(EchoDisposition::SkipEcho));
    }
    if running_journal_claims_pending_git_echo(ctx, git_sha)? {
        warn!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "Git commit matches a Running svn-to-Git journal without receipt; deferring"
        );
        return Ok(Ok(EchoDisposition::DeferPendingJournal));
    }
    if has_marker {
        warn!(
            repo_id = ctx.repo_id,
            sha = %git_sha,
            "Git commit carries [reposync] marker without repo-scoped receipt; treating as genuine"
        );
        Ok(Ok(EchoDisposition::ApplyGenuineWithMarkerHint))
    } else {
        Ok(Ok(EchoDisposition::ApplyGenuine))
    }
}

fn managed_receipt_scope(db: &Database, repo_id: &str) -> Result<String, DatabaseError> {
    crate::db::repo_scope_identity::repository_scope_uuid(&db.conn(), repo_id)
}

fn verified_svn_no_target_receipt(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
) -> Result<bool, DatabaseError> {
    let Some(record) = read_svn_no_target_receipt(ctx.db, ctx.repo_id, svn_rev)? else {
        return Ok(false);
    };
    let generation = repo_echo_generation(ctx.db, ctx.repo_id)?;
    let scope = managed_receipt_scope(ctx.db, ctx.repo_id)?;
    Ok(verify_svn_no_target_receipt(
        &record,
        ctx.repo_id,
        svn_rev,
        ctx.no_target_projection,
        generation,
        Some(&scope),
    ) == NoTargetReceiptVerdict::Accepted)
}

fn has_repo_applied_git_to_svn_commit(
    ctx: &TeamEchoContext<'_>,
    git_sha: &str,
) -> Result<bool, DatabaseError> {
    let conn = ctx.db.conn();
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_records
            WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'git_to_svn' AND status = 'applied'
        )",
        params![ctx.repo_id, git_sha],
        |row| row.get(0),
    )?;
    Ok(exists)
}

fn verified_git_no_target_receipt(
    ctx: &TeamEchoContext<'_>,
    sha: &str,
) -> Result<bool, DatabaseError> {
    crate::echo_receipt_scope::quarantine_corrupt_scoped_git_no_target_if_legacy_recovered(
        ctx.db,
        ctx.repo_id,
        sha,
    )?;
    let Some(record) = read_git_no_target_receipt(ctx.db, ctx.repo_id, sha)? else {
        return Ok(false);
    };
    let generation = repo_echo_generation(ctx.db, ctx.repo_id)?;
    let scope = managed_receipt_scope(ctx.db, ctx.repo_id)?;
    Ok(verify_no_target_receipt(
        &record,
        ctx.repo_id,
        sha,
        ctx.no_target_projection,
        generation,
        Some(&scope),
    ) == NoTargetReceiptVerdict::Accepted)
}

fn running_journal_claims_pending_git_echo(
    ctx: &TeamEchoContext<'_>,
    git_sha: &str,
) -> Result<bool, DatabaseError> {
    let Some(op) = ctx.db.active_git_push_operation(ctx.repo_id)? else {
        return Ok(false);
    };
    if !unfinalized_journal_blocks_echo(&op.state, op.resume_authorized) {
        return Ok(false);
    }
    Ok(op.intended_local_git_sha == git_sha)
}

fn running_journal_claims_pending_git_echo_personal(
    ctx: &TeamEchoContext<'_>,
    git_sha: &str,
) -> Result<bool, DatabaseError> {
    let Some(op) = ctx.db.active_personal_git_push_operation()? else {
        return Ok(false);
    };
    if !unfinalized_journal_blocks_echo(&op.state, op.resume_authorized) {
        return Ok(false);
    }
    Ok(op.intended_local_git_sha == git_sha)
}

fn running_journal_claims_pending_svn_echo(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
) -> Result<bool, DatabaseError> {
    let Some(op) = ctx.db.active_svn_commit_operation(ctx.repo_id)? else {
        return Ok(false);
    };
    if !unfinalized_journal_blocks_echo_svn(&op.state, op.resume_authorized) {
        return Ok(false);
    }
    Ok(op.pre_write_svn_rev + 1 == svn_rev)
}

fn running_journal_claims_pending_svn_echo_personal(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
) -> Result<bool, DatabaseError> {
    let Some(op) = ctx.db.active_personal_svn_commit_operation()? else {
        return Ok(false);
    };
    if !unfinalized_journal_blocks_echo_svn(&op.state, op.resume_authorized) {
        return Ok(false);
    }
    Ok(op.pre_write_svn_rev + 1 == svn_rev)
}

fn verified_svn_no_target_receipt_personal(
    ctx: &TeamEchoContext<'_>,
    svn_rev: i64,
) -> Result<bool, DatabaseError> {
    for repo_id in ctx.db.personal_repo_ids_for_read()? {
        let Some(record) = read_svn_no_target_receipt(ctx.db, repo_id, svn_rev)? else {
            continue;
        };
        let generation = repo_echo_generation(ctx.db, repo_id)?;
        let scope = managed_receipt_scope(ctx.db, repo_id)?;
        if verify_svn_no_target_receipt(
            &record,
            repo_id,
            svn_rev,
            ctx.no_target_projection,
            generation,
            Some(&scope),
        ) == NoTargetReceiptVerdict::Accepted
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verified_git_no_target_receipt_personal(
    ctx: &TeamEchoContext<'_>,
    sha: &str,
) -> Result<bool, DatabaseError> {
    for repo_id in ctx.db.personal_repo_ids_for_read()? {
        let Some(record) = read_git_no_target_receipt(ctx.db, repo_id, sha)? else {
            continue;
        };
        let generation = repo_echo_generation(ctx.db, repo_id)?;
        let scope = managed_receipt_scope(ctx.db, repo_id)?;
        if verify_no_target_receipt(
            &record,
            repo_id,
            sha,
            ctx.no_target_projection,
            generation,
            Some(&scope),
        ) == NoTargetReceiptVerdict::Accepted
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unfinalized_journal_blocks_echo(state: &GitPushOperationState, resume_authorized: bool) -> bool {
    match state {
        GitPushOperationState::Running => true,
        GitPushOperationState::ReconciliationRequired => !resume_authorized,
        _ => false,
    }
}

fn unfinalized_journal_blocks_echo_svn(
    state: &SvnCommitOperationState,
    resume_authorized: bool,
) -> bool {
    match state {
        SvnCommitOperationState::Running => true,
        SvnCommitOperationState::ReconciliationRequired => !resume_authorized,
        _ => false,
    }
}

/// Legacy personal-mode echo detection: marker text only.
pub fn personal_mode_marker_echo(message: &str) -> bool {
    message.contains(SYNC_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::git_push_operations::{git_push_target_fingerprint, GitPushIntent};
    use crate::db::personal_scope::{LEGACY_PERSONAL_REPO_ID, PERSONAL_SCOPE_KEY};
    use crate::db::svn_commit_operations::{svn_commit_target_fingerprint, SvnCommitIntent};
    use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};

    fn ensure_test_repo(db: &Database, repo_id: &str) {
        if db.get_repository(repo_id).unwrap().is_some() {
            return;
        }
        let scope = crate::db::repo_scope_identity::new_scope_uuid();
        db.conn()
            .execute(
                "INSERT INTO repositories (id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_at, updated_at, last_svn_rev, last_git_sha, sync_status, total_syncs, total_errors, consecutive_errors, scope_uuid)
                 VALUES (?1, ?1, 'file:///x', '', '', 'local', '', '', 'main', 'team', 5, 0, 0, 1, 't', 't', 0, '', 'idle', 0, 0, 0, ?2)",
                rusqlite::params![repo_id, scope],
            )
            .unwrap();
    }

    fn setup_db() -> Database {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        ensure_test_repo(&db, "repo-a");
        ensure_test_repo(&db, "repo-b");
        db
    }

    fn insert_git_to_svn_record(db: &Database, repo_id: &str, svn_rev: i64, git_sha: &str) {
        let now = chrono::Utc::now();
        db.insert_sync_record(&SyncRecord {
            id: uuid::Uuid::new_v4().to_string(),
            repo_id: Some(repo_id.to_string()),
            svn_revision: Some(svn_rev),
            git_hash: Some(git_sha.to_string()),
            direction: SyncDirection::GitToSvn,
            author: "test".into(),
            message: "echo".into(),
            timestamp: now,
            synced_at: now,
            status: SyncRecordStatus::Applied,
        })
        .unwrap();
    }

    fn insert_svn_to_git_record(db: &Database, repo_id: &str, svn_rev: i64, git_sha: &str) {
        let now = chrono::Utc::now();
        db.insert_sync_record(&SyncRecord {
            id: uuid::Uuid::new_v4().to_string(),
            repo_id: Some(repo_id.to_string()),
            svn_revision: Some(svn_rev),
            git_hash: Some(git_sha.to_string()),
            direction: SyncDirection::SvnToGit,
            author: "test".into(),
            message: "echo".into(),
            timestamp: now,
            synced_at: now,
            status: SyncRecordStatus::Applied,
        })
        .unwrap();
    }

    fn ctx<'a>(db: &'a Database, repo_id: &'a str) -> TeamEchoContext<'a> {
        TeamEchoContext {
            db,
            repo_id,
            no_target_projection: "{}",
        }
    }

    fn write_git_no_target_receipt(db: &Database, repo_id: &str, git_sha: &str, receipt: &str) {
        use crate::db::repo_scope_identity::{attach_scope_uuid_to_receipt, repository_scope_uuid};
        use crate::echo_receipt_scope::{
            attach_generation_to_receipt, handled_git_no_target_state_key, repo_echo_generation_tx,
        };
        let scoped = {
            let conn = db.conn();
            let scope = repository_scope_uuid(&conn, repo_id).ok();
            let generation = scope
                .as_ref()
                .map(|_| repo_echo_generation_tx(&conn, repo_id).unwrap());
            (scope, generation)
        };
        if let (Some(scope), Some(generation)) = scoped {
            if let Ok(mut record) = serde_json::from_str::<serde_json::Value>(receipt) {
                attach_scope_uuid_to_receipt(&mut record, &scope);
                attach_generation_to_receipt(&mut record, generation);
                let key = handled_git_no_target_state_key(&scope, generation, git_sha);
                db.set_state(&key, &record.to_string()).unwrap();
                return;
            }
            let key = handled_git_no_target_state_key(&scope, generation, git_sha);
            db.set_state(&key, receipt).unwrap();
            return;
        }
        let key = format!("handled_git_no_target_{}_{}", repo_id, git_sha);
        db.set_state(&key, receipt).unwrap();
    }

    fn write_svn_no_target_receipt(db: &Database, repo_id: &str, svn_rev: i64, receipt: &str) {
        use crate::db::repo_scope_identity::{attach_scope_uuid_to_receipt, repository_scope_uuid};
        use crate::echo_receipt_scope::{
            attach_generation_to_receipt, handled_svn_no_target_state_key, repo_echo_generation_tx,
        };
        let scoped = {
            let conn = db.conn();
            let scope = repository_scope_uuid(&conn, repo_id).ok();
            let generation = scope
                .as_ref()
                .map(|_| repo_echo_generation_tx(&conn, repo_id).unwrap());
            (scope, generation)
        };
        if let (Some(scope), Some(generation)) = scoped {
            if let Ok(mut record) = serde_json::from_str::<serde_json::Value>(receipt) {
                attach_scope_uuid_to_receipt(&mut record, &scope);
                attach_generation_to_receipt(&mut record, generation);
                let key = handled_svn_no_target_state_key(&scope, generation, svn_rev);
                db.set_state(&key, &record.to_string()).unwrap();
                return;
            }
            let key = handled_svn_no_target_state_key(&scope, generation, svn_rev);
            db.set_state(&key, receipt).unwrap();
            return;
        }
        let key = format!("handled_svn_no_target_{}_{}", repo_id, svn_rev);
        db.set_state(&key, receipt).unwrap();
    }

    #[test]
    fn same_svn_rev_across_repos_only_skips_receipt_backed_repo() {
        let db = setup_db();
        let shared_rev = 42_i64;
        let git_sha = "c".repeat(40);
        insert_git_to_svn_record(&db, "repo-a", shared_rev, &git_sha);

        let marker = format!("Imported\n\n{SYNC_MARKER} synced from Git abcdef01");
        let disposition_a =
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), shared_rev, &marker).unwrap();
        let disposition_b =
            classify_incoming_svn_revision(&ctx(&db, "repo-b"), shared_rev, &marker).unwrap();

        assert_eq!(disposition_a, EchoDisposition::SkipEcho);
        assert_eq!(disposition_b, EchoDisposition::ApplyGenuineWithMarkerHint);
    }

    #[test]
    fn forged_git_marker_without_receipt_is_genuine() {
        let db = setup_db();
        let git_sha = "d".repeat(40);
        let marker = format!("Real work\n\n{SYNC_MARKER} synced from SVN r9");
        let disposition = classify_incoming_git_commit(&ctx(&db, "repo-a"), &git_sha, &marker)
            .unwrap()
            .unwrap();
        assert_eq!(disposition, EchoDisposition::ApplyGenuineWithMarkerHint);
    }

    #[test]
    fn true_git_echo_skipped_without_marker() {
        let db = setup_db();
        let git_sha = "e".repeat(40);
        insert_svn_to_git_record(&db, "repo-a", 9, &git_sha);
        let disposition = classify_incoming_git_commit(
            &ctx(&db, "repo-a"),
            &git_sha,
            "edited message with no marker",
        )
        .unwrap()
        .unwrap();
        assert_eq!(disposition, EchoDisposition::SkipEcho);
    }

    #[test]
    fn applied_git_to_svn_receipt_suppresses_without_no_target_receipt() {
        let db = setup_db();
        let git_sha = "9".repeat(40);
        insert_git_to_svn_record(&db, "repo-a", 11, &git_sha);
        let disposition =
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &git_sha, "already published to SVN")
                .unwrap()
                .unwrap();
        assert_eq!(disposition, EchoDisposition::SkipEcho);
    }

    #[test]
    fn personal_mode_marker_echo_unchanged() {
        assert!(personal_mode_marker_echo("x [reposync] y"));
        assert!(!personal_mode_marker_echo("plain commit"));
    }

    #[test]
    fn verified_no_target_receipt_requires_admission_scope() {
        let db = setup_db();
        let sha = "f".repeat(40);
        let projection = "{}";
        let valid = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
        });
        write_git_no_target_receipt(&db, "repo-a", &sha, &valid.to_string());
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::SkipEcho
        );

        let other_repo = serde_json::json!({
            "version": 1,
            "repo_id": "repo-b",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
        });
        write_git_no_target_receipt(&db, "repo-b", &sha, &other_repo.to_string());
        let scope_a =
            crate::db::repo_scope_identity::repository_scope_uuid(&db.conn(), "repo-a").unwrap();
        let generation = crate::echo_receipt_scope::repo_echo_generation(&db, "repo-a").unwrap();
        db.conn()
            .execute(
                "DELETE FROM kv_state WHERE key = ?1",
                [crate::echo_receipt_scope::handled_git_no_target_state_key(
                    &scope_a, generation, &sha,
                )],
            )
            .unwrap();
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-b"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::SkipEcho
        );

        let forged_sha = "0".repeat(40);
        let wrong_sha = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "git_sha": "1".repeat(40),
            "outcome": "filtered",
            "projection": projection,
        });
        write_git_no_target_receipt(&db, "repo-a", &forged_sha, &wrong_sha.to_string());
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &forged_sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );

        let weak_v3_sha = "2".repeat(40);
        let weak_v3 = serde_json::json!({
            "version": 3,
            "repo_id": "repo-a",
            "git_sha": weak_v3_sha,
            "outcome": "no_svn_delta",
            "projection": projection,
        });
        write_git_no_target_receipt(&db, "repo-a", &weak_v3_sha, &weak_v3.to_string());
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &weak_v3_sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn malformed_no_target_receipt_does_not_suppress() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let sha = "1".repeat(40);
        write_git_no_target_receipt(&db, "repo-a", &sha, "{not-json");
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn running_git_push_journal_defers_marker_without_receipt() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let fingerprint = git_push_target_fingerprint("pair", "origin", "main");
        db.begin_svn_to_git_push(GitPushIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: git_sha,
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        })
        .unwrap();
        let marker = format!("synced\n\n{SYNC_MARKER} synced from SVN r3");
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "pair"), git_sha, &marker)
                .unwrap()
                .unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn running_git_push_journal_defers_matching_sha_without_marker() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let fingerprint = git_push_target_fingerprint("pair", "origin", "main");
        db.begin_svn_to_git_push(GitPushIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: git_sha,
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        })
        .unwrap();
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "pair"), git_sha, "edited away marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn running_git_push_journal_with_different_sha_applies_as_genuine() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','idle',0,0)",
                [],
            )
            .unwrap();
        let journal_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let other_sha = "ffffffffffffffffffffffffffffffffffffffff";
        let fingerprint = git_push_target_fingerprint("pair", "origin", "main");
        db.begin_svn_to_git_push(GitPushIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: journal_sha,
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        })
        .unwrap();
        let marker = format!("user work\n\n{SYNC_MARKER} synced from SVN r3");
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "pair"), other_sha, &marker)
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuineWithMarkerHint
        );
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "pair"), other_sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn verified_svn_no_target_receipt_requires_admission_scope() {
        let db = setup_db();
        let svn_rev = 9_i64;
        let projection = "{}";
        let valid = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        write_svn_no_target_receipt(&db, "repo-a", svn_rev, &valid.to_string());
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::SkipEcho
        );

        let other_repo = serde_json::json!({
            "version": 1,
            "repo_id": "repo-b",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        write_svn_no_target_receipt(&db, "repo-b", svn_rev, &other_repo.to_string());
        let scope_a =
            crate::db::repo_scope_identity::repository_scope_uuid(&db.conn(), "repo-a").unwrap();
        let generation = crate::echo_receipt_scope::repo_echo_generation(&db, "repo-a").unwrap();
        db.conn()
            .execute(
                "DELETE FROM kv_state WHERE key = ?1",
                [crate::echo_receipt_scope::handled_svn_no_target_state_key(
                    &scope_a, generation, svn_rev,
                )],
            )
            .unwrap();
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-b"), svn_rev, "no marker").unwrap(),
            EchoDisposition::SkipEcho
        );

        let forged_rev = 10_i64;
        let wrong_rev = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": 11,
            "outcome": "no_git_content",
            "projection": projection,
        });
        write_svn_no_target_receipt(&db, "repo-a", forged_rev, &wrong_rev.to_string());
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), forged_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );

        let weak_rev = 12_i64;
        let weak = serde_json::json!({
            "version": 3,
            "repo_id": "repo-a",
            "svn_revision": weak_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        write_svn_no_target_receipt(&db, "repo-a", weak_rev, &weak.to_string());
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), weak_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );

        let fieldless = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        assert_eq!(
            verify_svn_no_target_receipt(
                &fieldless,
                "repo-a",
                svn_rev,
                projection,
                1,
                Some(&scope_a)
            ),
            NoTargetReceiptVerdict::UnverifiedOutcome
        );
    }

    #[test]
    fn svn_receipt_scope_lookup_failure_does_not_suppress_genuine_work() {
        let db = setup_db();
        let svn_rev = 14_i64;
        let projection = "{}";
        let scope_a =
            crate::db::repo_scope_identity::repository_scope_uuid(&db.conn(), "repo-a").unwrap();
        let generation = crate::echo_receipt_scope::repo_echo_generation(&db, "repo-a").unwrap();
        let key = crate::echo_receipt_scope::handled_svn_no_target_state_key(
            &scope_a, generation, svn_rev,
        );
        let fieldless = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
            "generation": generation,
        });
        db.set_state(&key, &fieldless.to_string()).unwrap();
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine,
            "field-less managed receipts must not suppress genuine work"
        );

        let foreign = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
            "generation": generation,
            "scope_uuid": "00000000-0000-0000-0000-000000000000",
        });
        db.set_state(&key, &foreign.to_string()).unwrap();
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine,
            "foreign-scope receipts must not suppress genuine work"
        );

        db.conn()
            .execute(
                "ALTER TABLE repositories RENAME COLUMN scope_uuid TO scope_uuid_hidden",
                [],
            )
            .unwrap();
        let err = classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker");
        assert!(
            err.is_err(),
            "scope lookup failure must propagate, got {err:?}"
        );
    }

    #[test]
    fn git_receipt_scope_lookup_failure_does_not_suppress_genuine_work() {
        let db = setup_db();
        let sha = "e".repeat(40);
        let projection = "{}";
        let scope_a =
            crate::db::repo_scope_identity::repository_scope_uuid(&db.conn(), "repo-a").unwrap();
        let generation = crate::echo_receipt_scope::repo_echo_generation(&db, "repo-a").unwrap();
        let key =
            crate::echo_receipt_scope::handled_git_no_target_state_key(&scope_a, generation, &sha);
        let fieldless = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
            "generation": generation,
        });
        db.set_state(&key, &fieldless.to_string()).unwrap();
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );

        let foreign = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
            "generation": generation,
            "scope_uuid": "00000000-0000-0000-0000-000000000000",
        });
        db.set_state(&key, &foreign.to_string()).unwrap();
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker")
                .unwrap()
                .unwrap(),
            EchoDisposition::ApplyGenuine
        );

        db.conn()
            .execute(
                "ALTER TABLE repositories RENAME COLUMN scope_uuid TO scope_uuid_hidden",
                [],
            )
            .unwrap();
        let err = classify_incoming_git_commit(&ctx(&db, "repo-a"), &sha, "no marker");
        assert!(
            err.is_err(),
            "git scope lookup failure must propagate, got {err:?}"
        );
    }

    #[test]
    fn malformed_svn_no_target_receipt_does_not_suppress() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let svn_rev = 13_i64;
        write_svn_no_target_receipt(&db, "repo-a", svn_rev, "{not-json");
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn running_svn_commit_journal_defers_matching_rev_without_marker() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint = svn_commit_target_fingerprint("pair", "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev: 4,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "feature",
        })
        .unwrap();
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 5, "edited away marker").unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn running_svn_commit_journal_defers_marker_without_receipt() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint = svn_commit_target_fingerprint("pair", "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev: 4,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "feature",
        })
        .unwrap();
        let marker = format!("synced\n\n{SYNC_MARKER} synced from Git {git_sha}");
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 5, &marker).unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn running_svn_commit_journal_with_different_rev_applies_as_genuine() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint = svn_commit_target_fingerprint("pair", "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev: 4,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "feature",
        })
        .unwrap();
        let marker = format!("synced\n\n{SYNC_MARKER} synced from Git {git_sha}");
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 6, &marker).unwrap(),
            EchoDisposition::ApplyGenuineWithMarkerHint
        );
    }

    #[test]
    fn svn_no_target_receipt_wrong_repo_id_under_local_key_does_not_suppress() {
        let db = setup_db();
        let svn_rev = 20_i64;
        let projection = "{}";
        let wrong_repo = serde_json::json!({
            "version": 1,
            "repo_id": "repo-b",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        write_svn_no_target_receipt(&db, "repo-a", svn_rev, &wrong_repo.to_string());
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn svn_no_target_receipt_projection_mismatch_does_not_suppress() {
        let db = setup_db();
        let svn_rev = 21_i64;
        let mismatched = serde_json::json!({
            "version": 1,
            "repo_id": "repo-a",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": "other-projection",
        });
        write_svn_no_target_receipt(&db, "repo-a", svn_rev, &mismatched.to_string());
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "repo-a"), svn_rev, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }

    #[test]
    fn reconciliation_required_svn_commit_journal_defers_matching_rev_without_receipt() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint = svn_commit_target_fingerprint("pair", "uuid", "/repo", "/repo", "{}");
        let op = db
            .begin_git_to_svn_commit(SvnCommitIntent {
                repo_id: "pair",
                initiator_id: "worker",
                request_id: "req-1",
                target_fingerprint: &fingerprint,
                source_git_sha: git_sha,
                source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
                target_svn_uuid: "uuid",
                target_svn_path: "/repo",
                target_svn_root_url: "/repo",
                target_svn_branch_path: "",
                pre_write_svn_rev: 4,
                pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
                projection: "{}",
                intended_changed_paths: vec![],
                intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                author: "dev",
                source_message: "feature",
            })
            .unwrap();
        db.hold_git_to_svn_reconciliation("pair", &op.id, "lost reply")
            .unwrap();
        let marker = format!("synced\n\n{SYNC_MARKER} synced from Git {git_sha}");
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 5, &marker).unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn reconciliation_required_git_push_journal_defers_matching_sha_without_receipt() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let fingerprint = git_push_target_fingerprint("pair", "origin", "main");
        let op = db
            .begin_svn_to_git_push(GitPushIntent {
                repo_id: "pair",
                initiator_id: "worker",
                request_id: "req-1",
                target_fingerprint: &fingerprint,
                source_svn_rev: 3,
                source_svn_author: "dev",
                source_svn_message: "add feature",
                pre_push_git_remote: "origin",
                pre_push_git_branch: "main",
                pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
                intended_local_git_sha: git_sha,
                intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            })
            .unwrap();
        db.hold_svn_to_git_reconciliation("pair", &op.id, "lost reply")
            .unwrap();
        let marker = format!("synced\n\n{SYNC_MARKER} synced from SVN r3");
        assert_eq!(
            classify_incoming_git_commit(&ctx(&db, "pair"), git_sha, &marker)
                .unwrap()
                .unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn legacy_unfinalized_personal_journal_holds_when_managed_personal_repo_exists() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('personal','Managed','file:///x','','','local','','r','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint =
            svn_commit_target_fingerprint(LEGACY_PERSONAL_REPO_ID, "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: LEGACY_PERSONAL_REPO_ID,
            initiator_id: "worker",
            request_id: "legacy-hold",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev: 4,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "pre-upgrade journal",
        })
        .unwrap();
        assert_eq!(
            classify_incoming_svn_revision_personal(&ctx(&db, PERSONAL_SCOPE_KEY), 5, "no marker",)
                .unwrap(),
            EchoDisposition::DeferPendingJournal
        );
    }

    #[test]
    fn running_svn_commit_journal_without_marker_defers_only_matching_rev() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES ('pair','p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','idle',0,0)",
                [],
            )
            .unwrap();
        let git_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let fingerprint = svn_commit_target_fingerprint("pair", "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "pair",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev: 4,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "feature",
        })
        .unwrap();
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 5, "edited away marker").unwrap(),
            EchoDisposition::DeferPendingJournal
        );
        assert_eq!(
            classify_incoming_svn_revision(&ctx(&db, "pair"), 6, "no marker").unwrap(),
            EchoDisposition::ApplyGenuine
        );
    }
}
