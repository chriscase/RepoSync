//! Record a conflict decision from the command line the same way the Conflicts page does.
//!
//! The decision goes through `Database::record_conflict_decision`, so the command cannot
//! overwrite a decision that was already made, and with `sync.apply_conflict_decisions`
//! on it asks the engine to write the decision exactly as the page would.

use anyhow::{bail, Context, Result};
use reposync_core::db::queries::{ConflictDecision, ConflictDecisionOutcome};
use reposync_core::db::Database;
use std::path::Path;

/// Record `--accept svn|git` for a conflict. Returns the line to print.
///
/// `request_apply` is the service setting `sync.apply_conflict_decisions`; Personal
/// passes `false` because the engine never applies Personal decisions.
pub fn record(db: &Database, id: &str, accept: &str, request_apply: bool) -> Result<String> {
    let resolution = match accept {
        "svn" => "accept_svn",
        "git" => "accept_git",
        other => bail!("invalid resolution '{}': use 'svn' or 'git'", other),
    };
    record_decision(
        db,
        id,
        resolution,
        None,
        &format!("accepted {accept}"),
        request_apply,
    )
}

/// Record `--content-file <path>`: the file's text is the resolved content, exactly as the
/// page's manual edit stores it. Returns the line to print.
///
/// The file must be UTF-8 text without a NUL byte and no larger than the text RepoSync
/// keeps for a conflict side. An empty file is a decision that the file is empty.
pub fn record_manual_edit(
    db: &Database,
    id: &str,
    content_file: &Path,
    request_apply: bool,
) -> Result<String> {
    use std::io::Read;
    let max = reposync_core::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES as u64;
    let shown = content_file.display();
    // Only a regular file: a pipe or device has no size to check and may never end, and
    // this command holds the data directory's writer lock while it reads. Checked before
    // opening, because opening a pipe already waits for a writer, and again on the open
    // file in case the path was replaced in between.
    let before = std::fs::metadata(content_file)
        .with_context(|| format!("cannot open the content file '{shown}'; nothing was changed"))?;
    if !before.is_file() {
        bail!("the content file '{shown}' is not a regular file; nothing was changed");
    }
    let file = std::fs::File::open(content_file)
        .with_context(|| format!("cannot open the content file '{shown}'; nothing was changed"))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("cannot read the content file '{shown}'; nothing was changed"))?;
    if !metadata.is_file() {
        bail!("the content file '{shown}' is not a regular file; nothing was changed");
    }
    if metadata.len() > max {
        bail!(
            "the content file '{shown}' is {} bytes; the limit is {max}; nothing was changed",
            metadata.len()
        );
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read the content file '{shown}'; nothing was changed"))?;
    if bytes.len() as u64 > max {
        bail!("the content file '{shown}' is over the limit of {max} bytes; nothing was changed");
    }
    let Ok(content) = String::from_utf8(bytes) else {
        bail!("the content file '{shown}' is not UTF-8 text; nothing was changed");
    };
    if content.contains('\0') {
        bail!("the content file '{shown}' contains a NUL byte; nothing was changed");
    }
    record_decision(
        db,
        id,
        "custom",
        Some(&content),
        &format!("manual edit from '{shown}', {} bytes", content.len()),
        request_apply,
    )
}

