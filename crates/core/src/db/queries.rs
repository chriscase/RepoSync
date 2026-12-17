//! Typed query helpers for every table in the RepoSync database.

use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};
use tracing::{debug, info};
use uuid::Uuid;

use super::Database;
use crate::errors::DatabaseError;
use crate::models;

/// Archived pairs retain their final cursors and diagnostics indefinitely.
fn require_mutable_pair(conn: &rusqlite::Connection, repo_id: &str) -> Result<(), DatabaseError> {
    if super::managed_remove::archived_pair(conn, repo_id)? {
        return Err(DatabaseError::Other(
            "archived branch pair is immutable".into(),
        ));
    }
    Ok(())
}

fn archived_repository_ids(conn: &rusqlite::Connection) -> Result<Vec<String>, DatabaseError> {
    let mut statement = conn.prepare("SELECT id FROM repositories")?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut archived = Vec::new();
    for id in ids {
        if super::managed_remove::archived_pair(conn, &id)? {
            archived.push(id);
        }
    }
    Ok(archived)
}

/// Explicit acknowledgement scope; absence never means “all”.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ErrorScope {
    All {},
    Repository { repo_id: String },
}

impl ErrorScope {
    fn repo_id(&self) -> Option<&str> {
        match self {
            Self::All {} => None,
            Self::Repository { repo_id } => Some(repo_id),
        }
    }
}

/// Finite observation boundary, with IDs encoded as strings for JavaScript safety.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorObservation {
    pub through_id: String,
    pub observed_at: String,
}

#[derive(Debug)]
pub struct ErrorSnapshot {
    pub count: i64,
    pub last_error_at: Option<String>,
    pub observation: ErrorObservation,
}

#[derive(Debug, thiserror::Error)]
pub enum ErrorAcknowledgementError {
    #[error("invalid error observation")]
    InvalidObservation,
    #[error("repository not found")]
    UnknownRepository,
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

// Only versioned, well-formed success events dismiss failures. Unknown or malformed
// metadata leaves the original failure visible. Original rows are never changed.
const UNACKNOWLEDGED_ERROR: &str = r#"
    e.success = 0 AND NOT EXISTS (
        SELECT 1 FROM audit_log a,
        json_each(CASE WHEN json_valid(a.details) THEN CASE WHEN json_type(a.details) = 'object' THEN json_array(json(a.details)) ELSE '[]' END ELSE '[]' END) j
        WHERE a.action = 'errors_acknowledged' AND a.success = 1 AND a.id > e.id
          AND a.author IS NOT NULL AND length(a.author) > 0
          AND json_extract(j.value, '$.schema') = 'reposync.error-ack.v1'
          AND typeof(json_extract(j.value, '$.through_id')) = 'integer'
          AND json_extract(j.value, '$.through_id') >= 0
          AND json_extract(j.value, '$.through_id') < a.id
          AND json_type(j.value, '$.observed_at') = 'text'
          AND typeof(json_extract(j.value, '$.acknowledged')) = 'integer'
          AND json_extract(j.value, '$.acknowledged') > 0
          AND json_extract(j.value, '$.through_id') >= e.id
          AND julianday(e.created_at) > julianday(json_extract(j.value, '$.observed_at'), '-1 day')
          AND julianday(e.created_at) <= julianday(json_extract(j.value, '$.observed_at'))
          AND julianday(a.created_at) >= julianday(json_extract(j.value, '$.observed_at'))
          AND ((json_extract(j.value, '$.scope') = 'all' AND a.repo_id IS NULL)
            OR (json_extract(j.value, '$.scope') = 'repository' AND a.repo_id = e.repo_id))
    )"#;

// ---------------------------------------------------------------------------
// Domain structs returned by queries
// ---------------------------------------------------------------------------

/// A row from the `commit_map` table.
#[derive(Debug, Clone)]
pub struct CommitMapEntry {
    pub id: i64,
    pub svn_rev: i64,
    pub git_sha: String,
    pub direction: String,
    pub synced_at: String,
    pub svn_author: String,
    pub git_author: String,
    pub repo_id: Option<String>,
}

/// A row from the `sync_state` table.
#[derive(Debug, Clone)]
pub struct SyncStateEntry {
    pub id: i64,
    pub state: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub details: Option<String>,
}

/// A row from the `conflicts` table.
#[derive(Debug, Clone)]
pub struct ConflictEntry {
    pub id: String,
    pub file_path: String,
    pub conflict_type: String,
    pub svn_content: Option<String>,
    pub git_content: Option<String>,
    pub base_content: Option<String>,
    pub svn_rev: Option<i64>,
    pub git_sha: Option<String>,
    pub status: String,
    pub resolution: Option<String>,
    pub resolved_by: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub repo_id: Option<String>,
}

/// A decision to record with [`Database::record_conflict_decision`].
#[derive(Debug, Clone, Copy)]
pub struct ConflictDecision<'a> {
    /// `resolved` or `deferred`.
    pub status: &'a str,
    pub resolution: &'a str,
    pub resolved_by: &'a str,
    /// The resolved text of a manual edit, stored exactly as given.
    pub content: Option<&'a str>,
    /// The version of the read the decision was made on; a different row is left alone.
    pub expected_version: Option<&'a str>,
    /// Also ask the sync engine to write the decision to the repositories, when it can.
    pub request_apply: bool,
}

/// What [`Database::record_conflict_decision`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictDecisionOutcome {
    /// The decision is stored. `apply_requested` says whether the engine was also asked
    /// to write it to the repositories.
    Recorded {
        apply_requested: bool,
    },
    NotFound,
    /// The conflict was already resolved or dismissed; nothing was changed.
    AlreadyDecided {
        status: String,
        resolution: Option<String>,
        resolved_by: Option<String>,
    },
    /// The row is not the version the decision was made against; nothing was changed.
    Changed,
}

/// A row from the `watermarks` table.
#[derive(Debug, Clone)]
pub struct WatermarkEntry {
    pub source: String,
    pub value: String,
    pub updated_at: String,
}

/// How a credential value was selected. Read failure is never `Absent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialOrigin {
    Absent,
    Explicit,
    Inherited,
    Global,
    Revoked,
    ReadFailure,
}

/// Outcome of walking the credential chain for a managed repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialChainState {
    pub value: Option<String>,
    pub explicitly_revoked: bool,
    pub origin: CredentialOrigin,
}

impl CredentialChainState {
    pub fn resolved(value: String) -> Self {
        Self {
            value: Some(value),
            explicitly_revoked: false,
            origin: CredentialOrigin::Explicit,
        }
    }

    pub fn inherited(value: String) -> Self {
        Self {
            value: Some(value),
            explicitly_revoked: false,
            origin: CredentialOrigin::Inherited,
        }
    }

    pub fn global(value: String) -> Self {
        Self {
            value: Some(value),
            explicitly_revoked: false,
            origin: CredentialOrigin::Global,
        }
    }

    pub fn not_found() -> Self {
        Self {
            value: None,
            explicitly_revoked: false,
            origin: CredentialOrigin::Absent,
        }
    }

    pub fn revoked() -> Self {
        Self {
            value: None,
            explicitly_revoked: true,
            origin: CredentialOrigin::Revoked,
        }
    }

    pub fn read_failure() -> Self {
        Self {
            value: None,
            explicitly_revoked: false,
            origin: CredentialOrigin::ReadFailure,
        }
    }

    pub fn is_read_failure(&self) -> bool {
        self.origin == CredentialOrigin::ReadFailure
    }

    /// True when a nonempty secret is selected. Revocation is never "set" via
    /// a broader key. Read failure is not absence.
    pub fn reports_as_set(&self) -> Result<bool, DatabaseError> {
        if self.is_read_failure() {
            return Err(DatabaseError::Other("credential chain read failed".into()));
        }
        Ok(!self.explicitly_revoked && self.value.as_deref().is_some_and(|v| !v.is_empty()))
    }
}

/// A row from the `audit_log` table.
#[derive(Debug, Clone)]
pub struct AuditLogEntry {
    pub id: i64,
    pub action: String,
    pub direction: Option<String>,
    pub svn_rev: Option<i64>,
    pub git_sha: Option<String>,
    pub author: Option<String>,
    pub details: Option<String>,
    pub created_at: String,
    pub success: bool,
    pub repo_id: Option<String>,
}

/// Values to persist for one audit event, including its repository scope.
pub struct AuditLogInput<'a> {
    pub action: &'a str,
    pub direction: Option<&'a str>,
    pub svn_rev: Option<i64>,
    pub git_sha: Option<&'a str>,
    pub author: Option<&'a str>,
    pub details: Option<&'a str>,
    pub success: bool,
    pub repo_id: Option<&'a str>,
}

// ---------------------------------------------------------------------------
// Query implementations
// ---------------------------------------------------------------------------

impl Database {
    // -- commit_map ---------------------------------------------------------

    /// Insert a new commit-map entry linking an SVN revision to a Git SHA.
    pub fn insert_commit_map(
        &self,
        svn_rev: i64,
        git_sha: &str,
        direction: &str,
        svn_author: &str,
        git_author: &str,
    ) -> Result<i64, DatabaseError> {
        self.insert_commit_map_with_repo(svn_rev, git_sha, direction, svn_author, git_author, None)
    }

