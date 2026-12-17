//! #73: a recorded decision is written to both repositories by the real engine, only when
//! the service allows it and only for the conflict it was made on. Same owned, disposable
//! fixtures as the overlap test: `file://` SVN, a local bare Git origin, temporary SQLite.

use super::*;
use reposync_core::db::conflict_apply::ConflictApplyState;
use reposync_core::db::queries::ConflictDecisionOutcome;

const CUSTOM: &str = "alpha\nmerged by hand: SVN and Git\nomega\n";

/// Replace the fixture's engine with one that has decision applying on or off.
fn reopen(fx: &mut Fixture, apply_decisions: bool) {
    let db = Database::new(&fx.db_path).unwrap();
    db.initialize().unwrap();
    let engine = open_engine_with(
        db,
        GitClient::new(&fx.bridge).unwrap(),
        &fx.svn_root,
        &fx.trunk_url,
        fx.tmp.path(),
        apply_decisions,
    );
    drop(std::mem::replace(&mut fx.engine, engine));
}

/// Divergent edits to the same line on both sides. Returns (SVN revision, Git commit).
fn diverge(fx: &Fixture) -> (i64, String) {
    svn_update(&fx.wc);
    let rev = svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["add", "--", "shared.txt"]);
    git_cli(&fx.developer, &["commit", "-m", "Git edits shared line"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);
    (rev, head_sha(&fx.developer))
}

/// Run the cycle that holds the conflict and return its row id.
async fn hold(fx: &Fixture) -> String {
    match fx.engine.run_sync_cycle().await {
        Err(SyncError::UnresolvableConflict { file_path, .. }) => {
            assert_eq!(file_path, "shared.txt")
        }
        other => panic!("expected the conflict to be held, got {other:?}"),
    }
    let rows = fx.engine.db().list_conflicts(Some("detected"), 10).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows[0].id.clone()
}

/// Record a decision the way the web handler does, against the row as it is now.
fn decide(fx: &Fixture, id: &str, resolution: &str, content: Option<&str>, apply: bool) -> bool {
    let db = fx.engine.db();
    let entry = db.get_conflict_entry(id).unwrap();
    let version = Database::conflict_version(&entry);
    match db
        .record_conflict_decision(
            id,
            reposync_core::db::queries::ConflictDecision {
                status: "resolved",
                resolution,
                resolved_by: "dana",
                content,
                expected_version: Some(&version),
                request_apply: apply,
            },
        )
        .unwrap()
    {
        ConflictDecisionOutcome::Recorded { apply_requested } => apply_requested,
        other => panic!("decision was not recorded: {other:?}"),
    }
}

fn apply_state(fx: &Fixture, id: &str) -> (ConflictApplyState, Option<String>) {
    let apply = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, id)
        .unwrap()
        .expect("apply record");
    (apply.state, apply.detail)
}

fn both_sides(fx: &Fixture) -> (String, String) {
    let state = fx.state();
    (
        state.svn_shared,
        String::from_utf8(
            state
                .remote_files
                .get("shared.txt")
                .cloned()
                .unwrap_or_default(),
        )
        .unwrap(),
    )
}

/// Decide the held conflict, let the engine apply it, and prove both sides and the record.
async fn applies(resolution: &str, content: Option<&str>, expected: &str) {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let (svn_rev, git_sha) = diverge(&fx);
    let id = hold(&fx).await;
    let held = fx.state();
    assert!(decide(&fx, &id, resolution, content, true));
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Requested);
    assert_eq!(
        fx.state(),
        held,
        "recording a decision writes to neither repository"
    );

    let stats = fx
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{resolution}: the applying cycle failed: {error:?}"));
    assert_eq!(
        stats.conflicts_detected, 1,
        "the same conflict is seen once more"
    );

    let (svn, git) = both_sides(&fx);
    assert_eq!(svn, expected.trim_end(), "{resolution}: SVN content");
    assert_eq!(git, expected, "{resolution}: Git content");
    // Written, and not called applied before the next cycle has seen that nothing the
    // decision covers is pending and has read both sides back.
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Applying);

    // Both original histories are kept: the SVN edit is still a revision, the Git edit
    // still an ancestor of the branch.
    let after = fx.state();
    assert!(after.svn_youngest >= svn_rev);
    assert_eq!(
        svn_cat(&fx.trunk_url, "shared.txt", svn_rev),
        SVN_EDIT.trim_end()
    );
    assert!(after.remote_commits.contains(&git_sha));
    assert!(after.git_push_active.is_none() && after.svn_commit_active.is_none());
    assert_eq!(
        fx.engine
            .db()
            .count_conflicts_blocking_apply_for_repo(REPO_ID)
            .unwrap(),
        0
    );

    // Nothing is left: later cycles are quiet and change neither side.
    for _ in 0..2 {
        let quiet = fx.engine.run_sync_cycle().await.expect("quiet cycle");
        assert_eq!(
            (
                quiet.conflicts_detected,
                quiet.svn_to_git_count,
                quiet.git_to_svn_count
            ),
            (0, 0, 0)
        );
    }
    let settled = fx.state();
    assert_eq!(settled.svn_youngest, after.svn_youngest);
    assert_eq!(settled.remote_sha, after.remote_sha);
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Applied, "{detail:?}");
    assert!(detail.unwrap().starts_with("Read back from SVN r"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_manual_edit_is_written_to_both_repositories() {
    applies("custom", Some(CUSTOM), CUSTOM).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_accepting_svn_writes_the_svn_text_to_git() {
    applies("accept_svn", None, SVN_EDIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_accepting_git_writes_the_git_text_to_svn() {
    applies("accept_git", None, GIT_EDIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_with_applying_off_a_decision_stays_a_record_and_the_conflict_is_held_again() {
    let fx = Fixture::new().await;
    diverge(&fx);
    let id = hold(&fx).await;
    let held = fx.state();
    // The web handler passes the service setting, which is off here.
    assert!(!decide(&fx, &id, "custom", Some(CUSTOM), false));
    assert!(fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .is_none());
    let again = hold(&fx).await;
    assert_ne!(again, id, "the conflict is recorded again as a new row");
    assert_eq!(
        fx.state(),
        held,
        "neither repository nor any checkpoint moved"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_request_is_ignored_by_an_engine_with_applying_off() {
    let mut fx = Fixture::new().await;
    diverge(&fx);
    let id = hold(&fx).await;
    let held = fx.state();
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    reopen(&mut fx, false);
    hold(&fx).await;
    assert_eq!(fx.state(), held);
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Requested);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_decision_is_not_applied_to_a_conflict_that_changed() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    diverge(&fx);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "accept_git", None, true));

    // SVN moves on before the engine sees the decision.
    svn_update(&fx.wc);
    let later = "alpha\nSVN edited the shared line again\nomega\n";
    svn_commit_file(&fx.wc, "shared.txt", later, "SVN edits shared line again");
    let before = fx.state();

    let new_row = hold(&fx).await;
    assert_ne!(new_row, id);
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Superseded);
    assert!(detail.unwrap().contains("Nothing was written"));
    assert_eq!(
        fx.state(),
        before,
        "neither repository nor any checkpoint moved"
    );
    let (svn, git) = both_sides(&fx);
    assert_eq!((svn.as_str(), git.as_str()), (later.trim_end(), GIT_EDIT));
}

/// The engine stops after the Git half and before the SVN half. The conflict is then no
/// longer detectable, so the SVN half must find the decided content by commit, also in a
/// new engine after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_decision_interrupted_between_git_and_svn_is_finished_after_restart() {
    use sha2::{Digest, Sha256};
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let (svn_rev, git_sha) = diverge(&fx);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));

    // The engine's debug pause point before the Git→SVN checkout of this commit, pointed
    // at a directory that does not exist, fails the cycle at exactly that point.
    let pause = format!(
        "REPOSYNC_TEST_BEFORE_GIT_TO_SVN_CHECKOUT_{git_sha}_{}",
        hex::encode(Sha256::digest(fx.bridge.to_string_lossy().as_bytes()))
    );
    std::env::set_var(&pause, fx.tmp.path().join("no-such-directory"));
    let interrupted = fx.engine.run_sync_cycle().await;
    std::env::remove_var(&pause);
    assert!(
        interrupted.is_err(),
        "the cycle must stop before the SVN half: {interrupted:?}"
    );

    // Git has the decided content, SVN still has its own edit, the decision is open.
    let (svn, git) = both_sides(&fx);
    assert_eq!((svn.as_str(), git.as_str()), (SVN_EDIT.trim_end(), CUSTOM));
    assert_eq!(fx.state().svn_youngest, svn_rev);
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Applying);

    // Even with the setting turned off meanwhile, what was started is finished.
    reopen(&mut fx, false);
    let stats = fx.engine.run_sync_cycle().await.expect("the resumed cycle");
    assert_eq!(
        stats.conflicts_detected, 0,
        "nothing is detectable any more"
    );
    let (svn, git) = both_sides(&fx);
    assert_eq!((svn.as_str(), git.as_str()), (CUSTOM.trim_end(), CUSTOM));
    let quiet = fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Applied, "{detail:?}");
}

