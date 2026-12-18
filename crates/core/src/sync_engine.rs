//! Bidirectional SVN <-> Git synchronization engine.
//!
//! The [`SyncEngine`] is the heart of RepoSync. It implements a state machine
//! that orchestrates each sync cycle:
//!
//! 1. Fetch new SVN revisions since the last watermark.
//! 2. Fetch new Git commits since the last watermark.
//! 3. Detect conflicts between overlapping changes.
//! 4. If no conflicts (or auto-merge succeeds), apply changes in both directions.
//! 5. Update watermarks, commit map, and audit log.
//!
//! A lock mechanism prevents concurrent sync cycles.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use crate::config::{AppConfig, SvnLayout};
use crate::conflict::detector::{ChangeKind, ConflictDetector, FileChange};
use crate::conflict::merger::Merger;
use crate::conflict::Conflict;
use crate::db::Database;
use crate::errors::SyncError;
use crate::git::client::GitClient;
use crate::identity::IdentityMapper;
use crate::models::AuditEntry;
use crate::svn::client::SvnClient;

// ---------------------------------------------------------------------------
// Sync state machine
// ---------------------------------------------------------------------------

/// States of a sync cycle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    Idle,
    Detecting,
    Applying,
    Committed,
    ConflictFound,
    QueuedForResolution,
    ResolutionApplied,
}

impl std::fmt::Display for SyncState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "idle"),
            Self::Detecting => write!(f, "detecting"),
            Self::Applying => write!(f, "applying"),
            Self::Committed => write!(f, "committed"),
            Self::ConflictFound => write!(f, "conflict_found"),
            Self::QueuedForResolution => write!(f, "queued_for_resolution"),
            Self::ResolutionApplied => write!(f, "resolution_applied"),
        }
    }
}

/// A single commit synced during a cycle (for rich notifications).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedCommit {
    /// "svn_to_git" or "git_to_svn"
    pub direction: String,
    /// Author name (Git author or SVN committer)
    pub author: String,
    /// Full commit message (first line used as summary)
    pub message: String,
    /// Number of files changed
    pub files_changed: usize,
    /// Short identifier — SVN revision ("r1234") or Git SHA prefix ("abc1234")
    pub revision_id: String,
}

/// Statistics from a single sync cycle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStats {
    pub svn_to_git_count: usize,
    pub git_to_svn_count: usize,
    pub conflicts_detected: usize,
    pub conflicts_auto_resolved: usize,
    pub started_at: String,
    pub completed_at: Option<String>,
    /// Recent commit messages synced in this cycle (for notifications).
    pub recent_messages: Vec<String>,
    /// Rich commit details for Teams notifications (max 10).
    pub synced_commits: Vec<SyncedCommit>,
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Marker string embedded in sync-generated commit messages for echo detection.
const SYNC_MARKER: &str = "[reposync]";

/// The bidirectional sync engine.
pub struct SyncEngine {
    config: AppConfig,
    db: Database,
    svn_client: std::sync::Mutex<SvnClient>,
    git_client: Arc<std::sync::Mutex<GitClient>>,
    identity_mapper: Arc<IdentityMapper>,
    /// Atomic flag preventing concurrent sync cycles.
    running: Arc<AtomicBool>,
    started_at: chrono::DateTime<Utc>,
    /// Optional repo ID for per-repo credential and watermark keys.
    repo_id: Option<String>,
    /// LFS threshold in bytes. Files larger than this are tracked via Git LFS.
    /// 0 means LFS is disabled.
    lfs_threshold_bytes: u64,
    /// Allowed path prefixes for Git-to-SVN sync. Empty means no restriction.
    allowed_paths: Vec<String>,
    /// Blocked path patterns for Git-to-SVN sync. Empty means no blocked patterns.
    blocked_patterns: Vec<String>,
}

impl SyncEngine {
    /// Create a new sync engine with all required dependencies.
    pub fn new(
        config: AppConfig,
        db: Database,
        svn_client: SvnClient,
        git_client: GitClient,
        identity_mapper: Arc<IdentityMapper>,
    ) -> Self {
        info!("initializing sync engine");
        Self {
            config,
            db,
            svn_client: std::sync::Mutex::new(svn_client),
            git_client: Arc::new(std::sync::Mutex::new(git_client)),
            identity_mapper,
            running: Arc::new(AtomicBool::new(false)),
            started_at: Utc::now(),
            repo_id: None,
            lfs_threshold_bytes: 0,
            allowed_paths: Vec::new(),
            blocked_patterns: Vec::new(),
        }
    }

    /// Set the repository ID for per-repo credential and watermark keys.
    pub fn set_repo_id(&mut self, id: String) {
        self.repo_id = Some(id);
    }

    /// Set the LFS threshold in bytes. Files larger than this will be
    /// tracked via Git LFS during SVN-to-Git sync.
    pub fn set_lfs_threshold_bytes(&mut self, threshold: u64) {
        self.lfs_threshold_bytes = threshold;
    }

    /// Set path validation rules for Git-to-SVN sync.
    pub fn set_path_rules(&mut self, allowed: Vec<String>, blocked: Vec<String>) {
        self.allowed_paths = allowed;
        self.blocked_patterns = blocked;
    }

    /// Validate file paths against allowed/blocked rules.
    fn validate_file_paths(
        &self,
        files: &[(String, String, Option<Vec<u8>>)],
    ) -> Result<(), Vec<String>> {
        validate_file_paths_impl(&self.allowed_paths, &self.blocked_patterns, files)
    }

    /// Return the kv_state key for the last SVN revision watermark.
    /// Uses per-repo key if repo_id is set, otherwise global key.
    fn svn_rev_key(&self) -> String {
        match &self.repo_id {
            Some(rid) if !rid.is_empty() => format!("last_svn_rev_{}", rid),
            _ => "last_svn_rev".to_string(),
        }
    }

    /// Return the effective repo_id if set and non-empty, for repo-table watermark operations.
    fn effective_repo_id(&self) -> Option<&str> {
        self.repo_id.as_deref().filter(|id| !id.is_empty())
    }

    /// Return a reference to the database.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Return a reference to the configuration.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Return a reference to the identity mapper.
    pub fn identity_mapper(&self) -> &IdentityMapper {
        &self.identity_mapper
    }

    /// Check if a sync cycle is currently running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    // -----------------------------------------------------------------------
    // Main entry point
    // -----------------------------------------------------------------------

    /// Execute one full sync cycle.
    ///
    /// Returns statistics about what was synced, or an error if something
    /// went wrong. Conflicts that can be auto-merged are handled inline;
    /// conflicts that require manual resolution are recorded in the database
    /// and the cycle still returns `Ok` (with the conflict count in stats).
    ///
    /// The sync lock is released via a drop guard so it is freed even if
    /// the cycle panics.
    pub async fn run_sync_cycle(&self) -> Result<SyncStats, SyncError> {
        // Acquire the sync lock.
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(SyncError::AlreadyRunning {
                started_at: self.started_at.to_rfc3339(),
            });
        }

        // RAII guard that clears the running flag on drop (even on panic).
        let _guard = SyncLockGuard(self.running.clone());

        // Hot-reload credentials from DB (changed via Setup Wizard).
        self.reload_credentials();

        let mut stats = SyncStats {
            started_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };

        // Store the sync state
        let _ = self.db.set_state("sync_state", "detecting");

        let result = self.do_sync_cycle(&mut stats).await;

        // Record completion
        let (final_state, details) = match &result {
            Ok(()) => (
                "idle",
                format!(
                    "svn->git: {}, git->svn: {}, conflicts: {}",
                    stats.svn_to_git_count, stats.git_to_svn_count, stats.conflicts_detected
                ),
            ),
            Err(e) => ("error", format!("sync failed: {}", e)),
        };

        let _ = self.db.set_state("sync_state", final_state);
        let _ = self.db.set_state("last_sync_at", &Utc::now().to_rfc3339());
        stats.completed_at = Some(Utc::now().to_rfc3339());

        // Update per-repo sync status and error count
        if let Some(rid) = self.effective_repo_id() {
            let _ = self.db.update_repo_sync_status(rid, final_state);
            if result.is_err() {
                let _ = self.db.increment_repo_error_count(rid);
            }
        }

        // Audit log
        let audit = if result.is_ok() {
            AuditEntry::success("sync_cycle", &details)
        } else {
            AuditEntry::failure("sync_cycle", &details)
        };
        let _ = self.db.insert_audit_entry(&audit);

