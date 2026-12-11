//! Git→SVN tag sync records (schema v16): a pair's tag settings on its
//! `repositories` row, and `pair_tags`, the tags the engine created in SVN,
//! waits for or holds, with any SVN write in flight.

use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use super::Database;
use crate::errors::DatabaseError;

/// A pair's tag sync settings as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagSyncSettings {
    pub sync_tags: bool,
    /// The SVN tags path an administrator set, relative to the pair's SVN
    /// address; `None` means the one derived from a standard layout.
    pub svn_tags_path: Option<String>,
}

/// What a tag row is waiting for or why it stands.
pub mod state {
    /// The engine's copy in SVN is the Git tag's commit.
    pub const CREATED: &str = "created";
    /// The tag's commit is not mapped to an SVN revision yet.
    pub const WAITING: &str = "waiting";
    /// The tag is not carried to SVN; `reason` says why.
    pub const HELD: &str = "held";
    /// An SVN write was recorded and is not confirmed yet.
    pub const PENDING: &str = "pending";
}

/// The SVN write a pending row records before it is issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TagWriteAction {
    /// Copy the branch at the mapped revision to a tags path that is absent.
    Create,
    /// Delete the engine's copy and copy the branch again, at a new revision.
    Replace,
    /// Delete the engine's copy.
    Delete,
}

impl TagWriteAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Replace => "replace",
            Self::Delete => "delete",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "create" => Some(Self::Create),
            "replace" => Some(Self::Replace),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// An SVN write recorded before it was issued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagWriteIntent {
    /// Carried in the SVN log message, so the revision can be found again.
    pub id: String,
    pub action: TagWriteAction,
    /// The Git commit the new copy stands for (create, replace).
    pub git_sha: Option<String>,
    /// The SVN path written: the new copy, or the copy deleted.
    pub svn_path: String,
    /// The branch revision copied (create, replace).
    pub source_revision: Option<i64>,
    /// SVN's youngest revision before the write.
    pub pre_write_revision: i64,
}

/// One Git tag name of a pair, as tag sync last left it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairTag {
    pub name: String,
    /// The commit the Git tag pointed to when last seen.
    pub git_target_sha: Option<String>,
    /// The engine's own copy in SVN, when there is one.
    pub svn_path: Option<String>,
    pub svn_revision_created: Option<i64>,
    pub svn_source_revision: Option<i64>,
    pub svn_copy_git_sha: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    pub intent: Option<TagWriteIntent>,
    pub updated_at: String,
}

impl PairTag {
    /// The engine created the SVN copy this row names.
    pub fn engine_copy(&self) -> Option<(&str, i64)> {
        Some((self.svn_path.as_deref()?, self.svn_revision_created?))
    }
}

const COLUMNS: &str = "name, git_target_sha, svn_path, svn_revision_created, svn_source_revision,
    svn_copy_git_sha, state, reason, intent_id, intent_action, intent_git_sha, intent_svn_path,
    intent_source_revision, intent_pre_write_revision, updated_at";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PairTag> {
    let intent_id: Option<String> = row.get(8)?;
    let intent_action: Option<String> = row.get(9)?;
    let intent = match (
        intent_id,
        intent_action.as_deref().and_then(TagWriteAction::parse),
    ) {
        (Some(id), Some(action)) => Some(TagWriteIntent {
            id,
            action,
            git_sha: row.get(10)?,
            svn_path: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            source_revision: row.get(12)?,
            pre_write_revision: row.get::<_, Option<i64>>(13)?.unwrap_or_default(),
        }),
        _ => None,
    };
    Ok(PairTag {
        name: row.get(0)?,
        git_target_sha: row.get(1)?,
        svn_path: row.get(2)?,
        svn_revision_created: row.get(3)?,
        svn_source_revision: row.get(4)?,
        svn_copy_git_sha: row.get(5)?,
        state: row.get(6)?,
        reason: row.get(7)?,
        intent,
        updated_at: row.get(14)?,
    })
}