fn svn_file(fx: &Fixture, path: &str) -> String {
    svn_cat(&fx.trunk_url, path, svn_youngest(&fx.svn_root))
}

fn git_file(fx: &Fixture, path: &str) -> String {
    String::from_utf8(
        tracked_tree_at(&fx.bare, "refs/heads/main")
            .get(path)
            .cloned()
            .unwrap_or_else(|| panic!("{path} is missing on the Git branch")),
    )
    .unwrap()
}

/// The revision and the commit that conflict on `shared.txt` each also change another
/// file. Those other changes cross over untouched; only the decided path is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_other_files_in_the_conflicting_revision_and_commit_still_cross_over() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    std::fs::write(fx.wc.join("from-svn.txt"), "added on SVN\n").unwrap();
    run_ok(
        Command::new("svn")
            .current_dir(&fx.wc)
            .args(["add", "from-svn.txt"]),
        "svn add",
    );
    svn_commit_file(
        &fx.wc,
        "shared.txt",
        SVN_EDIT,
        "SVN edits shared line and adds a file",
    );
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    std::fs::write(fx.developer.join("from-git.txt"), "added on Git\n").unwrap();
    git_cli(&fx.developer, &["add", "--", "shared.txt", "from-git.txt"]);
    git_cli(
        &fx.developer,
        &["commit", "-m", "Git edits shared line and adds a file"],
    );
    git_cli(&fx.developer, &["push", "origin", "main"]);

    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");

    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    assert_eq!(git_file(&fx, "from-svn.txt"), "added on SVN\n");
    assert_eq!(svn_file(&fx, "from-git.txt"), "added on Git");
    let quiet = fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Applied);
}

