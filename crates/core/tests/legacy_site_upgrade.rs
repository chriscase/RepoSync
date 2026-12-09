//! EXPERIMENT (to be replaced): does the current engine continue from a
//! migrated legacy site when each pair's SVN identity is pinned?

#[path = "legacy_site_upgrade/fixture.rs"]
mod fixture;

use std::path::Path;
use std::sync::Arc;

use fixture::{run, Site};
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::lineage_checkpoints::{
    observe_live_svn_identity, pin_canonical_lineage, CanonicalLineage,
};
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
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

/// Build one pair's engine the way the daemon scheduler does.
fn engine(site: &Site, id: &str) -> SyncEngine {
    let db = Database::new(site.db_path()).unwrap();
    let repo = db.get_repository(id).unwrap().unwrap();
    let svn_url =
        reposync_core::svn::operand::configured_branch_url(&repo.svn_url, &repo.svn_branch)
            .unwrap();
    let git_path = site.data.join("repos").join(id).join("git-repo");
    let clone_url = reposync_core::git::remote_url::derive_git_remote_url(
        &repo.git_api_url,
        None,
        &repo.git_repo,
    );
    let git = if git_path.join(".git").exists() {
        GitClient::new(&git_path).unwrap()
    } else {
        std::fs::create_dir_all(&git_path).unwrap();
        GitClient::clone_repo(&clone_url, &git_path, None).unwrap()
    };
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn experiment_engine_continues_from_pinned_legacy_site() {
    let site = Site::six_pairs();
    for row in site
        .conn()
        .prepare("SELECT git_branch,last_svn_rev,last_git_sha,parent_id IS NOT NULL FROM repositories ORDER BY created_at")
        .unwrap()
        .query_map([], |r| {
            Ok(format!(
                "{} r{} {} child={}",
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?
            ))
        })
        .unwrap()
    {
        eprintln!("PAIR {}", row.unwrap());
    }
    eprintln!("{}", run("svn", None, &["log", "-q", "-v", &site.svn_root]));
    let (db, _owner) = Database::open_with_exclusive_owner(&site.data).unwrap();
    for pair in &site.pairs {
        let client = SvnClient::new(site.branch_url(&pair.svn_branch), "", "");
        let info = client.info().await.unwrap();
        let live = observe_live_svn_identity(&client, &info).await.unwrap();
        let conn = db.conn();
        let scope: String = conn
            .query_row(
                "SELECT scope_uuid FROM repositories WHERE id=?1",
                [&pair.id],
                |r| r.get(0),
            )
            .unwrap();
        pin_canonical_lineage(
            &conn,
            &CanonicalLineage {
                scope_uuid: scope,
                generation: 1,
                repo_id: pair.id.clone(),
                svn_uuid: live.uuid,
                svn_root_url: live.root_url,
                svn_url: live.url,
                svn_branch_path: live.branch_path,
                incarnation_created_rev: live.incarnation_created_rev,
                copy_from_path: live.copy_from_path,
                copy_from_rev: live.copy_from_rev,
                git_baseline_sha: None,
                git_ref: Some(pair.git_branch.clone()),
                projection_version: String::new(),
                policy_hash: String::new(),
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE repositories SET enabled=1,sync_status='idle' WHERE id=?1",
            [&pair.id],
        )
        .unwrap();
    }
    for pair in &site.pairs {
        let engine = engine(&site, &pair.id);
        let idle = engine.run_sync_cycle().await;
        eprintln!(
            "IDLE {} {:?}",
            pair.git_branch,
            idle.as_ref()
                .map(|s| (s.svn_to_git_count, s.git_to_svn_count))
        );
        site.svn_commit(&pair.git_branch, "new-svn.txt", "after upgrade\n");
        let first = engine.run_sync_cycle().await;
        eprintln!(
            "SVN  {} {:?}",
            pair.git_branch,
            first
                .as_ref()
                .map(|s| (s.svn_to_git_count, s.git_to_svn_count))
        );
        site.git_commit(&pair.git_branch, "new-git.txt", "after upgrade\n");
        let second = engine.run_sync_cycle().await;
        eprintln!(
            "GIT  {} {:?}",
            pair.git_branch,
            second
                .as_ref()
                .map(|s| (s.svn_to_git_count, s.git_to_svn_count))
        );
        let third = engine.run_sync_cycle().await;
        eprintln!(
            "END  {} {:?}",
            pair.git_branch,
            third
                .as_ref()
                .map(|s| (s.svn_to_git_count, s.git_to_svn_count))
        );
    }
    panic!("experiment output above");
}
