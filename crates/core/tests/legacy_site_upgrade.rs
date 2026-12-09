//! A legacy/team-install site with a trunk pair and five branch pairs on one
//! SVN repository is verified and upgraded together, and the current engine
//! then syncs every pair in both directions.

#[path = "legacy_site_upgrade/fixture.rs"]
mod fixture;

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
        let verify = |pins: &LegacySitePins, transport: &SiteTransport| {
            runtime
                .block_on(transport.verify(pins, &mirror, Some(floor)))
                .map_err(|e| DatabaseError::Other(e.to_string()))
        };
        prepare_site_cutover(&data, &digest, None, verify)
    })
    .await
    .unwrap()
}

fn refusal<'a>(site: &Site, verified: &'a VerifiedSite, pair: &str) -> Option<SiteRefusal> {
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
    let digest = verified
        .review_sha256()
        .expect("every pair verified")
        .to_owned();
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
    // Only the pair that never published from Git needs a handled Git baseline.
    assert!(hotfix.handled_git_baseline.is_some());
    assert_eq!(proof("feature-x").pending_svn_revisions, 1);
    for name in ["main", "release-1", "release-2", "feature-x", "feature-y"] {
        assert!(proof(name).handled_git_baseline.is_none(), "{name}");
    }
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
                    (SELECT count(*) FROM kv_state WHERE key GLOB 'handled_git_baseline_*'),
                    (SELECT count(*) FROM repositories WHERE enabled=0 AND sync_status='idle')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (lineages, copies, receipts, baselines, paused),
            (6, 5, 6, 1, 6)
        );
    }
    // The site workflow runs once, on the original catalog.
    let again = preview(&site).await.unwrap_err();
    assert!(
        again.to_string().contains("not_original_install"),
        "{again}"
    );

    // The daemon's ordinary startup accepts the upgraded database, and the
    // operator re-enables the pairs.
    let (db, _owner) = Database::open_with_exclusive_owner(&site.data).unwrap();
    db.conn()
        .execute("UPDATE repositories SET enabled=1", [])
        .unwrap();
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
    // A property the comparison with Git does not model.
    let wc = &site.pair("release-2").wc;
    run("svn", Some(wc), &["update", "-q"]);
    run(
        "svn",
        Some(wc),
        &["propset", "-q", "svn:ignore", "*.o", "."],
    );
    run("svn", Some(wc), &["commit", "-q", "-m", "ignore objects"]);
    // The old bridge recorded it as a revision that changed nothing in Git.
    site.legacy_cycle("release-2");
    site.refresh_mirror();

    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "release-2"),
        Some(SiteRefusal::SvnTreeUnsupported)
    );
    assert_eq!(
        refusal(&site, &verified, "release-1"),
        Some(SiteRefusal::UnsyncedGitCommits)
    );
    assert_eq!(
        refusal(&site, &verified, "feature-y"),
        Some(SiteRefusal::ContentDiffers)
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
async fn branch_created_while_its_parent_had_unsynced_git_work_is_refused_at_the_copy_point() {
    let mut site = Site::six_pairs();
    // A team commit reaches trunk's Git branch, and before the old bridge
    // carries it to SVN a branch pair is created: the SVN copy lacks the
    // commit and the Git branch has it.
    site.git_commit("main", "early.txt", "team early\n");
    site.create_branch_pair("main", "late");
    site.legacy_cycle("main");
    // The company later adds the same file to the SVN branch by hand. The
    // sides are equal now, and the old bridge recorded an unchanged revision.
    site.svn_commit("late", "early.txt", "team early\n");
    site.legacy_cycle("late");
    site.pause_all();
    site.refresh_mirror();
    let [svn, git] = site.sides("late");
    assert_eq!(svn, git);

    let verified = preview(&site).await.unwrap();
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "late"),
        Some(SiteRefusal::CopyPointDiffersFromGitFork)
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