/// Two files conflict. With one decided the pair stays held and nothing is written; once
/// both are decided, both are applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_nothing_is_written_until_every_held_conflict_has_its_decision() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    // A second SVN-origin file, synced to Git as a baseline.
    svn_update(&fx.wc);
    std::fs::write(fx.wc.join("second.txt"), "one\ntwo\nthree\n").unwrap();
    run_ok(
        Command::new("svn")
            .current_dir(&fx.wc)
            .args(["add", "second.txt"]),
        "svn add",
    );
    svn_commit_file(&fx.wc, "second.txt", "one\ntwo\nthree\n", "Add second file");
    fx.engine
        .run_sync_cycle()
        .await
        .expect("baseline for second.txt");
    git_cli(&fx.developer, &["pull", "--ff-only", "origin", "main"]);

    svn_update(&fx.wc);
    svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared");
    svn_commit_file(
        &fx.wc,
        "second.txt",
        "one\nSVN two\nthree\n",
        "SVN edits second",
    );
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    std::fs::write(fx.developer.join("second.txt"), "one\nGit two\nthree\n").unwrap();
    git_cli(&fx.developer, &["add", "--", "shared.txt", "second.txt"]);
    git_cli(&fx.developer, &["commit", "-m", "Git edits both"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    assert!(fx.engine.run_sync_cycle().await.is_err());
    let rows = fx.engine.db().list_conflicts(Some("detected"), 10).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let shared = rows
        .iter()
        .find(|row| row.file_path == "shared.txt")
        .unwrap();
    let second = rows
        .iter()
        .find(|row| row.file_path == "second.txt")
        .unwrap();
    let held = fx.state();

    assert!(decide(&fx, &shared.id, "accept_svn", None, true));
    assert!(
        fx.engine.run_sync_cycle().await.is_err(),
        "one undecided conflict keeps the pair held"
    );
    assert_eq!(
        fx.state(),
        held,
        "nothing was written for the decided one alone"
    );
    assert_eq!(
        apply_state(&fx, &shared.id).0,
        ConflictApplyState::Requested
    );
    let open = fx.engine.db().list_conflicts(Some("detected"), 10).unwrap();
    assert_eq!(
        open.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec![second.id.as_str()],
        "the decided conflict is not recorded again"
    );

    assert!(decide(&fx, &second.id, "accept_git", None, true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    assert_eq!(svn_file(&fx, "shared.txt"), SVN_EDIT.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), SVN_EDIT);
    assert_eq!(svn_file(&fx, "second.txt"), "one\nGit two\nthree");
    assert_eq!(git_file(&fx, "second.txt"), "one\nGit two\nthree\n");
    fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!(apply_state(&fx, &shared.id).0, ConflictApplyState::Applied);
    assert_eq!(apply_state(&fx, &second.id).0, ConflictApplyState::Applied);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_an_intentionally_empty_manual_edit_empties_the_file_on_both_sides() {
    applies("custom", Some(""), "").await;
}

/// Two SVN revisions and two Git commits all change the path. Every one of them is
/// covered: none carries its own text across after the decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_every_pending_revision_and_commit_on_the_path_gets_the_decided_content() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
    let svn_second = "alpha\nSVN edited shared line twice\nomega\n";
    let svn_tip = svn_commit_file(&fx.wc, "shared.txt", svn_second, "SVN edits it again");
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
    let git_first = head_sha(&fx.developer);
    let git_second = "alpha\nGit edited shared line twice\nomega\n";
    std::fs::write(fx.developer.join("shared.txt"), git_second).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git edits it again"]);
    let git_tip = head_sha(&fx.developer);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    let apply = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(apply.svn_revs, vec![svn_tip - 1, svn_tip]);
    assert_eq!(apply.git_shas, vec![git_first, git_tip]);
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    for _ in 0..2 {
        fx.engine.run_sync_cycle().await.expect("quiet cycle");
    }
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Applied);
}

/// A file with `svn:keywords` reads back differently from what is written, so a decision
/// on it is closed without writing anything and the conflict is held again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_file_with_svn_keywords_is_never_written_by_a_decision() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    run_ok(
        Command::new("svn").current_dir(&fx.wc).args([
            "propset",
            "svn:keywords",
            "Rev",
            "shared.txt",
        ]),
        "svn propset",
    );
    svn_commit_file(
        &fx.wc,
        "shared.txt",
        SVN_EDIT,
        "SVN edits shared line, with keywords",
    );
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    let id = hold(&fx).await;
    let held = fx.state();
    assert!(decide(&fx, &id, "accept_git", None, true));
    let again = hold(&fx).await;
    assert_ne!(again, id);
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Superseded);
    assert!(detail.unwrap().contains("svn:keywords"));
    assert_eq!(
        fx.state(),
        held,
        "neither repository nor any checkpoint moved"
    );
}

/// The file is edited again right after the decision was written. The next cycle can no
/// longer tell from the heads whether the decision arrived, so it says "unverified" and
/// never "failed", and the new edit syncs as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_later_edit_before_verification_is_not_reported_as_a_failed_decision() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    diverge(&fx);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Applying);

    svn_update(&fx.wc);
    let later = "alpha\nedited after the decision\nomega\n";
    svn_commit_file(&fx.wc, "shared.txt", later, "A later SVN edit");
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the later edit syncs");
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Unverified, "{detail:?}");
    assert_eq!(svn_file(&fx, "shared.txt"), later.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), later);
}

/// One of the covered Git commits deletes the file and a later one brings it back. The
/// deleting commit must not delete the file in SVN on its way through: every covered
/// commit carries the decided content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_covered_commit_that_deletes_the_file_still_ends_with_the_decided_content() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    let svn_rev = svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
    git_cli(&fx.developer, &["rm", "-q", "--", "shared.txt"]);
    git_cli(&fx.developer, &["commit", "-m", "Git deletes the file"]);
    let deleting = head_sha(&fx.developer);
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["add", "--", "shared.txt"]);
    git_cli(
        &fx.developer,
        &["commit", "-m", "Git brings it back, edited"],
    );
    let restoring = head_sha(&fx.developer);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    let apply = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(apply.git_shas, vec![deleting, restoring]);
    // The deleting commit became one SVN revision that holds the decided content; the
    // file was never absent from SVN, and the restoring commit had nothing left to add.
    let youngest = fx.state().svn_youngest;
    assert_eq!(youngest, svn_rev + 1);
    assert_eq!(
        svn_cat(&fx.trunk_url, "shared.txt", youngest),
        CUSTOM.trim_end()
    );
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    for _ in 0..2 {
        fx.engine.run_sync_cycle().await.expect("quiet cycle");
    }
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Applied, "{detail:?}");
}

/// The read-back is a real check: when the repositories do not hold what the request says
/// was decided, the request ends `failed` and says so. A failed request holds nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_side_that_does_not_hold_the_decided_content_is_reported_as_failed() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    diverge(&fx);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    // Stand in for a write that did not land as decided: the request now names content
    // neither repository holds.
    let db = fx.engine.db();
    let mut apply = db.conflict_apply(REPO_ID, &id).unwrap().unwrap();
    assert_eq!(apply.state, ConflictApplyState::Applying);
    apply.content = "alpha\nsomething else was decided\nomega\n".into();
    db.save_conflict_apply(&apply).unwrap();
    let before = fx.state();

    fx.engine
        .run_sync_cycle()
        .await
        .expect("a failed request does not hold the pair");
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Failed, "{detail:?}");
    let detail = detail.unwrap();
    assert!(
        detail.contains("SVN and Git do not hold the decided content"),
        "{detail}"
    );
    assert_eq!(
        fx.state(),
        before,
        "the verdict writes to neither repository"
    );
    fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Failed);
}