    /// Insert a commit-map entry optionally scoped to a managed repository.
    pub fn insert_commit_map_with_repo(
        &self,
        svn_rev: i64,
        git_sha: &str,
        direction: &str,
        svn_author: &str,
        git_author: &str,
        repo_id: Option<&str>,
    ) -> Result<i64, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        tx.execute(
            "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![svn_rev, git_sha, direction, now, svn_author, git_author, repo_id],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(repo_id) = repo_id.filter(|id| !id.is_empty()) {
            if !git_sha.is_empty() {
                use super::lineage_checkpoints::{
                    git_source_key, svn_source_key, try_persist_directional_checkpoint_tx,
                    CheckpointDirection, MappingOutcome, MappingWrite,
                };
                let (dir, source_key, git_target, svn_target) = match direction {
                    "svn_to_git" => (
                        CheckpointDirection::SvnToGit,
                        svn_source_key(svn_rev),
                        Some(git_sha),
                        None,
                    ),
                    "git_to_svn" => (
                        CheckpointDirection::GitToSvn,
                        git_source_key(git_sha),
                        None,
                        Some(svn_rev),
                    ),
                    _ => {
                        tx.commit()?;
                        debug!(
                            id,
                            svn_rev, git_sha, direction, repo_id, "inserted commit_map entry"
                        );
                        return Ok(id);
                    }
                };
                try_persist_directional_checkpoint_tx(
                    &tx,
                    repo_id,
                    MappingWrite {
                        direction: dir,
                        source_key: &source_key,
                        outcome: MappingOutcome::AppliedAndVerified,
                        target_git_sha: git_target,
                        target_svn_rev: svn_target,
                        reason: None,
                        policy_snapshot: None,
                    },
                )?;
            }
        }
        tx.commit()?;
        debug!(
            id,
            svn_rev, git_sha, direction, repo_id, "inserted commit_map entry"
        );
        Ok(id)
    }

    /// Look up a Git SHA by SVN revision.
    pub fn get_git_sha_for_svn_rev(&self, svn_rev: i64) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT git_sha FROM commit_map WHERE svn_rev = ?1 LIMIT 1")?;
        let mut rows = stmt.query_map(params![svn_rev], |row| row.get(0))?;
        match rows.next() {
            Some(Ok(sha)) => Ok(Some(sha)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Look up an SVN revision by Git SHA.
    pub fn get_svn_rev_for_git_sha(&self, git_sha: &str) -> Result<Option<i64>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT svn_rev FROM commit_map WHERE git_sha = ?1 LIMIT 1")?;
        let mut rows = stmt.query_map(params![git_sha], |row| row.get(0))?;
        match rows.next() {
            Some(Ok(rev)) => Ok(Some(rev)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Return the most recent N commit-map entries ordered by synced_at desc.
    pub fn list_commit_map(&self, limit: u32) -> Result<Vec<CommitMapEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id
             FROM commit_map ORDER BY id DESC LIMIT ?1",
        )?;
        let entries = stmt
            .query_map(params![limit], |row| {
                Ok(CommitMapEntry {
                    id: row.get(0)?,
                    svn_rev: row.get(1)?,
                    git_sha: row.get(2)?,
                    direction: row.get(3)?,
                    synced_at: row.get(4)?,
                    svn_author: row.get(5)?,
                    git_author: row.get(6)?,
                    repo_id: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Check whether a given SVN revision has already been synced.
    pub fn is_svn_rev_synced(&self, svn_rev: i64) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM commit_map WHERE svn_rev = ?1)",
            params![svn_rev],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Check whether a given Git SHA has already been synced.
    pub fn is_git_sha_synced(&self, git_sha: &str) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM commit_map WHERE git_sha = ?1)",
            params![git_sha],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    // -- sync_state ---------------------------------------------------------

    /// Record the start of a new sync cycle.
    pub fn start_sync_state(
        &self,
        state: &str,
        details: Option<&str>,
    ) -> Result<i64, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO sync_state (state, started_at, details) VALUES (?1, ?2, ?3)",
            params![state, now, details],
        )?;
        let id = conn.last_insert_rowid();
        debug!(id, state, "started sync_state");
        Ok(id)
    }

    /// Mark a sync-state entry as completed.
    pub fn complete_sync_state(
        &self,
        id: i64,
        state: &str,
        details: Option<&str>,
    ) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sync_state SET state = ?1, completed_at = ?2, details = ?3 WHERE id = ?4",
            params![state, now, details, id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "sync_state".into(),
                id: id.to_string(),
            });
        }
        debug!(id, state, "completed sync_state");
        Ok(())
    }

    /// Get the latest sync-state entry.
    pub fn get_latest_sync_state(&self) -> Result<Option<SyncStateEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, state, started_at, completed_at, details
             FROM sync_state ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([], |row| {
            Ok(SyncStateEntry {
                id: row.get(0)?,
                state: row.get(1)?,
                started_at: row.get(2)?,
                completed_at: row.get(3)?,
                details: row.get(4)?,
            })
        })?;
        match rows.next() {
            Some(Ok(entry)) => Ok(Some(entry)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    // -- conflicts ----------------------------------------------------------

    /// Insert a new conflict record.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_conflict_entry(
        &self,
        file_path: &str,
        conflict_type: &str,
        svn_content: Option<&str>,
        git_content: Option<&str>,
        base_content: Option<&str>,
        svn_rev: Option<i64>,
        git_sha: Option<&str>,
    ) -> Result<String, DatabaseError> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        self.transaction(|conn| {
            super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None)?;
            conn.execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, svn_content, git_content,
             base_content, svn_rev, git_sha, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'detected', ?9)",
                params![
                    id,
                    file_path,
                    conflict_type,
                    svn_content,
                    git_content,
                    base_content,
                    svn_rev,
                    git_sha,
                    now
                ],
            )?;
            debug!(id = %id, file_path, conflict_type, "inserted conflict");
            Ok(id)
        })
    }

    /// Insert a conflict from a model struct.
    pub fn insert_conflict(&self, conflict: &models::Conflict) -> Result<String, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        self.transaction(|conn| {
            Self::require_conflict_scope_refresh_quiet(conn, conflict.repo_id.as_deref())?;
            conn.execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, svn_content, git_content,
             base_content, svn_rev, git_sha, status, created_at, repo_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    conflict.id,
                    conflict.file_path,
                    conflict.conflict_type,
                    conflict.svn_content,
                    conflict.git_content,
                    conflict.base_content,
                    conflict.svn_revision,
                    conflict.git_hash,
                    conflict.status,
                    now,
                    conflict.repo_id
                ],
            )?;
            debug!(id = %conflict.id, file_path = %conflict.file_path, "inserted conflict");
            Ok(conflict.id.clone())
        })
    }

    /// Conflict statuses that must block SVN/Git apply in team mode.
    ///
    /// Only `resolved` and `dismissed` rows allow apply; every other stored
    /// status (including `deferred`) keeps the repository held.
    /// Backfill NULL `conflicts.repo_id` when ownership is provable (see
    /// [`super::conflict_repo_attribution`]).
    pub fn attribute_null_conflict_repo_ids(&self) -> Result<usize, DatabaseError> {
        super::conflict_repo_attribution::attribute_null_conflict_repo_ids(&self.conn())
    }

    /// Legacy NULL `repo_id` rows that still block scoped engines.
    pub fn unattributed_null_conflict_ids_blocking_apply(
        &self,
    ) -> Result<Vec<String>, DatabaseError> {
        super::conflict_repo_attribution::unattributed_null_conflict_ids(&self.conn())
    }

    pub fn unattributed_null_conflict_rows_blocking_apply(
        &self,
    ) -> Result<Vec<(String, String)>, DatabaseError> {
        super::conflict_repo_attribution::unattributed_null_conflict_rows(&self.conn())
    }

    pub fn count_conflicts_blocking_apply_for_repo(
        &self,
        repo_id: &str,
    ) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM conflicts
             WHERE (repo_id = ?1 OR repo_id IS NULL)
               AND status NOT IN ('resolved', 'dismissed')",
            params![repo_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Count blocking conflict rows with no repository scope (legacy CLI cycles).
    pub fn count_conflicts_blocking_apply_unscoped(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM conflicts
             WHERE status NOT IN ('resolved', 'dismissed')",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// First persisted conflict row that blocks apply for `repo_id`, if any.
    ///
    /// Rows with `repo_id IS NULL` also block scoped engines so legacy rows cannot
    /// be bypassed by per-repo scheduling.
    pub fn first_conflict_blocking_apply_for_repo(
        &self,
        repo_id: &str,
    ) -> Result<Option<(String, String)>, DatabaseError> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT id, file_path FROM conflicts
                 WHERE (repo_id = ?1 OR repo_id IS NULL)
                   AND status NOT IN ('resolved', 'dismissed')
                 ORDER BY created_at ASC LIMIT 1",
                params![repo_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// First blocking conflict row when no repository id is set on the engine.
    pub fn first_conflict_blocking_apply_unscoped(
        &self,
    ) -> Result<Option<(String, String)>, DatabaseError> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT id, file_path FROM conflicts
                 WHERE status NOT IN ('resolved', 'dismissed')
                 ORDER BY created_at ASC LIMIT 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Insert or refresh an unresolved detected conflict for idempotent cycles.
    ///
    /// When the same repository already has a non-resolved row for `file_path`,
    /// update its fields and keep the existing id instead of inserting a duplicate.
    /// In-progress statuses (`queued`, `resolving`, `active`) and `deferred` are
    /// never demoted to `detected`.
    pub fn record_detected_conflict(
        &self,
        conflict: &models::Conflict,
    ) -> Result<String, DatabaseError> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            Self::require_conflict_scope_refresh_quiet(&conn, conflict.repo_id.as_deref())?;
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM conflicts
                     WHERE file_path = ?1
                       AND ((?2 IS NULL AND repo_id IS NULL) OR repo_id = ?2)
                       AND status NOT IN ('resolved', 'dismissed')
                     ORDER BY created_at DESC LIMIT 1",
                    params![conflict.file_path, conflict.repo_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((id, status)) = existing {
                let next_status = if status == "detected" {
                    "detected"
                } else {
                    status.as_str()
                };
                conn.execute(
                    "UPDATE conflicts SET conflict_type = ?1, svn_content = ?2, git_content = ?3,
                     base_content = ?4, svn_rev = ?5, git_sha = ?6, status = ?7
                     WHERE id = ?8",
                    params![
                        conflict.conflict_type,
                        conflict.svn_content,
                        conflict.git_content,
                        conflict.base_content,
                        conflict.svn_revision,
                        conflict.git_hash,
                        next_status,
                        id,
                    ],
                )?;
                debug!(id = %id, file_path = %conflict.file_path, status = next_status, "refreshed conflict row");
                return Ok(id);
            }
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, svn_content, git_content,
                 base_content, svn_rev, git_sha, status, created_at, repo_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    conflict.id,
                    conflict.file_path,
                    conflict.conflict_type,
                    conflict.svn_content,
                    conflict.git_content,
                    conflict.base_content,
                    conflict.svn_revision,
                    conflict.git_hash,
                    conflict.status,
                    now,
                    conflict.repo_id
                ],
            )?;
            debug!(id = %conflict.id, file_path = %conflict.file_path, "inserted detected conflict");
            Ok(conflict.id.clone())
        })();
        match result {
            Ok(id) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(id),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Get a conflict by ID (returns an error if not found).
    pub fn get_conflict_entry(&self, id: &str) -> Result<ConflictEntry, DatabaseError> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
             svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
             FROM conflicts WHERE id = ?1",
            params![id],
            |row| {
                Ok(ConflictEntry {
                    id: row.get(0)?,
                    file_path: row.get(1)?,
                    conflict_type: row.get(2)?,
                    svn_content: row.get(3)?,
                    git_content: row.get(4)?,
                    base_content: row.get(5)?,
                    svn_rev: row.get(6)?,
                    git_sha: row.get(7)?,
                    status: row.get(8)?,
                    resolution: row.get(9)?,
                    resolved_by: row.get(10)?,
                    created_at: row.get(11)?,
                    resolved_at: row.get(12)?,
                    repo_id: row.get(13)?,
                })
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => DatabaseError::NotFound {
                entity: "conflict".into(),
                id: id.to_string(),
            },
            other => other.into(),
        })
    }

    /// Get a conflict by ID, returning `Option` instead of an error on not-found.
    pub fn get_conflict(&self, id: &str) -> Result<Option<ConflictEntry>, DatabaseError> {
        match self.get_conflict_entry(id) {
            Ok(entry) => Ok(Some(entry)),
            Err(DatabaseError::NotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// List conflicts filtered by status, ordered by creation date descending.
    pub fn list_conflicts(
        &self,
        status: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ConflictEntry>, DatabaseError> {
        let conn = self.conn();
        let (sql, bound_params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = match status {
            Some(s) => (
                "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
                 svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
                 FROM conflicts WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2"
                    .to_string(),
                vec![Box::new(s.to_string()), Box::new(limit)],
            ),
            None => (
                "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
                 svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
                 FROM conflicts ORDER BY created_at DESC LIMIT ?1"
                    .to_string(),
                vec![Box::new(limit)],
            ),
        };

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            bound_params.iter().map(|p| p.as_ref()).collect();
        let entries = stmt
            .query_map(param_refs.as_slice(), |row| {
                Ok(ConflictEntry {
                    id: row.get(0)?,
                    file_path: row.get(1)?,
                    conflict_type: row.get(2)?,
                    svn_content: row.get(3)?,
                    git_content: row.get(4)?,
                    base_content: row.get(5)?,
                    svn_rev: row.get(6)?,
                    git_sha: row.get(7)?,
                    status: row.get(8)?,
                    resolution: row.get(9)?,
                    resolved_by: row.get(10)?,
                    created_at: row.get(11)?,
                    resolved_at: row.get(12)?,
                    repo_id: row.get(13)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Raw conflict list page: filters precede pagination; count and rows share a read snapshot.
    pub fn list_conflict_page(
        &self,
        status: Option<&str>,
        repo_id: Option<&str>,
        pagination: &models::Pagination,
    ) -> Result<models::PaginatedResult<ConflictEntry>, DatabaseError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let predicates = "(?1 IS NULL OR status = ?1) AND (?2 IS NULL OR repo_id = ?2)";
        let total: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM conflicts WHERE {predicates}"),
            params![status, repo_id],
            |row| row.get(0),
        )?;
        let page = pagination.page.max(1);
        let per_page = pagination.per_page.max(1);
        let offset = i64::from(page - 1)
            .checked_mul(i64::from(per_page))
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
        let items = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
                 svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
                 FROM conflicts WHERE {predicates} ORDER BY created_at DESC, id DESC LIMIT ?3 OFFSET ?4"
            ))?;
            let rows = stmt.query_map(params![status, repo_id, per_page, offset], |row| {
                Ok(ConflictEntry {
                    id: row.get(0)?,
                    file_path: row.get(1)?,
                    conflict_type: row.get(2)?,
                    svn_content: row.get(3)?,
                    git_content: row.get(4)?,
                    base_content: row.get(5)?,
                    svn_rev: row.get(6)?,
                    git_sha: row.get(7)?,
                    status: row.get(8)?,
                    resolution: row.get(9)?,
                    resolved_by: row.get(10)?,
                    created_at: row.get(11)?,
                    resolved_at: row.get(12)?,
                    repo_id: row.get(13)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.commit()?;
        let total = total as u64;
        let total_pages = u32::try_from(total.div_ceil(u64::from(per_page)))
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, total as i64))?;
        Ok(models::PaginatedResult {
            items,
            total,
            page,
            per_page,
            total_pages,
        })
    }

    /// List conflicts with pagination support for the web layer.
    pub fn list_conflicts_paginated(
        &self,
        status: Option<&str>,
        pagination: &models::Pagination,
    ) -> Result<models::PaginatedResult<models::WebConflict>, DatabaseError> {
        self.list_conflicts_paginated_filtered(status, None, pagination)
    }

    /// List conflicts with optional status and repo_id filters.
    pub fn list_conflicts_paginated_filtered(
        &self,
        status: Option<&str>,
        repo_id: Option<&str>,
        pagination: &models::Pagination,
    ) -> Result<models::PaginatedResult<models::WebConflict>, DatabaseError> {
        let page = self.list_conflict_page(status, repo_id, pagination)?;
        let items = page
            .items
            .into_iter()
            .map(|c| models::WebConflict {
                id: c.id,
                file_path: c.file_path,
                conflict_type: c.conflict_type,
                svn_content: c.svn_content,
                git_content: c.git_content,
                base_content: c.base_content,
                diff: None,
                svn_revision: c.svn_rev,
                git_hash: c.git_sha,
                status: c.status,
                resolution: c.resolution,
                resolved_content: None,
                resolved_by: c.resolved_by,
                detected_at: parse_datetime(&c.created_at),
                resolved_at: c.resolved_at.as_deref().map(parse_datetime),
                repo_id: c.repo_id,
            })
            .collect();
        Ok(models::PaginatedResult {
            items,
            total: page.total,
            page: page.page,
            per_page: page.per_page,
            total_pages: page.total_pages,
        })
    }

    /// Get a web-layer conflict by ID.
    pub fn get_web_conflict(&self, id: &str) -> Result<Option<models::WebConflict>, DatabaseError> {
        let conn = self.conn();
        let result = conn.query_row(
            "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
             svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
             FROM conflicts WHERE id = ?1",
            params![id],
            |row| {
                let created_at_str: String = row.get(11)?;
                let resolved_at_str: Option<String> = row.get(12)?;
                Ok(models::WebConflict {
                    id: row.get(0)?,
                    file_path: row.get(1)?,
                    conflict_type: row.get(2)?,
                    svn_content: row.get(3)?,
                    git_content: row.get(4)?,
                    base_content: row.get(5)?,
                    diff: None,
                    svn_revision: row.get(6)?,
                    git_hash: row.get(7)?,
                    status: row.get(8)?,
                    resolution: row.get(9)?,
                    resolved_content: None,
                    resolved_by: row.get(10)?,
                    detected_at: parse_datetime(&created_at_str),
                    resolved_at: resolved_at_str.as_deref().map(parse_datetime),
                    repo_id: row.get(13)?,
                })
            },
        );
        match result {
            Ok(conflict) => Ok(Some(conflict)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Update the status and resolution of a conflict.
    pub fn resolve_conflict(
        &self,
        id: &str,
        status: &str,
        resolution: &str,
        resolved_by: &str,
    ) -> Result<(), DatabaseError> {
        self.resolve_conflict_with_content(id, status, resolution, resolved_by, None)
    }

    /// Resolve and optionally store merged content atomically. A refresh cannot
    /// be admitted between the status and content writes.
    pub fn resolve_conflict_with_content(
        &self,
        id: &str,
        status: &str,
        resolution: &str,
        resolved_by: &str,
        content: Option<&str>,
    ) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        self.transaction(|conn| {
            Self::require_conflict_refresh_quiet(conn, id)?;
            let changed = conn.execute(
            "UPDATE conflicts SET status = ?1, resolution = ?2, resolved_by = ?3, resolved_at = ?4
             WHERE id = ?5",
            params![status, resolution, resolved_by, now, id],
        )?;
            if changed == 0 {
                return Err(DatabaseError::NotFound {
                    entity: "conflict".into(),
                    id: id.to_string(),
                });
            }
            if let Some(content) = content {
                conn.execute(
                    "UPDATE conflicts SET resolved_content=?1 WHERE id=?2",
                    params![content, id],
                )?;
            }
            debug!(id, status, resolution, "resolved conflict");
            Ok(())
        })
    }

    /// Resolve a conflict using a ConflictResolution enum.
    pub fn resolve_conflict_web(
        &self,
        id: &str,
        resolution: &models::ConflictResolution,
        content: Option<&str>,
        resolved_by: &str,
    ) -> Result<(), DatabaseError> {
        self.resolve_conflict_with_content(
            id,
            "resolved",
            &resolution.to_string(),
            resolved_by,
            content,
        )
    }

    /// The version of a conflict row a decision was made against: its revisions, the three
    /// stored texts, its status and its type. A detection that refreshes the row changes it.
    pub fn conflict_version(entry: &ConflictEntry) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let mut field = |value: Option<&[u8]>| match value {
            Some(bytes) => {
                hasher.update([1u8]);
                hasher.update((bytes.len() as u64).to_be_bytes());
                hasher.update(bytes);
            }
            None => hasher.update([0u8]),
        };
        let svn_rev = entry.svn_rev.map(i64::to_be_bytes);
        field(svn_rev.as_ref().map(|bytes| bytes.as_slice()));
        field(entry.git_sha.as_deref().map(str::as_bytes));
        field(entry.svn_content.as_deref().map(str::as_bytes));
        field(entry.git_content.as_deref().map(str::as_bytes));
        field(entry.base_content.as_deref().map(str::as_bytes));
        field(Some(entry.status.as_bytes()));
        field(Some(entry.conflict_type.as_bytes()));
        hex::encode(hasher.finalize())
    }

    /// Record a decision (`resolved` or `deferred`) on a conflict that is still open.
    ///
    /// The check and the write are one transaction: a row that is already resolved or
    /// dismissed is left as it is, and so is a row whose version is not `expected_version`
    /// when one is given. `content` replaces the stored resolved text, exactly as given.
    /// Nothing here writes to SVN or Git.
    pub fn record_conflict_decision(
        &self,
        id: &str,
        decision: ConflictDecision<'_>,
    ) -> Result<ConflictDecisionOutcome, DatabaseError> {
        let ConflictDecision {
            status,
            resolution,
            resolved_by,
            content,
            expected_version,
            request_apply,
        } = decision;
        let now = Utc::now().to_rfc3339();
        self.immediate_transaction(|conn| {
            let entry = conn
                .query_row(
                    "SELECT id, file_path, conflict_type, svn_content, git_content, base_content,
                     svn_rev, git_sha, status, resolution, resolved_by, created_at, resolved_at, repo_id
                     FROM conflicts WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(ConflictEntry {
                            id: row.get(0)?,
                            file_path: row.get(1)?,
                            conflict_type: row.get(2)?,
                            svn_content: row.get(3)?,
                            git_content: row.get(4)?,
                            base_content: row.get(5)?,
                            svn_rev: row.get(6)?,
                            git_sha: row.get(7)?,
                            status: row.get(8)?,
                            resolution: row.get(9)?,
                            resolved_by: row.get(10)?,
                            created_at: row.get(11)?,
                            resolved_at: row.get(12)?,
                            repo_id: row.get(13)?,
                        })
                    },
                )
                .optional()?;
            let Some(entry) = entry else {
                return Ok(ConflictDecisionOutcome::NotFound);
            };
            if matches!(entry.status.as_str(), "resolved" | "dismissed") {
                return Ok(ConflictDecisionOutcome::AlreadyDecided {
                    status: entry.status,
                    resolution: entry.resolution,
                    resolved_by: entry.resolved_by,
                });
            }
            if expected_version.is_some_and(|expected| expected != Self::conflict_version(&entry)) {
                return Ok(ConflictDecisionOutcome::Changed);
            }
            Self::require_conflict_refresh_quiet(conn, id)?;
            conn.execute(
                "UPDATE conflicts SET status = ?1, resolution = ?2, resolved_by = ?3,
                 resolved_at = ?4, resolved_content = ?5 WHERE id = ?6",
                params![status, resolution, resolved_by, now, content, id],
            )?;
            debug!(id, status, resolution, "recorded conflict decision");
            let apply = (request_apply && status == "resolved")
                .then(|| Self::conflict_apply_request(&entry, resolution, resolved_by, content, &now))
                .flatten();
            if let Some(apply) = &apply {
                super::conflict_apply::put(conn, apply)?;
            }
            Ok(ConflictDecisionOutcome::Recorded {
                apply_requested: apply.is_some(),
            })
        })
    }

    /// Whether the engine could apply a decision on this conflict, were it asked to.
    pub fn conflict_decision_can_be_applied(entry: &ConflictEntry) -> bool {
        Self::conflict_apply_request(entry, "accept_svn", "", None, "").is_some()
    }

    /// The apply request for a decision, when the engine can apply this kind of conflict:
    /// a content conflict of a paired repository with both sides' text on record.
    /// Anything else stays a record only.
    fn conflict_apply_request(
        entry: &ConflictEntry,
        resolution: &str,
        requested_by: &str,
        content: Option<&str>,
        now: &str,
    ) -> Option<super::conflict_apply::ConflictApply> {
        let repo_id = entry.repo_id.as_deref().filter(|id| {
            !id.is_empty()
                && *id != super::personal_scope::PERSONAL_SCOPE_KEY
                && *id != super::personal_scope::LEGACY_PERSONAL_REPO_ID
        })?;
        // The engine excludes the path from a patch by pattern; a path with pattern
        // characters cannot be excluded exactly, so it stays a record only.
        if entry.file_path.contains(['*', '?', '[', '\\']) {
            return None;
        }
        // A content conflict needs both texts. An edit against a delete has exactly one:
        // the side without text deleted the file, which the engine proves again before it
        // writes anything.
        let (svn_absent, git_absent) = match entry.conflict_type.as_str() {
            "content" => (false, false),
            "edit_delete" => (entry.svn_content.is_none(), entry.git_content.is_none()),
            _ => return None,
        };
        if svn_absent == git_absent && entry.conflict_type != "content" {
            return None;
        }
        let svn_content = match (svn_absent, &entry.svn_content) {
            (true, _) => None,
            (false, text) => Some(text.clone()?),
        };
        let git_content = match (git_absent, &entry.git_content) {
            (true, _) => None,
            (false, text) => Some(text.clone()?),
        };
        // Accepting the side that deleted the file decides that it stays deleted.
        let chosen = match resolution {
            "accept_svn" => svn_content.clone(),
            "accept_git" => git_content.clone(),
            "custom" => Some(content?.to_string()),
            _ => return None,
        };
        let delete = chosen.is_none();
        let chosen = chosen.unwrap_or_default();
        let svn_content = svn_content.unwrap_or_default();
        let git_content = git_content.unwrap_or_default();
        // The engine verifies by reading text back with the same limits as conflict
        // evidence; content it could never read back stays a record only.
        if chosen.len() > crate::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES || chosen.contains('\0') {
            return None;
        }
        Some(super::conflict_apply::ConflictApply {
            conflict_id: entry.id.clone(),
            repo_id: repo_id.to_string(),
            path: entry.file_path.clone(),
            resolution: resolution.to_string(),
            content: chosen,
            delete,
            svn_rev: entry.svn_rev,
            git_sha: entry.git_sha.clone(),
            svn_content,
            git_content,
            svn_absent,
            git_absent,
            state: super::conflict_apply::ConflictApplyState::Requested,
            svn_revs: Vec::new(),
            git_shas: Vec::new(),
            detail: None,
            requested_by: requested_by.to_string(),
            requested_at: now.to_string(),
            updated_at: now.to_string(),
        })
    }

    /// The resolved text stored with a conflict's decision, if any.
    pub fn conflict_resolved_content(&self, id: &str) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT resolved_content FROM conflicts WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    fn require_conflict_refresh_quiet(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> Result<(), DatabaseError> {
        // Unknown/legacy attribution is a global writer scope. Do not guess
        // ownership from a pathname while another job holds either identity.
        let repo: Option<String> = conn
            .query_row("SELECT repo_id FROM conflicts WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        Self::require_conflict_scope_refresh_quiet(conn, repo.as_deref())
    }

    fn require_conflict_scope_refresh_quiet(
        conn: &rusqlite::Connection,
        repo_id: Option<&str>,
    ) -> Result<(), DatabaseError> {
        // Historical Personal conflict rows used the literal "personal". They
        // lack a managed registration identity, so conservatively exclude every
        // held scope rather than treating that label as an unrelated repository.
        match repo_id.filter(|id| !id.is_empty() && *id != "personal") {
            Some(id) => {
                super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(conn, id)
            }
            None => super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None),
        }
    }

    /// Store merged/resolved content for a conflict.
    pub fn store_resolved_content(
        &self,
        conflict_id: &str,
        content: &str,
    ) -> Result<(), DatabaseError> {
        self.transaction(|conn| {
            Self::require_conflict_refresh_quiet(conn, conflict_id)?;
            conn.execute(
                "UPDATE conflicts SET resolved_content = ?1 WHERE id = ?2",
                params![content, conflict_id],
            )?;
            Ok(())
        })
    }

    /// Defer a conflict.
    pub fn defer_conflict(&self, id: &str) -> Result<(), DatabaseError> {
        self.transaction(|conn| {
            Self::require_conflict_refresh_quiet(conn, id)?;
            let changed = conn.execute(
                "UPDATE conflicts SET status = 'deferred' WHERE id = ?1",
                params![id],
            )?;
            if changed == 0 {
                return Err(DatabaseError::NotFound {
                    entity: "conflict".into(),
                    id: id.to_string(),
                });
            }
            debug!(id, "deferred conflict");
            Ok(())
        })
    }

    /// Count conflicts by status.
    pub fn count_conflicts_by_status(&self, status: &str) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM conflicts WHERE status = ?1",
            params![status],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Count total conflicts.
    pub fn count_all_conflicts(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM conflicts", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Count active (non-resolved, non-deferred) conflicts.
    pub fn count_active_conflicts(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM conflicts WHERE status NOT IN ('resolved', 'deferred')",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Count active (unresolved) conflicts for a specific repository.
    pub fn count_active_conflicts_for_repo(&self, repo_id: &str) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM conflicts WHERE status NOT IN ('resolved', 'deferred') AND repo_id = ?1",
            params![repo_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    // -- watermarks ---------------------------------------------------------

    /// Get the watermark value for a given source.
    pub fn get_watermark(&self, source: &str) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT value FROM watermarks WHERE source = ?1")?;
        let mut rows = stmt.query_map(params![source], |row| row.get(0))?;
        match rows.next() {
            Some(Ok(val)) => Ok(Some(val)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Upsert a watermark value.
    pub fn set_watermark(&self, source: &str, value: &str) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold(&tx, None)?;
        tx.execute(
            "INSERT INTO watermarks (source, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![source, value, now],
        )?;
        tx.commit()?;
        debug!(source, value, "set watermark");
        Ok(())
    }

    /// Persist the legacy personal import `git_sha` watermark.
    ///
    /// Managed installs keep Git cursors in repository columns and scoped kv; the
    /// global watermark is only for legacy personal DBs with an empty
    /// `repositories` table (#63).
    pub fn set_legacy_import_git_sha_watermark(&self, sha: &str) -> Result<(), DatabaseError> {
        if !self.list_repositories()?.is_empty() {
            return Err(DatabaseError::Other(
                "refusing global git_sha watermark while repositories table is non-empty".into(),
            ));
        }
        self.set_watermark("git_sha", sha)
    }

    /// Transactional variant of [`set_legacy_import_git_sha_watermark`].
    pub fn set_legacy_import_git_sha_watermark_tx(
        tx: &rusqlite::Connection,
        sha: &str,
    ) -> Result<(), DatabaseError> {
        super::pair_refresh_operations::require_no_pair_refresh_hold(tx, None)?;
        Self::require_legacy_import_watermarks_available_tx(tx)?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO watermarks (source, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params!["git_sha", sha, now],
        )?;
        debug!(
            source = "git_sha",
            value = sha,
            "set watermark in transaction"
        );
        Ok(())
    }

    /// Refuse a known checkpoint incompatibility before a legacy import can
    /// publish. Recheck inside checkpoint storage to account for later drift.
    pub fn require_legacy_import_watermarks_available(&self) -> Result<(), DatabaseError> {
        self.transaction(Self::require_legacy_import_watermarks_available_tx)
    }

    pub(crate) fn require_legacy_import_watermarks_available_tx(
        tx: &rusqlite::Connection,
    ) -> Result<(), DatabaseError> {
        super::pair_refresh_operations::require_no_pair_refresh_hold(tx, None)?;
        let repo_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM repositories", [], |row| row.get(0))?;
        if repo_count > 0 {
            return Err(DatabaseError::Other(
                "refusing global git_sha watermark while repositories table is non-empty".into(),
            ));
        }
        Ok(())
    }

    /// List all watermarks.
    pub fn list_watermarks(&self) -> Result<Vec<WatermarkEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT source, value, updated_at FROM watermarks ORDER BY source")?;
        let entries = stmt
            .query_map([], |row| {
                Ok(WatermarkEntry {
                    source: row.get(0)?,
                    value: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    // -- audit_log ----------------------------------------------------------

    /// Insert an audit-log entry with explicit success/failure.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_audit_log(
        &self,
        action: &str,
        direction: Option<&str>,
        svn_rev: Option<i64>,
        git_sha: Option<&str>,
        author: Option<&str>,
        details: Option<&str>,
        success: bool,
    ) -> Result<i64, DatabaseError> {
        self.insert_audit_log_with_repo(AuditLogInput {
            action,
            direction,
            svn_rev,
            git_sha,
            author,
            details,
            success,
            repo_id: None,
        })
    }

    /// Insert an audit log entry tagged with an optional `repo_id`.
    pub fn insert_audit_log_with_repo(
        &self,
        input: AuditLogInput<'_>,
    ) -> Result<i64, DatabaseError> {
        let AuditLogInput {
            action,
            direction,
            svn_rev,
            git_sha,
            author,
            details,
            success,
            repo_id,
        } = input;
        // Sign-in entries never take an id of the history every signed-in
        // user reads, whichever writer they come from.
        if is_sign_in_audit_action(action) {
            return self.insert_sign_in_audit(action, author, details);
        }
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO audit_log (action, direction, svn_rev, git_sha, author, details, created_at, success, repo_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![action, direction, svn_rev, git_sha, author, details, now, success as i32, repo_id],
        )?;
        let id = conn.last_insert_rowid();
        debug!(id, action, success, "inserted audit_log entry");
        Ok(id)
    }

    /// Record a sign-in entry ([`is_sign_in_audit_action`]) in `sign_in_audit`,
    /// which has its own id sequence and only administrators read. The entry
    /// is informational: it is never a synchronization failure.
    pub fn insert_sign_in_audit(
        &self,
        action: &str,
        author: Option<&str>,
        details: Option<&str>,
    ) -> Result<i64, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO sign_in_audit (action, author, details, created_at, success)
             VALUES (?1, ?2, ?3, ?4, 1)",
            params![action, author, details, now],
        )?;
        let id = conn.last_insert_rowid();
        debug!(id, action, "inserted sign_in_audit entry");
        Ok(id)
    }

    /// Sign-in entries, newest first, with the matching total, from one read
    /// transaction. For administrators only.
    pub fn list_sign_in_audit(
        &self,
        success: Option<bool>,
        action: Option<&str>,
        limit: u32,
        offset: u64,
    ) -> Result<(Vec<AuditLogEntry>, u64), DatabaseError> {
        let offset = i64::try_from(offset)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let predicates = "(?1 IS NULL OR (success != 0) = ?1) AND (?2 IS NULL OR action = ?2)";
        let total: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM sign_in_audit WHERE {predicates}"),
            params![success, action],
            |row| row.get(0),
        )?;
        let entries = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, action, author, details, created_at, success
                 FROM sign_in_audit WHERE {predicates} ORDER BY id DESC LIMIT ?3 OFFSET ?4"
            ))?;
            let rows = stmt.query_map(params![success, action, limit, offset], |row| {
                Ok(AuditLogEntry {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    direction: None,
                    svn_rev: None,
                    git_sha: None,
                    author: row.get(2)?,
                    details: row.get(3)?,
                    created_at: row.get(4)?,
                    success: row.get::<_, i32>(5)? != 0,
                    repo_id: None,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.commit()?;
        Ok((entries, total as u64))
    }

    /// Delete sign-in entries beyond the most recent `keep`.
    pub fn prune_sign_in_audit(&self, keep: u32) -> Result<u64, DatabaseError> {
        let conn = self.conn();
        let deleted = conn.execute(
            "DELETE FROM sign_in_audit
             WHERE id NOT IN (SELECT id FROM sign_in_audit ORDER BY id DESC LIMIT ?1)",
            [keep],
        )?;
        if deleted > 0 {
            debug!(deleted, keep, "pruned sign_in_audit entries");
        }
        Ok(deleted as u64)
    }

    /// Insert an audit entry from a model struct.
    pub fn insert_audit_entry(&self, entry: &models::AuditEntry) -> Result<i64, DatabaseError> {
        let id = self.insert_audit_log(
            &entry.action,
            None,
            None,
            None,
            None,
            Some(&entry.details),
            entry.success,
        )?;
        Ok(id)
    }

    /// Delete audit log entries beyond the most recent `keep` rows.
    pub fn prune_audit_log(&self, keep: u32) -> Result<u64, DatabaseError> {
        let conn = self.conn();
        let conn = super::write_transaction(&conn)?;
        let archived = archived_repository_ids(&conn)?;
        let preservation = if archived.is_empty() {
            String::new()
        } else {
            format!(
                " AND (repo_id IS NULL OR repo_id NOT IN ({}))",
                vec!["?"; archived.len()].join(",")
            )
        };
        let values = std::iter::once(rusqlite::types::Value::Integer(i64::from(keep)))
            .chain(archived.into_iter().map(rusqlite::types::Value::Text));
        let deleted = conn.execute(
            &format!("DELETE FROM audit_log WHERE id NOT IN (SELECT id FROM audit_log ORDER BY id DESC LIMIT ?1){preservation}"),
            rusqlite::params_from_iter(values),
        )?;
        if deleted > 0 {
            debug!(deleted, keep, "pruned audit_log entries");
        }
        conn.commit()?;
        Ok(deleted as u64)
    }

    /// List recent audit-log entries with optional offset for pagination.
    pub fn list_audit_log(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AuditLogEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, action, direction, svn_rev, git_sha, author, details, created_at, success, repo_id
             FROM audit_log ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let entries = stmt
            .query_map(params![limit, offset], |row| {
                let success_int: i32 = row.get(8)?;
                Ok(AuditLogEntry {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    direction: row.get(2)?,
                    svn_rev: row.get(3)?,
                    git_sha: row.get(4)?,
                    author: row.get(5)?,
                    details: row.get(6)?,
                    created_at: row.get(7)?,
                    success: success_int != 0,
                    repo_id: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Filtered audit rows and matching total from one read transaction; no evidence is changed.
    pub fn list_audit_log_filtered(
        &self,
        repo_id: Option<&str>,
        success: Option<bool>,
        action: Option<&str>,
        limit: u32,
        offset: u64,
    ) -> Result<(Vec<AuditLogEntry>, u64), DatabaseError> {
        let offset = i64::try_from(offset)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let predicates =
            "(?1 IS NULL OR repo_id = ?1) AND (?2 IS NULL OR (success != 0) = ?2) AND (?3 IS NULL OR action = ?3)";
        let total: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM audit_log WHERE {predicates}"),
            params![repo_id, success, action],
            |row| row.get(0),
        )?;
        let entries = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, action, direction, svn_rev, git_sha, author, details, created_at, success, repo_id
                 FROM audit_log WHERE {predicates} ORDER BY id DESC LIMIT ?4 OFFSET ?5"
            ))?;
            let rows = stmt.query_map(params![repo_id, success, action, limit, offset], |row| {
                Ok(AuditLogEntry {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    direction: row.get(2)?,
                    svn_rev: row.get(3)?,
                    git_sha: row.get(4)?,
                    author: row.get(5)?,
                    details: row.get(6)?,
                    created_at: row.get(7)?,
                    success: row.get::<_, i32>(8)? != 0,
                    repo_id: row.get(9)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.commit()?;
        Ok((entries, total as u64))
    }

    /// List audit entries with web-layer types (for the web API).
    pub fn list_audit_entries(
        &self,
        limit: usize,
        since: Option<DateTime<Utc>>,
        action: Option<&str>,
    ) -> Result<Vec<models::WebAuditEntry>, DatabaseError> {
        let conn = self.conn();

        let (sql, bound_params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) =
            match (since, action) {
                (Some(since_dt), Some(act)) => (
                    "SELECT id, action, author, details, created_at, success
                 FROM audit_log WHERE created_at >= ?1 AND action = ?2 ORDER BY id DESC LIMIT ?3"
                        .to_string(),
                    vec![
                        Box::new(since_dt.to_rfc3339()) as Box<dyn rusqlite::types::ToSql>,
                        Box::new(act.to_string()),
                        Box::new(limit as i64),
                    ],
                ),
                (Some(since_dt), None) => (
                    "SELECT id, action, author, details, created_at, success
                 FROM audit_log WHERE created_at >= ?1 ORDER BY id DESC LIMIT ?2"
                        .to_string(),
                    vec![
                        Box::new(since_dt.to_rfc3339()) as Box<dyn rusqlite::types::ToSql>,
                        Box::new(limit as i64),
                    ],
                ),
                (None, Some(act)) => (
                    "SELECT id, action, author, details, created_at, success
                 FROM audit_log WHERE action = ?1 ORDER BY id DESC LIMIT ?2"
                        .to_string(),
                    vec![
                        Box::new(act.to_string()) as Box<dyn rusqlite::types::ToSql>,
                        Box::new(limit as i64),
                    ],
                ),
                (None, None) => (
                    "SELECT id, action, author, details, created_at, success
                 FROM audit_log ORDER BY id DESC LIMIT ?1"
                        .to_string(),
                    vec![Box::new(limit as i64) as Box<dyn rusqlite::types::ToSql>],
                ),
            };

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            bound_params.iter().map(|p| p.as_ref()).collect();
        let entries = stmt
            .query_map(param_refs.as_slice(), |row| {
                let id: i64 = row.get(0)?;
                let action: String = row.get(1)?;
                let author: Option<String> = row.get(2)?;
                let details: Option<String> = row.get(3)?;
                let created_at: String = row.get(4)?;
                let success_int: i32 = row.get(5)?;
                Ok(models::WebAuditEntry {
                    id: id.to_string(),
                    timestamp: parse_datetime(&created_at),
                    action,
                    details: details.unwrap_or_default(),
                    actor: author,
                    success: success_int != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Count total audit-log entries.
    pub fn count_audit_log(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |row| row.get(0))?;
        Ok(count)
    }

    /// List audit-log entries filtered by action.
    pub fn list_audit_log_by_action(
        &self,
        action: &str,
        limit: u32,
    ) -> Result<Vec<AuditLogEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, action, direction, svn_rev, git_sha, author, details, created_at, success, repo_id
             FROM audit_log WHERE action = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let entries = stmt
            .query_map(params![action, limit], |row| {
                let success_int: i32 = row.get(8)?;
                Ok(AuditLogEntry {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    direction: row.get(2)?,
                    svn_rev: row.get(3)?,
                    git_sha: row.get(4)?,
                    author: row.get(5)?,
                    details: row.get(6)?,
                    created_at: row.get(7)?,
                    success: success_int != 0,
                    repo_id: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Count unacknowledged failures in the rolling 24-hour window (also used by CLI).
    pub fn count_errors(&self) -> Result<i64, DatabaseError> {
        Ok(self.error_snapshot(&ErrorScope::All {})?.count)
    }

    /// Read count, active timestamp and acknowledgement boundary under one connection lock.
    pub fn error_snapshot(&self, scope: &ErrorScope) -> Result<ErrorSnapshot, DatabaseError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let observed_at = Utc::now().to_rfc3339();
        let sql = format!(
            "SELECT COUNT(*), strftime('%Y-%m-%dT%H:%M:%fZ', MAX(julianday(e.created_at))) FROM audit_log e WHERE {UNACKNOWLEDGED_ERROR}
             AND (?1 IS NULL OR e.repo_id = ?1)
             AND julianday(e.created_at) > julianday(?2, '-1 day')
             AND julianday(e.created_at) <= julianday(?2)"
        );
        let (count, last_error_at) =
            tx.query_row(&sql, params![scope.repo_id(), observed_at], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let through_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM audit_log WHERE ?1 IS NULL OR repo_id = ?1",
            params![scope.repo_id()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(ErrorSnapshot {
            count,
            last_error_at,
            observation: ErrorObservation {
                through_id: through_id.to_string(),
                observed_at,
            },
        })
    }

    /// Append acknowledgement metadata atomically. No failure, cumulative repository
    /// counter, sync checkpoint or hold is updated. A retry with the same observation
    /// cannot dismiss later arrivals and does not append another event.
    pub fn acknowledge_errors(
        &self,
        scope: &ErrorScope,
        observation: &ErrorObservation,
        actor: &str,
    ) -> Result<i64, ErrorAcknowledgementError> {
        use ErrorAcknowledgementError as AckError;
        let through_id: i64 = observation
            .through_id
            .parse()
            .map_err(|_| AckError::InvalidObservation)?;
        let observed = DateTime::parse_from_rfc3339(&observation.observed_at)
            .map_err(|_| AckError::InvalidObservation)?;
        let now = Utc::now();
        if through_id < 0
            || through_id.to_string() != observation.through_id
            || observed > now
            || actor.is_empty()
            || scope.repo_id().is_some_and(str::is_empty)
        {
            return Err(AckError::InvalidObservation);
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(DatabaseError::from)?;
        if let Some(repo_id) = scope.repo_id() {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM repositories WHERE id = ?1)",
                    [repo_id],
                    |row| row.get(0),
                )
                .map_err(DatabaseError::from)?;
            if !exists {
                return Err(AckError::UnknownRepository);
            }
        }
        let maximum: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(id), 0) FROM audit_log WHERE ?1 IS NULL OR repo_id = ?1",
                params![scope.repo_id()],
                |row| row.get(0),
            )
            .map_err(DatabaseError::from)?;
        if through_id > maximum {
            return Err(AckError::InvalidObservation);
        }
        let sql = format!(
            "SELECT COUNT(*) FROM audit_log e WHERE {UNACKNOWLEDGED_ERROR}
            AND (?1 IS NULL OR e.repo_id = ?1) AND e.id <= ?2
            AND julianday(e.created_at) > julianday(?3, '-1 day')
            AND julianday(e.created_at) <= julianday(?3)
            AND julianday(e.created_at) > julianday(?4, '-1 day')"
        );
        let count: i64 = tx
            .query_row(
                &sql,
                params![
                    scope.repo_id(),
                    through_id,
                    observation.observed_at,
                    now.to_rfc3339()
                ],
                |row| row.get(0),
            )
            .map_err(DatabaseError::from)?;
        if count > 0 {
            let details = serde_json::json!({
                "schema": "reposync.error-ack.v1",
                "scope": if scope.repo_id().is_some() { "repository" } else { "all" },
                "through_id": through_id, "observed_at": observation.observed_at,
                "acknowledged": count,
            })
            .to_string();
            tx.execute(
                "INSERT INTO audit_log (action, author, details, created_at, success, repo_id)
                VALUES ('errors_acknowledged', ?1, ?2, ?3, 1, ?4)",
                params![actor, details, now.to_rfc3339(), scope.repo_id()],
            )
            .map_err(DatabaseError::from)?;
        }
        tx.commit().map_err(DatabaseError::from)?;
        Ok(count)
    }

    /// Return the timestamp of the most recent error, if any.
    pub fn last_error_at(&self) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT MAX(created_at) FROM audit_log WHERE success = 0")?;
        let result: Option<String> = stmt.query_row([], |row| row.get(0))?;
        Ok(result)
    }

    // -- kv_state -----------------------------------------------------------

    /// Get a key-value state entry.
    pub fn get_state(&self, key: &str) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT value FROM kv_state WHERE key = ?1")?;
        let mut rows = stmt.query_map(params![key], |row| row.get::<_, String>(0))?;
        match rows.next() {
            Some(Ok(val)) => Ok(Some(val)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Set a key-value state entry (upsert).
    pub fn set_state(&self, key: &str, value: &str) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        super::pair_refresh_operations::require_no_pair_refresh_state_mutation(&tx, key)?;
        tx.execute(
            "INSERT INTO kv_state (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
        tx.commit()?;
        if key.starts_with("secret_") {
            debug!(key, value = "[REDACTED]", "set kv_state");
        } else {
            debug!(key, "set kv_state");
        }
        Ok(())
    }

    /// Record that an operator asked for this pair to sync now. The
    /// scheduler honors it once, at the pair's next inspection. A request
    /// that is already waiting is left as it is, so its expiry counts from
    /// the first ask, and a new one is refused for
    /// [`MANUAL_SYNC_MIN_GAP_SECS`] after a requested cycle started.
    pub fn request_manual_sync(&self, repo_id: &str) -> Result<ManualSyncRequest, DatabaseError> {
        if self.manual_sync_requested(repo_id) {
            return Ok(ManualSyncRequest::AlreadyWaiting);
        }
        if let Some(started_at) = self.get_state(&manual_sync_started_key(repo_id))? {
            if let Ok(at) = DateTime::parse_from_rfc3339(&started_at) {
                let age = Utc::now().signed_duration_since(at).num_seconds();
                if (0..MANUAL_SYNC_MIN_GAP_SECS).contains(&age) {
                    return Ok(ManualSyncRequest::TooSoon {
                        retry_after_secs: MANUAL_SYNC_MIN_GAP_SECS - age,
                    });
                }
            }
        }
        self.set_state(&manual_sync_request_key(repo_id), &Utc::now().to_rfc3339())?;
        Ok(ManualSyncRequest::Recorded)
    }

    /// The requested cycle is starting: use up the request and remember
    /// when, so the next request waits out the minimum gap.
    pub fn start_requested_manual_sync(&self, repo_id: &str) -> Result<(), DatabaseError> {
        // Clear the request even when the start time cannot be written, so
        // a failed write costs the gap once and never repeats the cycle.
        let started = self.set_state(&manual_sync_started_key(repo_id), &Utc::now().to_rfc3339());
        let cleared = self.clear_manual_sync_request(repo_id);
        started.and(cleared)
    }

    /// Whether a manual sync request is waiting for this pair. A request
    /// expires after [`MANUAL_SYNC_REQUEST_MAX_AGE_SECS`], so one that met a
    /// long hold does not start a cycle long after it was asked for. A read
    /// error, an unreadable time or an expired request all count as no
    /// request, and the pair keeps its normal schedule.
    pub fn manual_sync_requested(&self, repo_id: &str) -> bool {
        let Ok(Some(requested_at)) = self.get_state(&manual_sync_request_key(repo_id)) else {
            return false;
        };
        let fresh = DateTime::parse_from_rfc3339(&requested_at).is_ok_and(|at| {
            let age = Utc::now().signed_duration_since(at).num_seconds();
            (0..=MANUAL_SYNC_REQUEST_MAX_AGE_SECS).contains(&age)
        });
        if !fresh {
            // Remove only the value just read, so a request recorded in the
            // meantime is not lost.
            let _ = self.conn().execute(
                "DELETE FROM kv_state WHERE key = ?1 AND value = ?2",
                params![manual_sync_request_key(repo_id), requested_at],
            );
        }
        fresh
    }

    /// Forget this pair's waiting manual sync request.
    pub fn clear_manual_sync_request(&self, repo_id: &str) -> Result<(), DatabaseError> {
        self.delete_kv_state(&manual_sync_request_key(repo_id))
    }

    /// Remove a `kv_state` row. Prefer this over holding a raw `conn()` guard while
    /// computing scoped keys (the connection mutex is not re-entrant).
    pub fn delete_kv_state(&self, key: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        super::pair_refresh_operations::require_no_pair_refresh_state_mutation(&tx, key)?;
        tx.execute("DELETE FROM kv_state WHERE key = ?1", params![key])?;
        tx.commit()?;
        Ok(())
    }

    /// UUID-scoped inbound Git checkpoint KV key for a managed repository row.
    pub fn scoped_last_git_sha_kv_key_for_repo(
        &self,
        repo_id: &str,
    ) -> Result<String, DatabaseError> {
        let conn = self.conn();
        let scope = crate::db::repo_scope_identity::repository_scope_token(&conn, repo_id)?;
        Ok(crate::db::repo_scope_identity::last_git_sha_kv_key(&scope))
    }

    // -- sync_records -------------------------------------------------------

    /// Insert a sync record.
    pub fn insert_sync_record(&self, record: &models::SyncRecord) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO sync_records (id, repo_id, svn_rev, git_sha, direction, author, message, timestamp, synced_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                record.id,
                record.repo_id,
                record.svn_revision,
                record.git_hash,
                record.direction.to_string(),
                record.author,
                record.message,
                record.timestamp.to_rfc3339(),
                record.synced_at.to_rfc3339(),
                record.status.to_string(),
            ],
        )?;
        debug!(id = %record.id, "inserted sync_record");
        Ok(())
    }

    /// Count total sync records.
    pub fn count_sync_records(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM sync_records", [], |row| row.get(0))?;
        Ok(count)
    }

    /// True when this repository has an applied Git→SVN receipt for the emitted SVN revision.
    pub fn has_repo_emitted_svn_revision(
        &self,
        repo_id: &str,
        svn_rev: i64,
    ) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sync_records
                WHERE repo_id = ?1 AND svn_rev = ?2 AND direction = 'git_to_svn' AND status = 'applied'
            )",
            params![repo_id, svn_rev],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// True when this repository has an applied SVN→Git receipt for the emitted Git SHA.
    pub fn has_repo_emitted_git_commit(
        &self,
        repo_id: &str,
        git_sha: &str,
    ) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sync_records
                WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied'
            )",
            params![repo_id, git_sha],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Delete all sync records for a specific repository (used during reset/reimport).
    pub fn delete_sync_records_for_repo(&self, repo_id: &str) -> Result<usize, DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        let count = tx.execute(
            "DELETE FROM sync_records WHERE repo_id = ?1",
            params![repo_id],
        )?;
        tx.commit()?;
        info!(repo_id, count, "deleted sync_records for repo");
        Ok(count)
    }

    /// Delete all commit_map entries for a specific repository (used during reset/reimport).
    pub fn delete_commit_map_for_repo(&self, repo_id: &str) -> Result<usize, DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        let count = tx.execute(
            "DELETE FROM commit_map WHERE repo_id = ?1",
            params![repo_id],
        )?;
        tx.commit()?;
        info!(repo_id, count, "deleted commit_map entries for repo");
        Ok(count)
    }

    /// Clear durable mappings for one repository and bump echo generation so
    /// stale no-target receipts cannot satisfy checkpoint reads after reimport.
    pub fn reset_repo_sync_mappings_for_reimport(
        &self,
        repo_id: &str,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            require_mutable_pair(&conn, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(
                &conn, repo_id,
            )?;
            conn.execute(
                "DELETE FROM sync_records WHERE repo_id = ?1",
                params![repo_id],
            )?;
            conn.execute(
                "DELETE FROM commit_map WHERE repo_id = ?1",
                params![repo_id],
            )?;
            crate::echo_receipt_scope::bump_repo_echo_generation_tx(None, &conn, repo_id)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                info!(
                    repo_id,
                    "reset repo sync mappings and bumped echo generation"
                );
                Ok(())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Count unacknowledged errors in the last 24 hours for one repository.
    pub fn count_errors_for_repo(&self, repo_id: &str) -> Result<i64, DatabaseError> {
        Ok(self
            .error_snapshot(&ErrorScope::Repository {
                repo_id: repo_id.into(),
            })?
            .count)
    }

    /// Get the most recent error timestamp for a specific repository.
    pub fn last_error_at_for_repo(&self, repo_id: &str) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT MAX(created_at) FROM audit_log WHERE success = 0 AND repo_id = ?1")?;
        let result: Option<String> = stmt.query_row(params![repo_id], |row| row.get(0))?;
        Ok(result)
    }

    /// Hard-delete a repository and all associated data from all tables.
    /// Used for branch pair cleanup. Wraps all deletes in a transaction.
    pub fn hard_delete_repository(&self, repo_id: &str) -> Result<(), DatabaseError> {
        self.transaction(|conn| {
            require_mutable_pair(conn, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                conn, repo_id,
            )?;
            crate::db::repo_scope_identity::ensure_repository_removal_ready(conn)?;
            let tables_with_repo_id = [
                "sync_records",
                "commit_map",
                "conflicts",
                "audit_log",
                "pair_tags",
            ];
            for table in &tables_with_repo_id {
                let sql = format!("DELETE FROM {} WHERE repo_id = ?1", table);
                let n = conn.execute(&sql, params![repo_id])?;
                debug!(table, repo_id, count = n, "deleted records");
            }

            for cred_key in super::managed_remove::owned_secret_keys(repo_id) {
                conn.execute("DELETE FROM kv_state WHERE key = ?1", params![cred_key])?;
            }
            for key in [
                manual_sync_request_key(repo_id),
                manual_sync_started_key(repo_id),
            ] {
                conn.execute("DELETE FROM kv_state WHERE key = ?1", params![key])?;
            }

            crate::db::repo_scope_identity::delete_repository_registration_row(conn, repo_id)?;
            Ok(())
        })?;
        info!(repo_id, "hard-deleted repository and all associated data");
        Ok(())
    }

    /// Advance the Git handled frontier for a managed repository.
    /// Updates `repositories.last_git_sha` and the per-repo `last_git_sha_<repo_id>`
    /// kv_state key. Global `last_git_hash` is written only when the repository is
    /// not in team mode (`sync_mode != "team"`).
    /// Admin `POST .../skip-commit` no longer calls this (live HEAD adoption is refused).
    pub fn advance_all_watermarks(
        &self,
        repo_id: &str,
        git_sha: &str,
    ) -> Result<(), DatabaseError> {
        self.advance_git_watermarks(repo_id, git_sha, None)
    }

    /// Persist an intentional no-target Git outcome with its handled cursor.
    /// The receipt is repository-owned and survives sync-record retention.
    pub fn advance_no_target_watermarks(
        &self,
        repo_id: &str,
        git_sha: &str,
        outcome: &str,
        projection: &str,
    ) -> Result<(), DatabaseError> {
        if !matches!(outcome, "empty_commit" | "filtered") {
            return Err(DatabaseError::Other(
                "nonempty no-target outcome requires target verification".into(),
            ));
        }
        let generation = crate::echo_receipt_scope::repo_echo_generation(self, repo_id)?;
        let mut receipt = serde_json::json!({
            "version": 1, "repo_id": repo_id, "git_sha": git_sha,
            "outcome": outcome, "projection": projection,
        });
        crate::echo_receipt_scope::attach_generation_to_receipt(&mut receipt, generation);
        crate::echo_receipt_scope::attach_scope_to_new_receipt(self, repo_id, &mut receipt)?;
        self.advance_git_watermarks(repo_id, git_sha, Some(receipt))
    }

    pub fn advance_verified_no_delta_watermarks(
        &self,
        repo_id: &str,
        git_sha: &str,
        projection: &str,
        target: &serde_json::Value,
    ) -> Result<(), DatabaseError> {
        let generation = crate::echo_receipt_scope::repo_echo_generation(self, repo_id)?;
        let mut receipt = serde_json::json!({
            "version": 3, "repo_id": repo_id, "git_sha": git_sha,
            "outcome": "no_svn_delta", "projection": projection,
            "target": target,
        });
        crate::echo_receipt_scope::attach_generation_to_receipt(&mut receipt, generation);
        crate::echo_receipt_scope::attach_scope_to_new_receipt(self, repo_id, &mut receipt)?;
        self.advance_git_watermarks(repo_id, git_sha, Some(receipt))
    }

    /// Team-mode managed repos keep Git cursors scoped per pair (#63).
    pub(crate) fn repo_writes_global_git_watermark(
        conn: &rusqlite::Connection,
        repo_id: &str,
    ) -> Result<bool, DatabaseError> {
        let mode: Option<String> = conn
            .query_row(
                "SELECT sync_mode FROM repositories WHERE id = ?1",
                [repo_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(mode.as_deref() != Some("team"))
    }

    /// Advance the Git handled frontier for an exact skip and persist exclusion
    /// receipts for each selected commit. Does not adopt live HEAD.
    pub fn advance_exact_skip_watermarks(
        &self,
        repo_id: &str,
        frontier_sha: &str,
        excluded_commits: &[String],
        reason: &str,
    ) -> Result<(), DatabaseError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        let now = chrono::Utc::now().to_rfc3339();

        tx.execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = ?2",
            params![frontier_sha, repo_id],
        )?;

        crate::echo_receipt_scope::write_scoped_last_git_sha_kv(&tx, repo_id, frontier_sha, &now)?;

        if Self::repo_writes_global_git_watermark(&tx, repo_id)? {
            super::pair_refresh_operations::require_no_pair_refresh_state_mutation(
                &tx,
                "last_git_hash",
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_state (key, value, updated_at) VALUES ('last_git_hash', ?1, ?2)",
                params![frontier_sha, now],
            )?;
        }

        let scope_uuid = super::repo_scope_identity::repository_scope_uuid(&tx, repo_id)?;
        for sha in excluded_commits {
            let receipt = serde_json::json!({
                "version": crate::skip_commit::EXCLUSION_RECEIPT_VERSION,
                "repo_id": repo_id,
                "scope_uuid": scope_uuid,
                "git_sha": sha,
                "reason": reason,
                "frontier_sha": frontier_sha,
            });
            let key = crate::skip_commit::exclusion_receipt_key(repo_id, sha);
            tx.execute(
                "INSERT OR REPLACE INTO kv_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
                params![key, receipt.to_string(), now],
            )?;
        }

        tx.commit()?;
        info!(
            repo_id,
            frontier_sha,
            excluded = excluded_commits.len(),
            "advanced Git frontier for exact skip"
        );
        Ok(())
    }

    fn advance_git_watermarks(
        &self,
        repo_id: &str,
        git_sha: &str,
        no_target: Option<serde_json::Value>,
    ) -> Result<(), DatabaseError> {
        let receipt_generation = if no_target.is_some() {
            Some(crate::echo_receipt_scope::repo_echo_generation(
                self, repo_id,
            )?)
        } else {
            None
        };
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;

        // 1. Update repositories table
        tx.execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = ?2",
            params![git_sha, repo_id],
        )?;

        let now = chrono::Utc::now().to_rfc3339();
        crate::echo_receipt_scope::write_scoped_last_git_sha_kv(&tx, repo_id, git_sha, &now)?;

        if Self::repo_writes_global_git_watermark(&tx, repo_id)? {
            super::pair_refresh_operations::require_no_pair_refresh_state_mutation(
                &tx,
                "last_git_hash",
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_state (key, value, updated_at) VALUES ('last_git_hash', ?1, ?2)",
                params![git_sha, now],
            )?;
        }

        if let Some(receipt) = no_target {
            let generation = receipt_generation.expect("receipt generation");
            crate::echo_receipt_scope::write_git_no_target_receipt_kv(
                &tx,
                repo_id,
                generation,
                git_sha,
                &receipt.to_string(),
                &now,
            )?;
            let source_key = super::lineage_checkpoints::git_source_key(git_sha);
            super::lineage_checkpoints::try_persist_directional_checkpoint_tx(
                &tx,
                repo_id,
                super::lineage_checkpoints::MappingWrite {
                    direction: super::lineage_checkpoints::CheckpointDirection::GitToSvn,
                    source_key: &source_key,
                    outcome:
                        super::lineage_checkpoints::MappingOutcome::IntentionallyFilteredNoTarget,
                    target_git_sha: None,
                    target_svn_rev: None,
                    reason: receipt.get("outcome").and_then(|v| v.as_str()),
                    policy_snapshot: receipt.get("projection").and_then(|v| v.as_str()),
                },
            )?;
        }
        tx.commit()?;
        info!(repo_id, git_sha, "advanced all watermarks atomically");
        Ok(())
    }

    /// Increment consecutive permanent error count. Returns the new count.
    pub fn increment_consecutive_errors(&self, repo_id: &str) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let conn = super::write_transaction(&conn)?;
        require_mutable_pair(&conn, repo_id)?;
        conn.execute(
            "UPDATE repositories SET consecutive_errors = consecutive_errors + 1 WHERE id = ?1",
            params![repo_id],
        )?;
        let count: i64 = conn.query_row(
            "SELECT consecutive_errors FROM repositories WHERE id = ?1",
            params![repo_id],
            |row| row.get(0),
        )?;
        conn.commit()?;
        Ok(count)
    }

    /// Reset consecutive error counter (called on successful sync).
    pub fn reset_consecutive_errors(&self, repo_id: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let conn = super::write_transaction(&conn)?;
        require_mutable_pair(&conn, repo_id)?;
        conn.execute(
            "UPDATE repositories SET consecutive_errors = 0 WHERE id = ?1",
            params![repo_id],
        )?;
        conn.commit()?;
        Ok(())
    }

    /// Get the last SVN revision from the commit map or sync records.
    pub fn get_last_svn_revision(&self) -> Result<Option<i64>, DatabaseError> {
        let conn = self.conn();
        let result: Result<Option<i64>, _> =
            conn.query_row("SELECT MAX(svn_rev) FROM commit_map", [], |row| row.get(0));
        match result {
            Ok(Some(rev)) => {
                // The first Team mapping must not hide a higher applied revision
                // from another pair whose older worker wrote only sync_records.
                // Keep the map authoritative for installations without managed pairs.
                let newer: Option<i64> = conn.query_row(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM repositories) THEN
                         (SELECT MAX(svn_rev) FROM sync_records
                          WHERE repo_id IS NOT NULL AND status='applied' AND svn_rev>?1)
                     END",
                    [rev],
                    |row| row.get(0),
                )?;
                Ok(Some(newer.unwrap_or(rev)))
            }
            Ok(None) => {
                // Try sync_records as fallback
                let result2: Result<Option<i64>, _> = conn.query_row(
                    "SELECT MAX(svn_rev) FROM sync_records WHERE svn_rev IS NOT NULL",
                    [],
                    |row| row.get(0),
                );
                Ok(result2.unwrap_or(None))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Get the last Git hash from the commit map or sync records.
    pub fn get_last_git_hash(&self) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT git_sha FROM commit_map ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        match rows.next() {
            Some(Ok(sha)) => Ok(Some(sha)),
            Some(Err(e)) => Err(e.into()),
            None => {
                drop(rows);
                drop(stmt);
                // Try sync_records as fallback
                let mut stmt2 = conn.prepare(
                    "SELECT git_sha FROM sync_records WHERE git_sha IS NOT NULL ORDER BY synced_at DESC LIMIT 1",
                )?;
                let mut rows2 = stmt2.query_map([], |row| row.get::<_, String>(0))?;
                match rows2.next() {
                    Some(Ok(sha)) => Ok(Some(sha)),
                    Some(Err(e)) => Err(e.into()),
                    None => Ok(None),
                }
            }
        }
    }

    // -- author_mappings (web layer) ----------------------------------------

    /// List all author mappings stored in kv_state with prefix `author_mapping:`.
    pub fn list_author_mappings(&self) -> Result<Vec<models::AuthorMapping>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT key, value, updated_at FROM kv_state WHERE key LIKE 'author_mapping:%' ORDER BY key",
        )?;
        let entries = stmt
            .query_map([], |row| {
                let _key: String = row.get(0)?;
                let value: String = row.get(1)?;
                let _updated_at: String = row.get(2)?;
                Ok(value)
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut mappings = Vec::new();
        for value in entries {
            if let Ok(mapping) = serde_json::from_str::<models::AuthorMapping>(&value) {
                mappings.push(mapping);
            }
        }
        Ok(mappings)
    }

    /// Upsert an author mapping.
    pub fn upsert_author_mapping(
        &self,
        mapping: &models::AuthorMapping,
    ) -> Result<(), DatabaseError> {
        let key = format!("author_mapping:{}", mapping.svn_username);
        let value = serde_json::to_string(mapping).unwrap_or_default();
        self.set_state(&key, &value)
    }

    // -- pr_sync_log (personal branch mode) ---------------------------------

    /// Begin or resume the pending replay for this exact PR and merge commit.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_pr_sync(
        &self,
        pr_number: i64,
        pr_title: &str,
        pr_branch: &str,
        merge_sha: &str,
        merge_strategy: &str,
        commit_count: i64,
    ) -> Result<i64, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        self.immediate_transaction(|tx| {
            if let Some(id) = tx
                .query_row(
                    "SELECT id FROM pr_sync_log WHERE pr_number=?1 AND merge_sha=?2
                 AND status='pending' ORDER BY id DESC LIMIT 1",
                    params![pr_number, merge_sha],
                    |row| row.get(0),
                )
                .optional()?
            {
                return Ok(id);
            }
            tx.execute(
                "INSERT INTO pr_sync_log (pr_number, pr_title, pr_branch, merge_sha, merge_strategy,
                 commit_count, status, detected_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                params![
                    pr_number,
                    pr_title,
                    pr_branch,
                    merge_sha,
                    merge_strategy,
                    commit_count,
                    now
                ],
            )?;
            let id = tx.last_insert_rowid();
            debug!(id, pr_number, merge_sha, "inserted pr_sync_log entry");
            Ok(id)
        })
    }

    /// Mark a PR sync as completed with the SVN revision range.
    pub fn complete_pr_sync(
        &self,
        id: i64,
        svn_rev_start: i64,
        svn_rev_end: i64,
    ) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE pr_sync_log SET status = 'completed',
             svn_rev_start = CASE WHEN ?1 > 0 AND svn_rev_start IS NOT NULL THEN MIN(svn_rev_start, ?1)
                                  ELSE COALESCE(svn_rev_start, ?1) END,
             svn_rev_end = MAX(COALESCE(svn_rev_end, ?2), ?2),
             completed_at = ?3 WHERE id = ?4",
            params![svn_rev_start, svn_rev_end, now, id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "pr_sync_log".into(),
                id: id.to_string(),
            });
        }
        debug!(
            id,
            svn_rev_start, svn_rev_end, "completed pr_sync_log entry"
        );
        Ok(())
    }

    /// Mark a PR sync as failed with an error message.
    pub fn fail_pr_sync(&self, id: i64, error_message: &str) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE pr_sync_log SET status = 'failed', error_message = ?1, completed_at = ?2
             WHERE id = ?3",
            params![error_message, now, id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "pr_sync_log".into(),
                id: id.to_string(),
            });
        }
        debug!(id, "failed pr_sync_log entry");
        Ok(())
    }

    /// Check whether a PR merge SHA has already been processed.
    pub fn is_pr_synced(&self, merge_sha: &str) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pr_sync_log WHERE merge_sha = ?1",
            params![merge_sha],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// List PR sync log entries, most recent first.
    pub fn list_pr_syncs(&self, limit: u32) -> Result<Vec<models::PrSyncEntry>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, pr_number, pr_title, pr_branch, merge_sha, merge_strategy,
             svn_rev_start, svn_rev_end, commit_count, status, error_message,
             detected_at, completed_at
             FROM pr_sync_log ORDER BY id DESC LIMIT ?1",
        )?;
        let entries = stmt
            .query_map(params![limit], |row| {
                Ok(models::PrSyncEntry {
                    id: row.get(0)?,
                    pr_number: row.get(1)?,
                    pr_title: row.get(2)?,
                    pr_branch: row.get(3)?,
                    merge_sha: row.get(4)?,
                    merge_strategy: row.get(5)?,
                    svn_rev_start: row.get(6)?,
                    svn_rev_end: row.get(7)?,
                    commit_count: row.get(8)?,
                    status: row.get(9)?,
                    error_message: row.get(10)?,
                    detected_at: row.get(11)?,
                    completed_at: row.get(12)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Get the most recent completed PR sync timestamp.
    pub fn get_last_pr_sync_time(&self) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT completed_at FROM pr_sync_log WHERE status = 'completed'
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([], |row| row.get::<_, Option<String>>(0))?;
        match rows.next() {
            Some(Ok(val)) => Ok(val),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Count PR sync entries by status.
    pub fn count_pr_syncs_by_status(&self, status: &str) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pr_sync_log WHERE status = ?1",
            params![status],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    // -- import_progress ----------------------------------------------------

    /// Persist the current import progress to the singleton row in `import_progress`.
    ///
    /// Uses an upsert (INSERT OR REPLACE) so the row is created on the first
    /// call and updated on subsequent calls.
    pub fn persist_import_progress(
        &self,
        progress: &crate::import::ImportProgress,
    ) -> Result<(), DatabaseError> {
        let phase_str = match progress.phase {
            crate::import::ImportPhase::Idle => "idle",
            crate::import::ImportPhase::Connecting => "connecting",
            crate::import::ImportPhase::Importing => "importing",
            crate::import::ImportPhase::Verifying => "verifying",
            crate::import::ImportPhase::FinalPush => "final_push",
            crate::import::ImportPhase::Completed => "completed",
            crate::import::ImportPhase::Failed => "failed",
            crate::import::ImportPhase::Cancelled => "cancelled",
        };
        let errors_json = serde_json::to_string(&progress.errors).unwrap_or_else(|_| "[]".into());
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        conn.execute(
            "INSERT OR REPLACE INTO import_progress
             (id, phase, current_rev, total_revs, commits_created, batches_pushed,
              lfs_unique_count, files_skipped, errors_json, started_at, completed_at, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                phase_str,
                progress.current_rev,
                progress.total_revs,
                progress.commits_created as i64,
                progress.batches_pushed as i64,
                progress.lfs_unique_count as i64,
                progress.files_skipped as i64,
                errors_json,
                progress.started_at,
                progress.completed_at,
                now,
            ],
        )?;
        debug!("persisted import_progress (phase={})", phase_str);
        Ok(())
    }

    /// Load the persisted import progress from the singleton row, if it exists.
    ///
    /// Note: `log_lines` are NOT restored (too large); only structural progress
    /// data is loaded.
    pub fn load_import_progress(
        &self,
    ) -> Result<Option<crate::import::ImportProgress>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT phase, current_rev, total_revs, commits_created, batches_pushed,
                    lfs_unique_count, files_skipped, errors_json, started_at, completed_at
             FROM import_progress WHERE id = 1",
        )?;
        let mut rows = stmt.query_map([], |row| {
            let phase_str: String = row.get(0)?;
            let current_rev: i64 = row.get(1)?;
            let total_revs: i64 = row.get(2)?;
            let commits_created: i64 = row.get(3)?;
            let batches_pushed: i64 = row.get(4)?;
            let lfs_unique_count: i64 = row.get(5)?;
            let files_skipped: i64 = row.get(6)?;
            let errors_json: String = row.get(7)?;
            let started_at: Option<String> = row.get(8)?;
            let completed_at: Option<String> = row.get(9)?;
            Ok((
                phase_str,
                current_rev,
                total_revs,
                commits_created,
                batches_pushed,
                lfs_unique_count,
                files_skipped,
                errors_json,
                started_at,
                completed_at,
            ))
        })?;

        match rows.next() {
            Some(Ok((
                phase_str,
                current_rev,
                total_revs,
                commits_created,
                batches_pushed,
                lfs_unique_count,
                files_skipped,
                errors_json,
                started_at,
                completed_at,
            ))) => {
                let phase = match phase_str.as_str() {
                    "idle" => crate::import::ImportPhase::Idle,
                    "connecting" => crate::import::ImportPhase::Connecting,
                    "importing" => crate::import::ImportPhase::Importing,
                    "verifying" => crate::import::ImportPhase::Verifying,
                    "final_push" => crate::import::ImportPhase::FinalPush,
                    "completed" => crate::import::ImportPhase::Completed,
                    "failed" => crate::import::ImportPhase::Failed,
                    "cancelled" => crate::import::ImportPhase::Cancelled,
                    _ => crate::import::ImportPhase::Idle,
                };
                let errors: Vec<String> = serde_json::from_str(&errors_json).unwrap_or_default();
                let progress = crate::import::ImportProgress {
                    phase,
                    current_rev,
                    total_revs,
                    commits_created: commits_created as u64,
                    batches_pushed: batches_pushed as u64,
                    lfs_unique_count: lfs_unique_count as u64,
                    files_skipped: files_skipped as u64,
                    errors,
                    started_at,
                    completed_at,
                    ..Default::default()
                };
                Ok(Some(progress))
            }
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    // -- users ---------------------------------------------------------------

    /// Count total users in the database.
    pub fn count_users(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Insert a new user.
    pub fn insert_user(&self, user: &models::User) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO users (id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                user.id,
                user.username,
                user.display_name,
                user.email,
                user.password_hash,
                user.role,
                user.enabled as i32,
                user.created_at,
                user.updated_at,
                user.auth_source.as_str(),
            ],
        )?;
        debug!(id = %user.id, username = %user.username, "inserted user");
        Ok(())
    }

    /// Get a user by ID.
    pub fn get_user(&self, id: &str) -> Result<Option<models::User>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source
             FROM users WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], user_from_row)?;
        match rows.next() {
            Some(Ok(user)) => Ok(Some(user)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Get a user by username.
    pub fn get_user_by_username(
        &self,
        username: &str,
    ) -> Result<Option<models::User>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source
             FROM users WHERE username = ?1",
        )?;
        let mut rows = stmt.query_map(params![username], user_from_row)?;
        match rows.next() {
            Some(Ok(user)) => Ok(Some(user)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Get the local account for a login name without regard to case.
    ///
    /// Directory names are case-insensitive, so `Alice` and `alice` are one
    /// person and must reach one row. When rows that differ only by case
    /// already exist, nothing is merged: the row spelled exactly as typed
    /// wins, otherwise the oldest one (then the lowest id).
    pub fn get_user_by_username_ignore_case(
        &self,
        username: &str,
    ) -> Result<Option<models::User>, DatabaseError> {
        let conn = self.conn();
        // SQLite's lower() folds ASCII only. New LDAP rows store the fully
        // lower-cased name, so that spelling is matched as well.
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source
             FROM users
             WHERE lower(username) = lower(?1) OR username = ?2
             ORDER BY (username = ?1) DESC, created_at ASC, id ASC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![username, username.to_lowercase()], user_from_row)?;
        match rows.next() {
            Some(Ok(user)) => Ok(Some(user)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// List all users.
    pub fn list_users(&self) -> Result<Vec<models::User>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source
             FROM users ORDER BY username",
        )?;
        let entries = stmt
            .query_map([], user_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// How many enabled administrators sign in with a local password.
    pub fn count_enabled_local_admins(&self) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users
             WHERE role = 'admin' AND enabled = 1 AND auth_source = 'local'",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// The directory said it has these names (the typed one, and the names
    /// its entry holds): make every local account with one of them, in any
    /// letter case, a directory account, in one transaction, and end that
    /// account's sessions.
    ///
    /// One exception keeps a way in while the directory is down: an
    /// automatic change never takes the last enabled local administrator.
    /// That account stays local and is returned in `kept`. The rule is the
    /// guarded statement every change of an account's access uses
    /// ([`LEAVES_A_LOCAL_ADMINISTRATOR_SQL`]).
    pub fn mark_directory_names(&self, names: &[&str]) -> Result<DirectoryNameMark, DatabaseError> {
        let folded: Vec<String> = names
            .iter()
            .map(|name| name.to_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        let now = Utc::now().to_rfc3339();
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates: Vec<models::User> = {
            let mut stmt = tx.prepare(
                "SELECT id, username, display_name, email, password_hash, role, enabled, created_at, updated_at, auth_source
                 FROM users WHERE auth_source = 'local' ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], user_from_row)?;
            let mut matching = Vec::new();
            for user in rows {
                let user = user?;
                if folded.contains(&user.username.to_lowercase()) {
                    matching.push(user);
                }
            }
            matching
        };
        let mut mark = DirectoryNameMark::default();
        for user in candidates {
            let changed = tx.execute(
                &format!(
                    "UPDATE users SET auth_source = 'ldap', updated_at = ?1
                     WHERE id = ?2 AND auth_source = 'local'
                       AND (NOT (role = 'admin' AND enabled = 1) OR {LEAVES_A_LOCAL_ADMINISTRATOR_SQL})"
                ),
                params![now, user.id],
            )?;
            if changed == 0 {
                mark.kept.push(user);
                continue;
            }
            tx.execute("DELETE FROM sessions WHERE user_id = ?1", [&user.id])?;
            mark.changed.push(user);
        }
        tx.commit()?;
        Ok(mark)
    }

    /// [`Self::mark_directory_names`] for one name.
    pub fn mark_directory_name(&self, name: &str) -> Result<DirectoryNameMark, DatabaseError> {
        self.mark_directory_names(&[name])
    }

    /// Change an account's role, enabled flag, sign-in source and password
    /// hash, each only when given, in one guarded statement.
    ///
    /// The change is refused, and nothing is written, when the account is an
    /// enabled local administrator now, would not be one afterwards, and no
    /// other enabled local administrator exists: without one, nobody can
    /// sign in while the directory is down, or at all while directory
    /// sign-in is off. The check and the write are one statement, so two
    /// administrators demoting each other at once cannot both succeed.
    ///
    /// An account that is disabled or becomes a directory account loses its
    /// sessions.
    pub fn set_user_access(
        &self,
        id: &str,
        update: &AccessUpdate<'_>,
    ) -> Result<AccessChange, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let source = update.source.map(models::AuthSource::as_str);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row("SELECT auth_source FROM users WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(previous) = previous else {
            return Err(DatabaseError::NotFound {
                entity: "user".into(),
                id: id.into(),
            });
        };
        let previous = models::AuthSource::parse(&previous).unwrap_or_default();
        let changed = tx.execute(
            &format!(
                "UPDATE users SET role = COALESCE(?2, role), enabled = COALESCE(?3, enabled),
                        auth_source = COALESCE(?4, auth_source),
                        password_hash = COALESCE(?5, password_hash), updated_at = ?6
                 WHERE id = ?1
                   AND ((COALESCE(?2, role) = 'admin' AND COALESCE(?3, enabled) = 1
                         AND COALESCE(?4, auth_source) = 'local')
                     OR NOT (role = 'admin' AND enabled = 1 AND auth_source = 'local')
                     OR {LEAVES_A_LOCAL_ADMINISTRATOR_SQL})"
            ),
            params![
                id,
                update.role,
                update.enabled.map(i32::from),
                source,
                update.password_hash,
                now
            ],
        )?;
        if changed == 0 {
            return Ok(AccessChange::LastLocalAdministrator);
        }
        let current = update.source.unwrap_or(previous);
        // A disabled account, and one whose local password no longer signs
        // it in, keeps no session.
        if update.enabled == Some(false)
            || (previous == models::AuthSource::Local && current == models::AuthSource::Ldap)
        {
            tx.execute("DELETE FROM sessions WHERE user_id = ?1", [id])?;
        }
        tx.commit()?;
        debug!(id, source = current.as_str(), "set user access");
        Ok(AccessChange::Applied { previous, current })
    }

    /// Update an account's display name and email only.
    pub fn update_user_profile(
        &self,
        id: &str,
        display_name: &str,
        email: &str,
    ) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE users SET display_name = ?1, email = ?2, updated_at = ?3 WHERE id = ?4",
            params![display_name, email, now, id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "user".into(),
                id: id.into(),
            });
        }
        Ok(())
    }

    /// Update a user's password hash.
    pub fn update_user_password(&self, id: &str, password_hash: &str) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE id = ?3",
            params![password_hash, now, id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "user".into(),
                id: id.into(),
            });
        }
        debug!(id, "updated user password");
        Ok(())
    }

    // -- user_credentials ----------------------------------------------------

    /// Insert a new user credential.
    pub fn insert_user_credential(
        &self,
        cred: &models::UserCredential,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO user_credentials (id, user_id, service, server_url, username, encrypted_value, nonce, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(user_id, service, server_url) DO UPDATE SET
                username = excluded.username,
                encrypted_value = excluded.encrypted_value,
                nonce = excluded.nonce,
                updated_at = excluded.updated_at",
            params![
                cred.id,
                cred.user_id,
                cred.service,
                cred.server_url,
                cred.username,
                cred.encrypted_value,
                cred.nonce,
                cred.created_at,
                cred.updated_at,
            ],
        )?;
        debug!(id = %cred.id, user_id = %cred.user_id, service = %cred.service, "upserted user credential");
        Ok(())
    }

    /// List credentials for a user (summaries only — encrypted values excluded from display).
    pub fn list_user_credentials(
        &self,
        user_id: &str,
    ) -> Result<Vec<models::UserCredential>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, service, server_url, username, encrypted_value, nonce, created_at, updated_at
             FROM user_credentials WHERE user_id = ?1 ORDER BY service, server_url",
        )?;
        let entries = stmt
            .query_map(params![user_id], |row| {
                Ok(models::UserCredential {
                    id: row.get(0)?,
                    user_id: row.get(1)?,
                    service: row.get(2)?,
                    server_url: row.get(3)?,
                    username: row.get(4)?,
                    encrypted_value: row.get(5)?,
                    nonce: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Get a specific credential by ID.
    pub fn get_user_credential(
        &self,
        cred_id: &str,
    ) -> Result<Option<models::UserCredential>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, service, server_url, username, encrypted_value, nonce, created_at, updated_at
             FROM user_credentials WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![cred_id], |row| {
            Ok(models::UserCredential {
                id: row.get(0)?,
                user_id: row.get(1)?,
                service: row.get(2)?,
                server_url: row.get(3)?,
                username: row.get(4)?,
                encrypted_value: row.get(5)?,
                nonce: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        match rows.next() {
            Some(Ok(cred)) => Ok(Some(cred)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Delete a credential by ID.
    pub fn delete_user_credential(&self, cred_id: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM user_credentials WHERE id = ?1",
            params![cred_id],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "user_credential".into(),
                id: cred_id.into(),
            });
        }
        debug!(cred_id, "deleted user credential");
        Ok(())
    }

    // -- sessions ------------------------------------------------------------

    /// Insert a new session.
    pub fn insert_session(&self, session: &models::Session) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO sessions (token, user_id, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                session.token,
                session.user_id,
                session.expires_at,
                session.created_at,
            ],
        )?;
        debug!(user_id = %session.user_id, "inserted session");
        Ok(())
    }

    /// Get a session by token (only if not expired).
    pub fn get_session(&self, token: &str) -> Result<Option<models::Session>, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT token, user_id, expires_at, created_at
             FROM sessions WHERE token = ?1 AND expires_at > ?2",
        )?;
        let mut rows = stmt.query_map(params![token, now], |row| {
            Ok(models::Session {
                token: row.get(0)?,
                user_id: row.get(1)?,
                expires_at: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        match rows.next() {
            Some(Ok(session)) => Ok(Some(session)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// [`Self::get_session`], only while its account exists and is enabled.
    pub fn get_active_session(
        &self,
        token: &str,
    ) -> Result<Option<models::Session>, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let session = conn
            .query_row(
                "SELECT s.token, s.user_id, s.expires_at, s.created_at
                 FROM sessions s JOIN users u ON u.id = s.user_id
                 WHERE s.token = ?1 AND s.expires_at > ?2 AND u.enabled = 1",
                params![token, now],
                |row| {
                    Ok(models::Session {
                        token: row.get(0)?,
                        user_id: row.get(1)?,
                        expires_at: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(session)
    }

    /// Delete a session by token (logout).
    pub fn delete_session(&self, token: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute("DELETE FROM sessions WHERE token = ?1", params![token])?;
        debug!("deleted session");
        Ok(())
    }

    /// Prune expired sessions.
    pub fn prune_expired_sessions(&self) -> Result<usize, DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let deleted = conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now])?;
        if deleted > 0 {
            debug!(deleted, "pruned expired sessions");
        }
        Ok(deleted)
    }

    // -- LDAP configuration -------------------------------------------------

    /// Check whether LDAP authentication is enabled.
    pub fn is_ldap_enabled(&self) -> Result<bool, DatabaseError> {
        Ok(self.get_state("ldap_enabled")?.as_deref() == Some("true"))
    }

    /// Load LDAP configuration from the `kv_state` table.
    /// Returns `None` if LDAP has not been configured.
    pub fn load_ldap_config(&self) -> Result<Option<crate::ldap_auth::LdapConfig>, DatabaseError> {
        let url = match self.get_state("ldap_url")? {
            Some(u) if !u.is_empty() => u,
            _ => return Ok(None),
        };

        let base_dn = self.get_state("ldap_base_dn")?.unwrap_or_default();
        let search_filter = self
            .get_state("ldap_search_filter")?
            .unwrap_or_else(|| "(&(objectClass=user)(name={0}))".to_string());
        let display_name_attr = self
            .get_state("ldap_display_name_attr")?
            .unwrap_or_else(|| "displayname".to_string());
        let email_attr = self
            .get_state("ldap_email_attr")?
            .unwrap_or_else(|| "mail".to_string());
        let group_attr = self
            .get_state("ldap_group_attr")?
            .unwrap_or_else(|| "memberOf".to_string());
        let bind_dn = self.get_state("ldap_bind_dn")?.filter(|s| !s.is_empty());

        // Decrypt bind password if stored.
        let bind_password = if let Some(enc_pw) = self.get_state("ldap_bind_password")? {
            if enc_pw.is_empty() {
                None
            } else if let Some(nonce) = self.get_state("ldap_bind_password_nonce")? {
                match crate::crypto::get_or_create_encryption_key(self) {
                    Ok(key) => crate::crypto::decrypt_credential(&enc_pw, &nonce, &key).ok(),
                    Err(_) => None,
                }
            } else {
                None
            }
        } else {
            None
        };

        let tls_verify = self
            .get_state("ldap_tls_verify")?
            .map(|v| v != "false")
            .unwrap_or(true);

        Ok(Some(crate::ldap_auth::LdapConfig {
            url,
            base_dn,
            search_filter,
            display_name_attr,
            email_attr,
            group_attr,
            bind_dn,
            bind_password,
            tls_verify,
        }))
    }

    /// Save LDAP configuration to the `kv_state` table.
    /// The bind password is encrypted before storage.
    pub fn save_ldap_config(
        &self,
        config: &crate::ldap_auth::LdapConfig,
        enabled: bool,
    ) -> Result<(), DatabaseError> {
        self.set_state("ldap_enabled", if enabled { "true" } else { "false" })?;
        self.set_state("ldap_url", &config.url)?;
        self.set_state("ldap_base_dn", &config.base_dn)?;
        self.set_state("ldap_search_filter", &config.search_filter)?;
        self.set_state("ldap_display_name_attr", &config.display_name_attr)?;
        self.set_state("ldap_email_attr", &config.email_attr)?;
        self.set_state("ldap_group_attr", &config.group_attr)?;
        self.set_state("ldap_bind_dn", config.bind_dn.as_deref().unwrap_or(""))?;

        // Encrypt and store bind password.
        if let Some(ref pw) = config.bind_password {
            if !pw.is_empty() {
                let key = crate::crypto::get_or_create_encryption_key(self)
                    .map_err(|e| DatabaseError::Other(format!("encryption key error: {}", e)))?;
                let (encrypted, nonce) = crate::crypto::encrypt_credential(pw, &key)
                    .map_err(|e| DatabaseError::Other(format!("encryption error: {}", e)))?;
                self.set_state("ldap_bind_password", &encrypted)?;
                self.set_state("ldap_bind_password_nonce", &nonce)?;
            }
        } else {
            self.set_state("ldap_bind_password", "")?;
            self.set_state("ldap_bind_password_nonce", "")?;
        }

        self.set_state(
            "ldap_tls_verify",
            if config.tls_verify { "true" } else { "false" },
        )?;

        Ok(())
    }

    // -- repositories -------------------------------------------------------

    /// Insert a new repository.
    pub fn insert_repository(&self, repo: &models::Repository) -> Result<(), DatabaseError> {
        let held_conn = self.conn();
        let conn = rusqlite::Transaction::new_unchecked(
            &held_conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        Self::insert_repository_tx(&conn, repo)?;
        conn.commit()?;
        debug!(id = %repo.id, name = %repo.name, "inserted repository");
        Ok(())
    }

    fn insert_repository_tx(
        conn: &rusqlite::Connection,
        repo: &models::Repository,
    ) -> Result<(), DatabaseError> {
        super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None)?;
        if super::managed_remove::new_work_blocked(conn, &repo.id)? {
            return Err(DatabaseError::Other(
                "stale job cannot recreate a removed repository".into(),
            ));
        }
        if let Some(parent_id) = &repo.parent_id {
            if super::managed_remove::new_work_blocked(conn, parent_id)? {
                return Err(DatabaseError::Other(
                    "parent removal blocks a new child registration".into(),
                ));
            }
        }
        let scope_uuid = crate::db::repo_scope_identity::new_scope_uuid();
        conn.execute(
            "INSERT INTO repositories (id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url, scope_uuid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29)",
            params![
                repo.id,
                repo.name,
                repo.svn_url,
                repo.svn_branch,
                repo.svn_username,
                repo.git_provider,
                repo.git_api_url,
                repo.git_repo,
                repo.git_branch,
                repo.sync_mode,
                repo.poll_interval_secs,
                repo.lfs_threshold_mb,
                repo.auto_merge as i32,
                repo.enabled as i32,
                repo.created_by,
                repo.created_at,
                repo.updated_at,
                repo.last_svn_rev,
                repo.last_git_sha,
                repo.last_sync_at,
                repo.sync_status,
                repo.total_syncs,
                repo.total_errors,
                repo.parent_id,
                repo.allowed_paths,
                repo.blocked_patterns,
                repo.consecutive_errors,
                repo.teams_webhook_url,
                scope_uuid,
            ],
        )?;
        let repo_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM repositories", [], |row| row.get(0))?;
        if repo_count > 1 {
            crate::db::repo_scope_identity::revoke_legacy_repo_id_kv_reads(conn)?;
        }
        Ok(())
    }

    /// Get a repository by ID.
    pub fn get_repository(&self, id: &str) -> Result<Option<models::Repository>, DatabaseError> {
        Self::get_repository_tx(&self.conn(), id)
    }

    fn get_repository_tx(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> Result<Option<models::Repository>, DatabaseError> {
        let mut stmt = conn.prepare(
            "SELECT id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url
             FROM repositories WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], |row| {
            Ok(models::Repository {
                id: row.get(0)?,
                name: row.get(1)?,
                svn_url: row.get(2)?,
                svn_branch: row.get(3)?,
                svn_username: row.get(4)?,
                git_provider: row.get(5)?,
                git_api_url: row.get(6)?,
                git_repo: row.get(7)?,
                git_branch: row.get(8)?,
                sync_mode: row.get(9)?,
                poll_interval_secs: row.get(10)?,
                lfs_threshold_mb: row.get(11)?,
                auto_merge: row.get::<_, i32>(12)? != 0,
                enabled: row.get::<_, i32>(13)? != 0,
                created_by: row.get(14)?,
                parent_id: row.get(23)?,
                allowed_paths: row.get(24)?,
                blocked_patterns: row.get(25)?,
                consecutive_errors: row.get(26)?,
                teams_webhook_url: row.get(27)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
                last_svn_rev: row.get(17)?,
                last_git_sha: row.get(18)?,
                last_sync_at: row.get(19)?,
                sync_status: row.get(20)?,
                total_syncs: row.get(21)?,
                total_errors: row.get(22)?,
            })
        })?;
        match rows.next() {
            Some(Ok(repo)) => Ok(Some(repo)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// The earliest registered root pair (no parent), by insertion order.
    /// Unlike name order, a rename does not change it and a child branch
    /// pair is never chosen.
    pub fn earliest_root_repository(&self) -> Result<Option<models::Repository>, DatabaseError> {
        let conn = self.conn();
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM repositories WHERE parent_id IS NULL ORDER BY rowid LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => Self::get_repository_tx(&conn, &id),
            None => Ok(None),
        }
    }

    /// List all repositories ordered by name.
    pub fn list_repositories(&self) -> Result<Vec<models::Repository>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url
             FROM repositories ORDER BY name",
        )?;
        let entries = stmt
            .query_map([], |row| {
                Ok(models::Repository {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    svn_url: row.get(2)?,
                    svn_branch: row.get(3)?,
                    svn_username: row.get(4)?,
                    git_provider: row.get(5)?,
                    git_api_url: row.get(6)?,
                    git_repo: row.get(7)?,
                    git_branch: row.get(8)?,
                    sync_mode: row.get(9)?,
                    poll_interval_secs: row.get(10)?,
                    lfs_threshold_mb: row.get(11)?,
                    auto_merge: row.get::<_, i32>(12)? != 0,
                    enabled: row.get::<_, i32>(13)? != 0,
                    created_by: row.get(14)?,
                    parent_id: row.get(23)?,
                    allowed_paths: row.get(24)?,
                    blocked_patterns: row.get(25)?,
                    consecutive_errors: row.get(26)?,
                    teams_webhook_url: row.get(27)?,
                    created_at: row.get(15)?,
                    updated_at: row.get(16)?,
                    last_svn_rev: row.get(17)?,
                    last_git_sha: row.get(18)?,
                    last_sync_at: row.get(19)?,
                    sync_status: row.get(20)?,
                    total_syncs: row.get(21)?,
                    total_errors: row.get(22)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// List child repositories (branch pairs) for a given parent.
    pub fn list_child_repositories(
        &self,
        parent_id: &str,
    ) -> Result<Vec<models::Repository>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url
             FROM repositories WHERE parent_id = ?1 ORDER BY name",
        )?;
        let entries = stmt
            .query_map(params![parent_id], |row| {
                Ok(models::Repository {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    svn_url: row.get(2)?,
                    svn_branch: row.get(3)?,
                    svn_username: row.get(4)?,
                    git_provider: row.get(5)?,
                    git_api_url: row.get(6)?,
                    git_repo: row.get(7)?,
                    git_branch: row.get(8)?,
                    sync_mode: row.get(9)?,
                    poll_interval_secs: row.get(10)?,
                    lfs_threshold_mb: row.get(11)?,
                    auto_merge: row.get::<_, i32>(12)? != 0,
                    enabled: row.get::<_, i32>(13)? != 0,
                    created_by: row.get(14)?,
                    parent_id: row.get(23)?,
                    allowed_paths: row.get(24)?,
                    blocked_patterns: row.get(25)?,
                    consecutive_errors: row.get(26)?,
                    teams_webhook_url: row.get(27)?,
                    created_at: row.get(15)?,
                    updated_at: row.get(16)?,
                    last_svn_rev: row.get(17)?,
                    last_git_sha: row.get(18)?,
                    last_sync_at: row.get(19)?,
                    sync_status: row.get(20)?,
                    total_syncs: row.get(21)?,
                    total_errors: row.get(22)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Update a repository's configuration.
    pub fn update_repository(&self, repo: &models::Repository) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        Self::update_repository_tx(&tx, repo)?;
        tx.commit()?;
        debug!(id = %repo.id, name = %repo.name, "updated repository");
        Ok(())
    }

    fn update_repository_tx(
        tx: &rusqlite::Connection,
        repo: &models::Repository,
    ) -> Result<(), DatabaseError> {
        super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
            tx, &repo.id,
        )?;
        if super::managed_remove::new_work_blocked(tx, &repo.id)? {
            return Err(DatabaseError::Other(
                "repository removal is in progress or completed; refusing to rewrite the registration"
                    .into(),
            ));
        }
        let changed = tx.execute(
            "UPDATE repositories SET name = ?1, svn_url = ?2, svn_branch = ?3, svn_username = ?4, git_provider = ?5, git_api_url = ?6, git_repo = ?7, git_branch = ?8, sync_mode = ?9, poll_interval_secs = ?10, lfs_threshold_mb = ?11, auto_merge = ?12, enabled = ?13, updated_at = ?14, last_svn_rev = ?15, last_git_sha = ?16, last_sync_at = ?17, sync_status = ?18, total_syncs = ?19, total_errors = ?20, parent_id = ?21, allowed_paths = ?22, blocked_patterns = ?23, consecutive_errors = ?24, teams_webhook_url = ?25
             WHERE id = ?26",
            params![
                repo.name,
                repo.svn_url,
                repo.svn_branch,
                repo.svn_username,
                repo.git_provider,
                repo.git_api_url,
                repo.git_repo,
                repo.git_branch,
                repo.sync_mode,
                repo.poll_interval_secs,
                repo.lfs_threshold_mb,
                repo.auto_merge as i32,
                repo.enabled as i32,
                repo.updated_at,
                repo.last_svn_rev,
                repo.last_git_sha,
                repo.last_sync_at,
                repo.sync_status,
                repo.total_syncs,
                repo.total_errors,
                repo.parent_id,
                repo.allowed_paths,
                repo.blocked_patterns,
                repo.consecutive_errors,
                repo.teams_webhook_url,
                repo.id,
            ],
        )?;
        if changed == 0 {
            return Err(DatabaseError::NotFound {
                entity: "repository".into(),
                id: repo.id.clone(),
            });
        }
        Ok(())
    }

    /// Get the watermark (last_svn_rev, last_git_sha) for a repository.
    pub fn get_repo_watermark(&self, repo_id: &str) -> Result<(i64, String), DatabaseError> {
        let conn = self.conn();
        let result = conn.query_row(
            "SELECT last_svn_rev, last_git_sha FROM repositories WHERE id = ?1",
            params![repo_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        );
        match result {
            Ok(pair) => Ok(pair),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok((0, String::new())),
            Err(e) => Err(e.into()),
        }
    }

    /// Update repository watermark columns without minting scoped import KV.
    ///
    /// Used by migration and auto-detect recovery paths that must not write
    /// `last_svn_rev_<repo>` import-completion proof from global state.
    pub fn update_repo_watermark_columns_only(
        &self,
        repo_id: &str,
        svn_rev: i64,
        git_sha: &str,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        tx.execute(
            "UPDATE repositories SET last_svn_rev = ?1, last_git_sha = ?2, last_sync_at = datetime('now') WHERE id = ?3",
            params![svn_rev, git_sha, repo_id],
        )?;
        tx.commit()?;
        debug!(
            repo_id,
            svn_rev, git_sha, "updated repo watermark (columns only)"
        );
        Ok(())
    }

    /// Update the watermark for a repository after a successful sync.
    pub fn update_repo_watermark(
        &self,
        repo_id: &str,
        svn_rev: i64,
        git_sha: &str,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        tx.execute(
            "UPDATE repositories SET last_svn_rev = ?1, last_git_sha = ?2, last_sync_at = datetime('now') WHERE id = ?3",
            params![svn_rev, git_sha, repo_id],
        )?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO kv_state (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                format!("last_svn_rev_{repo_id}"),
                svn_rev.to_string(),
                now,
            ],
        )?;
        tx.commit()?;
        debug!(repo_id, svn_rev, git_sha, "updated repo watermark");
        Ok(())
    }

    /// Advance only the SVN revision watermark for a repository (no git SHA change).
    /// Used when skipping metadata-only SVN revisions that produce no git commit.
    pub fn advance_svn_watermark(&self, repo_id: &str, svn_rev: i64) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        require_mutable_pair(&tx, repo_id)?;
        super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(&tx, repo_id)?;
        tx.execute(
            "UPDATE repositories SET last_svn_rev = MAX(last_svn_rev, ?1) WHERE id = ?2",
            params![svn_rev, repo_id],
        )?;
        let source_key = super::lineage_checkpoints::svn_source_key(svn_rev);
        super::lineage_checkpoints::try_persist_directional_checkpoint_tx(
            &tx,
            repo_id,
            super::lineage_checkpoints::MappingWrite {
                direction: super::lineage_checkpoints::CheckpointDirection::SvnToGit,
                source_key: &source_key,
                outcome: super::lineage_checkpoints::MappingOutcome::IntentionallyFilteredNoTarget,
                target_git_sha: None,
                target_svn_rev: None,
                reason: Some("metadata-only skip"),
                policy_snapshot: None,
            },
        )?;
        tx.commit()?;
        debug!(
            repo_id,
            svn_rev, "advanced SVN watermark (metadata-only skip)"
        );
        Ok(())
    }

    /// Update the sync status for a repository.
    pub fn update_repo_sync_status(
        &self,
        repo_id: &str,
        status: &str,
    ) -> Result<(), DatabaseError> {
        self.immediate_transaction(|tx| {
            require_mutable_pair(tx, repo_id)?;
            tx.execute(
                "UPDATE repositories SET sync_status = ?1 WHERE id = ?2",
                params![status, repo_id],
            )?;
            Ok(())
        })?;
        debug!(repo_id, status, "updated repo sync status");
        Ok(())
    }

    /// Increment the total_syncs counter for a repository.
    pub fn increment_repo_sync_count(&self, repo_id: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let conn = super::write_transaction(&conn)?;
        require_mutable_pair(&conn, repo_id)?;
        conn.execute(
            "UPDATE repositories SET total_syncs = total_syncs + 1 WHERE id = ?1",
            params![repo_id],
        )?;
        debug!(repo_id, "incremented repo sync count");
        conn.commit()?;
        Ok(())
    }

    /// Increment the total_errors counter for a repository.
    pub fn increment_repo_error_count(&self, repo_id: &str) -> Result<(), DatabaseError> {
        self.immediate_transaction(|tx| {
            require_mutable_pair(tx, repo_id)?;
            tx.execute(
                "UPDATE repositories SET total_errors = total_errors + 1 WHERE id = ?1",
                params![repo_id],
            )?;
            Ok(())
        })?;
        debug!(repo_id, "incremented repo error count");
        Ok(())
    }

    /// Delete a repository by ID.
    /// Walk the `parent_id` chain from a given repo upward and return the list
    /// of ancestors: `[parent, grandparent, ..., root]`.  Includes a cycle
    /// guard and a hard depth limit of 4.
    pub fn resolve_ancestor_chain(
        &self,
        repo_id: &str,
    ) -> Result<Vec<models::Repository>, DatabaseError> {
        let mut chain = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current_pid = self.get_repository(repo_id)?.and_then(|r| r.parent_id);
        while let Some(pid) = current_pid {
            if !visited.insert(pid.clone()) {
                break; // cycle guard
            }
            if chain.len() >= 4 {
                break; // depth limit
            }
            let ancestor = self
                .get_repository(&pid)?
                .ok_or_else(|| DatabaseError::NotFound {
                    entity: "repository".into(),
                    id: pid.clone(),
                })?;
            current_pid = ancestor.parent_id.clone();
            chain.push(ancestor);
        }
        Ok(chain)
    }

    /// Resolve a credential (e.g. `secret_svn_password`) by walking the
    /// parent chain: repo → parent → grandparent → … → global.
    ///
    /// An explicit per-repo key with an empty value is treated as revocation:
    /// the chain stops and no broader key is consulted.
    pub fn resolve_credential_chain(&self, repo_id: &str, key_prefix: &str) -> Option<String> {
        self.resolve_credential_chain_state(repo_id, key_prefix)
            .value
    }

    /// Like [`Self::resolve_credential_chain`] but distinguishes explicit
    /// revocation, inheritance, global fallback, absence, and read failure.
    pub fn resolve_credential_chain_state(
        &self,
        repo_id: &str,
        key_prefix: &str,
    ) -> CredentialChainState {
        match self.try_resolve_credential_chain_state(repo_id, key_prefix) {
            Ok(state) => state,
            Err(_) => CredentialChainState::read_failure(),
        }
    }

    /// Fallible scoped resolver shared by preparation, reload, and commands.
    pub fn try_resolve_credential_chain_state(
        &self,
        repo_id: &str,
        key_prefix: &str,
    ) -> Result<CredentialChainState, DatabaseError> {
        let repo_key = format!("{}_{}", key_prefix, repo_id);
        match self.get_state(&repo_key)? {
            Some(val) if val.is_empty() => return Ok(CredentialChainState::revoked()),
            Some(val) => return Ok(CredentialChainState::resolved(val)),
            None => {}
        }
        let mut pid = match self.get_repository(repo_id)? {
            Some(repo) => repo.parent_id,
            None => None,
        };
        let mut visited = std::collections::HashSet::new();
        while let Some(current_pid) = pid {
            if !visited.insert(current_pid.clone()) {
                break;
            }
            let ancestor_key = format!("{}_{}", key_prefix, current_pid);
            match self.get_state(&ancestor_key)? {
                Some(val) if val.is_empty() => return Ok(CredentialChainState::revoked()),
                Some(val) => return Ok(CredentialChainState::inherited(val)),
                None => {}
            }
            pid = self.get_repository(&current_pid)?.and_then(|r| r.parent_id);
        }
        match self.get_state(key_prefix)? {
            Some(val) if !val.is_empty() => Ok(CredentialChainState::global(val)),
            Some(_) | None => Ok(CredentialChainState::not_found()),
        }
    }

    /// Recursively collect all descendant repository IDs for a given repo.
    pub fn list_all_descendants(&self, repo_id: &str) -> Result<Vec<String>, DatabaseError> {
        let mut result = Vec::new();
        let mut stack = vec![repo_id.to_string()];
        while let Some(current_id) = stack.pop() {
            let children = self.list_child_repositories(&current_id)?;
            for child in children {
                result.push(child.id.clone());
                stack.push(child.id);
            }
        }
        Ok(result)
    }

    pub fn delete_repository(&self, id: &str) -> Result<(), DatabaseError> {
        self.transaction(|conn| {
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                conn, id,
            )?;
            crate::db::repo_scope_identity::ensure_repository_removal_ready(conn)?;
            crate::db::repo_scope_identity::delete_repository_registration_row(conn, id)?;
            Ok(())
        })?;
        debug!(id, "deleted repository");
        Ok(())
    }

    /// Clear all sync data (commit_map, sync_records, audit_log, conflicts,
    /// watermarks, import_progress, etc.) while preserving repository config,
    /// users, sessions, and credentials.
    pub fn clear_sync_data(&self) -> Result<(), DatabaseError> {
        let repo_ids: Vec<String> = self
            .list_repositories()?
            .into_iter()
            .map(|repo| repo.id)
            .collect();
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            super::pair_refresh_operations::require_no_pair_refresh_hold(&conn, None)?;
            if !archived_repository_ids(&conn)?.is_empty() {
                return Err(DatabaseError::Other(
                    "sync-data reset is blocked while archived branch-pair evidence is retained"
                        .into(),
                ));
            }
            conn.execute_batch(
                "DELETE FROM commit_map;
             DELETE FROM sync_records;
             DELETE FROM audit_log;
             DELETE FROM conflicts;
             DELETE FROM watermarks;
             DELETE FROM pr_sync_log;
             DELETE FROM import_progress;
             DELETE FROM sync_state;
             DELETE FROM kv_state WHERE key LIKE 'last_%' OR key LIKE 'sync_%';",
            )?;
            for repo_id in &repo_ids {
                crate::echo_receipt_scope::bump_repo_echo_generation_tx(None, &conn, repo_id)?;
            }
            crate::echo_receipt_scope::bump_repo_echo_generation_tx(
                None,
                &conn,
                crate::db::personal_scope::PERSONAL_SCOPE_KEY,
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                info!("cleared all sync data from database");
                Ok(())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    // -- maintenance / retention -----------------------------------------------

    /// Prune old audit and non-applied sync diagnostics. Applied mappings are
    /// retained while the legacy checkpoint reader relies on them.
    pub fn run_maintenance(&self, retention_days: u32) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let conn = super::write_transaction(&conn)?;
        let cutoff = format!("-{} days", retention_days);
        let archived = archived_repository_ids(&conn)?;
        // Bind IDs, never interpolate them. NULL/global diagnostics remain eligible.
        let preservation = if archived.is_empty() {
            String::new()
        } else {
            format!(
                " AND (repo_id IS NULL OR repo_id NOT IN ({}))",
                vec!["?"; archived.len()].join(",")
            )
        };
        let values = std::iter::once(cutoff.as_str())
            .chain(archived.iter().map(String::as_str))
            .collect::<Vec<_>>();

        let audit_deleted: usize = conn.execute(
            &format!("DELETE FROM audit_log WHERE created_at < datetime('now', ?1){preservation}"),
            rusqlite::params_from_iter(values.iter()),
        )?;
        let sign_in_deleted: usize = conn.execute(
            "DELETE FROM sign_in_audit WHERE created_at < datetime('now', ?1)",
            [cutoff.as_str()],
        )?;
        // Applied mappings are checkpoint proof for existing installations.
        // They cannot be treated as expiring diagnostics while legacy readers
        // still consult them. Only non-applied diagnostic rows expire here.
        let sync_deleted: usize = conn.execute(
            &format!("DELETE FROM sync_records WHERE status <> 'applied' AND synced_at < datetime('now', ?1){preservation}"),
            rusqlite::params_from_iter(values.iter()),
        )?;

        if audit_deleted > 0 || sign_in_deleted > 0 || sync_deleted > 0 {
            tracing::info!(
                audit_deleted,
                sign_in_deleted,
                sync_deleted,
                retention_days,
                "periodic maintenance: pruned old records"
            );
        }
        conn.commit()?;
        Ok(())
    }

    // -- encrypted_secrets ---------------------------------------------------

    /// Store an encrypted secret (ciphertext + nonce) in the encrypted_secrets table.
    pub fn store_encrypted_secret(
        &self,
        key: &str,
        ciphertext: &str,
        nonce: &str,
    ) -> Result<(), DatabaseError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        super::pair_refresh_operations::require_no_pair_refresh_state_mutation(&tx, key)?;
        tx.execute(
            "INSERT OR REPLACE INTO encrypted_secrets (key, ciphertext, nonce, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![key, ciphertext, nonce, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Retrieve an encrypted secret. Returns `(ciphertext, nonce)` if found.
    pub fn get_encrypted_secret(
        &self,
        key: &str,
    ) -> Result<Option<(String, String)>, DatabaseError> {
        let conn = self.conn();
        match conn.query_row(
            "SELECT ciphertext, nonce FROM encrypted_secrets WHERE key = ?1",
            params![key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ) {
            Ok(pair) => Ok(Some(pair)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete an encrypted secret by key.
    pub fn delete_secret(&self, key: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        super::pair_refresh_operations::require_no_pair_refresh_state_mutation(&tx, key)?;
        tx.execute("DELETE FROM encrypted_secrets WHERE key = ?1", params![key])?;
        tx.commit()?;
        Ok(())
    }

    /// Get a consolidated status summary in a single query to reduce mutex contention.
    pub fn get_status_summary(
        &self,
        _repo_id: Option<&str>,
    ) -> Result<StatusSummary, DatabaseError> {
        // Drop the connection guard before resolve_unscoped_sync_state: that helper
        // acquires the DB mutex again via list_repositories/get_state.
        let summary = {
            let conn = self.conn();
            conn.query_row(
                "SELECT
                    (SELECT value FROM kv_state WHERE key = 'last_sync_at') as last_sync_at,
                    (SELECT COUNT(*) FROM sync_records) as total_syncs,
                    (SELECT COUNT(*) FROM conflicts) as total_conflicts,
                    (SELECT COUNT(*) FROM conflicts WHERE status = 'active') as active_conflicts,
                    (SELECT COUNT(*) FROM audit_log WHERE success = 0 AND created_at > datetime('now', '-24 hours')) as recent_errors
                ",
                [],
                |row| {
                    Ok(StatusSummary {
                        sync_state: String::new(),
                        last_sync_at: row.get::<_, Option<String>>(0)?,
                        total_syncs: row.get(1)?,
                        total_conflicts: row.get(2)?,
                        active_conflicts: row.get(3)?,
                        recent_errors: row.get(4)?,
                    })
                },
            )?
        };
        let sync_state = crate::sync_status::resolve_unscoped_sync_state(self)?;
        Ok(StatusSummary {
            sync_state,
            ..summary
        })
    }
}

/// Consolidated status summary returned by `get_status_summary`.
#[derive(Debug, Clone)]
pub struct StatusSummary {
    pub sync_state: String,
    pub last_sync_at: Option<String>,
    pub total_syncs: i64,
    pub total_conflicts: i64,
    pub active_conflicts: i64,
    pub recent_errors: i64,
}

/// What [`Database::mark_directory_name`] did. Both lists hold the accounts
/// as they were before the change.
#[derive(Debug, Default)]
pub struct DirectoryNameMark {
    /// Local accounts that are directory accounts now.
    pub changed: Vec<models::User>,
    /// The last enabled local administrator, left local.
    pub kept: Vec<models::User>,
}

/// What [`Database::set_user_access`] changes; `None` keeps the stored value.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccessUpdate<'a> {
    pub role: Option<&'a str>,
    pub enabled: Option<bool>,
    pub source: Option<models::AuthSource>,
    pub password_hash: Option<&'a str>,
}

/// What [`Database::set_user_access`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessChange {
    /// Written. The sign-in source before and after the change.
    Applied {
        previous: models::AuthSource,
        current: models::AuthSource,
    },
    /// Refused: the account is the last enabled local administrator.
    LastLocalAdministrator,
}

/// SQL condition, inside a statement on one `users` row: another enabled
/// administrator signs in with a local password. Every change that can take
/// an enabled local administrator away carries it in its `WHERE`, so the
/// check and the change are one statement.
pub(crate) const LEAVES_A_LOCAL_ADMINISTRATOR_SQL: &str =
    "EXISTS (SELECT 1 FROM users other WHERE other.id <> users.id AND other.role = 'admin'
             AND other.enabled = 1 AND other.auth_source = 'local')";

/// Audit actions about who signed in and how (`login_*`, `ldap_*`): sign-in
/// refusals, local sign-ins beside the directory, sign-in source changes and
/// directory attribute choices. They name accounts and say which names the
/// directory has, so they are kept in `sign_in_audit`, which only
/// administrators read, and never take an id of `audit_log`.
pub fn is_sign_in_audit_action(action: &str) -> bool {
    action.starts_with("login_") || action.starts_with("ldap_")
}

/// One `users` row, in the column order every user query selects.
fn user_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<models::User> {
    let source: String = row.get(9)?;
    Ok(models::User {
        id: row.get(0)?,
        username: row.get(1)?,
        display_name: row.get(2)?,
        email: row.get(3)?,
        password_hash: row.get(4)?,
        role: row.get(5)?,
        enabled: row.get::<_, i32>(6)? != 0,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        auth_source: models::AuthSource::parse(&source).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                format!("unknown users.auth_source '{source}'").into(),
            )
        })?,
    })
}

/// Parse a datetime string, returning Utc::now() as a fallback if parsing fails.
fn parse_datetime(s: &str) -> DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn present_nullable_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    <Option<String> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// Partial administrator edit. Field presence and order are part of the save receipt payload.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct RepositorySettingsUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_updated_at: Option<String>,
    name: Option<String>,
    svn_url: Option<String>,
    svn_branch: Option<String>,
    svn_username: Option<String>,
    git_provider: Option<String>,
    git_api_url: Option<String>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    sync_mode: Option<String>,
    poll_interval_secs: Option<i64>,
    lfs_threshold_mb: Option<i64>,
    auto_merge: Option<bool>,
    enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable_string"
    )]
    pub allowed_paths: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable_string"
    )]
    pub blocked_patterns: Option<Option<String>>,
}

impl RepositorySettingsUpdate {
    /// The Git branch this edit sets, if it sets one.
    pub fn git_branch(&self) -> Option<&str> {
        self.git_branch.as_deref()
    }

    /// The SVN address this edit sets, if it sets one.
    pub fn svn_url(&self) -> Option<&str> {
        self.svn_url.as_deref()
    }

    /// The SVN branch this edit sets, if it sets one.
    pub fn svn_branch(&self) -> Option<&str> {
        self.svn_branch.as_deref()
    }

    /// The Git API address this edit sets, if it sets one.
    pub fn git_api_url(&self) -> Option<&str> {
        self.git_api_url.as_deref()
    }

    /// The Git repository name this edit sets, if it sets one.
    pub fn git_repo(&self) -> Option<&str> {
        self.git_repo.as_deref()
    }

    /// The LFS threshold in MB this edit sets, if it sets one.
    pub fn lfs_threshold_mb(&self) -> Option<i64> {
        self.lfs_threshold_mb
    }

    fn apply(self, existing: models::Repository) -> models::Repository {
        models::Repository {
            name: self.name.unwrap_or(existing.name),
            svn_url: self.svn_url.unwrap_or(existing.svn_url),
            svn_branch: self.svn_branch.unwrap_or(existing.svn_branch),
            svn_username: self.svn_username.unwrap_or(existing.svn_username),
            git_provider: self.git_provider.unwrap_or(existing.git_provider),
            git_api_url: self.git_api_url.unwrap_or(existing.git_api_url),
            git_repo: self.git_repo.unwrap_or(existing.git_repo),
            git_branch: self.git_branch.unwrap_or(existing.git_branch),
            sync_mode: self.sync_mode.unwrap_or(existing.sync_mode),
            poll_interval_secs: self
                .poll_interval_secs
                .unwrap_or(existing.poll_interval_secs),
            lfs_threshold_mb: self.lfs_threshold_mb.unwrap_or(existing.lfs_threshold_mb),
            auto_merge: self.auto_merge.unwrap_or(existing.auto_merge),
            enabled: self.enabled.unwrap_or(existing.enabled),
            allowed_paths: self.allowed_paths.unwrap_or(existing.allowed_paths),
            blocked_patterns: self.blocked_patterns.unwrap_or(existing.blocked_patterns),
            updated_at: Utc::now().to_rfc3339(),
            ..existing
        }
    }
}

// #115: request receipts belong to the same SQLite transaction as their effects.
// They are not execution permits and never contain credential plaintext.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositorySaveKind {
    Create,
    Configuration,
    Credentials,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositorySaveReceipt {
    pub version: u8,
    pub request_id: String,
    pub kind: RepositorySaveKind,
    pub repo_id: String,
    pub configuration_updated_at: String,
    pub credential_fields: Vec<String>,
    pub propagated_repositories: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositorySaveRecord {
    actor: String,
    receipt: RepositorySaveReceipt,
    scope_uuid: String,
    payload_mac: String,
}

#[derive(thiserror::Error, Debug)]
pub enum RepositorySaveError {
    #[error("invalid save request identity")]
    InvalidRequest,
    #[error("save request conflicts with a previous request or changed registration; no write was replayed")]
    Conflict,
    #[error("repository or save request not found")]
    NotFound,
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

const REPOSITORY_SAVE_KEY: &str = "repository-save:v1:mac-key";
const REPOSITORY_SAVE_PREFIX: &str = "repository-save:v1:request:";

fn repository_save_key(actor: &str, request_id: &str) -> Result<String, RepositorySaveError> {
    use sha2::{Digest, Sha256};
    if actor.is_empty()
        || uuid::Uuid::parse_str(request_id)
            .ok()
            .is_none_or(|id| id.to_string() != request_id)
    {
        return Err(RepositorySaveError::InvalidRequest);
    }
    let encoded = serde_json::to_vec(&(actor, request_id))
        .map_err(|e| DatabaseError::Other(e.to_string()))?;
    Ok(format!(
        "{REPOSITORY_SAVE_PREFIX}{}",
        hex::encode(Sha256::digest(encoded))
    ))
}

fn repository_save_record(
    tx: &rusqlite::Connection,
    actor: &str,
    request_id: &str,
) -> Result<Option<RepositorySaveRecord>, RepositorySaveError> {
    let key = repository_save_key(actor, request_id)?;
    let raw: Option<String> = tx
        .query_row("SELECT value FROM kv_state WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(DatabaseError::from)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let record: RepositorySaveRecord = serde_json::from_str(&raw)
        .map_err(|_| DatabaseError::Other("invalid repository save receipt".into()))?;
    if record.actor != actor
        || record.receipt.version != 1
        || record.receipt.request_id != request_id
        || hex::decode(&record.payload_mac)
            .ok()
            .is_none_or(|mac| mac.len() != 32)
    {
        return Err(DatabaseError::Other("invalid repository save receipt".into()).into());
    }
    let key: Option<String> = tx
        .query_row(
            "SELECT value FROM kv_state WHERE key=?1",
            [REPOSITORY_SAVE_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(DatabaseError::from)?;
    if key
        .as_ref()
        .and_then(|v| hex::decode(v).ok())
        .is_none_or(|v| v.len() != 32)
    {
        return Err(DatabaseError::Other(
            "repository save key is missing or invalid; receipts were preserved".into(),
        )
        .into());
    }
    let scope: Option<String> = tx
        .query_row(
            "SELECT scope_uuid FROM repositories WHERE id=?1",
            [&record.receipt.repo_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(DatabaseError::from)?;
    if scope.as_deref() != Some(&record.scope_uuid) {
        return Err(RepositorySaveError::Conflict);
    }
    Ok(Some(record))
}

fn repository_save_mac_key(tx: &rusqlite::Connection) -> Result<[u8; 32], DatabaseError> {
    use rand::RngCore;
    let existing: Option<String> = tx
        .query_row(
            "SELECT value FROM kv_state WHERE key=?1",
            [REPOSITORY_SAVE_KEY],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        return hex::decode(existing)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| DatabaseError::Other("invalid repository save key".into()));
    }
    let receipts: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM kv_state WHERE key LIKE 'repository-save:v1:request:%')",
        [],
        |r| r.get(0),
    )?;
    if receipts {
        return Err(DatabaseError::Other(
            "repository save key is missing; receipts were preserved".into(),
        ));
    }
    let mut key = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut key)
        .map_err(|e| DatabaseError::Other(format!("save key generation failed: {e}")))?;
    // Dedicated internal receipt key. Do not read/rotate the existing encryption key.
    tx.execute(
        "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)",
        params![
            REPOSITORY_SAVE_KEY,
            hex::encode(key),
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(key)
}

fn repository_payload_mac(
    key: &[u8],
    actor: &str,
    request_id: &str,
    kind: RepositorySaveKind,
    repo_id: Option<&str>,
    payload: &[u8],
) -> Result<hmac::Hmac<sha2::Sha256>, DatabaseError> {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key)
        .map_err(|_| DatabaseError::Other("invalid save MAC key".into()))?;
    mac.update(b"reposync/repository-save/payload/v1\0");
    let context = serde_json::to_vec(&(actor, request_id, kind, repo_id))
        .map_err(|e| DatabaseError::Other(e.to_string()))?;
    mac.update(&(context.len() as u64).to_be_bytes());
    mac.update(&context);
    mac.update(payload);
    Ok(mac)
}

impl Database {
    fn repository_save_once<F>(
        &self,
        actor: &str,
        request_id: &str,
        kind: RepositorySaveKind,
        repo_id: Option<&str>,
        payload: &[u8],
        effect: F,
    ) -> Result<RepositorySaveReceipt, RepositorySaveError>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<RepositorySaveReceipt, RepositorySaveError>,
    {
        use hmac::Mac;
        let storage_key = repository_save_key(actor, request_id)?;
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(DatabaseError::from)?;
        let prior = repository_save_record(&tx, actor, request_id)?;
        let key = repository_save_mac_key(&tx)?;
        let mac = repository_payload_mac(&key, actor, request_id, kind, repo_id, payload)?;
        if let Some(prior) = prior {
            if prior.receipt.kind != kind || repo_id.is_some_and(|id| id != prior.receipt.repo_id) {
                return Err(RepositorySaveError::Conflict);
            }
            let expected =
                hex::decode(&prior.payload_mac).map_err(|_| RepositorySaveError::Conflict)?;
            mac.verify_slice(&expected)
                .map_err(|_| RepositorySaveError::Conflict)?;
            // Known commit, not another write. Later settings/credentials stay untouched.
            tx.commit().map_err(DatabaseError::from)?;
            return Ok(prior.receipt);
        }
        let payload_mac = hex::encode(mac.finalize().into_bytes());
        let receipt = effect(&tx)?;
        let scope_uuid: String = tx
            .query_row(
                "SELECT scope_uuid FROM repositories WHERE id=?1",
                [&receipt.repo_id],
                |r| r.get(0),
            )
            .map_err(DatabaseError::from)?;
        let record = RepositorySaveRecord {
            actor: actor.into(),
            receipt: receipt.clone(),
            scope_uuid,
            payload_mac,
        };
        let value =
            serde_json::to_string(&record).map_err(|e| DatabaseError::Other(e.to_string()))?;
        tx.execute(
            "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)",
            params![storage_key, value, Utc::now().to_rfc3339()],
        )
        .map_err(DatabaseError::from)?;
        tx.commit().map_err(DatabaseError::from)?;
        Ok(receipt)
    }

    /// Read-only historical confirmation before optional mutation preflights. No key,
    /// registration or receipt is created, and matching never replays a prior effect.
    pub fn verified_repository_save_receipt(
        &self,
        actor: &str,
        request_id: &str,
        kind: RepositorySaveKind,
        repo_id: Option<&str>,
        payload: &[u8],
    ) -> Result<Option<RepositorySaveReceipt>, RepositorySaveError> {
        use hmac::Mac;
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(DatabaseError::from)?;
        let Some(record) = repository_save_record(&tx, actor, request_id)? else {
            return Ok(None);
        };
        if record.receipt.kind != kind || repo_id.is_some_and(|id| id != record.receipt.repo_id) {
            return Err(RepositorySaveError::Conflict);
        }
        // An existing receipt makes a missing key an error; the helper cannot rotate it.
        let key = repository_save_mac_key(&tx)?;
        let mac = repository_payload_mac(&key, actor, request_id, kind, repo_id, payload)?;
        mac.verify_slice(
            &hex::decode(&record.payload_mac).map_err(|_| RepositorySaveError::Conflict)?,
        )
        .map_err(|_| RepositorySaveError::Conflict)?;
        tx.commit().map_err(DatabaseError::from)?;
        Ok(Some(record.receipt))
    }

    pub fn repository_save_receipt(
        &self,
        actor: &str,
        request_id: &str,
    ) -> Result<Option<RepositorySaveReceipt>, RepositorySaveError> {
        Ok(repository_save_record(&self.conn(), actor, request_id)?.map(|r| r.receipt))
    }

    pub fn create_repository_once(
        &self,
        repo: &models::Repository,
        actor: &str,
        request_id: &str,
        payload: &[u8],
    ) -> Result<RepositorySaveReceipt, RepositorySaveError> {
        self.repository_save_once(
            actor,
            request_id,
            RepositorySaveKind::Create,
            None,
            payload,
            |tx| {
                Self::insert_repository_tx(tx, repo)?;
                Ok(RepositorySaveReceipt {
                    version: 1,
                    request_id: request_id.into(),
                    kind: RepositorySaveKind::Create,
                    repo_id: repo.id.clone(),
                    configuration_updated_at: repo.updated_at.clone(),
                    credential_fields: vec![],
                    propagated_repositories: 0,
                })
            },
        )
    }

    /// Apply only submitted settings to the current row after reserving the writer.
    pub fn save_repository_settings(
        &self,
        repo_id: &str,
        actor: &str,
        mut settings: RepositorySettingsUpdate,
        payload: &[u8],
    ) -> Result<(models::Repository, Option<RepositorySaveReceipt>), RepositorySaveError> {
        if let Some(request_id) = settings.save_request_id.take() {
            let expected_updated_at = settings.expected_updated_at.take();
            let receipt = self.save_configuration_once(
                repo_id,
                actor,
                &request_id,
                expected_updated_at.as_deref(),
                payload,
                |current| settings.apply(current),
            )?;
            let current = self
                .get_repository(repo_id)?
                .ok_or(RepositorySaveError::NotFound)?;
            return Ok((current, Some(receipt)));
        }

        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(DatabaseError::from)?;
        let updated =
            Self::edit_configuration_tx(&tx, repo_id, None, |current| settings.apply(current))?;
        tx.commit().map_err(DatabaseError::from)?;
        Ok((updated, None))
    }

    fn edit_configuration_tx(
        tx: &rusqlite::Connection,
        repo_id: &str,
        expected_updated_at: Option<&str>,
        edit: impl FnOnce(models::Repository) -> models::Repository,
    ) -> Result<models::Repository, RepositorySaveError> {
        super::managed_remove::require_import_released(tx, repo_id)?;
        let current = Self::get_repository_tx(tx, repo_id)?.ok_or(RepositorySaveError::NotFound)?;
        if expected_updated_at.is_some_and(|expected| expected != current.updated_at) {
            return Err(RepositorySaveError::Conflict);
        }
        let updated = edit(current);
        Self::update_repository_tx(tx, &updated)?;
        Ok(updated)
    }

    fn save_configuration_once(
        &self,
        repo_id: &str,
        actor: &str,
        request_id: &str,
        expected_updated_at: Option<&str>,
        payload: &[u8],
        edit: impl FnOnce(models::Repository) -> models::Repository,
    ) -> Result<RepositorySaveReceipt, RepositorySaveError> {
        self.repository_save_once(
            actor,
            request_id,
            RepositorySaveKind::Configuration,
            Some(repo_id),
            payload,
            |tx| {
                let updated = Self::edit_configuration_tx(tx, repo_id, expected_updated_at, edit)?;
                Ok(RepositorySaveReceipt {
                    version: 1,
                    request_id: request_id.into(),
                    kind: RepositorySaveKind::Configuration,
                    repo_id: repo_id.into(),
                    configuration_updated_at: updated.updated_at,
                    credential_fields: vec![],
                    propagated_repositories: 0,
                })
            },
        )
    }

    pub fn update_repository_once(
        &self,
        repo: &models::Repository,
        actor: &str,
        request_id: &str,
        expected_updated_at: Option<&str>,
        payload: &[u8],
    ) -> Result<RepositorySaveReceipt, RepositorySaveError> {
        self.save_configuration_once(
            &repo.id,
            actor,
            request_id,
            expected_updated_at,
            payload,
            |current| {
                let mut updated = repo.clone();
                // A settings save never restores a stale runtime snapshot over a live cursor.
                updated.created_by = current.created_by;
                updated.created_at = current.created_at;
                updated.parent_id = current.parent_id;
                updated.last_svn_rev = current.last_svn_rev;
                updated.last_git_sha = current.last_git_sha;
                updated.last_sync_at = current.last_sync_at;
                updated.sync_status = current.sync_status;
                updated.total_syncs = current.total_syncs;
                updated.total_errors = current.total_errors;
                updated.consecutive_errors = current.consecutive_errors;
                updated.teams_webhook_url = current.teams_webhook_url;
                updated
            },
        )
    }

    /// Write only the target repo's credential keys. Explicit child overrides and
    /// empty revocations stay untouched; keyless descendants inherit at resolve
    /// time so a parent rotation is never materialized as a child override.
    fn save_repository_credentials_tx(
        tx: &rusqlite::Connection,
        repo_id: &str,
        password: Option<&str>,
        token: Option<&str>,
        expected_updated_at: Option<&str>,
    ) -> Result<(Vec<String>, usize, String), RepositorySaveError> {
        let updated_at: String = tx
            .query_row(
                "SELECT updated_at FROM repositories WHERE id=?1",
                [repo_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(DatabaseError::from)?
            .ok_or(RepositorySaveError::NotFound)?;
        if expected_updated_at.is_some_and(|expected| expected != updated_at) {
            return Err(RepositorySaveError::Conflict);
        }
        let mut pending =
            if password.is_some_and(|v| !v.is_empty()) || token.is_some_and(|v| !v.is_empty()) {
                vec![repo_id.to_owned()]
            } else {
                vec![]
            };
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                return Err(DatabaseError::Other("credential lineage is cyclic".into()).into());
            }
            let mut stmt = tx
                .prepare("SELECT id FROM repositories WHERE parent_id=?1 ORDER BY id")
                .map_err(DatabaseError::from)?;
            for child in stmt
                .query_map([id], |r| r.get::<_, String>(0))
                .map_err(DatabaseError::from)?
            {
                pending.push(child.map_err(DatabaseError::from)?);
            }
        }
        let now = Utc::now().to_rfc3339();
        let mut fields = vec![];
        for (field, prefix, value) in [
            ("svn_password", "secret_svn_password", password),
            ("git_token", "secret_git_token", token),
        ] {
            if let Some(value) = value {
                fields.push(field.into());
                tx.execute("INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",params![format!("{prefix}_{repo_id}"),value,now]).map_err(DatabaseError::from)?;
            }
        }
        Ok((fields, 0, updated_at))
    }

    pub fn save_repository_credentials(
        &self,
        repo_id: &str,
        password: Option<&str>,
        token: Option<&str>,
        actor: &str,
        request_id: Option<&str>,
        expected_updated_at: Option<&str>,
    ) -> Result<RepositorySaveReceipt, RepositorySaveError> {
        if request_id.is_some() && password.is_none() && token.is_none() {
            return Err(RepositorySaveError::InvalidRequest);
        }
        let effect = |tx: &rusqlite::Connection| {
            let (fields, propagated, updated_at) = Self::save_repository_credentials_tx(
                tx,
                repo_id,
                password,
                token,
                expected_updated_at,
            )?;
            Ok(RepositorySaveReceipt {
                version: 1,
                request_id: request_id.unwrap_or("").into(),
                kind: RepositorySaveKind::Credentials,
                repo_id: repo_id.into(),
                configuration_updated_at: updated_at,
                credential_fields: fields,
                propagated_repositories: propagated,
            })
        };
        if let Some(request_id) = request_id {
            // The request MAC covers credential bytes, but neither plaintext nor an
            // offline-guessable unkeyed credential digest is stored in a receipt.
            let payload = serde_json::to_vec(&(password, token, expected_updated_at))
                .map_err(|e| DatabaseError::Other(e.to_string()))?;
            self.repository_save_once(
                actor,
                request_id,
                RepositorySaveKind::Credentials,
                Some(repo_id),
                &payload,
                effect,
            )
        } else {
            let mut conn = self.conn();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(DatabaseError::from)?;
            let receipt = effect(&tx)?;
            tx.commit().map_err(DatabaseError::from)?;
            Ok(receipt)
        }
    }
}

/// What became of a manual sync request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualSyncRequest {
    /// A new request was recorded.
    Recorded,
    /// An earlier request is still waiting; it covers this one.
    AlreadyWaiting,
    /// A requested cycle started moments ago; nothing was recorded.
    TooSoon { retry_after_secs: i64 },
}

/// The shortest time between one requested cycle starting and the next
/// request being accepted for the same pair.
pub const MANUAL_SYNC_MIN_GAP_SECS: i64 = 30;

fn manual_sync_started_key(repo_id: &str) -> String {
    format!("manual_sync_started_{repo_id}")
}

/// How long a manual sync request stays valid while the pair cannot start.
pub const MANUAL_SYNC_REQUEST_MAX_AGE_SECS: i64 = 15 * 60;

fn manual_sync_request_key(repo_id: &str) -> String {
    format!("manual_sync_requested_{repo_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_db() -> Database {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db
    }

    #[test]
    fn test_commit_map_crud() {
        let db = setup_db();
        let id = db
            .insert_commit_map(100, "abc123", "svn_to_git", "alice", "Alice <alice@ex.com>")
            .unwrap();
        assert!(id > 0);
        assert_eq!(
            db.get_git_sha_for_svn_rev(100).unwrap().as_deref(),
            Some("abc123")
        );
        assert_eq!(db.get_svn_rev_for_git_sha("abc123").unwrap(), Some(100));
        assert!(db.is_svn_rev_synced(100).unwrap());
        assert!(!db.is_svn_rev_synced(999).unwrap());
    }

    #[test]
    fn test_sync_state() {
        let db = setup_db();
        let id = db.start_sync_state("running", Some("cycle 1")).unwrap();
        db.complete_sync_state(id, "completed", Some("ok")).unwrap();
        let latest = db.get_latest_sync_state().unwrap().unwrap();
        assert_eq!(latest.state, "completed");
    }

    #[test]
    fn get_status_summary_does_not_deadlock_with_repositories() {
        use crate::models::Repository;

        let db = setup_db();
        let now = chrono::Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: "repo1".into(),
            name: "repo1".into(),
            svn_url: "file:///tmp/svn".into(),
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "github".into(),
            git_api_url: "http://127.0.0.1:1".into(),
            git_repo: "org/repo".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 60,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "reconciliation_required".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        let summary = db.get_status_summary(None).unwrap();
        assert_eq!(summary.sync_state, "reconciliation_required");
    }

    #[test]
    fn test_conflict_crud() {
        let db = setup_db();
        let id = db
            .insert_conflict_entry(
                "src/main.rs",
                "content",
                Some("svn"),
                Some("git"),
                Some("base"),
                Some(42),
                Some("abc"),
            )
            .unwrap();
        let conflict = db.get_conflict_entry(&id).unwrap();
        assert_eq!(conflict.file_path, "src/main.rs");
        assert_eq!(conflict.status, "detected");

        db.resolve_conflict(&id, "resolved", "accept_svn", "admin")
            .unwrap();
        let resolved = db.get_conflict_entry(&id).unwrap();
        assert_eq!(resolved.status, "resolved");
    }

    #[test]
    fn record_detected_conflict_preserves_in_progress_status() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
                 VALUES ('c1', 'shared.txt', 'content', 'queued', '2020-01-01T00:00:00Z', 'repo-a')",
                [],
            )
            .unwrap();
        let mut refresh = models::Conflict::new("shared.txt".into());
        refresh.id = "c2".into();
        refresh.svn_content = Some("svn".into());
        refresh.git_content = Some("git".into());
        refresh.svn_revision = Some(1);
        refresh.git_hash = Some("abc".into());
        refresh.repo_id = Some("repo-a".into());
        let id = db.record_detected_conflict(&refresh).unwrap();
        assert_eq!(id, "c1");
        assert_eq!(db.get_conflict_entry(&id).unwrap().status, "queued");
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM conflicts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn count_blocking_apply_includes_null_repo_id_for_scoped_engine() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
                 VALUES ('legacy', 'orphan.txt', 'content', 'detected', '2020-01-01T00:00:00Z', NULL)",
                [],
            )
            .unwrap();
        assert_eq!(
            db.count_conflicts_blocking_apply_for_repo("repo-a")
                .unwrap(),
            1
        );
        assert_eq!(
            db.first_conflict_blocking_apply_for_repo("repo-a")
                .unwrap()
                .unwrap()
                .1,
            "orphan.txt"
        );
        assert_eq!(
            db.count_conflicts_blocking_apply_for_repo("repo-b")
                .unwrap(),
            1
        );
    }

    #[test]
    fn count_blocking_apply_unscoped_counts_all_repositories() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
                 VALUES ('a', 'a.txt', 'content', 'detected', '2020-01-01T00:00:00Z', 'repo-a'),
                        ('b', 'b.txt', 'content', 'deferred', '2020-01-01T00:00:00Z', NULL)",
                [],
            )
            .unwrap();
        assert_eq!(db.count_conflicts_blocking_apply_unscoped().unwrap(), 2);
    }

    #[test]
    fn record_detected_conflict_matches_deferred_instead_of_duplicating() {
        let db = setup_db();
        db.conn()
            .execute(
                "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
                 VALUES ('c1', 'shared.txt', 'content', 'deferred', '2020-01-01T00:00:00Z', 'repo-a')",
                [],
            )
            .unwrap();
        let mut refresh = models::Conflict::new("shared.txt".into());
        refresh.id = "c2".into();
        refresh.svn_content = Some("svn".into());
        refresh.git_content = Some("git".into());
        refresh.svn_revision = Some(2);
        refresh.git_hash = Some("def".into());
        refresh.repo_id = Some("repo-a".into());
        let id = db.record_detected_conflict(&refresh).unwrap();
        assert_eq!(id, "c1");
        assert_eq!(db.get_conflict_entry(&id).unwrap().status, "deferred");
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM conflicts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_watermark_crud() {
        let db = setup_db();
        assert!(db.get_watermark("svn").unwrap().is_none());
        db.set_watermark("svn", "100").unwrap();
        assert_eq!(db.get_watermark("svn").unwrap().as_deref(), Some("100"));
        db.set_watermark("svn", "200").unwrap();
        assert_eq!(db.get_watermark("svn").unwrap().as_deref(), Some("200"));
    }

    #[test]
    fn repo_emitted_receipt_queries_are_repo_scoped() {
        let db = setup_db();
        let git_sha = "a".repeat(40);
        let now = chrono::Utc::now();
        db.insert_sync_record(&crate::models::SyncRecord {
            id: uuid::Uuid::new_v4().to_string(),
            repo_id: Some("repo-a".to_string()),
            svn_revision: Some(5),
            git_hash: Some(git_sha.clone()),
            direction: crate::models::SyncDirection::GitToSvn,
            author: "alice".into(),
            message: "test".into(),
            timestamp: now,
            synced_at: now,
            status: crate::models::SyncRecordStatus::Applied,
        })
        .unwrap();

        assert!(db.has_repo_emitted_svn_revision("repo-a", 5).unwrap());
        assert!(!db.has_repo_emitted_svn_revision("repo-b", 5).unwrap());
        assert!(!db.has_repo_emitted_git_commit("repo-a", &git_sha).unwrap());

        let emitted_git = "b".repeat(40);
        db.insert_sync_record(&crate::models::SyncRecord {
            id: uuid::Uuid::new_v4().to_string(),
            repo_id: Some("repo-a".to_string()),
            svn_revision: Some(6),
            git_hash: Some(emitted_git.clone()),
            direction: crate::models::SyncDirection::SvnToGit,
            author: "alice".into(),
            message: "test".into(),
            timestamp: now,
            synced_at: now,
            status: crate::models::SyncRecordStatus::Applied,
        })
        .unwrap();
        assert!(db
            .has_repo_emitted_git_commit("repo-a", &emitted_git)
            .unwrap());
        assert!(!db
            .has_repo_emitted_git_commit("repo-b", &emitted_git)
            .unwrap());
    }

    #[test]
    fn legacy_import_git_sha_watermark_refuses_managed_repositories() {
        use crate::models::Repository;
        use chrono::Utc;

        let db = setup_db();
        let now = Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: "only".into(),
            name: "only".into(),
            svn_url: "file:///svn".into(),
            svn_branch: "trunk".into(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: "repo.git".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        let err = db
            .set_legacy_import_git_sha_watermark("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .unwrap_err();
        assert!(
            err.to_string().contains("repositories table is non-empty"),
            "{err}"
        );
        assert!(db.get_watermark("git_sha").unwrap().is_none());
    }

    #[test]
    fn legacy_import_git_sha_watermark_allows_empty_repositories_table() {
        let db = setup_db();
        db.set_legacy_import_git_sha_watermark("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .unwrap();
        assert_eq!(
            db.get_watermark("git_sha").unwrap().as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
    }

    #[test]
    fn test_audit_log() {
        let db = setup_db();
        db.insert_audit_log(
            "sync",
            Some("svn_to_git"),
            Some(42),
            Some("abc"),
            Some("alice"),
            Some("test"),
            true,
        )
        .unwrap();
        let entries = db.list_audit_log(10, 0).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].success);
        assert_eq!(db.count_audit_log().unwrap(), 1);
    }

    #[test]
    fn test_kv_state() {
        let db = setup_db();
        assert!(db.get_state("foo").unwrap().is_none());
        db.set_state("foo", "bar").unwrap();
        assert_eq!(db.get_state("foo").unwrap().as_deref(), Some("bar"));
        db.set_state("foo", "baz").unwrap();
        assert_eq!(db.get_state("foo").unwrap().as_deref(), Some("baz"));
    }

    #[test]
    fn test_pr_sync_log_crud() {
        let db = setup_db();

        // Insert
        let id = db
            .insert_pr_sync(42, "Add search", "feature/search", "abc123", "squash", 3)
            .unwrap();
        assert!(id > 0);

        // Check exists
        assert!(db.is_pr_synced("abc123").unwrap());
        assert!(!db.is_pr_synced("nonexistent").unwrap());

        // List
        let entries = db.list_pr_syncs(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pr_number, 42);
        assert_eq!(entries[0].status, "pending");
        assert_eq!(entries[0].merge_strategy, "squash");

        // Complete
        db.complete_pr_sync(id, 100, 102).unwrap();
        let entries = db.list_pr_syncs(10).unwrap();
        assert_eq!(entries[0].status, "completed");
        assert_eq!(entries[0].svn_rev_start, Some(100));
        assert_eq!(entries[0].svn_rev_end, Some(102));
        assert!(entries[0].completed_at.is_some());
    }

    #[test]
    fn test_pr_sync_log_fail() {
        let db = setup_db();
        let id = db
            .insert_pr_sync(10, "Broken", "fix/broken", "def456", "merge", 1)
            .unwrap();

        db.fail_pr_sync(id, "SVN conflict on src/main.rs").unwrap();
        let entries = db.list_pr_syncs(10).unwrap();
        assert_eq!(entries[0].status, "failed");
        assert_eq!(
            entries[0].error_message.as_deref(),
            Some("SVN conflict on src/main.rs")
        );
    }

    #[test]
    fn test_pr_sync_count_and_last_time() {
        let db = setup_db();
        assert_eq!(db.count_pr_syncs_by_status("completed").unwrap(), 0);
        assert!(db.get_last_pr_sync_time().unwrap().is_none());

        let id = db
            .insert_pr_sync(1, "PR1", "feature/a", "sha1", "merge", 1)
            .unwrap();
        db.complete_pr_sync(id, 50, 50).unwrap();

        assert_eq!(db.count_pr_syncs_by_status("completed").unwrap(), 1);
        assert!(db.get_last_pr_sync_time().unwrap().is_some());
    }

    // -----------------------------------------------------------------------
    // Issue #36: forensic logging tests
    // -----------------------------------------------------------------------

    /// Migration backward compatibility: a database at schema v2 (no success
    /// column) can be migrated to v3 and existing rows get `success = 1`
    /// (the DEFAULT).
    #[test]
    fn test_migration_backward_compat_audit_success() {
        use rusqlite::Connection;

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

        // Apply only migrations 1 and 2 (pre-#36 schema).
        crate::db::schema::run_migrations(&conn).unwrap();

        // The column should now exist with the DEFAULT.  Manually insert a
        // row *without* supplying success (simulating a pre-migration row
        // written before the column existed).
        conn.execute(
            "INSERT INTO audit_log (action, created_at) VALUES ('legacy_action', datetime('now'))",
            [],
        )
        .unwrap();

        // Read back and verify the default is true (1).
        let success: i32 = conn
            .query_row(
                "SELECT success FROM audit_log WHERE action = 'legacy_action'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(success, 1, "legacy rows should default to success = 1");
    }

    /// Explicit success/failure persistence: `insert_audit_log` with
    /// `success = false` is queryable and counted by `count_errors`.
    #[test]
    fn test_audit_log_explicit_success_failure() {
        let db = setup_db();

        // Insert a success entry.
        db.insert_audit_log("sync_ok", None, None, None, None, Some("all good"), true)
            .unwrap();

        // Insert a failure entry.
        db.insert_audit_log(
            "sync_cycle",
            None,
            None,
            None,
            None,
            Some("connection refused"),
            false,
        )
        .unwrap();

        // count_errors should return 1 (only the failed one).
        assert_eq!(db.count_errors().unwrap(), 1);

        // list_audit_log should have correct success flags.
        let entries = db.list_audit_log(10, 0).unwrap();
        assert_eq!(entries.len(), 2);
        // Newest first.
        assert!(!entries[0].success); // sync_cycle failure
        assert!(entries[1].success); // sync_ok success
    }

    /// Error counting uses `success = false`, NOT action-name heuristics.
    /// An action named "error_recovery" that succeeded should NOT be counted
    /// as an error.
    #[test]
    fn test_count_errors_ignores_action_name() {
        let db = setup_db();

        // Action name contains "error" but success = true.
        db.insert_audit_log(
            "error_recovery",
            None,
            None,
            None,
            None,
            Some("recovered"),
            true,
        )
        .unwrap();

        // Action name is benign but success = false.
        db.insert_audit_log("sync_cycle", None, None, None, None, Some("timeout"), false)
            .unwrap();

        // Only the actual failure should be counted.
        assert_eq!(db.count_errors().unwrap(), 1);
    }

    /// `insert_audit_entry` uses the model's `success` field, not inferred
    /// from the action name.
    #[test]
    fn test_insert_audit_entry_uses_model_success() {
        let db = setup_db();

        let success_entry = crate::models::AuditEntry::success("sync_cycle", "ok");
        let failure_entry = crate::models::AuditEntry::failure("sync_cycle", "failed: timeout");

        db.insert_audit_entry(&success_entry).unwrap();
        db.insert_audit_entry(&failure_entry).unwrap();

        let entries = db.list_audit_log(10, 0).unwrap();
        assert_eq!(entries.len(), 2);
        // Newest first.
        assert!(!entries[0].success);
        assert!(entries[1].success);
        assert_eq!(db.count_errors().unwrap(), 1);
    }

    /// `list_audit_entries` (web layer) reads persisted success, not
    /// heuristics.
    #[test]
    fn test_list_audit_entries_web_reads_persisted_success() {
        let db = setup_db();

        // Success entry with "error" in action name — must still show success.
        db.insert_audit_log("error_recovery", None, None, None, None, Some("ok"), true)
            .unwrap();
        // Failure entry with benign action name.
        db.insert_audit_log("sync_cycle", None, None, None, None, Some("boom"), false)
            .unwrap();

        let entries = db.list_audit_entries(10, None, None).unwrap();
        assert_eq!(entries.len(), 2);

        let recovery = entries
            .iter()
            .find(|e| e.action == "error_recovery")
            .unwrap();
        assert!(
            recovery.success,
            "error_recovery with success=true should show success"
        );

        let cycle = entries.iter().find(|e| e.action == "sync_cycle").unwrap();
        assert!(
            !cycle.success,
            "sync_cycle with success=false should show failure"
        );
    }

    /// Forced team-mode failure → failed audit entry + error count increments.
    /// This simulates what the team-mode sync engine does when a sync cycle
    /// fails: it writes an `AuditEntry::failure(...)` via `insert_audit_entry`.
    #[test]
    fn test_team_mode_forced_failure_audit_entry() {
        let db = setup_db();

        // Simulate successful sync cycle (team mode).
        let ok = crate::models::AuditEntry::success("sync_cycle", "synced 3 commits");
        db.insert_audit_entry(&ok).unwrap();

        // Simulate failed sync cycle (team mode).
        let fail = crate::models::AuditEntry::failure("sync_cycle", "svn connection timeout");
        db.insert_audit_entry(&fail).unwrap();

        // Another success.
        let ok2 = crate::models::AuditEntry::success("sync_cycle", "synced 1 commit");
        db.insert_audit_entry(&ok2).unwrap();

        // count_errors should be exactly 1.
        assert_eq!(db.count_errors().unwrap(), 1);

        // Total audit entries should be 3.
        assert_eq!(db.count_audit_log().unwrap(), 3);

        // The failed entry should be retrievable with correct details.
        let all = db.list_audit_log(10, 0).unwrap();
        let failures: Vec<_> = all.iter().filter(|e| !e.success).collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].details.as_deref(),
            Some("svn connection timeout")
        );
    }

    // ---- Test helpers ----

    fn create_test_repo(db: &Database, id: &str, name: &str) -> crate::models::Repository {
        let repo = crate::models::Repository {
            id: id.to_string(),
            name: name.to_string(),
            svn_url: "svn://test".to_string(),
            svn_branch: "trunk".to_string(),
            svn_username: "test".to_string(),
            git_provider: "github".to_string(),
            git_api_url: "https://api.github.com".to_string(),
            git_repo: "test/repo".to_string(),
            git_branch: "main".to_string(),
            sync_mode: "direct".to_string(),
            poll_interval_secs: 60,
            lfs_threshold_mb: 0,
            auto_merge: true,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".to_string(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        };
        db.insert_repository(&repo).unwrap();
        repo
    }

    fn archive_query_fixture(db: &Database) -> crate::models::Repository {
        let mut repo = create_test_repo(db, "archive", "Archived pair");
        repo.enabled = false;
        repo.sync_status = "archived".into();
        repo.last_git_sha = "retained-tip".into();
        repo.last_svn_rev = 42;
        repo.consecutive_errors = 3;
        db.update_repository(&repo).unwrap();
        // Exercise query guards independently of the native deletion runner.
        let tombstone = serde_json::json!({
            "version": 1, "repo_id": repo.id, "operation_id": "archive-op",
            "name": repo.name, "svn_url": repo.svn_url, "svn_branch": repo.svn_branch,
            "git_api_url": repo.git_api_url, "git_repo": repo.git_repo,
            "git_branch": repo.git_branch, "parent_id": null,
            "last_svn_rev": 42, "last_git_sha": "retained-tip", "commit_map_count": 0,
            "remote_git": "deleted", "remote_svn": "untouched", "restore_supported": false,
            "retention": "terminal_archived_pair_survivor_and_history_retained"
        });
        db.set_state(
            "managed_remove_v1:tombstone:archive",
            &tombstone.to_string(),
        )
        .unwrap();
        repo
    }

    #[test]
    fn archived_pair_query_mutations_preserve_terminal_record() {
        let db = setup_db();
        let before = archive_query_fixture(&db);
        assert!(db.update_repo_sync_status("archive", "idle").is_err());
        assert!(db.update_repo_watermark("archive", 99, "new").is_err());
        assert!(db
            .update_repo_watermark_columns_only("archive", 99, "new")
            .is_err());
        assert!(db.advance_svn_watermark("archive", 99).is_err());
        assert!(db.advance_all_watermarks("archive", "new").is_err());
        assert!(db
            .advance_exact_skip_watermarks("archive", "new", &[], "skip")
            .is_err());
        assert!(db.increment_repo_sync_count("archive").is_err());
        assert!(db.increment_repo_error_count("archive").is_err());
        assert!(db.increment_consecutive_errors("archive").is_err());
        assert!(db.reset_consecutive_errors("archive").is_err());
        assert!(db.delete_sync_records_for_repo("archive").is_err());
        assert!(db.delete_commit_map_for_repo("archive").is_err());
        assert!(db.reset_repo_sync_mappings_for_reimport("archive").is_err());
        assert!(db.delete_repository("archive").is_err());
        assert!(db.hard_delete_repository("archive").is_err());
        assert!(db.clear_sync_data().is_err());
        let after = db.get_repository("archive").unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
        assert!(db.removal_tombstone("archive").unwrap().is_some());
        // A disabled ordinary registration is still mutable.
        create_test_repo(&db, "ordinary", "Ordinary");
        db.update_repo_sync_status("ordinary", "idle").unwrap();
        db.update_repo_watermark("ordinary", 7, "normal").unwrap();
    }

    #[test]
    fn archived_pair_evidence_survives_maintenance_and_count_pruning() {
        let db = setup_db();
        archive_query_fixture(&db);
        create_test_repo(&db, "ordinary", "Ordinary");
        {
            let conn = db.conn();
            for id in ["archive", "ordinary"] {
                conn.execute("INSERT INTO audit_log (action,created_at,repo_id) VALUES ('synthetic-history','2000-01-01',?1)", [id]).unwrap();
                conn.execute("INSERT INTO sync_records (id,direction,timestamp,synced_at,status,repo_id) VALUES (?1,'svn_to_git','2000-01-01','2000-01-01','failed',?1)", [id]).unwrap();
            }
            conn.execute(
                "INSERT INTO audit_log (action,created_at) VALUES ('global-history','2000-01-01')",
                [],
            )
            .unwrap();
        }
        assert!(db.clear_sync_data().is_err());
        db.run_maintenance(1).unwrap();
        let count = |table: &str, id: &str| -> i64 {
            db.conn()
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE repo_id=?1"),
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(count("audit_log", "archive"), 1);
        assert_eq!(count("sync_records", "archive"), 1);
        assert_eq!(count("audit_log", "ordinary"), 0);
        assert_eq!(count("sync_records", "ordinary"), 0);
        db.conn().execute("INSERT INTO audit_log (action,created_at,repo_id) VALUES ('ordinary-new','2026-01-01','ordinary')", []).unwrap();
        assert_eq!(db.prune_audit_log(0).unwrap(), 1);
        assert_eq!(count("audit_log", "archive"), 1);
        assert_eq!(count("audit_log", "ordinary"), 0);
    }

    // ---- advance_all_watermarks tests ----

    #[test]
    fn test_advance_all_watermarks_updates_repo_table() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        db.advance_all_watermarks("repo1", "abc123def").unwrap();

        let repo = db.get_repository("repo1").unwrap().unwrap();
        assert_eq!(repo.last_git_sha, "abc123def");
    }

    #[test]
    fn test_advance_all_watermarks_updates_kv_state() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        db.advance_all_watermarks("repo1", "sha456").unwrap();

        let kv_val = crate::echo_receipt_scope::read_scoped_last_git_sha_kv(&db, "repo1").unwrap();
        assert_eq!(kv_val.as_deref(), Some("sha456"));
    }

    #[test]
    fn test_advance_all_watermarks_updates_global_kv() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        db.advance_all_watermarks("repo1", "sha789").unwrap();

        let global = db.get_state("last_git_hash").unwrap();
        assert_eq!(global.as_deref(), Some("sha789"));
    }

    #[test]
    fn test_advance_all_watermarks_team_mode_skips_global_kv() {
        let db = setup_db();
        let mut repo = create_test_repo(&db, "pair", "Team Pair");
        repo.sync_mode = "team".into();
        db.update_repository(&repo).unwrap();
        db.set_state("last_git_hash", "stale-global").unwrap();

        db.advance_all_watermarks("pair", "sha7890123456789012345678901234567890")
            .unwrap();

        assert_eq!(
            db.get_state("last_git_hash").unwrap().as_deref(),
            Some("stale-global"),
            "team-mode managed repo must not clobber global last_git_hash"
        );
        assert_eq!(
            crate::echo_receipt_scope::read_scoped_last_git_sha_kv(&db, "pair")
                .unwrap()
                .as_deref(),
            Some("sha7890123456789012345678901234567890")
        );
    }

    // ---- consecutive_errors tests ----

    #[test]
    fn test_increment_consecutive_errors() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        let count = db.increment_consecutive_errors("repo1").unwrap();
        assert_eq!(count, 1);

        let count = db.increment_consecutive_errors("repo1").unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn reset_repo_sync_mappings_for_reimport_bumps_echo_generation() {
        let db = setup_db();
        create_test_repo(&db, "pair", "Team Pair");
        let before = crate::echo_receipt_scope::repo_echo_generation(&db, "pair").unwrap();
        db.reset_repo_sync_mappings_for_reimport("pair").unwrap();
        assert_eq!(
            crate::echo_receipt_scope::repo_echo_generation(&db, "pair").unwrap(),
            before + 1
        );
    }

    #[test]
    fn clear_sync_data_bumps_personal_echo_generation() {
        let db = setup_db();
        create_test_repo(&db, "pair-a", "Pair A");
        create_test_repo(&db, "pair-b", "Pair B");
        let scoped_sha = "a".repeat(40);
        db.set_state("last_git_sha_pair-a", &scoped_sha).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db.conn()
            .execute(
                "INSERT INTO sync_records (id, repo_id, svn_rev, git_sha, direction, author, message, timestamp, synced_at, status)
                 VALUES ('row-a', 'pair-a', NULL, ?1, 'git_to_svn', '', '', ?2, ?2, 'applied')",
                rusqlite::params![scoped_sha, now],
            )
            .unwrap();
        let before_personal = crate::echo_receipt_scope::repo_echo_generation(
            &db,
            crate::db::personal_scope::PERSONAL_SCOPE_KEY,
        )
        .unwrap();
        let before_a = crate::echo_receipt_scope::repo_echo_generation(&db, "pair-a").unwrap();
        let before_b = crate::echo_receipt_scope::repo_echo_generation(&db, "pair-b").unwrap();
        db.clear_sync_data().unwrap();
        assert_eq!(
            crate::echo_receipt_scope::repo_echo_generation(
                &db,
                crate::db::personal_scope::PERSONAL_SCOPE_KEY,
            )
            .unwrap(),
            before_personal + 1
        );
        assert_eq!(
            crate::echo_receipt_scope::repo_echo_generation(&db, "pair-a").unwrap(),
            before_a + 1
        );
        assert_eq!(
            crate::echo_receipt_scope::repo_echo_generation(&db, "pair-b").unwrap(),
            before_b + 1
        );
        let sync_rows: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sync_records", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sync_rows, 0);
        assert!(db.get_state("last_git_sha_pair-a").unwrap().is_none());
    }

    #[test]
    fn test_reset_consecutive_errors() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        db.increment_consecutive_errors("repo1").unwrap();
        db.increment_consecutive_errors("repo1").unwrap();
        db.reset_consecutive_errors("repo1").unwrap();

        let repo = db.get_repository("repo1").unwrap().unwrap();
        assert_eq!(repo.consecutive_errors, 0);
    }

    // ---- hard_delete_repository tests ----

    #[test]
    fn test_hard_delete_removes_all_data() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Test Repo");

        // Insert a sync record
        let record = crate::models::SyncRecord {
            id: "sr1".to_string(),
            repo_id: Some("repo1".to_string()),
            svn_revision: Some(1),
            git_hash: Some("abc".to_string()),
            direction: crate::models::SyncDirection::SvnToGit,
            author: "test".to_string(),
            message: "test".to_string(),
            timestamp: chrono::Utc::now(),
            synced_at: chrono::Utc::now(),
            status: crate::models::SyncRecordStatus::Applied,
        };
        db.insert_sync_record(&record).unwrap();

        db.request_manual_sync("repo1").unwrap();
        db.start_requested_manual_sync("repo1").unwrap();
        db.set_state("manual_sync_requested_repo1", "waiting")
            .unwrap();

        // Delete
        db.hard_delete_repository("repo1").unwrap();
        assert_eq!(db.get_state("manual_sync_requested_repo1").unwrap(), None);
        assert_eq!(db.get_state("manual_sync_started_repo1").unwrap(), None);

        // Verify repo gone
        assert!(db.get_repository("repo1").unwrap().is_none());

        // Verify sync records gone (count should be 0 since we only had one repo's records)
        assert_eq!(db.count_sync_records().unwrap(), 0);
    }

    #[test]
    fn test_hard_delete_preserves_other_repos() {
        let db = setup_db();
        create_test_repo(&db, "repo1", "Repo 1");
        create_test_repo(&db, "repo2", "Repo 2");

        db.hard_delete_repository("repo1").unwrap();

        assert!(db.get_repository("repo1").unwrap().is_none());
        assert!(db.get_repository("repo2").unwrap().is_some());
    }

    #[test]
    fn resolve_credential_chain_scoped_keys_do_not_borrow_sibling_or_global() {
        let db = setup_db();
        create_test_repo(&db, "repo_a", "Repo A");
        create_test_repo(&db, "repo_b", "Repo B");
        db.set_state("secret_git_token_repo_a", "canary-a").unwrap();
        db.set_state("secret_git_token_repo_b", "canary-b").unwrap();
        db.set_state("secret_git_token", "canary-global").unwrap();

        assert_eq!(
            db.resolve_credential_chain("repo_a", "secret_git_token")
                .as_deref(),
            Some("canary-a")
        );
        assert_eq!(
            db.resolve_credential_chain("repo_b", "secret_git_token")
                .as_deref(),
            Some("canary-b")
        );
    }

    #[test]
    fn resolve_credential_chain_explicit_revocation_blocks_global_fallback() {
        let db = setup_db();
        create_test_repo(&db, "repo_a", "Repo A");
        db.set_state("secret_git_token_repo_a", "").unwrap();
        db.set_state("secret_git_token", "canary-global").unwrap();

        assert_eq!(
            db.resolve_credential_chain("repo_a", "secret_git_token"),
            None
        );
        assert_eq!(
            db.resolve_credential_chain_state("repo_a", "secret_git_token"),
            CredentialChainState::revoked()
        );
    }

    #[test]
    fn resolve_credential_chain_parent_revocation_blocks_global_fallback() {
        let db = setup_db();
        let mut parent = create_test_repo(&db, "parent", "Parent");
        parent.sync_mode = "team".into();
        db.update_repository(&parent).unwrap();
        let mut child = create_test_repo(&db, "child", "Child");
        child.sync_mode = "team".into();
        child.parent_id = Some("parent".into());
        db.update_repository(&child).unwrap();
        db.set_state("secret_git_token_parent", "").unwrap();
        db.set_state("secret_git_token", "canary-global").unwrap();

        assert_eq!(
            db.resolve_credential_chain("child", "secret_git_token"),
            None
        );
        assert_eq!(
            db.resolve_credential_chain_state("child", "secret_git_token"),
            CredentialChainState::revoked()
        );
    }

    #[test]
    fn resolve_credential_chain_miss_is_not_revocation() {
        let db = setup_db();
        create_test_repo(&db, "repo_a", "Repo A");

        let state = db.resolve_credential_chain_state("repo_a", "secret_git_token");
        assert_eq!(state.value, None);
        assert!(!state.explicitly_revoked);
    }

    #[test]
    fn resolve_credential_chain_db_error_is_not_revocation() {
        let db = setup_db();
        create_test_repo(&db, "repo_a", "Repo A");
        db.conn().execute("DROP TABLE kv_state", []).unwrap();

        let state = db.resolve_credential_chain_state("repo_a", "secret_git_token");
        assert_eq!(state, CredentialChainState::read_failure());
        assert!(state.is_read_failure());
    }

    #[test]
    fn resolve_credential_chain_distinguishes_inherited_global_and_explicit() {
        let db = setup_db();
        let mut parent = create_test_repo(&db, "root_a", "Root A");
        parent.sync_mode = "team".into();
        db.update_repository(&parent).unwrap();
        let mut child = create_test_repo(&db, "child_a", "Child A");
        child.sync_mode = "team".into();
        child.parent_id = Some("root_a".into());
        db.update_repository(&child).unwrap();
        let mut root_b = create_test_repo(&db, "root_b", "Root B");
        root_b.sync_mode = "team".into();
        db.update_repository(&root_b).unwrap();
        db.set_state("secret_git_token_root_a", "parent-a").unwrap();
        db.set_state("secret_git_token_root_b", "parent-b").unwrap();
        db.set_state("secret_git_token", "canary-global").unwrap();
        assert_eq!(
            db.resolve_credential_chain_state("child_a", "secret_git_token"),
            CredentialChainState::inherited("parent-a".into())
        );
        db.set_state("secret_git_token_child_a", "child-override")
            .unwrap();
        assert_eq!(
            db.resolve_credential_chain_state("child_a", "secret_git_token"),
            CredentialChainState::resolved("child-override".into())
        );
        db.save_repository_credentials(
            "root_a",
            None,
            Some("parent-a-rotated"),
            "admin",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_state("secret_git_token_child_a").unwrap().as_deref(),
            Some("child-override")
        );
        assert_eq!(
            db.resolve_credential_chain_state("root_b", "secret_git_token"),
            CredentialChainState::resolved("parent-b".into())
        );
    }

    #[test]
    fn parent_svn_revocation_blocks_global_and_does_not_report_set() {
        let db = setup_db();
        let mut parent = create_test_repo(&db, "root_svn", "Root SVN");
        parent.sync_mode = "team".into();
        db.update_repository(&parent).unwrap();
        let mut child = create_test_repo(&db, "child_svn", "Child SVN");
        child.sync_mode = "team".into();
        child.parent_id = Some("root_svn".into());
        db.update_repository(&child).unwrap();
        db.set_state("secret_svn_password", "canary-global")
            .unwrap();
        db.set_state("secret_svn_password_root_svn", "").unwrap();
        let state = db.resolve_credential_chain_state("child_svn", "secret_svn_password");
        assert_eq!(state, CredentialChainState::revoked());
        assert_eq!(state.reports_as_set().unwrap(), false);
        assert_eq!(state.value, None);
    }

    fn ack_failure(db: &Database, repo: Option<&str>, created: &str) -> i64 {
        let conn = db.conn();
        conn.execute("INSERT INTO audit_log (action,direction,svn_rev,git_sha,author,details,created_at,success,repo_id)
            VALUES ('sync_failed','svn_to_git',42,'original-hash','original-author','operation-id=original; raw failure',?1,0,?2)", params![created,repo]).unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn rs114_scoped_ack_preserves_originals_counters_history_and_later_errors() {
        let db = setup_db();
        create_test_repo(&db, "a", "A");
        create_test_repo(&db, "b", "B");
        db.conn()
            .execute("UPDATE repositories SET total_errors=7", [])
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let a = ack_failure(&db, Some("a"), &now);
        ack_failure(&db, Some("b"), &now);
        ack_failure(&db, None, &now);
        let before = db
            .list_audit_log(100, 0)
            .unwrap()
            .iter()
            .map(|e| format!("{e:?}"))
            .collect::<Vec<_>>();
        let historical_last = db.last_error_at().unwrap();
        let scope = ErrorScope::Repository {
            repo_id: "a".into(),
        };
        let observed = db.error_snapshot(&scope).unwrap();
        assert_eq!(observed.count, 1);
        assert_eq!(
            db.acknowledge_errors(&scope, &observed.observation, "admin-a")
                .unwrap(),
            1
        );
        assert_eq!(db.count_errors_for_repo("a").unwrap(), 0);
        assert_eq!(db.count_errors_for_repo("b").unwrap(), 1);
        assert_eq!(db.count_errors().unwrap(), 2, "CLI reports active failures");
        assert_eq!(
            db.last_error_at().unwrap(),
            historical_last,
            "engine retains history"
        );
        assert_eq!(db.last_error_at_for_repo("a").unwrap(), Some(now.clone()));
        assert_eq!(db.get_repository("a").unwrap().unwrap().total_errors, 7);
        let original = db
            .list_audit_log(100, 0)
            .unwrap()
            .into_iter()
            .filter(|e| !e.success)
            .map(|e| format!("{e:?}"))
            .collect::<Vec<_>>();
        assert_eq!(original, before);
        let later = ack_failure(&db, Some("a"), &Utc::now().to_rfc3339());
        assert!(later > a);
        assert_eq!(
            db.acknowledge_errors(&scope, &observed.observation, "admin-a")
                .unwrap(),
            0
        );
        assert_eq!(db.count_errors_for_repo("a").unwrap(), 1);
        assert_eq!(
            db.list_audit_log_by_action("errors_acknowledged", 100)
                .unwrap()
                .len(),
            1
        );
        let all = db.error_snapshot(&ErrorScope::All {}).unwrap();
        assert_eq!(
            db.acknowledge_errors(&ErrorScope::All {}, &all.observation, "admin-b")
                .unwrap(),
            3
        );
        assert_eq!(db.count_errors().unwrap(), 0);
        assert!(db
            .error_snapshot(&ErrorScope::All {})
            .unwrap()
            .last_error_at
            .is_none());
        assert_eq!(
            db.list_audit_log(100, 0)
                .unwrap()
                .iter()
                .filter(|e| !e.success)
                .count(),
            4
        );
        assert_eq!(
            db.conn()
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            i64::from(crate::db::schema::CURRENT_SCHEMA_VERSION)
        );
    }

    #[test]
    fn rs114_ack_rolling_window_uses_dates_and_ignores_malformed_events() {
        let db = setup_db();
        ack_failure(
            &db,
            None,
            &(Utc::now() - chrono::Duration::hours(25)).to_rfc3339(),
        );
        ack_failure(
            &db,
            None,
            &(Utc::now() - chrono::Duration::hours(23))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        );
        ack_failure(&db, None, &Utc::now().to_rfc3339());
        for details in [
            "invalid-json",
            "null",
            "42",
            "\"string\"",
            "[]",
            "{}",
            r#"{"schema":"unknown"}"#,
        ] {
            db.insert_audit_log(
                "errors_acknowledged",
                None,
                None,
                None,
                Some("admin"),
                Some(details),
                true,
            )
            .unwrap();
        }
        let invalid = serde_json::json!({"schema":"reposync.error-ack.v1", "scope":"all",
            "through_id":9223372036854775808_u64, "observed_at":Utc::now().to_rfc3339(), "acknowledged":2}).to_string();
        db.insert_audit_log(
            "errors_acknowledged",
            None,
            None,
            None,
            Some("admin"),
            Some(&invalid),
            true,
        )
        .unwrap();
        assert_eq!(db.count_errors().unwrap(), 2);
        let observed = db.error_snapshot(&ErrorScope::All {}).unwrap();
        assert_eq!(
            db.acknowledge_errors(&ErrorScope::All {}, &observed.observation, "admin")
                .unwrap(),
            2
        );
        assert_eq!(db.count_errors().unwrap(), 0);
        assert_eq!(
            db.list_audit_log(100, 0)
                .unwrap()
                .iter()
                .filter(|e| !e.success)
                .count(),
            3
        );
    }

    #[test]
    fn rs114_ack_refuses_invalid_boundaries_and_rolls_back_failed_receipt() {
        let db = setup_db();
        ack_failure(&db, None, &Utc::now().to_rfc3339());
        let observation = db.error_snapshot(&ErrorScope::All {}).unwrap().observation;
        for through_id in ["-1", "01", "+1", "9223372036854775808", "999", ""] {
            let invalid = ErrorObservation {
                through_id: through_id.into(),
                ..observation.clone()
            };
            assert!(matches!(
                db.acknowledge_errors(&ErrorScope::All {}, &invalid, "admin"),
                Err(ErrorAcknowledgementError::InvalidObservation)
            ));
        }
        let future = ErrorObservation {
            observed_at: (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            ..observation.clone()
        };
        assert!(db
            .acknowledge_errors(&ErrorScope::All {}, &future, "admin")
            .is_err());
        assert!(matches!(
            db.acknowledge_errors(
                &ErrorScope::Repository {
                    repo_id: "missing".into()
                },
                &observation,
                "admin"
            ),
            Err(ErrorAcknowledgementError::UnknownRepository)
        ));
        db.conn().execute_batch("CREATE TRIGGER reject_ack BEFORE INSERT ON audit_log WHEN NEW.action='errors_acknowledged' BEGIN SELECT RAISE(ABORT,'injected write failure'); END;").unwrap();
        assert!(matches!(
            db.acknowledge_errors(&ErrorScope::All {}, &observation, "admin"),
            Err(ErrorAcknowledgementError::Database(_))
        ));
        assert_eq!(db.count_errors().unwrap(), 1);
        assert!(db
            .list_audit_log_by_action("errors_acknowledged", 100)
            .unwrap()
            .is_empty());
    }
    fn save_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    #[test]
    fn rs115_create_lost_response_reuses_id_and_never_recreates_or_overwrites() {
        let db = setup_db();
        let repo = create_test_repo(&db, "seed", "Seed");
        let mut desired = repo.clone();
        desired.id = "repo-first".into();
        desired.name = "First".into();
        let request = save_id();
        let first = db
            .create_repository_once(&desired, "actor-a", &request, b"same-public-create")
            .unwrap();
        desired.id = "repo-retry-unused".into();
        let replay = db
            .create_repository_once(&desired, "actor-a", &request, b"same-public-create")
            .unwrap();
        assert_eq!(first.repo_id, replay.repo_id);
        assert!(db.get_repository("repo-retry-unused").unwrap().is_none());
        assert!(db
            .create_repository_once(&desired, "actor-a", &request, b"changed-public-create")
            .is_err());
        let mut newer = db.get_repository(&first.repo_id).unwrap().unwrap();
        newer.name = "Later administrator edit".into();
        db.update_repository(&newer).unwrap();
        db.create_repository_once(&desired, "actor-a", &request, b"same-public-create")
            .unwrap();
        assert_eq!(
            db.get_repository(&first.repo_id).unwrap().unwrap().name,
            "Later administrator edit"
        );
        assert!(db
            .repository_save_receipt("actor-b", &request)
            .unwrap()
            .is_none());
        assert_eq!(db.list_repositories().unwrap().len(), 2);
    }

    #[test]
    fn rs115_configuration_receipt_and_stale_version_preserve_live_cursors() {
        let db = setup_db();
        let original = create_test_repo(&db, "a", "A");
        let mut desired = original.clone();
        desired.name = "Edited".into();
        desired.updated_at = "2026-11-03T12:00:00Z".into();
        db.conn().execute("UPDATE repositories SET last_svn_rev=105,last_git_sha='live',total_syncs=8,total_errors=9 WHERE id='a'",[]).unwrap();
        let request = save_id();
        let receipt = db
            .update_repository_once(
                &desired,
                "admin",
                &request,
                Some(&original.updated_at),
                b"edit-a",
            )
            .unwrap();
        let actual = db.get_repository("a").unwrap().unwrap();
        assert_eq!(actual.name, "Edited");
        assert_eq!(actual.last_svn_rev, 105);
        assert_eq!(actual.last_git_sha, "live");
        assert_eq!(actual.total_syncs, 8);
        assert_eq!(actual.total_errors, 9);
        assert!(db
            .update_repository_once(
                &desired,
                "admin",
                &save_id(),
                Some(&original.updated_at),
                b"stale"
            )
            .is_err());
        assert_eq!(
            db.verified_repository_save_receipt(
                "admin",
                &request,
                RepositorySaveKind::Configuration,
                Some("a"),
                b"edit-a"
            )
            .unwrap()
            .unwrap()
            .configuration_updated_at,
            receipt.configuration_updated_at
        );
        assert!(db
            .verified_repository_save_receipt(
                "admin",
                &request,
                RepositorySaveKind::Configuration,
                Some("a"),
                b"different"
            )
            .is_err());
    }

    #[test]
    fn rs115_credential_batch_failure_rolls_back_both_fields_and_every_descendant() {
        let db = setup_db();
        create_test_repo(&db, "parent", "Parent");
        let mut child = create_test_repo(&db, "child", "Child");
        child.parent_id = Some("parent".into());
        db.update_repository(&child).unwrap();
        db.set_state("secret_svn_password_parent", "old-svn")
            .unwrap();
        db.set_state("secret_git_token_parent", "old-git").unwrap();
        db.set_state("secret_svn_password_child", "child-svn")
            .unwrap();
        db.set_state("secret_git_token_child", "child-git").unwrap();
        db.set_state("encryption_key", "unchanged-existing-key")
            .unwrap();
        db.conn().execute_batch("CREATE TRIGGER reject_parent_git BEFORE UPDATE ON kv_state WHEN NEW.key='secret_git_token_parent' BEGIN SELECT RAISE(ABORT,'injected credential write failure'); END;").unwrap();
        let request = save_id();
        assert!(db
            .save_repository_credentials(
                "parent",
                Some("new-svn"),
                Some("new-git"),
                "admin",
                Some(&request),
                None
            )
            .is_err());
        for (key, value) in [
            ("secret_svn_password_parent", "old-svn"),
            ("secret_git_token_parent", "old-git"),
            ("secret_svn_password_child", "child-svn"),
            ("secret_git_token_child", "child-git"),
        ] {
            assert_eq!(db.get_state(key).unwrap().as_deref(), Some(value));
        }
        assert!(db
            .repository_save_receipt("admin", &request)
            .unwrap()
            .is_none());
        assert!(db.get_state(REPOSITORY_SAVE_KEY).unwrap().is_none());
        assert_eq!(
            db.get_state("encryption_key").unwrap().as_deref(),
            Some("unchanged-existing-key")
        );
        db.conn()
            .execute_batch("DROP TRIGGER reject_parent_git")
            .unwrap();
        let receipt = db
            .save_repository_credentials(
                "parent",
                Some("new-svn"),
                Some("new-git"),
                "admin",
                Some(&request),
                None,
            )
            .unwrap();
        assert_eq!(receipt.propagated_repositories, 0);
        assert_eq!(
            db.get_state("secret_svn_password_child")
                .unwrap()
                .as_deref(),
            Some("child-svn")
        );
        assert_eq!(
            db.get_state("secret_git_token_child").unwrap().as_deref(),
            Some("child-git")
        );
        assert_eq!(
            db.get_state("secret_git_token_parent").unwrap().as_deref(),
            Some("new-git")
        );
        assert_eq!(
            db.resolve_credential_chain_state("child", "secret_git_token"),
            CredentialChainState::resolved("child-git".into())
        );
    }

    #[test]
    fn rs115_credential_replay_cannot_overwrite_a_newer_save_or_change_payload() {
        let db = setup_db();
        create_test_repo(&db, "a", "A");
        create_test_repo(&db, "b", "B");
        let request = save_id();
        db.save_repository_credentials(
            "a",
            Some("synthetic-secret-old"),
            None,
            "admin",
            Some(&request),
            None,
        )
        .unwrap();
        db.save_repository_credentials(
            "a",
            Some("synthetic-secret-new"),
            None,
            "admin",
            Some(&save_id()),
            None,
        )
        .unwrap();
        db.save_repository_credentials(
            "a",
            Some("synthetic-secret-old"),
            None,
            "admin",
            Some(&request),
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_state("secret_svn_password_a").unwrap().as_deref(),
            Some("synthetic-secret-new")
        );
        assert!(db
            .save_repository_credentials(
                "a",
                Some("different"),
                None,
                "admin",
                Some(&request),
                None
            )
            .is_err());
        assert!(db
            .save_repository_credentials(
                "b",
                Some("synthetic-secret-old"),
                None,
                "admin",
                Some(&request),
                None
            )
            .is_err());
        assert!(db.get_state("secret_svn_password_b").unwrap().is_none());
        let key = repository_save_key("admin", &request).unwrap();
        let stored = db.get_state(&key).unwrap().unwrap();
        assert!(!stored.contains("synthetic-secret-old"));
        let exposed = serde_json::to_string(
            &db.repository_save_receipt("admin", &request)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(!exposed.contains("secret-old"));
        assert!(!exposed.contains("payload_mac"));
    }

    #[test]
    fn rs115_revocation_and_absence_keep_existing_credential_semantics() {
        let db = setup_db();
        create_test_repo(&db, "a", "A");
        let mut child = create_test_repo(&db, "c", "C");
        child.parent_id = Some("a".into());
        db.update_repository(&child).unwrap();
        db.set_state("secret_svn_password_a", "parent").unwrap();
        db.set_state("secret_git_token_a", "keep-token").unwrap();
        db.set_state("secret_svn_password_c", "child").unwrap();
        db.save_repository_credentials("a", Some(""), None, "admin", Some(&save_id()), None)
            .unwrap();
        assert_eq!(
            db.get_state("secret_svn_password_a").unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            db.get_state("secret_svn_password_c").unwrap().as_deref(),
            Some("child")
        );
        assert_eq!(
            db.get_state("secret_git_token_a").unwrap().as_deref(),
            Some("keep-token")
        );
    }

    #[test]
    fn rs115_receipt_scope_and_key_loss_refuse_without_recreation_or_rotation() {
        let db = setup_db();
        let repo = create_test_repo(&db, "a", "A");
        let request = save_id();
        db.update_repository_once(&repo, "admin", &request, None, b"original")
            .unwrap();
        let storage = repository_save_key("admin", &request).unwrap();
        let original = db.get_state(&storage).unwrap().unwrap();
        db.conn()
            .execute(
                "UPDATE repositories SET scope_uuid=?1 WHERE id='a'",
                [uuid::Uuid::new_v4().to_string()],
            )
            .unwrap();
        assert!(db.repository_save_receipt("admin", &request).is_err());
        assert_eq!(db.get_state(&storage).unwrap().unwrap(), original);
        db.conn()
            .execute("DELETE FROM kv_state WHERE key=?1", [REPOSITORY_SAVE_KEY])
            .unwrap();
        assert!(db
            .create_repository_once(&repo, "admin", &save_id(), b"cannot-rotate")
            .is_err());
        assert!(db.get_state(REPOSITORY_SAVE_KEY).unwrap().is_none());
    }
}

#[cfg(test)]
mod rs119_filtered_read_tests {
    use super::*;
    #[test]
    fn rs119_shared_conflict_reader_preserves_tie_order_scope_and_refuses_offset_overflow() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        for i in 0..30 {
            db.conn().execute("INSERT INTO conflicts(id,file_path,conflict_type,status,created_at,repo_id) VALUES(?1,'file','content','detected','2026-11-04T00:00:00Z',?2)",params![format!("id{i:03}"),if i%2==0 {"A"}else{"B"}]).unwrap();
        }
        let pagination = models::Pagination {
            page: 2,
            per_page: 7,
        };
        let raw = db
            .list_conflict_page(Some("detected"), Some("A"), &pagination)
            .unwrap();
        let web = db
            .list_conflicts_paginated_filtered(Some("detected"), Some("A"), &pagination)
            .unwrap();
        assert_eq!(raw.total, 15);
        assert_eq!(raw.total_pages, 3);
        assert_eq!(raw.items.len(), 7);
        assert_eq!(
            raw.items.iter().map(|x| &x.id).collect::<Vec<_>>(),
            web.items.iter().map(|x| &x.id).collect::<Vec<_>>()
        );
        assert_eq!(raw.items[0].id, "id014");
        assert_eq!(raw.items[6].id, "id002");
        assert!(db
            .list_conflict_page(
                None,
                None,
                &models::Pagination {
                    page: u32::MAX,
                    per_page: u32::MAX
                }
            )
            .is_err());
        assert_eq!(db.list_conflicts(None, 100).unwrap().len(), 30);
    }
    #[test]
    fn rs119_audit_filtered_count_preserves_legacy_nonzero_success_and_never_drops_bad_rows() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.conn().execute("INSERT INTO audit_log(action,created_at,success,repo_id) VALUES('legacy','2026-11-04T00:00:00Z',2,'A')",[]).unwrap();
        db.conn().execute("INSERT INTO audit_log(action,created_at,success,repo_id) VALUES('failed','2026-11-04T00:00:00Z',0,'B')",[]).unwrap();
        let (rows, total) = db
            .list_audit_log_filtered(Some("A"), Some(true), Some("legacy"), 50, 0)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].success);
        let (rows, total) = db
            .list_audit_log_filtered(Some("A"), Some(false), None, 50, 0)
            .unwrap();
        assert_eq!(total, 0);
        assert!(rows.is_empty());
        db.conn()
            .execute("UPDATE audit_log SET details=X'FF' WHERE repo_id='B'", [])
            .unwrap();
        assert!(db.list_audit_log_filtered(None, None, None, 50, 0).is_err());
        assert_eq!(
            db.conn()
                .query_row("SELECT COUNT(*) FROM audit_log", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert!(db
            .list_audit_log_filtered(None, None, None, 50, u64::MAX)
            .is_err());
    }
}

#[cfg(test)]
mod user_name_case_tests {
    use super::*;

    fn user(id: &str, username: &str, created_at: &str) -> models::User {
        models::User {
            id: id.into(),
            username: username.into(),
            display_name: username.into(),
            email: String::new(),
            password_hash: "x".into(),
            auth_source: Default::default(),
            role: "user".into(),
            enabled: true,
            created_at: created_at.into(),
            updated_at: created_at.into(),
        }
    }

    #[test]
    fn a_name_the_directory_has_closes_every_local_account_of_that_name_in_any_case() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let t = "2026-01-01T00:00:00+00:00";
        db.insert_user(&user("1", "Bob", t)).unwrap();
        db.insert_user(&user("2", "bob", t)).unwrap();
        db.insert_user(&user("3", "ÉMILE", t)).unwrap();
        db.insert_user(&user("4", "bobby", t)).unwrap();
        let mut admin = user("5", "Admin", t);
        admin.role = "admin".into();
        db.insert_user(&admin).unwrap();
        let source = |id: &str| db.get_user(id).unwrap().unwrap().auth_source;

        let mark = db.mark_directory_name("BOB").unwrap();
        let changed: Vec<&str> = mark.changed.iter().map(|u| u.id.as_str()).collect();
        assert_eq!(changed, vec!["1", "2"]);
        assert!(mark.kept.is_empty());
        assert_eq!(source("1"), models::AuthSource::Ldap);
        assert_eq!(source("2"), models::AuthSource::Ldap);
        assert_eq!(source("4"), models::AuthSource::Local);
        // Already a directory account: nothing to change.
        assert!(db.mark_directory_name("bob").unwrap().changed.is_empty());
        // Letter case beyond ASCII.
        assert_eq!(db.mark_directory_name("émile").unwrap().changed.len(), 1);
        assert_eq!(source("3"), models::AuthSource::Ldap);

        // The last enabled local administrator stays local.
        let mark = db.mark_directory_name("admin").unwrap();
        assert!(mark.changed.is_empty());
        assert_eq!(mark.kept.len(), 1);
        assert_eq!(source("5"), models::AuthSource::Local);
        let mut second = user("6", "root", t);
        second.role = "admin".into();
        db.insert_user(&second).unwrap();
        assert_eq!(db.mark_directory_name("admin").unwrap().changed.len(), 1);
        assert_eq!(source("5"), models::AuthSource::Ldap);
    }

    #[test]
    fn sign_in_entries_take_nothing_of_the_history_everyone_reads() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.insert_audit_log("sync_cycle", None, None, None, None, Some("boom"), false)
            .unwrap();
        let sync = db
            .insert_audit_log("sync_cycle", None, None, None, None, Some("ok"), true)
            .unwrap();
        let boundary = || {
            db.error_snapshot(&ErrorScope::All {})
                .unwrap()
                .observation
                .through_id
        };
        assert_eq!(boundary(), sync.to_string());
        // Written through either entry point, a sign-in entry goes to its
        // own table.
        for action in [
            "login_refused_directory",
            "login_source_changed",
            "login_source_kept",
            "login_local_fallback",
            "ldap_attribute_choice",
        ] {
            db.insert_sign_in_audit(action, Some("bob"), Some("{}"))
                .unwrap();
            db.insert_audit_log(action, None, None, None, Some("bob"), Some("{}"), true)
                .unwrap();
        }
        assert_eq!(boundary(), sync.to_string());
        assert_eq!(db.count_audit_log().unwrap(), 2);
        assert_eq!(db.count_errors().unwrap(), 1);
        let (sign_in, total) = db.list_sign_in_audit(None, None, 50, 0).unwrap();
        assert_eq!(total, 10);
        assert_eq!(sign_in[0].action, "ldap_attribute_choice");
        assert!(sign_in.iter().all(|entry| entry.success));
        let (_, refusals) = db
            .list_sign_in_audit(None, Some("login_refused_directory"), 50, 0)
            .unwrap();
        assert_eq!(refusals, 2);
        // The next synchronization entry takes the next id of its own
        // sequence: the sign-in entries left no gap.
        let next = db
            .insert_audit_log("sync_cycle", None, None, None, None, Some("ok"), true)
            .unwrap();
        assert_eq!(next, sync + 1);

        // Acknowledging through the boundary dismisses the failure.
        let observation = db.error_snapshot(&ErrorScope::All {}).unwrap().observation;
        assert_eq!(
            db.acknowledge_errors(&ErrorScope::All {}, &observation, "admin")
                .unwrap(),
            1
        );
        assert_eq!(db.count_errors().unwrap(), 0);

        // Each table is pruned to its own cap.
        db.prune_sign_in_audit(3).unwrap();
        assert_eq!(db.list_sign_in_audit(None, None, 50, 0).unwrap().1, 3);
        assert_eq!(db.count_audit_log().unwrap(), 4);
        db.prune_audit_log(2).unwrap();
        assert_eq!(db.count_audit_log().unwrap(), 2);
        assert_eq!(db.list_sign_in_audit(None, None, 50, 0).unwrap().1, 3);
    }

    fn session_count(db: &Database, user_id: &str) -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE user_id = ?1",
                [user_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn add_session(db: &Database, user_id: &str) {
        db.insert_session(&models::Session {
            token: format!("token-{user_id}-{}", session_count(db, user_id)),
            user_id: user_id.into(),
            expires_at: "2999-01-01T00:00:00+00:00".into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
        })
        .unwrap();
    }

    #[test]
    fn marking_a_directory_name_ends_the_sessions_of_the_accounts_it_changes() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let t = "2026-01-01T00:00:00+00:00";
        db.insert_user(&user("b", "bob", t)).unwrap();
        db.insert_user(&user("a", "alice", t)).unwrap();
        let mut admin = user("r", "root", t);
        admin.role = "admin".into();
        db.insert_user(&admin).unwrap();
        for id in ["b", "a", "r"] {
            add_session(&db, id);
        }
        // The typed name and the directory's own name for the entry.
        let mark = db.mark_directory_names(&["Robert", "BOB", "root"]).unwrap();
        assert_eq!(mark.changed.len(), 1);
        assert_eq!(mark.kept.len(), 1, "the last local administrator stays");
        assert_eq!(session_count(&db, "b"), 0);
        assert_eq!(session_count(&db, "a"), 1);
        assert_eq!(session_count(&db, "r"), 1);
    }

    #[test]
    fn an_access_change_never_leaves_no_enabled_local_administrator() {
        use models::AuthSource::{Ldap, Local};
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let t = "2026-01-01T00:00:00+00:00";
        let mut one = user("1", "one", t);
        one.role = "admin".into();
        db.insert_user(&one).unwrap();
        // A directory administrator does not count.
        let mut directory = user("d", "dir", t);
        directory.role = "admin".into();
        directory.auth_source = Ldap;
        db.insert_user(&directory).unwrap();
        db.insert_user(&user("u", "user", t)).unwrap();
        let set = |id: &str, role: &str, enabled: bool, source, hash: Option<&str>| {
            db.set_user_access(
                id,
                &AccessUpdate {
                    role: Some(role),
                    enabled: Some(enabled),
                    source: Some(source),
                    password_hash: hash,
                },
            )
        };
        let refused = AccessChange::LastLocalAdministrator;

        for (role, enabled, source) in [
            ("user", true, Local),
            ("admin", false, Local),
            ("admin", true, Ldap),
        ] {
            assert_eq!(set("1", role, enabled, source, None).unwrap(), refused);
        }
        let stored = db.get_user("1").unwrap().unwrap();
        assert_eq!(
            (stored.role.as_str(), stored.enabled, stored.auth_source),
            ("admin", true, Local)
        );
        // Changes that keep it a local administrator, changes that leave a
        // value alone, and changes of other accounts go through.
        assert!(matches!(
            set("1", "admin", true, Local, Some("h")).unwrap(),
            AccessChange::Applied {
                previous: Local,
                current: Local
            }
        ));
        assert_eq!(db.get_user("1").unwrap().unwrap().password_hash, "h");
        assert!(matches!(
            db.set_user_access("1", &AccessUpdate::default()).unwrap(),
            AccessChange::Applied { .. }
        ));
        assert!(matches!(
            set("u", "user", false, Ldap, None).unwrap(),
            AccessChange::Applied { .. }
        ));

        // With a second local administrator, either may go, but not both.
        set("u", "admin", true, Local, Some("h2")).unwrap();
        add_session(&db, "u");
        assert!(matches!(
            set("u", "admin", true, Ldap, None).unwrap(),
            AccessChange::Applied {
                previous: Local,
                current: Ldap
            }
        ));
        assert_eq!(session_count(&db, "u"), 0, "a new directory account");
        assert_eq!(set("1", "user", true, Local, None).unwrap(), refused);
        assert!(set("missing", "user", true, Local, None).is_err());
    }

    #[test]
    fn the_sign_in_source_is_stored_read_and_changed_with_the_account() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let mut directory = user("d", "alice", "2026-01-01T00:00:00+00:00");
        directory.auth_source = models::AuthSource::Ldap;
        directory.role = "admin".into();
        db.insert_user(&directory).unwrap();
        db.insert_user(&user("l", "carol", "2026-01-01T00:00:00+00:00"))
            .unwrap();

        let source = |id: &str| db.get_user(id).unwrap().unwrap().auth_source;
        assert_eq!(source("d"), models::AuthSource::Ldap);
        assert_eq!(source("l"), models::AuthSource::Local);
        assert_eq!(
            db.get_user_by_username("alice")
                .unwrap()
                .unwrap()
                .auth_source,
            models::AuthSource::Ldap
        );
        assert_eq!(
            db.get_user_by_username_ignore_case("ALICE")
                .unwrap()
                .unwrap()
                .auth_source,
            models::AuthSource::Ldap
        );
        let listed: Vec<_> = db
            .list_users()
            .unwrap()
            .into_iter()
            .map(|u| (u.username, u.auth_source))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("alice".to_string(), models::AuthSource::Ldap),
                ("carol".to_string(), models::AuthSource::Local),
            ]
        );

        // The only administrator is a directory account.
        assert_eq!(db.count_enabled_local_admins().unwrap(), 0);

        let set = |id: &str, source, hash: Option<&str>| {
            db.set_user_access(
                id,
                &AccessUpdate {
                    source: Some(source),
                    password_hash: hash,
                    ..AccessUpdate::default()
                },
            )
        };
        set("l", models::AuthSource::Ldap, None).unwrap();
        let carol = db.get_user("l").unwrap().unwrap();
        assert_eq!(carol.auth_source, models::AuthSource::Ldap);
        assert_eq!(carol.password_hash, "x", "the stored hash is left alone");

        set("d", models::AuthSource::Local, Some("new-hash")).unwrap();
        let alice = db.get_user("d").unwrap().unwrap();
        assert_eq!(alice.auth_source, models::AuthSource::Local);
        assert_eq!(alice.password_hash, "new-hash");
        assert_eq!(db.count_enabled_local_admins().unwrap(), 1);
        // The last enabled local administrator is not disabled.
        let disable = AccessUpdate {
            enabled: Some(false),
            ..AccessUpdate::default()
        };
        assert_eq!(
            db.set_user_access("d", &disable).unwrap(),
            AccessChange::LastLocalAdministrator
        );
        assert_eq!(db.count_enabled_local_admins().unwrap(), 1);

        assert!(set("missing", models::AuthSource::Ldap, None).is_err());
        assert!(set("missing", models::AuthSource::Local, Some("h")).is_err());
    }

    #[test]
    fn a_disabled_or_missing_account_keeps_no_usable_session() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let t = "2026-01-01T00:00:00+00:00";
        let mut admin = user("r", "root", t);
        admin.role = "admin".into();
        db.insert_user(&admin).unwrap();
        db.insert_user(&user("b", "bob", t)).unwrap();
        add_session(&db, "b");
        add_session(&db, "r");
        let token = "token-b-0";
        assert!(db.get_active_session(token).unwrap().is_some());
        db.set_user_access(
            "b",
            &AccessUpdate {
                enabled: Some(false),
                ..AccessUpdate::default()
            },
        )
        .unwrap();
        assert_eq!(session_count(&db, "b"), 0, "disabling ends the sessions");
        assert_eq!(session_count(&db, "r"), 1);

        // A session left behind for a disabled or missing account is not
        // an active one.
        add_session(&db, "b");
        assert!(db.get_session(token).unwrap().is_some());
        assert!(db.get_active_session(token).unwrap().is_none());
        add_session(&db, "gone");
        assert!(db.get_active_session("token-gone-0").unwrap().is_none());
        assert!(db.get_active_session("token-r-0").unwrap().is_some());
    }

    #[test]
    fn case_variants_of_a_login_name_reach_one_row() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.insert_user(&user("u1", "twomail", "2026-01-01T00:00:00+00:00"))
            .unwrap();
        for typed in ["twomail", "TWOMAIL", "TwoMail"] {
            let found = db.get_user_by_username_ignore_case(typed).unwrap().unwrap();
            assert_eq!(found.id, "u1", "{typed}");
        }
        assert!(db
            .get_user_by_username_ignore_case("twomail2")
            .unwrap()
            .is_none());
        // The exact lookup is unchanged.
        assert!(db.get_user_by_username("TWOMAIL").unwrap().is_none());

        // A name with letters outside ASCII is found through its lower-cased spelling.
        db.insert_user(&user("u2", "\u{e9}ric", "2026-01-01T00:00:00+00:00"))
            .unwrap();
        assert_eq!(
            db.get_user_by_username_ignore_case("\u{c9}RIC")
                .unwrap()
                .unwrap()
                .id,
            "u2"
        );
    }

    #[test]
    fn existing_case_duplicates_resolve_to_the_exact_then_the_oldest_row() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.insert_user(&user("newer", "alice", "2026-02-01T00:00:00+00:00"))
            .unwrap();
        db.insert_user(&user("older", "Alice", "2026-01-01T00:00:00+00:00"))
            .unwrap();
        let by = |typed: &str| {
            db.get_user_by_username_ignore_case(typed)
                .unwrap()
                .unwrap()
                .id
        };
        assert_eq!(by("alice"), "newer");
        assert_eq!(by("Alice"), "older");
        assert_eq!(by("ALICE"), "older");
        // Nothing was merged or removed.
        assert_eq!(db.count_users().unwrap(), 2);
    }
}
