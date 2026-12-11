//! A legacy/team-install site with a trunk pair and five branch pairs on one
//! SVN repository is verified and upgraded together, and the current engine
//! then syncs every pair in both directions.

#[path = "legacy_site_upgrade/fixture.rs"]
mod fixture;
#[path = "legacy_site_upgrade/real_site.rs"]
mod real_site;

use std::path::Path;
use std::sync::Arc;

use fixture::{run, Site};
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::legacy_site_enrollment::{
    prepare_site_cutover, read_offline_site_inputs, LegacySitePins, SiteTransport,
};
use reposync_core::db::Database;
use reposync_core::errors::DatabaseError;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::legacy_site_recovery::{SitePairOutcome, SiteRefusal, VerifiedSite};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;

fn app_config(svn_url: &str, data_dir: &Path) -> AppConfig {
    let mut config: AppConfig = toml::from_str(&format!(
        "[daemon]\npoll_interval_secs = 5\nlog_level = \"debug\"\ndata_dir = \"{}\"\n\n[svn]\nurl = \"{}\"\nusername = \"\"\npassword_env = \"REPOSYNC_TEST_SVN_PW\"\n\n[github]\nrepo = \"fixture/project\"\ntoken_env = \"REPOSYNC_TEST_GH_TOKEN\"\n",
        data_dir.display(),
        svn_url
    ))
    .unwrap();
    config.svn.password = Some(String::new());
    config.github.token = Some(String::new());
    config.sync.auto_merge = false;
    config
}

/// Build one pair's engine the way the daemon scheduler does, on the bridge
/// clone the installed release left in the data directory.
fn engine(site: &Site, id: &str) -> SyncEngine {
    let db = Database::new(site.db_path()).unwrap();
    let repo = db.get_repository(id).unwrap().unwrap();
    let svn_url =
        reposync_core::svn::operand::configured_branch_url(&repo.svn_url, &repo.svn_branch)
            .unwrap();
    let git = GitClient::new(site.data.join("repos").join(id).join("git-repo")).unwrap();
    git.ensure_head_on_branch(&repo.git_branch).ok();
    let config = app_config(&repo.svn_url, &site.data).for_pair(&repo);
    let mapper = IdentityMapper::new(&IdentityConfig {
        email_domain: Some("example.com".into()),
        ..Default::default()
    })
    .unwrap();
    let mut engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(svn_url, "", ""),
        git,
        Arc::new(mapper),
    );
    engine.set_repo_id(id.to_owned());
    engine
}

/// `recover-svn-lineage site-preview`.
async fn preview(site: &Site) -> anyhow::Result<VerifiedSite> {
    let (pins, transport) = read_offline_site_inputs(&site.db_path(), None)?;
    transport.verify(&pins, &site.mirror, None).await
}

/// `recover-svn-lineage site-apply` with the token a preview printed.
async fn apply(site: &Site, floor: i64, digest: &str) -> Result<usize, DatabaseError> {
    let (data, mirror, digest) = (site.data.clone(), site.mirror.clone(), digest.to_owned());
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        // The data directory lock is an flock. A `git` or `svn` child that
        // another test thread is starting holds a copy of a descriptor this
        // process has just closed until it executes, so the lock can look
        // taken for a moment. One process never does this outside the tests.
        let mut attempts = 0;
        loop {
            let verify = |pins: &LegacySitePins, transport: &SiteTransport| {
                runtime
                    .block_on(transport.verify(pins, &mirror, Some(floor)))
                    .map_err(|e| DatabaseError::Other(e.to_string()))
            };
            match prepare_site_cutover(&data, &digest, None, verify) {
                Err(DatabaseError::DataDirInUse(_)) if attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result,
            }
        }
    })
    .await
    .unwrap()
}

/// The review token of a site whose every pair verified.
fn reviewed(site: &Site, verified: &VerifiedSite) -> String {
    let refused: Vec<_> = site
        .pairs
        .iter()
        .filter_map(|pair| {
            let reason = refusal(site, verified, &pair.git_branch)?;
            let report = verified.reports().iter().find(|r| r.repo_id == pair.id);
            Some((&pair.git_branch, reason, report.map(|r| &r.refused_paths)))
        })
        .collect();
    assert!(refused.is_empty(), "{refused:?}");
    verified.review_sha256().unwrap().to_owned()
}

fn refusal(site: &Site, verified: &VerifiedSite, pair: &str) -> Option<SiteRefusal> {
    let id = &site.pair(pair).id;
    let report = verified
        .reports()
        .iter()
        .find(|r| &r.repo_id == id)
        .unwrap();
    match &report.outcome {
        SitePairOutcome::Refused(reason) => Some(*reason),
        _ => None,
    }
}

/// The paths a refused pair's report names.
fn refused_paths(site: &Site, verified: &VerifiedSite, pair: &str) -> Vec<String> {
    let id = &site.pair(pair).id;
    let report = verified
        .reports()
        .iter()
        .find(|r| &r.repo_id == id)
        .unwrap();
    assert_eq!(
        report.refused_paths.total,
        report.refused_paths.sample.len()
    );
    report.refused_paths.sample.clone()
}