/// A decision whose conflict changed is closed; the decision made on the new conflict is
/// the one that is applied, and the closed one stays closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_the_decision_on_the_new_conflict_is_applied_and_the_old_one_stays_closed() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    diverge(&fx);
    let first = hold(&fx).await;
    assert!(decide(&fx, &first, "accept_git", None, true));
    svn_update(&fx.wc);
    let later = "alpha\nSVN edited the shared line again\nomega\n";
    svn_commit_file(&fx.wc, "shared.txt", later, "SVN edits shared line again");
    let second = hold(&fx).await;
    assert_ne!(second, first);
    assert_eq!(apply_state(&fx, &first).0, ConflictApplyState::Superseded);

    assert!(decide(&fx, &second, "custom", Some(CUSTOM), true));
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!(apply_state(&fx, &second).0, ConflictApplyState::Applied);
    assert_eq!(apply_state(&fx, &first).0, ConflictApplyState::Superseded);
}

/// Two decisions were recorded on the same unchanged file while the engine was not
/// applying them, the later one on the row the engine recorded in the meantime.
/// Only the later one is written; the earlier one is closed and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_of_two_waiting_decisions_on_one_file_only_the_newer_is_applied() {
    let mut fx = Fixture::new().await;
    diverge(&fx);
    let first = hold(&fx).await;
    assert!(decide(&fx, &first, "accept_svn", None, true));
    // This engine does not apply decisions, so it records the conflict again.
    let second = hold(&fx).await;
    assert_ne!(second, first);
    assert_eq!(apply_state(&fx, &first).0, ConflictApplyState::Requested);
    assert!(decide(&fx, &second, "custom", Some(CUSTOM), true));
    let waiting = fx.state();

    reopen(&mut fx, true);
    fx.engine
        .run_sync_cycle()
        .await
        .expect("the applying cycle");
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
    let (state, detail) = apply_state(&fx, &first);
    assert_eq!(state, ConflictApplyState::Superseded);
    assert_eq!(
        detail.as_deref(),
        Some("A newer decision was recorded for this file.")
    );
    assert_eq!(apply_state(&fx, &second).0, ConflictApplyState::Applying);
    assert!(fx.state().svn_youngest > waiting.svn_youngest);

    fx.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!(apply_state(&fx, &second).0, ConflictApplyState::Applied);
    assert_eq!(apply_state(&fx, &first).0, ConflictApplyState::Superseded);
    assert_eq!(svn_file(&fx, "shared.txt"), CUSTOM.trim_end());
    assert_eq!(git_file(&fx, "shared.txt"), CUSTOM);
}

// ---------------------------------------------------------------------------
// An edit on one side against a delete on the other
// ---------------------------------------------------------------------------

fn svn_has(fx: &Fixture, path: &str) -> bool {
    Command::new("svn")
        .args([
            "info",
            &format!("{}/{path}", fx.trunk_url),
            "--non-interactive",
        ])
        .output()
        .unwrap()
        .status
        .success()
}

fn git_has(fx: &Fixture, path: &str) -> bool {
    tracked_tree_at(&fx.bare, "refs/heads/main").contains_key(path)
}

/// One side edits `shared.txt`, the other deletes it.
fn edit_against_delete(fx: &Fixture, git_deletes: bool) {
    svn_update(&fx.wc);
    // The Git commit also adds a bystander file, which must cross over whatever is decided.
    std::fs::write(fx.developer.join("beside.txt"), "beside\n").unwrap();
    git_cli(&fx.developer, &["add", "beside.txt"]);
    if git_deletes {
        svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
        git_cli(&fx.developer, &["rm", "-q", "--", "shared.txt"]);
        git_cli(&fx.developer, &["commit", "-m", "Git deletes the file"]);
    } else {
        run_ok(
            Command::new("svn").args(["rm", fx.wc.join("shared.txt").to_str().unwrap()]),
            "svn rm",
        );
        run_ok(
            Command::new("svn").args([
                "commit",
                "-m",
                "SVN deletes the file",
                fx.wc.to_str().unwrap(),
                "--non-interactive",
            ]),
            "svn commit",
        );
        std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
        git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
    }
    git_cli(&fx.developer, &["push", "origin", "main"]);
}

