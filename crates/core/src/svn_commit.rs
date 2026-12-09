//! Read-then-maybe-finalize inspection for one team-engine Git→SVN commit.

use std::collections::BTreeMap;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::db::svn_commit_operations::{
    svn_commit_target_fingerprint, IntendedPath, ReconciledSvnCommit, SvnCommitOperation,
    SvnCommitOperationState,
};
use crate::db::Database;
use crate::errors::{DatabaseError, SvnError};
use crate::path_projection::{
    git_intent_path, svn_log_path_to_branch_relative, svn_path_identity, SvnPathIdentity,
};
use crate::svn::SvnClient;

const OPERATION_TRAILER: &str = "RepoSync-Operation:";
const GIT_SHA_TRAILER: &str = "RepoSync-Git-SHA:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvnCommitInspect {
    UniqueMatch {
        svn_rev: i64,
        svn_tree: String,
        changed_paths: Vec<IntendedPath>,
    },
    AbsentUnchanged,
    Conflict {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct SvnCommitReconcileResult {
    pub operation: SvnCommitOperation,
    pub inspect: SvnCommitInspect,
    pub finalized: bool,
    pub resume_authorized: bool,
}

pub fn operation_commit_message(original: &str, git_sha: &str, operation_id: &str) -> String {
    let short = &git_sha[..8.min(git_sha.len())];
    format!(
        "{original}\n\n[reposync] synced from Git {short}\n{OPERATION_TRAILER} {operation_id}\n{GIT_SHA_TRAILER} {git_sha}"
    )
}

/// Append durable operation identity trailers to a formatted personal Git→SVN message.
pub fn append_durable_git_to_svn_identity(
    message: &str,
    git_sha: &str,
    operation_id: &str,
) -> String {
    format!("{message}\n{OPERATION_TRAILER} {operation_id}\n{GIT_SHA_TRAILER} {git_sha}")
}

pub fn hash_regular_file_tree(root: &Path) -> Result<String, std::io::Error> {
    let mut files = BTreeMap::new();
    collect_regular_files(root, root, &mut files)?;
    let mut hasher = Sha256::new();
    for (path, digest) in files {
        hasher.update(path.as_bytes());
        hasher.update([0]);
        hasher.update(digest.as_bytes());
        hasher.update(*b"\n");
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_regular_files(
    root: &Path,
    current: &Path,
    files: &mut BTreeMap<String, String>,
) -> Result<(), std::io::Error> {
    // Nothing is read through a link: a link is an entry of its own, and the
    // tree is the same whatever the link points at.
    match std::fs::symlink_metadata(current) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if name == ".svn" {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            collect_regular_files(root, &path, files)?;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)?;
            #[cfg(unix)]
            let target = {
                use std::os::unix::ffi::OsStrExt;
                target.as_os_str().as_bytes().to_vec()
            };
            #[cfg(not(unix))]
            let target = target.to_string_lossy().into_owned().into_bytes();
            files.insert(
                relative,
                format!("{}:link", hex::encode(Sha256::digest(&target))),
            );
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        let mut digest = hex::encode(Sha256::digest(&bytes));
        // An executable file is a different tree entry from the same bytes
        // without the bit. A tree with no executable file hashes as before.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 != 0 {
                digest.push_str(":executable");
            }
        }
        files.insert(relative, digest);
    }
    Ok(())
}

pub fn intended_paths_from_contents(
    files: &[(String, String, Option<Vec<u8>>)],
) -> Vec<IntendedPath> {
    let mut paths: Vec<IntendedPath> = files
        .iter()
        .map(|(action, path, content)| IntendedPath {
            action: action.clone(),
            path: git_intent_path(path),
            content_sha256: content
                .as_ref()
                .map(|bytes| hex::encode(Sha256::digest(bytes))),
        })
        .collect();
    paths.sort_by(|a, b| a.path.cmp(&b.path));
    paths
}

pub fn normalize_svn_path(path: &str) -> String {
    git_intent_path(path)
}

/// Re-read the regular-file tree hash for an exact SVN revision export.
pub async fn observed_svn_tree_at_revision(
    svn: &SvnClient,
    revision: i64,
) -> Result<String, SvnError> {
    let snapshot = tempfile::tempdir().map_err(SvnError::IoError)?;
    let dest = snapshot.path().join("export");
    // The tree hash below never follows a link, so a tree holding links is
    // read as it is stored.
    svn.carrying_links().export("", revision, &dest).await?;
    hash_regular_file_tree(&dest).map_err(SvnError::IoError)
}

