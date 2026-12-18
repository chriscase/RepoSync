//! Git → SVN preflight and operator recovery on disposable Team pairs.
use super::svn_content_parity::*;
use super::*;
use reposync_core::skip_commit::{build_skip_context, execute_exact_skip, SkipCommitRequest};

fn skip_tip(pair: &QualifiedPair) {
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let context = build_skip_context(pair.engine.db(), &pair.repo_id, &pair.bridge, Some(&tip))
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(context.pending_commits[0].sha, tip);
    execute_exact_skip(
        pair.engine.db(),
        &pair.repo_id,
        &pair.bridge,
        &tip,
        None,
        &SkipCommitRequest {
            pinned_cursor: context.pinned_cursor,
            selected_commits: vec![tip.clone()],
            expected_remote_tip: tip.clone(),
            expected_bridge_tip: None,
            reason: "leave SVN unchanged and send a corrected file".into(),
        },
    )
    .unwrap_or_else(|e| panic!("{}", e.message()));
}

async fn assert_hold(pair: &QualifiedPair, reason: &str, path: &str) {
    let db = pair.engine.db();
    let before = db.get_repo_watermark(&pair.repo_id).unwrap();
    let revision = svn_youngest(&pair.svn_repo_root);
    let tree = svn_tree_at(pair, revision);
    let tip = get_head_sha(&pair.developer);
    for _ in 0..2 {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason: r, detail }
            if r == reason && detail.contains(&tip) && detail.contains(&format!("'{path}'"))),
            "expected {reason}, got {error:?}"
        );
        assert_eq!(db.get_repo_watermark(&pair.repo_id).unwrap(), before);
        assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
        assert_eq!(svn_tree_at(pair, revision), tree);
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            tip
        );
        let block = history_block_json(pair);
        assert_eq!(block["reason"], reason);
        assert_eq!(block["p_handled"], tip);
        let state: String = db
            .conn()
            .query_row(
                "SELECT sync_status FROM repositories WHERE id=?1",
                [&pair.repo_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "reconciliation_required");
        let audit: String = db.conn().query_row(
            "SELECT details FROM audit_log WHERE action='sync_cycle' AND success=0 ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(audit.contains(reason) && audit.contains(&tip), "{audit}");
        assert!(db
            .active_svn_commit_operation(&pair.repo_id)
            .unwrap()
            .is_none());
        let txns = Command::new("svnadmin")
            .args([
                "lstxns",
                pair.svn_repo_root.strip_prefix("file://").unwrap(),
            ])
            .output()
            .unwrap();
        assert!(txns.status.success() && txns.stdout.is_empty(), "{txns:?}");
    }
}

async fn corrected_file(pair: &QualifiedPair, name: &str) {
    std::fs::write(pair.developer.join(name), "now consistent\nagain\n").unwrap();
    developer_commit_all(pair, "restore as an ordinary file");
    developer_push(pair);
    let before = svn_youngest(&pair.svn_repo_root);
    sync_to_svn(pair, 1, "corrected commit").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let log = Command::new("svnlook")
        .args(["log", pair.svn_repo_root.strip_prefix("file://").unwrap()])
        .output()
        .unwrap();
    assert!(
        log.status.success()
            && String::from_utf8_lossy(&log.stdout).contains("restore as an ordinary file")
    );
    assert!(reposync_core::history_inspect::load_history_block_for_repo(
        pair.engine.db(),
        &pair.repo_id
    )
    .unwrap()
    .is_none());
    assert_quiet(pair, "corrected commit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_native_endings_hold_until_skip_and_correction() {
    let pair = pair("mixed-native").await;
    let name = "note@work.txt";
    put(&pair, name, b"first\nsecond\n");
    svn(&pair, &["add", "--quiet", "note@work.txt@"]);
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:eol-style",
            "native",
            "note@work.txt@",
        ],
    );
    commit(&pair, "native line endings");
    sync_to_git(&pair, 1, "seed").await;
    developer_pull(&pair);
    std::fs::write(pair.developer.join(name), "first\r\nnext\n").unwrap();
    developer_commit_all(&pair, "mixed endings");
    developer_push(&pair);
    assert_hold(&pair, "svn_eol_style_mixed_endings", name).await;
    skip_tip(&pair);
    corrected_file(&pair, name).await;
    let prop = Command::new("svn")
        .args([
            "propget",
            "svn:eol-style",
            &format!("{}/{name}@", pair.svn_url),
        ])
        .output()
        .unwrap();
    assert!(prop.status.success());
    assert_eq!(prop.stdout, b"native\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn skipped_submodule_does_not_authorize_removing_an_svn_file() {
    let pair = pair("retained-file").await;
    pair.developer_commit("module", "keep this file\n", "seed");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let dev = &pair.developer;
    git_cli(dev, &["rm", "--quiet", "module"]);
    git_cli(
        dev,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},module", "5".repeat(40)),
        ],
    );
    git_cli(dev, &["commit", "--quiet", "-m", "replace with submodule"]);
    developer_push(&pair);
    assert_hold(&pair, "git_submodule", "module").await;
    skip_tip(&pair);
    git_cli(dev, &["rm", "--quiet", "--cached", "module"]);
    std::fs::create_dir_all(dev.join("module/src")).unwrap();
    std::fs::write(dev.join("module/src/file"), "content\n").unwrap();
    developer_commit_all(&pair, "use a folder");
    developer_push(&pair);
    assert_hold(&pair, "svn_file_where_git_has_folder", "module").await;
    skip_tip(&pair);
    git_cli(dev, &["rm", "--quiet", "-r", "module"]);
    corrected_file(&pair, "module").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_endings_without_translation_stay_exact() {
    let pair = pair("plain-endings").await;
    pair.developer_commit("raw.txt", "seed\n", "seed");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    std::fs::write(pair.developer.join("raw.txt"), "first\nsecond\r\n").unwrap();
    developer_commit_all(&pair, "mixed, no translation");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "no translation").await;
    assert_quiet(&pair, "no translation").await;
}