impl Database {
    /// The pair's tag sync settings, or `None` when there is no such pair.
    pub fn tag_sync_settings(
        &self,
        repo_id: &str,
    ) -> Result<Option<TagSyncSettings>, DatabaseError> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT sync_tags, svn_tags_path FROM repositories WHERE id = ?1",
                [repo_id],
                |row| {
                    Ok(TagSyncSettings {
                        sync_tags: row.get::<_, i64>(0)? != 0,
                        svn_tags_path: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Store a pair's tag sync settings. False when there is no such pair.
    /// Turning tag sync off keeps every row and every SVN copy as it is.
    pub fn set_tag_sync_settings(
        &self,
        repo_id: &str,
        settings: &TagSyncSettings,
    ) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE repositories SET sync_tags = ?1, svn_tags_path = ?2, tag_sync_fingerprint = NULL,
                updated_at = ?3 WHERE id = ?4",
            params![
                i64::from(settings.sync_tags),
                settings.svn_tags_path,
                Utc::now().to_rfc3339(),
                repo_id
            ],
        )?;
        Ok(changed == 1)
    }

    /// The fingerprint the pair's last completed tag sync pass left, if any.
    pub fn tag_sync_fingerprint(&self, repo_id: &str) -> Result<Option<String>, DatabaseError> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT tag_sync_fingerprint FROM repositories WHERE id = ?1",
                [repo_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Keep (or clear) the fingerprint of a completed tag sync pass. The
    /// pair's `updated_at` stays: this is the engine's bookkeeping.
    pub fn set_tag_sync_fingerprint(
        &self,
        repo_id: &str,
        fingerprint: Option<&str>,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "UPDATE repositories SET tag_sync_fingerprint = ?1 WHERE id = ?2",
            params![fingerprint, repo_id],
        )?;
        Ok(())
    }

    /// A cheap summary of the pair's applied commit mapping: it changes
    /// whenever a mapping is applied, so tag sync knows to look again.
    pub fn tag_sync_mapping_progress(&self, repo_id: &str) -> Result<String, DatabaseError> {
        let conn = self.conn();
        let (count, last, total): (i64, Option<i64>, f64) = conn.query_row(
            "SELECT COUNT(*), MAX(rowid), TOTAL(svn_rev) FROM sync_records
              WHERE repo_id = ?1 AND status = 'applied'",
            [repo_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(format!("{count}:{}:{total}", last.unwrap_or_default()))
    }

    /// Every tag row of a pair, by name.
    pub fn pair_tags(&self, repo_id: &str) -> Result<Vec<PairTag>, DatabaseError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM pair_tags WHERE repo_id = ?1 ORDER BY name"
        ))?;
        let rows = stmt.query_map([repo_id], read_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One tag row of a pair.
    pub fn pair_tag(&self, repo_id: &str, name: &str) -> Result<Option<PairTag>, DatabaseError> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM pair_tags WHERE repo_id = ?1 AND name = ?2"),
                params![repo_id, name],
                read_row,
            )
            .optional()?)
    }

    /// Number of the pair's tags that are held.
    pub fn held_pair_tag_count(&self, repo_id: &str) -> Result<i64, DatabaseError> {
        let conn = self.conn();
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM pair_tags WHERE repo_id = ?1 AND state = 'held'",
            [repo_id],
            |row| row.get(0),
        )?)
    }

    /// Record that a tag waits or is held (`state` is [`state::WAITING`] or
    /// [`state::HELD`]), keeping the engine's copy fields as they are. Returns
    /// true when the state or the reason changed, so a caller reports a hold
    /// once and not at every cycle.
    pub fn set_pair_tag_status(
        &self,
        repo_id: &str,
        name: &str,
        git_target_sha: Option<&str>,
        state: &str,
        reason: Option<&str>,
    ) -> Result<bool, DatabaseError> {
        self.transaction(|conn| {
            let before: Option<(String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT state, reason, git_target_sha FROM pair_tags WHERE repo_id = ?1 AND name = ?2",
                    params![repo_id, name],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if before
                .as_ref()
                .is_some_and(|(s, r, sha)| s == state && r.as_deref() == reason && sha.as_deref() == git_target_sha)
            {
                return Ok(false);
            }
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO pair_tags (repo_id, name, git_target_sha, state, reason, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (repo_id, name) DO UPDATE SET
                    git_target_sha = excluded.git_target_sha,
                    state = excluded.state,
                    reason = excluded.reason,
                    updated_at = excluded.updated_at",
                params![repo_id, name, git_target_sha, state, reason, now],
            )?;
            Ok(before
                .as_ref()
                .is_none_or(|(s, r, _)| s != state || r.as_deref() != reason))
        })
    }

    /// Record an SVN write before it is issued. The row becomes `pending`
    /// until [`Self::confirm_pair_tag_write`] or [`Self::abandon_pair_tag_write`].
    pub fn record_pair_tag_write(
        &self,
        repo_id: &str,
        name: &str,
        git_target_sha: Option<&str>,
        intent: &TagWriteIntent,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO pair_tags (repo_id, name, git_target_sha, state, reason, intent_id,
                intent_action, intent_git_sha, intent_svn_path, intent_source_revision,
                intent_pre_write_revision, updated_at)
             VALUES (?1, ?2, ?3, 'pending', NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (repo_id, name) DO UPDATE SET
                git_target_sha = excluded.git_target_sha,
                state = 'pending',
                reason = NULL,
                intent_id = excluded.intent_id,
                intent_action = excluded.intent_action,
                intent_git_sha = excluded.intent_git_sha,
                intent_svn_path = excluded.intent_svn_path,
                intent_source_revision = excluded.intent_source_revision,
                intent_pre_write_revision = excluded.intent_pre_write_revision,
                updated_at = excluded.updated_at",
            params![
                repo_id,
                name,
                git_target_sha,
                intent.id,
                intent.action.as_str(),
                intent.git_sha,
                intent.svn_path,
                intent.source_revision,
                intent.pre_write_revision,
                now
            ],
        )?;
        Ok(())
    }

    /// The recorded write `intent_id` is in SVN as `revision`. A created or
    /// replaced copy becomes the engine's copy; a deleted one removes the
    /// row. False when the row no longer records that intent.
    pub fn confirm_pair_tag_write(
        &self,
        repo_id: &str,
        name: &str,
        intent_id: &str,
        revision: i64,
    ) -> Result<bool, DatabaseError> {
        self.transaction(|conn| {
            let action: Option<String> = conn
                .query_row(
                    "SELECT intent_action FROM pair_tags WHERE repo_id = ?1 AND name = ?2 AND intent_id = ?3",
                    params![repo_id, name, intent_id],
                    |row| row.get(0),
                )
                .optional()?;
            match action.as_deref().and_then(TagWriteAction::parse) {
                None => Ok(false),
                Some(TagWriteAction::Delete) => {
                    conn.execute(
                        "DELETE FROM pair_tags WHERE repo_id = ?1 AND name = ?2",
                        params![repo_id, name],
                    )?;
                    Ok(true)
                }
                Some(TagWriteAction::Create | TagWriteAction::Replace) => {
                    conn.execute(
                        "UPDATE pair_tags SET
                            svn_path = intent_svn_path,
                            svn_revision_created = ?3,
                            svn_source_revision = intent_source_revision,
                            svn_copy_git_sha = intent_git_sha,
                            git_target_sha = intent_git_sha,
                            state = 'created',
                            reason = NULL,
                            intent_id = NULL,
                            intent_action = NULL,
                            intent_git_sha = NULL,
                            intent_svn_path = NULL,
                            intent_source_revision = NULL,
                            intent_pre_write_revision = NULL,
                            updated_at = ?4
                         WHERE repo_id = ?1 AND name = ?2",
                        params![repo_id, name, revision, Utc::now().to_rfc3339()],
                    )?;
                    Ok(true)
                }
            }
        })
    }

    /// The recorded write `intent_id` is known not to be in SVN. The row
    /// keeps the engine's copy it had, if any, and is planned again.
    /// `svn_copy_gone` also forgets that copy (SVN no longer has it).
    pub fn abandon_pair_tag_write(
        &self,
        repo_id: &str,
        name: &str,
        intent_id: &str,
        svn_copy_gone: bool,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let forget = if svn_copy_gone {
            "svn_path = NULL, svn_revision_created = NULL, svn_source_revision = NULL, svn_copy_git_sha = NULL,"
        } else {
            ""
        };
        conn.execute(
            &format!(
                "UPDATE pair_tags SET {forget}
                    state = CASE WHEN {copy} THEN 'created' ELSE 'waiting' END,
                    reason = NULL,
                    intent_id = NULL,
                    intent_action = NULL,
                    intent_git_sha = NULL,
                    intent_svn_path = NULL,
                    intent_source_revision = NULL,
                    intent_pre_write_revision = NULL,
                    updated_at = ?4
                 WHERE repo_id = ?1 AND name = ?2 AND intent_id = ?3",
                copy = if svn_copy_gone {
                    "0"
                } else {
                    "svn_revision_created IS NOT NULL"
                }
            ),
            params![repo_id, name, intent_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Forget a tag row: its Git tag is gone and SVN holds no copy of the engine's.
    pub fn forget_pair_tag(&self, repo_id: &str, name: &str) -> Result<(), DatabaseError> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM pair_tags WHERE repo_id = ?1 AND name = ?2 AND intent_id IS NULL",
            params![repo_id, name],
        )?;
        Ok(())
    }

    /// The SVN revision a Git commit of this pair is mapped to, either way:
    /// the revision a Git→SVN commit created, or the one an SVN→Git commit
    /// came from. `None` when the commit has no applied mapping.
    pub fn mapped_svn_revision_for_git_commit(
        &self,
        repo_id: &str,
        git_sha: &str,
    ) -> Result<Option<i64>, DatabaseError> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT svn_rev FROM sync_records
                  WHERE repo_id = ?1 AND git_sha = ?2 AND status = 'applied'
                    AND svn_rev IS NOT NULL AND svn_rev > 0
                  ORDER BY synced_at DESC LIMIT 1",
                params![repo_id, git_sha],
                |row| row.get(0),
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with_pair() -> Database {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.conn()
            .execute(
                "INSERT INTO repositories (id, name, svn_url, created_at, updated_at)
                 VALUES ('pair', 'pair', 'file:///repo', 't', 't')",
                [],
            )
            .unwrap();
        db
    }

    fn intent(id: &str, action: TagWriteAction) -> TagWriteIntent {
        TagWriteIntent {
            id: id.into(),
            action,
            git_sha: (action != TagWriteAction::Delete).then(|| "a".repeat(40)),
            svn_path: "tags/v1".into(),
            source_revision: (action != TagWriteAction::Delete).then_some(4),
            pre_write_revision: 5,
        }
    }

    #[test]
    fn settings_default_off_and_round_trip() {
        let db = db_with_pair();
        assert_eq!(
            db.tag_sync_settings("pair").unwrap(),
            Some(TagSyncSettings {
                sync_tags: false,
                svn_tags_path: None
            })
        );
        let on = TagSyncSettings {
            sync_tags: true,
            svn_tags_path: Some("tags".into()),
        };
        assert!(db.set_tag_sync_settings("pair", &on).unwrap());
        assert_eq!(db.tag_sync_settings("pair").unwrap(), Some(on.clone()));
        assert!(!db.set_tag_sync_settings("other", &on).unwrap());
        assert_eq!(db.tag_sync_settings("other").unwrap(), None);
    }

    #[test]
    fn the_pass_fingerprint_is_kept_until_the_settings_change() {
        let db = db_with_pair();
        assert_eq!(db.tag_sync_fingerprint("pair").unwrap(), None);
        db.set_tag_sync_fingerprint("pair", Some("f1")).unwrap();
        assert_eq!(
            db.tag_sync_fingerprint("pair").unwrap().as_deref(),
            Some("f1")
        );
        let settings = db.tag_sync_settings("pair").unwrap().unwrap();
        db.set_tag_sync_settings("pair", &settings).unwrap();
        assert_eq!(db.tag_sync_fingerprint("pair").unwrap(), None);
        assert_eq!(db.tag_sync_fingerprint("other").unwrap(), None);

        // The mapping summary moves with each applied record of the pair.
        let empty = db.tag_sync_mapping_progress("pair").unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO sync_records (id, repo_id, svn_rev, git_sha, direction, timestamp, synced_at, status)
                 VALUES ('1', 'pair', 3, 'aaa', 'git_to_svn', 't', 't1', 'failed'),
                        ('2', 'other', 4, 'bbb', 'git_to_svn', 't', 't2', 'applied');",
            )
            .unwrap();
        assert_eq!(db.tag_sync_mapping_progress("pair").unwrap(), empty);
        db.conn()
            .execute(
                "UPDATE sync_records SET status = 'applied' WHERE id = '1'",
                [],
            )
            .unwrap();
        assert_ne!(db.tag_sync_mapping_progress("pair").unwrap(), empty);
    }

    #[test]
    fn a_hold_is_reported_once_and_keeps_the_engine_copy() {
        let db = db_with_pair();
        assert!(db
            .set_pair_tag_status(
                "pair",
                "v1",
                Some("b"),
                state::HELD,
                Some("tag_exists_in_svn")
            )
            .unwrap());
        assert!(!db
            .set_pair_tag_status(
                "pair",
                "v1",
                Some("b"),
                state::HELD,
                Some("tag_exists_in_svn")
            )
            .unwrap());
        assert_eq!(db.held_pair_tag_count("pair").unwrap(), 1);
        // A new target with the same hold is recorded but not reported again.
        assert!(!db
            .set_pair_tag_status(
                "pair",
                "v1",
                Some("c"),
                state::HELD,
                Some("tag_exists_in_svn")
            )
            .unwrap());
        assert_eq!(
            db.pair_tag("pair", "v1")
                .unwrap()
                .unwrap()
                .git_target_sha
                .as_deref(),
            Some("c")
        );
    }

    #[test]
    fn a_write_is_recorded_then_confirmed_or_abandoned() {
        let db = db_with_pair();
        let create = intent("op-1", TagWriteAction::Create);
        db.record_pair_tag_write("pair", "v1", create.git_sha.as_deref(), &create)
            .unwrap();
        let row = db.pair_tag("pair", "v1").unwrap().unwrap();
        assert_eq!(row.state, state::PENDING);
        assert_eq!(row.intent.as_ref(), Some(&create));
        assert_eq!(row.engine_copy(), None);
        // Another intent id does not confirm it.
        assert!(!db.confirm_pair_tag_write("pair", "v1", "op-2", 6).unwrap());
        assert!(db.confirm_pair_tag_write("pair", "v1", "op-1", 6).unwrap());
        let row = db.pair_tag("pair", "v1").unwrap().unwrap();
        assert_eq!(row.state, state::CREATED);
        assert_eq!(row.engine_copy(), Some(("tags/v1", 6)));
        assert_eq!(row.svn_source_revision, Some(4));
        assert!(row.intent.is_none());

        // A replace that did not reach SVN leaves the copy the engine had.
        let replace = intent("op-3", TagWriteAction::Replace);
        db.record_pair_tag_write("pair", "v1", Some("d"), &replace)
            .unwrap();
        db.abandon_pair_tag_write("pair", "v1", "op-3", false)
            .unwrap();
        let row = db.pair_tag("pair", "v1").unwrap().unwrap();
        assert_eq!(
            (row.state.as_str(), row.engine_copy()),
            (state::CREATED, Some(("tags/v1", 6)))
        );

        // A delete in SVN removes the row.
        let delete = intent("op-4", TagWriteAction::Delete);
        db.record_pair_tag_write("pair", "v1", None, &delete)
            .unwrap();
        // A pending row is not forgotten.
        db.forget_pair_tag("pair", "v1").unwrap();
        assert!(db.pair_tag("pair", "v1").unwrap().is_some());
        assert!(db.confirm_pair_tag_write("pair", "v1", "op-4", 7).unwrap());
        assert!(db.pair_tag("pair", "v1").unwrap().is_none());
    }

    #[test]
    fn mapping_reads_applied_records_of_this_pair_only() {
        let db = db_with_pair();
        db.conn()
            .execute_batch(
                "INSERT INTO sync_records (id, repo_id, svn_rev, git_sha, direction, timestamp, synced_at, status)
                 VALUES ('1', 'pair', 3, 'aaa', 'git_to_svn', 't', 't1', 'applied'),
                        ('2', 'pair', 4, 'bbb', 'git_to_svn', 't', 't2', 'failed'),
                        ('3', 'other', 5, 'ccc', 'svn_to_git', 't', 't3', 'applied');",
            )
            .unwrap();
        assert_eq!(
            db.mapped_svn_revision_for_git_commit("pair", "aaa")
                .unwrap(),
            Some(3)
        );
        assert_eq!(
            db.mapped_svn_revision_for_git_commit("pair", "bbb")
                .unwrap(),
            None
        );
        assert_eq!(
            db.mapped_svn_revision_for_git_commit("pair", "ccc")
                .unwrap(),
            None
        );
    }
}