/// Marks a tree hash taken from SVN's stored form: keywords unexpanded and no
/// line-ending translation. Team sync records these, so that a file with
/// `svn:keywords` or `svn:eol-style` compares equal before and after a commit.
pub const STORED_TREE_PREFIX: &str = "stored:";

/// The stored-form tree hash of an exported or working tree.
pub fn stored_tree_hash(root: &std::path::Path) -> std::io::Result<String> {
    Ok(format!(
        "{STORED_TREE_PREFIX}{}",
        hash_regular_file_tree(root)?
    ))
}

/// What a tree holds at a relative path, found without following a link in any
/// component. A path below something that is not a real folder holds nothing.
pub(crate) fn node_without_following(
    root: &std::path::Path,
    path: &str,
) -> std::io::Result<Option<(std::path::PathBuf, std::fs::Metadata)>> {
    let mut current = root.to_path_buf();
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        if component.is_empty() || component == "." || component == ".." {
            return Err(std::io::Error::other("path is not a plain relative path"));
        }
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if components.peek().is_none() => return Ok(Some((current, meta))),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Turn `base`, an export of the revision a commit starts from, into the tree
/// the commit is meant to produce. At each changed path `base` is made to hold
/// what `changed`, an export of the staged working copy, holds there: its file
/// or link, or nothing. Where the working copy holds a folder at a changed
/// path, the folder's other content in `base` is kept, as SVN keeps it. Paths
/// the commit does not touch keep the bytes the repository holds, which an
/// export of a working copy does not promise for a keyword file whose stored
/// text is expanded.
///
/// Both trees are private to the caller. No component of a path is followed
/// through a link in either tree, so nothing outside them is read, written or
/// removed whatever links the trees hold.
pub fn overlay_changed_paths<'a>(
    base: &std::path::Path,
    changed: &std::path::Path,
    paths: impl Iterator<Item = &'a str>,
) -> std::io::Result<()> {
    for path in paths {
        let source = node_without_following(changed, path)?;
        if source.as_ref().is_some_and(|(_, meta)| meta.is_dir()) {
            // A folder SVN keeps. A file or link in its place in `base` gives
            // way to it; the folder's entries are changed paths of their own.
            if let Some((target, meta)) = node_without_following(base, path)? {
                if !meta.is_dir() {
                    std::fs::remove_file(&target)?;
                }
            }
            continue;
        }
        if let Some((target, meta)) = node_without_following(base, path)? {
            if meta.is_dir() {
                std::fs::remove_dir_all(&target)?;
            } else {
                std::fs::remove_file(&target)?;
            }
        }
        let Some((source, meta)) = source else {
            continue;
        };
        // Parents are made real folders one component at a time; a file or
        // link in the way of one was replaced by the folder.
        let mut target = base.to_path_buf();
        let components: Vec<&str> = path.split('/').collect();
        for component in &components[..components.len() - 1] {
            target.push(component);
            match std::fs::symlink_metadata(&target) {
                Ok(existing) if existing.is_dir() => {}
                Ok(_) => {
                    std::fs::remove_file(&target)?;
                    std::fs::create_dir(&target)?;
                }
                Err(_) => std::fs::create_dir(&target)?,
            }
        }
        target.push(components[components.len() - 1]);
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &target)?;
            #[cfg(not(unix))]
            return Err(std::io::Error::other(
                "links are not carried on this platform",
            ));
        } else if meta.is_file() {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// Re-read the tree hash of a revision in the form `recorded` was taken in.
pub async fn observed_svn_tree_like(
    svn: &SvnClient,
    revision: i64,
    recorded: &str,
) -> Result<String, SvnError> {
    if !recorded.starts_with(STORED_TREE_PREFIX) {
        return observed_svn_tree_at_revision(svn, revision).await;
    }
    let snapshot = tempfile::tempdir().map_err(SvnError::IoError)?;
    let dest = snapshot.path().join("export");
    svn.export_exact("", revision, &dest).await?;
    stored_tree_hash(&dest).map_err(SvnError::IoError)
}

fn operation_path_identity(
    op: &SvnCommitOperation,
    live_root_url: &str,
) -> Result<SvnPathIdentity, SvnError> {
    let identity = svn_path_identity(live_root_url, &op.target_svn_path)?;
    if !op.target_svn_root_url.is_empty()
        && (crate::path_projection::normalize_svn_url(&op.target_svn_root_url) != identity.root_url
            || op.target_svn_branch_path != identity.branch_path)
    {
        return Err(SvnError::LineageRefused {
            reason: "svn_journal_namespace_mismatch".into(),
            detail: "retained journal namespace differs from the checked live target; no reinterpretation".into(),
        });
    }
    Ok(identity)
}

fn paths_match(
    intended: &[IntendedPath],
    observed: &[IntendedPath],
    identity: &SvnPathIdentity,
) -> bool {
    let intended_keys: Vec<(String, String)> = intended
        .iter()
        .map(|p| (p.action.clone(), git_intent_path(&p.path)))
        .collect();
    let Some(observed_keys) = observed
        .iter()
        .map(|item| {
            svn_log_path_to_branch_relative(&item.path, identity)
                .map(|path| (item.action.clone(), path))
        })
        .collect::<Option<Vec<(String, String)>>>()
    else {
        return false;
    };
    let below = |path: &str, ancestor: &str| path.starts_with(&format!("{ancestor}/"));
    // SVN records a path that changes between a file, a link and a folder as
    // replaced ("R"), and a folder removed with everything in it as one entry.
    // The tree hash is what proves the content; this only ties the revision's
    // paths to the write that was planned.
    intended_keys.iter().all(|(action, path)| {
        observed_keys.iter().any(|(seen, seen_path)| {
            (seen == action && seen_path == path)
                || (seen == "R" && seen_path == path)
                || (action == "D" && (seen == "D" || seen == "R") && below(path, seen_path))
                || (action == "A" && seen == "R" && below(path, seen_path))
        })
    }) && observed_keys.iter().all(|(seen, seen_path)| {
        intended_keys.iter().any(|(action, path)| {
            (action == seen && path == seen_path)
                || (seen == "A" && action == "A" && below(path, seen_path))
                || (seen == "R" && (path == seen_path || below(path, seen_path)))
                || (seen == "D" && action == "D" && below(path, seen_path))
        })
    })
}

/// RepoSync appends durable trailers as the final `RepoSync-Operation` /
/// `RepoSync-Git-SHA` pair in the SVN log message. Earlier quoted copies in
/// `{original_message}` must not override that block.
fn reposync_appended_trailer_pair(message: &str) -> Option<(&str, &str)> {
    let lines: Vec<&str> = message.lines().map(str::trim).collect();
    if lines.len() < 2 {
        return None;
    }
    let sha_line = lines[lines.len() - 1];
    let op_line = lines[lines.len() - 2];
    let sha = sha_line.strip_prefix(GIT_SHA_TRAILER)?.trim();
    let op_id = op_line.strip_prefix(OPERATION_TRAILER)?.trim();
    Some((op_id, sha))
}

/// Personal-format trailers live in the final paragraph; only trailing metadata
/// lines in that block may bind identity (not quoted/decoy lines earlier).
fn legacy_trailing_personal_git_sha(message: &str) -> Option<&str> {
    let trimmed = message.trim_end();
    let block = trimmed.rsplit("\n\n").next().unwrap_or(trimmed);
    let lines: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut trailers_rev = Vec::new();
    for line in lines.iter().rev() {
        if is_personal_metadata_trailer_line(line) {
            trailers_rev.push(*line);
        } else {
            break;
        }
    }
    for line in trailers_rev {
        if let Some(value) = line.strip_prefix("Git-SHA:") {
            let sha = value.trim();
            if !sha.is_empty() {
                return Some(sha);
            }
        }
    }
    None
}

fn is_personal_metadata_trailer_line(line: &str) -> bool {
    line.starts_with("Git-SHA:")
        || line.starts_with("SVN-Revision:")
        || line.starts_with("PR-Number:")
        || line.starts_with("PR-Branch:")
        || line.starts_with("RepoSync-")
}

fn message_carries_identity(message: &str, op: &SvnCommitOperation) -> bool {
    if let Some((op_id, sha)) = reposync_appended_trailer_pair(message) {
        return op_id == op.id && sha == op.source_git_sha;
    }

    // Personal-format commits may omit RepoSync-Operation; only the final
    // trailer block's Git-SHA line may bind the durable intent.
    legacy_trailing_personal_git_sha(message) == Some(op.source_git_sha.as_str())
}

pub async fn inspect_git_to_svn_commit(
    svn: &SvnClient,
    op: &SvnCommitOperation,
) -> SvnCommitInspect {
    let info = match svn.info().await {
        Ok(info) => info,
        Err(error) => {
            return SvnCommitInspect::Unavailable {
                reason: format!("SVN inspection unavailable: {error}"),
            }
        }
    };
    if info.uuid != op.target_svn_uuid || info.url != op.target_svn_path {
        return SvnCommitInspect::Conflict {
            reason: "SVN UUID or path differs from the recorded target".into(),
        };
    }
    if info.latest_rev < op.pre_write_svn_rev {
        return SvnCommitInspect::Conflict {
            reason: "SVN revision is behind the recorded pre-write revision".into(),
        };
    }
    if info.latest_rev == op.pre_write_svn_rev {
        return match observed_svn_tree_like(svn, info.latest_rev, &op.pre_write_svn_tree).await {
            Ok(tree) if tree == op.pre_write_svn_tree => SvnCommitInspect::AbsentUnchanged,
            Ok(_) => SvnCommitInspect::Conflict {
                reason: "pre-write revision is unchanged but its tree is not".into(),
            },
            Err(error) => SvnCommitInspect::Unavailable {
                reason: format!("could not hash the pre-write SVN tree: {error}"),
            },
        };
    }
    if info.latest_rev != op.pre_write_svn_rev + 1 {
        return SvnCommitInspect::Conflict {
            reason: "SVN advanced by more than the one planned revision".into(),
        };
    }
    let log = match svn.log(info.latest_rev, info.latest_rev).await {
        Ok(entries) => entries,
        Err(error) => {
            return SvnCommitInspect::Unavailable {
                reason: format!("SVN log inspection failed: {error}"),
            }
        }
    };
    if log.len() != 1 {
        return SvnCommitInspect::Unavailable {
            reason: "SVN log did not return exactly one candidate revision".into(),
        };
    }
    let entry = &log[0];
    if entry.revision != info.latest_rev {
        return SvnCommitInspect::Conflict {
            reason: "SVN log revision is not the immediate successor".into(),
        };
    }
    if !message_carries_identity(&entry.message, op) {
        return SvnCommitInspect::Conflict {
            reason: "successor revision does not carry the durable operation identity".into(),
        };
    }
    let identity = match operation_path_identity(op, &info.root_url) {
        Ok(identity) => identity,
        Err(error) => {
            return SvnCommitInspect::Conflict {
                reason: error.to_string(),
            }
        }
    };
    let raw_observed: Vec<IntendedPath> = entry
        .changed_paths
        .iter()
        .map(|path| IntendedPath {
            action: path.action.clone(),
            path: path.path.clone(),
            content_sha256: None,
        })
        .collect();
    if raw_observed
        .iter()
        .any(|item| svn_log_path_to_branch_relative(&item.path, &identity).is_none())
    {
        return SvnCommitInspect::Conflict {
            reason: "successor changed paths include entries outside the pinned branch namespace"
                .into(),
        };
    }
    if !paths_match(&op.intended_changed_paths, &raw_observed, &identity) {
        return SvnCommitInspect::Conflict {
            reason: "successor changed paths are not a unique match for the intended write".into(),
        };
    }
    let mut observed: Vec<IntendedPath> = raw_observed
        .into_iter()
        .filter_map(|item| {
            let branch_relative = svn_log_path_to_branch_relative(&item.path, &identity)?;
            Some(IntendedPath {
                action: item.action,
                path: branch_relative,
                content_sha256: None,
            })
        })
        .collect();
    observed.sort_by(|a, b| a.path.cmp(&b.path));
    let tree = match observed_svn_tree_like(svn, info.latest_rev, &op.intended_svn_tree).await {
        Ok(tree) => tree,
        Err(error) => {
            return SvnCommitInspect::Unavailable {
                reason: format!("could not hash the successor SVN tree: {error}"),
            }
        }
    };
    if tree != op.intended_svn_tree {
        return SvnCommitInspect::Conflict {
            reason: "successor tree is not the intended Git-to-SVN tree".into(),
        };
    }
    SvnCommitInspect::UniqueMatch {
        svn_rev: info.latest_rev,
        svn_tree: tree,
        changed_paths: observed,
    }
}

pub async fn apply_svn_commit_reconciliation(
    db: &Database,
    repo_id: &str,
    op_id: &str,
    svn: &SvnClient,
    projection: &str,
) -> Result<SvnCommitReconcileResult, DatabaseError> {
    let requested = db
        .get_svn_commit_operation(repo_id, op_id)?
        .ok_or_else(|| DatabaseError::Other("git-to-svn commit operation not found".into()))?;
    let active = db.active_svn_commit_operation(repo_id)?;
    if active.is_none() && requested.state == SvnCommitOperationState::Completed {
        return Ok(SvnCommitReconcileResult {
            inspect: SvnCommitInspect::UniqueMatch {
                svn_rev: requested.last_confirmed_svn_rev.unwrap_or(0),
                svn_tree: requested
                    .last_confirmed_svn_tree
                    .clone()
                    .unwrap_or_default(),
                changed_paths: requested.intended_changed_paths.clone(),
            },
            operation: requested,
            finalized: true,
            resume_authorized: false,
        });
    }
    if active.as_ref().is_none_or(|op| op.id != op_id)
        || requested.state != SvnCommitOperationState::ReconciliationRequired
    {
        return Err(DatabaseError::Other(
            "operation is not this repository's active git-to-svn reconciliation hold".into(),
        ));
    }
    let info = svn
        .info()
        .await
        .map_err(|e| DatabaseError::Other(format!("SVN inspection unavailable: {e}")))?;
    let fingerprint =
        svn_commit_target_fingerprint(repo_id, &info.uuid, svn.url(), &info.url, projection);
    if requested.target_fingerprint != fingerprint {
        let operation = db.note_svn_commit_reconciliation_reason(
            repo_id,
            op_id,
            "Git-to-SVN target fingerprint changed; review required",
        )?;
        return Ok(SvnCommitReconcileResult {
            operation,
            inspect: SvnCommitInspect::Conflict {
                reason: "Git-to-SVN target fingerprint changed; review required".into(),
            },
            finalized: false,
            resume_authorized: false,
        });
    }
    let inspect = inspect_git_to_svn_commit(svn, &requested).await;
    match &inspect {
        SvnCommitInspect::UniqueMatch {
            svn_rev, svn_tree, ..
        } => {
            match db.finalize_verified_svn_commit(repo_id, op_id, *svn_rev, svn_tree, &fingerprint)
            {
                Ok(ReconciledSvnCommit {
                    operation,
                    finalized,
                    resume_authorized,
                }) => Ok(SvnCommitReconcileResult {
                    operation,
                    inspect,
                    finalized,
                    resume_authorized,
                }),
                Err(DatabaseError::Other(reason))
                    if reason.contains("fingerprint")
                        || reason.contains("differs")
                        || reason.contains("not after") =>
                {
                    let operation =
                        db.note_svn_commit_reconciliation_reason(repo_id, op_id, &reason)?;
                    Ok(SvnCommitReconcileResult {
                        operation,
                        inspect: SvnCommitInspect::Conflict { reason },
                        finalized: false,
                        resume_authorized: false,
                    })
                }
                Err(error) => Err(error),
            }
        }
        SvnCommitInspect::AbsentUnchanged => {
            let operation = db.authorize_git_to_svn_resume(
                repo_id,
                op_id,
                "Effect is absent and the pre-write SVN target is unchanged; the worker may resume that one planned write",
            )?;
            Ok(SvnCommitReconcileResult {
                operation,
                inspect,
                finalized: false,
                resume_authorized: true,
            })
        }
        SvnCommitInspect::Conflict { reason } | SvnCommitInspect::Unavailable { reason } => {
            let operation = db.note_svn_commit_reconciliation_reason(repo_id, op_id, reason)?;
            Ok(SvnCommitReconcileResult {
                operation,
                inspect,
                finalized: false,
                resume_authorized: false,
            })
        }
    }
}

#[cfg(all(test, unix))]
mod tree_tests {
    use super::*;

    fn intended(action: &str, path: &str) -> IntendedPath {
        IntendedPath {
            action: action.into(),
            path: path.into(),
            content_sha256: None,
        }
    }

    /// A link is an entry of its own: its target is hashed, never what it points at,
    /// and nothing below a linked directory is read.
    #[test]
    fn a_link_is_hashed_as_a_link() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"one").unwrap();
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(tree.path().join("file"), b"target").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), tree.path().join("to-file"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.path().join("to-dir")).unwrap();
        std::os::unix::fs::symlink("nowhere", tree.path().join("dangling")).unwrap();
        let before = hash_regular_file_tree(tree.path()).unwrap();
        // What a link points at is not part of the tree.
        std::fs::write(outside.path().join("secret"), b"two").unwrap();
        std::fs::write(outside.path().join("added"), b"new").unwrap();
        assert_eq!(hash_regular_file_tree(tree.path()).unwrap(), before);
        // Its target is.
        std::fs::remove_file(tree.path().join("dangling")).unwrap();
        std::os::unix::fs::symlink("elsewhere", tree.path().join("dangling")).unwrap();
        let retargeted = hash_regular_file_tree(tree.path()).unwrap();
        assert_ne!(retargeted, before);
        // A link is not the regular file holding its target as text.
        std::fs::remove_file(tree.path().join("dangling")).unwrap();
        std::fs::write(tree.path().join("dangling"), b"elsewhere").unwrap();
        assert_ne!(hash_regular_file_tree(tree.path()).unwrap(), retargeted);
    }

    /// SVN reports a change of type as a replaced path and a removed folder as one path.
    #[test]
    fn replaced_paths_match_the_planned_write() {
        let identity = svn_path_identity("file:///repo", "file:///repo/trunk").unwrap();
        let seen = |entries: &[(&str, &str)]| -> Vec<IntendedPath> {
            entries
                .iter()
                .map(|(action, path)| intended(action, &format!("/trunk/{path}")))
                .collect()
        };
        // A file that becomes a link, or a link that becomes a file.
        assert!(paths_match(
            &[intended("M", "a")],
            &seen(&[("R", "a")]),
            &identity
        ));
        // A file that becomes a folder.
        assert!(paths_match(
            &[intended("D", "a"), intended("A", "a/b")],
            &seen(&[("R", "a"), ("A", "a/b")]),
            &identity
        ));
        // A folder that becomes a file.
        assert!(paths_match(
            &[
                intended("D", "a/b"),
                intended("D", "a/c/d"),
                intended("A", "a")
            ],
            &seen(&[("R", "a")]),
            &identity
        ));
        // An unplanned path is still refused, replaced or not.
        assert!(!paths_match(
            &[intended("M", "a")],
            &seen(&[("R", "a"), ("R", "z")]),
            &identity
        ));
        assert!(!paths_match(
            &[intended("M", "a")],
            &seen(&[("M", "a"), ("D", "z")]),
            &identity
        ));
        assert!(!paths_match(
            &[intended("M", "a"), intended("A", "b")],
            &seen(&[("R", "a")]),
            &identity
        ));
    }
}

