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

/// SVN's own "nothing at that path" codes, read from the start of an error line so that a
/// path or URL that happens to contain a code is not taken for one.
fn svn_says_path_is_missing(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim_start();
        let line = line.strip_prefix("svn: ").unwrap_or(line);
        let line = line.strip_prefix("warning: ").unwrap_or(line);
        ["E160013:", "E200009:", "W160013:", "E195012:"]
            .iter()
            .any(|code| line.starts_with(code))
    })
}

/// Write each decided content (or deletion) into the Git checkout at `repo_path`.
/// Nothing is staged: the caller stages the decided paths by name.
///
/// Stops at the first path it will not write; paths before it are already written.
fn write_decided_content(
    repo_path: &Path,
    overrides: &[(String, Option<String>)],
) -> Result<(), SyncError> {
    let io = |error: std::io::Error| SyncError::GitError(crate::errors::GitError::IoError(error));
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
                Ok(meta) if last && meta.is_file() => {
                    if content.is_none() {
                        std::fs::remove_file(&current).map_err(io)?;
                    }
                }
                Ok(meta) if !last && meta.is_dir() => {}
                Ok(_) => {
                    return Err(io(std::io::Error::other(format!(
                        "decided content for '{path}' cannot be written: '{}' is not a regular {}",
                        current.display(),
                        if last { "file" } else { "directory" }
                    ))));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Nothing to delete below a directory that does not exist.
                    if content.is_none() {
                        break;
                    }
                    if !last {
                        std::fs::create_dir(&current).map_err(io)?;
                    }
                }
                Err(error) => return Err(io(error)),
            }
        }
        if let Some(content) = content {
            std::fs::write(&current, content.as_bytes()).map_err(io)?;
        }
    }
    Ok(())
}

// Fixture-only faults, scoped to one call on one engine (including block_in_place).
// Dropping the future also drops the fault. No environment flags or durable records.
#[cfg(all(debug_assertions, feature = "test-support"))]
mod fixture {
    use super::super::SyncStats;
    use super::{SyncEngine, SyncError};

    tokio::task_local! {
        pub(super) static PROPERTY_READ: String;
        pub(super) static MISSED_GIT_WRITE: String;
    }

    impl SyncEngine {
        #[doc(hidden)]
        pub async fn cycle_with_conflict_property_error(
            &self,
            path: &str,
        ) -> Result<SyncStats, SyncError> {
            PROPERTY_READ
                .scope(path.into(), self.run_sync_cycle())
                .await
        }

