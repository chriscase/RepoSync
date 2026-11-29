//! Record a conflict decision from the command line the same way the Conflicts page does.
//!
//! The decision goes through `Database::record_conflict_decision`, so the command cannot
//! overwrite a decision that was already made, and with `sync.apply_conflict_decisions`
//! on it asks the engine to write the decision exactly as the page would.

use anyhow::{bail, Context, Result};
use reposync_core::db::queries::{ConflictDecision, ConflictDecisionOutcome};
use reposync_core::db::Database;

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
    let outcome = db
        .record_conflict_decision(
            id,
            ConflictDecision {
                status: "resolved",
                resolution,
                resolved_by: "cli",
                content: None,
                expected_version: None,
                request_apply,
            },
        )
        .context("failed to resolve conflict")?;
    match outcome {
        ConflictDecisionOutcome::Recorded {
            apply_requested: true,
        } => Ok(format!(
            "Conflict {id} recorded as resolved (accepted {accept}). RepoSync will write the \
             resolution to SVN and Git when the next sync cycle sees the same conflict."
        )),
        ConflictDecisionOutcome::Recorded {
            apply_requested: false,
        } => Ok(format!(
            "Conflict {id} recorded as resolved (accepted {accept}). RepoSync did not write \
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
    use super::record;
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
}