fn record_decision(
    db: &Database,
    id: &str,
    resolution: &str,
    content: Option<&str>,
    what: &str,
    request_apply: bool,
) -> Result<String> {
    let outcome = db
        .record_conflict_decision(
            id,
            ConflictDecision {
                status: "resolved",
                resolution,
                resolved_by: "cli",
                content,
                expected_version: None,
                request_apply,
            },
        )
        .context("failed to resolve conflict")?;
    match outcome {
        ConflictDecisionOutcome::Recorded {
            apply_requested: true,
        } => Ok(format!(
            "Conflict {id} recorded as resolved ({what}). RepoSync will write the \
             resolution to SVN and Git when the next sync cycle sees the same conflict."
        )),
        ConflictDecisionOutcome::Recorded {
            apply_requested: false,
        } => Ok(format!(
            "Conflict {id} recorded as resolved ({what}). RepoSync did not write \
             the resolution to SVN or Git."
        )),
        ConflictDecisionOutcome::NotFound => bail!("conflict '{id}' not found"),
        ConflictDecisionOutcome::AlreadyDecided {
            status,
            resolution,
            resolved_by,
        } => bail!(
            "conflict '{id}' is already {status}{}{}; nothing was changed",
            resolution
                .map(|value| format!(" as {value}"))
                .unwrap_or_default(),
            resolved_by
                .map(|value| format!(" by {value}"))
                .unwrap_or_default(),
        ),
        // Not reachable while the command sends no expected version.
        ConflictDecisionOutcome::Changed => {
            bail!("conflict '{id}' changed while it was being decided; nothing was changed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{record, record_manual_edit};
    use reposync_core::db::conflict_apply::ConflictApplyState;
    use reposync_core::db::Database;
    use reposync_core::models::Conflict;

    fn db_with_conflict(repo_id: Option<&str>) -> (tempfile::TempDir, Database, String) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = Database::new(tmp.path().join("reposync.db")).unwrap();
        db.initialize().unwrap();
        let mut conflict = Conflict::new("shared.txt".into());
        conflict.svn_content = Some("svn side\n".into());
        conflict.git_content = Some("git side\n".into());
        conflict.base_content = Some("base\n".into());
        conflict.svn_revision = Some(7);
        conflict.git_hash = Some("a".repeat(40));
        conflict.repo_id = repo_id.map(str::to_string);
        let id = db.record_detected_conflict(&conflict).unwrap();
        (tmp, db, id)
    }

    #[test]
    fn a_decision_is_recorded_once_and_a_second_one_changes_nothing() {
        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        let line = record(&db, &id, "git", false).unwrap();
        assert!(line.contains("did not write"), "{line}");
        let row = db.get_conflict(&id).unwrap().unwrap();
        assert_eq!(row.status, "resolved");
        assert_eq!(row.resolution.as_deref(), Some("accept_git"));
        assert_eq!(row.resolved_by.as_deref(), Some("cli"));

        let error = record(&db, &id, "svn", false).unwrap_err().to_string();
        assert!(
            error.contains("already resolved as accept_git by cli"),
            "{error}"
        );
        let row = db.get_conflict(&id).unwrap().unwrap();
        assert_eq!(row.resolution.as_deref(), Some("accept_git"));
    }

    #[test]
    fn with_the_setting_on_the_engine_is_asked_to_write_the_chosen_side() {
        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        let line = record(&db, &id, "svn", true).unwrap();
        assert!(line.contains("will write"), "{line}");
        let apply = db.conflict_apply("repo-a", &id).unwrap().unwrap();
        assert_eq!(apply.state, ConflictApplyState::Requested);
        assert_eq!(apply.resolution, "accept_svn");
        assert_eq!(apply.content, "svn side\n");
        assert_eq!(apply.requested_by, "cli");
    }

    #[test]
    fn with_the_setting_off_or_no_pair_nothing_is_requested() {
        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        record(&db, &id, "svn", false).unwrap();
        assert!(db.conflict_apply("repo-a", &id).unwrap().is_none());

        for scope in [
            None,
            Some(reposync_core::db::personal_scope::PERSONAL_SCOPE_KEY),
        ] {
            let (_tmp, db, id) = db_with_conflict(scope);
            let line = record(&db, &id, "svn", true).unwrap();
            assert!(line.contains("did not write"), "{scope:?}: {line}");
            assert!(db
                .conflict_applies_for_repo(scope.unwrap_or(""))
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn a_deferred_conflict_can_be_resolved_and_a_dismissed_one_cannot() {
        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        db.resolve_conflict(&id, "deferred", "deferred", "someone")
            .unwrap();
        record(&db, &id, "git", false).unwrap();
        let row = db.get_conflict(&id).unwrap().unwrap();
        assert_eq!(
            (row.status.as_str(), row.resolution.as_deref()),
            ("resolved", Some("accept_git"))
        );

        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        db.resolve_conflict(&id, "dismissed", "dismissed", "someone")
            .unwrap();
        let error = record(&db, &id, "git", true).unwrap_err().to_string();
        assert!(error.contains("already dismissed"), "{error}");
        assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "dismissed");
        assert!(db.conflict_apply("repo-a", &id).unwrap().is_none());
    }

    #[test]
    fn an_unknown_conflict_or_side_is_an_error() {
        let (_tmp, db, id) = db_with_conflict(Some("repo-a"));
        let error = record(&db, "no-such-id", "git", false).unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
        let error = record(&db, &id, "both", false).unwrap_err();
        assert!(error.to_string().contains("use 'svn' or 'git'"), "{error}");
        assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "detected");
    }

    fn content_file(dir: &tempfile::TempDir, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join("resolved.txt");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_manual_edit_is_stored_exactly_and_requested_when_the_setting_is_on() {
        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        let text = "merged by hand\r\nno newline at the end";
        let file = content_file(&tmp, text.as_bytes());
        let line = record_manual_edit(&db, &id, &file, true).unwrap();
        assert!(line.contains("manual edit"), "{line}");
        assert!(line.contains("will write"), "{line}");
        let row = db.get_conflict(&id).unwrap().unwrap();
        assert_eq!(
            (row.status.as_str(), row.resolution.as_deref()),
            ("resolved", Some("custom"))
        );
        assert_eq!(row.resolved_by.as_deref(), Some("cli"));
        let apply = db.conflict_apply("repo-a", &id).unwrap().unwrap();
        assert_eq!(apply.state, ConflictApplyState::Requested);
        assert_eq!(apply.resolution, "custom");
        assert_eq!(apply.content, text);
    }

    #[test]
    fn a_manual_edit_with_the_setting_off_is_only_recorded() {
        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        let file = content_file(&tmp, b"merged\n");
        let line = record_manual_edit(&db, &id, &file, false).unwrap();
        assert!(line.contains("did not write"), "{line}");
        assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "resolved");
        assert_eq!(
            db.conflict_resolved_content(&id).unwrap().as_deref(),
            Some("merged\n")
        );
        assert!(db.conflict_apply("repo-a", &id).unwrap().is_none());
    }

    #[test]
    fn an_empty_content_file_decides_an_empty_file() {
        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        let file = content_file(&tmp, b"");
        record_manual_edit(&db, &id, &file, true).unwrap();
        let apply = db.conflict_apply("repo-a", &id).unwrap().unwrap();
        assert_eq!(apply.content, "");
        assert!(!apply.delete);
    }

    #[test]
    fn a_content_file_that_cannot_be_a_text_decision_changes_nothing() {
        let too_large = vec![b'a'; reposync_core::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES + 1];
        for (bytes, reason) in [
            (&b"\xff\xfe not text"[..], "not UTF-8"),
            (&b"text\0more"[..], "NUL"),
            (&too_large[..], "limit"),
        ] {
            let (tmp, db, id) = db_with_conflict(Some("repo-a"));
            let file = content_file(&tmp, bytes);
            let error = record_manual_edit(&db, &id, &file, true)
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason), "{reason}: {error}");
            assert!(error.contains("nothing was changed"), "{error}");
            assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "detected");
            assert!(db.conflict_apply("repo-a", &id).unwrap().is_none());
        }

        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        let missing = tmp.path().join("no-such-file.txt");
        for (path, reason) in [
            (missing, "cannot open"),
            (tmp.path().to_path_buf(), "not a regular file"),
        ] {
            let error = format!(
                "{:#}",
                record_manual_edit(&db, &id, &path, true).unwrap_err()
            );
            assert!(error.contains(reason), "{reason}: {error}");
            assert!(error.contains("nothing was changed"), "{error}");
            assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "detected");
        }
    }

    /// A device or pipe has no size to check and may never end. It is refused before it
    /// is opened: opening a pipe with no writer would already wait for ever.
    #[cfg(unix)]
    #[test]
    fn a_content_file_that_is_a_device_or_pipe_is_refused_without_opening_it() {
        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        let pipe = tmp.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        for path in [std::path::Path::new("/dev/zero"), pipe.as_path()] {
            let error = record_manual_edit(&db, &id, path, true)
                .unwrap_err()
                .to_string();
            assert!(error.contains("not a regular file"), "{error}");
            assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "detected");
        }
    }

    /// On a conflict the engine cannot apply, a manual edit is recorded and nothing is
    /// requested, as with `--accept`.
    #[test]
    fn a_manual_edit_on_a_conflict_without_both_texts_is_only_recorded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = Database::new(tmp.path().join("reposync.db")).unwrap();
        db.initialize().unwrap();
        let mut conflict = Conflict::new("image.png".into());
        conflict.svn_revision = Some(7);
        conflict.git_hash = Some("a".repeat(40));
        conflict.repo_id = Some("repo-a".into());
        let id = db.record_detected_conflict(&conflict).unwrap();
        let file = content_file(&tmp, b"text\n");
        let line = record_manual_edit(&db, &id, &file, true).unwrap();
        assert!(line.contains("did not write"), "{line}");
        assert_eq!(db.get_conflict(&id).unwrap().unwrap().status, "resolved");
        assert!(db.conflict_apply("repo-a", &id).unwrap().is_none());
    }

    #[test]
    fn a_manual_edit_cannot_replace_a_decision_already_made() {
        let (tmp, db, id) = db_with_conflict(Some("repo-a"));
        record(&db, &id, "git", true).unwrap();
        let file = content_file(&tmp, b"merged\n");
        let error = record_manual_edit(&db, &id, &file, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("already resolved as accept_git"), "{error}");
        let apply = db.conflict_apply("repo-a", &id).unwrap().unwrap();
        assert_eq!(apply.resolution, "accept_git");
    }
}