#[cfg(test)]
mod identity_tests {
    use super::message_carries_identity;
    use crate::db::svn_commit_operations::{SvnCommitOperation, SvnCommitOperationState};

    fn sample_op(operation_id: &str, git_sha: &str) -> SvnCommitOperation {
        SvnCommitOperation {
            version: 1,
            id: operation_id.into(),
            repo_id: "pair".into(),
            operation_type: "git_to_svn".into(),
            initiator_id: "test".into(),
            request_id: "req".into(),
            personal_pr_sync_id: None,
            target_fingerprint: "fp".into(),
            created_at: "2020-01-01T00:00:00Z".into(),
            updated_at: "2020-01-01T00:00:00Z".into(),
            state: SvnCommitOperationState::ReconciliationRequired,
            source_git_sha: git_sha.into(),
            source_git_parent: None,
            source_git_tree: "tree".into(),
            target_svn_uuid: "uuid".into(),
            target_svn_path: "/svn".into(),
            target_svn_root_url: String::new(),
            target_svn_branch_path: String::new(),
            pre_write_svn_rev: 1,
            pre_write_svn_tree: "pre".into(),
            projection: "{}".into(),
            intended_changed_paths: Vec::new(),
            intended_svn_tree: "intended".into(),
            author: "svn".into(),
            source_message: "msg".into(),
            last_confirmed_svn_rev: None,
            last_confirmed_svn_tree: None,
            resume_authorized: false,
            outcome_detail: None,
        }
    }