        // Lock is released by _guard drop (happens here at scope end).
        result.map(|()| stats)
    }

    /// Get a status summary.
    pub fn get_status(&self) -> Result<crate::models::SyncStatus, SyncError> {
        // Use the consolidated summary query to reduce mutex acquisitions
        // (1 query instead of 8+ separate queries).
        let summary = self
            .db
            .get_status_summary(self.repo_id.as_deref())
            .map_err(SyncError::DatabaseError)?;

        let last_sync_at = summary.last_sync_at.and_then(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        // SVN rev and git hash need per-repo key lookups not in the summary
        let last_svn_rev = match self
            .db
            .get_state(&self.svn_rev_key())
            .map_err(SyncError::DatabaseError)?
        {
            Some(s) => s.parse::<i64>().ok(),
            None => self
                .db
                .get_last_svn_revision()
                .map_err(SyncError::DatabaseError)?,
        };
        let last_git_hash = match self
            .db
            .get_state("last_git_hash")
            .map_err(SyncError::DatabaseError)?
        {
            Some(s) if !s.is_empty() => Some(s),
            _ => self
                .db
                .get_last_git_hash()
                .map_err(SyncError::DatabaseError)?,
        };
        let last_error_at = self.db.last_error_at().map_err(SyncError::DatabaseError)?;

        let uptime = (Utc::now() - self.started_at).num_seconds().max(0) as u64;

        Ok(crate::models::SyncStatus {
            state: crate::models::SyncState::from_str_val(&summary.sync_state),
            last_sync_at,
            last_svn_revision: last_svn_rev,
            last_git_hash,
            total_syncs: summary.total_syncs,
            total_conflicts: summary.total_conflicts,
            active_conflicts: summary.active_conflicts,
            total_errors: summary.recent_errors,
            last_error_at,
            uptime_secs: uptime,
        })
    }

    // -----------------------------------------------------------------------
    // Inner sync cycle logic
    // -----------------------------------------------------------------------

    async fn do_sync_cycle(&self, stats: &mut SyncStats) -> Result<(), SyncError> {
        // 1. Fetch changes from both sides.
        let (svn_changes, svn_read_complete) = self.fetch_svn_changes().await?;
        // After a repaired re-read only part of the SVN range is known. Git
        // changes must not be checked against or applied over revisions this
        // cycle never read; they wait for the next poll.
        // The fetch still runs: it is the cycle's only pull, and SVN -> Git
        // must commit on an up-to-date mirror. The Git cursor only moves when
        // changes are applied, so discarding them here loses nothing.
        let mut git_changes = self.fetch_git_changes().await?;
        if !svn_read_complete {
            git_changes.clear();
        }

        // 2. Detect conflicts.
        let conflicts = self.detect_conflicts_internal(&svn_changes, &git_changes);
        stats.conflicts_detected = conflicts.len();

        if !conflicts.is_empty() {
            info!(count = conflicts.len(), "conflicts detected");
            let _ = self.db.set_state("sync_state", "conflict_found");

            for conflict in &conflicts {
                if self.config.sync.auto_merge && self.try_auto_merge(conflict) {
                    stats.conflicts_auto_resolved += 1;
                } else {
                    // Persist unresolved conflict
                    let mut db_conflict = crate::models::Conflict::new(conflict.file_path.clone());
                    db_conflict.svn_content = conflict.svn_content.clone();
                    db_conflict.git_content = conflict.git_content.clone();
                    db_conflict.base_content = conflict.base_content.clone();
                    db_conflict.svn_revision = conflict.svn_rev;
                    db_conflict.git_hash = conflict.git_sha.clone();
                    db_conflict.repo_id = self.repo_id.clone();
                    let _ = self.db.insert_conflict(&db_conflict);
                }
            }
        }

        // 3. Apply SVN -> Git.
        let _ = self.db.set_state("sync_state", "applying");
        stats.svn_to_git_count = self.sync_svn_to_git(&svn_changes).await?;

        // 4. Apply Git -> SVN.
        stats.git_to_svn_count = self.sync_git_to_svn(&git_changes).await?;

        // Collect commit details for notifications (max 10 commits)
        for change in &svn_changes {
            let first_line = change.message.lines().next().unwrap_or("").to_string();
            if !first_line.is_empty() && stats.recent_messages.len() < 5 {
                stats.recent_messages.push(first_line);
            }
            if stats.synced_commits.len() < 10 {
                stats.synced_commits.push(SyncedCommit {
                    direction: "svn_to_git".to_string(),
                    author: change.author.clone(),
                    message: change.message.clone(),
                    files_changed: change.changed_files.len(),
                    revision_id: format!("r{}", change.revision),
                });
            }
        }
        for change in &git_changes {
            let first_line = change.message.lines().next().unwrap_or("").to_string();
            if !first_line.is_empty() && stats.recent_messages.len() < 5 {
                stats.recent_messages.push(first_line);
            }
            if stats.synced_commits.len() < 10 {
                stats.synced_commits.push(SyncedCommit {
                    direction: "git_to_svn".to_string(),
                    author: change.author_name.clone(),
                    message: change.message.clone(),
                    files_changed: change.changed_files.len(),
                    revision_id: if change.sha.len() >= 7 {
                        change.sha[..7].to_string()
                    } else {
                        change.sha.clone()
                    },
                });
            }
        }

        info!(
            svn_to_git = stats.svn_to_git_count,
            git_to_svn = stats.git_to_svn_count,
            "sync cycle completed"
        );

        Ok(())
    }

    // -----------------------------------------------------------------------
    // SVN -> Git
    // -----------------------------------------------------------------------

    /// Apply SVN changes to the Git repository.
    ///
    /// For each SVN revision:
    /// 1. Get the unified diff from SVN.
    /// 2. Apply the diff to the Git working tree.
    /// 3. Commit with the mapped Git identity and a `[reposync]` marker.
    /// 4. Push to the remote.
    /// 5. Only then record the sync in the database.
    async fn sync_svn_to_git(&self, svn_changes: &[SvnChangeSet]) -> Result<usize, SyncError> {
        let mut count = 0;

        for change in svn_changes {
            if Self::is_svn_echo(&change.message) {
                debug!(rev = change.revision, "skipping echo SVN revision");
                continue;
            }

            let git_identity = self
                .identity_mapper
                .svn_to_git(&change.author)
                .map_err(SyncError::IdentityError)?;

            // 1. Get the SVN diff for this revision.
            let svn = self
                .svn_client
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let diff = svn
                .diff_full(change.revision)
                .await
                .map_err(SyncError::SvnError)?;

            // Get the git repo path before locking, for apply_diff_to_path.
            let repo_path = {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                git.repo_path().to_path_buf()
            };

            // 2. Apply the diff to the Git working tree.
            // Try git apply first; fall back to export-based copy if the diff
            // is empty or in a format git cannot parse (e.g. SVN property-only
            // changes or initial adds).
            // When using standard layout, strip the trunk prefix from diff paths
            // so they match the git repository structure.
            let processed_diff = if self.config.svn.layout == SvnLayout::Standard {
                let tp = self.config.svn.trunk_path.trim_matches('/');
                if !tp.is_empty() {
                    diff.replace(&format!("a/{}/", tp), "a/")
                        .replace(&format!("b/{}/", tp), "b/")
                } else {
                    diff
                }
            } else {
                diff
            };
            // Convert SVN diff format to git-compatible format:
            // - SVN uses "(nonexistent)" for deleted files; git needs "/dev/null"
            // - SVN uses "(revision N)" for existing files; git needs actual paths
            // Without this, git apply treats deletions as "truncate to empty"
            // instead of removing the file.
            let git_diff = convert_svn_diff_to_git(&processed_diff);

            debug!(
                rev = change.revision,
                raw_diff_lines = processed_diff.lines().count(),
                converted_diff_preview = %git_diff.lines().take(6).collect::<Vec<_>>().join(" | "),
                "SVN diff converted for git apply"
            );

            let diff_applied = if !git_diff.trim().is_empty() {
                match apply_diff_to_path(&repo_path, &git_diff).await {
                    Ok(()) => {
                        // Verify the diff put the right files at the right places.
                        // changed_files paths are repo-ROOT-relative (carry the
                        // branch prefix, e.g. "/trunk/docs/foo.txt"); the git
                        // mirror's layout is BRANCH-stripped, so the expected
                        // location is "<repo_path>/docs/foo.txt". When `git apply
                        // -p0` consumes the SVN diff as-is, files can land at
                        // "<repo_path>/trunk/docs/foo.txt" instead — superficially
                        // "applied" but at the wrong path. Detect that and treat
                        // it as a failure so the materialize fallback (which strips
                        // the branch prefix correctly) takes over. Deletes ("D")
                        // are expected to leave the path absent, so skip them.
                        let branch_prefix = self
                            .effective_repo_id()
                            .and_then(|rid| self.db.get_repository(rid).ok().flatten())
                            .map(|r| r.svn_branch.trim_matches('/').to_string())
                            .unwrap_or_default();
                        let mut all_placed = true;
                        for cf in &change.changed_files {
                            if cf.action == "D" {
                                continue;
                            }
                            let raw = cf.path.trim_start_matches('/');
                            let rel = if branch_prefix.is_empty() {
                                raw
                            } else {
                                raw.strip_prefix(&format!("{}/", branch_prefix))
                                    .unwrap_or(raw)
                            };
                            if repo_path.join(rel).exists() {
                                info!(path = rel, "git apply placed file at correct path");
                            } else {
                                warn!(
                                    path = rel,
                                    rev = change.revision,
                                    "git apply succeeded but file NOT at expected branch-stripped path; will materialize"
                                );
                                all_placed = false;
                            }
                        }
                        all_placed
                    }
                    Err(e) => {
                        warn!(rev = change.revision, error = %e, "git apply failed");
                        false
                    }
                }
            } else {
                false
            };

            // If the diff is empty AND the changeset has no changed files,
            // this is a metadata-only revision (branch creation, property
            // change, svn:mergeinfo update, etc.). Skip it — there's nothing
            // to commit and falling back to a full SVN export would create a
            // massive commit touching every file, which can trigger remote
            // pre-receive hook rejections and OOM on push.
            if !diff_applied && processed_diff.trim().is_empty() && change.changed_files.is_empty()
            {
                info!(
                    rev = change.revision,
                    "skipping SVN revision with empty diff and no changed files (metadata-only)"
                );
                // Advance the watermark so we don't re-process this revision.
                let per_repo_key = self
                    .effective_repo_id()
                    .map(|rid| format!("last_svn_rev_{}", rid));
                if let Some(ref key) = per_repo_key {
                    let _ = self.db.set_state(key, &change.revision.to_string());
                }
                if let Some(ref rid) = self.repo_id {
                    let _ = self.db.advance_svn_watermark(rid, change.revision);
                }
                continue;
            }

            if !diff_applied {
                // Patch-based application failed. This is usually a context
                // mismatch: the mirror's content has drifted from / fallen
                // behind SVN's pre-revision state, and a plain `svn diff` has no
                // `index` line for git's 3-way fallback ("repository lacks the
                // necessary blob to perform 3-way merge"). It is also vulnerable
                // to CRLF and svn:keyword expansion.
                //
                // Rather than skip and strand the revision, reconstruct it by
                // materializing the revision's CHANGED FILES directly from SVN
                // (exact bytes via `svn export`). This is scoped to the changed
                // files only — NOT a full export — so it does not create massive
                // commits, and the LFS enforcement step below + the commit-time
                // LFS clean filter keep large files as pointers, avoiding the
                // pitfalls that got the blanket export fallback disabled.
                warn!(
                    rev = change.revision,
                    files = change.changed_files.len(),
                    "git apply failed; materializing changed files from SVN at this revision"
                );
                // The synced branch path (e.g. "trunk" or "branches/dev/ChrisC")
                // from the repo config. changed_files paths are repository-root-
                // relative (e.g. "trunk/source/foo"), but `self.url`/`svn export`
                // and the git mirror are relative to the branch, so strip it.
                let branch_prefix = self
                    .effective_repo_id()
                    .and_then(|rid| self.db.get_repository(rid).ok().flatten())
                    .map(|r| r.svn_branch.trim_matches('/').to_string())
                    .unwrap_or_default();
                let mut materialized = !change.changed_files.is_empty();
                for cf in &change.changed_files {
                    let raw = cf.path.trim_start_matches('/');
                    let rel = if branch_prefix.is_empty() {
                        raw
                    } else if raw == branch_prefix {
                        // bare branch-root dir entry — nothing file-level to materialize
                        ""
                    } else {
                        raw.strip_prefix(&format!("{}/", branch_prefix))
                            .unwrap_or(raw)
                    };
                    if rel.is_empty() {
                        continue;
                    }
                    let dest = repo_path.join(rel);
                    if cf.action == "D" {
                        // SVN "D" deletes a file OR a directory, and SVN reports
                        // the deletion only at the directory level (not per
                        // descendant). remove_file errors with EISDIR on a
                        // directory, so dispatch on the actual type:
                        // remove_dir_all clears the directory and every tracked
                        // child so the commit records all the deletions.
                        // symlink_metadata avoids recursing through a symlinked
                        // dir, and a missing path is treated as already-deleted
                        // (idempotent — e.g. a parent dir delete already removed
                        // this child earlier in the loop).
                        match std::fs::symlink_metadata(&dest) {
                            Ok(meta) => {
                                let res = if meta.is_dir() {
                                    std::fs::remove_dir_all(&dest)
                                } else {
                                    std::fs::remove_file(&dest)
                                };
                                if let Err(e) = res {
                                    warn!(path = rel, error = %e, "materialize: failed to remove deleted path");
                                    materialized = false;
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                warn!(path = rel, error = %e, "materialize: stat failed for deleted path");
                                materialized = false;
                                break;
                            }
                        }
                    } else {
                        if let Some(parent) = dest.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if let Err(e) = svn.export(rel, change.revision, &dest).await {
                            warn!(path = rel, rev = change.revision, error = %e, "materialize: svn export failed");
                            materialized = false;
                            break;
                        }
                    }
                }
                if !materialized {
                    // Could not reconstruct this revision from SVN. Do NOT advance
                    // the watermark; stop the cycle so the revision is retried on
                    // the next poll (no stranding).
                    warn!(
                        rev = change.revision,
                        "could not materialize revision from SVN; stopping cycle to retry next poll"
                    );
                    let _ = self.db.insert_audit_log_with_repo(
                        "svn_to_git_skip",
                        Some("svn_to_git"),
                        Some(change.revision),
                        None,
                        Some(&change.author),
                        Some(&format!(
                            "r{}: git apply failed and SVN materialization failed; will retry. Message: {}",
                            change.revision,
                            change.message.lines().next().unwrap_or("")
                        )),
                        false,
                        self.effective_repo_id(),
                    );
                    break;
                }
                info!(
                    rev = change.revision,
                    "materialized revision from SVN export (git apply fallback)"
                );
                // Fall through to LFS enforcement + commit/push below.
            }

            // 2b. LFS enforcement: after applying changes, scan modified files
            // and ensure any above the LFS threshold are tracked via .gitattributes.
            if self.lfs_threshold_bytes > 0 {
                let changed_files: Vec<String> = change
                    .changed_files
                    .iter()
                    .filter_map(|cf| {
                        // Strip trunk prefix for standard layout
                        let path = if self.config.svn.layout == SvnLayout::Standard {
                            let tp = self.config.svn.trunk_path.trim_matches('/');
                            if !tp.is_empty() {
                                cf.path
                                    .strip_prefix(&format!("/{}/", tp))
                                    .or_else(|| cf.path.strip_prefix(&format!("{}/", tp)))
                                    .unwrap_or(&cf.path)
                            } else {
                                &cf.path
                            }
                        } else {
                            &cf.path
                        };
                        let clean = path.trim_start_matches('/');
                        if clean.is_empty() {
                            None
                        } else {
                            Some(clean.to_string())
                        }
                    })
                    .collect();

                for rel_path in &changed_files {
                    let full_path = repo_path.join(rel_path);
                    if let Ok(meta) = std::fs::metadata(&full_path) {
                        if meta.len() > self.lfs_threshold_bytes {
                            let pattern = crate::lfs::pattern_for_path(rel_path);
                            if let Err(e) = crate::lfs::ensure_lfs_tracked(&repo_path, &pattern) {
                                warn!(
                                    path = rel_path.as_str(),
                                    size = meta.len(),
                                    threshold = self.lfs_threshold_bytes,
                                    error = %e,
                                    "failed to update .gitattributes for LFS tracking"
                                );
                            } else {
                                info!(
                                    path = rel_path.as_str(),
                                    size = meta.len(),
                                    threshold = self.lfs_threshold_bytes,
                                    pattern = pattern.as_str(),
                                    "LFS: large file detected during sync, .gitattributes updated"
                                );
                            }
                        }
                    }
                }
            }

            // 2c. Cleanup: remove top-level git working-tree entries that are
            // NOT in SVN at the current revision.
            //
            // Historical purpose: prevent legacy "wrong path" files (e.g.
            // SLS/ instead of source/SLS/ from earlier bugs) from being
            // re-staged by `git add --all`. The previous heuristic derived
            // "legit" from the first component of the CURRENT revision's
            // changed_files, then hard-coded `source` and `config`. That
            // logic was destructive: an SVN rev that changed one file under
            // `docs/` would shrink legit_toplevel to `{docs, source, config}`
            // and delete everything else (README, Makefile, src, assets,
            // tests, …). It mass-deleted the sandbox mirror on r6502.
            //
            // Authoritative truth instead: ask SVN what the branch root
            // looks like at this rev. Anything in the git mirror that is
            // not in that listing is safe to delete. Fail safe: if we cannot
            // reach SVN, skip cleanup so we never delete based on bad info.
            {
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                match svn.list_top(change.revision).await {
                    Ok(entries) => {
                        let legit_toplevel: std::collections::HashSet<String> = entries
                            .into_iter()
                            .map(|e| e.trim_matches('/').to_string())
                            .filter(|n| !n.is_empty())
                            .collect();
                        if let Ok(dir_entries) = std::fs::read_dir(&repo_path) {
                            for entry in dir_entries.flatten() {
                                let name = entry.file_name().to_string_lossy().to_string();
                                if name.starts_with('.') {
                                    continue;
                                }
                                if legit_toplevel.contains(&name) {
                                    continue;
                                }
                                let path = entry.path();
                                if path.is_dir() {
                                    info!(
                                        path = %path.display(),
                                        "cleanup: removing top-level dir not present in SVN at rev"
                                    );
                                    let _ = std::fs::remove_dir_all(&path);
                                } else if !name.ends_with(".gitattributes") {
                                    info!(
                                        path = %path.display(),
                                        "cleanup: removing top-level file not present in SVN at rev"
                                    );
                                    let _ = std::fs::remove_file(&path);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            rev = change.revision,
                            error = %e,
                            "could not list SVN branch root for top-level cleanup; skipping (fail safe)"
                        );
                    }
                }
            }

            // 3. Commit with identity and sync marker.
            let commit_message = format!(
                "{}\n\n{} synced from SVN r{}",
                change.message, SYNC_MARKER, change.revision
            );

            // Wrap commit+push in block_in_place so the synchronous git
            // CLI call doesn't block the tokio async runtime (which would
            // make the web UI unresponsive during pushes).
            //
            // IMPORTANT: If the push fails, we must roll back the commit
            // so it doesn't poison future pushes. Otherwise the local git
            // history accumulates unpushable commits that block all
            // subsequent syncs.
            let committed: Option<String> = tokio::task::block_in_place(|| {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());

                // Save HEAD before committing so we can roll back on push failure
                let pre_commit_head = git.head_sha().ok();

                // Use commit_via_cli instead of libgit2's commit() so that
                // the git CLI's LFS clean filter runs.  libgit2 does not
                // support LFS filters and will fail with "failed to read
                // file into stream" when LFS-tracked files are present.
                // Preserve the original SVN commit timestamp as the git
                // author date so the visible commit history reflects when
                // the change was actually made in SVN — not when reposync
                // mirrored it. Without this, every commit on the git side
                // looks like it happened at sync wallclock and any sync
                // delay is invisible from `git log` / the Gitea dashboard.
                let oid = match git.commit_via_cli(
                    &commit_message,
                    &git_identity.name,
                    &git_identity.email,
                    "reposync",
                    "sync@reposync.local",
                    Some(&change.date),
                ) {
                    Ok(oid) => oid,
                    // No-op revision: nothing staged (e.g. a delete of a path
                    // already absent from the mirror, or exported bytes identical
                    // to what is already committed). HEAD is unchanged so there is
                    // nothing to push; signal a no-op to the caller rather than
                    // erroring the whole cycle.
                    Err(crate::errors::GitError::NothingToCommit) => return Ok(None),
                    Err(e) => return Err(SyncError::GitError(e)),
                };

                // 4. Push to remote.
                let branch = &self.config.github.default_branch;
                match git.push("origin", branch) {
                    Ok(()) => Ok::<_, SyncError>(Some(oid.to_string())),
                    Err(push_err) => {
                        // Push failed — roll back the commit to keep local
                        // history clean. The next sync cycle will re-detect
                        // the SVN change and retry.
                        warn!(
                            sha = %oid,
                            error = %push_err,
                            "git push failed, rolling back commit to prevent history poisoning"
                        );
                        if let Some(ref prev_sha) = pre_commit_head {
                            if let Err(reset_err) = git.reset_hard(prev_sha) {
                                error!(
                                    error = %reset_err,
                                    "CRITICAL: failed to roll back git commit after push failure — manual intervention may be needed"
                                );
                            } else {
                                info!(
                                    rolled_back_to = %prev_sha,
                                    "successfully rolled back git commit after push failure"
                                );
                            }
                        }
                        Err(SyncError::GitError(push_err))
                    }
                }
            })?;

            // Resolve the git SHA to record. `None` means the revision was a
            // no-op (the diff/materialize produced no net change — e.g. a delete
            // of an already-absent path). Treat it like a metadata-only revision:
            // record it as applied at the UNCHANGED HEAD so the watermark advances
            // and the self-heal clamp (which pulls back to the max applied svn_rev)
            // won't claw it back and re-process it every cycle. This is what kept
            // a trailing no-op revision erroring `nothing to commit` forever.
            let git_sha = match committed {
                Some(sha) => sha,
                None => {
                    let head = tokio::task::block_in_place(|| {
                        self.git_client
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .head_sha()
                            .ok()
                    });
                    match head {
                        Some(h) => {
                            info!(
                                rev = change.revision,
                                head = %h,
                                "revision produced no git changes; recording no-op at current HEAD"
                            );
                            h
                        }
                        None => {
                            // HEAD unreadable (unexpected on a valid mirror).
                            // Advance the watermark so we don't get stuck, but
                            // skip recording an applied record this cycle.
                            warn!(
                                rev = change.revision,
                                "no-op revision but HEAD unreadable; advancing watermark without record"
                            );
                            if let Some(rid) = self.effective_repo_id() {
                                let _ = self.db.advance_svn_watermark(rid, change.revision);
                            }
                            let _ = self
                                .db
                                .set_state(&self.svn_rev_key(), &change.revision.to_string());
                            continue;
                        }
                    }
                }
            };

            // 5. Record the sync only after successful write.
            let record = crate::models::SyncRecord {
                id: uuid::Uuid::new_v4().to_string(),
                repo_id: self.effective_repo_id().map(|s| s.to_string()),
                svn_revision: Some(change.revision),
                git_hash: Some(git_sha.clone()),
                direction: crate::models::SyncDirection::SvnToGit,
                author: change.author.clone(),
                message: change.message.clone(),
                timestamp: Utc::now(),
                synced_at: Utc::now(),
                status: crate::models::SyncRecordStatus::Applied,
            };
            self.db
                .insert_sync_record(&record)
                .map_err(SyncError::DatabaseError)?;
            debug!(
                record_id = %record.id,
                direction = "svn_to_git",
                svn_rev = change.revision,
                git_sha = %&git_sha[..12.min(git_sha.len())],
                "sync_record created"
            );

            // Update the SVN watermark (dual-write: kv_state + repo table).
            let _ = self
                .db
                .set_state(&self.svn_rev_key(), &change.revision.to_string());
            if let Some(rid) = self.effective_repo_id() {
                debug!(
                    repo_id = %rid,
                    new_svn_rev = change.revision,
                    new_git_sha = %&git_sha[..12.min(git_sha.len())],
                    "watermark updated"
                );
                let _ = self
                    .db
                    .update_repo_watermark(rid, change.revision, &git_sha);
                let _ = self.db.increment_repo_sync_count(rid);
            }

            count += 1;

            // Audit log for successful sync
            let _ = self.db.insert_audit_log_with_repo(
                "sync_cycle",
                Some("svn_to_git"),
                Some(change.revision),
                Some(&git_sha),
                Some(&change.author),
                Some(&format!(
                    "synced SVN r{} -> Git {}",
                    change.revision,
                    &git_sha[..8.min(git_sha.len())]
                )),
                true,
                self.repo_id.as_deref(),
            );

            info!(
                rev = change.revision,
                git_sha = %git_sha,
                git_name = %git_identity.name,
                "synced SVN r{} -> Git {}",
                change.revision,
                &git_sha[..8.min(git_sha.len())]
            );
        }

        Ok(count)
    }

    // -----------------------------------------------------------------------
    // Git -> SVN
    // -----------------------------------------------------------------------

    /// Apply Git changes to the SVN repository.
    ///
    /// For each Git commit:
    /// 1. Get the changed files from the commit.
    /// 2. Copy changed files into the SVN working copy.
    /// 3. Stage additions/deletions with `svn add`/`svn rm`.
    /// 4. Commit to SVN with a `[reposync]` marker.
    /// 5. Only then record the sync in the database.
    async fn sync_git_to_svn(&self, git_changes: &[GitChangeSet]) -> Result<usize, SyncError> {
        let mut count = 0;

        // Reuse a single SVN working copy across all commits (P4 optimization).
        // Create the tempdir once and use `svn update` between commits instead
        // of a fresh `checkout_head` per commit.
        let svn_wc_dir = tempfile::tempdir()
            .map_err(|e| SyncError::SvnError(crate::errors::SvnError::IoError(e)))?;
        let mut svn_wc_initialized = false;

        for change in git_changes {
            if Self::is_echo_commit(&change.message) {
                debug!(sha = %change.sha, "skipping echo Git commit");
                continue;
            }

            let svn_username = self
                .identity_mapper
                .git_to_svn(&change.author_name, &change.author_email)
                .map_err(SyncError::IdentityError)?;

            // 1. Get changed files and their contents from the Git commit.
            //    Lock is scoped in a block so the guard is dropped before any
            //    .await (std::sync::MutexGuard is !Send).
            let file_contents = {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                // Use the pre-populated changed_files from fetch_git_changes
                // instead of re-calling get_changed_files (P5 optimization).
                let contents: Vec<(String, String, Option<Vec<u8>>)> = change
                    .changed_files
                    .iter()
                    .map(|f| {
                        let (action, path) = (&f.action, &f.path);
                        let content = if action != "D" {
                            git.get_file_content_at_commit(&change.sha, path)
                                .ok()
                                .flatten()
                        } else {
                            None
                        };
                        (action.clone(), path.clone(), content)
                    })
                    .collect();
                contents
            };

            // 1b. EARLY filter: remove files that don't match allowed_paths
            // BEFORE copying to SVN WC. This prevents svn add from failing
            // on paths like SLS/ that don't exist in the SVN branch structure.
            let file_contents: Vec<(String, String, Option<Vec<u8>>)> =
                if !self.allowed_paths.is_empty() {
                    file_contents
                        .into_iter()
                        .filter(|(action, path, _)| {
                            if action == "D" {
                                // Allow deletes even for blocked paths
                                true
                            } else if self
                                .allowed_paths
                                .iter()
                                .any(|prefix| path.starts_with(prefix))
                            {
                                true
                            } else {
                                debug!(
                                    sha = %change.sha,
                                    path = %path,
                                    "early filter: skipping file not under allowed_paths"
                                );
                                false
                            }
                        })
                        .collect()
                } else {
                    file_contents
                };

            if file_contents.is_empty() {
                // All files were filtered out — advance watermark and skip
                let _ = self.db.set_state("last_git_hash", &change.sha);
                if let Some(rid) = self.effective_repo_id() {
                    let _ = self
                        .db
                        .set_state(&format!("last_git_sha_{}", rid), &change.sha);
                    let current_svn_rev = self
                        .db
                        .get_repo_watermark(rid)
                        .map(|(rev, _)| rev)
                        .unwrap_or(0);
                    let _ = self
                        .db
                        .update_repo_watermark(rid, current_svn_rev, &change.sha);
                }
                continue;
            }

            // 2. Prepare SVN working copy: checkout on first use, update thereafter.
            let svn_url_for_log;
            {
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                svn_url_for_log = svn.url().to_string();
                if !svn_wc_initialized {
                    debug!(
                        sha = %change.sha,
                        svn_url = %svn_url_for_log,
                        wc_path = %svn_wc_dir.path().display(),
                        "checking out SVN HEAD into temp working copy"
                    );
                    svn.checkout_head(svn_wc_dir.path())
                        .await
                        .map_err(SyncError::SvnError)?;
                    svn_wc_initialized = true;
                } else {
                    debug!(sha = %change.sha, "updating SVN working copy to HEAD");
                    svn.update(svn_wc_dir.path())
                        .await
                        .map_err(SyncError::SvnError)?;
                }
            }

            // 3. Copy changed files from Git into the SVN working copy.
            //    If a file is marked as modified ("M") in Git but does not
            //    exist in the SVN working copy, treat it as an add so that
            //    `svn add` is called.  This handles the case where the SVN
            //    repo has fewer files than Git (e.g. freshly created repo).
            let mut added_files = Vec::new();
            let mut deleted_files = Vec::new();

            for (action, file_path, content) in &file_contents {
                let dst = svn_wc_dir.path().join(file_path);
                debug!(
                    sha = %change.sha,
                    action = %action,
                    file_path = %file_path,
                    dst = %dst.display(),
                    dst_exists = dst.exists(),
                    "processing file change"
                );
                match action.as_str() {
                    "D" => {
                        if dst.exists() {
                            deleted_files.push(file_path.as_str());
                        } else {
                            debug!(
                                file_path = %file_path,
                                "skipping delete: file does not exist in SVN working copy"
                            );
                        }
                    }
                    "A" => {
                        if let Some(content) = content {
                            if let Some(parent) = dst.parent() {
                                std::fs::create_dir_all(parent).map_err(|e| {
                                    SyncError::GitError(crate::errors::GitError::IoError(e))
                                })?;
                            }
                            std::fs::write(&dst, content).map_err(|e| {
                                SyncError::GitError(crate::errors::GitError::IoError(e))
                            })?;
                            added_files.push(file_path.as_str());
                        }
                    }
                    _ => {
                        // Modified: overwrite content.
                        if let Some(content) = content {
                            let file_is_new = !dst.exists();
                            if let Some(parent) = dst.parent() {
                                std::fs::create_dir_all(parent).map_err(|e| {
                                    SyncError::GitError(crate::errors::GitError::IoError(e))
                                })?;
                            }
                            std::fs::write(&dst, content).map_err(|e| {
                                SyncError::GitError(crate::errors::GitError::IoError(e))
                            })?;
                            // If the file didn't exist in the SVN working copy,
                            // it must be `svn add`ed even though Git says "M".
                            if file_is_new {
                                debug!(
                                    file_path = %file_path,
                                    "file marked as modified in Git but missing in SVN WC; treating as add"
                                );
                                added_files.push(file_path.as_str());
                            }
                        }
                    }
                }
            }

            // 4. Stage changes in SVN.
            let svn = self
                .svn_client
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();

            // Stage ALL changes at once using `svn add --force .` from the
            // WC root. This recursively adds every unversioned file and
            // directory in one atomic operation, avoiding all E150000
            // parent-node issues. The --force flag makes it a no-op for
            // already-versioned items.
            //
            // NOTE: We ignore errors from this command because `svn add`
            // emits W155010 warnings (and exits non-zero) for nodes that
            // are not found in the WC — but it still successfully adds
            // everything it can. The subsequent `svn status` check will
            // verify that changes were actually staged.
            if !added_files.is_empty() {
                debug!(sha = %change.sha, count = added_files.len(), "staging additions");

                // Collect all parent directories that need adding, sorted
                // shallowest-first. Then add directories top-down, then files.
                // This guarantees every parent is registered in SVN's WC
                // database before any child is added.
                let mut dirs_to_add: Vec<String> = Vec::new();
                for file_path in &added_files {
                    let p = std::path::Path::new(file_path);
                    let mut cur = p.parent();
                    while let Some(dir) = cur {
                        if dir.as_os_str().is_empty() {
                            break;
                        }
                        let ds = dir.to_string_lossy().to_string();
                        if !dirs_to_add.contains(&ds) {
                            dirs_to_add.push(ds);
                        }
                        cur = dir.parent();
                    }
                }
                // Sort by depth (shallowest first = fewest separators)
                dirs_to_add.sort_by_key(|d| d.matches('/').count());

                // Add each directory individually, shallowest first.
                // --force makes it a no-op for already-versioned dirs.
                for dir in &dirs_to_add {
                    let full = svn_wc_dir.path().join(dir);
                    if full.is_dir() {
                        let _ = svn
                            .run_svn_in_dir_public(
                                svn_wc_dir.path(),
                                &["add", "--force", "--depth", "empty", dir],
                            )
                            .await;
                    }
                }

                // Now add the actual files — parents are guaranteed registered.
                for file in &added_files {
                    let _ = svn
                        .run_svn_in_dir_public(svn_wc_dir.path(), &["add", "--force", file])
                        .await;
                }
            }
            if !deleted_files.is_empty() {
                debug!(sha = %change.sha, count = deleted_files.len(), "staging deletions");
                svn.rm(svn_wc_dir.path(), &deleted_files)
                    .await
                    .map_err(SyncError::SvnError)?;
            }

            // 4b. Check `svn status` to verify there are actual pending changes.
            //     If SVN sees no modifications, skip this commit gracefully
            //     instead of failing to parse an empty commit output.
            let svn_status = svn
                .status(svn_wc_dir.path())
                .await
                .map_err(SyncError::SvnError)?;
            let has_changes = svn_status.lines().any(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty()
                    && !trimmed.starts_with('?')  // unversioned
                    && !trimmed.starts_with('X') // externals
            });
            if !has_changes {
                warn!(
                    sha = %change.sha,
                    svn_url = %svn_url_for_log,
                    svn_status = %svn_status,
                    file_count = file_contents.len(),
                    added = added_files.len(),
                    deleted = deleted_files.len(),
                    "no pending SVN changes after copying files — skipping commit \
                     (files may already be in sync or paths may be misaligned)"
                );
                // Still advance the Git watermark so we don't retry this
                // commit on the next cycle.
                let _ = self.db.set_state("last_git_hash", &change.sha);
                if let Some(rid) = self.effective_repo_id() {
                    let _ = self
                        .db
                        .set_state(&format!("last_git_sha_{}", rid), &change.sha);
                    // Preserve existing SVN watermark — only update git_sha
                    let current_svn_rev = self
                        .db
                        .get_repo_watermark(rid)
                        .map(|(rev, _)| rev)
                        .unwrap_or(0);
                    let _ = self
                        .db
                        .update_repo_watermark(rid, current_svn_rev, &change.sha);
                }
                continue;
            }

            debug!(
                sha = %change.sha,
                svn_status = %svn_status,
                "SVN working copy has pending changes, committing"
            );

            // 4b. Validate file paths against allowed/blocked rules.
            // If some files violate, revert them from SVN working copy and
            // continue with only the valid files. Only skip the entire commit
            // if ALL files are violations.
            if let Err(violations) = self.validate_file_paths(&file_contents) {
                // Collect just the bare file paths that violated
                let violating_paths: Vec<String> = file_contents
                    .iter()
                    .filter(|(action, path, _)| {
                        if action == "D" {
                            return false;
                        }
                        if !self.allowed_paths.is_empty()
                            && !self
                                .allowed_paths
                                .iter()
                                .any(|prefix| path.starts_with(prefix))
                        {
                            return true;
                        }
                        for pattern in &self.blocked_patterns {
                            let matches = if let Some(suffix) = pattern.strip_prefix('*') {
                                path.ends_with(suffix)
                            } else if pattern.ends_with('/') {
                                path.starts_with(pattern)
                            } else {
                                path == pattern || path.starts_with(&format!("{}/", pattern))
                            };
                            if matches {
                                return true;
                            }
                        }
                        false
                    })
                    .map(|(_, path, _)| path.clone())
                    .collect();

                let valid_count = file_contents.len() - violating_paths.len();

                warn!(
                    sha = %change.sha,
                    violations = ?violations,
                    valid_files = valid_count,
                    "path validation: {} file(s) violate rules, {} valid file(s) remain",
                    violating_paths.len(),
                    valid_count,
                );

                if valid_count == 0 {
                    // ALL files violate — skip entire commit
                    warn!(sha = %change.sha, "skipping entire commit: all files violate path rules");
                    if let Some(rid) = self.effective_repo_id() {
                        let _ = self.db.advance_all_watermarks(rid, &change.sha);
                    }
                    let _ = self.db.insert_audit_log_with_repo(
                        "path_violation_skipped",
                        Some("git_to_svn"),
                        None,
                        Some(&change.sha),
                        Some(&change.author_name),
                        Some(&format!(
                            "Skipped entire commit {}: {}",
                            &change.sha[..8.min(change.sha.len())],
                            violations.join("; ")
                        )),
                        false,
                        self.effective_repo_id(),
                    );
                    continue;
                }

                // Revert violating files from SVN working copy
                let revert_paths: Vec<&str> = violating_paths.iter().map(|s| s.as_str()).collect();
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Err(e) = svn.revert_files(svn_wc_dir.path(), &revert_paths).await {
                    warn!(error = %e, "failed to revert violating files, skipping commit");
                    if let Some(rid) = self.effective_repo_id() {
                        let _ = self.db.advance_all_watermarks(rid, &change.sha);
                    }
                    continue;
                }
                // Also remove the files from disk if they were newly added
                for path in &violating_paths {
                    let full = svn_wc_dir.path().join(path);
                    let _ = std::fs::remove_file(&full);
                }
                info!(
                    sha = %change.sha,
                    reverted = violating_paths.len(),
                    remaining = valid_count,
                    "reverted violating files, proceeding with valid files only"
                );

                let _ = self.db.insert_audit_log_with_repo(
                    "path_violation_filtered",
                    Some("git_to_svn"),
                    None,
                    Some(&change.sha),
                    Some(&change.author_name),
                    Some(&format!(
                        "Commit {} filtered: removed {} violating file(s), synced {} valid file(s). Violations: {}",
                        &change.sha[..8.min(change.sha.len())],
                        violating_paths.len(),
                        valid_count,
                        violations.join("; ")
                    )),
                    true,
                    self.effective_repo_id(),
                );
            }

            // 5. Commit to SVN.
            // Run svn update immediately before commit to minimize the window
            // for E155011 "out of date" errors. The WC may be stale if a
            // previous commit in this batch advanced the server HEAD.
            {
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                let _ = svn.update(svn_wc_dir.path()).await;
            }

            let commit_message = format!(
                "{}\n\n{} synced from Git {}",
                change.message,
                SYNC_MARKER,
                &change.sha[..8.min(change.sha.len())]
            );
            let mut svn_commit_result = svn
                .commit(svn_wc_dir.path(), &commit_message, &svn_username)
                .await;

            // Retry once on E155011 (out of date) — run svn update and try again
            if let Err(ref e) = svn_commit_result {
                let err_str = e.to_string();
                if err_str.contains("E155011") || err_str.contains("out of date") {
                    warn!(
                        sha = %change.sha,
                        "svn commit got 'out of date' — updating WC and retrying"
                    );
                    let svn = self
                        .svn_client
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    let _ = svn.update(svn_wc_dir.path()).await;
                    svn_commit_result = svn
                        .commit(svn_wc_dir.path(), &commit_message, &svn_username)
                        .await;
                }
            }

            // Handle "nothing to commit" gracefully — the SVN working copy
            // was already in sync (e.g. files were already synced by a prior
            // cycle, or this is an echo commit the detection didn't catch).
            let svn_rev = match svn_commit_result {
                Ok(rev) => rev,
                Err(crate::errors::SvnError::NothingToCommit) => {
                    info!(
                        sha = %change.sha,
                        "svn commit: nothing to commit — files already in sync, advancing watermark"
                    );
                    // Advance git watermark so we don't retry this commit
                    let _ = self.db.set_state("last_git_hash", &change.sha);
                    if let Some(rid) = self.effective_repo_id() {
                        let _ = self
                            .db
                            .set_state(&format!("last_git_sha_{}", rid), &change.sha);
                        let current_svn_rev = self
                            .db
                            .get_repo_watermark(rid)
                            .map(|(rev, _)| rev)
                            .unwrap_or(0);
                        let _ = self
                            .db
                            .update_repo_watermark(rid, current_svn_rev, &change.sha);
                    }
                    continue;
                }
                Err(e) => return Err(SyncError::SvnError(e)),
            };

            // 6. Record the sync only after successful write.
            let record = crate::models::SyncRecord {
                id: uuid::Uuid::new_v4().to_string(),
                repo_id: self.effective_repo_id().map(|s| s.to_string()),
                svn_revision: Some(svn_rev),
                git_hash: Some(change.sha.clone()),
                direction: crate::models::SyncDirection::GitToSvn,
                author: change.author_name.clone(),
                message: change.message.clone(),
                timestamp: Utc::now(),
                synced_at: Utc::now(),
                status: crate::models::SyncRecordStatus::Applied,
            };
            self.db
                .insert_sync_record(&record)
                .map_err(SyncError::DatabaseError)?;

            // Update the Git watermark (dual-write: kv_state + repo table).
            // IMPORTANT: Only advance the git SHA here, NOT the SVN rev.
            // The SVN rev created by git_to_svn is higher than any pending
            // SVN→Git revisions. If we set last_svn_rev here, we'd skip
            // SVN commits that were made between our fetch and our commit
            // (bidirectional race condition / data loss).
            let _ = self.db.set_state("last_git_hash", &change.sha);
            if let Some(rid) = self.effective_repo_id() {
                let _ = self
                    .db
                    .set_state(&format!("last_git_sha_{}", rid), &change.sha);
                // Only advance git SHA in repo table; preserve SVN rev watermark
                let current_svn_rev = self
                    .db
                    .get_repo_watermark(rid)
                    .map(|(rev, _)| rev)
                    .unwrap_or(0);
                let _ = self
                    .db
                    .update_repo_watermark(rid, current_svn_rev, &change.sha);
                let _ = self.db.increment_repo_sync_count(rid);
            }

            count += 1;

            // Audit log for successful sync
            let _ = self.db.insert_audit_log_with_repo(
                "sync_cycle",
                Some("git_to_svn"),
                Some(svn_rev),
                Some(&change.sha),
                Some(&change.author_name),
                Some(&format!(
                    "synced Git {} -> SVN r{}",
                    &change.sha[..8.min(change.sha.len())],
                    svn_rev
                )),
                true,
                self.repo_id.as_deref(),
            );

            info!(
                sha = %change.sha,
                svn_rev,
                "synced Git {} -> SVN r{}",
                &change.sha[..8.min(change.sha.len())],
                svn_rev
            );
        }

        Ok(count)
    }

    // -----------------------------------------------------------------------
    // Change fetching
    // -----------------------------------------------------------------------

    async fn fetch_svn_changes(&self) -> Result<(Vec<SvnChangeSet>, bool), SyncError> {
        // Try the repo table watermark first (authoritative), then fall back
        // to kv_state, then to commit_map / sync_records for legacy databases.
        let mut last_rev = 0i64;

        if let Some(rid) = self.effective_repo_id() {
            let (repo_rev, _repo_sha) = self
                .db
                .get_repo_watermark(rid)
                .map_err(SyncError::DatabaseError)?;
            if repo_rev > 0 {
                last_rev = repo_rev;
            }
        }

        if last_rev == 0 {
            last_rev = match self
                .db
                .get_state(&self.svn_rev_key())
                .map_err(SyncError::DatabaseError)?
            {
                Some(s) => s.parse::<i64>().unwrap_or(0),
                None => self
                    .db
                    .get_last_svn_revision()
                    .map_err(SyncError::DatabaseError)?
                    .unwrap_or(0),
            };
        }

        // On a fresh DB connecting to a repo with existing commits, auto-detect
        // the highest SVN revision already synced by scanning git log for
        // sync markers like "[reposync] synced from SVN rNNN".
        let mut detected_watermark = None;
        if last_rev == 0 {
            let detected = self.detect_last_svn_rev_from_git();
            if detected > 0 {
                info!(
                    detected_rev = detected,
                    "Auto-detected last synced revision from existing git history"
                );
                detected_watermark = Some(detected);
                last_rev = detected;
            }
        }

        // Self-heal: never begin a fetch ahead of what we have actually applied
        // to git. A stored watermark can drift ahead of reality if a prior
        // failure advanced it without a successful commit (e.g. a credential
        // outage). Clamp down to the highest applied revision so any stranded
        // revisions are re-fetched and synced. Skip the clamp when the repo has
        // no applied records yet (0), to preserve git-history auto-detection.
        if let Some(rid) = self.effective_repo_id() {
            if let Ok(applied) = self.db.get_max_applied_svn_rev(rid) {
                if applied > 0 && applied < last_rev {
                    warn!(
                        stored_watermark = last_rev,
                        last_applied = applied,
                        "watermark is ahead of last applied revision; self-healing down to applied revision"
                    );
                    last_rev = applied;
                }
            }
        }

        info!(since_rev = last_rev, "fetching SVN changes");

        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let svn_info = svn.info().await.map_err(SyncError::SvnError)?;
        let head_rev = svn_info.latest_rev;

        // Persist auto-detection only after a successful read. A partial
        // response must leave even a fresh pair's stored cursor untouched.
        let save_detected = || {
            if let Some(detected) = detected_watermark {
                let _ = self
                    .db
                    .set_state(&self.svn_rev_key(), &detected.to_string());
                if let Some(rid) = self.effective_repo_id() {
                    let _ = self.db.update_repo_watermark(rid, detected, "");
                }
            }
        };
        if head_rev <= last_rev {
            save_detected();
            debug!("SVN is up to date");
            return Ok((Vec::new(), true));
        }

        let pair = self.effective_repo_id().unwrap_or(&self.config.github.repo);
        let name = self
            .effective_repo_id()
            .map(|id| self.db.get_repository(id))
            .transpose()?
            .flatten()
            .map(|r| r.name);
        let (entries, complete) = svn
            .checked_sync_log(
                last_rev + 1,
                head_rev,
                pair,
                name.as_deref().unwrap_or(pair),
            )
            .await?;

        save_detected();

        // Determine the trunk prefix to filter/strip when using standard layout.
        let trunk_prefix = if self.config.svn.layout == SvnLayout::Standard {
            let tp = self.config.svn.trunk_path.trim_matches('/');
            if tp.is_empty() {
                None
            } else {
                Some(format!("{}/", tp))
            }
        } else {
            None
        };

        let change_sets: Vec<SvnChangeSet> = entries
            .into_iter()
            .filter(|e| !Self::is_svn_echo(&e.message))
            .map(|e| SvnChangeSet {
                revision: e.revision,
                author: e.author,
                date: e.date,
                message: e.message,
                changed_files: e
                    .changed_paths
                    .iter()
                    .filter_map(|p| {
                        let raw = p.path.strip_prefix('/').unwrap_or(&p.path);
                        // When using standard layout, only sync files under trunk/
                        // and strip the trunk prefix so git paths are repo-relative.
                        let mapped_path = if let Some(ref prefix) = trunk_prefix {
                            // Skip non-trunk paths (branches/, tags/).
                            let rest = raw.strip_prefix(prefix.as_str())?;
                            if rest.is_empty() {
                                return None; // skip bare trunk/ directory entry
                            }
                            rest.to_string()
                        } else {
                            raw.to_string()
                        };
                        Some(ChangedFile {
                            path: mapped_path,
                            action: p.action.clone(),
                            content: None,
                            is_binary: false,
                        })
                    })
                    .collect(),
                diff_content: None,
            })
            .collect();

        debug!(count = change_sets.len(), "fetched SVN change sets");
        Ok((change_sets, complete))
    }

    async fn fetch_git_changes(&self) -> Result<Vec<GitChangeSet>, SyncError> {
        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());

        // Wrap the blocking git pull in block_in_place to avoid starving
        // the Tokio runtime while holding the lock for network I/O.
        let token = self.config.github.token.as_deref();
        let branch = &self.config.github.default_branch;
        tokio::task::block_in_place(|| {
            git.pull("origin", branch, token)
                .map_err(SyncError::GitError)
        })?;

        // Check per-repo key first, then global key, then commit_map fallback.
        let per_repo_key = self
            .effective_repo_id()
            .map(|rid| format!("last_git_sha_{}", rid));
        let repo_table_sha = self
            .effective_repo_id()
            .and_then(|rid| self.db.get_repo_watermark(rid).ok())
            .map(|(_, sha)| sha)
            .filter(|s| !s.is_empty());

        let last_hash = if let Some(sha) = repo_table_sha {
            // Best source: repositories table (set by sync engine + import)
            Some(sha)
        } else if let Some(ref key) = per_repo_key {
            // Per-repo kv_state key
            match self.db.get_state(key).map_err(SyncError::DatabaseError)? {
                Some(s) if !s.is_empty() => Some(s),
                _ => match self
                    .db
                    .get_state("last_git_hash")
                    .map_err(SyncError::DatabaseError)?
                {
                    Some(s) if !s.is_empty() => Some(s),
                    _ => self
                        .db
                        .get_last_git_hash()
                        .map_err(SyncError::DatabaseError)?,
                },
            }
        } else {
            // Global fallback
            match self
                .db
                .get_state("last_git_hash")
                .map_err(SyncError::DatabaseError)?
            {
                Some(s) if !s.is_empty() => Some(s),
                _ => self
                    .db
                    .get_last_git_hash()
                    .map_err(SyncError::DatabaseError)?,
            }
        };

        info!(since_sha = ?last_hash, "fetching Git changes");

        let commits = git
            .get_commits_since(last_hash.as_deref(), None)
            .map_err(SyncError::GitError)?;

        let mut change_sets: Vec<GitChangeSet> = Vec::new();
        for c in commits {
            if Self::is_echo_commit(&c.message) {
                continue;
            }
            // Populate changed_files from the commit's diff.
            let files = git.get_changed_files(&c.sha).map_err(SyncError::GitError)?;
            let changed_files: Vec<ChangedFile> = files
                .into_iter()
                .map(|(action, path)| ChangedFile {
                    path,
                    action,
                    content: None,
                    is_binary: false,
                })
                .collect();
            change_sets.push(GitChangeSet {
                sha: c.sha,
                author_name: c.author_name,
                author_email: c.author_email,
                message: c.message,
                changed_files,
            });
        }

        // Reverse so oldest commits are replayed first.  get_commits_since
        // returns newest-first (revwalk order), but sync_git_to_svn must
        // apply changes chronologically so the final SVN tree matches the
        // latest Git state and intermediate revisions map correctly.
        change_sets.reverse();

        debug!(count = change_sets.len(), "fetched Git change sets");
        Ok(change_sets)
    }

    // -----------------------------------------------------------------------
    // Conflict detection
    // -----------------------------------------------------------------------

    fn detect_conflicts_internal(
        &self,
        svn_changes: &[SvnChangeSet],
        git_changes: &[GitChangeSet],
    ) -> Vec<Conflict> {
        // SVN paths from the changeset include the branch prefix
        // (e.g. `trunk/README.md`), but Git paths are relative to the repo
        // root (e.g. `README.md`). Strip the SVN branch prefix so the
        // detector can match paths correctly.
        let trunk_path = self.config.svn.trunk_path.trim_matches('/');
        let strip_prefix = |p: &str| -> String {
            let p = p.trim_start_matches('/');
            if !trunk_path.is_empty() {
                if let Some(rest) = p.strip_prefix(trunk_path) {
                    return rest.trim_start_matches('/').to_string();
                }
            }
            // Also handle hard-coded "trunk/" prefix as fallback for repos
            // configured with empty trunk_path but synced from a trunk URL.
            if let Some(rest) = p.strip_prefix("trunk/") {
                return rest.to_string();
            }
            p.to_string()
        };

        let svn_file_changes: Vec<FileChange> = svn_changes
            .iter()
            .flat_map(|cs| {
                cs.changed_files.iter().map(|f| FileChange {
                    path: strip_prefix(&f.path),
                    change_kind: match f.action.as_str() {
                        "A" => ChangeKind::Added,
                        "D" => ChangeKind::Deleted,
                        "M" => ChangeKind::Modified,
                        _ => ChangeKind::Modified,
                    },
                    content: f.content.clone(),
                    is_binary: f.is_binary,
                })
            })
            .collect();

        let git_file_changes: Vec<FileChange> = git_changes
            .iter()
            .flat_map(|cs| {
                cs.changed_files.iter().map(|f| FileChange {
                    path: f.path.trim_start_matches('/').to_string(),
                    change_kind: match f.action.as_str() {
                        "A" => ChangeKind::Added,
                        "D" => ChangeKind::Deleted,
                        "M" => ChangeKind::Modified,
                        _ => ChangeKind::Modified,
                    },
                    content: f.content.clone(),
                    is_binary: f.is_binary,
                })
            })
            .collect();

        ConflictDetector::detect(&svn_file_changes, &git_file_changes)
    }

    // -----------------------------------------------------------------------
    // Credential hot-reload
    // -----------------------------------------------------------------------

    /// Re-read SVN password and Git token from the DB so that credentials
    /// saved via the repo detail page take effect without a daemon restart.
    /// Tries per-repo keys first (secret_svn_password_{repo_id}), then falls
    /// back to global keys for backward compatibility.
    fn reload_credentials(&self) {
        // SVN password — per-repo key first, then global
        let svn_pw = self
            .repo_id
            .as_ref()
            .and_then(|rid| {
                self.db
                    .get_state(&format!("secret_svn_password_{}", rid))
                    .ok()
                    .flatten()
                    .filter(|v| !v.is_empty())
            })
            .or_else(|| {
                self.db
                    .get_state("secret_svn_password")
                    .ok()
                    .flatten()
                    .filter(|v| !v.is_empty())
            });

        if let Some(pw) = svn_pw {
            let mut svn = self.svn_client.lock().unwrap_or_else(|p| p.into_inner());
            svn.set_password(pw);
            debug!("reloaded SVN password from database");
        }

        // Git token — per-repo key first, then global
        let git_tok = self
            .repo_id
            .as_ref()
            .and_then(|rid| {
                self.db
                    .get_state(&format!("secret_git_token_{}", rid))
                    .ok()
                    .flatten()
                    .filter(|v| !v.is_empty())
            })
            .or_else(|| {
                self.db
                    .get_state("secret_git_token")
                    .ok()
                    .flatten()
                    .filter(|v| !v.is_empty())
            });

        if let Some(token) = git_tok {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let _ = git.ensure_remote_credentials("origin", Some(&token));
            debug!("reloaded Git token from database");
        }
    }

    // -----------------------------------------------------------------------
    // Watermark auto-detection
    // -----------------------------------------------------------------------

    /// Scan the git log for sync markers to find the highest SVN revision
    /// already present. This prevents duplicate commits on clean installs
    /// connecting to a repo that already has synced history.
    fn detect_last_svn_rev_from_git(&self) -> i64 {
        let repo_path = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.repo_path().to_path_buf()
        };

        let output = match std::process::Command::new("git")
            .args(["log", "--oneline", "-200", "--format=%s"])
            .current_dir(&repo_path)
            .output()
        {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
            _ => return 0,
        };

        static RE: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| {
            regex_lite::Regex::new(r"(?i)(?:synced from |from )SVN r(\d+)").unwrap()
        });
        let mut max_rev: i64 = 0;
        for line in output.lines() {
            if let Some(caps) = re.captures(line) {
                if let Ok(rev) = caps[1].parse::<i64>() {
                    max_rev = max_rev.max(rev);
                }
            }
        }
        max_rev
    }

    // -----------------------------------------------------------------------
    // Echo detection
    // -----------------------------------------------------------------------

    fn trailer(message: &str) -> Option<&str> {
        message.lines().rev().find(|s| !s.trim().is_empty())
    }

    fn is_svn_echo(message: &str) -> bool {
        Self::trailer(message)
            .and_then(|line| line.strip_prefix("[reposync] synced from Git "))
            .is_some_and(|sha| {
                (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
            })
    }

    /// A Git commit is the tool's own copy only when its message ends with
    /// the exact trailer the tool writes: `[reposync] synced from SVN rN`, or
    /// the import block `[reposync] imported from SVN rN` + `SVN-Author:` +
    /// `SVN-Date:`. No receipt is required: retention prunes receipts, and a
    /// missing one must never send an old copy back to SVN. A revert ends
    /// "This reverts commit …", so it is human work.
    fn is_echo_commit(message: &str) -> bool {
        let mut lines = message
            .lines()
            .map(str::trim_end)
            .rev()
            .skip_while(|line| line.is_empty());
        let numbered = |line: Option<&str>, prefix: &str| {
            line.and_then(|line| line.strip_prefix(prefix))
                .is_some_and(|rev| !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()))
        };
        match lines.next() {
            Some(last) if last.starts_with("SVN-Date:") => {
                lines.next().is_some_and(|l| l.starts_with("SVN-Author:"))
                    && numbered(lines.next(), "[reposync] imported from SVN r")
            }
            last => numbered(last, "[reposync] synced from SVN r"),
        }
    }

    fn try_auto_merge(&self, conflict: &Conflict) -> bool {
        let (base, ours, theirs) = match (
            &conflict.base_content,
            &conflict.svn_content,
            &conflict.git_content,
        ) {
            (Some(b), Some(o), Some(t)) => (b.as_str(), o.as_str(), t.as_str()),
            _ => return false,
        };

        if Merger::can_auto_merge(base, ours, theirs) {
            match Merger::three_way_merge(base, ours, theirs) {
                Ok(result) if !result.has_conflicts => {
                    info!(file = %conflict.file_path, "auto-merged conflict");
                    true
                }
                _ => false,
            }
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// SVN diff → git diff conversion
// ---------------------------------------------------------------------------

/// Convert SVN unified diff format to git-compatible format.
///
/// Key differences:
/// - SVN deletion: `+++ path\t(nonexistent)` → git: `+++ /dev/null`
/// - SVN new file: `--- path\t(nonexistent)` → git: `--- /dev/null`
/// - SVN revision: `--- path\t(revision N)` → git: `--- path` (strip annotation)
///
/// Without this conversion, `git apply` treats SVN deletions as "truncate
/// to zero bytes" instead of actually deleting the file, because it doesn't
/// recognize `(nonexistent)` as a deletion marker.
fn convert_svn_diff_to_git(svn_diff: &str) -> String {
    let mut result = String::with_capacity(svn_diff.len());
    for line in svn_diff.lines() {
        if line.starts_with("--- ") && line.contains("\t(nonexistent)") {
            // New file: source didn't exist → /dev/null
            result.push_str("--- /dev/null");
        } else if line.starts_with("+++ ") && line.contains("\t(nonexistent)") {
            // Deleted file: target doesn't exist → /dev/null
            result.push_str("+++ /dev/null");
        } else if line.starts_with("--- ") && line.contains("\t(revision ") {
            // Existing file: strip the "(revision N)" annotation
            if let Some(tab_pos) = line.find('\t') {
                result.push_str(&line[..tab_pos]);
            } else {
                result.push_str(line);
            }
        } else if line.starts_with("+++ ") && line.contains("\t(revision ") {
            // Modified file target: strip annotation
            if let Some(tab_pos) = line.find('\t') {
                result.push_str(&line[..tab_pos]);
            } else {
                result.push_str(line);
            }
        } else {
            result.push_str(line);
        }
        result.push('\n');
    }
    result
}

// ---------------------------------------------------------------------------
// Standalone diff application (avoids holding GitClient across await points)
// ---------------------------------------------------------------------------

/// Apply a unified diff to a git repository at the given path.
///
/// This is a standalone async function that does not hold a reference to
/// `GitClient`, avoiding `Send` issues with `git2::Repository`.
pub async fn apply_diff_to_path(
    repo_path: &std::path::Path,
    diff_content: &str,
) -> Result<(), crate::errors::GitError> {
    use std::process::Stdio;
    use tokio::process::Command;
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_path)
        .args(["apply", "--3way", "-p0", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(crate::errors::GitError::IoError)?;
    // Write diff to stdin and explicitly close it so git apply sees EOF
    // and begins processing. Without closing, git apply may hang forever.
    {
        let mut stdin = child.stdin.take().ok_or_else(|| {
            crate::errors::GitError::IoError(std::io::Error::other(
                "failed to open git apply stdin",
            ))
        })?;
        use tokio::io::AsyncWriteExt;
        stdin
            .write_all(diff_content.as_bytes())
            .await
            .map_err(crate::errors::GitError::IoError)?;
        // stdin is dropped here, closing the pipe
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(crate::errors::GitError::IoError)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        tracing::warn!(%stderr, "git apply failed");
        return Err(crate::errors::GitError::ApplyFailed(stderr));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sync lock RAII guard
// ---------------------------------------------------------------------------

/// Drop guard that resets the `running` flag to `false`.
///
/// This ensures the sync lock is always released, even if a sync cycle panics.
struct SyncLockGuard(Arc<AtomicBool>);

impl Drop for SyncLockGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Internal change-set types
// ---------------------------------------------------------------------------

/// A set of changes from a single SVN revision.
#[derive(Debug, Clone)]
pub struct SvnChangeSet {
    pub revision: i64,
    pub author: String,
    pub date: String,
    pub message: String,
    pub changed_files: Vec<ChangedFile>,
    pub diff_content: Option<String>,
}

/// A set of changes from a single Git commit.
#[derive(Debug, Clone)]
pub struct GitChangeSet {
    pub sha: String,
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    pub changed_files: Vec<ChangedFile>,
}

/// A single file changed in a commit.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    pub path: String,
    pub action: String,
    pub content: Option<String>,
    pub is_binary: bool,
}

/// Validate file paths against allowed/blocked rules.
/// Extracted as a standalone function for testability.
pub(crate) fn validate_file_paths_impl(
    allowed_paths: &[String],
    blocked_patterns: &[String],
    files: &[(String, String, Option<Vec<u8>>)],
) -> Result<(), Vec<String>> {
    if allowed_paths.is_empty() && blocked_patterns.is_empty() {
        return Ok(());
    }
    let mut violations = Vec::new();
    for (action, path, _) in files {
        if action == "D" {
            continue;
        }
        if !allowed_paths.is_empty() {
            let allowed = allowed_paths.iter().any(|prefix| path.starts_with(prefix));
            if !allowed {
                violations.push(format!(
                    "'{}' not under allowed paths {:?}",
                    path, allowed_paths
                ));
            }
        }
        for pattern in blocked_patterns {
            let matches = if let Some(suffix) = pattern.strip_prefix('*') {
                path.ends_with(suffix)
            } else if pattern.ends_with('/') {
                path.starts_with(pattern)
            } else {
                path == pattern || path.starts_with(&format!("{}/", pattern))
            };
            if matches {
                violations.push(format!("'{}' matches blocked pattern '{}'", path, pattern));
            }
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_directional_svn_trailer_only() {
        let trailer = "[reposync] synced from Git ";
        for len in [7, 8, 40] {
            assert!(SyncEngine::is_svn_echo(&format!(
                "work\n\n{trailer}{}\r\n\n",
                "A".repeat(len)
            )));
        }
        for bad in [
            "123456",
            "123456g",
            "1234567 ",
            "1234567\nwork",
            &"a".repeat(41),
        ] {
            assert!(!SyncEngine::is_svn_echo(&format!("{trailer}{bad}")));
        }
        assert!(!SyncEngine::is_svn_echo("[reposync] synced from SVN r1"));
    }

    #[test]
    fn test_is_echo_commit() {
        for echo in [
            "Fix bug\n\n[reposync] synced from SVN r42",
            "Fix bug\n\n[reposync] synced from SVN r42\n\n",
            "\n\n[reposync] imported from SVN r7\nSVN-Author: alice\nSVN-Date: 2026-01-01T00:00:00Z",
            "Msg\n\n[reposync] imported from SVN r7\nSVN-Author: \nSVN-Date: ",
        ] {
            assert!(SyncEngine::is_echo_commit(echo), "{echo:?}");
        }
        for human in [
            "Fix bug in authentication",
            "Human\n\n[reposync] synced from SVN r2\n\nNot an echo",
            "Revert \"[reposync] synced from SVN r4249\"\n\nThis reverts commit 4d0706b39f.",
            "[reposync] synced from SVN r",
            "[reposync] synced from SVN r12x",
            "x\n[reposync] synced from SVN r1\nSVN-Author: a\nSVN-Date: d",
            "x\n[reposync] imported from SVN r1\nSVN-Date: d",
            "[reposync] synced from Git abcdef1",
        ] {
            assert!(!SyncEngine::is_echo_commit(human), "{human:?}");
        }
    }

    #[test]
    fn test_sync_state_display() {
        assert_eq!(SyncState::Idle.to_string(), "idle");
        assert_eq!(SyncState::Detecting.to_string(), "detecting");
        assert_eq!(SyncState::Applying.to_string(), "applying");
        assert_eq!(SyncState::Committed.to_string(), "committed");
        assert_eq!(SyncState::ConflictFound.to_string(), "conflict_found");
        assert_eq!(
            SyncState::QueuedForResolution.to_string(),
            "queued_for_resolution"
        );
        assert_eq!(
            SyncState::ResolutionApplied.to_string(),
            "resolution_applied"
        );
    }

    // ---- validate_file_paths tests ----

    fn make_file(action: &str, path: &str) -> (String, String, Option<Vec<u8>>) {
        (action.to_string(), path.to_string(), None)
    }

    #[test]
    fn test_no_rules_allows_everything() {
        let files = vec![make_file("A", "anything.txt")];
        assert!(validate_file_paths_impl(&[], &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_valid_file() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("A", "source/foo.txt")];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_invalid_file() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("A", "root.txt")];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("root.txt"));
    }

    #[test]
    fn test_allowed_paths_multiple_prefixes() {
        let allowed = vec!["source/".to_string(), "config/".to_string()];
        let files = vec![
            make_file("A", "source/foo.rs"),
            make_file("M", "config/app.toml"),
        ];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_mixed_valid_invalid() {
        let allowed = vec!["source/".to_string()];
        let files = vec![
            make_file("A", "source/good.rs"),
            make_file("A", "bad.txt"),
            make_file("A", "source/also-good.rs"),
        ];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("bad.txt"));
    }

    #[test]
    fn test_delete_always_passes() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("D", "root-level-file.txt")];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_blocked_suffix_pattern() {
        let blocked = vec!["*.exe".to_string()];
        let files = vec![make_file("A", "program.exe")];
        let result = validate_file_paths_impl(&[], &blocked, &files);
        assert!(result.is_err());
    }

    #[test]
    fn test_blocked_prefix_pattern() {
        let blocked = vec!["temp/".to_string()];
        let files = vec![make_file("A", "temp/data.txt")];
        let result = validate_file_paths_impl(&[], &blocked, &files);
        assert!(result.is_err());
    }

    #[test]
    fn test_blocked_no_match_passes() {
        let blocked = vec!["*.exe".to_string()];
        let files = vec![make_file("A", "source/foo.rs")];
        assert!(validate_file_paths_impl(&[], &blocked, &files).is_ok());
    }
}