        #[doc(hidden)]
        pub async fn cycle_with_missed_conflict_write(
            &self,
            path: &str,
        ) -> Result<SyncStats, SyncError> {
            MISSED_GIT_WRITE
                .scope(path.into(), self.run_sync_cycle())
                .await
        }
    }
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
    /// A path is decided when every conflict held for it is a content conflict and is
    /// exactly the one the newest waiting decision for the path was made on. Returns the
    /// decided paths. Only when every held conflict is decided do the
    /// decisions move to `applying`, each listing the pending revisions and commits that
    /// touch its path; the caller then lets the cycle run. A waiting decision whose
    /// conflict changed is closed as superseded and the conflict is held as usual.
    pub(super) async fn authorize_conflict_decisions(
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

        let mut paths: Vec<&str> = held.iter().map(|c| c.file_path.as_str()).collect();
        paths.sort_unstable();
        paths.dedup();
        let mut matched: Vec<ConflictApply> = Vec::new();
        for path in &paths {
            let for_path: Vec<&ConflictApply> = open
                .iter()
                .rev()
                .filter(|apply| apply.path == *path)
                .collect();
            let Some(newest) = for_path.first() else {
                continue;
            };
            let entries: Vec<&Conflict> = held.iter().filter(|c| c.file_path == *path).collect();
            // Several pending revisions on one path each give an entry; every one of them
            // must be the decided content conflict.
            // A decision made on an edit against a delete applies to that kind of conflict
            // only, and a decision on two texts to a content conflict only.
            let decided_type = if newest.svn_absent || newest.git_absent {
                ConflictType::EditDelete
            } else {
                ConflictType::Content
            };
            let same = entries.iter().all(|entry| {
                entry.conflict_type == decided_type
                    && newest.matches(
                        path,
                        entry.svn_rev,
                        entry.git_sha.as_deref(),
                        entry.svn_content.as_deref(),
                        entry.git_content.as_deref(),
                    )
            });
            // Keyword and line-ending properties make SVN's stored and read text differ
            // from what is written, so the result could not be verified.
            // Not knowing is not a reason to close the decision or to record the conflict
            // again: a read error fails the cycle here, before anything is recorded, and
            // the next cycle asks again.
            // "No text" on a side also means too large, binary or unreadable. A decision
            // made on a deleted side is applied only when that side is provably absent.
            let same = same && self.decided_absences_hold(newest).await?;
            let unsupported = if same && !newest.svn_absent && !newest.delete {
                self.svn_text_properties_block_apply(path, svn_changes)
                    .await
                    .map_err(SyncError::SvnError)?
            } else {
                None
            };
            let keep = same && unsupported.is_none();
            // One side both edited and deleted the file in separate pending changes: the
            // path is held as two kinds of conflict, and one decision cannot cover both.
            let mixed = entries
                .iter()
                .any(|entry| entry.conflict_type != entries[0].conflict_type);
            let close_detail = unsupported.clone().unwrap_or_else(|| {
                if mixed {
                    "One side edited and deleted this file in separate changes (or deleted \
                     it and added it again). RepoSync cannot apply a decision to that; \
                     nothing was written. Settle the file by hand in both repositories."
                        .to_string()
                } else {
                    "The conflict changed before this decision could be applied. Nothing was \
                     written for it; decide the new conflict."
                        .to_string()
                }
            });
            for (index, apply) in for_path.iter().enumerate() {
                if keep && index == 0 {
                    matched.push((*apply).clone());
                    continue;
                }
                let mut closed = (*apply).clone();
                closed.detail = Some(if index == 0 && unsupported.is_some() {
                    close_detail.clone()
                } else if apply.state == ConflictApplyState::Applying {
                    "The conflict changed while this decision was being applied. Part of it \
                     may already be written; decide the new conflict."
                        .to_string()
                } else if index == 0 {
                    close_detail.clone()
                } else {
                    "A newer decision was recorded for this file.".to_string()
                });
                closed.state = ConflictApplyState::Superseded;
                warn!(path = %closed.path, conflict_id = %closed.conflict_id,
                    "conflict decision closed without being applied");
                self.db
                    .save_conflict_apply(&closed)
                    .map_err(SyncError::DatabaseError)?;
            }
        }

        if matched.len() == paths.len() {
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

    /// Whether every side the decision recorded as deleted really has no file at the
    /// conflict's revision and commit. A read error fails the cycle before anything is
    /// recorded, so the next cycle asks again.
    async fn decided_absences_hold(&self, apply: &ConflictApply) -> Result<bool, SyncError> {
        if apply.svn_absent {
            let Some(revision) = apply.svn_rev else {
                return Ok(false);
            };
            if !self.svn_path_absent(&apply.path, revision).await? {
                return Ok(false);
            }
        }
        if apply.git_absent {
            let Some(sha) = apply.git_sha.as_deref() else {
                return Ok(false);
            };
            if !self.git_path_absent(sha, &apply.path)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether SVN has nothing at `path` in `revision`. A directory or special file there
    /// is not "absent".
    async fn svn_path_absent(&self, path: &str, revision: i64) -> Result<bool, SyncError> {
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match svn.file_size_at_rev(path, revision).await {
            Ok(_) => Ok(false),
            Err(crate::errors::SvnError::CommandFailed { stderr, .. })
                if svn_says_path_is_missing(&stderr) =>
            {
                Ok(true)
            }
            Err(error) => Err(SyncError::SvnError(error)),
        }
    }

    /// Whether the Git tree of `sha` has no entry at `path`.
    fn git_path_absent(&self, sha: &str, path: &str) -> Result<bool, SyncError> {
        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
        git.path_absent_at_commit(sha, path)
            .map_err(SyncError::GitError)
    }

    /// Why a file's SVN properties rule out applying a decision to it, if they do.
    async fn svn_text_properties_block_apply(
        &self,
        path: &str,
        svn_changes: &[SvnChangeSet],
    ) -> Result<Option<String>, crate::errors::SvnError> {
        let Some(revision) = svn_changes.iter().map(|change| change.revision).max() else {
            return Ok(None);
        };
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // Ask the real SVN client for an unavailable revision at the property read
        // only; conflict detection still reads both original texts successfully.
        #[cfg(all(debug_assertions, feature = "test-support"))]
        let revision = if fixture::PROPERTY_READ
            .try_with(|p| p == path)
            .unwrap_or(false)
        {
            revision + 1
        } else {
            revision
        };
        let props = svn.file_properties_at_rev(path, revision).await?;
        Ok(["svn:keywords", "svn:eol-style"]
            .iter()
            .find(|name| props.contains(&format!("name=\"{name}\"")))
            .map(|name| {
                format!(
                    "This file has the SVN property {name}. RepoSync does not apply decisions \
                     to such files; nothing was written. Make the change in the repositories \
                     yourself."
                )
            }))
    }

    /// The chosen content for each path an applying decision covers in this SVN revision.
    pub(super) fn conflict_overrides_for_svn_rev(
        &self,
        revision: i64,
    ) -> Result<Vec<(String, Option<String>)>, SyncError> {
        Ok(self
            .applying_conflict_decisions()?
            .into_iter()
            .filter(|apply| apply.svn_revs.contains(&revision))
            .map(|apply| {
                let content = apply.decided_content().map(str::to_string);
                (apply.path, content)
            })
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
                    match apply.decided_content() {
                        Some(decided) => {
                            if action == "D" {
                                *action = "M".to_string();
                            }
                            *content = Some(decided.as_bytes().to_vec());
                        }
                        // Decided deleted: the writer skips a delete of a file SVN
                        // does not have.
                        None => {
                            *action = "D".to_string();
                            *content = None;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Write the decided content into the Git checkout after an SVN revision's other
    /// changes were applied. The caller stages the decided paths.
    pub(super) fn write_conflict_overrides_to_git(
        &self,
        repo_path: &Path,
        overrides: &[(String, Option<String>)],
    ) -> Result<(), SyncError> {
        // Model one silently lost write. Staging, both journals, the stored decision
        // and the later read-back are untouched.
        #[cfg(all(debug_assertions, feature = "test-support"))]
        if let [(path, _)] = overrides {
            if fixture::MISSED_GIT_WRITE
                .try_with(|p| p == path)
                .unwrap_or(false)
            {
                return Ok(());
            }
        }
        write_decided_content(repo_path, overrides)
    }

    /// Close applying decisions whose listed revisions and commits are all behind the
    /// pending frontier this cycle just fetched, by reading both repositories back.
    ///
    /// Equal to the decided content on both sides is `applied`; a readable difference is
    /// `failed`. While any listed revision or commit is still pending the decision stays
    /// `applying`, so that it keeps receiving the decided content. A side that cannot be
    /// read is tried again on the next cycle.
    pub(super) async fn settle_conflict_decisions(
        &self,
        svn_changes: &[SvnChangeSet],
        git_pending: &[&GitChangeSet],
    ) {
        let pending_svn_revs: Vec<i64> = svn_changes.iter().map(|cs| cs.revision).collect();
        let pending_git_shas: Vec<&str> = git_pending.iter().map(|cs| cs.sha.as_str()).collect();
        let applying = match self.applying_conflict_decisions() {
            Ok(applying) => applying,
            Err(error) => {
                warn!(%error, "could not read applying conflict decisions");
                return;
            }
        };
        let finished: Vec<ConflictApply> = applying
            .into_iter()
            .filter(|apply| {
                !apply
                    .svn_revs
                    .iter()
                    .any(|rev| pending_svn_revs.contains(rev))
                    && !apply
                        .git_shas
                        .iter()
                        .any(|sha| pending_git_shas.contains(&sha.as_str()))
            })
            .collect();
        if finished.is_empty() {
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
        let short = &git_head[..git_head.len().min(12)];
        for mut apply in finished {
            // A newer change to the file is already waiting. The heads will no longer say
            // whether the decision arrived, so it is closed as written but not verified.
            let edited_again = svn_changes
                .iter()
                .any(|cs| cs.changed_files.iter().any(|f| touches(f, &apply.path)))
                || git_pending
                    .iter()
                    .any(|cs| cs.changed_files.iter().any(|f| touches(f, &apply.path)));
            if edited_again {
                apply.state = ConflictApplyState::Unverified;
                apply.detail = Some(
                    "No covered revision or commit is pending any more, and the file was \
                     changed again before both sides could be read back."
                        .to_string(),
                );
                let _ = self.db.save_conflict_apply(&apply);
                continue;
            }
            let not_read_back = |apply: &mut ConflictApply| {
                let detail = Some(format!(
                    "Written, but not yet read back from both sides (SVN r{svn_head}, Git {short})."
                ));
                if apply.detail != detail {
                    apply.detail = detail;
                    let _ = self.db.save_conflict_apply(apply);
                }
            };
            let (svn_ok, git_ok) = if apply.delete {
                // Decided deleted: both sides must have nothing at the path.
                let svn_absent = self.svn_path_absent(&apply.path, svn_head).await;
                let git_absent = self.git_path_absent(&git_head, &apply.path);
                let (Ok(svn_absent), Ok(git_absent)) = (svn_absent, git_absent) else {
                    not_read_back(&mut apply);
                    continue;
                };
                (svn_absent, git_absent)
            } else {
                let svn_text = self.svn_conflict_text(&apply.path, svn_head).await;
                let git_text = self.git_conflict_text(&git_head, &apply.path);
                let (Some(svn_text), Some(git_text)) = (svn_text, git_text) else {
                    not_read_back(&mut apply);
                    continue;
                };
                (svn_text == apply.content, git_text == apply.content)
            };
            if svn_ok && git_ok {
                apply.state = ConflictApplyState::Applied;
                apply.detail = Some(format!("Read back from SVN r{svn_head} and Git {short}."));
                info!(path = %apply.path, conflict_id = %apply.conflict_id,
                    "conflict decision applied and verified on both sides");
            } else {
                apply.state = ConflictApplyState::Failed;
                let side = match (svn_ok, git_ok) {
                    (false, false) => "SVN and Git do",
                    (false, true) => "SVN does",
                    _ => "Git does",
                };
                apply.detail = Some(format!(
                    "No covered revision or commit is pending any more and {side} not hold \
                     the decided {what} (SVN r{svn_head}, Git {short}).",
                    what = if apply.delete { "deletion" } else { "content" }
                ));
                warn!(path = %apply.path, conflict_id = %apply.conflict_id, svn_ok, git_ok,
                    "conflict decision did not reach both sides");
            }
            if let Err(error) = self.db.save_conflict_apply(&apply) {
                warn!(%error, "could not store the outcome of a conflict decision");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{svn_says_path_is_missing, write_decided_content};
    use std::path::Path;

    /// A Git checkout with `kept.txt` and `docs/guide.txt` committed.
    fn checkout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("kept.txt"), "kept\n").unwrap();
        std::fs::write(dir.path().join("docs/guide.txt"), "guide\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        ] {
            let out = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        dir
    }

    fn decided(path: &str, content: Option<&str>) -> Vec<(String, Option<String>)> {
        vec![(path.to_string(), content.map(str::to_string))]
    }

    fn read(root: &Path, path: &str) -> String {
        std::fs::read_to_string(root.join(path)).unwrap()
    }

    /// Write the decided content, stage the decided path by name as the engine
    /// does, and say whether that leaves anything to commit.
    fn write_and_stage(root: &Path, path: &str, content: Option<&str>) -> bool {
        write_decided_content(root, &decided(path, content)).unwrap();
        super::super::svn_content::stage_decided_paths(root, &[path.to_string()]).unwrap();
        super::super::svn_content::index_differs(root).unwrap()
    }

    #[test]
    fn decided_content_is_written_and_reported_only_when_the_checkout_changes() {
        let dir = checkout();
        let root = dir.path();
        // Another file changed in the checkout is not the decided path's
        // business: it is not staged and does not count.
        std::fs::write(root.join("docs/guide.txt"), "edited by nobody\n").unwrap();
        assert!(!write_and_stage(root, "kept.txt", Some("kept\n")));
        assert!(write_and_stage(root, "kept.txt", Some("decided\n")));
        assert_eq!(read(root, "kept.txt"), "decided\n");
        // A file below directories the checkout does not have yet.
        assert!(write_and_stage(root, "new/deep/file.txt", Some("x\n")));
        assert_eq!(read(root, "new/deep/file.txt"), "x\n");
        let staged = std::process::Command::new("git")
            .current_dir(root)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&staged.stdout),
            "kept.txt\nnew/deep/file.txt\n"
        );
    }

    #[test]
    fn a_decided_deletion_removes_the_file_and_tolerates_one_already_gone() {
        let dir = checkout();
        let root = dir.path();
        assert!(write_and_stage(root, "docs/guide.txt", None));
        assert!(!root.join("docs/guide.txt").exists());
        // Already gone, and below a directory that does not exist: nothing to do,
        // and no directory is created for it.
        write_decided_content(root, &decided("docs/guide.txt", None)).unwrap();
        write_decided_content(root, &decided("absent/dir/file.txt", None)).unwrap();
        assert!(!root.join("absent").exists());
        assert_eq!(read(root, "kept.txt"), "kept\n");
    }

    #[cfg(unix)]
    #[test]
    fn decided_content_is_never_written_or_deleted_through_a_link() {
        let dir = checkout();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("target.txt"), "outside\n").unwrap();
        std::fs::write(outside.path().join("guide.txt"), "outside guide\n").unwrap();
        // The file itself is a link, to a file outside the checkout and to one inside.
        std::os::unix::fs::symlink(outside.path().join("target.txt"), root.join("out.txt"))
            .unwrap();
        std::os::unix::fs::symlink("kept.txt", root.join("in.txt")).unwrap();
        // A directory on the way is a link.
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();

        for path in ["out.txt", "in.txt", "linked/target.txt", "linked/new.txt"] {
            for content in [Some("decided\n"), None] {
                let error = write_decided_content(root, &decided(path, content))
                    .expect_err(&format!("{path} {content:?} goes through a link"))
                    .to_string();
                assert!(error.contains("is not a regular"), "{path}: {error}");
            }
        }
        assert_eq!(read(outside.path(), "target.txt"), "outside\n");
        assert_eq!(read(outside.path(), "guide.txt"), "outside guide\n");
        assert!(!outside.path().join("new.txt").exists());
        assert_eq!(read(root, "kept.txt"), "kept\n");
        assert!(root.join("out.txt").is_symlink() && root.join("in.txt").is_symlink());
    }

    #[test]
    fn a_directory_in_the_files_place_and_a_file_in_a_directorys_place_are_refused() {
        let dir = checkout();
        let root = dir.path();
        for (path, content) in [
            ("docs", Some("decided\n")),
            ("docs", None),
            ("kept.txt/below.txt", Some("decided\n")),
            ("kept.txt/below.txt", None),
        ] {
            let error = write_decided_content(root, &decided(path, content))
                .expect_err(path)
                .to_string();
            assert!(error.contains("is not a regular"), "{path}: {error}");
        }
        assert_eq!(read(root, "docs/guide.txt"), "guide\n");
        assert_eq!(read(root, "kept.txt"), "kept\n");
    }

    #[test]
    fn a_path_that_leaves_the_checkout_is_refused_before_anything_is_written() {
        let dir = checkout();
        let root = dir.path().join("inner");
        std::fs::create_dir(&root).unwrap();
        for path in ["../escaped.txt", "/escaped.txt", "a/../../escaped.txt", ""] {
            assert!(
                write_decided_content(&root, &decided(path, Some("x\n"))).is_err(),
                "{path:?} must be refused"
            );
        }
        assert!(!dir.path().join("escaped.txt").exists());
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "no file or directory was created"
        );
    }

    #[test]
    fn a_missing_path_is_read_from_the_error_code_not_from_the_path() {
        assert!(svn_says_path_is_missing(
            "svn: warning: W160013: Path '/trunk/x' not found\nsvn: E200009: Could not list all targets because some targets don't exist\n"
        ));
        assert!(svn_says_path_is_missing(
            "svn: E160013: '/x' path not found"
        ));
        // A connection failure for a file named after a code is not absence.
        assert!(!svn_says_path_is_missing(
            "svn: E170013: Unable to connect to a repository at URL 'svn://host/E200009:.txt'\nsvn: E000111: Can't connect to host 'host': Connection refused"
        ));
        assert!(!svn_says_path_is_missing(""));
    }
}