/// The original installed catalog, byte for byte, with no claim left behind.
fn untouched(site: &Site, before: &[u8]) {
    assert_eq!(std::fs::read(site.db_path()).unwrap(), before);
    let conn = site.conn();
    let (version, canonical): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT user_version FROM pragma_user_version),
                (SELECT count(*) FROM sqlite_schema WHERE name LIKE 'canonical_%')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((version, canonical), (14, 0));
}

fn cycle_counts(
    result: Result<reposync_core::sync_engine::SyncStats, impl std::fmt::Debug>,
) -> (usize, usize) {
    let stats = result.unwrap();
    (stats.svn_to_git_count, stats.git_to_svn_count)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_pair_site_is_verified_upgraded_together_and_every_pair_syncs_both_ways() {
    let site = Site::six_pairs();
    // Company work that arrived after the old bridge stopped waits for the
    // resumed sync. It does not invalidate the review.
    site.svn_commit("feature-x", "after-stop.txt", "company after stop\n");
    let before = std::fs::read(site.db_path()).unwrap();

    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    let digest = reviewed(&site, &verified);
    assert_eq!(verified.reports().len(), 6);
    let proof = |name: &str| {
        let id = &site.pair(name).id;
        match &verified
            .reports()
            .iter()
            .find(|r| &r.repo_id == id)
            .unwrap()
            .outcome
        {
            SitePairOutcome::Verified(proof) => proof.clone(),
            other => panic!("{name}: {other:?}"),
        }
    };
    let main = proof("main");
    assert_eq!(main.lineage.copy_from_path, None);
    assert_eq!(main.lineage_parent, None);
    // Copies of trunk at three different revisions, and one copy of a branch.
    let mut trunk_copies = Vec::new();
    for name in ["release-1", "release-2", "feature-x", "feature-y"] {
        let branch = proof(name);
        assert_eq!(branch.lineage.copy_from_path.as_deref(), Some("/trunk"));
        assert_eq!(
            branch.lineage_parent.as_deref(),
            Some(site.pair("main").id.as_str())
        );
        assert!(branch.fork_git_sha.is_some());
        trunk_copies.push(branch.lineage.copy_from_rev.unwrap());
    }
    trunk_copies.dedup();
    assert_eq!(trunk_copies.len(), 4, "{trunk_copies:?}");
    let hotfix = proof("hotfix-1");
    assert_eq!(
        hotfix.lineage.copy_from_path.as_deref(),
        Some("/branches/release-1")
    );
    assert_eq!(
        hotfix.lineage_parent.as_deref(),
        Some(site.pair("release-1").id.as_str())
    );
    assert_eq!(proof("feature-x").pending_svn_revisions, 1);
    // Every commit of every pair is the old bridge's own or one it carried.
    for pair in &site.pairs {
        let proof = proof(&pair.git_branch);
        assert_eq!(proof.git_commits.content_only, 0, "{}", pair.git_branch);
        assert_eq!(proof.marker_proved, 0, "{}", pair.git_branch);
        assert_eq!(proof.git_tip, site.git_tip(&pair.git_branch));
        assert!(proof.enrolled_svn_rev >= proof.frontier_svn_rev);
    }
    // Trunk: the imported revisions, the synced ones, and two team commits.
    assert_eq!(
        (main.git_commits.emitted, main.git_commits.applied),
        (10, 2)
    );
    for name in ["main", "release-1", "release-2", "hotfix-1", "feature-y"] {
        assert_eq!(proof(name).pending_svn_revisions, 0, "{name}");
    }

    // Company work may also arrive between review and apply.
    site.svn_commit(
        "release-2",
        "between.txt",
        "company between review and apply\n",
    );

    // A wrong token changes nothing.
    let error = apply(&site, verified.reviewed_svn_floor(), &"0".repeat(64))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source_changed_during_review"),
        "{error}"
    );
    untouched(&site, &before);

    let enrolled = apply(&site, verified.reviewed_svn_floor(), &digest)
        .await
        .unwrap();
    assert_eq!(enrolled, 6);
    {
        let conn = site.conn();
        let (lineages, copies, receipts, baselines, paused): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM canonical_lineage),
                    (SELECT count(*) FROM canonical_lineage WHERE copy_from_path IS NOT NULL),
                    (SELECT count(*) FROM audit_log WHERE action='historical_site_lineage_enrolled'),
                    (SELECT count(*) FROM kv_state WHERE key GLOB 'handled_git_baseline_*')
                      + (SELECT count(*) FROM repositories r WHERE NOT EXISTS(SELECT 1 FROM kv_state
                            WHERE key='handled_git_no_target_'||r.scope_uuid||'_'||r.last_git_sha)),
                    (SELECT count(*) FROM repositories WHERE enabled=0 AND sync_status='idle')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (lineages, copies, receipts, baselines, paused),
            (6, 5, 6, 0, 6)
        );
        // Every pair starts from its proved point: the Git branch tip in
        // both copies of the Git cursor, and one SVN cursor in both copies.
        for pair in &site.pairs {
            let (column, scoped, legacy, revision, mirror): (String, String, String, i64, String) =
                conn.query_row(
                    "SELECT last_git_sha,
                        (SELECT value FROM kv_state WHERE key='last_git_sha_'||scope_uuid),
                        (SELECT value FROM kv_state WHERE key='last_git_sha_'||id),
                        last_svn_rev,
                        (SELECT value FROM kv_state WHERE key='last_svn_rev_'||id)
                     FROM repositories WHERE id=?1",
                    [&pair.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            let name = pair.git_branch.as_str();
            let tip = site.git_tip(name);
            assert_eq!((&column, &scoped, &legacy), (&tip, &tip, &tip), "{name}");
            assert_eq!(revision, proof(name).enrolled_svn_rev, "{name}");
            assert_eq!(mirror, revision.to_string(), "{name}");
        }
    }
    // The site workflow runs once, on the original catalog.
    let again = preview(&site).await.unwrap_err();
    assert!(
        again.to_string().contains("not_original_install"),
        "{again}"
    );

    // The daemon's ordinary startup accepts the upgraded database, and the
    // operator re-enables the pairs.
    let db = start_upgraded(&site);
    for pair in &site.pairs {
        let name = pair.git_branch.as_str();
        let engine = engine(&site, &pair.id);
        // The first cycle publishes only what waited: nothing is replayed.
        let waiting = usize::from(matches!(name, "feature-x" | "release-2"));
        assert_eq!(
            cycle_counts(engine.run_sync_cycle().await),
            (waiting, 0),
            "{name}"
        );
        site.svn_commit(
            name,
            "upgraded-svn.txt",
            &format!("company after upgrade {name}\n"),
        );
        assert_eq!(
            cycle_counts(engine.run_sync_cycle().await),
            (1, 0),
            "{name}"
        );
        site.git_commit(
            name,
            "upgraded-git.txt",
            &format!("team after upgrade {name}\n"),
        );
        assert_eq!(
            cycle_counts(engine.run_sync_cycle().await),
            (0, 1),
            "{name}"
        );
        assert_eq!(
            cycle_counts(engine.run_sync_cycle().await),
            (0, 0),
            "{name}"
        );
        let [svn, git] = site.sides(name);
        assert_eq!(svn, git, "{name}");
        assert!(svn.contains_key("upgraded-svn.txt") && svn.contains_key("upgraded-git.txt"));
        assert_eq!(git.contains_key("after-stop.txt"), name == "feature-x");
        assert_eq!(git.contains_key("between.txt"), name == "release-2");
        let status: String = db
            .conn()
            .query_row(
                "SELECT sync_status FROM repositories WHERE id=?1",
                [&pair.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "idle", "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_pair_with_rewritten_git_history_refuses_the_whole_site_and_writes_nothing() {
    let site = Site::six_pairs();
    let good = preview(&site).await.unwrap();
    let digest = good.review_sha256().unwrap().to_owned();
    // The team branch is replaced by other history after the review.
    let other = site.git_tip("main");
    run(
        "git",
        Some(&site.bare),
        &["update-ref", "refs/heads/release-2", &other],
    );
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();

    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "release-2"),
        Some(SiteRefusal::GitHistoryMismatch)
    );
    for name in ["main", "release-1", "hotfix-1", "feature-x", "feature-y"] {
        assert_eq!(refusal(&site, &verified, name), None, "{name}");
    }
    // The earlier review no longer applies, and nothing is written for the
    // five pairs that still verify.
    let error = apply(&site, good.reviewed_svn_floor(), &digest)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source_changed_during_review"),
        "{error}"
    );
    untouched(&site, &before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_and_recreated_branch_paths_are_refused_by_name() {
    let site = Site::six_pairs();
    let head = site.youngest().to_string();
    // feature-y is deleted and copied again from trunk: a new incarnation
    // that the old bridge never synced.
    let feature = site.branch_url("branches/feature-y");
    run("svn", None, &["rm", "-q", "-m", "drop", &feature]);
    run(
        "svn",
        None,
        &[
            "copy",
            "-q",
            "-m",
            "again",
            &site.branch_url("trunk"),
            &feature,
        ],
    );
    // release-1 is deleted and restored from its own earlier history.
    let release = site.branch_url("branches/release-1");
    run("svn", None, &["rm", "-q", "-m", "drop", &release]);
    run(
        "svn",
        None,
        &[
            "copy",
            "-q",
            "-m",
            "restore",
            &format!("{release}@{head}"),
            &release,
        ],
    );
    let before = std::fs::read(site.db_path()).unwrap();

    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "feature-y"),
        Some(SiteRefusal::HistoryPredatesBranch)
    );
    assert_eq!(
        refusal(&site, &verified, "release-1"),
        Some(SiteRefusal::SvnBranchReplaced)
    );
    // Its child cannot be related to an unverified parent.
    assert_eq!(
        refusal(&site, &verified, "hotfix-1"),
        Some(SiteRefusal::ParentPairRefused)
    );
    for name in ["main", "release-2", "feature-x"] {
        assert_eq!(refusal(&site, &verified, name), None, "{name}");
    }
    let error = apply(&site, verified.reviewed_svn_floor(), &"1".repeat(64))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source_changed_during_review"),
        "{error}"
    );
    untouched(&site, &before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn divergent_content_unhandled_git_work_and_unpaused_pairs_are_refused_by_name() {
    let site = Site::six_pairs();
    // A team commit the old bridge never carried to SVN.
    site.git_commit("release-1", "unsynced.txt", "team only\n");
    // An SVN revision that claims to be the bridge's commit but is recorded nowhere:
    // Git already has no such content, so the sides differ at the frontier.
    let wc = &site.pair("feature-y").wc;
    run("svn", Some(wc), &["update", "-q"]);
    std::fs::write(wc.join("a.txt"), "diverged\n").unwrap();
    site.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=?2 WHERE id=?1",
            rusqlite::params![site.pair("feature-y").id, {
                run(
                    "svn",
                    Some(wc),
                    &["commit", "-q", "-m", "skipped by the old bridge"],
                );
                site.youngest()
            }],
        )
        .unwrap();
    site.conn()
        .execute(
            "UPDATE repositories SET enabled=1 WHERE id=?1",
            [&site.pair("feature-x").id],
        )
        .unwrap();
    // A definition that pulls other content into the branch. The current
    // engine holds a pair that carries one.
    let wc = &site.pair("release-2").wc;
    run("svn", Some(wc), &["update", "-q"]);
    run(
        "svn",
        Some(wc),
        &["propset", "-q", "svn:externals", "^/trunk vendor", "."],
    );
    run("svn", Some(wc), &["commit", "-q", "-m", "pull in vendor"]);
    // The old bridge recorded it as a revision that changed nothing in Git.
    site.legacy_cycle("release-2");
    site.refresh_mirror();

    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "release-2"),
        Some(SiteRefusal::SvnExternalsPresent)
    );
    assert_eq!(refused_paths(&site, &verified, "release-2"), ["."]);
    assert_eq!(
        refusal(&site, &verified, "release-1"),
        Some(SiteRefusal::UnsyncedGitCommits)
    );
    assert_eq!(
        refusal(&site, &verified, "feature-y"),
        Some(SiteRefusal::ContentDiffers)
    );
    assert_eq!(
        refused_paths(&site, &verified, "feature-y"),
        ["content differs: a.txt"]
    );
    assert_eq!(
        refusal(&site, &verified, "feature-x"),
        Some(SiteRefusal::PairNotPaused)
    );
    // hotfix-1 was copied from release-1, which is not verified.
    assert_eq!(
        refusal(&site, &verified, "hotfix-1"),
        Some(SiteRefusal::ParentPairRefused)
    );
    assert_eq!(refusal(&site, &verified, "main"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_created_while_its_parent_had_unsynced_git_work_forks_where_both_sides_agreed() {
    let mut site = Site::six_pairs();
    // A team commit reaches trunk's Git branch, and before the old bridge
    // carries it to SVN a branch pair is created: the SVN copy lacks the
    // commit and the Git branch has it.
    let agreed = site.git_tip("main");
    let early = site.git_commit("main", "early.txt", "team early\n");
    site.create_branch_pair("main", "late");
    site.legacy_cycle("main");
    // Nothing brings the file to the SVN branch: the sides differ, and the
    // preview names the file.
    site.pause_all();
    site.refresh_mirror();
    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "late"),
        Some(SiteRefusal::ContentDiffers)
    );
    assert_eq!(
        refused_paths(&site, &verified, "late"),
        ["only in Git: early.txt"]
    );
    // The company adds the same file to the SVN branch by hand. The sides
    // are equal now, and the old bridge recorded an unchanged revision.
    site.svn_commit("late", "early.txt", "team early\n");
    site.legacy_cycle("late");
    site.pause_all();
    site.refresh_mirror();
    let [svn, git] = site.sides("late");
    assert_eq!(svn, git);

    // The SVN branch at its creation is trunk before the team commit, and
    // that commit is in both Git branches: it is the fork. The team commit
    // above it is trunk's history, and its content is in the SVN branch.
    let verified = preview(&site).await.unwrap();
    let digest = reviewed(&site, &verified);
    let late = verified_proof(&site, &verified, "late");
    assert_eq!(late.fork_git_sha.as_deref(), Some(agreed.as_str()));
    assert_ne!(early, agreed);
    assert_eq!(
        (
            late.git_commits.shared_with_parent,
            late.git_commits.content_only
        ),
        (1, 0)
    );
    apply(&site, verified.reviewed_svn_floor(), &digest)
        .await
        .unwrap();
    let _db = start_upgraded(&site);
    syncs_both_ways_without_replay(&site, "late", 0).await;
    syncs_both_ways_without_replay(&site, "main", 0).await;
}

