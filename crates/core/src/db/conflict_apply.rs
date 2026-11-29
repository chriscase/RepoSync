//! #73: the durable record of a conflict decision that the engine was asked to apply.
//!
//! A decision recorded on the Conflicts page says what content a file should end up with.
//! When the service allows it (`sync.apply_conflict_decisions`), the decision also gets one
//! of these records, and the sync engine writes the chosen content to both repositories
//! through its ordinary journaled commit and push paths.
//!
//! The record lives in `kv_state` so that no schema version change is needed. It is looked
//! up by SVN revision and Git commit while it is `Applying`, not by conflict detection: once
//! one direction has been written, the conflict is no longer detectable, and the other
//! direction must still receive the chosen content after a restart.

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::Database;
use crate::errors::DatabaseError;

const KEY_PREFIX: &str = "conflict_apply:";

fn key(repo_id: &str, conflict_id: &str) -> String {
    format!("{KEY_PREFIX}{repo_id}:{conflict_id}")
}

/// Where a decision is on its way into the repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictApplyState {
    /// Recorded and waiting for a cycle that sees the same conflict.
    Requested,
    /// The engine is writing the chosen content with the listed revisions and commits.
    Applying,
    /// Both repositories were read back and hold the chosen content.
    Applied,
    /// The engine finished its writes and a repository does not hold the chosen content.
    Failed,
    /// The engine finished its writes, and the file was changed again before both
    /// repositories could be read back.
    Unverified,
    /// The conflict changed before the decision could be applied; it was not applied.
    Superseded,
}

impl ConflictApplyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
            Self::Superseded => "superseded",
        }
    }

    /// The engine still has work to do, or may still pick this decision up.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Requested | Self::Applying)
    }
}

/// One decision the engine was asked to apply, with the exact conflict it was made on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictApply {
    pub conflict_id: String,
    pub repo_id: String,
    pub path: String,
    pub resolution: String,
    /// The content both repositories should hold at `path`. Empty and unused when
    /// `delete` is set.
    pub content: String,
    /// The decision is that `path` exists on neither side. Only an edit against a delete
    /// can be decided this way.
    #[serde(default)]
    pub delete: bool,
    /// The conflict as it was when decided. A detection must match all four to be applied.
    pub svn_rev: Option<i64>,
    pub git_sha: Option<String>,
    pub svn_content: String,
    pub git_content: String,
    /// The side had deleted the file when the decision was made; its text above is empty.
    #[serde(default)]
    pub svn_absent: bool,
    #[serde(default)]
    pub git_absent: bool,
    pub state: ConflictApplyState,
    /// While applying: the pending SVN revisions and Git commits that touch `path`.
    #[serde(default)]
    pub svn_revs: Vec<i64>,
    #[serde(default)]
    pub git_shas: Vec<String>,
    #[serde(default)]
    pub detail: Option<String>,
    pub requested_by: String,
    pub requested_at: String,
    pub updated_at: String,
}

impl ConflictApply {
    /// Whether a freshly detected conflict is exactly the one this decision was made on.
    pub fn matches(
        &self,
        path: &str,
        svn_rev: Option<i64>,
        git_sha: Option<&str>,
        svn_content: Option<&str>,
        git_content: Option<&str>,
    ) -> bool {
        self.path == path
            && self.svn_rev == svn_rev
            && self.git_sha.as_deref() == git_sha
            && Self::side_matches(self.svn_absent, &self.svn_content, svn_content)
            && Self::side_matches(self.git_absent, &self.git_content, git_content)
    }

    fn side_matches(absent: bool, decided_on: &str, detected: Option<&str>) -> bool {
        if absent {
            detected.is_none()
        } else {
            detected == Some(decided_on)
        }
    }

    /// What `path` should hold on both sides: the decided text, or nothing.
    pub fn decided_content(&self) -> Option<&str> {
        (!self.delete).then_some(self.content.as_str())
    }
}

pub(crate) fn put(conn: &Connection, apply: &ConflictApply) -> Result<(), DatabaseError> {
    let value = serde_json::to_string(apply)
        .map_err(|error| DatabaseError::Other(format!("conflict apply record: {error}")))?;
    conn.execute(
        "INSERT INTO kv_state (key, value, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![
            key(&apply.repo_id, &apply.conflict_id),
            value,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

fn parse(value: &str) -> Result<ConflictApply, DatabaseError> {
    serde_json::from_str(value).map_err(|error| {
        DatabaseError::Other(format!("conflict apply record is unreadable: {error}"))
    })
}

impl Database {
    /// The apply record of one conflict decision, if the engine was asked to apply it.
    pub fn conflict_apply(
        &self,
        repo_id: &str,
        conflict_id: &str,
    ) -> Result<Option<ConflictApply>, DatabaseError> {
        let conn = self.conn();
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_state WHERE key = ?1",
                params![key(repo_id, conflict_id)],
                |row| row.get(0),
            )
            .optional()?;
        value.as_deref().map(parse).transpose()
    }

    /// Every apply record of a pair, oldest request first.
    pub fn conflict_applies_for_repo(
        &self,
        repo_id: &str,
    ) -> Result<Vec<ConflictApply>, DatabaseError> {
        let prefix = format!("{KEY_PREFIX}{repo_id}:");
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT value FROM kv_state WHERE substr(key, 1, ?1) = ?2 ORDER BY key")?;
        let values: Vec<String> = stmt
            .query_map(params![prefix.len() as i64, prefix], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut applies = values
            .iter()
            .map(|value| parse(value))
            .collect::<Result<Vec<_>, _>>()?;
        // The key is a prefix match; the record itself says which pair it belongs to.
        applies.retain(|apply| apply.repo_id == repo_id);
        applies.sort_by(|a, b| a.requested_at.cmp(&b.requested_at));
        Ok(applies)
    }

    /// Store a changed apply record.
    pub fn save_conflict_apply(&self, apply: &ConflictApply) -> Result<(), DatabaseError> {
        let mut apply = apply.clone();
        apply.updated_at = Utc::now().to_rfc3339();
        self.immediate_transaction(|conn| put(conn, &apply))
    }
}