// After both skips SVN still holds the file `module`. A later commit that only
// deletes the folder's child has nothing to delete in SVN: it must neither
// fail on the file in the way nor touch it.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_skipped_folder_child_under_a_retained_file_writes_nothing() {
    let pair = pair("retained-child-delete").await;
    pair.developer_commit("module", "keep this file\n", "seed");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let dev = &pair.developer;
    git_cli(dev, &["rm", "--quiet", "module"]);
    git_cli(
        dev,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},module", "5".repeat(40)),
        ],
    );
    git_cli(dev, &["commit", "--quiet", "-m", "replace with submodule"]);
    developer_push(&pair);
    assert_hold(&pair, "git_submodule", "module").await;
    skip_tip(&pair);
    git_cli(dev, &["rm", "--quiet", "--cached", "module"]);
    std::fs::create_dir_all(dev.join("module/src")).unwrap();
    std::fs::write(dev.join("module/src/file"), "content\n").unwrap();
    developer_commit_all(&pair, "use a folder");
    developer_push(&pair);
    assert_hold(&pair, "svn_file_where_git_has_folder", "module").await;
    skip_tip(&pair);
    let revision = svn_youngest(&pair.svn_repo_root);
    let retained = svn_tree_at(&pair, revision);
    git_cli(dev, &["rm", "--quiet", "-r", "module"]);
    git_cli(dev, &["commit", "--quiet", "-m", "drop the folder"]);
    developer_push(&pair);
    pair.engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|e| panic!("deleting a child SVN never held failed: {e:?}"));
    let after = svn_youngest(&pair.svn_repo_root);
    assert_eq!(svn_tree_at(&pair, after), retained);
    assert!(reposync_core::history_inspect::load_history_block_for_repo(
        pair.engine.db(),
        &pair.repo_id
    )
    .unwrap()
    .is_none());
    assert_quiet(&pair, "child delete").await;
    corrected_file(&pair, "module").await;
}

// A link named for a Git rule file is refused by name, before SVN is touched.
// Skip and an ordinary file at that path converge once.
#[tokio::test(flavor = "multi_thread")]
async fn control_name_link_holds_until_skip_and_correction() {
    let pair = pair("control-link").await;
    pair.developer_commit("a/target", "ordinary\n", "seed");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let name = "a/.gitignore";
    std::os::unix::fs::symlink("target", pair.developer.join(name)).unwrap();
    developer_commit_all(&pair, "rule file as a link");
    developer_push(&pair);
    assert_eq!(git_mode(&pair, name), "120000");
    assert_hold(&pair, "git_control_name_link", name).await;
    skip_tip(&pair);
    std::fs::remove_file(pair.developer.join(name)).unwrap();
    corrected_file(&pair, name).await;
    assert_sides_equal(&pair, "control link corrected");
}