/// A branch whose Git side is other history than its parent's is refused,
/// with the paths that differ at the copy point.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_whose_git_side_never_held_the_copied_tree_is_refused_at_the_copy_point() {
    let mut site = Site::six_pairs();
    // Trunk's Git branch gets a file SVN never had, with the cursor moved
    // over it, and trunk's SVN path gets the same file by hand later. A
    // branch copied in between has no Git commit with its SVN tree.
    site.git_commit("main", "early.txt", "team early\n");
    site.create_branch_pair("main", "late");
    site.legacy_cycle("main");
    site.svn_commit("late", "early.txt", "team early\n");
    site.legacy_cycle("late");
    // Every commit the two branches share holds the file once the branch
    // ref starts at a root commit of its own.
    let clone = &site.pair("late").clone;
    run("git", Some(clone), &["fetch", "-q", "origin"]);
    run("git", Some(clone), &["checkout", "-q", "--orphan", "other"]);
    run("git", Some(clone), &["commit", "-q", "-m", "other history"]);
    run(
        "git",
        Some(clone),
        &["push", "-q", "-f", "origin", "other:late"],
    );
    site.conn()
        .execute(
            "UPDATE repositories SET last_git_sha=?2 WHERE id=?1",
            rusqlite::params![site.pair("late").id, site.git_tip("late")],
        )
        .unwrap();
    site.conn()
        .execute(
            "DELETE FROM sync_records WHERE repo_id=?1",
            [&site.pair("late").id],
        )
        .unwrap();
    site.pause_all();
    site.refresh_mirror();
    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "late"),
        Some(SiteRefusal::GitBranchUnrelatedToParent)
    );
    for name in [
        "main",
        "release-1",
        "release-2",
        "hotfix-1",
        "feature-x",
        "feature-y",
    ] {
        assert_eq!(refusal(&site, &verified, name), None, "{name}");
    }
}