    #[test]
    fn repo_sync_operation_trailer_must_match_operation_id() {
        let sha = "c".repeat(40);
        let op = sample_op("op-expected", &sha);
        let message = format!("sync\n\nRepoSync-Operation: op-other\nRepoSync-Git-SHA: {sha}");
        assert!(!message_carries_identity(&message, &op));
    }

    #[test]
    fn legacy_git_sha_without_operation_trailer_still_matches() {
        let sha = "d".repeat(40);
        let op = sample_op("op-expected", &sha);
        let message = format!("sync\n\nGit-SHA: {sha}");
        assert!(message_carries_identity(&message, &op));
    }

    #[test]
    fn legacy_git_sha_mid_message_does_not_match_without_final_trailer_block() {
        let sha = "f".repeat(40);
        let decoy = "e".repeat(40);
        let op = sample_op("op-expected", &sha);
        let message = format!("release notes\nGit-SHA: {decoy}\n\nShip\n\nGit-SHA: {sha}");
        assert!(message_carries_identity(&message, &op));
        let mid_only = format!("release notes\nGit-SHA: {sha}\nstill editing");
        assert!(!message_carries_identity(&mid_only, &op));
    }

    #[test]
    fn quoted_operation_trailer_in_body_does_not_override_appended_block() {
        let sha = "e".repeat(40);
        let op = sample_op("op-expected", &sha);
        let message = format!(
            "release notes\n\nRepoSync-Operation: op-decoy\nRepoSync-Git-SHA: decoysha\n\nRepoSync-Operation: op-expected\nRepoSync-Git-SHA: {sha}"
        );
        assert!(message_carries_identity(&message, &op));
    }

