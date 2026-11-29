//! #73: writing a recorded conflict decision to both repositories.
//!
//! A decision is applied only when the service allows it and a cycle detects exactly the
//! conflict the decision was made on. The chosen content then replaces the conflicted
//! path's content in both replay directions, which keep their ordinary journaled commit
//! and push paths. The decision is `applied` only after both repositories are read back.

use std::path::Path;

use tracing::{info, warn};

use super::{ChangedFile, GitChangeSet, SvnChangeSet, SyncEngine};
use crate::conflict::detector::ConflictType;
use crate::conflict::Conflict;
use crate::db::conflict_apply::{ConflictApply, ConflictApplyState};
use crate::errors::SyncError;

fn touches(file: &ChangedFile, path: &str) -> bool {
    file.path == path || file.rename_from.as_deref() == Some(path)
}

impl SyncEngine {
    /// The pair whose waiting decisions this engine may start applying, when the service
    /// allows it.
    fn conflict_apply_scope(&self) -> Option<&str> {
        self.config
            .sync
            .apply_conflict_decisions
            .then(|| self.effective_repo_id())
            .flatten()
    }

    /// Decisions this pair's engine already started writing. They are finished whatever
    /// the service setting says now: stopping half way would let the remaining direction
    /// sync a commit's own content over the decided content.
    fn applying_conflict_decisions(&self) -> Result<Vec<ConflictApply>, SyncError> {
        let Some(repo_id) = self.effective_repo_id() else {
            return Ok(Vec::new());
        };
        Ok(self
            .db
            .conflict_applies_for_repo(repo_id)
            .map_err(SyncError::DatabaseError)?
            .into_iter()
            .filter(|apply| apply.state == ConflictApplyState::Applying)
            .collect())
    }

    /// Match the conflicts a cycle is about to hold against recorded decisions.
    ///
    /// Returns the paths whose conflict is exactly the one a waiting decision was made on.
    /// Only when that is every held conflict do the decisions move to `applying`, each
    /// listing the pending revisions and commits that touch its path; the caller then
    /// lets the cycle run. A waiting decision whose conflict changed is closed as
    /// superseded and the conflict is held as usual.
    pub(super) fn authorize_conflict_decisions(
        &self,
        held: &[Conflict],
        svn_changes: &[SvnChangeSet],
        git_coverage: &[GitChangeSet],
    ) -> Result<Vec<String>, SyncError> {
        let Some(repo_id) = self.conflict_apply_scope() else {
            return Ok(Vec::new());
        };
        let open: Vec<ConflictApply> = self
            .db
            .conflict_applies_for_repo(repo_id)
            .map_err(SyncError::DatabaseError)?
            .into_iter()
            .filter(|apply| apply.state.is_open())
            .collect();
        if open.is_empty() {
            return Ok(Vec::new());
        }

        let mut matched: Vec<ConflictApply> = Vec::new();
        for conflict in held {
            let mut newest_first = open
                .iter()
                .rev()
                .filter(|apply| apply.path == conflict.file_path);
            let Some(newest) = newest_first.next() else {
                continue;
            };
            let same = conflict.conflict_type == ConflictType::Content
                && newest.matches(
                    &conflict.file_path,
                    conflict.svn_rev,
                    conflict.git_sha.as_deref(),
                    conflict.svn_content.as_deref(),
                    conflict.git_content.as_deref(),
                );
            let mut stale: Vec<&ConflictApply> = newest_first.collect();
            if same {
                matched.push(newest.clone());
            } else {
                stale.push(newest);
            }
            for apply in stale {
                let mut closed = apply.clone();
                closed.detail = Some(match apply.state {
                    ConflictApplyState::Applying => {
                        "The conflict changed while this decision was being applied. Part of \
                         it may already be written; decide the new conflict."
                            .to_string()
                    }
                    _ => "The conflict changed before this decision could be applied. Nothing \
                          was written for it; decide the new conflict."
                        .to_string(),
                });
                closed.state = ConflictApplyState::Superseded;
                warn!(path = %closed.path, conflict_id = %closed.conflict_id,
                    "conflict decision superseded by a changed conflict");
                self.db
                    .save_conflict_apply(&closed)
                    .map_err(SyncError::DatabaseError)?;
            }
        }

        if matched.len() == held.len() {
            for apply in &mut matched {
                apply.state = ConflictApplyState::Applying;
                apply.svn_revs = svn_changes
                    .iter()
                    .filter(|change| change.changed_files.iter().any(|f| touches(f, &apply.path)))
                    .map(|change| change.revision)
                    .collect();
                apply.git_shas = git_coverage
                    .iter()
                    .filter(|change| change.changed_files.iter().any(|f| touches(f, &apply.path)))
                    .map(|change| change.sha.clone())
                    .collect();
                apply.detail = None;
                info!(path = %apply.path, conflict_id = %apply.conflict_id,
                    resolution = %apply.resolution, svn_revs = ?apply.svn_revs,
                    git_commits = apply.git_shas.len(), "applying recorded conflict decision");
                self.db
                    .save_conflict_apply(apply)
                    .map_err(SyncError::DatabaseError)?;
            }
        }
        Ok(matched.into_iter().map(|apply| apply.path).collect())
    }