/// Open the upgraded database the way the daemon does and re-enable every pair.
fn start_upgraded(site: &Site) -> Database {
    // The writer lease's holder identity is one value for the whole process,
    // and these tests run in one process: claim and release one at a time.
    static ONE_OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    // As in `apply`: the lock can look taken for a moment.
    let mut attempts = 0;
    let (db, _owner) = loop {
        match Database::open_with_exclusive_owner(&site.data) {
            Ok(opened) => break opened,
            Err(DatabaseError::DataDirInUse(_)) if attempts < 100 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!("{error}"),
        }
    };
    db.conn()
        .execute("UPDATE repositories SET enabled=1", [])
        .unwrap();
    db
}

/// Commits on the pair's Git branch and revisions of its SVN branch.
fn history_sizes(site: &Site, pair: &str) -> (usize, usize) {
    let pair = site.pair(pair);
    let commits = run(
        "git",
        Some(&site.bare),
        &[
            "rev-list",
            "--count",
            &format!("refs/heads/{}", pair.git_branch),
        ],
    );
    let revisions = run(
        "svn",
        None,
        &[
            "log",
            "-q",
            "--stop-on-copy",
            &site.branch_url(&pair.svn_branch),
        ],
    );
    (
        commits.parse().unwrap(),
        revisions.lines().filter(|l| l.starts_with('r')).count(),
    )
}