/// Decide a held edit-against-delete conflict and prove what both sides end up with:
/// `expected` text, or no file at all when it is `None`.
async fn edit_delete_applies(
    git_deletes: bool,
    resolution: &str,
    content: Option<&str>,
    expected: Option<&str>,
) {
    let case = format!("git_deletes={git_deletes} {resolution}");
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    edit_against_delete(&fx, git_deletes);
    let id = hold(&fx).await;
    let row = fx.engine.db().get_conflict_entry(&id).unwrap();
    assert_eq!(row.conflict_type, "edit_delete", "{case}");
    assert!(decide(&fx, &id, resolution, content, true), "{case}");
    let record = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(record.delete, expected.is_none(), "{case}");
    assert_eq!(
        (record.svn_absent, record.git_absent),
        (!git_deletes, git_deletes),
        "{case}"
    );

    fx.engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{case}: the applying cycle failed: {error:?}"));
    for _ in 0..2 {
        fx.engine
            .run_sync_cycle()
            .await
            .unwrap_or_else(|error| panic!("{case}: a later cycle failed: {error:?}"));
    }
    match expected {
        Some(text) => {
            assert_eq!(svn_file(&fx, "shared.txt"), text.trim_end(), "{case}: SVN");
            assert_eq!(git_file(&fx, "shared.txt"), text, "{case}: Git");
        }
        None => {
            assert!(
                !svn_has(&fx, "shared.txt"),
                "{case}: SVN still has the file"
            );
            assert!(
                !git_has(&fx, "shared.txt"),
                "{case}: Git still has the file"
            );
        }
    }
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Applied, "{case}: {detail:?}");
    assert_eq!(
        fx.engine
            .db()
            .count_conflicts_blocking_apply_for_repo(REPO_ID)
            .unwrap(),
        0,
        "{case}"
    );
    // The other file in the Git commit crossed over and is on both sides.
    assert_eq!(svn_file(&fx, "beside.txt"), "beside", "{case}");
    assert_eq!(git_file(&fx, "beside.txt"), "beside\n", "{case}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_accepting_the_side_that_deleted_the_file_deletes_it_on_both_sides() {
    edit_delete_applies(true, "accept_git", None, None).await;
    edit_delete_applies(false, "accept_svn", None, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_accepting_the_side_that_edited_the_file_restores_it_on_the_other() {
    edit_delete_applies(true, "accept_svn", None, Some(SVN_EDIT)).await;
    edit_delete_applies(false, "accept_git", None, Some(GIT_EDIT)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_manual_edit_decides_an_edit_against_a_delete() {
    edit_delete_applies(true, "custom", Some(CUSTOM), Some(CUSTOM)).await;
    edit_delete_applies(false, "custom", Some(CUSTOM), Some(CUSTOM)).await;
}

fn svn_rm(fx: &Fixture, path: &str, message: &str) {
    run_ok(
        Command::new("svn").args(["rm", fx.wc.join(path).to_str().unwrap()]),
        "svn rm",
    );
    run_ok(
        Command::new("svn").args([
            "commit",
            "-m",
            message,
            fx.wc.to_str().unwrap(),
            "--non-interactive",
        ]),
        "svn commit",
    );
}

/// A decision to delete, stopped after the Git half and before the SVN half, is still a
/// decision to delete after a restart. Where Git deleted the file, SVN's copy is removed;
/// where SVN deleted it, Git's edit is not written back into SVN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_delete_decision_interrupted_before_the_svn_half_is_finished_after_restart() {
    use sha2::{Digest, Sha256};
    for git_deletes in [true, false] {
        let case = format!("git_deletes={git_deletes}");
        let mut fx = Fixture::new().await;
        reopen(&mut fx, true);
        edit_against_delete(&fx, git_deletes);
        let git_sha = head_sha(&fx.developer);
        let id = hold(&fx).await;
        let deleting_side = if git_deletes {
            "accept_git"
        } else {
            "accept_svn"
        };
        assert!(decide(&fx, &id, deleting_side, None, true), "{case}");

        let pause = format!(
            "REPOSYNC_TEST_BEFORE_GIT_TO_SVN_CHECKOUT_{git_sha}_{}",
            hex::encode(Sha256::digest(fx.bridge.to_string_lossy().as_bytes()))
        );
        std::env::set_var(&pause, fx.tmp.path().join("no-such-directory"));
        let interrupted = fx.engine.run_sync_cycle().await;
        std::env::remove_var(&pause);
        assert!(interrupted.is_err(), "{case}: {interrupted:?}");
        // The Git half is done; SVN is as it was before its half.
        assert!(!git_has(&fx, "shared.txt"), "{case}");
        assert_eq!(svn_has(&fx, "shared.txt"), git_deletes, "{case}");
        assert!(!svn_has(&fx, "beside.txt"), "{case}");
        assert_eq!(
            apply_state(&fx, &id).0,
            ConflictApplyState::Applying,
            "{case}"
        );

        reopen(&mut fx, false);
        fx.engine
            .run_sync_cycle()
            .await
            .unwrap_or_else(|error| panic!("{case}: the resumed cycle failed: {error:?}"));
        assert!(!svn_has(&fx, "shared.txt"), "{case}: SVN has the file");
        assert!(!git_has(&fx, "shared.txt"), "{case}");
        assert_eq!(svn_file(&fx, "beside.txt"), "beside", "{case}");
        for _ in 0..2 {
            fx.engine
                .run_sync_cycle()
                .await
                .unwrap_or_else(|error| panic!("{case}: a later cycle failed: {error:?}"));
        }
        let (state, detail) = apply_state(&fx, &id);
        assert_eq!(state, ConflictApplyState::Applied, "{case}: {detail:?}");
        assert!(
            !svn_has(&fx, "shared.txt") && !git_has(&fx, "shared.txt"),
            "{case}"
        );
    }
}

/// The editing side changed the file in two pending changes. A decision to delete covers
/// both of them, and neither brings the file back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_delete_decision_covers_every_pending_edit_of_the_file() {
    for git_deletes in [true, false] {
        let case = format!("git_deletes={git_deletes}");
        let mut fx = Fixture::new().await;
        reopen(&mut fx, true);
        svn_update(&fx.wc);
        if git_deletes {
            svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
            svn_commit_file(
                &fx.wc,
                "shared.txt",
                "alpha\nSVN edited it twice\nomega\n",
                "SVN edits it again",
            );
            git_cli(&fx.developer, &["rm", "-q", "--", "shared.txt"]);
            git_cli(&fx.developer, &["commit", "-m", "Git deletes the file"]);
        } else {
            svn_rm(&fx, "shared.txt", "SVN deletes the file");
            std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
            git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
            std::fs::write(
                fx.developer.join("shared.txt"),
                "alpha\nGit edited it twice\nomega\n",
            )
            .unwrap();
            git_cli(&fx.developer, &["commit", "-am", "Git edits it again"]);
        }
        git_cli(&fx.developer, &["push", "origin", "main"]);

        let id = hold(&fx).await;
        let deleting_side = if git_deletes {
            "accept_git"
        } else {
            "accept_svn"
        };
        assert!(decide(&fx, &id, deleting_side, None, true), "{case}");
        fx.engine
            .run_sync_cycle()
            .await
            .unwrap_or_else(|error| panic!("{case}: the applying cycle failed: {error:?}"));
        let apply = fx
            .engine
            .db()
            .conflict_apply(REPO_ID, &id)
            .unwrap()
            .unwrap();
        assert!(apply.delete, "{case}");
        assert_eq!(
            (apply.svn_revs.len(), apply.git_shas.len()),
            if git_deletes { (2, 1) } else { (1, 2) },
            "{case}: {apply:?}"
        );
        for _ in 0..2 {
            fx.engine
                .run_sync_cycle()
                .await
                .unwrap_or_else(|error| panic!("{case}: a later cycle failed: {error:?}"));
        }
        assert!(!svn_has(&fx, "shared.txt"), "{case}: SVN has the file");
        assert!(!git_has(&fx, "shared.txt"), "{case}: Git has the file");
        let (state, detail) = apply_state(&fx, &id);
        assert_eq!(state, ConflictApplyState::Applied, "{case}: {detail:?}");
    }
}

/// Git renames the file while SVN edits it. That is held as an edit against a delete of
/// the old path. Either decision settles the old path on both sides, and the new path
/// crosses over as an ordinary added file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_rename_away_from_an_edited_file_is_decided_as_an_edit_against_a_delete() {
    for (resolution, kept) in [("accept_git", None), ("accept_svn", Some(SVN_EDIT))] {
        let mut fx = Fixture::new().await;
        reopen(&mut fx, true);
        let original = git_file(&fx, "shared.txt");
        svn_update(&fx.wc);
        svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
        git_cli(&fx.developer, &["mv", "shared.txt", "moved.txt"]);
        git_cli(&fx.developer, &["commit", "-m", "Git renames the file"]);
        git_cli(&fx.developer, &["push", "origin", "main"]);

        let id = hold(&fx).await;
        let row = fx.engine.db().get_conflict_entry(&id).unwrap();
        assert_eq!(row.conflict_type, "edit_delete", "{resolution}");
        assert!(decide(&fx, &id, resolution, None, true), "{resolution}");
        let request = fx
            .engine
            .db()
            .conflict_apply(REPO_ID, &id)
            .unwrap()
            .unwrap();
        assert!(request.git_absent && !request.svn_absent, "{resolution}");
        for _ in 0..3 {
            fx.engine
                .run_sync_cycle()
                .await
                .unwrap_or_else(|error| panic!("{resolution}: a cycle failed: {error:?}"));
        }
        match kept {
            Some(text) => {
                assert_eq!(svn_file(&fx, "shared.txt"), text.trim_end(), "{resolution}");
                assert_eq!(git_file(&fx, "shared.txt"), text, "{resolution}");
            }
            None => {
                assert!(!svn_has(&fx, "shared.txt"), "{resolution}");
                assert!(!git_has(&fx, "shared.txt"), "{resolution}");
            }
        }
        // The renamed file holds what Git renamed: the content from before SVN's edit.
        assert_eq!(git_file(&fx, "moved.txt"), original, "{resolution}");
        assert_eq!(
            svn_file(&fx, "moved.txt"),
            original.trim_end(),
            "{resolution}"
        );
        let (state, detail) = apply_state(&fx, &id);
        assert_eq!(
            state,
            ConflictApplyState::Applied,
            "{resolution}: {detail:?}"
        );
    }
}

/// SVN edits the file and deletes it in a second pending revision while Git edits it. The
/// path is then held as two kinds of conflict, which one decision cannot cover: the
/// request is closed with that reason, nothing is written, and the conflict stays held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_an_edit_then_a_delete_on_one_side_is_closed_with_its_own_reason() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN edits shared line");
    svn_rm(&fx, "shared.txt", "SVN deletes the file");
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fx.svn_root);
    let git_before = git_output(&fx.bare, &["rev-parse", "refs/heads/main"]);

    let id = hold(&fx).await;
    let row = fx.engine.db().get_conflict_entry(&id).unwrap();
    assert_eq!(row.conflict_type, "edit_delete");
    assert!(decide(&fx, &id, "accept_git", None, true));
    match fx.engine.run_sync_cycle().await {
        Err(SyncError::UnresolvableConflict { file_path, .. }) => {
            assert_eq!(file_path, "shared.txt")
        }
        other => panic!("expected the conflict to be held again, got {other:?}"),
    }
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Superseded, "{detail:?}");
    let detail = detail.unwrap_or_default();
    assert!(detail.contains("in separate changes"), "{detail}");
    assert!(detail.contains("nothing was written"), "{detail}");
    assert_eq!(svn_youngest(&fx.svn_root), svn_before);
    assert_eq!(
        String::from_utf8(tracked_tree_at(&fx.bare, "refs/heads/main")["shared.txt"].clone())
            .unwrap(),
        GIT_EDIT
    );
    assert_eq!(
        git_output(&fx.bare, &["rev-parse", "refs/heads/main"]),
        git_before,
        "the Git branch moved"
    );
}