    /// The chosen content for each path an applying decision covers in this SVN revision.
    pub(super) fn conflict_overrides_for_svn_rev(
        &self,
        revision: i64,
    ) -> Result<Vec<(String, String)>, SyncError> {
        Ok(self
            .applying_conflict_decisions()?
            .into_iter()
            .filter(|apply| apply.svn_revs.contains(&revision))
            .map(|apply| (apply.path, apply.content))
            .collect())
    }

    /// Replace the content of every path an applying decision covers in this Git commit.
    pub(super) fn apply_conflict_overrides_to_git_replay(
        &self,
        sha: &str,
        file_contents: &mut [(String, String, Option<Vec<u8>>)],
    ) -> Result<(), SyncError> {
        for apply in self.applying_conflict_decisions()? {
            if !apply.git_shas.iter().any(|covered| covered == sha) {
                continue;
            }
            for (action, path, content) in file_contents.iter_mut() {
                if *path == apply.path {
                    info!(path = %path, sha, conflict_id = %apply.conflict_id,
                        "writing the decided content to SVN in place of this commit's");
                    if action == "D" {
                        *action = "M".to_string();
                    }
                    *content = Some(apply.content.clone().into_bytes());
                }
            }
        }
        Ok(())
    }

    /// Write the decided content into the Git checkout after an SVN revision's other
    /// changes were applied. Returns whether the checkout now differs from its commit.
    pub(super) fn write_conflict_overrides_to_git(
        &self,
        repo_path: &Path,
        overrides: &[(String, String)],
    ) -> Result<bool, SyncError> {
        let io =
            |error: std::io::Error| SyncError::GitError(crate::errors::GitError::IoError(error));
        for (path, content) in overrides {
            crate::svn::operand::validate_relative_path(path).map_err(SyncError::SvnError)?;
            // Never write through a link: every existing component must be a real
            // directory, and the file itself a regular file or absent.
            let mut current = repo_path.to_path_buf();
            let components: Vec<&str> = path.split('/').collect();
            for (index, component) in components.iter().enumerate() {
                current.push(component);
                let last = index + 1 == components.len();
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) if last && meta.is_file() => {}
                    Ok(meta) if !last && meta.is_dir() => {}
                    Ok(_) => {
                        return Err(io(std::io::Error::other(format!(
                            "decided content for '{path}' cannot be written: '{}' is not a regular {}",
                            current.display(),
                            if last { "file" } else { "directory" }
                        ))));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if !last {
                            std::fs::create_dir(&current).map_err(io)?;
                        }
                    }
                    Err(error) => return Err(io(error)),
                }
            }
            std::fs::write(&current, content.as_bytes()).map_err(io)?;
        }
        let status = std::process::Command::new("git")
            .current_dir(repo_path)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .map_err(io)?;
        if !status.status.success() {
            return Err(io(std::io::Error::other(format!(
                "git status failed after writing decided content: {}",
                String::from_utf8_lossy(&status.stderr)
            ))));
        }
        Ok(!status.stdout.is_empty())
    }

    /// After a cycle that completed, read both repositories back for every applying
    /// decision. Equal to the decided content on both sides is `applied`. A difference is
    /// `failed` only once the cycle had nothing left to replay; until then the decision
    /// stays `applying` so the remaining direction still receives the decided content.
    pub(super) async fn settle_conflict_decisions(&self, work_remains: bool, quiet_cycle: bool) {
        let applying = match self.applying_conflict_decisions() {
            Ok(applying) => applying,
            Err(error) => {
                warn!(%error, "could not read applying conflict decisions");
                return;
            }
        };
        if applying.is_empty() {
            return;
        }
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let svn_head = match svn.info().await {
            Ok(info) => info.latest_rev,
            Err(error) => {
                warn!(%error, "could not read SVN head to verify applied conflict decisions");
                return;
            }
        };
        let git_head = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.ls_remote_ref("origin", &self.config.github.default_branch)
        };
        let git_head = match git_head {
            Ok(Some(sha)) => sha,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "could not read Git head to verify applied conflict decisions");
                return;
            }
        };
        for mut apply in applying {
            let svn_text = self.svn_conflict_text(&apply.path, svn_head).await;
            let git_text = self.git_conflict_text(&git_head, &apply.path);
            let svn_ok = svn_text.as_deref() == Some(apply.content.as_str());
            let git_ok = git_text.as_deref() == Some(apply.content.as_str());
            if svn_ok && git_ok {
                apply.state = ConflictApplyState::Applied;
                apply.detail = Some(format!(
                    "Read back from SVN r{svn_head} and Git {}.",
                    &git_head[..git_head.len().min(12)]
                ));
                info!(path = %apply.path, conflict_id = %apply.conflict_id,
                    "conflict decision applied and verified on both sides");
            } else if !work_remains && quiet_cycle {
                apply.state = ConflictApplyState::Failed;
                let side = match (svn_ok, git_ok) {
                    (false, false) => "SVN and Git do",
                    (false, true) => "SVN does",
                    _ => "Git does",
                };
                apply.detail = Some(format!(
                    "Nothing is left to sync and {side} not hold the decided content \
                     (SVN r{svn_head}, Git {}).",
                    &git_head[..git_head.len().min(12)]
                ));
                warn!(path = %apply.path, conflict_id = %apply.conflict_id, svn_ok, git_ok,
                    "conflict decision did not reach both sides");
            } else {
                continue;
            }
            if let Err(error) = self.db.save_conflict_apply(&apply) {
                warn!(%error, "could not store the outcome of a conflict decision");
            }
        }
    }
}