/// After an upgrade the pair is idle, then carries exactly one ordinary
/// change in each direction, and nothing else appears on either side.
async fn syncs_both_ways_without_replay(site: &Site, name: &str, waiting: usize) {
    let engine = engine(site, &site.pair(name).id);
    let (commits, revisions) = history_sizes(site, name);
    assert_eq!(
        cycle_counts(engine.run_sync_cycle().await),
        (waiting, 0),
        "{name}"
    );
    assert_eq!(
        history_sizes(site, name),
        (commits + waiting, revisions),
        "{name}"
    );
    site.svn_commit(
        name,
        "upgraded-svn.txt",
        &format!("company after upgrade {name}\n"),
    );
    assert_eq!(
        cycle_counts(engine.run_sync_cycle().await),
        (1, 0),
        "{name}"
    );
    site.git_commit(
        name,
        "upgraded-git.txt",
        &format!("team after upgrade {name}\n"),
    );
    assert_eq!(
        cycle_counts(engine.run_sync_cycle().await),
        (0, 1),
        "{name}"
    );
    assert_eq!(
        cycle_counts(engine.run_sync_cycle().await),
        (0, 0),
        "{name}"
    );
    // One company revision and its Git commit, one team commit and its revision.
    assert_eq!(
        history_sizes(site, name),
        (commits + waiting + 2, revisions + 2),
        "{name}"
    );
    let [svn, git] = site.sides(name);
    assert_eq!(svn, git, "{name}");
    assert!(svn.contains_key("upgraded-svn.txt") && svn.contains_key("upgraded-git.txt"));
    let status: String = site
        .conn()
        .query_row(
            "SELECT sync_status FROM repositories WHERE id=?1",
            [&site.pair(name).id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "idle", "{name}");
}

fn verified_proof(
    site: &Site,
    verified: &VerifiedSite,
    name: &str,
) -> reposync_core::legacy_site_recovery::SitePairProof {
    let id = &site.pair(name).id;
    match &verified
        .reports()
        .iter()
        .find(|r| &r.repo_id == id)
        .unwrap()
        .outcome
    {
        SitePairOutcome::Verified(proof) => (**proof).clone(),
        other => panic!("{name}: {other:?}"),
    }
}

/// The old bridge published an SVN revision on top of a freshly pushed team
/// commit and then failed to carry that commit to SVN. Its next cycle read
/// Git from the bridge's own commit, so the team commit was never looked at
/// again. A developer ported it to SVN by hand, and the company later
/// changed the same file.
fn strand_a_team_commit(site: &Site, pair: &str) -> String {
    // The message names the pair. The branches still share their parent here,
    // so the same change with the same message made within one second would
    // be the same commit on each of them.
    let stranded = site.git_commit_with_message(
        pair,
        "shared.txt",
        "team version\n",
        &format!("team change to shared.txt on {pair}"),
    );
    site.svn_commit(pair, "other.txt", &format!("company {pair}\n"));
    site.legacy_cycle_git_half_fails(pair);
    site.svn_commit(pair, "shared.txt", "team version\n");
    site.legacy_cycle(pair);
    site.svn_commit(pair, "shared.txt", "newer company version\n");
    site.legacy_cycle(pair);
    stranded
}

/// A team developer cherry-picks one of the bridge's own trunk commits onto
/// a branch. The commit keeps the bridge's trailer, so the old bridge took it
/// for its own and never carried it. The company made the same change in SVN
/// by hand and later changed the file again.
fn cherry_pick_a_bridge_commit(site: &Site, pair: &str) -> String {
    site.svn_commit("main", "picked.txt", "team version\n");
    site.legacy_cycle("main");
    let bridge_commit = site.git_tip("main");
    let clone = &site.pair(pair).clone;
    run("git", Some(clone), &["fetch", "-q", "origin"]);
    run("git", Some(clone), &["cherry-pick", &bridge_commit]);
    run("git", Some(clone), &["push", "-q", "origin", pair]);
    let picked = run("git", Some(clone), &["rev-parse", "HEAD"]);
    assert!(run("git", Some(clone), &["log", "-1", "--format=%B"]).contains(fixture::MARKER));
    site.legacy_cycle(pair);
    site.svn_commit(pair, "picked.txt", "team version\n");
    site.legacy_cycle(pair);
    site.svn_commit(pair, "picked.txt", "newer company version\n");
    site.legacy_cycle(pair);
    picked
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_commit_the_old_bridge_never_carried_is_not_replayed_over_newer_svn_content() {
    let mut site = Site::new();
    site.import_trunk(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    // Three stored shapes of the Git-to-SVN cursor below the stranded
    // commit: the import head, an earlier carried commit, and none at all.
    site.create_branch_pair("main", "carried");
    site.create_branch_pair("main", "fresh");
    site.create_branch_pair("main", "picked");
    site.git_commit("carried", "earlier.txt", "team earlier\n");
    site.legacy_cycle("carried");
    let mut stranded = Vec::new();
    for name in ["main", "carried", "fresh"] {
        stranded.push((name, strand_a_team_commit(&site, name), "shared.txt"));
    }
    // The same hole with a commit the old bridge skipped as its own.
    stranded.push((
        "picked",
        cherry_pick_a_bridge_commit(&site, "picked"),
        "picked.txt",
    ));
    site.pause_all();
    site.refresh_mirror();
    for (name, sha, _) in &stranded {
        let pair = site.pair(name);
        let conn = site.conn();
        let (column, kv): (String, Option<String>) = conn
            .query_row(
                "SELECT last_git_sha,(SELECT value FROM kv_state WHERE key='last_git_sha_'||id)
                 FROM repositories WHERE id=?1",
                [&pair.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // The stranded commit lies below the stored Git cursor and above
        // the Git-to-SVN cursor, when there is one.
        assert_eq!(column, site.git_tip(name), "{name}");
        assert_ne!(kv.as_deref(), Some(sha.as_str()), "{name}");
        assert_eq!(kv.is_some(), matches!(*name, "main" | "carried"), "{name}");
    }

    let verified = preview(&site).await.unwrap();
    let digest = reviewed(&site, &verified);
    for (name, sha, _) in &stranded {
        // The preview names the commit that is accounted for only by the
        // equal trees, so the operator can look at it before applying.
        let proof = verified_proof(&site, &verified, name);
        assert_eq!(proof.git_commits.content_only, 1, "{name}");
        assert_eq!(
            proof.git_commits.content_only_sample,
            [sha.clone()],
            "{name}"
        );
    }
    assert_eq!(
        apply(&site, verified.reviewed_svn_floor(), &digest)
            .await
            .unwrap(),
        4
    );
    let _db = start_upgraded(&site);
    for (name, sha, file) in &stranded {
        syncs_both_ways_without_replay(&site, name, 0).await;
        let [svn, git] = site.sides(name);
        assert_eq!(svn[*file], b"newer company version\n", "{name}");
        assert_eq!(git[*file], b"newer company version\n", "{name}");
        // The stranded commit was never written to SVN by the bridge.
        let log = run(
            "svn",
            None,
            &["log", &site.branch_url(&site.pair(name).svn_branch)],
        );
        assert!(!log.contains(&sha[..8]), "{name}");
    }
}

fn stored_records(site: &Site) -> (i64, i64) {
    site.conn()
        .query_row(
            "SELECT (SELECT count(*) FROM sync_records),(SELECT count(*) FROM commit_map)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// The installed daemon deleted sync records older than 90 days about every
/// ten minutes. A site that last worked more than 90 days ago has none left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_pair_site_whose_sync_records_were_all_pruned_upgrades_and_syncs_without_replay() {
    let site = Site::six_pairs();
    site.svn_commit("feature-x", "after-stop.txt", "company after stop\n");
    let (records, imported) = stored_records(&site);
    site.age(100);
    assert_eq!(site.legacy_maintenance() as i64, records);
    assert_eq!(stored_records(&site), (0, imported));
    assert!(imported > 0);
    let before = std::fs::read(site.db_path()).unwrap();

    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    let digest = reviewed(&site, &verified);
    for pair in &site.pairs {
        let name = pair.git_branch.as_str();
        let proof = verified_proof(&site, &verified, name);
        assert_eq!(proof.record_count, 0, "{name}");
        // Without records the same commits are recognized by their markers.
        assert_eq!(proof.git_commits.content_only, 0, "{name}");
        assert_eq!(
            proof.pending_svn_revisions,
            usize::from(name == "feature-x"),
            "{name}"
        );
    }
    // Trunk, as with its records: imported and synced revisions, two team commits.
    let main = verified_proof(&site, &verified, "main");
    assert_eq!(
        (main.git_commits.emitted, main.git_commits.applied),
        (10, 2)
    );
    // Its last cycle left the bridge's own commit above the stored Git
    // cursor and the bridge's own revision above the stored SVN cursor.
    assert!(main.marker_proved >= 2);
    assert!(main.enrolled_svn_rev > main.lineage.incarnation_created_rev);

    assert_eq!(
        apply(&site, verified.reviewed_svn_floor(), &digest)
            .await
            .unwrap(),
        6
    );
    let _db = start_upgraded(&site);
    for pair in &site.pairs {
        let name = pair.git_branch.as_str();
        syncs_both_ways_without_replay(&site, name, usize::from(name == "feature-x")).await;
    }
}

/// A branch pair that only ever received team commits: every revision the
/// old bridge committed lies above its stored SVN cursor. The records of the
/// older ones were pruned, those of the newer ones are retained.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_active_branch_pair_with_pruned_older_records_upgrades_and_syncs() {
    let mut site = Site::new();
    site.import_trunk(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    site.create_branch_pair("main", "active");
    for file in ["one.txt", "two.txt"] {
        site.git_commit("active", file, "team early\n");
        site.legacy_cycle("active");
    }
    site.age(100);
    // The two branch records and the two import records.
    assert_eq!(site.legacy_maintenance(), 4);
    site.git_commit("active", "three.txt", "team recent\n");
    site.legacy_cycle("active");
    assert_eq!(stored_records(&site), (1, 2));
    site.svn_commit("active", "waiting.txt", "company after stop\n");
    site.pause_all();
    site.refresh_mirror();

    let verified = preview(&site).await.unwrap();
    let digest = reviewed(&site, &verified);
    let active = verified_proof(&site, &verified, "active");
    assert_eq!(active.marker_proved, 2);
    assert_eq!(
        (
            active.git_commits.emitted,
            active.git_commits.applied,
            active.git_commits.content_only
        ),
        (0, 3, 0)
    );
    assert_eq!(active.pending_svn_revisions, 1);
    // The stored SVN cursor is still the branch creation. Enrollment starts
    // above the bridge's own three revisions.
    assert_eq!(active.enrolled_svn_rev, active.frontier_svn_rev);
    assert_eq!(
        active.frontier_svn_rev,
        active.lineage.incarnation_created_rev + 3
    );
    assert_eq!(
        apply(&site, verified.reviewed_svn_floor(), &digest)
            .await
            .unwrap(),
        2
    );
    let _db = start_upgraded(&site);
    syncs_both_ways_without_replay(&site, "active", 1).await;
    syncs_both_ways_without_replay(&site, "main", 0).await;
}

/// Stored shapes the installed engine leaves without any record: a team
/// commit whose files SVN already held ("nothing to commit" moves both Git
/// cursors), and revisions with an empty diff (the SVN cursor moves alone).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursors_moved_without_records_by_the_old_bridge_are_verified_and_resumed() {
    let mut site = Site::new();
    site.import_trunk(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    site.create_branch_pair("main", "ported");
    site.git_commit("ported", "carried.txt", "team carried\n");
    site.legacy_cycle("ported");
    // Both sides receive the same file before the next cycle.
    let same = site.git_commit("ported", "same.txt", "the same bytes\n");
    site.svn_commit("ported", "same.txt", "the same bytes\n");
    site.legacy_cycle("ported");
    site.svn_empty_directory_round_trip("ported");
    // A branch whose tip is a team commit that changes no file. The old
    // bridge had nothing to carry and moved both Git cursors onto it.
    site.create_branch_pair("main", "empty");
    let clone = &site.pair("empty").clone;
    run(
        "git",
        Some(clone),
        &["commit", "-q", "--allow-empty", "-m", "release marker"],
    );
    run("git", Some(clone), &["push", "-q", "origin", "empty"]);
    site.legacy_cycle("empty");
    assert_eq!(history_sizes(&site, "empty").1, 1);
    site.pause_all();
    site.refresh_mirror();
    {
        let pair = site.pair("ported");
        let (column, kv, revision, recorded): (String, String, i64, i64) = site
            .conn()
            .query_row(
                "SELECT last_git_sha,(SELECT value FROM kv_state WHERE key='last_git_sha_'||id),
                    last_svn_rev,
                    (SELECT max(svn_rev) FROM sync_records WHERE repo_id=repositories.id)
                 FROM repositories WHERE id=?1",
                [&pair.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((&column, &kv), (&same, &same));
        // No Git-to-SVN record names the commit both cursors stand on, and
        // the SVN cursor is two revisions above the last recorded one.
        let carried: i64 = site
            .conn()
            .query_row(
                "SELECT count(*) FROM sync_records WHERE git_sha=?1 AND direction='git_to_svn'",
                [&same],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(carried, 0);
        assert_eq!(revision, recorded + 2);
    }

    let verified = preview(&site).await.unwrap();
    let digest = reviewed(&site, &verified);
    let ported = verified_proof(&site, &verified, "ported");
    assert_eq!(
        (
            ported.git_commits.applied,
            ported.git_commits.content_only,
            ported.git_commits.content_only_sample.as_slice()
        ),
        (1, 1, [same].as_slice())
    );
    assert_eq!(
        apply(&site, verified.reviewed_svn_floor(), &digest)
            .await
            .unwrap(),
        3
    );
    let _db = start_upgraded(&site);
    syncs_both_ways_without_replay(&site, "empty", 0).await;
    syncs_both_ways_without_replay(&site, "ported", 0).await;
    syncs_both_ways_without_replay(&site, "main", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markers_without_a_counterpart_and_foreign_git_cursors_are_refused_by_name() {
    let mut site = Site::new();
    site.import_trunk(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    for name in ["forged-svn", "forged-git", "cursor", "plain"] {
        site.create_branch_pair("main", name);
        site.git_commit(name, "team.txt", "team\n");
        site.svn_commit(name, "company.txt", "company\n");
        site.legacy_cycle(name);
        site.svn_commit("main", "a.txt", &format!("after {name}\n"));
        site.legacy_cycle("main");
    }
    // A company revision that carries the bridge's marker and names no
    // commit of the branch. The installed bridge skipped it for ever.
    let wc = &site.pair("forged-svn").wc;
    run("svn", Some(wc), &["update", "-q"]);
    std::fs::write(wc.join("company.txt"), "edited\n").unwrap();
    run(
        "svn",
        Some(wc),
        &[
            "commit",
            "-q",
            "-m",
            "by hand\n\n[reposync] synced from Git 0123abcd",
        ],
    );
    site.legacy_cycle("forged-svn");
    // A team commit that carries the bridge's marker for a revision the
    // bridge did read. The installed bridge skipped it too, so SVN lacks it.
    // The retained record gives that revision to the bridge's real commit.
    let clone = &site.pair("forged-git").clone;
    run("git", Some(clone), &["pull", "-q", "--ff-only"]);
    std::fs::write(clone.join("team.txt"), "edited\n").unwrap();
    let revision: i64 = site
        .conn()
        .query_row(
            "SELECT last_svn_rev FROM repositories WHERE id=?1",
            [&site.pair("forged-git").id],
            |r| r.get(0),
        )
        .unwrap();
    run(
        "git",
        Some(clone),
        &[
            "commit",
            "-q",
            "-a",
            "-m",
            &format!("by hand\n\n[reposync] synced from SVN r{revision}"),
        ],
    );
    run("git", Some(clone), &["push", "-q", "origin", "forged-git"]);
    site.legacy_cycle("forged-git");
    // A Git-to-SVN cursor that names a commit of another branch.
    site.conn()
        .execute(
            "UPDATE kv_state SET value=?2 WHERE key='last_git_sha_'||?1",
            rusqlite::params![site.pair("cursor").id, site.git_tip("main")],
        )
        .unwrap();
    site.pause_all();
    site.refresh_mirror();

    // With every record retained, and again after the installed maintenance
    // deleted them all: then two commits name one revision in a trailer, and
    // neither is taken for the bridge's own.
    for pruned in [false, true] {
        if pruned {
            site.age(100);
            assert!(site.legacy_maintenance() > 0);
            assert_eq!(stored_records(&site).0, 0);
        }
        let verified = preview(&site).await.unwrap();
        assert_eq!(verified.review_sha256(), None);
        assert_eq!(
            refusal(&site, &verified, "forged-svn"),
            Some(SiteRefusal::UnprovenBridgeRevision)
        );
        // The marker alone does not make a commit the bridge's own.
        assert_eq!(
            refusal(&site, &verified, "forged-git"),
            Some(SiteRefusal::UnsyncedGitCommits)
        );
        assert_eq!(
            refusal(&site, &verified, "cursor"),
            Some(SiteRefusal::GitCursorUnproven)
        );
        for name in ["main", "plain"] {
            assert_eq!(refusal(&site, &verified, name), None, "{name}");
        }
    }
}
