//! Legacy rows bypassing validation must not reach VCS preparation.
use super::allowed_paths_tests::{capture, spawned};
use super::Scheduler;
use reposync_core::models::Repository;
use std::sync::atomic::Ordering;

pub(super) async fn check_refusal_then_repair(scheduler: &Scheduler, good: &Repository) {
    let mut bad = good.clone();
    bad.git_branch = "".into();
    bad.svn_url = "file:///fixture?marker=private".into();
    bad.svn_branch = "bad//path".into();
    bad.allowed_paths = Some("private".into());
    bad.blocked_patterns = Some("[1]".into());
    for (i, setting) in [
        "git_branch",
        "svn_url",
        "svn_branch",
        "allowed_paths",
        "blocked_patterns",
    ]
    .iter()
    .enumerate()
    {
        let problem = bad.sync_configuration_problem().unwrap();
        assert!(problem.contains(setting));
        scheduler.db.update_repository(&bad).unwrap();
        let (out, _guard) = capture();
        for _ in 0..3 {
            scheduler.maybe_run_repo_cycles().await;
            assert_eq!(spawned(scheduler).await.unwrap(), 0);
            assert_eq!(scheduler.pair_vcs_preparations.load(Ordering::Relaxed), 0);
        }
        let log = out.lock().unwrap().clone();
        assert!(
            !log.contains("resolved credentials via chain"),
            "must stop before Git/SVN prep"
        );
        assert!(!log.contains("private"));
        let rows = scheduler
            .db
            .list_audit_log_by_action("sync_refused", 20)
            .unwrap();
        assert_eq!(rows.len(), i + 1);
        let row = &rows[0];
        assert_eq!(row.repo_id.as_deref(), Some(good.id.as_str()));
        assert_eq!(row.author.as_deref(), Some("scheduler"));
        assert!(!row.success);
        assert_eq!(row.details.as_deref(), Some(problem.as_str()));
        assert!(!problem.contains("private"));
        assert!(!problem.contains("://"));
        match *setting {
            "git_branch" => bad.git_branch = good.git_branch.clone(),
            "svn_url" => bad.svn_url = good.svn_url.clone(),
            "svn_branch" => bad.svn_branch = good.svn_branch.clone(),
            "allowed_paths" => bad.allowed_paths = None,
            _ => bad.blocked_patterns = None,
        }
    }
    scheduler.db.update_repository(good).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_distinct_problems_then_sync_after_repair() {
    super::cancellation_tests::check_literal_branch_sync("pair-268", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correction_rearms_identical_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    let id = "pair-268-rearm";
    let (scheduler, git) =
        super::cancellation_tests::scheduler_fixture(&tmp, id, "2000-01-01T00:00:00Z");
    let good = scheduler.db.get_repository(id).unwrap().unwrap();
    let mut bad = good.clone();
    bad.git_branch.clear();
    // An existing writer keeps the corrected row out of Git/SVN even after
    // the settings gate admits it. No clock changes or sleeps.
    let _busy = reposync_core::busy::try_acquire(id).unwrap();
    for pair in [&bad, &bad, &good, &bad] {
        scheduler.db.update_repository(pair).unwrap();
        scheduler.maybe_run_repo_cycles().await;
        assert_eq!(spawned(&scheduler).await.unwrap(), 0);
        assert!(!git.exists());
    }
    let rows = scheduler
        .db
        .list_audit_log_by_action("sync_refused", 20)
        .unwrap();
    let problem = bad.sync_configuration_problem();
    assert_eq!(rows.iter().filter(|e| e.details == problem).count(), 2);
    assert_eq!(rows.len(), 3, "plus the single writer-busy refusal");
}