    #[cfg(unix)]
    #[test]
    fn the_overlay_never_reaches_through_a_link_in_either_tree() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("file"), "outside").unwrap();
        std::fs::create_dir(outside.path().join("folder")).unwrap();
        std::fs::write(outside.path().join("folder/inner"), "outside").unwrap();
        let base = tempfile::tempdir().unwrap();
        let changed = tempfile::tempdir().unwrap();
        // A link where the paths expect a folder, in each tree.
        std::os::unix::fs::symlink(outside.path(), base.path().join("d")).unwrap();
        std::os::unix::fs::symlink(outside.path(), changed.path().join("e")).unwrap();
        std::fs::create_dir(changed.path().join("d")).unwrap();
        std::fs::write(changed.path().join("d/new"), "new").unwrap();
        super::overlay_changed_paths(
            base.path(),
            changed.path(),
            ["d/file", "d/folder", "d/new", "e/file"].into_iter(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(outside.path().join("file")).unwrap(),
            "outside"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("folder/inner")).unwrap(),
            "outside"
        );
        assert!(!outside.path().join("new").exists());
        // The link gave way to the folder the written path needs.
        assert!(std::fs::symlink_metadata(base.path().join("d"))
            .unwrap()
            .is_dir());
        assert_eq!(
            std::fs::read_to_string(base.path().join("d/new")).unwrap(),
            "new"
        );
        // Nothing is copied from behind the link in the working copy export.
        assert!(std::fs::symlink_metadata(base.path().join("e")).is_err());
    }

    #[test]
    fn the_overlay_keeps_a_folder_the_working_copy_keeps() {
        let base = tempfile::tempdir().unwrap();
        let changed = tempfile::tempdir().unwrap();
        for root in [base.path(), changed.path()] {
            std::fs::create_dir(root.join("x")).unwrap();
            std::fs::write(root.join("x/a"), "a").unwrap();
            std::fs::write(root.join("gone"), "gone").unwrap();
        }
        std::fs::write(changed.path().join("x/c"), "c").unwrap();
        std::fs::remove_file(changed.path().join("gone")).unwrap();
        // "x" is listed as a delete of a file Git held; SVN holds a folder there.
        super::overlay_changed_paths(
            base.path(),
            changed.path(),
            ["x", "x/c", "gone"].into_iter(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(base.path().join("x/a")).unwrap(),
            "a"
        );
        assert_eq!(
            std::fs::read_to_string(base.path().join("x/c")).unwrap(),
            "c"
        );
        assert!(!base.path().join("gone").exists());
    }
}