/// Both sides replace the file with `svn` and `git`, for which no text is stored. With
/// applying on, the decision is still only a record: no request exists, nothing is written,
/// and the conflict is held again.
async fn stays_a_record(svn: &str, git: &[u8]) {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    svn_commit_file(&fx.wc, "shared.txt", svn, "SVN replaces the file");
    std::fs::write(fx.developer.join("shared.txt"), git).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git replaces the file"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    let id = hold(&fx).await;
    let row = fx.engine.db().get_conflict_entry(&id).unwrap();
    assert!(
        row.svn_content.is_none() || row.git_content.is_none(),
        "a side without stored text is what makes this a record only"
    );
    let svn_before = svn_youngest(&fx.svn_root);
    let git_before = git_output(&fx.bare, &["rev-parse", "refs/heads/main"]);
    assert!(
        !decide(&fx, &id, "accept_git", None, true),
        "the decision must not be handed to the engine"
    );
    assert!(fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .is_none());
    let again = hold(&fx).await;
    assert_ne!(again, id, "the conflict is recorded again as a new row");
    assert_eq!(svn_youngest(&fx.svn_root), svn_before);
    assert_eq!(
        git_output(&fx.bare, &["rev-parse", "refs/heads/main"]),
        git_before,
        "the Git branch moved"
    );
    assert_eq!(
        tracked_tree_at(&fx.bare, "refs/heads/main")["shared.txt"],
        git
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_decision_on_a_binary_file_stays_a_record() {
    stays_a_record("\0SVN binary\0\n", b"\0Git binary\0\n").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_decision_on_a_file_that_is_binary_on_one_side_stays_a_record() {
    stays_a_record(SVN_EDIT, b"\0Git binary\0\n").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_decision_on_a_file_over_the_stored_text_limit_stays_a_record() {
    let big = "line of text\n".repeat(90_000);
    assert!(big.len() > reposync_core::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES);
    stays_a_record(SVN_EDIT, big.as_bytes()).await;
}

/// SVN deletes the file and adds it again in a second pending revision while Git edits it.
/// One decision cannot cover a delete and an edit of the same path: the request is closed,
/// nothing is written, and the conflict stays held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_delete_then_a_re_add_on_one_side_is_closed_and_nothing_is_written() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    svn_update(&fx.wc);
    svn_rm(&fx, "shared.txt", "SVN deletes the file");
    svn_commit_file(&fx.wc, "shared.txt", SVN_EDIT, "SVN adds the file again");
    std::fs::write(fx.developer.join("shared.txt"), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "Git edits shared line"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fx.svn_root);
    let git_before = git_output(&fx.bare, &["rev-parse", "refs/heads/main"]);

    let id = hold(&fx).await;
    // The stored row shows the latest texts, so the page offers the decision.
    let row = fx.engine.db().get_conflict_entry(&id).unwrap();
    assert_eq!(row.conflict_type, "content");
    assert!(decide(&fx, &id, "accept_git", None, true));
    match fx.engine.run_sync_cycle().await {
        Err(SyncError::UnresolvableConflict { file_path, .. }) => {
            assert_eq!(file_path, "shared.txt")
        }
        other => panic!("expected the conflict to be held again, got {other:?}"),
    }
    let (state, detail) = apply_state(&fx, &id);
    assert_eq!(state, ConflictApplyState::Superseded, "{detail:?}");
    let detail = detail.unwrap_or_default();
    assert!(detail.contains("deleted it and added it again"), "{detail}");
    assert!(detail.contains("nothing was written"), "{detail}");
    assert_eq!(
        svn_cat(&fx.trunk_url, "shared.txt", svn_before),
        SVN_EDIT.trim_end()
    );
    assert_eq!(svn_youngest(&fx.svn_root), svn_before);
    assert_eq!(
        git_output(&fx.bare, &["rev-parse", "refs/heads/main"]),
        git_before,
        "the Git branch moved"
    );
}

/// The apply verdict is separate from the conflict row. A settled request must
/// not republish an operation, even when verification reported a mismatch.
async fn settle_once(fx: &mut Fixture, id: &str, expected: ConflictApplyState) {
    let written = fx.state();
    assert_eq!(apply_state(fx, id).0, ConflictApplyState::Applying);
    assert!(written.git_push_active.is_none() && written.svn_commit_active.is_none());
    reopen(fx, true);
    for _ in 0..2 {
        let quiet = fx.engine.run_sync_cycle().await.expect("settle or retry");
        assert_eq!(
            (
                quiet.conflicts_detected,
                quiet.svn_to_git_count,
                quiet.git_to_svn_count
            ),
            (0, 0, 0)
        );
        let (state, detail) = apply_state(fx, id);
        assert_eq!(state, expected, "{detail:?}");
        assert_eq!(
            fx.engine
                .db()
                .count_conflicts_blocking_apply_for_repo(REPO_ID)
                .unwrap(),
            0
        );
        assert_eq!(
            fx.state(),
            written,
            "verification or retry changed pair state"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_proven_svn_absence_allows_exact_restoration() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    edit_against_delete(&fx, false);
    let deleted = svn_youngest(&fx.svn_root);
    let history = svn_history(&fx.svn_root);
    let git = head_sha(&fx.developer);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    let request = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(request.state, ConflictApplyState::Requested);
    assert!(request.svn_absent && !request.git_absent);
    assert_eq!(request.svn_rev, Some(deleted));
    assert_eq!(request.git_sha.as_ref(), Some(&git));
    assert!(!svn_listing(&fx.svn_root).contains(&"trunk/shared.txt".into()));
    assert_eq!(svn_history(&fx.svn_root), history);
    assert_eq!(git_output(&fx.bare, &["rev-parse", "refs/heads/main"]), git);
    assert_eq!(
        tracked_tree_at(&fx.bare, &git)["shared.txt"],
        GIT_EDIT.as_bytes()
    );

    reopen(&mut fx, true);
    fx.engine
        .run_sync_cycle()
        .await
        .expect("restore on both sides");
    let after = fx.state();
    assert_eq!(after.svn_youngest, deleted + 1);
    assert!(after.svn_history.starts_with(&history));
    assert_eq!(after.svn_shared, CUSTOM.trim_end());
    assert_eq!(after.remote_files["shared.txt"], CUSTOM.as_bytes());
    assert_eq!(after.remote_commits[1], git);
    assert_eq!(svn_file(&fx, "beside.txt"), "beside");
    settle_once(&mut fx, &id, ConflictApplyState::Applied).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_held_pair_resumes_with_later_work_once() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let (rev, sha) = diverge(&fx);
    let id = hold(&fx).await;
    let first = fx.engine.db().get_conflict_entry(&id).unwrap();
    let later = svn_commit_file(&fx.wc, "later.txt", "after the hold\n", "pending work");
    let before = fx.state();
    reopen(&mut fx, true);
    assert_blocked_cycle(&fx, &first, &before, &sha).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Requested);
    assert_eq!(fx.state(), before);

    let stats = fx.engine.run_sync_cycle().await.expect("resume");
    assert_eq!(
        (
            stats.conflicts_detected,
            stats.svn_to_git_count,
            stats.git_to_svn_count
        ),
        (1, 2, 1)
    );
    let after = fx.state();
    assert_eq!(after.svn_youngest, later + 1);
    assert!(after.svn_history.starts_with(&before.svn_history));
    assert_eq!(
        svn_cat(&fx.trunk_url, "shared.txt", rev),
        SVN_EDIT.trim_end()
    );
    assert_eq!(after.svn_shared, CUSTOM.trim_end());
    assert_eq!(after.remote_files["shared.txt"], CUSTOM.as_bytes());
    assert_eq!(after.remote_files["later.txt"], b"after the hold\n");
    assert_eq!(after.remote_commits[2..], before.remote_commits);
    assert!(!tracked_tree_at(&fx.bare, &after.remote_commits[1]).contains_key("later.txt"));
    assert_eq!(
        after
            .mappings
            .iter()
            .filter(|(d, r, g)| d == "svn_to_git"
                && *r == Some(later)
                && g.as_ref() == Some(&after.remote_sha))
            .count(),
        1
    );
    settle_once(&mut fx, &id, ConflictApplyState::Applied).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_property_read_error_leaves_the_request_retryable() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let (rev, sha) = diverge(&fx);
    let id = hold(&fx).await;
    assert!(decide(&fx, &id, "custom", Some(CUSTOM), true));
    let request = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(request.state, ConflictApplyState::Requested);
    let before = fx.state();
    let error = fx
        .engine
        .cycle_with_conflict_property_error("shared.txt")
        .await
        .unwrap_err();
    match error {
        SyncError::SvnError(reposync_core::errors::SvnError::CommandFailed { stderr, .. }) => {
            assert!(stderr.contains("E160006"), "{stderr}")
        }
        other => panic!("expected SVN proplist failure: {other:?}"),
    }
    assert_eq!(fx.state(), before);
    reopen(&mut fx, true);
    assert_eq!(
        fx.engine.db().conflict_apply(REPO_ID, &id).unwrap(),
        Some(request)
    );
    fx.engine.run_sync_cycle().await.expect("read succeeds");
    let after = fx.state();
    assert_eq!(after.svn_youngest, rev + 1);
    assert!(after.svn_history.starts_with(&before.svn_history));
    assert_eq!(after.remote_commits[1], sha);
    assert_eq!(after.svn_shared, CUSTOM.trim_end());
    assert_eq!(after.remote_files["shared.txt"], CUSTOM.as_bytes());
    settle_once(&mut fx, &id, ConflictApplyState::Applied).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_a_missed_git_write_fails_readback_without_republication() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let (rev, sha) = diverge(&fx);
    let id = hold(&fx).await;
    // Only Git needs a write. Omit it at the checkout, never edit the receipt.
    assert!(decide(&fx, &id, "accept_svn", None, true));
    assert_eq!(apply_state(&fx, &id).0, ConflictApplyState::Requested);
    let before = fx.state();
    fx.engine
        .cycle_with_missed_conflict_write("shared.txt")
        .await
        .expect("cycle finishes before verification");
    let after = fx.state();
    assert_eq!(after.svn_youngest, rev);
    assert_eq!(after.svn_history, before.svn_history);
    assert_eq!(after.svn_listing, before.svn_listing);
    assert_eq!(after.svn_shared, SVN_EDIT.trim_end());
    assert_eq!(after.remote_sha, sha);
    assert_eq!(after.remote_tree, before.remote_tree);
    assert_eq!(after.remote_files["shared.txt"], GIT_EDIT.as_bytes());
    settle_once(&mut fx, &id, ConflictApplyState::Failed).await;
    let failed = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &id)
        .unwrap()
        .unwrap();
    assert_eq!(failed.content, SVN_EDIT);
    assert_eq!(failed.svn_revs, [rev]);
    assert_eq!(failed.git_shas, [sha]);
    assert!(failed
        .detail
        .unwrap()
        .contains("Git does not hold the decided content"));
}

/// Missing *text* is not proof of deletion. A directory copy can put the child
/// back without a new child-add row. A subsequent copy from it names it in the
/// log as a source, pinning the conflict to a revision where it really exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs73_present_svn_child_refuses_a_delete_decision() {
    let mut fx = Fixture::new().await;
    reopen(&mut fx, true);
    let path = "folder/item";
    let opaque = "opaque\0bytes";
    let svn = |args: &[&str]| {
        run_ok(
            Command::new("svn").args(args).current_dir(&fx.wc),
            "svn fixture",
        )
    };
    svn(&["mkdir", "folder", "template"]);
    std::fs::write(fx.wc.join("template/item"), opaque).unwrap();
    svn(&["add", "template/item"]);
    svn_commit_file(&fx.wc, path, BASE, "seed both folders");
    fx.engine.run_sync_cycle().await.expect("import folder");
    git_cli(&fx.developer, &["pull", "--ff-only", "origin", "main"]);
    std::fs::write(fx.developer.join(path), GIT_EDIT).unwrap();
    git_cli(&fx.developer, &["commit", "-am", "edit child"]);
    git_cli(&fx.developer, &["push", "origin", "main"]);

    svn_rm(&fx, path, "remove child");
    svn_update(&fx.wc);
    svn(&["rm", "folder"]);
    svn(&["copy", "template", "folder"]);
    svn(&["commit", "-m", "replace parent with a copy"]);
    svn(&["copy", path, "duplicate"]);
    svn(&["commit", "-m", "copy from the restored child"]);
    let conflict_rev = svn_youngest(&fx.svn_root);
    // Deleting the parent alone leaves no child at HEAD. Checking HEAD
    // instead of the child's conflict revision would authorize a deletion.
    svn_update(&fx.wc);
    svn_rm(&fx, "folder", "delete parent only");
    let before = fx.state();
    assert_eq!(before.svn_youngest, conflict_rev + 1);
    assert!(!before.svn_listing.contains(&format!("trunk/{path}")));
    assert_eq!(svn_cat(&fx.trunk_url, path, conflict_rev), opaque);
    assert_eq!(before.remote_files[path], GIT_EDIT.as_bytes());

    let expect_hold = |result| match result {
        Err(SyncError::UnresolvableConflict { file_path, .. }) => assert_eq!(file_path, path),
        other => panic!("expected a held child, got {other:?}"),
    };
    expect_hold(fx.engine.run_sync_cycle().await);
    let rows = fx.engine.db().list_conflicts(Some("detected"), 10).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.conflict_type, "edit_delete");
    assert!(row.svn_content.is_none());
    assert!(decide(&fx, &row.id, "accept_svn", None, true));
    let request = fx
        .engine
        .db()
        .conflict_apply(REPO_ID, &row.id)
        .unwrap()
        .unwrap();
    assert_eq!(request.state, ConflictApplyState::Requested);
    assert!(request.svn_absent && request.delete);
    assert!(request.matches(
        path,
        Some(conflict_rev),
        Some(&before.remote_sha),
        None,
        Some(GIT_EDIT)
    ));
    reopen(&mut fx, true);
    expect_hold(fx.engine.run_sync_cycle().await);
    assert_eq!(apply_state(&fx, &row.id).0, ConflictApplyState::Superseded);
    assert_eq!(
        fx.engine
            .db()
            .count_conflicts_blocking_apply_for_repo(REPO_ID)
            .unwrap(),
        1
    );
    assert_eq!(fx.state(), before, "nothing written or acknowledged");
}
