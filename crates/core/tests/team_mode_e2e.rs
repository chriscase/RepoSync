//! End-to-end tests for team-mode bidirectional SVN <-> Git synchronization.
//!
//! These tests exercise the real `SyncEngine` with:
//! - Local SVN repos via `svnadmin create` (file:// protocol)
//! - Local Git repos with bare "origin" for pushes
//! - Real SQLite databases
//! - Real identity mapping
//!
//! No network I/O: SVN uses `file://` URLs, Git uses local bare repos.
//!
//! Tests skip gracefully if `svn` / `svnadmin` are not installed.

use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;

use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::credential_seeding::seed_per_repo_credentials;
use reposync_core::db::import_operations::{resolve_repo_import_baseline, RepoImportBaseline};
use reposync_core::db::watermark_recovery::{
    persist_git_log_auto_detect_watermark, recover_repo_watermark_from_git_log_scan,
    recover_repo_watermark_from_global_migration,
};
use reposync_core::db::Database;
use reposync_core::errors::SyncError;
use reposync_core::git::{
    apply_config_remote_git_credentials, apply_git_credential_chain_state,
    apply_managed_git_credentials, GitClient,
};
use reposync_core::identity::IdentityMapper;
use reposync_core::models::{Repository, SyncState};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;

// #196 uses the same verified SVN-origin fixture and real engine as the other
// team tests. Keep it here rather than introducing a parallel bootstrap model.
mod svn_trunk_projection_196 {
    use super::*;
    use std::sync::Mutex;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    struct Fields(String);
    impl tracing::field::Visit for Fields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            write!(&mut self.0, " {}={value:?}", field.name()).unwrap();
        }
    }
    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(format!("{}", event.metadata().level()));
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }

    fn configure(
        pair: &mut QualifiedPair,
        layout: reposync_core::config::SvnLayout,
        trunk: &str,
        trailing_slash: bool,
    ) {
        let mut config = make_app_config(&pair.svn_repo_root, pair.tmp.path());
        config.svn.layout = layout;
        config.svn.trunk_path = trunk.into();
        config.sync.auto_merge = false;
        let url = format!("{}{}", pair.svn_url, if trailing_slash { "/" } else { "" });
        let mut engine = SyncEngine::new(
            config,
            Database::new(&pair.db_path).unwrap(),
            SvnClient::new(url, "", ""),
            GitClient::new(&pair.bridge).unwrap(),
            Arc::new(make_identity_mapper()),
        );
        engine.set_repo_id(pair.repo_id.clone());
        pair.engine = engine;
    }

    async fn cycle(
        pair: &QualifiedPair,
    ) -> (
        Result<reposync_core::sync_engine::SyncStats, SyncError>,
        Vec<String>,
    ) {
        let capture = Capture::default();
        let result = pair
            .engine
            .run_sync_cycle()
            .with_subscriber(capture.clone())
            .await;
        let events = capture.0.lock().unwrap().clone();
        (result, events)
    }

    fn assert_no_path_warnings(events: &[String]) {
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| {
                event.starts_with("WARN")
                    && (event.contains("NOT at expected path")
                        || event.contains("path differs from branch-relative")
                        || event.contains("path diagnostics unavailable"))
            })
            .collect();
        assert!(
            warnings.is_empty(),
            "erroneous post-apply diagnostics: {warnings:#?}"
        );
    }

    fn svn(wc: &Path, args: &[&str]) {
        let output = Command::new("svn")
            .args(args)
            .arg("--non-interactive")
            .current_dir(wc)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "svn {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(wc: &Path, path: &str, bytes: &str) {
        let target = wc.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, bytes).unwrap();
    }

    fn commit_all(wc: &Path, url: &str) -> i64 {
        svn(wc, &["add", "--force", "."]);
        svn(wc, &["commit", "-m", "196 projection fixture"]);
        // svnlook's filesystem helper accepts only a repository root, while
        // these fixtures deliberately select trunk and nested branch URLs.
        let output = Command::new("svn")
            .args(["info", "--show-item", "revision", url, "--non-interactive"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "svn info {url}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn assert_mapping(pair: &QualifiedPair, revision: i64, sha: &str) {
        assert_eq!(
            pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
            (revision, sha.into())
        );
        let count: i64 = pair.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='svn_to_git' AND svn_rev=?2 AND git_sha=?3",
            rusqlite::params![&pair.repo_id, revision, sha], |row| row.get(0)).unwrap();
        assert_eq!(count, 1, "exact durable SVN-to-Git mapping required");
        let operation = pair
            .engine
            .db()
            .latest_git_push_operation(&pair.repo_id)
            .unwrap()
            .expect("durable publication intent");
        assert_eq!(operation.source_svn_rev, revision);
        assert_eq!(
            operation.state,
            reposync_core::db::git_push_operations::GitPushOperationState::Completed
        );
        assert_eq!(operation.intended_local_git_sha, sha);
        assert_eq!(
            operation.intended_local_git_tree,
            git_output(&pair.bare, &["rev-parse", "refs/heads/main^{tree}"])
        );
    }

    async fn sync_one(pair: &QualifiedPair, revision: i64) -> Vec<String> {
        let (result, events) = cycle(pair).await;
        let stats = result.unwrap();
        assert_eq!(stats.svn_to_git_count, 1);
        assert_eq!(stats.git_to_svn_count, 0);
        let sha = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
        assert_mapping(pair, revision, &sha);
        assert_no_path_warnings(&events);
        let repeated = pair.engine.run_sync_cycle().await.unwrap();
        assert_eq!(
            (repeated.svn_to_git_count, repeated.git_to_svn_count),
            (0, 0)
        );
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            sha
        );
        events
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_trunk_branch_and_nested_urls_use_one_relative_namespace() {
        for branch in ["trunk", "branches/custom", "projects/nested/trunk"] {
            let mut pair = QualifiedPair::new_with_svn_branch("196-custom", branch).await;
            configure(
                &mut pair,
                reposync_core::config::SvnLayout::Custom,
                "",
                true,
            );
            let revision =
                svn_commit_file(&pair.wc, "feature.txt", "canonical root\n", "196 custom");
            let events = sync_one(&pair, revision).await;
            assert!(
                events.iter().any(|event| event.contains("path=feature.txt")
                    && event.contains("path matches branch-relative")),
                "{events:#?}"
            );
            let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
            assert_eq!(tree.get("feature.txt").unwrap(), b"canonical root\n");
            assert!(!tree
                .keys()
                .any(|path| path.starts_with(&format!("{branch}/"))));
        }
    }

    /// Ordinary Standard/trunk transfer is an unchanged positive on both versions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standard_trunk_ordinary_file_is_an_unchanged_positive() {
        let mut pair = QualifiedPair::new_with_svn_branch("196-standard", "trunk").await;
        configure(
            &mut pair,
            reposync_core::config::SvnLayout::Standard,
            "/trunk/",
            false,
        );
        let revision = svn_commit_file(&pair.wc, "feature.txt", "standard root\n", "196 standard");
        sync_one(&pair, revision).await;
        assert_eq!(
            tracked_tree_at(&pair.bare, "refs/heads/main")
                .get("feature.txt")
                .unwrap(),
            b"standard root\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standard_literal_trunk_paths_and_payloads_survive_without_rewriting() {
        let pair = QualifiedPair::new_with_svn_branch("196-literal", "trunk").await;
        let payload = "a/trunk/payload\nb/trunk/payload\n";
        for path in [
            "a/trunk/literal.txt",
            "trunk/keep.txt",
            "Trunk/case.txt",
            "trunk-other/peer.txt",
        ] {
            write(&pair.wc, path, payload);
        }
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
        for path in [
            "a/trunk/literal.txt",
            "trunk/keep.txt",
            "Trunk/case.txt",
            "trunk-other/peer.txt",
        ] {
            assert_eq!(tree.get(path).unwrap(), payload.as_bytes(), "{path}");
        }
        assert!(!tree.contains_key("a/literal.txt"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_mixed_revision_excludes_outside_and_sibling_prefix_paths() {
        let mut pair = QualifiedPair::new_with_svn_branch("196-outside", "trunk").await;
        configure(
            &mut pair,
            reposync_core::config::SvnLayout::Custom,
            "",
            false,
        );
        let root_wc = pair.tmp.path().join("root-wc");
        svn_checkout(&pair.svn_repo_root, &root_wc);
        write(&root_wc, "trunk/inside.txt", "inside\n");
        write(&root_wc, "trunk-other/outside.txt", "outside\n");
        write(&root_wc, "branches/other/outside.txt", "outside\n");
        let revision = commit_all(&root_wc, &pair.svn_repo_root);
        sync_one(&pair, revision).await;
        let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
        assert_eq!(tree.get("inside.txt").unwrap(), b"inside\n");
        assert!(!tree.keys().any(|path| path.contains("outside.txt")));
        let checkpoint = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
        write(&root_wc, "trunk-other/outside.txt", "later outside\n");
        commit_all(&root_wc, &pair.svn_repo_root);
        let (result, events) = cycle(&pair).await;
        let stats = result.unwrap();
        assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
        assert_eq!(
            pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
            checkpoint
        );
        assert_no_path_warnings(&events);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deletes_renames_and_empty_directories_do_not_emit_missing_file_warnings() {
        let mut pair = QualifiedPair::new_with_svn_branch("196-actions", "branches/custom").await;
        configure(
            &mut pair,
            reposync_core::config::SvnLayout::Custom,
            "",
            false,
        );
        write(&pair.wc, "dir/old.txt", "rename me\n");
        write(&pair.wc, "gone.txt", "delete me\n");
        std::fs::create_dir(pair.wc.join("empty")).unwrap();
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        svn(&pair.wc, &["mv", "dir/old.txt", "dir/new.txt"]);
        svn(&pair.wc, &["rm", "gone.txt", "empty"]);
        svn(&pair.wc, &["mkdir", "another-empty"]);
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
        assert_eq!(tree.get("dir/new.txt").unwrap(), b"rename me\n");
        for absent in ["dir/old.txt", "gone.txt", "empty", "another-empty"] {
            assert!(!tree.contains_key(absent));
        }
        svn(&pair.wc, &["update"]);
        svn(&pair.wc, &["mv", "dir", "relocated"]);
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
        assert_eq!(tree.get("relocated/new.txt").unwrap(), b"rename me\n");
        assert!(!tree.keys().any(|path| path.starts_with("dir/")));
        svn(&pair.wc, &["rm", "relocated"]);
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        assert!(!tracked_tree_at(&pair.bare, "refs/heads/main")
            .keys()
            .any(|path| path.starts_with("relocated/")));
        // An empty-directory-only revision has no Git content but still needs a durable receipt.
        let before_sha = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
        svn(&pair.wc, &["mkdir", "only-empty"]);
        let revision = commit_all(&pair.wc, &pair.svn_url);
        let (result, events) = cycle(&pair).await;
        assert_eq!(result.unwrap().svn_to_git_count, 0);
        assert_eq!(
            pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
            (revision, before_sha.clone())
        );
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            before_sha
        );
        let count: i64 = pair.engine.db().conn().query_row("SELECT COUNT(*) FROM audit_log WHERE repo_id=?1 AND action='svn_to_git_no_target' AND svn_rev=?2 AND success=1", rusqlite::params![&pair.repo_id, revision], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
        assert_no_path_warnings(&events);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standard_file_deletion_reports_expected_absence() {
        let pair = QualifiedPair::new_with_svn_branch("196-delete", "trunk").await;
        svn(&pair.wc, &["rm", "origin.txt"]);
        let revision = commit_all(&pair.wc, &pair.svn_url);
        sync_one(&pair, revision).await;
        assert!(!tracked_tree_at(&pair.bare, "refs/heads/main").contains_key("origin.txt"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_same_relative_path_conflict_is_not_falsely_accepted() {
        for branch in ["trunk", "branches/custom"] {
            let mut pair = QualifiedPair::new_with_svn_branch("196-conflict", branch).await;
            configure(
                &mut pair,
                reposync_core::config::SvnLayout::Custom,
                "",
                false,
            );
            let before = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
            svn_commit_file(&pair.wc, "origin.txt", "SVN edit\n", "196 svn overlap");
            let git_sha = pair.developer_commit("origin.txt", "Git edit\n", "196 git overlap");
            git_cli(&pair.developer, &["push", "origin", "main"]);
            let (result, _) = cycle(&pair).await;
            assert!(
                matches!(result, Err(SyncError::UnresolvableConflict { ref file_path, .. }) if file_path == "origin.txt"),
                "{result:?}"
            );
            let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
            assert!(conflicts
                .iter()
                .any(|conflict| conflict.file_path == "origin.txt"
                    && conflict.repo_id.as_deref() == Some(pair.repo_id.as_str())));
            assert_eq!(
                pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
                before
            );
            assert_eq!(
                git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
                git_sha
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn literal_trunk_and_sibling_prefixes_do_not_falsely_reject_disjoint_changes() {
        for (svn_path, git_path) in [
            ("trunk/shared.txt", "shared.txt"),
            ("trunk-other/shared.txt", "-other/shared.txt"),
        ] {
            let mut pair = QualifiedPair::new_with_svn_branch("196-disjoint", "trunk").await;
            configure(
                &mut pair,
                reposync_core::config::SvnLayout::Standard,
                "trunk",
                false,
            );
            write(&pair.wc, svn_path, "base svn\n");
            write(&pair.wc, git_path, "base git\n");
            let revision = commit_all(&pair.wc, &pair.svn_url);
            sync_one(&pair, revision).await;
            git_cli(&pair.developer, &["pull", "--ff-only"]);
            svn_commit_file(&pair.wc, svn_path, "SVN edit\n", "196 disjoint svn");
            pair.developer_commit(&format!("./{git_path}"), "Git edit\n", "196 disjoint git");
            git_cli(&pair.developer, &["push", "origin", "main"]);
            let (result, events) = cycle(&pair).await;
            let stats = result.unwrap();
            assert_eq!(stats.conflicts_detected, 0);
            assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 1));
            assert!(pair
                .engine
                .db()
                .list_conflicts(None, 10)
                .unwrap()
                .is_empty());
            let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
            assert_eq!(tree.get(svn_path).unwrap(), b"SVN edit\n");
            assert_eq!(tree.get(git_path).unwrap(), b"Git edit\n");
            assert_no_path_warnings(&events);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lfs_scan_uses_literal_trunk_path_without_a_second_strip() {
        for layout in [
            reposync_core::config::SvnLayout::Standard,
            reposync_core::config::SvnLayout::Custom,
        ] {
            let mut pair = QualifiedPair::new_with_svn_branch("196-lfs", "trunk").await;
            let trunk = if layout == reposync_core::config::SvnLayout::Standard {
                "trunk"
            } else {
                ""
            };
            configure(&mut pair, layout, trunk, false);
            pair.engine.set_lfs_threshold_bytes(512);
            let revision = svn_commit_file(
                &pair.wc,
                "trunk/asset",
                &"fixture data\n".repeat(100),
                "196 lfs path",
            );
            let (result, events) = cycle(&pair).await;
            assert_eq!(result.unwrap().svn_to_git_count, 1);
            assert_no_path_warnings(&events);
            let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
            let attributes = String::from_utf8(
                tree.get(".gitattributes")
                    .expect("canonical file must be scanned for LFS")
                    .clone(),
            )
            .unwrap();
            assert!(
                attributes
                    .lines()
                    .any(|line| line.starts_with("/trunk/asset ") && line.contains("filter=lfs")),
                "{attributes}"
            );
            assert!(
                !attributes.lines().any(|line| line.starts_with("trunk ")),
                "a directory must not be tracked as an LFS file: {attributes}"
            );
            assert!(tree.contains_key("trunk/asset"));
            assert!(!tree.contains_key("asset"));
            assert_mapping(
                &pair,
                revision,
                &git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            );
        }
    }
}

// ===========================================================================
// Helpers
// ===========================================================================

fn load_repo_history_block(db: &Database, repo_id: &str) -> serde_json::Value {
    reposync_core::history_inspect::load_history_block_for_repo(db, repo_id)
        .unwrap()
        .expect("expected durable history block in kv_state")
}

fn set_repo_git_checkpoint_kv(db: &Database, repo_id: &str, sha: &str) {
    db.conn()
        .execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = ?2",
            rusqlite::params![sha, repo_id],
        )
        .unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    reposync_core::echo_receipt_scope::write_scoped_last_git_sha_kv(&db.conn(), repo_id, sha, &now)
        .unwrap();
}

fn inbound_git_sha_kv(db: &Database, repo_id: &str) -> Option<String> {
    reposync_core::echo_receipt_scope::read_scoped_last_git_sha_kv(db, repo_id)
        .expect("read scoped inbound git sha kv")
}

fn clear_inbound_git_sha_kv(db: &Database, repo_id: &str) {
    if let Ok(scoped_key) = db.scoped_last_git_sha_kv_key_for_repo(repo_id) {
        let _ = db.delete_kv_state(&scoped_key);
    }
    let legacy = reposync_core::db::repo_scope_identity::legacy_last_git_sha_kv_key(repo_id);
    db.conn()
        .execute("DELETE FROM kv_state WHERE key = ?1", [legacy])
        .unwrap();
}

fn set_inbound_git_sha_kv_only(db: &Database, repo_id: &str, sha: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    reposync_core::echo_receipt_scope::write_scoped_last_git_sha_kv(&db.conn(), repo_id, sha, &now)
        .unwrap();
}

fn svn_available() -> bool {
    let svn_ok = Command::new("svn")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let svnadmin_ok = Command::new("svnadmin")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    svn_ok && svnadmin_ok
}

fn assert_fixture_owned(path: &Path) {
    if let Ok(root) = std::env::var("REPOSYNC_FIXTURE_ROOT") {
        let root = Path::new(&root).canonicalize().unwrap();
        let target = path.canonicalize().unwrap();
        assert!(
            target.starts_with(&root),
            "fixture target escaped owned root: {}",
            target.display()
        );
    }
}

fn branch_svn_url(repo_root: &str, svn_branch: &str) -> String {
    reposync_core::svn::operand::configured_branch_url(repo_root, svn_branch).unwrap()
}

fn copy_export_tree(source: &Path, dest: &Path) {
    fn visit(source: &Path, root: &Path, dest: &Path) {
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".svn" {
                continue;
            }
            let rel = path.strip_prefix(source).unwrap();
            let target = dest.join(rel);
            if path.is_dir() {
                std::fs::create_dir_all(&target).unwrap();
                visit(source, &path, dest);
            } else if path.is_file() {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::copy(&path, &target).unwrap();
            }
        }
    }
    visit(source, source, dest);
}

fn init_git_from_svn_export(export_dir: &Path, bridge: &Path, bare: &Path) -> GitClient {
    assert_fixture_owned(bridge.parent().unwrap());
    assert_fixture_owned(bare.parent().unwrap());
    git2::Repository::init(bridge).expect("failed to init git repo");
    git2::Repository::init_bare(bare).expect("failed to init bare repo");
    git_cli(bridge, &["config", "user.name", "Fixture"]);
    git_cli(bridge, &["config", "user.email", "fixture@example.invalid"]);
    copy_export_tree(export_dir, bridge);
    git_cli(bridge, &["add", "-A"]);
    git_cli(bridge, &["commit", "-m", "SVN baseline"]);
    git_cli(bridge, &["branch", "-M", "main"]);
    git_cli(bridge, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git_cli(bridge, &["push", "-u", "origin", "main"]);
    GitClient::new(bridge).expect("failed to open git client")
}

fn seed_svn_to_git_baseline(db: &Database, repo_id: &str, svn_rev: i64, git_sha: &str) {
    let now = chrono::Utc::now();
    db.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=?1, last_git_sha=?2, updated_at=?3 WHERE id=?4",
            rusqlite::params![svn_rev, git_sha, now.to_rfc3339(), repo_id],
        )
        .unwrap();
    let now_kv = chrono::Utc::now().to_rfc3339();
    reposync_core::echo_receipt_scope::write_scoped_last_git_sha_kv(
        &db.conn(),
        repo_id,
        git_sha,
        &now_kv,
    )
    .unwrap();
    db.set_state(&format!("last_svn_rev_{repo_id}"), &svn_rev.to_string())
        .unwrap();
    db.insert_sync_record(&reposync_core::models::SyncRecord {
        id: uuid::Uuid::new_v4().to_string(),
        repo_id: Some(repo_id.into()),
        svn_revision: Some(svn_rev),
        git_hash: Some(git_sha.into()),
        direction: reposync_core::models::SyncDirection::SvnToGit,
        author: "fixture".into(),
        message: "Verified SVN origin".into(),
        timestamp: now,
        synced_at: now,
        status: reposync_core::models::SyncRecordStatus::Applied,
    })
    .unwrap();
}

fn create_svn_repo(dir: &Path) -> String {
    assert_fixture_owned(dir);
    let repo_dir = dir.join("svn_repo");
    let status = Command::new("svnadmin")
        .args(["create", repo_dir.to_str().unwrap()])
        .status()
        .expect("failed to run svnadmin create");
    assert!(status.success(), "svnadmin create failed");

    let hooks_dir = repo_dir.join("hooks");
    let pre_revprop_change = hooks_dir.join("pre-revprop-change");
    std::fs::write(&pre_revprop_change, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pre_revprop_change, std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }

    format!("file://{}", repo_dir.display())
}

fn svn_checkout(url: &str, wc_path: &Path) {
    let status = Command::new("svn")
        .args([
            "checkout",
            url,
            wc_path.to_str().unwrap(),
            "--non-interactive",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .status()
        .expect("failed to run svn checkout");
    assert!(status.success(), "svn checkout failed");
}

/// Run one `svn` command in a working copy and require success.
fn svn_cli(wc_path: &Path, args: &[&str]) {
    let output = Command::new("svn")
        .args(args)
        .current_dir(wc_path)
        .output()
        .expect("svn command");
    assert!(
        output.status.success(),
        "svn {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Commit every pending change in a working copy and return the revision.
fn svn_commit_wc(wc_path: &Path, message: &str) -> i64 {
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc_path.to_str().unwrap(),
            "--username",
            "fixture",
            "--non-interactive",
        ])
        .output()
        .expect("svn commit");
    assert!(
        output.status.success(),
        "svn commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Committed revision")
                .map(|rest| rest.trim().trim_end_matches('.').parse::<i64>().unwrap())
        })
        .expect("committed revision")
}

fn svn_commit_file(wc_path: &Path, filename: &str, content: &str, message: &str) -> i64 {
    let file_path = wc_path.join(filename);

    if let Some(parent) = file_path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent).unwrap();
            let mut rel = PathBuf::new();
            for component in Path::new(filename).parent().unwrap().components() {
                rel = rel.join(component);
                let abs = wc_path.join(&rel);
                let _ = Command::new("svn")
                    .args(["add", "--depth=empty", abs.to_str().unwrap()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    std::fs::write(&file_path, content).unwrap();

    let status_output = Command::new("svn")
        .args(["status", file_path.to_str().unwrap()])
        .output()
        .unwrap();
    let status_str = String::from_utf8_lossy(&status_output.stdout);
    if status_str.contains('?') {
        let add_status = Command::new("svn")
            .args(["add", file_path.to_str().unwrap()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(add_status.success(), "svn add failed");
    }

    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc_path.to_str().unwrap(),
            "--username",
            "fixture",
            "--non-interactive",
        ])
        .output()
        .expect("svn commit failed");
    assert!(
        output.status.success(),
        "svn commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Committed revision") {
            return trimmed
                .trim_start_matches("Committed revision")
                .trim()
                .trim_end_matches('.')
                .parse::<i64>()
                .expect("failed to parse revision number");
        }
    }
    panic!("could not parse committed revision from: {}", stdout);
}

fn tracked_tree_at(repo: &Path, revision: &str) -> BTreeMap<String, Vec<u8>> {
    let listing = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-tree", "-r", "--name-only", "-z", revision])
        .output()
        .unwrap();
    assert!(listing.status.success());
    let mut files = BTreeMap::new();
    for name in listing
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::str::from_utf8(name).unwrap();
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["show", &format!("{revision}:{name}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "cannot read tracked {name}");
        files.insert(name.to_string(), output.stdout);
    }
    files
}

fn tracked_tree(repo: &Path) -> BTreeMap<String, Vec<u8>> {
    tracked_tree_at(repo, "HEAD")
}

fn fixture_tree() -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        (".gitkeep".into(), Vec::new()),
        ("origin.txt".into(), b"SVN origin\n".to_vec()),
        ("loose.txt".into(), b"untouched top-level\n".to_vec()),
        ("notes/keep.txt".into(), b"untouched directory\n".to_vec()),
    ])
}

fn tree_hashes(tree: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    tree.iter()
        .map(|(name, bytes)| (name.clone(), hex::encode(sha2::Sha256::digest(bytes))))
        .collect()
}

fn exported_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                visit(root, &path, files);
            } else {
                assert!(entry.file_type().unwrap().is_file());
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[cfg(feature = "reliability-fixture")]
fn copy_install_tree(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_install_tree(&from, &to);
        } else {
            assert!(
                entry.file_type().unwrap().is_file(),
                "old fixture contains a non-file entry"
            );
            std::fs::copy(from, to).unwrap();
        }
    }
}

async fn svn_tree(fixture: &QualifiedPair, revision: i64) -> BTreeMap<String, Vec<u8>> {
    let destination =
        fixture
            .tmp
            .path()
            .join(format!("tree-{}-{}", revision, uuid::Uuid::new_v4()));
    SvnClient::new(&fixture.svn_url, "", "")
        .export("", revision, &destination)
        .await
        .unwrap();
    exported_tree(&destination)
}

fn svn_rename_file(wc: &Path, from: &str, to: &str, message: &str) -> i64 {
    let from_path = wc.join(from);
    let to_path = wc.join(to);
    if let Some(parent) = to_path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent).unwrap();
        }
    }
    let output = Command::new("svn")
        .args(["mv", from_path.to_str().unwrap(), to_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn mv: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc.to_str().unwrap(),
            "--username",
            "fixture",
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn rename commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = String::from_utf8_lossy(&output.stdout);
    line.lines()
        .find_map(|line| line.strip_prefix("Committed revision "))
        .unwrap()
        .trim_end_matches('.')
        .parse()
        .unwrap()
}

fn svn_delete_file(wc: &Path, name: &str, message: &str) -> i64 {
    let output = Command::new("svn")
        .args(["rm", wc.join(name).to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn rm: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc.to_str().unwrap(),
            "--username",
            "fixture",
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn delete commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = String::from_utf8_lossy(&output.stdout);
    line.lines()
        .find_map(|line| line.strip_prefix("Committed revision "))
        .unwrap()
        .trim_end_matches('.')
        .parse()
        .unwrap()
}

fn svn_property_only_revision(wc: &Path) -> i64 {
    let update = Command::new("svn")
        .args(["update", wc.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        update.status.success(),
        "svn update: {}",
        String::from_utf8_lossy(&update.stderr)
    );
    let output = Command::new("svn")
        .args(["propset", "svn:ignore", "*.cache", wc.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn propset: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            "Property-only revision",
            wc.to_str().unwrap(),
            "--username",
            "fixture",
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn property commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = String::from_utf8_lossy(&output.stdout);
    line.lines()
        .find_map(|line| line.strip_prefix("Committed revision "))
        .unwrap()
        .trim_end_matches('.')
        .parse()
        .unwrap()
}

fn setup_git_with_bare_origin(work_dir: &Path, bare_dir: &Path) -> GitClient {
    assert_fixture_owned(work_dir.parent().unwrap());
    assert_fixture_owned(bare_dir.parent().unwrap());
    git2::Repository::init_bare(bare_dir).expect("failed to init bare repo");
    let git_client = GitClient::init(work_dir).expect("failed to init git repo");

    let repo = git2::Repository::open(work_dir).expect("failed to open repo");
    repo.remote("origin", bare_dir.to_str().unwrap())
        .expect("failed to add origin remote");

    std::fs::write(work_dir.join(".gitkeep"), "").unwrap();
    git_client
        .commit(
            "initial commit",
            "Test User",
            "test@example.com",
            "Test User",
            "test@example.com",
        )
        .expect("failed to create initial commit");

    {
        let repo = git2::Repository::open(work_dir).unwrap();
        let head = repo.head().unwrap();
        let head_name = head.name().unwrap_or("");
        if head_name != "refs/heads/main" {
            let mut branch = repo
                .find_branch(
                    head_name.strip_prefix("refs/heads/").unwrap_or("master"),
                    git2::BranchType::Local,
                )
                .unwrap();
            branch.rename("main", true).unwrap();
        }
    }

    git_client
        .push("origin", "main")
        .expect("failed to push initial commit to origin");

    git_client
}

fn setup_db(path: &Path) -> Database {
    let db = Database::new(path).expect("failed to create database");
    db.initialize()
        .expect("failed to initialize database schema");
    db
}

fn make_app_config(svn_url: &str, data_dir: &Path) -> AppConfig {
    let toml_str = format!(
        r#"
[daemon]
poll_interval_secs = 5
log_level = "debug"
data_dir = "{}"

[svn]
url = "{}"
username = ""
password_env = "REPOSYNC_TEST_SVN_PW"

[github]
repo = "test/test-repo"
token_env = "REPOSYNC_TEST_GH_TOKEN"
"#,
        data_dir.display(),
        svn_url
    );
    let mut config: AppConfig = toml::from_str(&toml_str).unwrap();
    config.svn.password = Some(String::new());
    config.github.token = Some(String::new());
    config
}

fn make_identity_mapper() -> IdentityMapper {
    let config = IdentityConfig {
        email_domain: Some("example.com".into()),
        ..Default::default()
    };
    IdentityMapper::new(&config).unwrap()
}

/// Get the SHA of the current HEAD commit.
fn get_head_sha(repo_path: &Path) -> String {
    let repo = git2::Repository::open(repo_path).unwrap();
    let head = repo.head().unwrap();
    head.target().unwrap().to_string()
}

fn count_git_commits(repo_path: &Path) -> usize {
    let repo = git2::Repository::open(repo_path).unwrap();
    let head = match repo.head() {
        Ok(h) => h,
        Err(_) => return 0,
    };
    let oid = head.target().unwrap();
    let mut revwalk = repo.revwalk().unwrap();
    revwalk.push(oid).unwrap();
    revwalk.count()
}

fn get_git_commit_message(repo_path: &Path, index: usize) -> String {
    let repo = git2::Repository::open(repo_path).unwrap();
    let head = repo.head().unwrap();
    let oid = head.target().unwrap();
    let mut revwalk = repo.revwalk().unwrap();
    revwalk.push(oid).unwrap();
    revwalk
        .set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)
        .unwrap();
    let oids: Vec<_> = revwalk.collect::<Result<Vec<_>, _>>().unwrap();
    let commit = repo.find_commit(oids[index]).unwrap();
    commit.message().unwrap_or("").to_string()
}

fn git_cli(repo_path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture Developer")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture Developer")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("git fixture command");
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(repo_path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git fixture query");
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Point inspection and tracking refs at `tip` so a fresh inspect would admit
/// live Git; durable kv blocks must still refuse after restart.
fn retarget_bridge_remote_observation(bridge: &Path, tip: &str, branch: &str) {
    git_cli(
        bridge,
        &[
            "fetch",
            "--no-tags",
            "origin",
            &format!("+{tip}:refs/reposync/inspection/incoming"),
        ],
    );
    git_cli(
        bridge,
        &[
            "fetch",
            "--no-tags",
            "origin",
            &format!("+{tip}:refs/remotes/origin/{branch}"),
        ],
    );
    assert_eq!(
        git_output(bridge, &["rev-parse", "refs/reposync/inspection/incoming"]),
        tip,
        "inspection ref must match restored tip"
    );
    assert_eq!(
        git_output(
            bridge,
            &["rev-parse", &format!("refs/remotes/origin/{branch}")]
        ),
        tip,
        "tracking ref must match restored tip"
    );
}

struct QualifiedPair {
    repo_id: String,
    tmp: TempDir,
    /// SVN URL the engine client uses (repository root or pinned branch URL).
    svn_url: String,
    /// Repository root URL for `svnlook` and repository records.
    svn_repo_root: String,
    wc: PathBuf,
    bridge: PathBuf,
    developer: PathBuf,
    bare: PathBuf,
    db_path: PathBuf,
    engine: SyncEngine,
    imported_base: String,
}

impl QualifiedPair {
    async fn new() -> Self {
        Self::new_with_repo_id("pair").await
    }

    async fn new_with_repo_id(repo_id: &str) -> Self {
        Self::new_with_svn_branch(repo_id, "").await
    }

    async fn new_with_svn_branch(repo_id: &str, svn_branch: &str) -> Self {
        assert!(
            svn_available(),
            "SVN tools are required for candidate evidence"
        );
        let tmp = TempDir::new().unwrap();
        let svn_repo_root = create_svn_repo(tmp.path());
        if !svn_branch.is_empty() {
            let branch_url = branch_svn_url(&svn_repo_root, svn_branch);
            assert!(
                Command::new("svn")
                    .args(["mkdir", "--parents", "-m", "RepoSync layout", &branch_url])
                    .status()
                    .unwrap()
                    .success(),
                "failed to create SVN branch path {branch_url}"
            );
        }
        let svn_url = branch_svn_url(&svn_repo_root, svn_branch);
        let wc = tmp.path().join("wc");
        svn_checkout(&svn_url, &wc);
        svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
        svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
        let baseline_svn_rev = svn_youngest(&svn_repo_root);
        let captured_constructor_svn_identity = {
            let repo_dir = svn_repo_root
                .strip_prefix("file://")
                .expect("constructor SVN root is a file:// repository");
            let svnlook_uuid = Command::new("svnlook")
                .args(["uuid", repo_dir])
                .output()
                .expect("svnlook uuid of this constructor-created repository");
            assert!(
                svnlook_uuid.status.success(),
                "svnlook uuid failed for {repo_dir}: {}",
                String::from_utf8_lossy(&svnlook_uuid.stderr)
            );
            let uuid = String::from_utf8(svnlook_uuid.stdout)
                .expect("constructor-created SVN UUID is utf-8")
                .trim()
                .to_string();
            assert!(
                !uuid.is_empty(),
                "constructor-created SVN UUID is empty for {repo_dir}"
            );
            let info = SvnClient::new(&svn_url, "", "")
                .info()
                .await
                .expect("native svn info of this constructor-created branch");
            assert_eq!(
                info.uuid.trim(),
                uuid.as_str(),
                "svnlook UUID must match native svn info UUID for this constructor"
            );
            assert!(
                !info.root_url.trim().is_empty() && !info.url.trim().is_empty(),
                "native svn info did not report root/url for this constructor"
            );
            assert_eq!(
                info.latest_rev, baseline_svn_rev,
                "native svn info revision must match constructor baseline"
            );
            (
                uuid,
                svn_repo_root.clone(),
                svn_branch.to_string(),
                baseline_svn_rev,
                svn_url.clone(),
            )
        };
        let bridge = tmp.path().join("bridge");
        let bare = tmp.path().join("origin.git");
        let use_standard_trunk = svn_branch == "trunk";
        let manual_branch_bootstrap = !svn_branch.is_empty() && !use_standard_trunk;
        let initial_svn_watermark = if manual_branch_bootstrap {
            baseline_svn_rev
        } else {
            baseline_svn_rev - 1
        };
        let git = if manual_branch_bootstrap {
            let export = tmp.path().join("baseline-export");
            SvnClient::new(&svn_url, "", "")
                .export("", baseline_svn_rev, &export)
                .await
                .unwrap();
            init_git_from_svn_export(&export, &bridge, &bare)
        } else {
            setup_git_with_bare_origin(&bridge, &bare)
        };
        let initial = get_head_sha(&bridge);
        let db_path = tmp.path().join("sync.db");
        let db = setup_db(&db_path);
        let now = chrono::Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: repo_id.into(),
            name: "qualified pair".into(),
            svn_url: svn_repo_root.clone(),
            svn_branch: svn_branch.into(),
            svn_username: "fixture".into(),
            git_provider: "local".into(),
            git_api_url: "".into(),
            git_repo: bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: initial_svn_watermark,
            last_git_sha: initial.clone(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        {
            let (uuid, root, branch, revision, url) = &captured_constructor_svn_identity;
            assert_eq!(root, &svn_repo_root);
            assert_eq!(branch.as_str(), svn_branch);
            assert_eq!(*revision, baseline_svn_rev);
            assert_eq!(url, &svn_url);
            assert!(!repo_id.is_empty(), "constructor repo_id is empty");
            let scope =
                reposync_core::db::repo_scope_identity::repository_scope_uuid(&db.conn(), repo_id)
                    .unwrap_or_else(|error| {
                        panic!("constructor repo_id {repo_id} has no scope: {error}")
                    });
            assert!(
                !scope.is_empty(),
                "constructor scope UUID is empty for {repo_id}"
            );
            reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
                &db, repo_id, uuid,
            )
            .unwrap_or_else(|error| {
                panic!("record constructor-created SVN UUID for {repo_id} scope {scope}: {error}")
            });
            let recorded =
                reposync_core::db::lineage_checkpoints::independently_established_svn_uuid(
                    &db.conn(),
                    repo_id,
                )
                .unwrap_or_else(|error| {
                    panic!("read back constructor-created SVN UUID for {repo_id}: {error}")
                });
            assert_eq!(
                recorded.as_deref(),
                Some(uuid.as_str()),
                "constructor-recorded SVN UUID does not match captured identity for {repo_id}"
            );
        }
        let mut config = make_app_config(&svn_repo_root, tmp.path());
        if use_standard_trunk {
            config.svn.layout = reposync_core::config::SvnLayout::Standard;
            config.svn.trunk_path = "trunk".into();
        } else {
            config.svn.layout = reposync_core::config::SvnLayout::Custom;
        }
        let mut engine = SyncEngine::new(
            config,
            db,
            SvnClient::new(&svn_url, "", ""),
            git,
            Arc::new(make_identity_mapper()),
        );
        engine.set_repo_id(repo_id.into());
        let imported_base = if manual_branch_bootstrap {
            seed_svn_to_git_baseline(engine.db(), repo_id, baseline_svn_rev, &initial);
            initial.clone()
        } else {
            assert_eq!(engine.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
            get_head_sha(&bridge)
        };
        assert_eq!(
            engine.db().get_repo_watermark(repo_id).unwrap(),
            (baseline_svn_rev, imported_base.clone())
        );
        let mapped: i64 = engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND direction = 'svn_to_git' AND svn_rev = ?2 AND git_sha = ?3",
            rusqlite::params![repo_id, baseline_svn_rev, &imported_base],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(
            mapped, 1,
            "SVN-derived baseline must have the actual engine mapping"
        );
        assert_eq!(
            std::fs::read_to_string(bridge.join("origin.txt")).unwrap(),
            "SVN origin\n"
        );
        assert_eq!(
            git_output(&bare, &["rev-parse", "refs/heads/main"]),
            imported_base
        );
        let developer = tmp.path().join("developer");
        let clone = Command::new("git")
            .args([
                "clone",
                "-b",
                "main",
                bare.to_str().unwrap(),
                developer.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            clone.status.success(),
            "developer clone: {}",
            String::from_utf8_lossy(&clone.stderr)
        );
        assert_eq!(get_head_sha(&developer), imported_base);
        Self {
            repo_id: repo_id.into(),
            tmp,
            svn_url,
            svn_repo_root,
            wc,
            bridge,
            developer,
            bare,
            db_path,
            engine,
            imported_base,
        }
    }

    fn developer_commit(&self, name: &str, content: &str, message: &str) -> String {
        self.developer_commit_tree(&[(name, Some(content))], message)
    }

    fn developer_git_mv(&self, from: &str, to: &str, message: &str) -> String {
        let to_path = self.developer.join(to);
        if let Some(parent) = to_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        git_cli(&self.developer, &["mv", from, to]);
        git_cli(&self.developer, &["commit", "-m", message]);
        get_head_sha(&self.developer)
    }

    /// Commit several paths at once. `None` content means `git rm`.
    fn developer_commit_tree(&self, files: &[(&str, Option<&str>)], message: &str) -> String {
        for (name, content) in files {
            let path = self.developer.join(name);
            match content {
                Some(bytes) => {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).unwrap();
                    }
                    std::fs::write(&path, bytes).unwrap();
                    git_cli(&self.developer, &["add", "--", name]);
                }
                None => {
                    git_cli(&self.developer, &["rm", "-f", "--", name]);
                }
            }
        }
        git_cli(&self.developer, &["commit", "-m", message]);
        get_head_sha(&self.developer)
    }

    async fn snapshot(&self) -> PairSnapshot {
        let svn = SvnClient::new(&self.svn_url, "", "");
        let svn_rev = svn.info().await.unwrap().latest_rev;
        let export = self
            .tmp
            .path()
            .join(format!("capture-{}", uuid::Uuid::new_v4()));
        svn.export("", svn_rev, &export).await.unwrap();
        let mapping_count: i64 = self
            .engine
            .db()
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
                [&self.repo_id],
                |row| row.get(0),
            )
            .unwrap();
        let repo_sync_count = self
            .engine
            .db()
            .get_repository(&self.repo_id)
            .unwrap()
            .unwrap()
            .total_syncs;
        let bridge_status = git_output(&self.bridge, &["status", "--porcelain"]);
        let bridge_index = std::fs::read(self.bridge.join(".git/index")).unwrap();
        PairSnapshot {
            svn_rev,
            svn_origin: std::fs::read_to_string(export.join("origin.txt")).unwrap(),
            svn_feature: std::fs::read_to_string(export.join("feature.txt")).ok(),
            remote_sha: git_output(&self.bare, &["rev-parse", "refs/heads/main"]),
            remote_tree: git_output(&self.bare, &["rev-parse", "refs/heads/main^{tree}"]),
            bridge_sha: get_head_sha(&self.bridge),
            bridge_tree: git_output(&self.bridge, &["rev-parse", "HEAD^{tree}"]),
            bridge_index,
            bridge_status,
            bridge_feature: std::fs::read_to_string(self.bridge.join("feature.txt")).ok(),
            watermark: self.engine.db().get_repo_watermark(&self.repo_id).unwrap(),
            kv_cursor: reposync_core::echo_receipt_scope::read_scoped_last_git_sha_kv(
                self.engine.db(),
                &self.repo_id,
            )
            .unwrap(),
            mapping_count,
            repo_sync_count,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PairSnapshot {
    svn_rev: i64,
    svn_origin: String,
    svn_feature: Option<String>,
    remote_sha: String,
    remote_tree: String,
    bridge_sha: String,
    bridge_tree: String,
    bridge_index: Vec<u8>,
    bridge_status: String,
    bridge_feature: Option<String>,
    watermark: (i64, String),
    kv_cursor: Option<String>,
    mapping_count: i64,
    repo_sync_count: i64,
}

async fn assert_pair_blocked_without_damage(fixture: &QualifiedPair, reason: &str) {
    let before = fixture.snapshot().await;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason: actual, .. }) if actual == reason),
        "expected {reason} rejection, got {result:?}"
    );
    assert_eq!(
        fixture.snapshot().await,
        before,
        "rejected pair changed protected state"
    );
    let block = load_repo_history_block(fixture.engine.db(), &fixture.repo_id);
    assert_eq!(block["reason"], reason);
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repository(&fixture.repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required"
    );
    assert_eq!(
        fixture.engine.get_status().unwrap().state,
        SyncState::ReconciliationRequired,
        "reconciliation_required must not map to idle in get_status"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":reason, "p_before":before.watermark.1,
            "l_before":before.bridge_sha, "r_before":before.remote_sha,
            "svn_revision_before_after":before.svn_rev,
            "remote_tree_before_after":before.remote_tree,
            "bridge_tree_before_after":before.bridge_tree,
            "bridge_index_sha256_before_after":hex::encode(sha2::Sha256::digest(&before.bridge_index)),
            "mapping_count_before_after":before.mapping_count,
            "success_count_before_after":before.repo_sync_count,
            "reason":reason, "after_equal":true
        })
    );
}

/// The original R09 changed-content replacement fixture, retained as a
/// separate single-repository legacy-cursor control after containment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_original_replacement_fixture_rejected() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");

    let git_dir = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git = setup_git_with_bare_origin(&git_dir, &bare);
    let db = setup_db(&tmp.path().join("sync.db"));
    db.set_state("last_svn_rev", "1").unwrap();
    db.set_state("last_git_hash", &get_head_sha(&git_dir))
        .unwrap();
    let mut config = make_app_config(&svn_url, tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "", ""),
        git,
        Arc::new(make_identity_mapper()),
    );
    assert_eq!(engine.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
    let proven_base = get_head_sha(&git_dir);
    let import_record: i64 = engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE direction = 'svn_to_git' AND git_sha = ?1 AND svn_rev = 2",
        [&proven_base], |row| row.get(0)).unwrap();
    assert_eq!(
        import_record, 1,
        "SVN-origin baseline must have a production sync mapping"
    );
    assert_eq!(
        std::fs::read_to_string(git_dir.join("origin.txt")).unwrap(),
        "SVN origin\n"
    );

    let developer = tmp.path().join("developer");
    let clone = Command::new("git")
        .args([
            "clone",
            "-b",
            "main",
            bare.to_str().unwrap(),
            developer.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "developer clone: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert_eq!(get_head_sha(&developer), proven_base);

    std::fs::write(developer.join("feature.txt"), "first version\n").unwrap();
    git_cli(&developer, &["add", "feature.txt"]);
    git_cli(&developer, &["commit", "-m", "First Git change"]);
    git_cli(&developer, &["push", "origin", "main"]);
    let old_synced = get_head_sha(&developer);
    assert_eq!(engine.run_sync_cycle().await.unwrap().git_to_svn_count, 1);
    let before = SvnClient::new(&svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let old_record: i64 = engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE git_sha = ?1 AND svn_rev = ?2 AND direction = 'git_to_svn'",
        rusqlite::params![old_synced, before], |row| row.get(0)).unwrap();
    assert_eq!(old_record, 1);
    let original_export = tmp.path().join("original_export");
    SvnClient::new(&svn_url, "", "")
        .export("", before, &original_export)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(original_export.join("feature.txt")).unwrap(),
        "first version\n"
    );
    assert_eq!(
        std::fs::read_to_string(wc.join("origin.txt")).unwrap(),
        "SVN origin\n"
    );

    git_cli(&developer, &["reset", "--hard", &proven_base]);
    std::fs::write(developer.join("feature.txt"), "rewritten version\n").unwrap();
    git_cli(&developer, &["add", "feature.txt"]);
    git_cli(&developer, &["commit", "-m", "Rewritten Git change"]);
    git_cli(&developer, &["push", "--force", "origin", "main"]);
    let rewritten = get_head_sha(&developer);
    assert_ne!(old_synced, rewritten);
    let ancestry = Command::new("git")
        .arg("-C")
        .arg(&developer)
        .args(["merge-base", "--is-ancestor", &old_synced, &rewritten])
        .status()
        .unwrap();
    assert_eq!(
        ancestry.code(),
        Some(1),
        "fixture must show valid negative ancestry, not a command error"
    );
    assert_eq!(
        get_head_sha(&git_dir),
        old_synced,
        "developer rewrite must not pre-reset the bridge"
    );
    assert_eq!(git_output(&git_dir, &["status", "--porcelain"]), "");
    let bridge_tree_before = git_output(&git_dir, &["rev-parse", "HEAD^{tree}"]);
    let bridge_index_before = git_output(&git_dir, &["write-tree"]);
    let remote_tree_before = git_output(&developer, &["rev-parse", "HEAD^{tree}"]);
    let checkpoint_before = engine.db().get_state("last_git_hash").unwrap();
    let mapping_count_before = engine.db().count_sync_records().unwrap();

    let result = engine.run_sync_cycle().await;
    let after = SvnClient::new(&svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "non_fast_forward"),
        "old fixture must now reject without replay: {result:?}"
    );
    assert_eq!(after, before, "SVN revision must be preserved");
    assert_eq!(get_head_sha(&git_dir), old_synced);
    assert_eq!(
        git_output(&git_dir, &["rev-parse", "HEAD^{tree}"]),
        bridge_tree_before
    );
    assert_eq!(git_output(&git_dir, &["write-tree"]), bridge_index_before);
    assert_eq!(git_output(&git_dir, &["status", "--porcelain"]), "");
    assert_eq!(
        git_output(&bare, &["rev-parse", "refs/heads/main"]),
        rewritten
    );
    let exported = tmp.path().join("rewritten_export");
    SvnClient::new(&svn_url, "", "")
        .export("", after, &exported)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(exported.join("feature.txt")).unwrap(),
        "first version\n"
    );
    let rewritten_record: i64 = engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE git_sha = ?1 AND direction = 'git_to_svn'",
            rusqlite::params![rewritten],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rewritten_record, 0);
    assert_eq!(
        engine.db().get_state("last_git_hash").unwrap(),
        checkpoint_before
    );
    assert_eq!(
        engine.db().count_sync_records().unwrap(),
        mapping_count_before
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_ORIGINAL_REPLACEMENT", "p":old_synced, "r":rewritten,
            "bridge_tree_before_after":bridge_tree_before,
            "bridge_index_tree_before_after":bridge_index_before,
            "remote_tree_before_after":remote_tree_before,
            "svn_revision_before_after":before,
            "mapping_count_before_after":mapping_count_before,
            "reason":"non_fast_forward"
        })
    );
}

async fn run_candidate_r09_rewrite(metadata_only_amend: bool) {
    let fixture = QualifiedPair::new().await;
    let old_synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let handled = fixture.engine.db().get_repo_watermark("pair").unwrap().1;
    assert_eq!(handled, old_synced);
    let old_revision = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND svn_rev = ?1 AND git_sha = ?2",
        rusqlite::params![old_revision, old_synced], |row| row.get(0)).unwrap();
    assert_eq!(mapped, 1);

    if metadata_only_amend {
        git_cli(
            &fixture.developer,
            &["commit", "--amend", "-m", "Amended Git metadata"],
        );
    } else {
        git_cli(
            &fixture.developer,
            &["reset", "--hard", &fixture.imported_base],
        );
        fixture.developer_commit(
            "feature.txt",
            "rewritten version\n",
            "Changed-content replacement",
        );
    }
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    let replacement = get_head_sha(&fixture.developer);
    assert_ne!(replacement, old_synced);
    let ancestry = Command::new("git")
        .arg("-C")
        .arg(&fixture.developer)
        .args(["merge-base", "--is-ancestor", &old_synced, &replacement])
        .status()
        .unwrap();
    assert_eq!(
        ancestry.code(),
        Some(1),
        "valid negative ancestry is required"
    );
    if metadata_only_amend {
        assert_eq!(
            git_output(&fixture.developer, &["rev-parse", "HEAD^{tree}"]),
            git_output(&fixture.bridge, &["rev-parse", "HEAD^{tree}"])
        );
    }
    let before = fixture.snapshot().await;
    assert_eq!(
        before.bridge_sha, old_synced,
        "developer rewrite must leave bridge intact"
    );
    assert_eq!(before.remote_sha, replacement);
    assert_eq!(before.svn_feature.as_deref(), Some("first version\n"));

    for attempt in 0..2 {
        let result = fixture.engine.run_sync_cycle().await;
        assert!(
            matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "non_fast_forward"),
            "attempt {attempt} must explicitly reject rewrite: {result:?}"
        );
        assert_eq!(
            fixture.snapshot().await,
            before,
            "rejection must preserve bridge/remotes/checkpoints/mappings"
        );
    }
    let reopened_db = Database::new(&fixture.db_path).unwrap();
    reopened_db.initialize().unwrap();
    let reopened_git = GitClient::new(&fixture.bridge).unwrap();
    let mut restarted = SyncEngine::new(
        fixture.engine.config().clone(),
        reopened_db,
        SvnClient::new(&fixture.svn_url, "", ""),
        reopened_git,
        Arc::new(make_identity_mapper()),
    );
    restarted.set_repo_id("pair".into());
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "non_fast_forward"),
        "reopened engine must reject unchanged unsafe state: {result:?}"
    );
    assert_eq!(fixture.snapshot().await, before);
    assert_eq!(
        restarted
            .db()
            .get_repository(&fixture.repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required"
    );
    assert_eq!(
        restarted.get_status().unwrap().state,
        SyncState::ReconciliationRequired
    );
    let block = load_repo_history_block(fixture.engine.db(), &fixture.repo_id);
    assert_eq!(block["reason"], "non_fast_forward");
    assert_eq!(block["p_handled"], old_synced);
    assert_eq!(block["r_fresh_remote"], replacement);
    assert_eq!(block["l_bridge"], old_synced);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case": if metadata_only_amend {"R09_AMEND"} else {"R09_REPLACEMENT"},
            "before": {"bridge_head": before.bridge_sha, "bridge_tree": before.bridge_tree,
                "bridge_index_sha256": hex::encode(sha2::Sha256::digest(&before.bridge_index)),
                "bridge_status": before.bridge_status, "remote_head": before.remote_sha,
                "remote_tree": before.remote_tree, "svn_revision": before.svn_rev,
                "svn_feature": before.svn_feature, "watermark": before.watermark,
                "kv_cursor": before.kv_cursor, "mapping_count": before.mapping_count,
                "success_count": before.repo_sync_count},
            "after_equal": true, "repeat_and_reopen_rejected": true,
            "reason": "non_fast_forward"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_changed_content_rewrite_rejected() {
    run_candidate_r09_rewrite(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_metadata_amend_rejected() {
    run_candidate_r09_rewrite(true).await;
}

fn unique_pair_id(label: &str) -> String {
    format!("{label}-{}", uuid::Uuid::new_v4().simple())
}

fn history_block_json(fixture: &QualifiedPair) -> serde_json::Value {
    load_repo_history_block(fixture.engine.db(), &fixture.repo_id)
}

/// Named polling-only force-push: no webhook is delivered; inspection still
/// refuses the rewrite before reset/replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_polling_only_force_push() {
    let repo_id = unique_pair_id("r09-poll");
    let fixture = QualifiedPair::new_with_repo_id(&repo_id).await;
    let old_synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    git_cli(
        &fixture.developer,
        &["reset", "--hard", &fixture.imported_base],
    );
    fixture.developer_commit(
        "feature.txt",
        "rewritten version\n",
        "Polling-only replacement",
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    let replacement = get_head_sha(&fixture.developer);
    let before = fixture.snapshot().await;
    assert_pair_blocked_without_damage(&fixture, "non_fast_forward").await;
    let block = history_block_json(&fixture);
    assert_eq!(block["state"], "reconciliation_required");
    assert_eq!(block["durable"], true);
    assert_eq!(block["p_handled"], old_synced);
    assert_eq!(block["r_fresh_remote"], replacement);
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_POLLING_ONLY", "webhook":false, "p":old_synced,
            "r":replacement, "reason":"non_fast_forward",
            "durable":true, "svn_revision_before_after":before.svn_rev,
            "remote_tree_before_after":before.remote_tree,
            "watermark_before_after":before.watermark,
            "mapping_count_before_after":before.mapping_count
        })
    );
}

/// Polling detects a rewrite of pending remote history: P→R still fast-forwards
/// from the handled checkpoint, but the prior observed tip O is no longer an
/// ancestor of fresh R.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_observed_remote_rewrite_polling() {
    let repo_id = unique_pair_id("r09-o-rewrite");
    let fixture = QualifiedPair::new_with_repo_id(&repo_id).await;
    let old_synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let pending =
        fixture.developer_commit("feature.txt", "pending version\n", "Pending remote commit");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    git_cli(
        &fixture.bridge,
        &[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/reposync/inspection/incoming",
        ],
    );
    assert_eq!(
        git_output(
            &fixture.bridge,
            &["rev-parse", "refs/reposync/inspection/incoming"],
        ),
        pending,
        "prior observed remote tip must be seeded before rewrite"
    );
    git_cli(&fixture.developer, &["reset", "--hard", &old_synced]);
    fixture.developer_commit(
        "feature.txt",
        "rewritten pending\n",
        "Force-pushed pending rewrite",
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    let replacement = get_head_sha(&fixture.developer);
    assert_ne!(replacement, pending);
    let before = fixture.snapshot().await;
    assert_pair_blocked_without_damage(&fixture, "observed_remote_rewrite").await;
    let block = history_block_json(&fixture);
    assert_eq!(block["state"], "reconciliation_required");
    assert_eq!(block["durable"], true);
    assert_eq!(block["p_handled"], old_synced);
    assert_eq!(block["o_prior_observed"], pending);
    assert_eq!(block["r_fresh_remote"], replacement);
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_OBSERVED_REMOTE_REWRITE",
            "webhook":false,
            "p":old_synced,
            "o":pending,
            "r":replacement,
            "reason":"observed_remote_rewrite",
            "durable":true,
            "p_to_r_fast_forward":true,
            "svn_revision_before_after":before.svn_rev,
            "watermark_before_after":before.watermark,
            "mapping_count_before_after":before.mapping_count
        })
    );
}

/// Durable observed-remote rewrite blocks survive restart after the live remote
/// is restored to a linear fast-forward from the handled checkpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_observed_remote_rewrite_durable_restart() {
    let repo_id = unique_pair_id("r09-o-durable");
    let fixture = QualifiedPair::new_with_repo_id(&repo_id).await;
    let old_synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let pending =
        fixture.developer_commit("feature.txt", "pending version\n", "Pending remote commit");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    git_cli(
        &fixture.bridge,
        &[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/reposync/inspection/incoming",
        ],
    );
    git_cli(&fixture.developer, &["reset", "--hard", &old_synced]);
    fixture.developer_commit(
        "feature.txt",
        "rewritten pending\n",
        "Force-pushed pending rewrite",
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    let rewritten = get_head_sha(&fixture.developer);
    assert_pair_blocked_without_damage(&fixture, "observed_remote_rewrite").await;
    let blocked_record = history_block_json(&fixture);
    assert_eq!(blocked_record["p_handled"], old_synced);
    assert_eq!(blocked_record["o_prior_observed"], pending);
    assert_eq!(blocked_record["r_fresh_remote"], rewritten);
    assert_eq!(blocked_record["durable"], true);
    let quarantined = fixture.snapshot().await;

    git_cli(&fixture.developer, &["reset", "--hard", &old_synced]);
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        old_synced,
        "live remote restored to the handled checkpoint"
    );
    retarget_bridge_remote_observation(&fixture.bridge, &old_synced, "main");

    let restarted = reopen_pair(&fixture);
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "observed_remote_rewrite"
        ),
        "restored linear remote must still be refused from the durable block: {result:?}"
    );
    assert_eq!(fixture.snapshot().await.svn_rev, quarantined.svn_rev);
    assert_eq!(fixture.snapshot().await.watermark, quarantined.watermark);
    assert_eq!(
        fixture.snapshot().await.mapping_count,
        quarantined.mapping_count
    );
    let still = history_block_json(&fixture);
    assert_eq!(still["state"], "reconciliation_required");
    assert_eq!(still["r_fresh_remote"], rewritten);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_OBSERVED_REMOTE_REWRITE_DURABLE",
            "p":old_synced,
            "blocked_o":pending,
            "blocked_r":rewritten,
            "restored_remote":old_synced,
            "reason":"observed_remote_rewrite",
            "durable":true,
            "restart_without_live_rewrite":true,
            "svn_revision_before_after":quarantined.svn_rev,
            "watermark_before_after":quarantined.watermark,
            "mapping_count_before_after":quarantined.mapping_count
        })
    );
}

/// Durable quarantine must survive restart after the live remote is restored
/// to the original handled SHA. Inspection/tracking refs are retargeted to the
/// restored tip so live Git would admit; the durable block must still refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_durable_block_survives_restored_remote() {
    let repo_id = unique_pair_id("r09-durable");
    let fixture = QualifiedPair::new_with_repo_id(&repo_id).await;
    let old_synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    git_cli(
        &fixture.developer,
        &["reset", "--hard", &fixture.imported_base],
    );
    fixture.developer_commit(
        "feature.txt",
        "equal looking rewrite\n",
        "Different provenance",
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    let rewritten = get_head_sha(&fixture.developer);
    assert_ne!(rewritten, old_synced);
    assert_pair_blocked_without_damage(&fixture, "non_fast_forward").await;
    let blocked_record = history_block_json(&fixture);
    assert_eq!(blocked_record["p_handled"], old_synced);
    assert_eq!(blocked_record["r_fresh_remote"], rewritten);
    assert_eq!(blocked_record["durable"], true);
    let quarantined = fixture.snapshot().await;

    git_cli(&fixture.developer, &["reset", "--hard", &old_synced]);
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        old_synced,
        "live remote restored to the original handled SHA"
    );
    retarget_bridge_remote_observation(&fixture.bridge, &old_synced, "main");

    let restarted = reopen_pair(&fixture);
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "non_fast_forward"),
        "restored remote must still be refused from the durable block: {result:?}"
    );
    assert_eq!(
        fixture.snapshot().await.svn_rev,
        quarantined.svn_rev,
        "SVN must not advance after restored-looking fetch"
    );
    assert_eq!(fixture.snapshot().await.watermark, quarantined.watermark);
    assert_eq!(
        fixture.snapshot().await.mapping_count,
        quarantined.mapping_count
    );
    assert_eq!(
        git_output(&fixture.bridge, &["rev-parse", "HEAD"]),
        quarantined.bridge_sha,
        "bridge must not reset after restored remote"
    );
    let still = history_block_json(&fixture);
    assert_eq!(still["state"], "reconciliation_required");
    assert_eq!(still["p_handled"], old_synced);
    assert_eq!(
        still["r_fresh_remote"], rewritten,
        "original rewritten R must be retained; a later identical fetch is not new authority"
    );
    assert_eq!(
        restarted
            .db()
            .get_repository(&fixture.repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required"
    );
    assert_eq!(
        restarted.get_status().unwrap().state,
        SyncState::ReconciliationRequired
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_DURABLE_BLOCK", "p":old_synced, "blocked_r":rewritten,
            "restored_remote":old_synced, "live_remote_matches_p":true,
            "reason":"non_fast_forward", "durable":true,
            "restart_without_live_rewrite":true,
            "svn_revision_before_after":quarantined.svn_rev,
            "watermark_before_after":quarantined.watermark,
            "mapping_count_before_after":quarantined.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_two_pending_git_commits_sync_once() {
    let fixture = QualifiedPair::new().await;
    let first =
        fixture.developer_commit("feature.txt", "version one\n", "First pending Git commit");
    let second =
        fixture.developer_commit("feature.txt", "version two\n", "Second pending Git commit");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let before = fixture.snapshot().await;
    assert_eq!(before.svn_rev, 2);
    assert_eq!(before.watermark.1, fixture.imported_base);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        stats.git_to_svn_count, 2,
        "both pending commits must replay"
    );
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    let after_rev = svn.info().await.unwrap().latest_rev;
    assert_eq!(after_rev, before.svn_rev + 2);
    for (revision, content, sha) in [
        (before.svn_rev + 1, "version one\n", &first),
        (after_rev, "version two\n", &second),
    ] {
        let exported = fixture.tmp.path().join(format!("accepted-{revision}"));
        svn.export("", revision, &exported).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(exported.join("feature.txt")).unwrap(),
            content
        );
        assert_eq!(
            std::fs::read_to_string(exported.join("origin.txt")).unwrap(),
            "SVN origin\n"
        );
        let mapped: i64 = fixture.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND svn_rev = ?1 AND git_sha = ?2",
            rusqlite::params![revision, sha], |row| row.get(0)).unwrap();
        assert_eq!(
            mapped, 1,
            "each intermediate revision needs its own mapping"
        );
    }
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.1, second);
    assert_eq!(after.bridge_sha, second);
    assert_eq!(after.remote_sha, second);
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.git_to_svn_count, repeat.svn_to_git_count), (0, 0));
    assert_eq!(
        fixture.snapshot().await,
        after,
        "unchanged run must not emit revisions or mappings"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case": "R01_LINEAR", "p_before": before.watermark.1,
            "r": second, "first_git": first, "svn_before": before.svn_rev,
            "svn_after": after_rev, "first_svn": before.svn_rev + 1,
            "mapping_before": before.mapping_count, "mapping_after": after.mapping_count,
            "bridge_before": before.bridge_sha, "bridge_after": after.bridge_sha,
            "remote_tree_before": before.remote_tree, "remote_tree_after": after.remote_tree,
            "repeat_noop": true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_alternating_directional_cursors_survive_restart() {
    let fixture = QualifiedPair::new().await;
    let git_sha = fixture.developer_commit("config", "from Git\n", "First direction");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().1,
        git_sha
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(git_sha.clone())
    );

    let svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "Second direction\n",
        "Second direction",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted = get_head_sha(&fixture.bridge);
    assert_ne!(emitted, git_sha);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (svn_rev, emitted.clone())
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(git_sha.clone())
    );
    let mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND svn_rev = ?1 AND git_sha = ?2 AND status = 'applied'",
        rusqlite::params![svn_rev, emitted], |row| row.get(0)).unwrap();
    assert_eq!(mapped, 1);

    let db = Database::new(&fixture.db_path).unwrap();
    db.initialize().unwrap();
    let mut restarted = SyncEngine::new(
        fixture.engine.config().clone(),
        db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    restarted.set_repo_id("pair".into());
    let repeat = restarted.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    git_cli(&fixture.developer, &["pull", "--ff-only", "origin", "main"]);
    let further_git = fixture.developer_commit("config", "further Git\n", "Further Git direction");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    assert_eq!(
        restarted.db().get_repo_watermark("pair").unwrap().1,
        further_git
    );
    assert_eq!(
        inbound_git_sha_kv(restarted.db(), "pair"),
        Some(further_git.clone())
    );
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("config")).unwrap(),
        "further Git\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("origin.txt")).unwrap(),
        "Second direction\n"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_ALTERNATING_DUAL_CURSOR", "git_handled":git_sha,
            "svn_emitted":emitted, "svn_revision":svn_rev,
            "legacy_copy":inbound_git_sha_kv(fixture.engine.db(), "pair"),
            "restarted_noop":true, "further_git":further_git, "mapped":mapped
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_pending_both_directions_after_legacy_split() {
    let fixture = QualifiedPair::new().await;
    let handled = fixture.developer_commit("config", "first Git\n", "Handled Git direction");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let emitted_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "prior SVN\n",
        "Prior SVN direction",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted_sha = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().1,
        emitted_sha
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(handled.clone())
    );

    git_cli(&fixture.developer, &["pull", "--ff-only", "origin", "main"]);
    let pending_git = fixture.developer_commit("config", "pending Git\n", "Pending Git direction");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let pending_svn = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "pending SVN\n",
        "Pending SVN direction",
    );
    assert_eq!(pending_svn, emitted_rev + 1);
    let before_mapping = fixture.engine.db().count_sync_records().unwrap();
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 1));
    let after_mapping = fixture.engine.db().count_sync_records().unwrap();
    assert_eq!(after_mapping, before_mapping + 2);
    let git_mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND git_sha = ?1 AND status = 'applied'",
        [&pending_git], |row| row.get(0)).unwrap();
    let svn_mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND svn_rev = ?1 AND status = 'applied'",
        [pending_svn], |row| row.get(0)).unwrap();
    assert_eq!((git_mapped, svn_mapped), (1, 1));
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("config")).unwrap(),
        "pending Git\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("origin.txt")).unwrap(),
        "pending SVN\n"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_PENDING_BOTH_DIRECTIONS", "handled_git":handled,
            "prior_emitted":emitted_sha, "pending_git":pending_git,
            "pending_svn":pending_svn, "git_mapping":git_mapped,
            "svn_mapping":svn_mapped, "mapping_before":before_mapping,
            "mapping_after":after_mapping
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_legacy_stale_copy_requires_mapped_transition() {
    let fixture = QualifiedPair::new().await;
    // Reproduce the pinned legacy writers with actual engine operations:
    // Git->SVN stores the handled Git SHA in both copies, then SVN->Git
    // advances only the repository column to its emitted Git SHA.
    let handled = fixture.developer_commit("config", "legacy Git\n", "Legacy handled Git");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let revision = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "legacy SVN\n",
        "Legacy emitted SVN",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (revision, emitted.clone())
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(handled.clone())
    );
    let before = fixture.snapshot().await;
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.git_to_svn_count, repeat.svn_to_git_count), (0, 0));
    assert_eq!(fixture.snapshot().await, before);
    clear_inbound_git_sha_kv(fixture.engine.db(), "pair");
    let missing_kv = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (missing_kv.git_to_svn_count, missing_kv.svn_to_git_count),
        (0, 0)
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (revision, emitted.clone())
    );
    assert_eq!(inbound_git_sha_kv(fixture.engine.db(), "pair"), None);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_LEGACY_STALE_COPY", "handled_git":handled,
            "emitted_git":emitted, "svn_revision":revision,
            "reconciled_without_new_mapping":true, "missing_kv_reconciled":true
        })
    );
}

#[cfg(feature = "reliability-fixture")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_old_import_cursor_survives_svn_only_poll_and_upgrade() {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct MemberSeal {
        kind: String,
        mode: u32,
        bytes: u64,
        sha256: String,
    }

    fn unix_mode(meta: &std::fs::Metadata) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            meta.mode()
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            panic!("R01 member modes require Unix metadata");
        }
    }

    fn seal_tree(root: &Path) -> BTreeMap<String, MemberSeal> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, MemberSeal>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap())
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                assert!(
                    !rel.is_empty()
                        && !rel.starts_with('/')
                        && Path::new(&rel)
                            .components()
                            .all(|component| matches!(component, std::path::Component::Normal(_))),
                    "unsafe member {rel}"
                );
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let mode = unix_mode(&meta);
                let file_type = meta.file_type();
                if file_type.is_symlink() {
                    let target = std::fs::read_link(&path).unwrap();
                    let encoded = target.to_string_lossy();
                    out.insert(
                        rel,
                        MemberSeal {
                            kind: "symlink".into(),
                            mode,
                            bytes: encoded.len() as u64,
                            sha256: hex::encode(sha2::Sha256::digest(encoded.as_bytes())),
                        },
                    );
                } else if file_type.is_dir() {
                    out.insert(
                        rel.clone(),
                        MemberSeal {
                            kind: "dir".into(),
                            mode,
                            bytes: 0,
                            sha256: hex::encode(sha2::Sha256::digest(b"")),
                        },
                    );
                    walk(root, &path, out);
                } else if file_type.is_file() {
                    let bytes = std::fs::read(&path).unwrap();
                    out.insert(
                        rel,
                        MemberSeal {
                            kind: "file".into(),
                            mode,
                            bytes: bytes.len() as u64,
                            sha256: hex::encode(sha2::Sha256::digest(&bytes)),
                        },
                    );
                } else {
                    panic!("unexpected fixture member {rel}");
                }
            }
        }
        let mut sealed = BTreeMap::new();
        walk(root, root, &mut sealed);
        assert!(!sealed.is_empty(), "sealed fixture tree is empty");
        sealed
    }

    fn verify_tree(root: &Path, sealed: &BTreeMap<String, MemberSeal>) {
        let actual = seal_tree(root);
        assert_eq!(
            &actual,
            sealed,
            "fixture tree drifted at {}",
            root.display()
        );
    }

    const R01_QUIESCENT_READ_ONLY_SHM_SHA256: &str =
        "fd4c9fda9cd3f9ae7c962b0ddf37232294d55580e1aa165aa06129b8549389eb";
    const R01_EMPTY_SHA256: &str =
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    struct R01SidecarProbe {
        mode: u32,
        shm: Vec<u8>,
        wal: Vec<u8>,
        evidence: serde_json::Value,
    }

    fn r01_sha256(bytes: &[u8]) -> String {
        hex::encode(sha2::Sha256::digest(bytes))
    }

    fn r01_regular_sidecar(path: &Path) -> (u32, Vec<u8>) {
        let meta = std::fs::symlink_metadata(path).unwrap_or_else(|error| {
            panic!(
                "unsupported host: missing sqlite sidecar {}: {error}",
                path.display()
            )
        });
        assert!(
            meta.file_type().is_file(),
            "unsupported host: sqlite sidecar {} is not a regular file",
            path.display()
        );
        let bytes = std::fs::read(path).unwrap_or_else(|error| {
            panic!(
                "unsupported host: unreadable sqlite sidecar {}: {error}",
                path.display()
            )
        });
        (unix_mode(&meta), bytes)
    }

    fn r01_openoptions_0644_mode() -> u32 {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("openoptions-0644");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
            .unwrap();
        unix_mode(&std::fs::symlink_metadata(&path).unwrap())
    }

    fn r01_sqlite3_cli_agreement(
        native_mode: u32,
        shm_sha: &str,
        wal_sha: &str,
    ) -> serde_json::Value {
        let version = match Command::new("sqlite3").arg("-version").output() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return serde_json::json!({
                    "present": false,
                    "agreement": null
                });
            }
            Err(error) => panic!("unsupported host: sqlite3 could not start: {error}"),
            Ok(output) if !output.status.success() => panic!(
                "unsupported host: sqlite3 -version failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
        };
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("reposync.db");
        let setup = Command::new("sqlite3")
            .arg(&db)
            .arg(
                "PRAGMA journal_mode=WAL; PRAGMA user_version=12; PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .output()
            .unwrap_or_else(|error| {
                panic!("unsupported host: sqlite3 setup failed to start: {error}")
            });
        assert!(
            setup.status.success(),
            "unsupported host: sqlite3 setup failed: {}",
            String::from_utf8_lossy(&setup.stderr)
        );
        let opened = Command::new("sqlite3")
            .arg(format!("file:{}?mode=ro", db.display()))
            .arg("PRAGMA user_version;")
            .output()
            .unwrap_or_else(|error| {
                panic!("unsupported host: sqlite3 read-only open failed to start: {error}")
            });
        assert!(
            opened.status.success(),
            "unsupported host: sqlite3 read-only open failed: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        let (shm_mode, shm) = r01_regular_sidecar(&dir.path().join("reposync.db-shm"));
        let (wal_mode, wal) = r01_regular_sidecar(&dir.path().join("reposync.db-wal"));
        assert_eq!(
            (
                shm_mode,
                wal_mode,
                r01_sha256(&shm).as_str(),
                r01_sha256(&wal).as_str()
            ),
            (native_mode, native_mode, shm_sha, wal_sha),
            "installed sqlite3 sidecar mode or image differs from in-process SQLite"
        );
        serde_json::json!({
            "present": true,
            "version": version,
            "agreement": true
        })
    }

    // The expected sidecar mode is the st_mode of regular files created by the
    // in-process library when it read-only opens an owned WAL database. An
    // OpenOptions 0644 file only records the process umask; it is not the authority.
    fn r01_probe_native_sqlite_sidecars() -> R01SidecarProbe {
        let dir = TempDir::new().expect("owned sqlite probe directory");
        let db_path = dir.path().join("reposync.db");
        let created = Database::new(&db_path).unwrap_or_else(|error| {
            panic!("unsupported host: native database creation failed: {error}")
        });
        drop(created);
        let shm_path = dir.path().join("reposync.db-shm");
        let wal_path = dir.path().join("reposync.db-wal");
        if shm_path.exists() != wal_path.exists() {
            panic!("unsupported host: native sqlite left only one sidecar");
        }
        if !shm_path.exists() {
            let opened = Database::open_existing_read_only(&db_path).unwrap_or_else(|error| {
                panic!("unsupported host: native read-only open failed: {error}")
            });
            let journal: String = opened
                .conn()
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap_or_else(|error| {
                    panic!("unsupported host: native journal_mode failed: {error}")
                });
            assert!(
                journal.eq_ignore_ascii_case("wal"),
                "unsupported host: native probe journal is {journal}"
            );
            drop(opened);
        }
        let (shm_mode, shm) = r01_regular_sidecar(&shm_path);
        let (wal_mode, wal) = r01_regular_sidecar(&wal_path);
        assert_eq!(
            shm_mode, wal_mode,
            "native sqlite sidecars have different modes"
        );
        let shm_sha = r01_sha256(&shm);
        let wal_sha = r01_sha256(&wal);
        assert_eq!(
            (shm.len(), shm_sha.as_str(), wal.len(), wal_sha.as_str()),
            (
                32_768,
                R01_QUIESCENT_READ_ONLY_SHM_SHA256,
                0,
                R01_EMPTY_SHA256
            ),
            "unsupported host: native sqlite did not reproduce the quiescent sidecar image"
        );
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let mapped: Vec<&str> = maps
            .lines()
            .filter(|line| line.contains("libsqlite3"))
            .collect();
        let evidence = serde_json::json!({
            "authority": "in-process read-only open of an owned WAL database",
            "observed_mode": shm_mode,
            "shm_bytes": shm.len(),
            "shm_sha256": shm_sha,
            "wal_bytes": wal.len(),
            "wal_sha256": wal_sha,
            "quiescent_image_reproduced": true,
            "sqlite3_cli": r01_sqlite3_cli_agreement(shm_mode, &shm_sha, &wal_sha),
            "process_libsqlite_maps": mapped,
            "process_libsqlite_observed": !mapped.is_empty(),
            "openoptions_0644_st_mode": r01_openoptions_0644_mode(),
            "openoptions_0644_is_authority": false,
            "cross_host_mode_constant": false
        });
        R01SidecarProbe {
            mode: shm_mode,
            shm,
            wal,
            evidence,
        }
    }

    // Read-only inspection can leave an empty WAL and its untouched index after
    // close. This admits only that pair on the candidate copy. verify_tree stays
    // exact for every pristine master and negative copy.
    fn verify_post_probe_tree(
        root: &Path,
        sealed: &BTreeMap<String, MemberSeal>,
    ) -> serde_json::Value {
        let mut actual = seal_tree(root);
        let extras: Vec<&str> = actual
            .keys()
            .filter(|key| !sealed.contains_key(key.as_str()))
            .map(|key| key.as_str())
            .collect();
        if extras.is_empty() {
            assert_eq!(
                &actual,
                sealed,
                "fixture tree drifted at {}",
                root.display()
            );
            return serde_json::json!({
                "phase": "after_qualifier_child_exit",
                "additions": [],
                "sidecar_mode_provenance": r01_probe_native_sqlite_sidecars().evidence
            });
        }
        assert_eq!(
            extras,
            ["reposync.db-shm", "reposync.db-wal"],
            "fixture tree gained unexpected members at {}",
            root.display()
        );
        let probe = r01_probe_native_sqlite_sidecars();
        let created_mode = probe.mode;
        let shm = &actual["reposync.db-shm"];
        let wal = &actual["reposync.db-wal"];
        for (member, bytes, sha) in [
            (shm, 32_768, R01_QUIESCENT_READ_ONLY_SHM_SHA256),
            (wal, 0, R01_EMPTY_SHA256),
        ] {
            assert_eq!(member.kind, "file", "SQLite sidecar is not a regular file");
            assert_eq!(
                member.mode, created_mode,
                "SQLite sidecar mode {:o} is not the file-creation mode {:o}",
                member.mode, created_mode
            );
            assert_eq!(
                (member.bytes, member.sha256.as_str()),
                (bytes, sha),
                "SQLite sidecar is not the quiescent read-only image"
            );
        }
        let additions = serde_json::json!([
            {
                "path": "reposync.db-shm",
                "kind": shm.kind,
                "mode": shm.mode,
                "bytes": shm.bytes,
                "sha256": shm.sha256,
            },
            {
                "path": "reposync.db-wal",
                "kind": wal.kind,
                "mode": wal.mode,
                "bytes": wal.bytes,
                "sha256": wal.sha256,
            }
        ]);
        actual.remove("reposync.db-shm");
        actual.remove("reposync.db-wal");
        assert_eq!(
            &actual,
            sealed,
            "fixture tree drifted at {}",
            root.display()
        );
        serde_json::json!({
            "phase": "after_qualifier_child_exit",
            "probe_that_created_sidecars": "not identified",
            "sidecar_mode_provenance": probe.evidence,
            "additions": additions
        })
    }

    fn r01_write_mode(path: &Path, bytes: &[u8], mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777)).unwrap();
        assert_eq!(
            unix_mode(&std::fs::symlink_metadata(path).unwrap()),
            mode,
            "owned file {} did not keep mode {mode:o}",
            path.display()
        );
    }

    fn r01_caught_refusal(check: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let refused = std::panic::catch_unwind(check);
        std::panic::set_hook(previous);
        let payload = match refused {
            Err(payload) => payload,
            Ok(()) => panic!("validator accepted a mutation it must refuse"),
        };
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_string())
            })
            .unwrap_or_default()
    }

    fn r01_expect_post_probe_refusal(
        label: &str,
        expected: &str,
        root: &Path,
        sealed: &BTreeMap<String, MemberSeal>,
    ) {
        let root = root.to_path_buf();
        let sealed = sealed.clone();
        let message = r01_caught_refusal(std::panic::AssertUnwindSafe(|| {
            verify_post_probe_tree(&root, &sealed);
        }));
        assert!(
            message.contains(expected),
            "{label} refused without `{expected}`: {message}"
        );
    }

    fn r01_owned_original(mode: u32) -> (TempDir, BTreeMap<String, MemberSeal>) {
        let dir = TempDir::new().unwrap();
        r01_write_mode(&dir.path().join("reposync.db"), b"original-db", mode);
        let sealed = seal_tree(dir.path());
        (dir, sealed)
    }

    fn r01_add_quiescent_pair(dir: &Path, probe: &R01SidecarProbe) {
        r01_write_mode(&dir.join("reposync.db-shm"), &probe.shm, probe.mode);
        r01_write_mode(&dir.join("reposync.db-wal"), &probe.wal, probe.mode);
    }

    fn r01_prove_post_probe_tree_discriminates() -> serde_json::Value {
        let probe = r01_probe_native_sqlite_sidecars();
        let wrong_mode = if (probe.mode & 0o777) == 0o644 {
            (probe.mode & !0o777) | 0o600
        } else {
            (probe.mode & !0o777) | 0o644
        };
        assert_ne!(
            wrong_mode, probe.mode,
            "could not choose a distinct sidecar mode"
        );

        let (plain, plain_seal) = r01_owned_original(probe.mode);
        let accepted = verify_post_probe_tree(plain.path(), &plain_seal);
        assert_eq!(accepted["additions"], serde_json::json!([]));
        assert_eq!(accepted["phase"], "after_qualifier_child_exit");

        let (good, good_seal) = r01_owned_original(probe.mode);
        r01_add_quiescent_pair(good.path(), &probe);
        let pair = verify_post_probe_tree(good.path(), &good_seal);
        assert_eq!(pair["probe_that_created_sidecars"], "not identified");
        assert_eq!(pair["additions"][0]["sha256"], probe.evidence["shm_sha256"]);
        assert_eq!(pair["additions"][1]["sha256"], probe.evidence["wal_sha256"]);
        assert_eq!(
            pair["additions"][0]["mode"].as_u64(),
            Some(u64::from(probe.mode))
        );
        assert_eq!(
            pair["additions"][1]["mode"].as_u64(),
            Some(u64::from(probe.mode))
        );
        let strict = r01_caught_refusal(std::panic::AssertUnwindSafe(|| {
            verify_tree(good.path(), &good_seal);
        }));
        assert!(
            strict.contains("fixture tree drifted"),
            "strict verify_tree refused without the exact-tree failure: {strict}"
        );

        let (changed, changed_seal) = r01_owned_original(probe.mode);
        r01_add_quiescent_pair(changed.path(), &probe);
        r01_write_mode(
            &changed.path().join("reposync.db"),
            b"changed-original",
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "changed original bytes",
            "fixture tree drifted",
            changed.path(),
            &changed_seal,
        );

        let (restyled, restyled_seal) = r01_owned_original(probe.mode);
        r01_add_quiescent_pair(restyled.path(), &probe);
        r01_write_mode(
            &restyled.path().join("reposync.db"),
            b"original-db",
            wrong_mode,
        );
        r01_expect_post_probe_refusal(
            "changed original mode",
            "fixture tree drifted",
            restyled.path(),
            &restyled_seal,
        );

        let (extra, extra_seal) = r01_owned_original(probe.mode);
        r01_write_mode(&extra.path().join("notes.txt"), b"unrelated", probe.mode);
        r01_expect_post_probe_refusal(
            "unrelated extra member",
            "unexpected members",
            extra.path(),
            &extra_seal,
        );

        let (mixed, mixed_seal) = r01_owned_original(probe.mode);
        r01_add_quiescent_pair(mixed.path(), &probe);
        r01_write_mode(&mixed.path().join("notes.txt"), b"unrelated", probe.mode);
        r01_expect_post_probe_refusal(
            "admitted pair plus unrelated member",
            "unexpected members",
            mixed.path(),
            &mixed_seal,
        );

        let (shm_only, shm_seal) = r01_owned_original(probe.mode);
        r01_write_mode(
            &shm_only.path().join("reposync.db-shm"),
            &probe.shm,
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "shm without wal",
            "unexpected members",
            shm_only.path(),
            &shm_seal,
        );

        let (wal_only, wal_seal) = r01_owned_original(probe.mode);
        r01_write_mode(
            &wal_only.path().join("reposync.db-wal"),
            &probe.wal,
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "wal without shm",
            "unexpected members",
            wal_only.path(),
            &wal_seal,
        );

        let (dirty, dirty_seal) = r01_owned_original(probe.mode);
        r01_write_mode(
            &dirty.path().join("reposync.db-shm"),
            &probe.shm,
            probe.mode,
        );
        r01_write_mode(
            &dirty.path().join("reposync.db-wal"),
            b"not-empty",
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "nonempty wal",
            "not the quiescent",
            dirty.path(),
            &dirty_seal,
        );

        let (bad_shm, bad_shm_seal) = r01_owned_original(probe.mode);
        r01_write_mode(
            &bad_shm.path().join("reposync.db-shm"),
            &vec![0x5a; 32_768],
            probe.mode,
        );
        r01_write_mode(
            &bad_shm.path().join("reposync.db-wal"),
            &probe.wal,
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "wrong shm digest",
            "not the quiescent",
            bad_shm.path(),
            &bad_shm_seal,
        );

        let (linked, linked_seal) = r01_owned_original(probe.mode);
        std::os::unix::fs::symlink("reposync.db", linked.path().join("reposync.db-shm")).unwrap();
        let target = std::fs::read_link(linked.path().join("reposync.db-shm")).unwrap();
        assert!(
            target.is_relative()
                && !target
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir)),
            "sidecar symlink must stay inside the owned root"
        );
        r01_write_mode(
            &linked.path().join("reposync.db-wal"),
            &probe.wal,
            probe.mode,
        );
        r01_expect_post_probe_refusal(
            "symlink sidecar",
            "not a regular file",
            linked.path(),
            &linked_seal,
        );

        let (bad_mode, bad_mode_seal) = r01_owned_original(probe.mode);
        r01_write_mode(
            &bad_mode.path().join("reposync.db-shm"),
            &probe.shm,
            wrong_mode,
        );
        r01_write_mode(
            &bad_mode.path().join("reposync.db-wal"),
            &probe.wal,
            wrong_mode,
        );
        r01_expect_post_probe_refusal(
            "wrong sidecar mode",
            "not the file-creation mode",
            bad_mode.path(),
            &bad_mode_seal,
        );

        serde_json::json!({
            "accepted": ["no_additions", "quiescent_pair"],
            "refused": [
                "strict_verify_tree_sidecar",
                "changed_original_bytes",
                "changed_original_mode",
                "unrelated_extra_member",
                "admitted_pair_plus_unrelated_member",
                "shm_without_wal",
                "wal_without_shm",
                "nonempty_wal",
                "wrong_shm_digest",
                "symlink_sidecar",
                "wrong_sidecar_mode"
            ],
            "provenance": probe.evidence
        })
    }

    fn copy_owned_tree(from: &Path, to: &Path) {
        assert!(from.is_dir(), "{}", from.display());
        assert!(!to.exists(), "refusing to overwrite {}", to.display());
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let status = Command::new("cp")
            .args(["-a", from.to_str().unwrap(), to.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(
            status.success(),
            "cp {} -> {}",
            from.display(),
            to.display()
        );
    }

    fn svnlook_uuid(repo: &Path) -> String {
        let output = Command::new("svnlook")
            .args(["uuid", repo.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn svn_youngest(repo: &Path) -> String {
        let output = Command::new("svnlook")
            .args(["youngest", repo.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn svnlook_cat(repo: &Path, revision: &str) -> Vec<u8> {
        let output = Command::new("svnlook")
            .args([
                "cat",
                "-r",
                revision,
                repo.to_str().unwrap(),
                "trunk/origin.txt",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn assert_no_uuid_authority(db: &Database) {
        let key = reposync_core::db::lineage_checkpoints::independently_established_svn_uuid_kv_key(
            "pair",
        );
        assert!(
            db.get_state(&key).unwrap().is_none(),
            "old DB already has an independently established SVN UUID key"
        );
        assert!(
            db.get_state("import_operation_v1:latest:pair")
                .unwrap()
                .is_none(),
            "old DB already has an import snapshot pin"
        );
        assert!(
            reposync_core::db::lineage_checkpoints::independently_established_svn_uuid(
                &db.conn(),
                "pair",
            )
            .unwrap()
            .is_none(),
            "old DB already has SVN UUID authority"
        );
    }

    fn applied_maps(db: &Database) -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND status = 'applied'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn resolved_canonical(db: &Database) -> i64 {
        match db.conn().query_row(
            "SELECT COUNT(*) FROM canonical_mapping_outcomes WHERE outcome = 'applied_and_verified'",
            [],
            |row| row.get(0),
        ) {
            Ok(count) => count,
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("no such table"),
                    "canonical outcome query failed: {text}"
                );
                0
            }
        }
    }

    fn creation_witness_is_immutable(path: &Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mode = std::fs::metadata(path)
                .map_err(|error| error.to_string())?
                .mode();
            if mode & 0o222 != 0 {
                return Err(format!("creation witness mode {mode:o} is writable"));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err("creation witness immutability requires Unix metadata".into())
        }
    }

    fn accept_pre_effect_witness(
        evidence: &serde_json::Value,
        old_root: &Path,
        live_svn: &Path,
        bare: &Path,
        generator: &str,
    ) -> Result<String, String> {
        fn text<'a>(value: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|item| !item.is_empty())
                .ok_or_else(|| format!("missing {key}"))
        }
        fn flag(value: &serde_json::Value, key: &str) -> Result<bool, String> {
            value
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(|| format!("missing {key}"))
        }
        let binary = std::fs::read(generator).map_err(|error| error.to_string())?;
        if binary.is_empty() {
            return Err("old generator binary is empty".into());
        }
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/legacy_import_generator.rs")
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let adapter_text = std::fs::read_to_string(&adapter).map_err(|error| error.to_string())?;
        for marker in [
            "qualification-adapter",
            "qualification_driver_pre_effect_svn_uuid",
            "not_old_production_emission",
            "87379741779a6259f7eeb52a68cc6f061174e5ef",
            "fn generate_legacy_import",
        ] {
            if !adapter_text.contains(marker) {
                return Err(format!("adapter source missing {marker}"));
            }
        }
        if text(evidence, "generator_code")? != "87379741779a6259f7eeb52a68cc6f061174e5ef" {
            return Err("generator_code is not the pinned old production".into());
        }
        let version = evidence
            .get("qualification_driver_witness_version")
            .and_then(serde_json::Value::as_u64)
            .ok_or("missing qualification_driver_witness_version")?;
        if version != 1 {
            return Err("witness version is not the qualification-driver v1".into());
        }
        if text(evidence, "qualification_driver_attribution")? != "qualification-adapter" {
            return Err("witness is not attributed to the qualification adapter".into());
        }
        if !flag(evidence, "qualification_driver_not_old_production_emission")? {
            return Err("witness claims to be old production emission".into());
        }
        if !flag(evidence, "qualification_driver_observed_before_old_import")? {
            return Err("witness was not observed before old import".into());
        }
        if !flag(
            evidence,
            "qualification_driver_uuid_unchanged_through_completion",
        )? {
            return Err("witness UUID changed through old completion".into());
        }
        let witnessed = text(evidence, "qualification_driver_pre_effect_svn_uuid")?;
        if witnessed.len() != 36
            || witnessed != text(evidence, "qualification_driver_completed_svn_uuid")?
        {
            return Err("pre-effect and completed witness UUIDs differ".into());
        }
        if text(evidence, "qualification_driver_repo_id")? != "pair" {
            return Err("witness repo id is not the original pair".into());
        }
        if text(evidence, "qualification_driver_git_ref")? != "refs/heads/main" {
            return Err("witness git ref is not refs/heads/main".into());
        }
        let completed_sha = text(evidence, "qualification_driver_completed_sha")?;
        if completed_sha.len() != 40 || completed_sha != text(evidence, "imported_git")? {
            return Err("witness completed SHA does not match imported git".into());
        }
        let live_path = live_svn.canonicalize().map_err(|error| error.to_string())?;
        if Path::new(text(evidence, "qualification_driver_source_path")?) != live_path {
            return Err("witness source path is not the live fixture SVN".into());
        }
        let trunk = format!("file://{}/trunk", live_svn.display());
        if text(evidence, "qualification_driver_trunk_url")? != trunk {
            return Err("witness trunk URL is not the live fixture trunk".into());
        }
        let bare_path = bare.canonicalize().map_err(|error| error.to_string())?;
        if Path::new(text(evidence, "qualification_driver_git_target")?) != bare_path {
            return Err("witness git target is not the old bare repository".into());
        }
        if git_output(bare, &["rev-parse", "refs/heads/main"]) != completed_sha {
            return Err("bare ref does not match the witnessed completed SHA".into());
        }
        let creation = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(old_root.join("qualification-driver-creation-witness.json"))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let pre_effect = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(old_root.join("qualification-driver-pre-effect-witness.json"))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let completion = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(old_root.join("qualification-driver-completion-witness.json"))
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        creation_witness_is_immutable(
            &old_root.join("qualification-driver-creation-witness.json"),
        )?;
        if text(&creation, "svn_uuid")? != witnessed
            || text(&creation, "attribution")? != "qualification-adapter"
            || !flag(&creation, "not_old_production_emission")?
            || !flag(&creation, "observed_before_trunk_history_and_import")?
        {
            return Err("creation witness does not match the pre-effect UUID".into());
        }
        if text(&pre_effect, "svn_uuid")? != witnessed
            || text(&pre_effect, "creation_svn_uuid")? != witnessed
            || !flag(&pre_effect, "observed_before_old_import")?
            || text(&pre_effect, "repo_id")? != "pair"
            || text(&pre_effect, "git_ref")? != "refs/heads/main"
            || text(&pre_effect, "trunk_url")? != trunk
            || text(&pre_effect, "native_svn_info_url")? != trunk
        {
            return Err("pre-effect witness file does not match the receipt".into());
        }
        if text(&completion, "completed_svn_uuid")? != witnessed
            || text(&completion, "pre_effect_svn_uuid")? != witnessed
            || !flag(&completion, "unchanged_through_old_completion")?
            || text(&completion, "completed_sha")? != completed_sha
            || text(&completion, "repo_id")? != "pair"
        {
            return Err("completion witness does not connect the pre-effect observation".into());
        }
        let youngest = svn_youngest(live_svn);
        if text(&pre_effect, "native_youngest_revision")? != youngest
            || evidence
                .get("svn_revision")
                .and_then(serde_json::Value::as_i64)
                != youngest.parse::<i64>().ok()
        {
            return Err("witness revision does not match native youngest".into());
        }
        let live_uuid = svnlook_uuid(live_svn);
        if live_uuid != witnessed {
            return Err(format!(
                "present-day UUID {live_uuid} does not match pre-effect witness {witnessed}"
            ));
        }
        Ok(witnessed.to_string())
    }

    fn stage_replacement_svn(tmp: &Path, live: &Path, origin: &[u8], youngest: &str) {
        assert!(!live.exists(), "{}", live.display());
        let created = Command::new("svnadmin")
            .args(["create", live.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(created.success(), "replacement svnadmin create");
        let url = format!("file://{}", live.display());
        let mkdir = Command::new("svn")
            .args([
                "mkdir",
                &format!("{url}/trunk"),
                "-m",
                "Create trunk",
                "--non-interactive",
            ])
            .status()
            .unwrap();
        assert!(mkdir.success(), "replacement trunk");
        let wc = tmp.join("replacement-wc");
        if wc.exists() {
            std::fs::remove_dir_all(&wc).unwrap();
        }
        let checkout = Command::new("svn")
            .args([
                "checkout",
                &format!("{url}/trunk"),
                wc.to_str().unwrap(),
                "--non-interactive",
            ])
            .status()
            .unwrap();
        assert!(checkout.success(), "replacement checkout");
        std::fs::write(wc.join("origin.txt"), origin).unwrap();
        let add = Command::new("svn")
            .args(["add", wc.join("origin.txt").to_str().unwrap()])
            .status()
            .unwrap();
        assert!(add.success(), "replacement add");
        let commit = Command::new("svn")
            .args([
                "commit",
                wc.to_str().unwrap(),
                "-m",
                "Old import source",
                "--username",
                "fixture",
                "--non-interactive",
            ])
            .status()
            .unwrap();
        assert!(commit.success(), "replacement commit");
        assert_eq!(svn_youngest(live), youngest);
        assert_eq!(svnlook_cat(live, youngest), origin);
        std::fs::remove_dir_all(&wc).unwrap();
    }

    struct HoldProbe<'a> {
        install: &'a Path,
        svn_url: &'a str,
        svn_repo: &'a Path,
        bare: &'a Path,
        old_tip: &'a str,
        reason: &'a str,
        recorded: Option<&'a str>,
        label: &'a str,
    }

    async fn probe_hold(probe: HoldProbe<'_>) {
        let youngest = svn_youngest(probe.svn_repo);
        let bridge = probe.install.join("repos/pair/git-repo");
        let db_path = probe.install.join("reposync.db");
        let db = Database::new(&db_path).unwrap();
        db.initialize().unwrap();
        match probe.recorded {
            None => assert_no_uuid_authority(&db),
            Some(uuid) => {
                assert_ne!(svnlook_uuid(probe.svn_repo), uuid, "{}", probe.label);
                assert_eq!(
                    reposync_core::db::lineage_checkpoints::independently_established_svn_uuid(
                        &db.conn(),
                        "pair",
                    )
                    .unwrap()
                    .as_deref(),
                    Some(uuid),
                    "{}",
                    probe.label
                );
            }
        }
        let watermark = db.get_repo_watermark("pair").unwrap();
        let applied = applied_maps(&db);
        let resolved = resolved_canonical(&db);
        let git_sha = db.get_repository("pair").unwrap().unwrap().last_git_sha;
        drop(db);
        for pass in ["first", "reopen"] {
            let mut config = make_app_config(probe.svn_url, probe.install);
            config.svn.layout = reposync_core::config::SvnLayout::Custom;
            let db = Database::new(&db_path).unwrap();
            let mut engine = SyncEngine::new(
                config,
                db,
                SvnClient::new(probe.svn_url, "", ""),
                GitClient::new(&bridge).unwrap(),
                Arc::new(make_identity_mapper()),
            );
            engine.set_repo_id("pair".into());
            let outcome = engine.run_sync_cycle().await;
            match outcome {
                Err(SyncError::HistoryBlocked { reason, .. }) if reason == probe.reason => {}
                other => panic!("{} {pass} hold: {other:?}", probe.label),
            }
            assert_eq!(
                engine.db().get_repo_watermark("pair").unwrap(),
                watermark,
                "{} {pass} watermark",
                probe.label
            );
            assert_eq!(applied_maps(engine.db()), applied, "{} {pass}", probe.label);
            assert_eq!(
                resolved_canonical(engine.db()),
                resolved,
                "{} {pass} resolved history",
                probe.label
            );
            let recorded =
                reposync_core::db::lineage_checkpoints::independently_established_svn_uuid(
                    &engine.db().conn(),
                    "pair",
                )
                .unwrap();
            assert_eq!(
                recorded.as_deref(),
                probe.recorded,
                "{} {pass} uuid",
                probe.label
            );
            drop(engine);
        }
        assert_eq!(svn_youngest(probe.svn_repo), youngest, "{}", probe.label);
        assert_eq!(
            git_output(probe.bare, &["rev-parse", "refs/heads/main"]),
            probe.old_tip,
            "{}",
            probe.label
        );
        assert_eq!(get_head_sha(&bridge), git_sha, "{}", probe.label);
    }
    let post_probe_controls = r01_prove_post_probe_tree_discriminates();
    let tmp = TempDir::new().unwrap();
    assert_fixture_owned(tmp.path());
    let old_root = tmp.path().join("old-install-generation");
    let generator =
        std::env::var("REPOSYNC_OLD_GENERATOR").expect("pinned old generator must be packaged");
    let old_binary = std::fs::read(&generator).unwrap();
    let generation = Command::new(&generator)
        .args([
            "generate_legacy_import",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("REPOSYNC_OLD_FIXTURE_DIR", &old_root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture Developer")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture Developer")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        generation.status.success(),
        "pinned old import: {} {}",
        String::from_utf8_lossy(&generation.stdout),
        String::from_utf8_lossy(&generation.stderr)
    );
    let generation_stderr = String::from_utf8_lossy(&generation.stderr);
    let evidence_lines: Vec<&str> = generation_stderr
        .lines()
        .filter(|line| line.starts_with("OLD_FIXTURE_EVIDENCE "))
        .collect();
    assert_eq!(evidence_lines.len(), 1, "old generator receipt count");
    let old_generation = serde_json::from_str::<serde_json::Value>(
        evidence_lines[0]
            .strip_prefix("OLD_FIXTURE_EVIDENCE ")
            .unwrap(),
    )
    .unwrap();
    let original = old_root.join("install");
    let live_svn = old_root.join("svn_repo");
    let witnessed_uuid = accept_pre_effect_witness(
        &old_generation,
        &old_root,
        &live_svn,
        &old_root.join("old-origin.git"),
        &generator,
    )
    .unwrap_or_else(|error| panic!("pre-effect witness refused: {error}"));
    let install_seal = seal_tree(&original);
    let old_master = tmp.path().join("old-state-master");
    copy_owned_tree(&old_root, &old_master);
    verify_tree(&old_master.join("install"), &install_seal);
    assert_eq!(svnlook_uuid(&old_master.join("svn_repo")), witnessed_uuid);
    let installer_spec = std::env::var_os("REPOSYNC_INSTALL_UPDATE_SPEC");
    let candidate = if installer_spec.is_some() {
        tmp.path().join("installed-prefix/data")
    } else {
        tmp.path().join("candidate-install")
    };
    let restored = tmp.path().join("restored-prewrite-install");
    copy_install_tree(&original, &candidate);
    copy_install_tree(&original, &restored);
    let original_manifest = tree_hashes(&exported_tree(&original));
    assert_eq!(tree_hashes(&exported_tree(&restored)), original_manifest);
    assert_eq!(tree_hashes(&exported_tree(&candidate)), original_manifest);
    let original_db_hash = hex::encode(sha2::Sha256::digest(
        std::fs::read(original.join("reposync.db")).unwrap(),
    ));
    assert_eq!(
        original_db_hash,
        hex::encode(sha2::Sha256::digest(
            std::fs::read(restored.join("reposync.db")).unwrap()
        ))
    );
    let svn_url = format!("file://{}/trunk", old_root.join("svn_repo").display());
    let bare = old_root.join("old-origin.git");
    let bridge = candidate.join("repos/pair/git-repo");
    let old_tip = get_head_sha(&bridge);
    let old_tree = tracked_tree(&bridge);
    let old_export = tmp.path().join("old-import-export");
    SvnClient::new(&svn_url, "", "")
        .export("", 2, &old_export)
        .await
        .unwrap();
    assert_eq!(exported_tree(&old_export), old_tree);
    assert_eq!(
        git_output(&bare, &["rev-parse", "refs/heads/main"]),
        old_tip
    );
    verify_tree(&candidate, &install_seal);
    verify_tree(&restored, &install_seal);
    assert_eq!(svnlook_uuid(&live_svn), witnessed_uuid);
    {
        let phase = tmp.path().join("unproved-unchanged");
        copy_owned_tree(&original, &phase);
        verify_tree(&phase, &install_seal);
        probe_hold(HoldProbe {
            install: &phase,
            svn_url: &svn_url,
            svn_repo: &live_svn,
            bare: &bare,
            old_tip: &old_tip,
            reason: "svn_identity_unproved",
            recorded: None,
            label: "unchanged",
        })
        .await;
    }
    {
        let phase = tmp.path().join("witness-refusals");
        copy_owned_tree(&original, &phase);
        verify_tree(&phase, &install_seal);
        let db = Database::new(phase.join("reposync.db")).unwrap();
        db.initialize().unwrap();
        assert_no_uuid_authority(&db);
        let mut missing = old_generation.clone();
        missing
            .as_object_mut()
            .unwrap()
            .retain(|key, _| !key.starts_with("qualification_driver_"));
        assert!(
            accept_pre_effect_witness(&missing, &old_root, &live_svn, &bare, &generator).is_err(),
            "missing witness was admitted"
        );
        let mut malformed = old_generation.clone();
        malformed["qualification_driver_observed_before_old_import"] = serde_json::json!(false);
        assert!(
            accept_pre_effect_witness(&malformed, &old_root, &live_svn, &bare, &generator).is_err(),
            "malformed witness was admitted"
        );
        malformed = old_generation.clone();
        malformed["qualification_driver_pre_effect_svn_uuid"] = serde_json::json!("");
        malformed["qualification_driver_completed_svn_uuid"] = serde_json::json!("");
        assert!(
            accept_pre_effect_witness(&malformed, &old_root, &live_svn, &bare, &generator).is_err(),
            "empty witness was admitted"
        );
        malformed = old_generation.clone();
        malformed["qualification_driver_witness_version"] = serde_json::json!(0);
        assert!(
            accept_pre_effect_witness(&malformed, &old_root, &live_svn, &bare, &generator).is_err(),
            "wrong witness version was admitted"
        );
        let mut foreign = old_generation.clone();
        foreign["qualification_driver_pre_effect_svn_uuid"] =
            serde_json::json!("00000000-0000-0000-0000-000000000000");
        foreign["qualification_driver_completed_svn_uuid"] =
            serde_json::json!("00000000-0000-0000-0000-000000000000");
        foreign["qualification_driver_source_path"] = serde_json::json!("/tmp/foreign-svn");
        assert!(
            accept_pre_effect_witness(&foreign, &old_root, &live_svn, &bare, &generator).is_err(),
            "foreign witness was admitted"
        );
        assert_no_uuid_authority(&db);
        drop(db);
    }
    {
        let phase = tmp.path().join("conflict-admitted");
        copy_owned_tree(&original, &phase);
        verify_tree(&phase, &install_seal);
        let db = Database::new(phase.join("reposync.db")).unwrap();
        db.initialize().unwrap();
        assert_no_uuid_authority(&db);
        reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
            &db,
            "pair",
            &witnessed_uuid,
        )
        .unwrap();
        drop(db);
        let youngest = svn_youngest(&live_svn);
        let origin = svnlook_cat(&old_master.join("svn_repo"), &youngest);
        let parked = tmp.path().join("parked-original-svn");
        std::fs::rename(&live_svn, &parked).unwrap();
        stage_replacement_svn(tmp.path(), &live_svn, &origin, &youngest);
        let replacement_uuid = svnlook_uuid(&live_svn);
        assert_ne!(replacement_uuid, witnessed_uuid);
        probe_hold(HoldProbe {
            install: &phase,
            svn_url: &svn_url,
            svn_repo: &live_svn,
            bare: &bare,
            old_tip: &old_tip,
            reason: "svn_identity_changed",
            recorded: Some(&witnessed_uuid),
            label: "replacement-conflict",
        })
        .await;
        let db = Database::new(phase.join("reposync.db")).unwrap();
        let recorded = reposync_core::db::lineage_checkpoints::independently_established_svn_uuid(
            &db.conn(),
            "pair",
        )
        .unwrap()
        .unwrap();
        assert_eq!(recorded, witnessed_uuid);
        assert_ne!(recorded, replacement_uuid);
        drop(db);
        let unproved = tmp.path().join("unproved-replacement");
        copy_owned_tree(&original, &unproved);
        verify_tree(&unproved, &install_seal);
        probe_hold(HoldProbe {
            install: &unproved,
            svn_url: &svn_url,
            svn_repo: &live_svn,
            bare: &bare,
            old_tip: &old_tip,
            reason: "svn_identity_unproved",
            recorded: None,
            label: "replacement-unproved",
        })
        .await;
        assert!(
            accept_pre_effect_witness(&old_generation, &old_root, &live_svn, &bare, &generator)
                .is_err(),
            "replacement UUID was admitted as the pre-effect witness"
        );
        let db = Database::new(unproved.join("reposync.db")).unwrap();
        assert_no_uuid_authority(&db);
        drop(db);
        assert!(live_svn.starts_with(tmp.path()));
        std::fs::remove_dir_all(&live_svn).unwrap();
        std::fs::rename(&parked, &live_svn).unwrap();
        assert_eq!(svnlook_uuid(&live_svn), witnessed_uuid);
        assert_eq!(svnlook_uuid(&old_master.join("svn_repo")), witnessed_uuid);
        verify_tree(&original, &install_seal);
        verify_tree(&old_master.join("install"), &install_seal);
        verify_tree(&candidate, &install_seal);
        verify_tree(&restored, &install_seal);
    }
    // Opt-in installer qualification uses this SAME authentic old-state copy.
    // A supplied bad specification fails; it never falls back to library-only proof.
    let installer_receipt = installer_spec.as_ref().map(|spec| {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/test_install.py");
        let output = Command::new("python3")
            .arg(script)
            .arg("--qualify-existing-update")
            .arg("--root")
            .arg(candidate.parent().unwrap())
            .arg("--spec")
            .arg(spec)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run the owned installer qualification fixture");
        assert!(
            output.status.success(),
            "installed update qualification: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("complete installer qualification receipt");
        assert_eq!(receipt["case"], "R12_PINNED_INSTALLER_UPDATE");
        assert_eq!(receipt["old_source"], old_generation["generator_code"]);
        let expected_head = std::env::var("REPOSYNC_INSTALL_UPDATE_HEAD")
            .expect("installer qualification must bind the exact candidate head");
        assert_eq!(receipt["candidate_source"], expected_head);
        assert_eq!(receipt["installer_preserved_state_bytes_and_modes"], true);
        assert_eq!(receipt["installed_cli_executed"], true);
        assert_eq!(receipt["omitted_mode_full_import_revisions"], 2);
        assert_eq!(receipt["full_import_repeat_noop"], true);
        receipt
    });
    let mut config = make_app_config(&svn_url, &candidate);
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    // The qualifier child has exited: .output() reaped it before this compare.
    // Its schema helper closes its own connection before the child returns.
    let post_probe_baseline = if installer_receipt.is_some() {
        verify_post_probe_tree(&candidate, &install_seal)
    } else {
        verify_tree(&candidate, &install_seal);
        serde_json::json!({
            "phase": "no_qualifier_child",
            "additions": []
        })
    };
    let db_path = candidate.join("reposync.db");
    let db = Database::new(&db_path).unwrap();
    let old_schema: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    db.initialize().unwrap();
    let new_schema: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!((old_schema, new_schema), (12, 12));
    let old_repo = db.get_repository("pair").unwrap().unwrap();
    assert_eq!(old_repo.last_git_sha, old_tip);
    assert_eq!(
        db.get_state("last_git_sha_pair").unwrap(),
        Some(old_tip.clone())
    );
    assert_eq!(
        db.get_state("secret_svn_password_pair").unwrap().as_deref(),
        Some("fixture-only-svn-secret")
    );
    assert_eq!(
        db.get_state("secret_git_token_pair").unwrap().as_deref(),
        Some("fixture-only-git-secret")
    );
    assert_eq!(
        std::fs::read(candidate.join("config.toml")).unwrap(),
        std::fs::read(original.join("config.toml")).unwrap()
    );
    let old_svn_rev = old_repo.last_svn_rev;
    let mut engine = SyncEngine::new(
        config.clone(),
        db,
        SvnClient::new(&svn_url, "", ""),
        GitClient::new(&bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    engine.set_repo_id("pair".into());
    assert_no_uuid_authority(engine.db());
    reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
        engine.db(),
        "pair",
        &witnessed_uuid,
    )
    .unwrap();
    let idle = engine.run_sync_cycle().await.unwrap();
    assert_eq!((idle.svn_to_git_count, idle.git_to_svn_count), (0, 0));
    assert_eq!(get_head_sha(&bridge), old_tip);
    assert_eq!(tracked_tree(&bridge), old_tree);
    assert_eq!(
        git_output(&bare, &["rev-parse", "refs/heads/main"]),
        old_tip
    );
    assert_eq!(
        engine.db().get_repo_watermark("pair").unwrap(),
        (old_svn_rev, old_tip.clone())
    );
    let baseline_receipt: serde_json::Value = serde_json::from_str(
        &engine
            .db()
            .get_state("handled_git_baseline_pair")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(baseline_receipt["git_sha"], old_tip);
    assert_eq!(baseline_receipt["svn_rev"], old_svn_rev);
    let restored_bridge = restored.join("repos/pair/git-repo");
    assert_eq!(get_head_sha(&restored_bridge), old_tip);
    verify_tree(&restored, &install_seal);
    let restored_db = Database::new(restored.join("reposync.db")).unwrap();
    assert_eq!(
        restored_db.get_repo_watermark("pair").unwrap(),
        (old_svn_rev, old_tip.clone())
    );
    assert_eq!(
        restored_db
            .get_state("secret_svn_password_pair")
            .unwrap()
            .as_deref(),
        Some("fixture-only-svn-secret")
    );
    let mut restore_config = make_app_config(&svn_url, &restored);
    restore_config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut restore_engine = SyncEngine::new(
        restore_config,
        restored_db,
        SvnClient::new(&svn_url, "", ""),
        GitClient::new(&restored_bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    restore_engine.set_repo_id("pair".into());
    assert_no_uuid_authority(restore_engine.db());
    reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
        restore_engine.db(),
        "pair",
        &witnessed_uuid,
    )
    .unwrap();
    let restore_idle = restore_engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (restore_idle.svn_to_git_count, restore_idle.git_to_svn_count),
        (0, 0)
    );
    assert_eq!(
        git_output(&bare, &["rev-parse", "refs/heads/main"]),
        old_tip
    );
    drop(restore_engine);

    let source_wc = old_root.join("source-wc");
    let svn_only_rev = svn_commit_file(
        &source_wc,
        "origin.txt",
        "post-upgrade SVN\n",
        "SVN-only after old import",
    );
    assert_eq!(svn_only_rev, old_svn_rev + 1);
    let incoming = engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (incoming.svn_to_git_count, incoming.git_to_svn_count),
        (1, 0)
    );
    let emitted = get_head_sha(&bridge);
    assert_ne!(emitted, old_tip);
    assert_eq!(
        engine.db().get_repo_watermark("pair").unwrap(),
        (svn_only_rev, emitted.clone())
    );
    assert_eq!(
        engine.db().get_state("last_git_sha_pair").unwrap(),
        Some(old_tip.clone())
    );
    assert_eq!(
        std::fs::read_to_string(bridge.join("origin.txt")).unwrap(),
        "post-upgrade SVN\n"
    );
    let wrong_db = Database::new(&db_path).unwrap();
    let mut wrong_projection = SyncEngine::new(
        config.clone(),
        wrong_db,
        SvnClient::new(&svn_url, "", ""),
        GitClient::new(&bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    wrong_projection.set_repo_id("pair".into());
    wrong_projection.set_path_rules(vec!["restricted/".into()], vec![]);
    assert!(matches!(wrong_projection.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"));
    assert_eq!(
        wrong_projection.db().get_repo_watermark("pair").unwrap(),
        (svn_only_rev, emitted.clone())
    );
    assert_eq!(
        git_output(&bare, &["rev-parse", "refs/heads/main"]),
        emitted
    );
    drop(wrong_projection);
    let after_incoming = engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (
            after_incoming.svn_to_git_count,
            after_incoming.git_to_svn_count
        ),
        (0, 0)
    );
    drop(engine);
    let reopened_db = Database::new(&db_path).unwrap();
    let mut reopened = SyncEngine::new(
        config,
        reopened_db,
        SvnClient::new(&svn_url, "", ""),
        GitClient::new(&bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    reopened.set_repo_id("pair".into());
    let restart_idle = reopened.run_sync_cycle().await.unwrap();
    assert_eq!(
        (restart_idle.svn_to_git_count, restart_idle.git_to_svn_count),
        (0, 0)
    );
    let developer = tmp.path().join("old-upgrade-developer");
    git_cli(
        tmp.path(),
        &[
            "clone",
            "-b",
            "main",
            bare.to_str().unwrap(),
            developer.to_str().unwrap(),
        ],
    );
    std::fs::write(
        developer.join("post-upgrade-git.txt"),
        b"Git after upgrade\n",
    )
    .unwrap();
    git_cli(&developer, &["add", "post-upgrade-git.txt"]);
    git_cli(&developer, &["commit", "-m", "Git after upgrade"]);
    let outgoing_sha = get_head_sha(&developer);
    git_cli(&developer, &["push", "origin", "main"]);
    let outgoing = reopened.run_sync_cycle().await.unwrap();
    assert_eq!(
        (outgoing.svn_to_git_count, outgoing.git_to_svn_count),
        (0, 1)
    );
    let after = reopened.run_sync_cycle().await.unwrap();
    assert_eq!((after.svn_to_git_count, after.git_to_svn_count), (0, 0));
    let outgoing_map: i64 = reopened.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND git_sha = ?1 AND status = 'applied'",
        [&outgoing_sha], |row| row.get(0)).unwrap();
    assert_eq!(outgoing_map, 1);
    assert_eq!(
        reopened.db().get_state("last_git_sha_pair").unwrap(),
        Some(outgoing_sha.clone())
    );
    assert_eq!(
        reopened.db().get_repo_watermark("pair").unwrap().1,
        outgoing_sha
    );
    let final_rev = SvnClient::new(&svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let final_export = tmp.path().join("final-upgrade-export");
    SvnClient::new(&svn_url, "", "")
        .export("", final_rev, &final_export)
        .await
        .unwrap();
    assert_eq!(exported_tree(&final_export), tracked_tree(&bridge));
    let mapped_rows: Vec<(i64, String, String, String)> = {
        let conn = reopened.db().conn();
        let mut statement = conn.prepare(
            "SELECT COALESCE(svn_rev, 0), COALESCE(git_sha, ''), direction, status FROM sync_records WHERE repo_id = 'pair' ORDER BY rowid").unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    let final_install_manifest = tree_hashes(&exported_tree(&candidate));
    let svn_uuid_output = Command::new("svnlook")
        .args(["uuid", old_root.join("svn_repo").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(svn_uuid_output.status.success());
    let svn_uuid = String::from_utf8(svn_uuid_output.stdout)
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(svn_uuid, witnessed_uuid);
    let mut reliability_evidence = serde_json::json!({
        "case":"R01_OLD_INSTALL_UPGRADE", "old_code":"87379741779a6259f7eeb52a68cc6f061174e5ef",
        "old_generator_sha256":hex::encode(sha2::Sha256::digest(old_binary)),
        "old_db_sha256":original_db_hash, "old_generation":old_generation,
        "old_svn_rev":old_svn_rev, "old_git":old_tip, "svn_uuid":svn_uuid,
        "schema_before":old_schema, "schema_after":new_schema,
        "verified_baseline_receipt":baseline_receipt,
        "old_tree":tree_hashes(&old_tree), "old_install_file_count":original_manifest.len(),
        "old_install_manifest":original_manifest,
        "prewrite_restore_verified":true, "restore_noop":true,
        "configuration_and_synthetic_credentials_preserved":true,
        "changed_projection_rejected_without_remote_write":true,
        "svn_only_rev":svn_only_rev, "svn_emitted":emitted,
        "restart_noop":true, "git_outgoing":outgoing_sha, "outgoing_mapping":outgoing_map,
        "final_svn_rev":final_rev, "final_svn_tree":tree_hashes(&exported_tree(&final_export)),
        "final_git_tree":tree_hashes(&tracked_tree(&bridge)),
        "post_upgrade_install_manifest":final_install_manifest,
        "repository_mapping_rows":mapped_rows,
        "explicit_fixture_witness_admission": true,
        "witness_uuid": witnessed_uuid,
        "witness_observed_before_old_import": true,
        "present_day_uuid_matches_witness": true,
        "unproved_unchanged_hold": "svn_identity_unproved",
        "unproved_unchanged_reopen_hold": "svn_identity_unproved",
        "unproved_replacement_hold": "svn_identity_unproved",
        "replacement_conflict_hold": "svn_identity_changed",
        "recorded_uuid_remained_pre_effect_witness": true,
        "malformed_witness_refused": true,
        "missing_witness_refused": true,
        "foreign_witness_refused": true,
    });
    reliability_evidence["post_probe_baseline"] = post_probe_baseline;
    reliability_evidence["post_probe_controls"] = post_probe_controls;
    eprintln!("RELIABILITY_EVIDENCE {}", reliability_evidence);
    // Publish the installer-tier receipt only after every retained engine,
    // preservation, bidirectional and reconstructed-no-op assertion succeeds.
    if let Some(receipt) = installer_receipt {
        eprintln!("RELIABILITY_EVIDENCE {}", receipt);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_empty_git_no_target_cursor_survives_svn_publication() {
    let fixture = QualifiedPair::new().await;
    let old_svn_rev = fixture.engine.db().get_repo_watermark("pair").unwrap().0;
    let old_tree = tracked_tree(&fixture.bridge);
    git_cli(
        &fixture.developer,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "Intentional empty Git change",
        ],
    );
    let empty_sha = get_head_sha(&fixture.developer);
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let no_target = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (no_target.svn_to_git_count, no_target.git_to_svn_count),
        (0, 0)
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (old_svn_rev, empty_sha.clone())
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(empty_sha.clone())
    );
    let receipt_key = format!("handled_git_no_target_pair_{empty_sha}");
    let receipt: serde_json::Value = serde_json::from_str(
        &fixture
            .engine
            .db()
            .get_state(&receipt_key)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["outcome"], "empty_commit");
    assert_eq!(receipt["repo_id"], "pair");
    assert_eq!(receipt["git_sha"], empty_sha);
    assert_eq!(tracked_tree(&fixture.bridge), old_tree);
    assert_eq!(
        SvnClient::new(&fixture.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        old_svn_rev
    );
    let svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "SVN after empty Git\n",
        "Incoming after no-target",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (svn_rev, emitted.clone())
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(empty_sha.clone())
    );
    let before_remote = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let before_tree = tracked_tree(&fixture.bridge);
    let wrong_db = Database::new(&fixture.db_path).unwrap();
    let mut wrong_policy = SyncEngine::new(
        fixture.engine.config().clone(),
        wrong_db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    wrong_policy.set_repo_id("pair".into());
    wrong_policy.set_path_rules(vec!["restricted/".into()], vec![]);
    assert!(matches!(wrong_policy.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"));
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        before_remote
    );
    assert_eq!(tracked_tree(&fixture.bridge), before_tree);
    assert_eq!(
        wrong_policy.db().get_repo_watermark("pair").unwrap(),
        (svn_rev, emitted.clone())
    );
    drop(wrong_policy);
    let db = Database::new(&fixture.db_path).unwrap();
    let mut restarted = SyncEngine::new(
        fixture.engine.config().clone(),
        db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    restarted.set_repo_id("pair".into());
    let idle = restarted.run_sync_cycle().await.unwrap();
    assert_eq!((idle.svn_to_git_count, idle.git_to_svn_count), (0, 0));
    git_cli(&fixture.developer, &["pull", "--ff-only", "origin", "main"]);
    let actual = fixture.developer_commit(
        "after-empty.txt",
        "real Git content\n",
        "Real Git after no-target",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let applied: i64 = restarted.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND git_sha = ?1 AND status = 'applied'",
        [&actual], |row| row.get(0)).unwrap();
    assert_eq!(applied, 1);
    assert_eq!(restarted.db().get_repo_watermark("pair").unwrap().1, actual);
    let final_revision = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(
        svn_tree(&fixture, final_revision).await,
        tracked_tree(&fixture.bridge)
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_NO_TARGET_GIT_CURSOR", "empty_git":empty_sha,
            "empty_outcome":receipt, "svn_revision":svn_rev, "svn_emitted":emitted,
            "changed_policy_rejected_without_remote_write":true,
            "remote_svn_unchanged_after_empty":old_svn_rev, "restart_noop":true,
            "actual_git":actual, "actual_applied_once":applied,
            "final_svn_tree":tree_hashes(&svn_tree(&fixture, final_revision).await),
            "final_git_tree":tree_hashes(&tracked_tree(&fixture.bridge))
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_retention_preserves_missing_kv_pending_frontier() {
    let fixture = QualifiedPair::new().await;
    let baseline = fixture.imported_base.clone();
    let pending = fixture.developer_commit(
        "pending.txt",
        "pending Git survives\n",
        "Pending before SVN apply failure",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let verified = svn_commit_file(&fixture.wc, "origin.txt", "retention B\n", "Verified B");
    let failed = svn_commit_file(&fixture.wc, "origin.txt", "retention C\n", "Failed C");
    let fault = TestApplyFault::new(failed, &fixture.bridge).await;
    assert!(fixture.engine.run_sync_cycle().await.is_err());
    drop(fault);
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (verified, emitted.clone())
    );
    assert_eq!(inbound_git_sha_kv(fixture.engine.db(), "pair"), None);
    {
        let conn = fixture.engine.db().conn();
        let old_time = "2000-01-01 00:00:00";
        assert_eq!(conn.execute(
            "UPDATE sync_records SET synced_at = ?1 WHERE repo_id = 'pair' AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied'",
            rusqlite::params![old_time, baseline],).unwrap(), 1);
        conn.execute("INSERT INTO sync_records (id, repo_id, svn_rev, git_sha, direction, author, message, timestamp, synced_at, status) VALUES ('old-diagnostic', 'pair', NULL, NULL, 'svn_to_git', '', '', ?1, ?1, 'pending')", [old_time]).unwrap();
    }
    fixture.engine.db().run_maintenance(90).unwrap();
    let retained_baseline: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
        [&baseline], |row| row.get(0)).unwrap();
    let pruned_diagnostic: i64 = fixture
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE id = 'old-diagnostic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((retained_baseline, pruned_diagnostic), (1, 0));
    let db = Database::new(&fixture.db_path).unwrap();
    let mut restarted = SyncEngine::new(
        fixture.engine.config().clone(),
        db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    restarted.set_repo_id("pair".into());
    let retry = restarted.run_sync_cycle().await.unwrap();
    assert_eq!((retry.svn_to_git_count, retry.git_to_svn_count), (1, 1));
    let pending_map: i64 = restarted.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&pending], |row| row.get(0)).unwrap();
    assert_eq!(pending_map, 1);
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("pending.txt")).unwrap(),
        "pending Git survives\n"
    );
    let final_revision = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(
        svn_tree(&fixture, final_revision).await,
        tracked_tree(&fixture.bridge)
    );
    let repeat = restarted.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_RETENTION_FRONTIER", "baseline":baseline, "pending_git":pending,
            "verified_svn_revision":verified, "failed_svn_revision":failed,
            "emitted_before_retention":emitted, "baseline_applied_row_retained":retained_baseline,
            "old_diagnostic_pruned":pruned_diagnostic == 0, "pending_git_applied_once":pending_map,
            "restarted_after_maintenance":true, "repeat_noop":true,
            "final_git_tree":tree_hashes(&tracked_tree(&fixture.bridge)),
            "final_svn_tree":tree_hashes(&svn_tree(&fixture, final_revision).await)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_prior_pruned_baseline_blocks_without_guessing() {
    let fixture = QualifiedPair::new().await;
    let baseline = fixture.imported_base.clone();
    let pending = fixture.developer_commit(
        "pending.txt",
        "must remain pending\n",
        "Pending Git before degraded retention",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let verified = svn_commit_file(&fixture.wc, "origin.txt", "verified B\n", "Verified B");
    let failed = svn_commit_file(&fixture.wc, "origin.txt", "failed C\n", "Failed C");
    let fault = TestApplyFault::new(failed, &fixture.bridge).await;
    assert!(fixture.engine.run_sync_cycle().await.is_err());
    drop(fault);
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (verified, emitted.clone())
    );
    assert_eq!(inbound_git_sha_kv(fixture.engine.db(), "pair"), None);
    // Model an installation already pruned by the original maintenance code.
    // Candidate retention cannot recreate a lost authority from the next row.
    {
        let conn = fixture.engine.db().conn();
        conn.execute(
            "DELETE FROM kv_state WHERE key = 'handled_git_baseline_pair'",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'svn_to_git'", [&baseline]).unwrap();
    }
    let before_remote = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let before_tree = tracked_tree(&fixture.bridge);
    let before_svn = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint")
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (verified, emitted.clone())
    );
    assert_eq!(inbound_git_sha_kv(fixture.engine.db(), "pair"), None);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        before_remote
    );
    assert_eq!(tracked_tree(&fixture.bridge), before_tree);
    assert_eq!(
        SvnClient::new(&fixture.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        before_svn
    );
    let applied: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&pending], |row| row.get(0)).unwrap();
    assert_eq!(applied, 0);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_PRIOR_PRUNED_BASELINE", "baseline":baseline,
            "pending_git":pending, "emitted_git":emitted, "failed_revision":failed,
            "safe_block":"ambiguous_checkpoint", "outgoing_mapping":applied,
            "remote_git_unchanged":before_remote, "svn_revision_unchanged":before_svn,
            "git_tree_preserved":tree_hashes(&before_tree)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_retention_preserves_present_kv_applied_mapping() {
    let fixture = QualifiedPair::new().await;
    let handled =
        fixture.developer_commit("handled.txt", "handled Git\n", "Handled before retention");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let revision = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "SVN after handled\n",
        "Incoming before retention",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(handled.clone())
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (revision, emitted.clone())
    );
    {
        let conn = fixture.engine.db().conn();
        assert_eq!(conn.execute(
            "UPDATE sync_records SET synced_at = '2000-01-01 00:00:00' WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
            [&handled]).unwrap(), 1);
    }
    fixture.engine.db().run_maintenance(90).unwrap();
    let applied: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&handled], |row| row.get(0)).unwrap();
    assert_eq!(applied, 1);
    let db = Database::new(&fixture.db_path).unwrap();
    let mut restarted = SyncEngine::new(
        fixture.engine.config().clone(),
        db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    restarted.set_repo_id("pair".into());
    let idle = restarted.run_sync_cycle().await.unwrap();
    assert_eq!((idle.svn_to_git_count, idle.git_to_svn_count), (0, 0));
    assert_eq!(
        restarted.db().get_repo_watermark("pair").unwrap(),
        (revision, emitted.clone())
    );
    let final_revision = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(
        svn_tree(&fixture, final_revision).await,
        tracked_tree(&fixture.bridge)
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_RETENTION_PRESENT_KV", "handled_git":handled,
            "emitted_git":emitted, "svn_revision":revision,
            "old_applied_mapping_retained":applied, "restart_noop":true,
            "git_tree":tree_hashes(&tracked_tree(&fixture.bridge)),
            "svn_tree":tree_hashes(&svn_tree(&fixture, final_revision).await)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_unmapped_stale_copy_rejected() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    let false_cursor = "a".repeat(40);
    set_inbound_git_sha_kv_only(fixture.engine.db(), "pair", &false_cursor);
    assert_pair_blocked_without_damage(&fixture, "ambiguous_checkpoint").await;
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        before.watermark
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_UNMAPPED_STALE_COPY", "column":before.watermark.1,
            "unmapped_copy":false_cursor, "blocked":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_ignored_file_collision_preserved() {
    let fixture = QualifiedPair::new().await;
    std::fs::write(fixture.bridge.join(".git/info/exclude"), "cache.dat\n").unwrap();
    std::fs::write(fixture.bridge.join("cache.dat"), "private cache\n").unwrap();
    fixture.developer_commit("cache.dat", "remote content\n", "Tracked collision");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let before = fixture.snapshot().await;
    assert_pair_blocked_without_damage(&fixture, "ignored_path_collision").await;
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("cache.dat")).unwrap(),
        "private cache\n"
    );
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_IGNORED_FILE_COLLISION", "protected_tree":before.bridge_tree,
            "protected_index_sha256":hex::encode(sha2::Sha256::digest(&before.bridge_index)),
            "protected_cache":true, "checkpoint":before.watermark
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_ignored_directory_collision_preserved() {
    let fixture = QualifiedPair::new().await;
    std::fs::write(fixture.bridge.join(".git/info/exclude"), "cache/\n").unwrap();
    std::fs::create_dir(fixture.bridge.join("cache")).unwrap();
    std::fs::write(fixture.bridge.join("cache/private.dat"), "private cache\n").unwrap();
    fixture.developer_commit("cache", "remote file\n", "Directory collision");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let before = fixture.snapshot().await;
    assert_pair_blocked_without_damage(&fixture, "ignored_path_collision").await;
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("cache/private.dat")).unwrap(),
        "private cache\n"
    );
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_IGNORED_DIRECTORY_COLLISION", "protected_tree":before.bridge_tree,
            "protected_index_sha256":hex::encode(sha2::Sha256::digest(&before.bridge_index)),
            "protected_cache":true, "checkpoint":before.watermark
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_rejection_preserves_raw_index_before_status() {
    let fixture = QualifiedPair::new().await;
    let initial = fixture.developer_commit("feature.txt", "version one\n", "Handled version");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().1,
        initial
    );
    git_cli(
        &fixture.developer,
        &["commit", "--amend", "-m", "Rewritten metadata"],
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    // Change only a tracked file's metadata, then capture raw bytes before
    // any status/snapshot helper can refresh the index stat cache.
    let tracked = fixture.bridge.join("origin.txt");
    let touch = Command::new("touch")
        .args(["-m", "-t", "202001010000"])
        .arg(&tracked)
        .status()
        .unwrap();
    assert!(touch.success());
    let index_before = std::fs::read(fixture.bridge.join(".git/index")).unwrap();
    let bridge_before = get_head_sha(&fixture.bridge);
    let cursor_before = fixture.engine.db().get_repo_watermark("pair").unwrap();
    let mapping_before = fixture.engine.db().count_sync_records().unwrap();
    let svn_before = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "non_fast_forward")
    );
    assert_eq!(
        std::fs::read(fixture.bridge.join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(get_head_sha(&fixture.bridge), bridge_before);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        cursor_before
    );
    assert_eq!(
        fixture.engine.db().count_sync_records().unwrap(),
        mapping_before
    );
    assert_eq!(
        SvnClient::new(&fixture.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        svn_before
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R09_READONLY_INDEX", "index_sha256":hex::encode(sha2::Sha256::digest(&index_before)),
            "bridge":bridge_before, "checkpoint":cursor_before, "svn_revision":svn_before,
            "mapping_count":mapping_before
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_ignored_noncollision_allows_qualified_sync() {
    let fixture = QualifiedPair::new().await;
    std::fs::write(fixture.bridge.join(".git/info/exclude"), "cache.dat\n").unwrap();
    std::fs::write(fixture.bridge.join("cache.dat"), "private cache\n").unwrap();
    let pending = fixture.developer_commit("feature.txt", "ordinary change\n", "Ordinary sync");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let before = fixture.snapshot().await;
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.git_to_svn_count, 1);
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("cache.dat")).unwrap(),
        "private cache\n"
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().1,
        pending
    );
    let after = fixture.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev + 1);
    assert_eq!(after.svn_feature.as_deref(), Some("ordinary change\n"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_IGNORED_NONCOLLISION", "p":before.watermark.1,
            "r":pending, "svn_revision":after.svn_rev,
            "cache_preserved":true, "bridge_tree":after.bridge_tree
        })
    );
}

struct TestApplyFault {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl TestApplyFault {
    async fn new(revision: i64, bridge: &Path) -> Self {
        static FAULT_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        let guard = FAULT_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        std::env::set_var(
            "REPOSYNC_TEST_SVN_APPLY_FAULT",
            format!("{}|{}", revision, bridge.display()),
        );
        Self { _guard: guard }
    }
}

impl Drop for TestApplyFault {
    fn drop(&mut self) {
        std::env::remove_var("REPOSYNC_TEST_SVN_APPLY_FAULT");
    }
}

async fn run_failed_apply_barrier(retry: bool) {
    let fixture = QualifiedPair::new().await;
    let pending_git =
        fixture.developer_commit("config", "pending outgoing\n", "Pending outgoing Git");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let before = fixture.snapshot().await;
    let verified = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "verified N-1\n",
        "Verified prior revision",
    );
    let failed = svn_commit_file(&fixture.wc, "origin.txt", "failed N\n", "Faulted revision");
    let later = svn_commit_file(&fixture.wc, "origin.txt", "queued N+1\n", "Later revision");
    assert_eq!(
        (verified, failed, later),
        (before.svn_rev + 1, before.svn_rev + 2, before.svn_rev + 3)
    );
    let fault = TestApplyFault::new(failed, &fixture.bridge).await;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(message)))
        if message.contains(&format!("r{failed}"))),
        "failed N must stop cycle: {result:?}"
    );
    drop(fault);
    let frontier = fixture.snapshot().await;
    assert_eq!(frontier.watermark.0, verified);
    assert_eq!(frontier.svn_rev, later);
    assert_eq!(frontier.svn_origin, "queued N+1\n");
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("origin.txt")).unwrap(),
        "verified N-1\n"
    );
    assert_eq!(frontier.remote_sha, frontier.bridge_sha);
    assert_eq!(frontier.remote_tree, frontier.bridge_tree);
    assert!(
        frontier.bridge_status.is_empty(),
        "failed git apply left bridge dirty"
    );
    assert_eq!(frontier.mapping_count, before.mapping_count + 1);
    assert_eq!(frontier.repo_sync_count, before.repo_sync_count + 1);
    for revision in [failed, later] {
        let count: i64 = fixture.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND svn_rev = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
            [revision], |row| row.get(0)).unwrap();
        assert_eq!(
            count, 0,
            "unapplied r{revision} must have no successful mapping"
        );
    }
    let outgoing_at_barrier: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&pending_git], |row| row.get(0)).unwrap();
    assert_eq!(
        outgoing_at_barrier, 0,
        "outgoing Git must wait behind failed incoming SVN"
    );
    let verified_sha = frontier.bridge_sha.clone();
    assert_eq!(
        git_output(
            &fixture.bridge,
            &["show", &format!("{verified_sha}:origin.txt")]
        ),
        "verified N-1"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_FAILED_APPLY_BARRIER", "svn_source_head":later,
            "frontier_revision":verified, "failed_revision":failed,
            "queued_revision":later, "frontier_git":verified_sha,
            "frontier_tree":frontier.bridge_tree, "remote_tree":frontier.remote_tree,
            "frontier_index_sha256":hex::encode(sha2::Sha256::digest(&frontier.bridge_index)),
            "frontier_status":frontier.bridge_status,
            "mapping_before":before.mapping_count, "mapping_at_frontier":frontier.mapping_count,
            "success_before":before.repo_sync_count, "success_at_frontier":frontier.repo_sync_count,
            "pending_git":pending_git, "outgoing_mapping_at_barrier":outgoing_at_barrier,
            "fault":"debug-only exact-revision invalid patch to real git apply"
        })
    );
    if !retry {
        return;
    }

    let applied = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((applied.svn_to_git_count, applied.git_to_svn_count), (2, 1));
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.0, later);
    assert_eq!(after.mapping_count, frontier.mapping_count + 3);
    assert_eq!(after.repo_sync_count, frontier.repo_sync_count + 3);
    assert_eq!(after.svn_rev, later + 1);
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("config")).unwrap(),
        "pending outgoing\n"
    );
    let outgoing_mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&pending_git], |row| row.get(0)).unwrap();
    assert_eq!(outgoing_mapped, 1);
    assert_eq!(after.remote_sha, after.bridge_sha);
    assert_eq!(after.remote_tree, after.bridge_tree);
    assert_eq!(
        std::fs::read_to_string(fixture.bridge.join("origin.txt")).unwrap(),
        "queued N+1\n"
    );
    for (revision, expected) in [(failed, "failed N"), (later, "queued N+1")] {
        let mapped: String = fixture.engine.db().conn().query_row(
            "SELECT git_sha FROM sync_records WHERE repo_id = 'pair' AND svn_rev = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
            [revision], |row| row.get(0)).unwrap();
        assert_eq!(
            git_output(&fixture.bridge, &["show", &format!("{mapped}:origin.txt")]),
            expected
        );
    }
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(fixture.snapshot().await, after);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_FAILED_APPLY_RETRY", "frontier_git":verified_sha,
            "final_git":after.bridge_sha, "final_tree":after.bridge_tree,
            "watermark":after.watermark, "mapping_after":after.mapping_count,
            "success_after":after.repo_sync_count, "outgoing_mapping":outgoing_mapped,
            "repeat_noop":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_failed_apply_stops_before_later_revision() {
    run_failed_apply_barrier(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_failed_apply_retries_pending_revisions_once() {
    run_failed_apply_barrier(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_property_only_revision_has_explicit_no_target_checkpoint() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    let revision = svn_property_only_revision(&fixture.wc);
    assert_eq!(revision, before.svn_rev + 1);
    let content_only = SvnClient::new(&fixture.svn_url, "", "")
        .diff_content_only(revision)
        .await
        .unwrap();
    assert!(
        content_only.trim().is_empty(),
        "fixture must have no target file delta: {content_only}"
    );
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.0, revision);
    assert_eq!(after.watermark.1, before.watermark.1);
    assert_eq!(after.bridge_tree, before.bridge_tree);
    assert_eq!(after.remote_tree, before.remote_tree);
    assert_eq!(after.mapping_count, before.mapping_count);
    assert_eq!(after.repo_sync_count, before.repo_sync_count);
    let recorded: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM audit_log WHERE repo_id = 'pair' AND action = 'svn_to_git_no_target' AND svn_rev = ?1 AND success = 1",
        [revision], |row| row.get(0)).unwrap();
    assert_eq!(recorded, 1);
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(fixture.snapshot().await, after);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_METADATA_ONLY", "revision":revision,
            "bridge_tree_before_after":before.bridge_tree,
            "remote_tree_before_after":before.remote_tree,
            "mapping_before_after":before.mapping_count,
            "recorded_no_target_checkpoint":recorded,
            "repeat_noop":true
        })
    );
}

async fn prepare_r19_tree(fixture: &QualifiedPair) -> (i64, BTreeMap<String, Vec<u8>>) {
    let loose = svn_commit_file(
        &fixture.wc,
        "loose.txt",
        "untouched top-level\n",
        "Add top-level survivor",
    );
    let notes = svn_commit_file(
        &fixture.wc,
        "notes/keep.txt",
        "untouched directory\n",
        "Add directory survivor",
    );
    assert_eq!(notes, loose + 1);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 2);
    let expected = fixture_tree();
    assert_eq!(tracked_tree(&fixture.bridge), expected);
    assert_eq!(svn_tree(fixture, notes).await, expected);
    (notes, expected)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r19_untouched_top_level_tree_survives_deltas() {
    let fixture = QualifiedPair::new().await;
    let (before_rev, mut expected) = prepare_r19_tree(&fixture).await;
    let before_tree = git_output(&fixture.bridge, &["rev-parse", "HEAD^{tree}"]);
    let added = svn_commit_file(&fixture.wc, "added.txt", "new path\n", "Add path");
    let modified = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "modified origin\n",
        "Modify path",
    );
    assert_eq!((added, modified), (before_rev + 1, before_rev + 2));
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 2);
    expected.insert("added.txt".into(), b"new path\n".to_vec());
    let added_sha: String = fixture.engine.db().conn().query_row(
        "SELECT git_sha FROM sync_records WHERE repo_id = 'pair' AND svn_rev = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
        [added], |row| row.get(0)).unwrap();
    assert_eq!(tracked_tree_at(&fixture.bridge, &added_sha), expected);
    assert_eq!(svn_tree(&fixture, added).await, expected);
    expected.insert("origin.txt".into(), b"modified origin\n".to_vec());
    assert_eq!(tracked_tree(&fixture.bridge), expected);
    assert_eq!(svn_tree(&fixture, modified).await, expected);
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.0, modified);
    assert_eq!(after.remote_tree, after.bridge_tree);
    let after_tree = after.bridge_tree.clone();
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(fixture.snapshot().await, after);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R19_UNTOUCHED_TREE", "before_revision":before_rev,
            "added_revision":added, "modified_revision":modified,
            "before_tree":before_tree, "added_commit":added_sha,
            "before_full_tree_content_sha256":tree_hashes(&fixture_tree()),
            "after_tree":after_tree, "expected_paths":expected.keys().collect::<Vec<_>>(),
            "full_tree_content_sha256":tree_hashes(&expected),
            "expected_sha256":hex::encode(sha2::Sha256::digest(serde_json::to_vec(&expected).unwrap())),
            "repeat_noop":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r19_explicit_svn_delete_only_removes_target() {
    let fixture = QualifiedPair::new().await;
    let (_, mut expected) = prepare_r19_tree(&fixture).await;
    let added = svn_commit_file(
        &fixture.wc,
        "remove-me.txt",
        "delete target\n",
        "Add delete target",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    expected.insert("remove-me.txt".into(), b"delete target\n".to_vec());
    assert_eq!(tracked_tree(&fixture.bridge), expected);
    let before_head = get_head_sha(&fixture.bridge);
    let deleted = svn_delete_file(&fixture.wc, "remove-me.txt", "Explicit deletion");
    assert_eq!(deleted, added + 1);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    expected.remove("remove-me.txt");
    assert_eq!(tracked_tree(&fixture.bridge), expected);
    assert_eq!(svn_tree(&fixture, deleted).await, expected);
    let diff = git_output(
        &fixture.bridge,
        &["diff", "--name-status", &before_head, "HEAD"],
    );
    assert_eq!(diff, "D\tremove-me.txt");
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.0, deleted);
    assert_eq!(after.remote_tree, after.bridge_tree);
    let mapping: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND svn_rev = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
        [deleted], |row| row.get(0)).unwrap();
    assert_eq!(mapping, 1);
    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(fixture.snapshot().await, after);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R19_EXPLICIT_DELETE", "added_revision":added,
            "deleted_revision":deleted, "before_git":before_head,
            "after_git":after.bridge_sha, "after_tree":after.bridge_tree,
            "git_change":diff, "expected_paths":expected.keys().collect::<Vec<_>>(),
            "full_tree_content_sha256":tree_hashes(&expected),
            "expected_sha256":hex::encode(sha2::Sha256::digest(serde_json::to_vec(&expected).unwrap())),
            "mapping":mapping, "repeat_noop":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_caught_up_bridge_lagging_cursor_replays() {
    let fixture = QualifiedPair::new().await;
    let first = fixture.developer_commit("feature.txt", "first\n", "First pending Git commit");
    let second = fixture.developer_commit("feature.txt", "second\n", "Second pending Git commit");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    git_cli(&fixture.bridge, &["fetch", "origin", "main"]);
    git_cli(&fixture.bridge, &["reset", "--hard", &second]);
    let before = fixture.snapshot().await;
    assert_eq!(before.bridge_sha, before.remote_sha);
    assert_eq!(before.remote_sha, second);
    assert_eq!(before.watermark.1, fixture.imported_base);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        stats.git_to_svn_count, 2,
        "L=R must not hide commits after P"
    );
    let after = fixture.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev + 2);
    assert_eq!(after.watermark.1, second);
    for sha in [&first, &second] {
        let mapped: i64 = fixture.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'git_to_svn' AND git_sha = ?1",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(mapped, 1);
    }
    assert_eq!(after.svn_feature.as_deref(), Some("second\n"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case": "R10_L_EQUALS_R", "p": before.watermark.1,
            "l": before.bridge_sha, "r": before.remote_sha,
            "svn_before": before.svn_rev, "svn_after": after.svn_rev,
            "mapping_before": before.mapping_count, "mapping_after": after.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_unchanged_git_still_admits_new_svn_work() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    assert_eq!(before.bridge_sha, before.remote_sha);
    assert_eq!(before.watermark.1, before.remote_sha);
    let incoming = svn_commit_file(
        &fixture.wc,
        "incoming.txt",
        "from SVN\n",
        "New incoming SVN work",
    );
    assert_eq!(incoming, before.svn_rev + 1);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        !matches!(&result, Err(SyncError::HistoryBlocked { .. })),
        "unchanged Git must not block the pending SVN direction: {result:?}"
    );
    assert_eq!(
        SvnClient::new(&fixture.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        incoming
    );
    match result {
        Ok(stats) => {
            assert_eq!(stats.svn_to_git_count, 1);
            assert_eq!(
                std::fs::read_to_string(fixture.bridge.join("incoming.txt")).unwrap(),
                "from SVN\n"
            );
            let mapped: i64 = fixture.engine.db().conn().query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND svn_rev = ?1",
                [incoming], |row| row.get(0)).unwrap();
            assert_eq!(mapped, 1);
            eprintln!(
                "RELIABILITY_EVIDENCE {}",
                serde_json::json!({
                    "case":"R01_UNCHANGED_GIT_NEW_SVN", "outcome":"PASS",
                    "p":before.watermark.1, "r":before.remote_sha,
                    "svn_before":before.svn_rev, "svn_after":incoming, "mapping_added":mapped
                })
            );
        }
        Err(error) => {
            let mapped: i64 = fixture.engine.db().conn().query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND svn_rev = ?1",
                [incoming], |row| row.get(0)).unwrap();
            assert_eq!(mapped, 0);
            eprintln!(
                "RELIABILITY_EVIDENCE {}",
                serde_json::json!({
                    "case":"R01_UNCHANGED_GIT_NEW_SVN", "outcome":"PARTIAL_EXISTING_APPLY_FAILURE",
                    "p":before.watermark.1, "r":before.remote_sha,
                    "svn_before":before.svn_rev, "svn_after":incoming,
                    "error":error.to_string(), "mapping_added":mapped
                })
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r16_missing_remote_branch_blocks_stale_tracking_ref() {
    let fixture = QualifiedPair::new().await;
    git_cli(&fixture.bridge, &["fetch", "origin", "main"]);
    assert_eq!(
        git_output(&fixture.bridge, &["rev-parse", "refs/remotes/origin/main"]),
        fixture.imported_base
    );
    git_cli(&fixture.developer, &["push", "origin", "--delete", "main"]);
    let bridge_before = get_head_sha(&fixture.bridge);
    let index_before = std::fs::read(fixture.bridge.join(".git/index")).unwrap();
    let svn_before = SvnClient::new(&fixture.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let cursor_before = fixture.engine.db().get_repo_watermark("pair").unwrap();
    let mappings_before = fixture.engine.db().count_sync_records().unwrap();
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "remote_branch_missing"),
        "missing branch must not use stale tracking ref: {result:?}"
    );
    assert_eq!(get_head_sha(&fixture.bridge), bridge_before);
    assert_eq!(
        std::fs::read(fixture.bridge.join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(
        SvnClient::new(&fixture.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        svn_before
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        cursor_before
    );
    assert_eq!(
        fixture.engine.db().count_sync_records().unwrap(),
        mappings_before
    );
    let remote = Command::new("git")
        .arg("-C")
        .arg(&fixture.bare)
        .args(["show-ref", "--verify", "--quiet", "refs/heads/main"])
        .status()
        .unwrap();
    assert_eq!(remote.code(), Some(1));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R16_MISSING_BRANCH", "o":fixture.imported_base,
            "r":null, "bridge_before_after":bridge_before,
            "svn_revision_before_after":svn_before,
            "watermark_before_after":cursor_before,
            "mappings_before_after":mappings_before,
            "reason":"remote_branch_missing"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r16_remote_transport_failure_blocks_without_reset() {
    let fixture = QualifiedPair::new().await;
    let missing = fixture.tmp.path().join("no-such-remote.git");
    git_cli(
        &fixture.bridge,
        &["remote", "set-url", "origin", missing.to_str().unwrap()],
    );
    assert_pair_blocked_without_damage(&fixture, "remote_transport_failed").await;
}

// Fault cases share a process environment in the broad E2E runner. Scope the
// injected command failure to one bridge and keep simultaneous fault cases
// from overwriting each other's setting.
struct TestInspectionFault {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl TestInspectionFault {
    async fn new(kind: &str, bridge: &Path) -> Self {
        static FAULT_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        let guard = FAULT_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        std::env::set_var(
            "REPOSYNC_TEST_INSPECTION_FAULT",
            format!("{}|{}", kind, bridge.display()),
        );
        Self { _guard: guard }
    }
}

impl Drop for TestInspectionFault {
    fn drop(&mut self) {
        std::env::remove_var("REPOSYNC_TEST_INSPECTION_FAULT");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r16_auth_denial_is_distinct_from_transport() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    let _fault = TestInspectionFault::new("remote_auth", &fixture.bridge).await;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "remote_auth_failed"),
        "synthetic auth denial must be distinct from transport: {result:?}"
    );
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R16_AUTH", "reason":"remote_auth_failed",
            "bridge_before_after":before.bridge_sha, "svn_revision_before_after":before.svn_rev,
            "mapping_count_before_after":before.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r16_fetch_failure_does_not_use_stale_ref() {
    let fixture = QualifiedPair::new().await;
    git_cli(&fixture.bridge, &["fetch", "origin", "main"]);
    let before = fixture.snapshot().await;
    let _fault = TestInspectionFault::new("remote_fetch", &fixture.bridge).await;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "remote_fetch_failed"),
        "failed fresh fetch must not use stale tracking ref: {result:?}"
    );
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R16_FETCH", "reason":"remote_fetch_failed",
            "bridge_before_after":before.bridge_sha, "svn_revision_before_after":before.svn_rev,
            "mapping_count_before_after":before.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_missing_checkpoint_object_blocks() {
    let fixture = QualifiedPair::new().await;
    let absent = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let repo_rev = fixture.engine.db().get_repo_watermark("pair").unwrap().0;
    fixture
        .engine
        .db()
        .update_repo_watermark("pair", repo_rev, absent)
        .unwrap();
    assert_pair_blocked_without_damage(&fixture, "missing_checkpoint_object").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_missing_repository_cursor_does_not_borrow_global() {
    let fixture = QualifiedPair::new().await;
    fixture
        .engine
        .db()
        .set_state("last_git_hash", &fixture.imported_base)
        .unwrap();
    fixture
        .engine
        .db()
        .update_repo_watermark("pair", 2, "")
        .unwrap();
    assert_pair_blocked_without_damage(&fixture, "missing_checkpoint").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_ambiguous_repository_cursor_blocks() {
    let fixture = QualifiedPair::new().await;
    let other = git_output(&fixture.bridge, &["rev-parse", "HEAD^"]);
    set_inbound_git_sha_kv_only(fixture.engine.db(), "pair", &other);
    assert_pair_blocked_without_damage(&fixture, "ambiguous_checkpoint").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_shallow_history_blocks() {
    let fixture = QualifiedPair::new().await;
    std::fs::write(
        fixture.bridge.join(".git/shallow"),
        format!("{}\n", fixture.imported_base),
    )
    .unwrap();
    assert_pair_blocked_without_damage(&fixture, "incomplete_history").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_ancestry_command_error_is_not_rewrite() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    let _fault = TestInspectionFault::new("ancestry_exit_128", &fixture.bridge).await;
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ancestry_command_failed"),
        "git command error must be unknown, not a valid negative ancestry: {result:?}"
    );
    assert_eq!(fixture.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_ANCESTRY_ERROR", "reason":"ancestry_command_failed",
            "bridge_before_after":before.bridge_sha, "svn_revision_before_after":before.svn_rev,
            "mapping_count_before_after":before.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r09_local_dirty_index_and_unpublished_commit_preserved() {
    for kind in ["dirty", "staged", "unpublished"] {
        let fixture = QualifiedPair::new().await;
        let file = fixture.bridge.join(format!("{kind}.txt"));
        std::fs::write(&file, format!("{kind}\n")).unwrap();
        if kind == "staged" || kind == "unpublished" {
            git_cli(
                &fixture.bridge,
                &["add", file.file_name().unwrap().to_str().unwrap()],
            );
        }
        if kind == "unpublished" {
            git_cli(
                &fixture.bridge,
                &["commit", "-m", "Unpublished bridge commit"],
            );
        }
        let reason = if kind == "unpublished" {
            "unpublished_local_history"
        } else {
            "local_dirty"
        };
        assert_pair_blocked_without_damage(&fixture, reason).await;
        assert_eq!(std::fs::read_to_string(file).unwrap(), format!("{kind}\n"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_replayed() {
    let fixture = QualifiedPair::new().await;
    let before = fixture.snapshot().await;
    git_cli(&fixture.developer, &["checkout", "-b", "side"]);
    fixture.developer_commit("side.txt", "side\n", "Side change");
    git_cli(&fixture.developer, &["checkout", "main"]);
    fixture.developer_commit("main.txt", "main\n", "Main change");
    git_cli(
        &fixture.developer,
        &["merge", "--no-ff", "side", "-m", "Merge side"],
    );
    let merge_tip = get_head_sha(&fixture.developer);
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    let after = fixture.snapshot().await;
    assert_eq!(
        stats.git_to_svn_count, 2,
        "side and main carry file deltas; the no-ff merge commit is an empty checkpoint"
    );
    assert_eq!(after.watermark.1, merge_tip);
    assert_eq!(after.bridge_sha, merge_tip);
    assert_eq!(after.svn_rev, before.svn_rev + 2);
    assert!(
        after.mapping_count >= before.mapping_count + 2,
        "each replayed commit must checkpoint, including the empty merge"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_MERGE",
            "p":before.watermark.1,
            "r":merge_tip,
            "git_to_svn_count":2,
            "svn_deltas":2,
            "checkpoint_final":merge_tip,
            "svn_revision_before_after":before.svn_rev,
            "svn_revision_final":after.svn_rev,
            "mapping_before":before.mapping_count,
            "mapping_after":after.mapping_count,
            "merge_dag_replayed":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_older_side_replayed_with_delta() {
    let fixture = QualifiedPair::new().await;
    let checkpoint = fixture.imported_base.clone();
    let commit_tree = |tree: &str, parents: &[&str], message: &str, unix: i64| -> String {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&fixture.developer)
            .args(["commit-tree", tree, "-m", message]);
        for parent in parents {
            command.args(["-p", parent]);
        }
        let output = command
            .env("GIT_AUTHOR_NAME", "Fixture Developer")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture Developer")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_AUTHOR_DATE", unix.to_string())
            .env("GIT_COMMITTER_DATE", unix.to_string())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "commit-tree {message}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    // Unrelated older root Z is reachable from merge M but not from P, so a
    // visited-order stop at P can omit it. Hide/push still lists Z.
    std::fs::write(fixture.developer.join("z-side.txt"), "older side delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "z-side.txt"]);
    let z_tree = git_output(&fixture.developer, &["write-tree"]);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    let z = commit_tree(&z_tree, &[], "Z old side", 1_000_000_000);
    let y = commit_tree(&z_tree, &[&z], "Y old side", 1_000_000_001);
    std::fs::write(fixture.developer.join("b-side.txt"), "mainline delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "b-side.txt"]);
    let b_tree = git_output(&fixture.developer, &["write-tree"]);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    let b = commit_tree(&b_tree, &[&checkpoint], "B mainline", 2_000_000_000);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    std::fs::write(fixture.developer.join("z-side.txt"), "older side delta\n").unwrap();
    std::fs::write(fixture.developer.join("b-side.txt"), "mainline delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "z-side.txt", "b-side.txt"]);
    let merge_tree = git_output(&fixture.developer, &["write-tree"]);
    let merge = commit_tree(&merge_tree, &[&b, &y], "Merge older side", 2_000_000_001);
    git_cli(
        &fixture.developer,
        &["update-ref", "refs/heads/main", &merge],
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let pending = git_output(
        &fixture.developer,
        &[
            "rev-list",
            "--topo-order",
            &format!("{checkpoint}..{merge}"),
        ],
    );
    assert!(
        pending.lines().any(|line| line == z),
        "ancestry frontier must include older pending {z}; pending={pending}"
    );
    let before = fixture.snapshot().await;
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    let after = fixture.snapshot().await;
    assert!(
        stats.git_to_svn_count >= 1,
        "older side Z must produce a Git→SVN write, not just checkpoint ordering"
    );
    assert_eq!(
        after.watermark.1, merge,
        "older side Z, Y, mainline B, and merge must all checkpoint without skipping Z"
    );
    assert_eq!(after.bridge_sha, merge);
    assert!(
        after.mapping_count > before.mapping_count,
        "Z-side delta must advance mappings when replayed"
    );
    let svn_tree = svn_tree(&fixture, after.svn_rev).await;
    assert_eq!(
        svn_tree.get("z-side.txt").map(|content| content.as_slice()),
        Some(b"older side delta\n".as_ref()),
        "Z-side tree delta must be present in SVN, not only mainline B"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_MERGE_OLDER_SIDE",
            "p":checkpoint,
            "r":merge,
            "older_side":z,
            "git_to_svn_count":stats.git_to_svn_count,
            "checkpoint_final":merge,
            "pending_commits":4,
            "svn_revision_before_after":before.svn_rev,
            "svn_revision_final":after.svn_rev,
            "mapping_before":before.mapping_count,
            "mapping_after":after.mapping_count,
            "z_side_in_svn":true,
            "older_side_replayed":true
        })
    );
}

async fn push_older_side_merge_dag_fixture(fixture: &QualifiedPair) -> (String, String, String) {
    let checkpoint = fixture.imported_base.clone();
    let tree = git_output(&fixture.developer, &["rev-parse", "HEAD^{tree}"]);
    let commit_tree = |parents: &[&str], message: &str, unix: i64| -> String {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&fixture.developer)
            .args(["commit-tree", &tree, "-m", message]);
        for parent in parents {
            command.args(["-p", parent]);
        }
        let output = command
            .env("GIT_AUTHOR_NAME", "Fixture Developer")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture Developer")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_AUTHOR_DATE", unix.to_string())
            .env("GIT_COMMITTER_DATE", unix.to_string())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "commit-tree {message}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let z = commit_tree(&[], "Z old side", 1_000_000_000);
    let y = commit_tree(&[&z], "Y old side", 1_000_000_001);
    let b = commit_tree(&[&checkpoint], "B mainline", 2_000_000_000);
    let merge = commit_tree(&[&b, &y], "Merge older side", 2_000_000_001);
    git_cli(
        &fixture.developer,
        &["update-ref", "refs/heads/main", &merge],
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    (checkpoint, z, merge)
}

fn git_replay_continuation_json(fixture: &QualifiedPair) -> Option<serde_json::Value> {
    let key = reposync_core::pending_frontier::GitReplayContinuation::state_key(&fixture.repo_id);
    fixture
        .engine
        .db()
        .get_state(&key)
        .ok()
        .flatten()
        .map(|raw| serde_json::from_str(&raw).unwrap())
}

async fn assert_merge_dag_continuation_drains_without_reorder(cap: usize) {
    let fixture = QualifiedPair::new().await;
    let _cap_guard = PendingCapGuard::new(&fixture.engine, cap);
    let (checkpoint, z, merge) = push_older_side_merge_dag_fixture(&fixture).await;
    let before = fixture.snapshot().await;
    let mut batches = Vec::new();
    let mut cycles = 0;
    while fixture.snapshot().await.watermark.1 != merge {
        cycles += 1;
        assert!(
            cycles <= 8,
            "cap={cap} must drain within a bounded number of cycles"
        );
        let stats = fixture.engine.run_sync_cycle().await.unwrap();
        batches.push(stats.git_to_svn_count);
        if !stats.git_replay_has_more {
            break;
        }
    }
    let after = fixture.snapshot().await;
    assert!(
        batches.len() > 1,
        "cap={cap} must require multiple batches, got {batches:?}"
    );
    assert_eq!(after.watermark.1, merge);
    assert_eq!(after.bridge_sha, merge);
    assert_ne!(
        after.watermark.1, before.watermark.1,
        "replay must advance the handled checkpoint"
    );
    assert!(
        git_replay_continuation_json(&fixture).is_none(),
        "continuation state must clear after the frontier drains"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_MERGE_DAG_CONTINUATION",
            "p":checkpoint,
            "r":merge,
            "older_side":z,
            "pending_cap":cap,
            "pending_commits":4,
            "batches":batches,
            "merge_dag_continuation":true
        })
    );
}

/// Merge-DAG backlogs beyond the replay cap continue in deterministic batches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_continuation_batched() {
    assert_merge_dag_continuation_drains_without_reorder(3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_continuation_batched_cap1() {
    assert_merge_dag_continuation_drains_without_reorder(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_continuation_batched_cap2() {
    assert_merge_dag_continuation_drains_without_reorder(2).await;
}

fn git_to_svn_applied_count(fixture: &QualifiedPair, sha: &str) -> i64 {
    fixture
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'git_to_svn' AND status = 'applied'",
            rusqlite::params![fixture.repo_id, sha],
            |row| row.get(0),
        )
        .unwrap()
}

fn handled_git_no_target_exists(fixture: &QualifiedPair, sha: &str) -> bool {
    let key = format!("handled_git_no_target_{}_{}", fixture.repo_id, sha);
    fixture.engine.db().get_state(&key).ok().flatten().is_some()
}

fn delete_git_replay_continuation(fixture: &QualifiedPair) {
    let key = reposync_core::pending_frontier::GitReplayContinuation::state_key(&fixture.repo_id);
    fixture
        .engine
        .db()
        .conn()
        .execute("DELETE FROM kv_state WHERE key = ?1", [&key])
        .unwrap();
}

async fn push_older_side_merge_dag_fixture_distinct_trees(
    fixture: &QualifiedPair,
) -> (String, String, String, String) {
    let checkpoint = fixture.imported_base.clone();
    let commit_tree = |tree: &str, parents: &[&str], message: &str, unix: i64| -> String {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&fixture.developer)
            .args(["commit-tree", tree, "-m", message]);
        for parent in parents {
            command.args(["-p", parent]);
        }
        let output = command
            .env("GIT_AUTHOR_NAME", "Fixture Developer")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture Developer")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_AUTHOR_DATE", unix.to_string())
            .env("GIT_COMMITTER_DATE", unix.to_string())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "commit-tree {message}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    std::fs::write(fixture.developer.join("z-side.txt"), "older side delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "z-side.txt"]);
    let z_tree = git_output(&fixture.developer, &["write-tree"]);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    let z = commit_tree(&z_tree, &[], "Z old side", 1_000_000_000);
    let y = commit_tree(&z_tree, &[&z], "Y old side", 1_000_000_001);
    std::fs::write(fixture.developer.join("b-side.txt"), "mainline delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "b-side.txt"]);
    let b_tree = git_output(&fixture.developer, &["write-tree"]);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    let b = commit_tree(&b_tree, &[&checkpoint], "B mainline", 2_000_000_000);
    git_cli(&fixture.developer, &["reset", "--hard", &checkpoint]);
    std::fs::write(fixture.developer.join("z-side.txt"), "older side delta\n").unwrap();
    std::fs::write(fixture.developer.join("b-side.txt"), "mainline delta\n").unwrap();
    git_cli(&fixture.developer, &["add", "z-side.txt", "b-side.txt"]);
    let merge_tree = git_output(&fixture.developer, &["write-tree"]);
    let merge = commit_tree(&merge_tree, &[&b, &y], "Merge older side", 2_000_000_001);
    git_cli(
        &fixture.developer,
        &["update-ref", "refs/heads/main", &merge],
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    (checkpoint, z, b, merge)
}

async fn assert_merge_dag_continuation_drains_without_duplicate_applies(cap: usize) {
    let fixture = QualifiedPair::new().await;
    let _cap_guard = PendingCapGuard::new(&fixture.engine, cap);
    let (checkpoint, z, _b, merge) =
        push_older_side_merge_dag_fixture_distinct_trees(&fixture).await;
    let frontier = git_output(
        &fixture.developer,
        &[
            "rev-list",
            "--topo-order",
            &format!("{checkpoint}..{merge}"),
        ],
    );
    let frontier_shas: Vec<String> = frontier
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        frontier_shas.len(),
        4,
        "fixture must expose four pending commits"
    );
    let mut batches = Vec::new();
    let mut cycles = 0;
    while fixture.snapshot().await.watermark.1 != merge {
        cycles += 1;
        assert!(
            cycles <= 8,
            "cap={cap} must drain within a bounded number of cycles"
        );
        let stats = fixture.engine.run_sync_cycle().await.unwrap();
        batches.push(stats.git_to_svn_count);
        for sha in &frontier_shas {
            assert!(
                git_to_svn_applied_count(&fixture, sha) <= 1,
                "cap={cap} must not double-apply {sha}"
            );
            assert!(
                !handled_git_no_target_exists(&fixture, sha)
                    || git_to_svn_applied_count(&fixture, sha) == 0,
                "cap={cap} must not mint duplicate no-target receipts for applied {sha}"
            );
        }
        if !stats.git_replay_has_more {
            break;
        }
    }
    let after = fixture.snapshot().await;
    assert!(
        batches.iter().sum::<usize>() > 0,
        "cap={cap} must perform at least one Git→SVN apply with distinct trees, got {batches:?}"
    );
    assert!(
        batches.len() > 1,
        "cap={cap} must require multiple batches, got {batches:?}"
    );
    assert_eq!(after.watermark.1, merge);
    assert_eq!(after.bridge_sha, merge);
    assert!(
        git_replay_continuation_json(&fixture).is_none(),
        "continuation state must clear after the frontier drains"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_MERGE_DAG_CONTINUATION_DISTINCT",
            "p":checkpoint,
            "r":merge,
            "older_side":z,
            "pending_cap":cap,
            "pending_commits":4,
            "batches":batches,
            "distinct_trees":true
        })
    );
}

/// Merge-DAG continuation with distinct per-commit trees must drain without
/// duplicate Git→SVN applies or no-target receipts when the handled set is honored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_continuation_batched_distinct_trees_cap3() {
    assert_merge_dag_continuation_drains_without_duplicate_applies(3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_merge_dag_continuation_batched_distinct_trees_cap1() {
    assert_merge_dag_continuation_drains_without_duplicate_applies(1).await;
}

/// Missing continuation after a non-covering checkpoint must not re-apply or
/// mint a handled_git_no_target receipt for an already-applied older-side commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_merge_dag_continuation_missing_row_idempotent() {
    let fixture = QualifiedPair::new().await;
    let _cap_guard = PendingCapGuard::new(&fixture.engine, 3);
    let (_checkpoint, z, _b, _merge) =
        push_older_side_merge_dag_fixture_distinct_trees(&fixture).await;
    let first = fixture.engine.run_sync_cycle().await.unwrap();
    assert!(first.git_replay_has_more);
    assert_eq!(
        git_to_svn_applied_count(&fixture, &z),
        1,
        "cycle 1 must apply Z exactly once"
    );
    assert!(
        !handled_git_no_target_exists(&fixture, &z),
        "cycle 1 must not mint handled_git_no_target for Z"
    );
    delete_git_replay_continuation(&fixture);
    let second = fixture.engine.run_sync_cycle().await.unwrap();
    assert!(
        !handled_git_no_target_exists(&fixture, &z),
        "cycle 2 must not mint handled_git_no_target for already-applied Z"
    );
    assert_eq!(
        git_to_svn_applied_count(&fixture, &z),
        1,
        "cycle 2 must not create a duplicate git_to_svn row for Z"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_MERGE_DAG_CONTINUATION_MISSING_ROW",
            "older_side":z,
            "batch_cap":3,
            "first_batch_git_to_svn":first.git_to_svn_count,
            "second_batch_git_to_svn":second.git_to_svn_count,
            "z_git_to_svn_rows":git_to_svn_applied_count(&fixture, &z),
            "z_no_target_receipt":handled_git_no_target_exists(&fixture, &z)
        })
    );
}

/// Partial conflict coverage must fail closed while Git replay continuation is incomplete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_incomplete_conflict_coverage_fail_closed() {
    let fixture = QualifiedPair::new().await;
    let _cap_guard = PendingCapGuard::new(&fixture.engine, 3);
    let _synced =
        fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let (_tip, _chain) = build_linear_commit_chain(&fixture, 7);
    fixture
        .engine
        .set_incomplete_conflict_coverage_test_fault(true);
    let result = fixture.engine.run_sync_cycle().await;
    fixture
        .engine
        .set_incomplete_conflict_coverage_test_fault(false);
    let incomplete = matches!(
        &result,
        Err(SyncError::HistoryBlocked {
            reason,
            ..
        }) if reason == "incomplete_conflict_coverage"
    );
    assert!(
        incomplete,
        "expected incomplete_conflict_coverage, got {result:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_INCOMPLETE_CONFLICT_COVERAGE",
            "batch_cap":3,
            "pending_git_total":7,
            "reason":"incomplete_conflict_coverage"
        })
    );
}

/// Durable merge-DAG continuation survives restart without reordering or skips.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_merge_dag_continuation_survives_restart() {
    let fixture = QualifiedPair::new().await;
    let _cap_guard = PendingCapGuard::new(&fixture.engine, 2);
    let (checkpoint, z, merge) = push_older_side_merge_dag_fixture(&fixture).await;
    let before = fixture.snapshot().await;
    let first = fixture.engine.run_sync_cycle().await.unwrap();
    assert!(first.git_replay_has_more);
    let mid = fixture.snapshot().await;
    assert_ne!(mid.watermark.1, before.watermark.1);
    assert_ne!(mid.watermark.1, merge);
    let continuation = git_replay_continuation_json(&fixture).expect("has_more must persist");
    assert_eq!(continuation["r_admitted"].as_str().unwrap(), merge);
    assert_eq!(continuation["p_origin"].as_str().unwrap(), checkpoint);
    assert!(continuation["merge_dag"].as_bool().unwrap());
    let restarted = reopen_pair(&fixture);
    _cap_guard.apply_to(&restarted);
    let second = restarted.run_sync_cycle().await.unwrap();
    assert!(!second.git_replay_has_more);
    let done = fixture.snapshot().await;
    assert_eq!(done.watermark.1, merge);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_MERGE_DAG_CONTINUATION_RESTART",
            "p":checkpoint,
            "r":merge,
            "older_side":z,
            "batch_cap":2,
            "checkpoint_mid":mid.watermark.1,
            "continuation":continuation,
            "restart_mid_continuation":true
        })
    );
}

/// SVN-only revisions must not defer or starve pending Git replay batches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_drain_git_batch_past_svn_only() {
    let fixture = QualifiedPair::new().await;
    let _cap = PendingCapGuard::new(&fixture.engine, 3);
    let synced = fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let before = fixture.snapshot().await;
    let (tip, chain) = build_linear_commit_chain(&fixture, 7);
    let svn_only = svn_property_only_revision(&fixture.wc);
    assert!(svn_only > before.svn_rev);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert!(
        !stats.deferred_mixed_pending,
        "SVN-only work must not defer Git continuation: {stats:?}"
    );
    assert_eq!(
        stats.git_to_svn_count, 3,
        "Git batch must drain despite SVN-only work: {stats:?}"
    );
    assert!(stats.git_replay_has_more);
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark.1, chain[2]);
    assert_eq!(
        after.svn_rev,
        svn_only + 3,
        "property-only SVN must checkpoint and Git replay must still publish"
    );
    let continuation = git_replay_continuation_json(&fixture).expect("has_more must persist");
    assert_eq!(continuation["r_admitted"].as_str().unwrap(), tip);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_DRAIN_PAST_SVN_ONLY",
            "p":synced,
            "r":tip,
            "batch_cap":3,
            "pending_total":7,
            "svn_only_rev":svn_only,
            "git_to_svn_first_batch":3,
            "deferred_mixed_pending":false,
            "continuation":continuation
        })
    );
}

struct PendingCapGuard<'a> {
    engine: &'a SyncEngine,
    cap: usize,
}

impl<'a> PendingCapGuard<'a> {
    fn new(engine: &'a SyncEngine, cap: usize) -> Self {
        engine.set_pending_commit_cap_override(Some(cap));
        Self { engine, cap }
    }

    fn apply_to(&self, engine: &SyncEngine) {
        engine.set_pending_commit_cap_override(Some(self.cap));
    }
}

impl Drop for PendingCapGuard<'_> {
    fn drop(&mut self) {
        self.engine.set_pending_commit_cap_override(None);
    }
}

fn build_linear_commit_chain(fixture: &QualifiedPair, count: usize) -> (String, Vec<String>) {
    let mut chain = Vec::new();
    for index in 0..count {
        let sha = fixture.developer_commit(
            "backlog.txt",
            &format!("pending line {index}\n"),
            &format!("pending {index}"),
        );
        chain.push(sha);
    }
    let tip = chain.last().cloned().unwrap();
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    (tip, chain)
}

/// Linear histories beyond the reviewed replay cap continue in explicit
/// oldest-first batches instead of failing with unsupported_backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_over_1000_pending_commits_batched() {
    let fixture = QualifiedPair::new().await;
    let _cap = PendingCapGuard::new(&fixture.engine, 3);
    let synced = fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let before = fixture.snapshot().await;
    let (tip, chain) = build_linear_commit_chain(&fixture, 7);

    let first = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        first.git_to_svn_count, 3,
        "first batch must replay exactly cap commits"
    );
    let after_first = fixture.snapshot().await;
    assert_eq!(after_first.watermark.1, chain[2]);
    assert_eq!(after_first.bridge_sha, chain[2]);
    assert_ne!(after_first.bridge_sha, tip);
    assert_eq!(after_first.svn_rev, before.svn_rev + 3);

    let second = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        second.git_to_svn_count, 3,
        "second batch continues the frontier"
    );
    let after_second = fixture.snapshot().await;
    assert_eq!(after_second.watermark.1, chain[5]);

    let third = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(third.git_to_svn_count, 1, "final batch drains the backlog");
    let after_third = fixture.snapshot().await;
    assert_eq!(after_third.watermark.1, tip);
    assert_eq!(after_third.bridge_sha, tip);
    assert_eq!(after_third.svn_rev, before.svn_rev + 7);
    assert_eq!(
        after_third.mapping_count,
        before.mapping_count + 7,
        "each replayed Git commit must add a mapping"
    );

    let idle = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((idle.git_to_svn_count, idle.svn_to_git_count), (0, 0));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_OVERFLOW",
            "p":synced,
            "r":tip,
            "batch_cap":3,
            "pending_total":7,
            "batches":[3,3,1],
            "svn_revision_before_after":before.svn_rev,
            "svn_revision_final":after_third.svn_rev,
            "mapping_before":before.mapping_count,
            "mapping_after":after_third.mapping_count,
            "mapping_delta":7,
            "continuation":true
        })
    );
}

/// Compare the independent Git source chain with both forms of durable team mapping.
/// Reading every row also catches duplicated, reordered or prematurely mapped commits.
async fn assert_linear_batch_frontier(
    fixture: &QualifiedPair,
    before: &PairSnapshot,
    published: &[String],
    tip: &str,
) -> PairSnapshot {
    use reposync_core::db::lineage_checkpoints::{
        git_source_key, load_canonical_lineage, load_directional_checkpoint, load_mapping_outcome,
        CheckpointDirection::GitToSvn, MappingOutcome::AppliedAndVerified,
    };
    let snapshot = fixture.snapshot().await;
    let last = published.last().unwrap();
    let revision = before.svn_rev + published.len() as i64;
    assert_eq!(snapshot.svn_rev, revision);
    assert_eq!(snapshot.remote_sha, tip);
    assert_eq!(&snapshot.bridge_sha, last);
    assert_eq!(&snapshot.watermark.1, last);
    assert_eq!(snapshot.kv_cursor.as_ref(), Some(last));
    assert_eq!(
        snapshot.mapping_count,
        before.mapping_count + published.len() as i64
    );

    let db = fixture.engine.db();
    let lineage = load_canonical_lineage(db, &fixture.repo_id)
        .unwrap()
        .unwrap();
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT svn_rev, git_sha, direction, status FROM sync_records
             WHERE repo_id=?1 AND svn_rev>?2 ORDER BY svn_rev, id",
        )
        .unwrap();
    let mut rows = stmt
        .query(rusqlite::params![fixture.repo_id, before.svn_rev])
        .unwrap();
    for (i, sha) in published.iter().enumerate() {
        let rev = before.svn_rev + i as i64 + 1;
        let row = rows.next().unwrap().expect("missing replay mapping");
        assert_eq!(row.get::<_, i64>(0).unwrap(), rev);
        assert_eq!(&row.get::<_, String>(1).unwrap(), sha, "source at r{rev}");
        assert_eq!(row.get::<_, String>(2).unwrap(), "git_to_svn");
        assert_eq!(row.get::<_, String>(3).unwrap(), "applied");
        let mapping = load_mapping_outcome(
            &conn,
            &lineage.scope_uuid,
            lineage.generation,
            GitToSvn,
            &git_source_key(sha),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (mapping.outcome, mapping.target_svn_rev),
            (AppliedAndVerified, Some(rev))
        );
    }
    assert!(
        rows.next().unwrap().is_none(),
        "unexpected extra replay mapping"
    );
    if last != tip {
        assert!(
            load_mapping_outcome(
                &conn,
                &lineage.scope_uuid,
                lineage.generation,
                GitToSvn,
                &git_source_key(tip)
            )
            .unwrap()
            .is_none(),
            "unreplayed tip already has a canonical mapping"
        );
    }
    let checkpoint =
        load_directional_checkpoint(&conn, &lineage.scope_uuid, lineage.generation, GitToSvn)
            .unwrap()
            .unwrap();
    assert_eq!(checkpoint.handled_source_key, git_source_key(last));
    assert_eq!(
        (checkpoint.outcome, checkpoint.target_svn_rev),
        (AppliedAndVerified, Some(revision))
    );
    snapshot
}

/// Check the complete byte tree at each newly published revision. Keep the oldest
/// and batch-end tree digests in the evidence without printing all 1001 commits.
async fn check_linear_batch_trees(
    fixture: &QualifiedPair,
    baseline: i64,
    chain: &[String],
    positions: std::ops::Range<usize>,
) -> Vec<serde_json::Value> {
    let end = positions.end;
    let mut endpoints = Vec::new();
    for index in positions {
        let sha = &chain[index];
        let rev = baseline + index as i64 + 1;
        let source = tracked_tree_at(&fixture.bare, sha);
        assert_eq!(
            source["backlog.txt"],
            format!("pending line {index}\n").as_bytes()
        );
        assert_eq!(
            svn_tree(fixture, rev).await,
            source,
            "Git {sha} versus SVN r{rev}"
        );
        if index == 0 || index + 1 == end {
            endpoints.push(serde_json::json!({"position":index + 1, "git":sha, "svn":rev, "tree":tree_hashes(&source)}));
        }
    }
    endpoints
}

/// Qualify the actual 1000-commit default batch, then reopen the production
/// engine and its SQLite state to finish the last commit and two quiet cycles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_over_1000_pending_commits_default_cap() {
    use reposync_core::pending_frontier::{GitReplayContinuation, DEFAULT_PENDING_COMMIT_CAP};
    assert_eq!(DEFAULT_PENDING_COMMIT_CAP, 1000);
    let mut fixture = QualifiedPair::new().await;
    let synced = fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let before = fixture.snapshot().await;
    let (tip, chain) = build_linear_commit_chain(&fixture, 1001);
    let range = format!("{synced}..{tip}");
    assert_eq!(
        git_output(&fixture.bare, &["rev-list", "--reverse", &range]),
        chain.join("\n")
    );
    assert_eq!(chain.len(), 1001);

    let first = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((first.git_to_svn_count, first.svn_to_git_count), (1000, 0));
    assert_eq!(first.git_pending_total, 1001);
    assert!(first.git_replay_has_more);
    let mid = assert_linear_batch_frontier(&fixture, &before, &chain[..1000], &tip).await;
    let mut endpoints = check_linear_batch_trees(&fixture, before.svn_rev, &chain, 0..1000).await;

    let config = fixture.engine.config().clone();
    drop(fixture.engine);
    fixture.engine = open_persisted_pair(
        config,
        &fixture.db_path,
        &fixture.bridge,
        &fixture.svn_url,
        &fixture.repo_id,
    );
    let key = GitReplayContinuation::state_key(&fixture.repo_id);
    let state = fixture
        .engine
        .db()
        .get_state(&key)
        .unwrap()
        .expect("persisted partial batch");
    let continuation: GitReplayContinuation = serde_json::from_str(&state).unwrap();
    assert_eq!(continuation.p_origin, synced);
    assert_eq!(continuation.r_admitted, tip);
    assert!(!continuation.merge_dag);
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repo_watermark(&fixture.repo_id)
            .unwrap(),
        mid.watermark
    );

    let second = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((second.git_to_svn_count, second.svn_to_git_count), (1, 0));
    assert!(!second.git_replay_has_more);
    let done = assert_linear_batch_frontier(&fixture, &before, &chain, &tip).await;
    endpoints.extend(check_linear_batch_trees(&fixture, before.svn_rev, &chain, 1000..1001).await);
    assert!(fixture.engine.db().get_state(&key).unwrap().is_none());

    let mut quiet_watermarks = Vec::new();
    for _ in 0..2 {
        let idle = fixture.engine.run_sync_cycle().await.unwrap();
        assert_eq!((idle.git_to_svn_count, idle.svn_to_git_count), (0, 0));
        assert!(!idle.git_replay_has_more);
        let quiet = assert_linear_batch_frontier(&fixture, &before, &chain, &tip).await;
        assert_eq!(quiet.repo_sync_count, done.repo_sync_count);
        assert_eq!(quiet.remote_tree, done.remote_tree);
        assert_eq!(quiet.bridge_tree, done.bridge_tree);
        assert!(fixture.engine.db().get_state(&key).unwrap().is_none());
        quiet_watermarks.push(quiet.watermark);
    }
    assert_eq!(quiet_watermarks[0], quiet_watermarks[1]);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_DEFAULT_CAP_1001", "p":synced, "r":tip,
            "batch_cap":DEFAULT_PENDING_COMMIT_CAP, "pending_total":first.git_pending_total,
            "batches":[first.git_to_svn_count,second.git_to_svn_count], "cap_override":false,
            "svn_revision_before_after":before.svn_rev, "svn_revision_final":done.svn_rev,
            "mapping_before":before.mapping_count, "mapping_after":done.mapping_count,
            "mapping_delta":done.mapping_count-before.mapping_count, "continuation":true,
            "reopened_p":continuation.p_origin, "reopened_r":continuation.r_admitted,
            "mid_watermark":mid.watermark, "final_watermark":done.watermark,
            "checked_git_svn_trees":chain.len(), "endpoints":endpoints, "quiet_watermarks":quiet_watermarks
        })
    );
}

/// While Git replay continuation is incomplete, pending SVN work must defer the
/// whole cycle with no bridge reset and no opposite-direction writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_continuation_mixed_pending_fail_closed() {
    let fixture = QualifiedPair::new().await;
    let _cap = PendingCapGuard::new(&fixture.engine, 3);
    let synced = fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let baseline = fixture.snapshot().await;
    let (_tip, chain) = build_linear_commit_chain(&fixture, 7);
    let pending_svn = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "pending SVN during continuation\n",
        "Pending SVN during Git continuation",
    );
    let before = fixture.snapshot().await;

    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (0, 0),
        "mixed pending must defer the cycle with no mutation"
    );
    assert!(stats.git_replay_has_more, "continuation must be visible");
    assert!(stats.deferred_mixed_pending, "deferral must be visible");
    assert_eq!(stats.git_pending_total, 7);
    let after = fixture.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.watermark, before.watermark);
    assert_eq!(after.bridge_sha, before.bridge_sha);
    assert_eq!(after.mapping_count, before.mapping_count);
    assert!(
        pending_svn > baseline.svn_rev,
        "fixture must have pending SVN work"
    );
    assert!(
        chain.len() > 3,
        "fixture must leave Git continuation pending after the first batch"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_CONTINUATION_MIXED_PENDING",
            "p":synced,
            "pending_git_total":7,
            "batch_cap":3,
            "pending_svn":pending_svn,
            "bridge_before_after":before.bridge_sha,
            "watermark_before_after":before.watermark.1,
            "svn_revision_before_after":before.svn_rev,
            "mapping_before_after":before.mapping_count,
            "deferred_mixed_pending":true
        })
    );
}

/// Continuation state is durable across restart via the handled Git checkpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r66_team_history_continuation_survives_restart() {
    let fixture = QualifiedPair::new().await;
    let _cap = PendingCapGuard::new(&fixture.engine, 3);
    let synced = fixture.developer_commit("feature.txt", "first version\n", "Handled Git baseline");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let before = fixture.snapshot().await;
    let (tip, chain) = build_linear_commit_chain(&fixture, 7);

    let first = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(first.git_to_svn_count, 3);
    let mid = fixture.snapshot().await;
    assert_eq!(mid.watermark.1, chain[2]);

    let restarted = reopen_pair(&fixture);
    _cap.apply_to(&restarted);
    let second = restarted.run_sync_cycle().await.unwrap();
    assert_eq!(second.git_to_svn_count, 3);
    let after_restart = fixture.snapshot().await;
    assert_eq!(after_restart.watermark.1, chain[5]);

    let third = restarted.run_sync_cycle().await.unwrap();
    assert_eq!(third.git_to_svn_count, 1);
    let done = fixture.snapshot().await;
    assert_eq!(done.watermark.1, tip);
    assert_eq!(done.svn_rev, before.svn_rev + 7);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R66_TEAM_CONTINUATION_RESTART",
            "p":synced,
            "r":tip,
            "batch_cap":3,
            "pending_total":7,
            "checkpoint_after_first_batch":chain[2],
            "checkpoint_after_restart_batch":chain[5],
            "checkpoint_final":tip,
            "svn_revision_before_after":before.svn_rev,
            "svn_revision_final":done.svn_rev,
            "restart_mid_continuation":true
        })
    );
}

/// Legacy unsupported_backlog durable blocks must survive restart and refuse
/// even when the live remote later looks linear and admissible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_durable_backlog_block_survives_restart() {
    let fixture = QualifiedPair::new().await;
    let synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let (blocked_tip, _) = build_linear_commit_chain(&fixture, 7);
    let block = serde_json::json!({
        "state": "reconciliation_required",
        "reason": "unsupported_backlog",
        "detail": reposync_core::pending_frontier::DETAIL_BACKLOG,
        "repo_id": fixture.repo_id,
        "p_handled": synced,
        "r_fresh_remote": blocked_tip,
        "durable": true,
    });
    fixture
        .engine
        .db()
        .set_state(
            &format!("team_history_block_{}", fixture.repo_id),
            &block.to_string(),
        )
        .unwrap();
    let quarantined = fixture.snapshot().await;

    git_cli(&fixture.developer, &["reset", "--hard", &synced]);
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        synced,
        "live remote restored to the handled checkpoint"
    );
    retarget_bridge_remote_observation(&fixture.bridge, &synced, "main");

    let restarted = reopen_pair(&fixture);
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "unsupported_backlog"
        ),
        "restored linear remote must still be refused from the durable block: {result:?}"
    );
    let still = history_block_json(&fixture);
    assert_eq!(still["r_fresh_remote"], blocked_tip);
    assert_eq!(fixture.snapshot().await.svn_rev, quarantined.svn_rev);
    assert_eq!(fixture.snapshot().await.watermark, quarantined.watermark);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_DURABLE_BACKLOG_BLOCK",
            "p":synced,
            "blocked_r":blocked_tip,
            "restored_remote":synced,
            "reason":"unsupported_backlog",
            "durable":true,
            "restart_without_live_backlog":true,
            "seeded_legacy_block":true,
            "svn_revision_before_after":quarantined.svn_rev,
            "watermark_before_after":quarantined.watermark
        })
    );
}

/// Legacy unsupported_merge_dag durable blocks must survive restart and refuse
/// even when the live remote later looks linear and admissible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_durable_unsupported_history_block_survives_restart() {
    let fixture = QualifiedPair::new().await;
    let synced = fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    git_cli(&fixture.developer, &["checkout", "-b", "side"]);
    fixture.developer_commit("side.txt", "side\n", "Side change");
    git_cli(&fixture.developer, &["checkout", "main"]);
    fixture.developer_commit("main.txt", "main\n", "Main change");
    git_cli(
        &fixture.developer,
        &["merge", "--no-ff", "side", "-m", "Merge side"],
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let merge_tip = get_head_sha(&fixture.developer);
    let block = serde_json::json!({
        "state": "reconciliation_required",
        "reason": "unsupported_merge_dag",
        "detail": reposync_core::pending_frontier::DETAIL_MERGE_DAG,
        "repo_id": fixture.repo_id,
        "p_handled": synced,
        "r_fresh_remote": merge_tip,
        "durable": true,
    });
    fixture
        .engine
        .db()
        .set_state(
            &format!("team_history_block_{}", fixture.repo_id),
            &block.to_string(),
        )
        .unwrap();
    let quarantined = fixture.snapshot().await;

    git_cli(&fixture.developer, &["reset", "--hard", &synced]);
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        synced,
        "live remote restored to the handled checkpoint"
    );
    retarget_bridge_remote_observation(&fixture.bridge, &synced, "main");

    let restarted = reopen_pair(&fixture);
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "unsupported_merge_dag"
        ),
        "restored linear remote must still be refused from the durable block: {result:?}"
    );
    assert_eq!(fixture.snapshot().await.svn_rev, quarantined.svn_rev);
    assert_eq!(fixture.snapshot().await.watermark, quarantined.watermark);
    assert_eq!(
        fixture.snapshot().await.mapping_count,
        quarantined.mapping_count
    );
    assert_eq!(
        git_output(&fixture.bridge, &["rev-parse", "HEAD"]),
        quarantined.bridge_sha,
        "bridge must not reset after restored remote"
    );
    let still = history_block_json(&fixture);
    assert_eq!(still["state"], "reconciliation_required");
    assert_eq!(still["r_fresh_remote"], merge_tip);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_DURABLE_UNSUPPORTED_BLOCK",
            "p":synced,
            "blocked_r":merge_tip,
            "restored_remote":synced,
            "reason":"unsupported_merge_dag",
            "durable":true,
            "restart_without_live_merge_dag":true,
            "seeded_legacy_block":true,
            "svn_revision_before_after":quarantined.svn_rev,
            "watermark_before_after":quarantined.watermark,
            "mapping_count_before_after":quarantined.mapping_count
        })
    );
}

struct TestFetchPendingFault {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl TestFetchPendingFault {
    async fn new(bridge: &Path) -> Self {
        static FAULT_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        let guard = FAULT_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let repo_path = GitClient::new(bridge)
            .expect("bridge git client")
            .repo_path()
            .to_string_lossy()
            .to_string();
        std::env::set_var("REPOSYNC_TEST_FETCH_PENDING_FAULT", repo_path);
        Self { _guard: guard }
    }
}

impl Drop for TestFetchPendingFault {
    fn drop(&mut self) {
        std::env::remove_var("REPOSYNC_TEST_FETCH_PENDING_FAULT");
    }
}

/// fetch_git_changes must persist UnsupportedHistory the same way inspect does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_fetch_time_history_block_persists() {
    let fixture = QualifiedPair::new().await;
    fixture.developer_commit("feature.txt", "pending\n", "Linear pending commit");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let _fault = TestFetchPendingFault::new(&fixture.bridge).await;
    assert_pair_blocked_without_damage(&fixture, "unsupported_merge_dag").await;
    let block = history_block_json(&fixture);
    assert_eq!(block["state"], "reconciliation_required");
    assert_eq!(block["durable"], true);
    assert_eq!(block["reason"], "unsupported_merge_dag");
    let quarantined = fixture.snapshot().await;
    drop(_fault);

    let restarted = reopen_pair(&fixture);
    let result = restarted.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "unsupported_merge_dag"
        ),
        "fetch-time durable block must survive restart: {result:?}"
    );
    assert_eq!(fixture.snapshot().await.svn_rev, quarantined.svn_rev);
    assert_eq!(fixture.snapshot().await.watermark, quarantined.watermark);
    assert_eq!(
        fixture.snapshot().await.mapping_count,
        quarantined.mapping_count
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_FETCH_HISTORY_BLOCK",
            "reason":"unsupported_merge_dag",
            "durable":true,
            "fetch_time_path":true,
            "restart_held":true,
            "svn_revision_before_after":quarantined.svn_rev,
            "watermark_before_after":quarantined.watermark,
            "mapping_count_before_after":quarantined.mapping_count
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r17_repository_cursors_remain_scoped() {
    let fixture = QualifiedPair::new().await;
    let other_root = fixture.tmp.path().join("other");
    std::fs::create_dir(&other_root).unwrap();
    let other_svn = create_svn_repo(&other_root);
    let other_wc = other_root.join("wc");
    svn_checkout(&other_svn, &other_wc);
    svn_commit_file(&other_wc, ".gitkeep", "", "Initial other anchor");
    svn_commit_file(
        &other_wc,
        "origin.txt",
        "Other SVN origin\n",
        "Other SVN import",
    );
    let other_bridge = other_root.join("bridge");
    let other_bare = other_root.join("origin.git");
    let other_git = setup_git_with_bare_origin(&other_bridge, &other_bare);
    let other_initial = get_head_sha(&other_bridge);
    let other_db = Database::new(&fixture.db_path).unwrap();
    other_db.initialize().unwrap();
    let mut row = fixture.engine.db().get_repository("pair").unwrap().unwrap();
    row.id = "other".into();
    row.name = "other qualified pair".into();
    row.svn_url = other_svn.clone();
    row.git_repo = other_bare.to_string_lossy().to_string();
    {
        let other_svn_repo = other_root.join("svn_repo");
        let svnlook_uuid = std::process::Command::new("svnlook")
            .args([
                "uuid",
                other_svn_repo
                    .to_str()
                    .expect("R17 other svn_repo path is utf-8"),
            ])
            .output()
            .expect("svnlook uuid of this R17 other-repo");
        assert!(
            svnlook_uuid.status.success(),
            "svnlook uuid failed for {}: {}",
            other_svn_repo.display(),
            String::from_utf8_lossy(&svnlook_uuid.stderr)
        );
        let captured_uuid = String::from_utf8(svnlook_uuid.stdout)
            .expect("R17 other-repo SVN UUID is utf-8")
            .trim()
            .to_string();
        assert!(
            !captured_uuid.is_empty(),
            "R17 other-repo SVN UUID is empty for {}",
            other_svn_repo.display()
        );
        assert_eq!(row.id, "other", "R17 seeded row.id must be other");
        reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
            &other_db,
            &row.id,
            &captured_uuid,
        )
        .unwrap_or_else(|error| {
            panic!("record independently established SVN UUID for other: {error}")
        });
    }
    row.last_svn_rev = 1;
    row.last_git_sha = other_initial;
    row.total_syncs = 0;
    other_db.insert_repository(&row).unwrap();
    let mut other_config = make_app_config(&other_svn, &other_root);
    other_config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut other_engine = SyncEngine::new(
        other_config,
        other_db,
        SvnClient::new(&other_svn, "", ""),
        other_git,
        Arc::new(make_identity_mapper()),
    );
    other_engine.set_repo_id("other".into());
    assert_eq!(
        other_engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let other_import = get_head_sha(&other_bridge);
    assert_eq!(
        other_engine.db().get_repo_watermark("other").unwrap(),
        (2, other_import.clone())
    );

    // A global cursor for pair one must never become pair two's missing P.
    fixture
        .engine
        .db()
        .set_state("last_git_hash", &fixture.imported_base)
        .unwrap();
    other_engine
        .db()
        .update_repo_watermark("other", 2, "")
        .unwrap();
    let result = other_engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::HistoryBlocked { reason, .. }) if reason == "missing_checkpoint"),
        "other pair borrowed a global cursor: {result:?}"
    );
    assert_eq!(
        SvnClient::new(&other_svn, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        2
    );
    other_engine
        .db()
        .update_repo_watermark("other", 2, &other_import)
        .unwrap();

    // Pair one is blocked, while the separately proven pair still syncs.
    let absent = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fixture
        .engine
        .db()
        .update_repo_watermark("pair", 2, absent)
        .unwrap();
    assert_pair_blocked_without_damage(&fixture, "missing_checkpoint_object").await;
    let other_developer = other_root.join("developer");
    let clone = Command::new("git")
        .args([
            "clone",
            "-b",
            "main",
            other_bare.to_str().unwrap(),
            other_developer.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(clone.status.success());
    std::fs::write(other_developer.join("feature.txt"), "one\n").unwrap();
    git_cli(&other_developer, &["add", "feature.txt"]);
    git_cli(&other_developer, &["commit", "-m", "Other first"]);
    let first = get_head_sha(&other_developer);
    std::fs::write(other_developer.join("feature.txt"), "two\n").unwrap();
    git_cli(&other_developer, &["commit", "-am", "Other second"]);
    let second = get_head_sha(&other_developer);
    git_cli(&other_developer, &["push", "origin", "main"]);
    assert_eq!(
        other_engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        2
    );
    assert_eq!(
        other_engine.db().get_repo_watermark("other").unwrap().1,
        second
    );
    assert_eq!(
        SvnClient::new(&other_svn, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        4
    );
    for sha in [&first, &second] {
        let mapped: i64 = other_engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'other' AND direction = 'git_to_svn' AND git_sha = ?1",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(mapped, 1);
    }
    assert_pair_blocked_without_damage(&fixture, "missing_checkpoint_object").await;
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R17_SCOPING", "blocked_pair":"pair", "healthy_pair":"other",
            "other_p_before":other_import, "other_r_after":second,
            "other_svn_before":2, "other_svn_after":4,
            "global_cursor_not_borrowed":true, "first_pair_still_blocked":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_two_repos_equal_revision_import_completion_scoped() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("scoped-import.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();

    let a_root = tmp.path().join("a");
    let b_root = tmp.path().join("b");
    std::fs::create_dir_all(&a_root).unwrap();
    std::fs::create_dir_all(&b_root).unwrap();
    for (id, svn_url, bare) in [
        ("repo_a", create_svn_repo(&a_root), tmp.path().join("a.git")),
        ("repo_b", create_svn_repo(&b_root), tmp.path().join("b.git")),
    ] {
        let wc = tmp.path().join(format!("{id}_wc"));
        svn_checkout(&svn_url, &wc);
        svn_commit_file(&wc, "seed.txt", "seed\n", "Seed");
        svn_commit_file(&wc, "origin.txt", "origin\n", "Origin");
        let bridge = tmp.path().join(format!("{id}_bridge"));
        let git = init_git_from_svn_export(&wc, &bridge, &bare);
        let imported = get_head_sha(&bridge);
        drop(git);
        db.insert_repository(&Repository {
            id: id.into(),
            name: id.into(),
            svn_url,
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        if id == "repo_a" {
            seed_svn_to_git_baseline(&db, id, 2, &imported);
            db.conn()
                .execute(
                    "UPDATE repositories SET last_sync_at=datetime('now') WHERE id=?1",
                    [id],
                )
                .unwrap();
        }
    }

    db.set_state("last_svn_rev", "2").unwrap();
    db.set_watermark("svn_rev", "2").unwrap();

    assert_eq!(
        resolve_repo_import_baseline(&db, "repo_a").unwrap(),
        RepoImportBaseline::Verified {
            svn_rev: 2,
            git_sha: db.get_repo_watermark("repo_a").unwrap().1,
        }
    );
    assert_eq!(
        resolve_repo_import_baseline(&db, "repo_b").unwrap(),
        RepoImportBaseline::Pending
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_EQUAL_REVISION_SCOPED",
            "repo_a":"verified",
            "repo_b":"pending",
            "global_svn_rev":2,
            "equal_revision_numbers":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_global_svn_watermark_not_adopted_without_scoped_state() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("global-watermark.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_repository(&Repository {
        id: "pending".into(),
        name: "pending".into(),
        svn_url: "file:///svn".into(),
        svn_branch: "trunk".into(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: "repo.git".into(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.set_state("last_svn_rev", "9").unwrap();
    db.set_watermark("svn_rev", "9").unwrap();

    assert_eq!(
        resolve_repo_import_baseline(&db, "pending").unwrap(),
        RepoImportBaseline::Pending
    );

    db.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=2,last_git_sha=?1,last_sync_at=datetime('now') WHERE id='pending'",
            ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
        )
        .unwrap();
    let upgraded = resolve_repo_import_baseline(&db, "pending").unwrap();
    assert_eq!(
        upgraded,
        RepoImportBaseline::Verified {
            svn_rev: 2,
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        }
    );
    assert_eq!(
        db.get_state("last_svn_rev_pending").unwrap(),
        Some("2".into())
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_GLOBAL_NOT_ADOPTED",
            "pending_with_global_only":"pending",
            "column_without_scoped_kv":"verified_after_backfill"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_single_repo_import_then_noop_sync() {
    let fixture = QualifiedPair::new().await;
    assert!(resolve_repo_import_baseline(fixture.engine.db(), "pair")
        .unwrap()
        .is_verified());
    let noop = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(noop.svn_to_git_count, 0);
    assert_eq!(noop.git_to_svn_count, 0);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_SINGLE_IMPORT_NOOP",
            "second_svn_to_git":noop.svn_to_git_count,
            "verified_baseline":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_post_import_svn_to_git_stays_verified() {
    let fixture = QualifiedPair::new().await;
    assert!(resolve_repo_import_baseline(fixture.engine.db(), "pair")
        .unwrap()
        .is_verified());
    let svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "Post-import SVN change\n",
        "Post-import SVN change",
    );
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    let emitted = get_head_sha(&fixture.bridge);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap(),
        (svn_rev, emitted.clone())
    );
    assert_eq!(
        fixture.engine.db().get_state("last_svn_rev_pair").unwrap(),
        Some(svn_rev.to_string())
    );
    let baseline = resolve_repo_import_baseline(fixture.engine.db(), "pair").unwrap();
    assert!(
        baseline.is_verified(),
        "post-import svn-to-git must stay verified, not reconciliation_required: {baseline:?}"
    );
    let mapped: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND svn_rev = ?1 AND git_sha = ?2 AND status = 'applied'",
        rusqlite::params![svn_rev, emitted],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(mapped, 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_POST_IMPORT_SVN_TO_GIT",
            "svn_rev":svn_rev,
            "git_sha":emitted,
            "verified_baseline":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_columns_only_watermark_backfill_becomes_verified() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("columns-only.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_repository(&Repository {
        id: "legacy".into(),
        name: "legacy".into(),
        svn_url: "file:///svn".into(),
        svn_branch: "trunk".into(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: "repo.git".into(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.set_state("last_svn_rev", "9").unwrap();
    db.set_watermark("svn_rev", "9").unwrap();
    db.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=2,last_git_sha=?1,last_sync_at=datetime('now') WHERE id='legacy'",
            ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
        )
        .unwrap();
    assert_eq!(
        resolve_repo_import_baseline(&db, "legacy").unwrap(),
        RepoImportBaseline::Verified {
            svn_rev: 2,
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        }
    );
    assert_eq!(
        db.get_state("last_svn_rev_legacy").unwrap(),
        Some("2".into())
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_COLUMNS_ONLY_BACKFILL",
            "scoped_svn_rev":2,
            "verified_baseline":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_global_recovery_columns_only_does_not_mint_scoped_state() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("global-recovery.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_repository(&Repository {
        id: "recovery".into(),
        name: "recovery".into(),
        svn_url: "file:///svn".into(),
        svn_branch: "trunk".into(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: "repo.git".into(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.set_watermark("svn_rev", "9").unwrap();
    db.set_watermark("git_sha", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .unwrap();
    assert!(recover_repo_watermark_from_global_migration(&db, "recovery").unwrap());
    assert_eq!(db.get_state("last_svn_rev_recovery").unwrap(), None);
    assert_eq!(
        resolve_repo_import_baseline(&db, "recovery").unwrap(),
        RepoImportBaseline::Pending
    );

    let git_dir = tmp.path().join("git-repo");
    std::fs::create_dir_all(&git_dir).unwrap();
    git_cli(&git_dir, &["init", "-b", "main"]);
    git_cli(
        &git_dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "[reposync] synced from SVN r12",
        ],
    );
    assert!(recover_repo_watermark_from_git_log_scan(&db, "recovery", &git_dir).unwrap());
    assert_eq!(db.get_state("last_svn_rev_recovery").unwrap(), None);
    assert_eq!(
        resolve_repo_import_baseline(&db, "recovery").unwrap(),
        RepoImportBaseline::Pending
    );
    assert_eq!(
        db.get_repository("recovery").unwrap().unwrap().last_svn_rev,
        12
    );
    assert!(db
        .get_repository("recovery")
        .unwrap()
        .unwrap()
        .last_git_sha
        .is_empty());

    persist_git_log_auto_detect_watermark(&db, Some("recovery"), 15).unwrap();
    assert_eq!(db.get_state("last_svn_rev_recovery").unwrap(), None);
    assert_eq!(
        resolve_repo_import_baseline(&db, "recovery").unwrap(),
        RepoImportBaseline::Pending
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_GLOBAL_RECOVERY_COLUMNS_ONLY",
            "scoped_svn_rev":null,
            "baseline":"pending"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_scoped_svn_checkpoint_disagreement_stays_blocked() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("scoped-disagree.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_repository(&Repository {
        id: "split".into(),
        name: "split".into(),
        svn_url: "file:///svn".into(),
        svn_branch: "trunk".into(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: "repo.git".into(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=2,last_git_sha=?1,last_sync_at=datetime('now') WHERE id='split'",
            ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
        )
        .unwrap();
    db.set_state("last_svn_rev_split", "3").unwrap();
    let held = resolve_repo_import_baseline(&db, "split").unwrap();
    assert!(matches!(
        held,
        RepoImportBaseline::ReconciliationRequired {
            reason,
            ..
        } if reason == "conflicting_import_checkpoint"
    ));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_SCOPED_SVN_DISAGREEMENT",
            "reason":"conflicting_import_checkpoint"
        })
    );
}

/// RS-05 / #63: `fetch_svn_changes` must not adopt the global SVN watermark
/// when a team repo lacks verified scoped import proof, even if Git inspect
/// can proceed from a repository column cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_svn_changes_global_watermark_fails_closed() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
    let svn_before = svn_youngest(&svn_url);

    let bridge = tmp.path().join("bridge");
    let bare = tmp.path().join("origin.git");
    let git = init_git_from_svn_export(&wc, &bridge, &bare);
    let git_sha = get_head_sha(&bridge);

    let db_path = tmp.path().join("scoped-fetch.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_repository(&Repository {
        id: "pending".into(),
        name: "pending".into(),
        svn_url: svn_url.clone(),
        svn_branch: String::new(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: git_sha.clone(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.set_state("last_svn_rev", "9").unwrap();
    db.set_watermark("svn_rev", "9").unwrap();

    assert_eq!(
        resolve_repo_import_baseline(&db, "pending").unwrap(),
        RepoImportBaseline::Pending
    );

    let config = make_app_config(&svn_url, tmp.path());
    let mut engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "", ""),
        git,
        Arc::new(make_identity_mapper()),
    );
    engine.set_repo_id("pending".into());

    let result = engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "import_baseline_pending"
        ),
        "global svn_rev must not be adopted via fetch_svn_changes: {result:?}"
    );
    assert_eq!(svn_youngest(&svn_url), svn_before);
    assert_eq!(engine.db().count_sync_records().unwrap(), 0);
    assert_ne!(
        engine.db().get_state("sync_state").unwrap().as_deref(),
        Some("initializing"),
        "pending import must not overwrite shared global sync_state"
    );
    assert_eq!(
        engine
            .db()
            .get_repository("pending")
            .unwrap()
            .unwrap()
            .sync_status,
        "initializing",
        "pending repo must record per-repo initializing status"
    );
    assert_eq!(
        engine.get_status().unwrap().state,
        SyncState::Initializing,
        "get_status must not map initializing to idle"
    );
    assert_eq!(
        engine
            .db()
            .get_repository("pending")
            .unwrap()
            .unwrap()
            .total_errors,
        0,
        "pending baseline must not increment error count"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_SVN_GLOBAL_FAIL_CLOSED",
            "reason":"import_baseline_pending",
            "global_svn_rev":9,
            "svn_revision_before_after":svn_before,
            "sync_records":0,
            "repo_sync_status":"initializing",
            "global_sync_state":engine.db().get_state("sync_state").unwrap()
        })
    );
}

/// RS-05 / #63: verified scoped SVN checkpoint drives `fetch_svn_changes`
/// even when a stale global watermark claims a higher revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_svn_changes_scoped_checkpoint_ignores_global() {
    let fixture = QualifiedPair::new().await;
    fixture.engine.db().set_state("last_svn_rev", "9").unwrap();
    fixture.engine.db().set_watermark("svn_rev", "9").unwrap();

    let svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "Scoped fetch change\n",
        "Scoped fetch change",
    );
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        stats.svn_to_git_count, 1,
        "fetch_svn_changes must advance from scoped checkpoint, not global 9"
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().0,
        svn_rev
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_SVN_SCOPED_IGNORES_GLOBAL",
            "global_svn_rev":9,
            "scoped_svn_rev_before":2,
            "synced_revision":svn_rev,
            "svn_to_git":stats.svn_to_git_count
        })
    );
}

/// RS-05 / #63: one team repo missing scoped SVN proof fails closed while a
/// separately verified pair keeps syncing through the real engine path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_svn_changes_missing_scoped_one_repo_other_syncs() {
    let fixture = QualifiedPair::new().await;
    fixture.engine.db().set_state("last_svn_rev", "9").unwrap();
    fixture.engine.db().set_watermark("svn_rev", "9").unwrap();

    let blocked_root = fixture.tmp.path().join("blocked");
    std::fs::create_dir_all(&blocked_root).unwrap();
    let blocked_svn = create_svn_repo(&blocked_root);
    let blocked_wc = blocked_root.join("wc");
    svn_checkout(&blocked_svn, &blocked_wc);
    svn_commit_file(&blocked_wc, ".gitkeep", "", "Initial blocked anchor");
    svn_commit_file(
        &blocked_wc,
        "origin.txt",
        "Blocked SVN origin\n",
        "Blocked SVN origin",
    );
    let blocked_bridge = blocked_root.join("bridge");
    let blocked_bare = blocked_root.join("origin.git");
    let blocked_git = init_git_from_svn_export(&blocked_wc, &blocked_bridge, &blocked_bare);
    let blocked_head = get_head_sha(&blocked_bridge);
    let blocked_svn_before = svn_youngest(&blocked_svn);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "blocked".into(),
            name: "blocked pair".into(),
            svn_url: blocked_svn.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: blocked_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: blocked_head,
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();

    let mut blocked_config = make_app_config(&blocked_svn, &blocked_root);
    blocked_config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut blocked_engine = SyncEngine::new(
        blocked_config,
        shared_db,
        SvnClient::new(&blocked_svn, "", ""),
        blocked_git,
        Arc::new(make_identity_mapper()),
    );
    blocked_engine.set_repo_id("blocked".into());

    let blocked_result = blocked_engine.run_sync_cycle().await;
    assert!(
        matches!(
            &blocked_result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "import_baseline_pending"
        ),
        "blocked pair must fail closed in fetch_svn_changes: {blocked_result:?}"
    );
    assert_eq!(svn_youngest(&blocked_svn), blocked_svn_before);

    let healthy_svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "Healthy pair still syncs\n",
        "Healthy pair still syncs",
    );
    let healthy_stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(healthy_stats.svn_to_git_count, 1);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().0,
        healthy_svn_rev
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_SVN_SCOPED_ISOLATION",
            "blocked_pair":"blocked",
            "healthy_pair":"pair",
            "blocked_reason":"import_baseline_pending",
            "blocked_svn_before_after":blocked_svn_before,
            "healthy_synced_revision":healthy_svn_rev
        })
    );
}

/// RS-05 / #63: single-repo callers without a repo id keep the legacy global
/// watermark and git-log fallback inside `fetch_svn_changes`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_svn_changes_personal_mode_keeps_global_fallback() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, "a.txt", "alpha", "Add a");
    svn_commit_file(&wc_path, "b.txt", "bravo", "Add b");

    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    let db = setup_db(&tmp.path().join("sync.db"));
    let head_sha = get_head_sha(&git_work_dir);
    db.set_state("last_git_hash", &head_sha).unwrap();

    let config = make_app_config(&svn_url, tmp.path());
    let engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "", ""),
        git_client,
        Arc::new(make_identity_mapper()),
    );
    // Deliberately no set_repo_id(): legacy single-repo path.

    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");
    assert_eq!(
        stats.svn_to_git_count, 2,
        "single-repo mode must still fetch via global watermark fallback"
    );
    assert_eq!(engine.db().count_sync_records().unwrap(), 2);
    assert!(
        engine.db().get_last_svn_revision().unwrap().unwrap_or(0) >= 2,
        "global last_svn_rev must advance for single-repo callers"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_SINGLE_REPO_FETCH_SVN_GLOBAL_FALLBACK",
            "svn_to_git":stats.svn_to_git_count,
            "global_last_svn_rev":engine.db().get_last_svn_revision().unwrap()
        })
    );
}

/// RS-05 / #63: team-mode `inspect_team_history` / `fetch_git_changes` must
/// fail closed when scoped Git cursor copies are absent, even if a stale global
/// `last_git_hash` exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_git_changes_global_watermark_fails_closed() {
    let fixture = QualifiedPair::new().await;
    let repo_rev = fixture.engine.db().get_repo_watermark("pair").unwrap().0;
    fixture
        .engine
        .db()
        .update_repo_watermark("pair", repo_rev, "")
        .unwrap();
    clear_inbound_git_sha_kv(fixture.engine.db(), "pair");
    fixture
        .engine
        .db()
        .set_state("last_git_hash", &fixture.imported_base)
        .unwrap();
    fixture
        .engine
        .db()
        .set_watermark("git_sha", &fixture.imported_base)
        .unwrap();

    let git_sha = fixture.developer_commit("feature.txt", "blocked git\n", "Blocked git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fixture.svn_repo_root);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "missing_checkpoint"
        ),
        "fetch_git_changes must fail closed without scoped Git cursor: {result:?}"
    );
    assert_eq!(svn_youngest(&fixture.svn_repo_root), svn_before);

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_GIT_GLOBAL_FAIL_CLOSED",
            "reason":"missing_checkpoint",
            "global_git_hash":fixture.imported_base,
            "pending_git":git_sha,
            "svn_revision_before_after":svn_before
        })
    );
}

/// RS-05 / #63: verified scoped Git checkpoint drives `fetch_git_changes`
/// even when a stale global watermark claims a later handled SHA.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_git_changes_scoped_checkpoint_ignores_global() {
    let fixture = QualifiedPair::new().await;
    let first = fixture.developer_commit("feature.txt", "first pending\n", "First pending");
    fixture
        .engine
        .db()
        .set_state("last_git_hash", &first)
        .unwrap();
    fixture
        .engine
        .db()
        .set_watermark("git_sha", &first)
        .unwrap();
    let second = fixture.developer_commit("feature.txt", "second pending\n", "Second pending");
    git_cli(&fixture.developer, &["push", "origin", "main"]);

    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        stats.git_to_svn_count, 2,
        "fetch_git_changes must replay from scoped checkpoint, not stale global"
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(second.clone())
    );
    assert_eq!(
        fixture.engine.db().get_state("last_git_hash").unwrap(),
        Some(first.clone()),
        "team-mode git advancement must not clobber global last_git_hash"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_GIT_SCOPED_IGNORES_GLOBAL",
            "global_git_hash":first,
            "scoped_git_before":fixture.imported_base,
            "synced_commits":[first, second],
            "git_to_svn":stats.git_to_svn_count
        })
    );
}

/// RS-05 / #63: one team repo missing scoped Git proof fails closed while a
/// separately verified pair keeps syncing through the real engine path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_git_changes_missing_scoped_one_repo_other_syncs() {
    let fixture = QualifiedPair::new().await;
    fixture
        .engine
        .db()
        .set_state("last_git_hash", &fixture.imported_base)
        .unwrap();

    let blocked_root = fixture.tmp.path().join("blocked-git");
    std::fs::create_dir_all(&blocked_root).unwrap();
    let blocked_svn = create_svn_repo(&blocked_root);
    let blocked_wc = blocked_root.join("wc");
    svn_checkout(&blocked_svn, &blocked_wc);
    svn_commit_file(&blocked_wc, ".gitkeep", "", "Initial blocked anchor");
    svn_commit_file(
        &blocked_wc,
        "origin.txt",
        "Blocked SVN origin\n",
        "Blocked SVN origin",
    );
    let blocked_bridge = blocked_root.join("bridge");
    let blocked_bare = blocked_root.join("origin.git");
    let blocked_git = init_git_from_svn_export(&blocked_wc, &blocked_bridge, &blocked_bare);
    let blocked_head = get_head_sha(&blocked_bridge);
    let blocked_developer = blocked_root.join("developer");
    let clone = Command::new("git")
        .args([
            "clone",
            "-b",
            "main",
            blocked_bare.to_str().unwrap(),
            blocked_developer.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(clone.status.success(), "blocked developer clone failed");
    let blocked_pending = {
        let path = blocked_developer.join("feature.txt");
        std::fs::write(&path, "blocked pending\n").unwrap();
        git_cli(&blocked_developer, &["add", "feature.txt"]);
        git_cli(&blocked_developer, &["commit", "-m", "Blocked pending"]);
        git_cli(&blocked_developer, &["push", "origin", "main"]);
        get_head_sha(&blocked_developer)
    };

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let blocked_svn_rev = svn_youngest(&blocked_svn) - 1;
    shared_db
        .insert_repository(&Repository {
            id: "blocked".into(),
            name: "blocked git pair".into(),
            svn_url: blocked_svn.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: blocked_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: blocked_svn_rev,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
    seed_svn_to_git_baseline(&shared_db, "blocked", blocked_svn_rev, &blocked_head);
    clear_inbound_git_sha_kv(&shared_db, "blocked");
    shared_db
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = '' WHERE id = 'blocked'",
            [],
        )
        .unwrap();

    let mut blocked_config = make_app_config(&blocked_svn, &blocked_root);
    blocked_config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut blocked_engine = SyncEngine::new(
        blocked_config,
        shared_db,
        SvnClient::new(&blocked_svn, "", ""),
        blocked_git,
        Arc::new(make_identity_mapper()),
    );
    blocked_engine.set_repo_id("blocked".into());

    let blocked_result = blocked_engine.run_sync_cycle().await;
    assert!(
        matches!(
            &blocked_result,
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "missing_checkpoint"
        ),
        "blocked pair must fail closed in fetch_git_changes: {blocked_result:?}"
    );
    assert_eq!(svn_youngest(&blocked_svn), blocked_svn_rev + 1);

    let healthy_git = fixture.developer_commit(
        "feature.txt",
        "Healthy pair still syncs\n",
        "Healthy pair still syncs",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let healthy_stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(healthy_stats.git_to_svn_count, 1);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(healthy_git.clone())
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_GIT_SCOPED_ISOLATION",
            "blocked_pair":"blocked",
            "healthy_pair":"pair",
            "blocked_reason":"missing_checkpoint",
            "blocked_pending":blocked_pending,
            "healthy_synced_git":healthy_git
        })
    );
}

/// RS-05 / #63: single-repo callers without a repo id keep the legacy global
/// Git watermark inside `inspect_team_history` / `fetch_git_changes`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_git_changes_personal_mode_keeps_global_fallback() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, ".gitkeep", "", "Initial anchor");
    svn_commit_file(
        &wc_path,
        "origin.txt",
        "SVN origin\n",
        "Verified SVN origin",
    );

    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);
    let developer = tmp.path().join("developer");
    let clone = Command::new("git")
        .args([
            "clone",
            "-b",
            "main",
            bare_dir.to_str().unwrap(),
            developer.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(clone.status.success(), "developer clone failed");
    let initial_sha = get_head_sha(&git_work_dir);
    let pending = {
        std::fs::write(developer.join("feature.txt"), "from Git\n").unwrap();
        git_cli(&developer, &["add", "feature.txt"]);
        git_cli(&developer, &["commit", "-m", "Git change"]);
        git_cli(&developer, &["push", "origin", "main"]);
        get_head_sha(&developer)
    };

    let db = setup_db(&tmp.path().join("sync.db"));
    db.set_state("last_git_hash", &initial_sha).unwrap();
    db.set_state("last_svn_rev", "2").unwrap();

    let config = make_app_config(&svn_url, tmp.path());
    let engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "", ""),
        git_client,
        Arc::new(make_identity_mapper()),
    );

    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");
    assert_eq!(
        stats.git_to_svn_count, 1,
        "single-repo mode must still fetch via global watermark fallback"
    );
    assert_eq!(
        engine.db().get_state("last_git_hash").unwrap(),
        Some(pending.clone())
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_SINGLE_REPO_FETCH_GIT_GLOBAL_FALLBACK",
            "git_to_svn":stats.git_to_svn_count,
            "global_last_git_hash":engine.db().get_state("last_git_hash").unwrap()
        })
    );
}

/// RS-05 / #63: two consecutive incremental team cycles neither replay nor skip
/// Git commits when the scoped cursor advances between cycles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_fetch_git_two_incremental_cycles_no_replay_skip() {
    let fixture = QualifiedPair::new().await;
    let first = fixture.developer_commit("feature.txt", "cycle one\n", "Cycle one");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let first_stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(first_stats.git_to_svn_count, 1);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(first.clone())
    );

    let second = fixture.developer_commit("feature.txt", "cycle two\n", "Cycle two");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let second_stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(second_stats.git_to_svn_count, 1);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(second.clone())
    );

    let repeat = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.git_to_svn_count, repeat.svn_to_git_count), (0, 0));

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_FETCH_GIT_INCREMENTAL_NO_REPLAY",
            "first_git":first,
            "second_git":second,
            "first_cycle_git_to_svn":first_stats.git_to_svn_count,
            "second_cycle_git_to_svn":second_stats.git_to_svn_count,
            "repeat_noop":true
        })
    );
}

/// RS-05 / #63: `get_status` for managed team repos reports scoped Git cursors
/// and does not borrow a stale global `last_git_hash`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_get_status_scoped_git_cursor_ignores_global() {
    let fixture = QualifiedPair::new().await;
    let pair_sha = fixture.imported_base.clone();
    let other_sha = "cccccccccccccccccccccccccccccccccccccccc";
    let stale_global = "dddddddddddddddddddddddddddddddddddddddd";

    fixture
        .engine
        .db()
        .set_state("last_git_hash", stale_global)
        .unwrap();
    set_inbound_git_sha_kv_only(fixture.engine.db(), "pair", &pair_sha);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "other".into(),
            name: "other pair".into(),
            svn_url: fixture.svn_repo_root.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: fixture.bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 1,
            last_git_sha: other_sha.into(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
    set_inbound_git_sha_kv_only(&shared_db, "other", other_sha);

    let status_pair = fixture.engine.get_status().unwrap();
    assert_eq!(
        status_pair.last_git_hash.as_deref(),
        Some(pair_sha.as_str()),
        "pair get_status must report scoped cursor, not stale global"
    );

    let mut other_engine = SyncEngine::new(
        make_app_config(&fixture.svn_repo_root, fixture.tmp.path()),
        shared_db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).expect("git client"),
        Arc::new(make_identity_mapper()),
    );
    other_engine.set_repo_id("other".into());
    let status_other = other_engine.get_status().unwrap();
    assert_eq!(
        status_other.last_git_hash.as_deref(),
        Some(other_sha),
        "other get_status must report its own scoped cursor"
    );

    clear_inbound_git_sha_kv(other_engine.db(), "other");
    other_engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = '' WHERE id = 'other'",
            [],
        )
        .unwrap();
    let status_missing = other_engine.get_status().unwrap();
    assert_eq!(
        status_missing.last_git_hash, None,
        "missing scoped cursor must report absent git position, not global fallback"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_GET_STATUS_SCOPED_GIT_CURSOR",
            "stale_global":stale_global,
            "pair_scoped":pair_sha,
            "other_scoped":other_sha,
            "pair_status_git":status_pair.last_git_hash,
            "other_status_git":status_other.last_git_hash,
            "missing_scoped_status_git":status_missing.last_git_hash
        })
    );
}

/// RS-05 / #63: managed `get_status` must not borrow another pair's SVN
/// revision when scoped `last_svn_rev_<repo>` is absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_get_status_scoped_svn_cursor_ignores_global() {
    let fixture = QualifiedPair::new().await;
    let pair_rev = fixture.engine.db().get_repo_watermark("pair").unwrap().0;
    let other_rev = pair_rev + 5;

    fixture.engine.db().set_state("last_svn_rev", "99").unwrap();
    fixture
        .engine
        .db()
        .insert_sync_record(&reposync_core::models::SyncRecord {
            id: uuid::Uuid::new_v4().to_string(),
            repo_id: Some("other".into()),
            svn_revision: Some(other_rev),
            git_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            direction: reposync_core::models::SyncDirection::SvnToGit,
            author: "fixture".into(),
            message: "other pair".into(),
            timestamp: chrono::Utc::now(),
            synced_at: chrono::Utc::now(),
            status: reposync_core::models::SyncRecordStatus::Applied,
        })
        .unwrap();

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "pending".into(),
            name: "pending pair".into(),
            svn_url: fixture.svn_repo_root.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: fixture.bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();

    let mut pending_engine = SyncEngine::new(
        make_app_config(&fixture.svn_repo_root, fixture.tmp.path()),
        shared_db,
        SvnClient::new(&fixture.svn_url, "", ""),
        GitClient::new(&fixture.bridge).expect("git client"),
        Arc::new(make_identity_mapper()),
    );
    pending_engine.set_repo_id("pending".into());

    let status_pair = fixture.engine.get_status().unwrap();
    assert_eq!(
        status_pair.last_svn_revision,
        Some(pair_rev),
        "pair get_status must report scoped SVN cursor"
    );

    let status_pending = pending_engine.get_status().unwrap();
    assert_eq!(
        status_pending.last_svn_revision, None,
        "missing scoped SVN cursor must report absent revision, not global MAX"
    );
    assert!(
        fixture.engine.db().get_last_svn_revision().unwrap() == Some(other_rev),
        "global MAX must still reflect the other pair for legacy callers"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_GET_STATUS_SCOPED_SVN_CURSOR",
            "pair_scoped_rev":pair_rev,
            "other_pair_rev":other_rev,
            "global_max_svn_rev":other_rev,
            "pair_status_svn":status_pair.last_svn_revision,
            "pending_status_svn":status_pending.last_svn_revision
        })
    );
}

/// RS-05 / #63: after Git->SVN then SVN->Git, `get_status` reports the
/// emitted tip from `repositories.last_git_sha` while scoped inbound kv
/// stays at the handled checkpoint for replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_get_status_git_sha_after_git_then_svn_to_git() {
    let fixture = QualifiedPair::new().await;
    let handled = fixture.developer_commit("config", "handled Git\n", "Handled Git direction");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let revision = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "emitted SVN\n",
        "Emitted SVN direction",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let emitted = get_head_sha(&fixture.bridge);
    assert_ne!(
        handled, emitted,
        "svn-to-git must advance bridge to a new Git SHA"
    );

    let (_, table_sha) = fixture.engine.db().get_repo_watermark("pair").unwrap();
    assert_eq!(table_sha, emitted);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(handled.clone()),
        "svn-to-git finalize must not collapse inbound scoped git cursor kv"
    );

    let status = fixture.engine.get_status().unwrap();
    assert_eq!(
        status.last_git_hash.as_deref(),
        Some(emitted.as_str()),
        "get_status must report repositories.last_git_sha after svn-to-git finalize"
    );
    assert_ne!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        status.last_git_hash,
        "get_status display must not advance inbound scoped git cursor kv"
    );
    assert_eq!(
        status.last_svn_revision,
        Some(revision),
        "svn-to-git finalize must keep scoped svn cursor visible in get_status"
    );

    git_cli(&fixture.developer, &["pull", "--ff-only", "origin", "main"]);
    let pending = fixture.developer_commit("config", "pending after svn\n", "Pending after SVN");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let replay = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        replay.git_to_svn_count, 1,
        "pending Git must still replay after svn-to-git finalize"
    );
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(pending.clone())
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_GET_STATUS_GIT_SHA_AFTER_BIDIRECTIONAL",
            "handled_git":handled,
            "emitted_git":emitted,
            "pending_git":pending,
            "svn_rev":revision,
            "table_git_sha":table_sha,
            "scoped_kv_git_sha":handled,
            "status_git_sha":status.last_git_hash,
            "pending_replayed":true
        })
    );
}

/// RS-05 / #63: team-mode git-to-svn advancement updates only the managed
/// repo checkpoint and must not advance the global `last_git_hash`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_advance_git_team_scoped_not_global() {
    let fixture = QualifiedPair::new().await;
    fixture
        .engine
        .db()
        .set_state("last_git_hash", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .unwrap();
    let before_global = fixture.engine.db().get_state("last_git_hash").unwrap();

    let git_sha = fixture.developer_commit("feature.txt", "scoped advance\n", "Scoped advance");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.git_to_svn_count, 1);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(git_sha.clone())
    );
    assert_eq!(
        fixture.engine.db().get_state("last_git_hash").unwrap(),
        before_global,
        "global kv_state last_git_hash must not advance for managed team repo"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_ADVANCE_GIT_SCOPED",
            "repo_id":"pair",
            "global_last_git_hash_before_after":[
                before_global,
                fixture.engine.db().get_state("last_git_hash").unwrap()
            ],
            "scoped_last_git_sha":git_sha
        })
    );
}

/// RS-05 / #63: a pending team repo records initializing per-repo without
/// clobbering another pair's global or per-repo sync state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_import_baseline_pending_isolated_per_repo_status() {
    let fixture = QualifiedPair::new().await;
    fixture.engine.db().set_state("sync_state", "idle").unwrap();
    fixture
        .engine
        .db()
        .update_repo_sync_status("pair", "idle")
        .unwrap();

    let blocked_root = fixture.tmp.path().join("pending-status");
    std::fs::create_dir_all(&blocked_root).unwrap();
    let blocked_svn = create_svn_repo(&blocked_root);
    let blocked_wc = blocked_root.join("wc");
    svn_checkout(&blocked_svn, &blocked_wc);
    svn_commit_file(&blocked_wc, ".gitkeep", "", "Initial blocked anchor");
    svn_commit_file(
        &blocked_wc,
        "origin.txt",
        "Blocked SVN origin\n",
        "Blocked SVN origin",
    );
    let blocked_bridge = blocked_root.join("bridge");
    let blocked_bare = blocked_root.join("origin.git");
    let blocked_git = init_git_from_svn_export(&blocked_wc, &blocked_bridge, &blocked_bare);
    let blocked_head = get_head_sha(&blocked_bridge);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "pending-status".into(),
            name: "pending status pair".into(),
            svn_url: blocked_svn.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: blocked_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: blocked_head,
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
    shared_db.set_state("last_svn_rev", "9").unwrap();

    let mut blocked_config = make_app_config(&blocked_svn, &blocked_root);
    blocked_config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut blocked_engine = SyncEngine::new(
        blocked_config,
        shared_db,
        SvnClient::new(&blocked_svn, "", ""),
        blocked_git,
        Arc::new(make_identity_mapper()),
    );
    blocked_engine.set_repo_id("pending-status".into());

    let blocked_result = blocked_engine.run_sync_cycle().await;
    assert!(
        matches!(
            &blocked_result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "import_baseline_pending"
        ),
        "pending pair must fail closed: {blocked_result:?}"
    );

    assert_eq!(
        blocked_engine
            .db()
            .get_repository("pending-status")
            .unwrap()
            .unwrap()
            .sync_status,
        "initializing"
    );
    assert_eq!(
        blocked_engine.get_status().unwrap().state,
        SyncState::Initializing
    );
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repository("pair")
            .unwrap()
            .unwrap()
            .sync_status,
        "idle",
        "verified pair sync_status must stay idle"
    );
    assert_eq!(
        fixture
            .engine
            .db()
            .get_state("sync_state")
            .unwrap()
            .as_deref(),
        Some("idle"),
        "shared global sync_state must stay idle"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_IMPORT_PENDING_STATUS_ISOLATION",
            "pending_repo":"pending-status",
            "healthy_repo":"pair",
            "pending_repo_status":"initializing",
            "healthy_repo_status":"idle",
            "global_sync_state":"idle"
        })
    );
}

/// RS-05 / #63: a reconciliation_required managed pair reports an honest
/// distinct state via `get_status`, not idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_reconciliation_required_not_reported_idle() {
    let fixture = QualifiedPair::new().await;
    fixture
        .engine
        .db()
        .update_repo_sync_status("pair", "idle")
        .unwrap();
    fixture.engine.db().set_state("sync_state", "idle").unwrap();

    let _old_synced =
        fixture.developer_commit("feature.txt", "first version\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    git_cli(
        &fixture.developer,
        &["reset", "--hard", &fixture.imported_base],
    );
    fixture.developer_commit(
        "feature.txt",
        "rewritten version\n",
        "Replacement for reconciliation status",
    );
    git_cli(&fixture.developer, &["push", "--force", "origin", "main"]);

    assert_pair_blocked_without_damage(&fixture, "non_fast_forward").await;

    assert_ne!(
        fixture.engine.get_status().unwrap().state,
        SyncState::Idle,
        "reconciliation_required must not be reported as idle"
    );
    assert_eq!(
        fixture.engine.get_status().unwrap().state,
        SyncState::ReconciliationRequired
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_RECONCILIATION_STATUS_HONEST",
            "repo_id":"pair",
            "repo_sync_status":"reconciliation_required",
            "get_status_state":"reconciliation_required"
        })
    );
}

/// RS-05 / #63: one managed repo's detecting/applying/idle cycle must not
/// clobber another repo's per-repo status or the shared global sync_state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_team_terminal_sync_state_isolated_per_repo() {
    let fixture = QualifiedPair::new().await;
    fixture
        .engine
        .db()
        .set_state("sync_state", "reconciliation_required")
        .unwrap();
    fixture
        .engine
        .db()
        .update_repo_sync_status("pair", "idle")
        .unwrap();

    let sibling_root = fixture.tmp.path().join("sibling-terminal");
    std::fs::create_dir_all(&sibling_root).unwrap();
    let sibling_svn = create_svn_repo(&sibling_root);
    let sibling_wc = sibling_root.join("wc");
    svn_checkout(&sibling_svn, &sibling_wc);
    svn_commit_file(&sibling_wc, ".gitkeep", "", "Initial sibling anchor");
    svn_commit_file(
        &sibling_wc,
        "origin.txt",
        "Sibling SVN origin\n",
        "Sibling SVN origin",
    );
    let sibling_bridge = sibling_root.join("bridge");
    let sibling_bare = sibling_root.join("origin.git");
    let _sibling_git = init_git_from_svn_export(&sibling_wc, &sibling_bridge, &sibling_bare);
    let sibling_head = get_head_sha(&sibling_bridge);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "sibling".into(),
            name: "sibling pair".into(),
            svn_url: sibling_svn.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: sibling_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: sibling_head,
            last_sync_at: None,
            sync_status: "reconciliation_required".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();

    let svn_rev = svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "Healthy pair syncs through applying\n",
        "Healthy pair syncs through applying",
    );
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repository("pair")
            .unwrap()
            .unwrap()
            .sync_status,
        "idle",
        "healthy pair must record its own terminal idle status"
    );
    assert_eq!(
        shared_db
            .get_repository("sibling")
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required",
        "sibling reconciliation_required status must stay untouched"
    );
    assert_eq!(
        fixture
            .engine
            .db()
            .get_state("sync_state")
            .unwrap()
            .as_deref(),
        Some("reconciliation_required"),
        "shared global sync_state must not be clobbered by another repo's cycle"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_TERMINAL_STATUS_ISOLATION",
            "healthy_repo":"pair",
            "sibling_repo":"sibling",
            "healthy_repo_status":"idle",
            "sibling_repo_status":"reconciliation_required",
            "global_sync_state":"reconciliation_required",
            "synced_revision":svn_rev
        })
    );
}

/// RS-05 / #63: single-repo callers without a repo id keep writing lifecycle
/// state to the legacy global `kv_state.sync_state` key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_single_repo_sync_state_uses_global_key() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, "a.txt", "alpha", "Add a");

    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    let db = setup_db(&tmp.path().join("sync.db"));
    let head_sha = get_head_sha(&git_work_dir);
    db.set_state("last_git_hash", &head_sha).unwrap();

    let config = make_app_config(&svn_url, tmp.path());
    let engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "", ""),
        git_client,
        Arc::new(make_identity_mapper()),
    );

    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");
    assert_eq!(stats.svn_to_git_count, 1);
    assert_eq!(
        engine.db().get_state("sync_state").unwrap().as_deref(),
        Some("idle"),
        "single-repo callers must persist terminal state to global sync_state"
    );
    assert_eq!(engine.get_status().unwrap().state, SyncState::Idle);

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_SINGLE_REPO_SYNC_STATE_GLOBAL",
            "global_sync_state":"idle",
            "svn_to_git":stats.svn_to_git_count
        })
    );
}

/// RS-05 / #63: unscoped status readers aggregate managed-repo sync_status with
/// worst-state-wins instead of reading stale global `kv_state.sync_state`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_unscoped_status_aggregates_worst_repo_state() {
    let fixture = QualifiedPair::new().await;
    fixture.engine.db().set_state("sync_state", "idle").unwrap();
    fixture
        .engine
        .db()
        .update_repo_sync_status("pair", "reconciliation_required")
        .unwrap();

    let sibling_root = fixture.tmp.path().join("sibling-status");
    std::fs::create_dir_all(&sibling_root).unwrap();
    let sibling_svn = create_svn_repo(&sibling_root);
    let sibling_wc = sibling_root.join("wc");
    svn_checkout(&sibling_svn, &sibling_wc);
    svn_commit_file(&sibling_wc, ".gitkeep", "", "Initial sibling anchor");
    let sibling_bridge = sibling_root.join("bridge");
    let sibling_bare = sibling_root.join("origin.git");
    let _sibling_git = init_git_from_svn_export(&sibling_wc, &sibling_bridge, &sibling_bare);
    let sibling_head = get_head_sha(&sibling_bridge);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    shared_db.initialize().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "sibling".into(),
            name: "sibling".into(),
            svn_url: sibling_svn,
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "local".into(),
            git_api_url: "".into(),
            git_repo: sibling_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 1,
            last_git_sha: sibling_head,
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();

    assert_eq!(
        reposync_core::sync_status::resolve_unscoped_sync_state(&shared_db).unwrap(),
        "reconciliation_required",
        "unscoped readers must report worst managed-repo state, not stale global idle"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_UNSCOPED_STATUS_WORST_WINS",
            "aggregated_state":"reconciliation_required",
            "global_sync_state":"idle",
            "pair_status":"reconciliation_required",
            "sibling_status":"idle"
        })
    );
}

/// RS-05 / #63: team-mode svn no-target advancement updates only the managed
/// repo checkpoint and must not advance the global `last_svn_rev`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_advance_svn_only_tx_scoped_not_global() {
    let fixture = QualifiedPair::new().await;
    fixture.engine.db().set_state("last_svn_rev", "1").unwrap();
    let before_global_kv = fixture.engine.db().get_state("last_svn_rev").unwrap();
    let before_pair = fixture.engine.db().get_repo_watermark("pair").unwrap().0;

    let revision = svn_property_only_revision(&fixture.wc);
    assert_eq!(revision, before_pair + 1);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair").unwrap().0,
        revision
    );
    assert_eq!(
        fixture.engine.db().get_state("last_svn_rev").unwrap(),
        before_global_kv,
        "global kv_state last_svn_rev must not advance for managed team repo"
    );
    assert_eq!(
        fixture
            .engine
            .db()
            .get_state("last_svn_rev_pair")
            .unwrap()
            .as_deref(),
        Some(revision.to_string().as_str())
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_TEAM_ADVANCE_SVN_ONLY_SCOPED",
            "repo_id":"pair",
            "global_last_svn_rev_kv_before_after":[
                before_global_kv,
                fixture.engine.db().get_state("last_svn_rev").unwrap()
            ],
            "scoped_last_svn_rev":revision
        })
    );
}

/// R06 baseline diagnostic: the skip-import checkpoint used by late pairing
/// acknowledges two unprocessed Git commits. The branch is descended from an
/// actual SVN-import commit, not an unrelated Git-first history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostic_r06_late_pair_checkpoint_omits_existing_git_work() {
    assert!(
        svn_available(),
        "svn and svnadmin are required; do not count a skipped diagnostic as evidence"
    );
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
    let git_dir = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git = setup_git_with_bare_origin(&git_dir, &bare);
    let db = setup_db(&tmp.path().join("sync.db"));
    db.set_state("last_svn_rev", "1").unwrap();
    db.set_state("last_git_hash", &get_head_sha(&git_dir))
        .unwrap();
    let mut config = make_app_config(&svn_url, tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let parent_engine = SyncEngine::new(
        config.clone(),
        db,
        SvnClient::new(&svn_url, "", ""),
        git,
        Arc::new(make_identity_mapper()),
    );
    assert_eq!(
        parent_engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let imported_base = get_head_sha(&git_dir);

    git_cli(&git_dir, &["checkout", "-b", "feature"]);
    std::fs::write(git_dir.join("feature.txt"), "step one\n").unwrap();
    git_cli(&git_dir, &["add", "feature.txt"]);
    git_cli(&git_dir, &["commit", "-m", "Feature step one"]);
    std::fs::write(git_dir.join("feature.txt"), "step two\n").unwrap();
    git_cli(&git_dir, &["commit", "-am", "Feature step two"]);
    git_cli(&git_dir, &["push", "origin", "feature"]);
    let feature_tip = get_head_sha(&git_dir);
    assert_ne!(feature_tip, imported_base);
    let pending = Command::new("git")
        .arg("-C")
        .arg(&git_dir)
        .args([
            "rev-list",
            "--count",
            &format!("{imported_base}..{feature_tip}"),
        ])
        .output()
        .unwrap();
    assert!(pending.status.success());
    assert_eq!(String::from_utf8_lossy(&pending.stdout).trim(), "2");

    // A disposable SVN target with the same SVN-origin file baseline.
    let target_url = format!("{svn_url}/feature");
    let output = Command::new("svn")
        .args([
            "mkdir",
            &target_url,
            "-m",
            "Create feature target",
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn mkdir: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let source_file = format!("{svn_url}/origin.txt");
    let target_file = format!("{target_url}/origin.txt");
    let output = Command::new("svn")
        .args([
            "copy",
            &source_file,
            &target_file,
            "-m",
            "Copy verified origin",
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn copy: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let target = SvnClient::new(&target_url, "", "");
    let target_rev = target.info().await.unwrap().latest_rev;

    // This is the exact checkpoint transition performed by the existing
    // create_branch_pair(skip_import) path after provider/SVN HEAD lookup.
    let child_db = setup_db(&tmp.path().join("child.db"));
    // The team engine reads the per-repo KV checkpoint when no repository row
    // is present, matching the legacy transition after pair creation.
    child_db
        .set_state("last_svn_rev_child", &target_rev.to_string())
        .unwrap();
    set_inbound_git_sha_kv_only(&child_db, "child", &feature_tip);
    config.svn.url = target_url.clone();
    config.github.default_branch = "feature".into();
    let mut child_engine = SyncEngine::new(
        config,
        child_db,
        target,
        GitClient::new(&git_dir).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    child_engine.set_repo_id("child".into());
    let before = SvnClient::new(&target_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let stats = child_engine.run_sync_cycle().await.unwrap();
    let after = SvnClient::new(&target_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(stats.git_to_svn_count, 0);
    assert_eq!(before, after);
    let child_records: i64 = child_engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE git_sha = ?1",
            [&feature_tip],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(child_records, 0);
    assert_eq!(
        inbound_git_sha_kv(child_engine.db(), "child"),
        Some(feature_tip.clone())
    );
    let exported = tmp.path().join("feature_export");
    SvnClient::new(&target_url, "", "")
        .export("", after, &exported)
        .await
        .unwrap();
    assert!(
        !exported.join("feature.txt").exists(),
        "pending Git work unexpectedly reached SVN"
    );
    eprintln!("EXPECTED BASELINE FAILURE R06: SVN-derived feature commits {imported_base}..{feature_tip} were acknowledged without SVN emission at r{after}");
}

// ===========================================================================
// Test 1: SVN → Git sync via SyncEngine
// ===========================================================================

/// Verify that commits made in SVN are synced to the Git repository via the
/// real SyncEngine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_svn_to_git_sync() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);

    // Create SVN commits.
    svn_commit_file(&wc_path, "readme.txt", "Hello from SVN", "Add readme");
    svn_commit_file(&wc_path, "lib.rs", "fn main() {}", "Add initial source");

    // Set up Git repo.
    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    // Seed the Git watermark to HEAD so the engine only looks at SVN changes.
    let db = setup_db(&tmp.path().join("sync.db"));
    let head_sha = get_head_sha(&git_work_dir);
    let _ = db.set_state("last_git_hash", &head_sha);

    let config = make_app_config(&svn_url, tmp.path());
    let svn_client = SvnClient::new(&svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);
    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");

    // SVN had 2 revisions.
    assert_eq!(stats.svn_to_git_count, 2, "expected 2 SVN revisions synced");
    assert_eq!(stats.conflicts_detected, 0, "expected no conflicts");

    // Git should now have: initial commit + 2 synced commits = 3.
    assert_eq!(count_git_commits(&git_work_dir), 3);

    // The most recent commit should contain the sync marker.
    let latest_msg = get_git_commit_message(&git_work_dir, 0);
    assert!(
        latest_msg.contains("[reposync]"),
        "expected sync marker in commit message, got: {}",
        latest_msg
    );

    // Files should exist in the Git working tree.
    assert!(git_work_dir.join("readme.txt").exists());
    assert!(git_work_dir.join("lib.rs").exists());
    assert_eq!(
        std::fs::read_to_string(git_work_dir.join("readme.txt")).unwrap(),
        "Hello from SVN"
    );
}

// ===========================================================================
// Test 2: Git → SVN sync via SyncEngine
// ===========================================================================

/// Verify that commits made in Git are synced to SVN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_git_to_svn_sync() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());

    // SVN needs at least one commit for checkout to work.
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, ".gitkeep", "", "Initial SVN commit");

    // Set up Git repo.
    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    // Record the initial Git SHA before making test commits.
    let initial_sha = get_head_sha(&git_work_dir);

    // Make a Git commit that the engine should sync to SVN.
    std::fs::write(git_work_dir.join("app.js"), "console.log('hello');\n").unwrap();
    git_client
        .commit(
            "Add app.js",
            "Dev User",
            "dev@example.com",
            "Dev User",
            "dev@example.com",
        )
        .unwrap();
    git_client.push("origin", "main").unwrap();

    // Set up DB and engine, seeding watermarks.
    let db = setup_db(&tmp.path().join("sync.db"));
    let _ = db.set_state("last_svn_rev", "1");
    let _ = db.set_state("last_git_hash", &initial_sha);

    let config = make_app_config(&svn_url, tmp.path());
    let svn_client = SvnClient::new(&svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);
    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");

    assert_eq!(stats.git_to_svn_count, 1, "expected 1 Git commit synced");
    assert_eq!(stats.conflicts_detected, 0, "expected no conflicts");

    // Verify the file landed in SVN by exporting.
    let svn_verify = SvnClient::new(&svn_url, "", "");
    let verify_dir = tmp.path().join("verify");
    svn_verify.export("", 2, &verify_dir).await.unwrap();
    assert!(verify_dir.join("app.js").exists());
    assert_eq!(
        std::fs::read_to_string(verify_dir.join("app.js")).unwrap(),
        "console.log('hello');\n"
    );
}

// ===========================================================================
// Test 3: Bidirectional sync (mixed SVN + Git usage)
// ===========================================================================

/// Both SVN and Git users commit (to different files). A single sync cycle
/// replicates both directions without conflicts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_bidirectional_sync() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());

    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, ".gitkeep", "", "Initial commit");

    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    let initial_sha = get_head_sha(&git_work_dir);

    // SVN user adds a file.
    svn_commit_file(&wc_path, "svn_file.txt", "from SVN user", "SVN adds file");

    // Git user adds a different file.
    std::fs::write(git_work_dir.join("git_file.txt"), "from Git user").unwrap();
    git_client
        .commit(
            "Git adds file",
            "Git User",
            "gituser@example.com",
            "Git User",
            "gituser@example.com",
        )
        .unwrap();
    git_client.push("origin", "main").unwrap();

    // Seed watermarks past initial commits.
    let db = setup_db(&tmp.path().join("sync.db"));
    let _ = db.set_state("last_svn_rev", "1");
    let _ = db.set_state("last_git_hash", &initial_sha);

    let config = make_app_config(&svn_url, tmp.path());
    let svn_client = SvnClient::new(&svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);
    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");

    assert_eq!(
        stats.svn_to_git_count, 1,
        "expected 1 SVN revision synced to Git"
    );
    assert_eq!(
        stats.git_to_svn_count, 1,
        "expected 1 Git commit synced to SVN"
    );
    assert_eq!(stats.conflicts_detected, 0, "expected no conflicts");

    // Verify SVN file appeared in Git working tree.
    assert!(
        git_work_dir.join("svn_file.txt").exists(),
        "SVN file should be synced to Git"
    );

    // Verify Git file appeared in SVN.
    let svn_verify = SvnClient::new(&svn_url, "", "");
    let info = svn_verify.info().await.unwrap();
    let verify_dir = tmp.path().join("verify");
    svn_verify
        .export("", info.latest_rev, &verify_dir)
        .await
        .unwrap();
    assert!(
        verify_dir.join("git_file.txt").exists(),
        "Git file should be synced to SVN"
    );
}

// ===========================================================================
// Test 4: Echo suppression in team mode
// ===========================================================================

/// After syncing SVN→Git, a second sync cycle should NOT re-sync the echo
/// commits back to SVN. Team mode requires a repo-scoped receipt, not marker text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_echo_suppression() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let fixture = QualifiedPair::new_with_repo_id("echo-suppress").await;
    let repo_id = fixture.repo_id.as_str();
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    svn_commit_file(&fixture.wc, "echo.txt", "echo body", "SVN echo source");

    let stats1 = fixture
        .engine
        .run_sync_cycle()
        .await
        .expect("first sync failed");
    assert_eq!(stats1.svn_to_git_count, 1);
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    let synced_sha = get_head_sha(&fixture.bridge);
    let record_count: i64 = fixture
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='svn_to_git' AND git_sha=?2 AND status='applied'",
            rusqlite::params![repo_id, synced_sha],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(record_count, 1, "repo-scoped svn_to_git receipt must exist");

    let stats2 = fixture
        .engine
        .run_sync_cycle()
        .await
        .expect("second sync failed");
    assert_eq!(
        stats2.git_to_svn_count, 0,
        "echo commits should not be re-synced to SVN"
    );
    assert_eq!(
        stats2.svn_to_git_count, 0,
        "no new SVN commits should exist"
    );
}

/// Marker text alone must not suppress team-mode echoes; the first encounter applies once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_marker_without_receipt_applies_once() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let fixture = QualifiedPair::new_with_repo_id("marker-once").await;
    let repo_id = fixture.repo_id.as_str();
    let svn_before = svn_youngest(&fixture.svn_url);
    let marker_message = "User work\n\n[reposync] forged marker without receipt".to_string();
    let sha =
        fixture.developer_commit_tree(&[("marker.txt", Some("marker body\n"))], &marker_message);
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert!(
        !fixture
            .engine
            .db()
            .has_repo_emitted_git_commit(repo_id, &sha)
            .unwrap(),
        "forged marker must not create a receipt before the first apply"
    );

    let stats1 = fixture
        .engine
        .run_sync_cycle()
        .await
        .expect("first sync failed");
    assert_eq!(
        stats1.git_to_svn_count, 1,
        "marker without receipt applies once"
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);

    let stats2 = fixture
        .engine
        .run_sync_cycle()
        .await
        .expect("second sync failed");
    assert_eq!(
        stats2.git_to_svn_count, 0,
        "receipt-backed echo must not apply twice"
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_MARKER_FORGED",
            "sha":sha,
            "svn_revision":svn_before + 1
        })
    );
}

// ===========================================================================
// Test 5: Conflict detection with overlapping files
// ===========================================================================

/// When both SVN and Git modify the same SVN-origin file, the engine must
/// detect, count and persist a conflict and acknowledge neither edit.
///
/// The pair uses a standard `trunk/` layout and a baseline imported SVN→Git
/// by the real engine, so the overlap is a genuine three-way divergence
/// rather than an unrelated history. The cycle stops with
/// `UnresolvableConflict`; its counters are read back through
/// `SyncEngine::last_cycle_stats`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_conflict_detection() {
    // Active coverage: the constructor fails loudly when SVN tools are missing.
    let pair = QualifiedPair::new_with_svn_branch("conflict-detection", "trunk").await;
    let (baseline_rev, baseline_sha) = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
    assert_eq!(baseline_sha, pair.imported_base);

    // SVN user modifies the SVN-origin file.
    let svn_rev = svn_commit_file(&pair.wc, "origin.txt", "SVN version\n", "SVN edits shared");
    assert_eq!(svn_rev, baseline_rev + 1);

    // Git user also modifies the same file, on top of the imported baseline.
    let git_sha = pair.developer_commit("origin.txt", "Git version\n", "Git edits shared");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main~1"]),
        pair.imported_base
    );

    let before = pair.snapshot().await;
    assert_eq!(before.svn_origin, "SVN version\n");
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::UnresolvableConflict { file_path, .. }) if file_path == "origin.txt"
        ),
        "expected an unresolved conflict on origin.txt, not an apply error or success: {result:?}"
    );

    // Both sides modified "origin.txt" — the cycle must count the conflict.
    let stats = pair
        .engine
        .last_cycle_stats()
        .expect("the conflict cycle must keep its counters");
    assert!(
        stats.conflicts_detected > 0,
        "expected at least 1 conflict when both sides edit same file, got {}",
        stats.conflicts_detected
    );
    assert_eq!(stats.conflicts_detected, 1);
    assert_eq!(stats.conflicts_auto_resolved, 0);
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));

    let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].file_path, "origin.txt");
    assert_eq!(conflicts[0].conflict_type, "content");
    assert_eq!(conflicts[0].status, "detected");
    assert_eq!(conflicts[0].repo_id.as_deref(), Some(pair.repo_id.as_str()));
    assert_eq!(conflicts[0].svn_rev, Some(svn_rev));
    assert_eq!(conflicts[0].git_sha.as_deref(), Some(git_sha.as_str()));
    assert_eq!(conflicts[0].base_content.as_deref(), Some("SVN origin\n"));
    assert_eq!(conflicts[0].svn_content.as_deref(), Some("SVN version\n"));
    assert_eq!(conflicts[0].git_content.as_deref(), Some("Git version\n"));

    // Neither history moved and no checkpoint or mapping acknowledges either edit.
    assert_eq!(pair.snapshot().await, before);
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        (baseline_rev, baseline_sha)
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        git_sha
    );
    assert_eq!(
        tracked_tree_at(&pair.bare, "refs/heads/main")
            .get("origin.txt")
            .map(Vec::as_slice),
        Some(b"Git version\n".as_slice())
    );
    assert!(!pair
        .engine
        .db()
        .has_repo_emitted_git_commit(&pair.repo_id, &git_sha)
        .unwrap());
}

/// Conflict evidence names the newest pending revision and commit on each
/// side, reads each side at its pending tip, and never stores bytes that are
/// not exact text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_conflict_evidence_uses_pending_tips_and_exact_text() {
    let pair = QualifiedPair::new_with_svn_branch("conflict-evidence", "trunk").await;

    // A binary file and a non-UTF-8 text file share the SVN-origin baseline.
    let binary = [0u8, 159, 146, 150, 0, 1];
    let latin1 = b"caf\xe9\n".to_vec();
    std::fs::write(pair.wc.join("blob.bin"), binary).unwrap();
    std::fs::write(pair.wc.join("latin1.txt"), &latin1).unwrap();
    svn_cli(&pair.wc, &["add", "blob.bin", "latin1.txt"]);
    svn_cli(
        &pair.wc,
        &[
            "propset",
            "svn:mime-type",
            "application/octet-stream",
            "blob.bin",
        ],
    );
    let seeded = svn_commit_wc(&pair.wc, "Add binary and Latin-1 files");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .0,
        seeded
    );
    // The binary and the Latin-1 file reach Git as the bytes SVN holds.
    let seeded_tree = tracked_tree_at(&pair.bare, "refs/heads/main");
    assert_eq!(seeded_tree.get("blob.bin").unwrap(), &binary);
    assert_eq!(seeded_tree.get("latin1.txt").unwrap(), &latin1);
    git_cli(&pair.developer, &["pull", "--ff-only"]);

    // Two SVN revisions and two Git commits touch origin.txt.
    svn_commit_file(&pair.wc, "origin.txt", "SVN first\n", "SVN first");
    let svn_last = svn_commit_file(&pair.wc, "origin.txt", "SVN second\n", "SVN second");
    std::fs::write(pair.wc.join("blob.bin"), [0u8, 1, 2]).unwrap();
    std::fs::write(pair.wc.join("latin1.txt"), b"na\xefve svn\n").unwrap();
    let svn_bytes_rev = svn_commit_wc(&pair.wc, "SVN binary and Latin-1 edits");
    let git_first = pair.developer_commit("origin.txt", "Git first\n", "Git first");
    let git_last = pair.developer_commit("origin.txt", "Git second\n", "Git second");
    let git_bytes = pair.developer_commit_tree(
        &[
            ("blob.bin", Some("\u{0}git")),
            ("latin1.txt", Some("caf\u{e9} git\n")),
        ],
        "Git binary and text edits",
    );
    let unrelated = pair.developer_commit("unrelated.txt", "later\n", "Later unrelated commit");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_ne!(git_first, git_last);

    let before = pair.snapshot().await;
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::UnresolvableConflict { .. })),
        "{result:?}"
    );
    assert_eq!(pair.snapshot().await, before);
    let by_path: BTreeMap<String, _> = pair
        .engine
        .db()
        .list_conflicts(None, 10)
        .unwrap()
        .into_iter()
        .map(|row| (row.file_path.clone(), row))
        .collect();
    assert_eq!(
        by_path.keys().map(String::as_str).collect::<Vec<_>>(),
        ["blob.bin", "latin1.txt", "origin.txt"]
    );

    let text = &by_path["origin.txt"];
    assert_eq!(
        text.svn_rev,
        Some(svn_last),
        "newest SVN revision on the path"
    );
    assert_eq!(
        text.git_sha.as_deref(),
        Some(git_last.as_str()),
        "newest Git commit on the path, not a later unrelated one"
    );
    assert_ne!(text.git_sha.as_deref(), Some(unrelated.as_str()));
    assert_eq!(text.base_content.as_deref(), Some("SVN origin\n"));
    assert_eq!(text.svn_content.as_deref(), Some("SVN second\n"));
    assert_eq!(text.git_content.as_deref(), Some("Git second\n"));

    // Attribution is kept, but bytes that are not exact text are never stored.
    let blob = &by_path["blob.bin"];
    assert_eq!(blob.svn_rev, Some(svn_bytes_rev));
    assert_eq!(blob.git_sha.as_deref(), Some(git_bytes.as_str()));
    assert_eq!(
        (&blob.base_content, &blob.svn_content, &blob.git_content),
        (&None, &None, &None)
    );
    let latin = &by_path["latin1.txt"];
    assert_eq!(latin.svn_rev, Some(svn_bytes_rev));
    assert_eq!(latin.git_sha.as_deref(), Some(git_bytes.as_str()));
    assert_eq!(
        latin.base_content, None,
        "the Latin-1 base exists on both sides but is not UTF-8"
    );
    assert_eq!(latin.svn_content, None, "lossy SVN text must not be stored");
    assert_eq!(latin.git_content.as_deref(), Some("caf\u{e9} git\n"));
}

/// Evidence never feeds auto-merge: non-overlapping edits to one file stay a
/// held conflict with auto-merge enabled. The base is the last state both
/// sides agreed on, including an SVN import after the Git checkpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_conflict_evidence_keeps_holds_and_uses_agreed_base() {
    let pair = QualifiedPair::new_with_svn_branch("conflict-agreed-base", "trunk").await;
    let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\ng\n{last}\n");

    // SVN changes the file and the change is imported, so the agreed base
    // moves past the original SVN origin.
    let imported = lines("a", "h");
    let imported_rev = svn_commit_file(&pair.wc, "origin.txt", &imported, "SVN imported v2");
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
        1
    );
    let watermark = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
    assert_eq!(watermark.0, imported_rev);
    git_cli(&pair.developer, &["pull", "--ff-only"]);

    // Non-overlapping edits: SVN line 1, Git line 8.
    let svn_text = lines("A-svn", "h");
    let git_text = lines("a", "H-git");
    let svn_rev = svn_commit_file(&pair.wc, "origin.txt", &svn_text, "SVN edits line 1");
    let git_sha = pair.developer_commit("origin.txt", &git_text, "Git edits line 8");
    git_cli(&pair.developer, &["push", "origin", "main"]);

    assert!(
        pair.engine.config().sync.auto_merge,
        "this engine must have auto-merge enabled"
    );
    let before = pair.snapshot().await;
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::UnresolvableConflict { file_path, .. }) if file_path == "origin.txt"
        ),
        "evidence must not let auto-merge mutate either side: {result:?}"
    );
    let stats = pair.engine.last_cycle_stats().unwrap();
    assert_eq!(
        (stats.conflicts_detected, stats.conflicts_auto_resolved),
        (1, 0)
    );
    assert_eq!(pair.snapshot().await, before, "both sides unchanged");
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        watermark
    );

    let rows = pair.engine.db().list_conflicts(None, 10).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].svn_rev, Some(svn_rev));
    assert_eq!(rows[0].git_sha.as_deref(), Some(git_sha.as_str()));
    assert_eq!(
        rows[0].base_content.as_deref(),
        Some(imported.as_str()),
        "base is the agreed imported text, not the older checkpoint text"
    );
    assert_eq!(rows[0].svn_content.as_deref(), Some(svn_text.as_str()));
    assert_eq!(rows[0].git_content.as_deref(), Some(git_text.as_str()));
}

/// The base is found after a Git→SVN replay, and files over the evidence cap
/// keep attribution without being read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_conflict_evidence_base_after_replay_and_size_cap() {
    let pair = QualifiedPair::new_with_svn_branch("conflict-replayed-base", "trunk").await;
    let cap = reposync_core::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES;

    // A file over the cap enters through SVN.
    let big = "x".repeat(cap) + "\n";
    svn_commit_file(&pair.wc, "big.txt", &big, "Add a file over the cap");
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
        1
    );
    git_cli(&pair.developer, &["pull", "--ff-only"]);

    // A Git edit is replayed to SVN; it becomes the agreed text.
    pair.developer_commit("origin.txt", "Git replayed\n", "Git edit replayed to SVN");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    svn_cli(&pair.wc, &["update"]);
    assert_eq!(
        std::fs::read_to_string(pair.wc.join("origin.txt")).unwrap(),
        "Git replayed\n"
    );

    let svn_rev = {
        svn_commit_file(
            &pair.wc,
            "big.txt",
            &("y".repeat(cap) + "\n"),
            "SVN big edit",
        );
        svn_commit_file(&pair.wc, "origin.txt", "SVN after replay\n", "SVN edit")
    };
    pair.developer_commit("big.txt", &("z".repeat(cap) + "\n"), "Git big edit");
    let git_sha = pair.developer_commit("origin.txt", "Git after replay\n", "Git edit");
    git_cli(&pair.developer, &["push", "origin", "main"]);

    let before = pair.snapshot().await;
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::UnresolvableConflict { .. })),
        "{result:?}"
    );
    assert_eq!(pair.snapshot().await, before);
    let by_path: BTreeMap<String, _> = pair
        .engine
        .db()
        .list_conflicts(None, 10)
        .unwrap()
        .into_iter()
        .map(|row| (row.file_path.clone(), row))
        .collect();

    let text = &by_path["origin.txt"];
    assert_eq!(text.svn_rev, Some(svn_rev));
    assert_eq!(text.git_sha.as_deref(), Some(git_sha.as_str()));
    assert_eq!(
        text.base_content.as_deref(),
        Some("Git replayed\n"),
        "the replayed text is the agreed base"
    );
    assert_eq!(text.svn_content.as_deref(), Some("SVN after replay\n"));
    assert_eq!(text.git_content.as_deref(), Some("Git after replay\n"));

    let large = &by_path["big.txt"];
    assert!(large.svn_rev.is_some() && large.git_sha.is_some());
    assert_eq!(
        (&large.base_content, &large.svn_content, &large.git_content),
        (&None, &None, &None),
        "files over the cap are not stored"
    );
}

// ===========================================================================
// Test 6: Commit mapping integrity
// ===========================================================================

/// After a sync cycle, verify database records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_commit_mapping_integrity() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);

    svn_commit_file(&wc_path, "a.txt", "alpha", "Add a");
    svn_commit_file(&wc_path, "b.txt", "bravo", "Add b");

    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    // Seed Git watermark so the initial commit doesn't get synced.
    let db = setup_db(&tmp.path().join("sync.db"));
    let head_sha = get_head_sha(&git_work_dir);
    let _ = db.set_state("last_git_hash", &head_sha);

    let config = make_app_config(&svn_url, tmp.path());
    let svn_client = SvnClient::new(&svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);
    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");
    assert_eq!(stats.svn_to_git_count, 2);

    // Verify sync records were written (SVN→Git only).
    let sync_count = engine.db().count_sync_records().unwrap();
    assert_eq!(sync_count, 2, "expected 2 sync records in the database");

    // Verify no errors recorded.
    let error_count = engine.db().count_errors().unwrap();
    assert_eq!(error_count, 0, "expected no errors in audit log");

    // Verify last SVN revision was updated.
    let last_rev = engine.db().get_last_svn_revision().unwrap();
    assert!(
        last_rev.is_some(),
        "expected last SVN revision to be recorded"
    );
    assert!(
        last_rev.unwrap() >= 2,
        "expected last SVN revision >= 2, got {:?}",
        last_rev
    );
}

// ===========================================================================
// Test 7: Multi-commit Git → SVN replay order
// ===========================================================================

/// When multiple Git commits modify the same file, they must be replayed
/// oldest-first so that the final SVN content matches the latest Git state
/// and intermediate SVN revisions map correctly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_git_to_svn_multi_commit_order() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());

    // SVN needs an initial commit for checkout_head to work.
    let wc_path = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc_path);
    svn_commit_file(&wc_path, ".gitkeep", "", "Initial SVN commit");

    // Set up Git repo.
    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    let initial_sha = get_head_sha(&git_work_dir);

    // Make 3 sequential Git commits modifying the same file.
    std::fs::write(git_work_dir.join("data.txt"), "version 1\n").unwrap();
    git_client
        .commit(
            "Write version 1",
            "Dev",
            "dev@example.com",
            "Dev",
            "dev@example.com",
        )
        .unwrap();

    std::fs::write(git_work_dir.join("data.txt"), "version 2\n").unwrap();
    git_client
        .commit(
            "Write version 2",
            "Dev",
            "dev@example.com",
            "Dev",
            "dev@example.com",
        )
        .unwrap();

    std::fs::write(git_work_dir.join("data.txt"), "version 3\n").unwrap();
    git_client
        .commit(
            "Write version 3",
            "Dev",
            "dev@example.com",
            "Dev",
            "dev@example.com",
        )
        .unwrap();

    git_client.push("origin", "main").unwrap();

    // Set up DB and engine.
    let db = setup_db(&tmp.path().join("sync.db"));
    let _ = db.set_state("last_svn_rev", "1");
    let _ = db.set_state("last_git_hash", &initial_sha);

    let config = make_app_config(&svn_url, tmp.path());
    let svn_client = SvnClient::new(&svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);
    let stats = engine.run_sync_cycle().await.expect("sync cycle failed");

    assert_eq!(stats.git_to_svn_count, 3, "expected 3 Git commits synced");
    assert_eq!(stats.conflicts_detected, 0, "expected no conflicts");

    // Verify final SVN content matches the LATEST Git commit.
    let svn_verify = SvnClient::new(&svn_url, "", "");
    let info = svn_verify.info().await.unwrap();
    let verify_dir = tmp.path().join("verify_final");
    svn_verify
        .export("", info.latest_rev, &verify_dir)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(verify_dir.join("data.txt")).unwrap(),
        "version 3\n",
        "final SVN content must match the newest Git commit"
    );

    // Verify intermediate SVN revisions have correct chronological content.
    // Rev 2 = first synced commit ("version 1"), Rev 3 = second, Rev 4 = third.
    let verify_v1 = tmp.path().join("verify_v1");
    svn_verify.export("", 2, &verify_v1).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(verify_v1.join("data.txt")).unwrap(),
        "version 1\n",
        "SVN r2 should contain version 1 (oldest commit first)"
    );

    let verify_v2 = tmp.path().join("verify_v2");
    svn_verify.export("", 3, &verify_v2).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(verify_v2.join("data.txt")).unwrap(),
        "version 2\n",
        "SVN r3 should contain version 2 (middle commit)"
    );

    // Verify sync records were written with correct count.
    let sync_count = engine.db().count_sync_records().unwrap();
    assert_eq!(sync_count, 3, "expected 3 sync records");

    // Verify watermark advanced to the latest Git SHA (the third commit).
    let final_git_hash = engine
        .db()
        .get_state("last_git_hash")
        .unwrap()
        .expect("last_git_hash should be set");
    let head_sha = get_head_sha(&tmp.path().join("git_work"));
    assert_eq!(
        final_git_hash, head_sha,
        "watermark must point to the latest Git commit"
    );
}

// ===========================================================================
// Test 8: Forced failure → persisted failed audit entry + error count
// ===========================================================================

/// When `SyncEngine::run_sync_cycle()` fails (e.g. invalid SVN URL), the
/// engine must:
/// 1. Persist a failed audit entry (`success = false`).
/// 2. Increment `count_errors()`.
/// 3. Set sync state to "error".
///
/// This test is deterministic: it uses a valid Git repo but an invalid SVN
/// URL that is guaranteed to fail during `fetch_svn_changes()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_team_mode_forced_failure_persists_audit_entry() {
    if !svn_available() {
        eprintln!("SKIPPED: svn/svnadmin not found in PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();

    // Point at a non-existent SVN repository — deterministic failure.
    let bad_svn_url = format!(
        "file://{}/this_repo_does_not_exist_12345",
        tmp.path().display()
    );

    // Set up a valid Git repo (the engine needs one to construct).
    let git_work_dir = tmp.path().join("git_work");
    let bare_dir = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work_dir, &bare_dir);

    // Seed watermarks so the engine tries to contact SVN.
    let db = setup_db(&tmp.path().join("sync.db"));
    let head_sha = get_head_sha(&git_work_dir);
    let _ = db.set_state("last_git_hash", &head_sha);

    // Verify no errors before the cycle.
    assert_eq!(
        db.count_errors().unwrap(),
        0,
        "expected 0 errors before sync"
    );

    let config = make_app_config(&bad_svn_url, tmp.path());
    let svn_client = SvnClient::new(&bad_svn_url, "", "");
    let mapper = Arc::new(make_identity_mapper());

    let engine = SyncEngine::new(config, db, svn_client, git_client, mapper);

    // run_sync_cycle should return Err (SVN info fails on bad URL).
    let result = engine.run_sync_cycle().await;
    assert!(
        result.is_err(),
        "sync cycle should fail with invalid SVN URL"
    );

    // --- Verify acceptance criteria ---

    // 1. A failed audit entry was persisted.
    let audit_entries = engine.db().list_audit_log(10, 0).unwrap();
    assert!(
        !audit_entries.is_empty(),
        "expected at least 1 audit entry after failed sync"
    );
    let latest = &audit_entries[0]; // newest first
    assert_eq!(latest.action, "sync_cycle");
    assert!(
        !latest.success,
        "audit entry should have success=false for failed cycle"
    );
    assert!(
        latest
            .details
            .as_deref()
            .unwrap_or("")
            .contains("sync failed"),
        "audit details should describe the failure, got: {:?}",
        latest.details
    );

    // 2. count_errors() incremented.
    let error_count = engine.db().count_errors().unwrap();
    assert_eq!(
        error_count, 1,
        "count_errors should be 1 after one failed sync cycle"
    );

    // 3. Sync state is "error".
    let sync_state = engine
        .db()
        .get_state("sync_state")
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        sync_state, "error",
        "sync_state should be 'error' after failed cycle"
    );
}

// Review 5: receipt policy must be checked before admitting any cursor shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_policy_equal_cursor_filtered_commit_rejected() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Nonempty filtered Git commit",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        filtered
    );
    assert_eq!(
        inbound_git_sha_kv(pair.engine.db(), "pair"),
        Some(filtered.clone())
    );
    let receipt_key = format!("handled_git_no_target_pair_{filtered}");
    let receipt: serde_json::Value =
        serde_json::from_str(&pair.engine.db().get_state(&receipt_key).unwrap().unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "filtered");
    let before = pair.snapshot().await;
    let db = Database::new(&pair.db_path).unwrap();
    let mut changed = SyncEngine::new(
        pair.engine.config().clone(),
        db,
        SvnClient::new(&pair.svn_url, "", ""),
        GitClient::new(&pair.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    changed.set_repo_id("pair".into());
    changed.set_path_rules(vec!["blocked/".into()], vec![]);
    assert!(matches!(changed.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "receipt_policy_changed"));
    assert_eq!(pair.snapshot().await, before);
    drop(changed);
    let saved_receipt = pair.engine.db().get_state(&receipt_key).unwrap().unwrap();
    let generation =
        reposync_core::echo_receipt_scope::repo_echo_generation(pair.engine.db(), "pair").unwrap();
    let scope = reposync_core::db::repo_scope_identity::repository_scope_uuid(
        &pair.engine.db().conn(),
        "pair",
    )
    .unwrap();
    let scoped_receipt_key = reposync_core::echo_receipt_scope::handled_git_no_target_state_key(
        &scope, generation, &filtered,
    );
    pair.engine
        .db()
        .set_state(&receipt_key, "{malformed")
        .unwrap();
    pair.engine
        .db()
        .set_state(&scoped_receipt_key, "{malformed")
        .unwrap();
    assert!(matches!(pair.engine.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "unverified_no_target_receipt"));
    assert_eq!(pair.snapshot().await, before);
    pair.engine
        .db()
        .set_state(&receipt_key, &saved_receipt)
        .unwrap();
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let allowed = pair.developer_commit(
        "allow/work.txt",
        "ordinary work\n",
        "Ordinary work under unchanged policy",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        allowed
    );
    let svn_rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let tree = svn_tree(&pair, svn_rev).await;
    assert_eq!(
        tree.get("allow/work.txt"),
        Some(&b"ordinary work\n".to_vec())
    );
    assert!(!tree.contains_key("blocked.txt"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_POLICY_EQUAL_CURSOR", "filtered":filtered,
            "receipt":receipt, "changed_policy_block":"receipt_policy_changed",
            "prewrite_snapshot_preserved":true, "same_policy_successor":allowed,
            "same_policy_applied_once":1, "svn_tree":tree_hashes(&tree)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_policy_split_cursor_filtered_commit_rejected() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Filtered before SVN publication",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let svn_rev = svn_commit_file(
        &pair.wc,
        "origin.txt",
        "SVN after filtered Git\n",
        "Incoming after filtered Git",
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
        1
    );
    assert_ne!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        filtered
    );
    assert_eq!(
        inbound_git_sha_kv(pair.engine.db(), "pair"),
        Some(filtered.clone())
    );
    let before = pair.snapshot().await;
    let db = Database::new(&pair.db_path).unwrap();
    let mut changed = SyncEngine::new(
        pair.engine.config().clone(),
        db,
        SvnClient::new(&pair.svn_url, "", ""),
        GitClient::new(&pair.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    changed.set_repo_id("pair".into());
    changed.set_path_rules(vec!["blocked/".into()], vec![]);
    assert!(matches!(changed.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "receipt_policy_changed"));
    assert_eq!(pair.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_POLICY_SPLIT_CURSOR", "filtered":filtered,
            "svn_revision":svn_rev, "emitted":before.watermark.1,
            "kv":before.kv_cursor, "changed_policy_block":"receipt_policy_changed",
            "prewrite_snapshot_preserved":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_policy_kv_only_filtered_commit_rejected() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Filtered before KV-only overlay",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    // Explicit synthetic legacy overlay: the pinned old generator does not
    // create this absent-column shape.
    pair.engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = '' WHERE id = 'pair'",
            [],
        )
        .unwrap();
    assert_eq!(
        inbound_git_sha_kv(pair.engine.db(), "pair"),
        Some(filtered.clone())
    );
    let before = pair.snapshot().await;
    let db = Database::new(&pair.db_path).unwrap();
    let mut changed = SyncEngine::new(
        pair.engine.config().clone(),
        db,
        SvnClient::new(&pair.svn_url, "", ""),
        GitClient::new(&pair.bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    changed.set_repo_id("pair".into());
    changed.set_path_rules(vec!["blocked/".into()], vec![]);
    assert!(matches!(changed.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "receipt_policy_changed"));
    assert_eq!(pair.snapshot().await, before);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_POLICY_KV_ONLY", "filtered":filtered,
            "synthetic_column_absent":true, "kv":before.kv_cursor,
            "changed_policy_block":"receipt_policy_changed", "prewrite_snapshot_preserved":true
        })
    );
}

struct TestOutboundFault<'a> {
    engine: &'a reposync_core::sync_engine::SyncEngine,
    kind: &'static str,
    env_key: Option<&'static str>,
}
impl TestOutboundFault<'_> {
    fn new<'a>(
        engine: &'a reposync_core::sync_engine::SyncEngine,
        kind: &'static str,
        sha: &str,
        bridge: &Path,
        git_path: &str,
    ) -> TestOutboundFault<'a> {
        match kind {
            "read" => engine.set_git_content_read_test_fault(sha, bridge, git_path),
            "stage" => std::env::set_var(
                "REPOSYNC_TEST_SVN_STAGE_FAULT",
                format!("{}|{}", sha, bridge.display()),
            ),
            _ => panic!("unknown fault"),
        }
        TestOutboundFault {
            engine,
            kind,
            env_key: if kind == "stage" {
                Some("REPOSYNC_TEST_SVN_STAGE_FAULT")
            } else {
                None
            },
        }
    }
}
impl Drop for TestOutboundFault<'_> {
    fn drop(&mut self) {
        if self.kind == "read" {
            self.engine.clear_git_content_read_test_fault();
        } else if let Some(key) = self.env_key {
            std::env::remove_var(key);
        }
    }
}

struct TestOutboundPause(String);
impl TestOutboundPause {
    fn new(key: &'static str, sha: &str, bridge: &Path, dir: &Path) -> Self {
        let scoped_key = format!(
            "{key}_{sha}_{}",
            hex::encode(sha2::Sha256::digest(bridge.to_string_lossy().as_bytes()))
        );
        std::env::set_var(&scoped_key, dir);
        Self(scoped_key)
    }
}
impl Drop for TestOutboundPause {
    fn drop(&mut self) {
        std::env::remove_var(&self.0);
    }
}

async fn wait_outbound_pause(dir: &Path) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while !dir.join("ready").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "outbound test boundary not reached"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn assert_outbound_fault_stops_and_retries(kind: &'static str, case: &str) {
    let pair = QualifiedPair::new().await;
    let first = pair.developer_commit("fault.txt", "must not vanish\n", "First queued Git change");
    let second = pair.developer_commit("later.txt", "later work\n", "Second queued Git change");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    let fault = TestOutboundFault::new(&pair.engine, kind, &first, &pair.bridge, "fault.txt");
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        result.is_err(),
        "{kind} fault was incorrectly treated as no-target proof"
    );
    drop(fault);
    let after_failure = pair.snapshot().await;
    assert_eq!(after_failure.svn_rev, before.svn_rev);
    assert_eq!(after_failure.svn_origin, before.svn_origin);
    assert_eq!(after_failure.remote_sha, before.remote_sha);
    assert_eq!(after_failure.remote_tree, before.remote_tree);
    assert_eq!(after_failure.watermark, before.watermark);
    assert_eq!(after_failure.kv_cursor, before.kv_cursor);
    assert_eq!(after_failure.mapping_count, before.mapping_count);
    assert_eq!(after_failure.bridge_sha, second);
    assert!(after_failure.bridge_status.is_empty());
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        pair.imported_base
    );
    for sha in [&first, &second] {
        assert_eq!(
            pair.engine
                .db()
                .get_state(&format!("handled_git_no_target_pair_{sha}"))
                .unwrap(),
            None
        );
        let count: i64 = pair.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }
    let retry = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(retry.git_to_svn_count, 2);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        second
    );
    for sha in [&first, &second] {
        let count: i64 = pair.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }
    let rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let svn = svn_tree(&pair, rev).await;
    assert_eq!(svn, tracked_tree(&pair.bridge));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":case, "fault":kind, "first":first, "queued_successor":second,
            "failed_without_receipt_or_advance":true, "retry_applied_each_once":true,
            "final_svn_revision":rev, "final_svn_tree":tree_hashes(&svn),
            "final_git_tree":tree_hashes(&tracked_tree(&pair.bridge))
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_no_target_read_failure_preserves_pending_successor() {
    assert_outbound_fault_stops_and_retries("read", "R01_NO_TARGET_READ_FAILURE").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_no_target_stage_failure_preserves_pending_successor() {
    assert_outbound_fault_stops_and_retries("stage", "R01_NO_TARGET_STAGE_FAILURE").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_nonempty_already_represented_delta_is_verified() {
    let pair = QualifiedPair::new().await;
    let rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    git_cli(
        &pair.developer,
        &["update-index", "--chmod=+x", "origin.txt"],
    );
    git_cli(
        &pair.developer,
        &[
            "commit",
            "-m",
            "Git mode-only delta with represented content",
        ],
    );
    let mode_sha = get_head_sha(&pair.developer);
    let successor = pair.developer_commit(
        "later.txt",
        "queued after mode change\n",
        "Queued successor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    // A change of only the executable bit is a real change for SVN: it becomes
    // a revision that sets svn:executable, and the queued successor follows.
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 2));
    let svn = SvnClient::new(&pair.svn_url, "", "");
    assert_eq!(svn.info().await.unwrap().latest_rev, rev + 2);
    let properties = svn
        .file_properties_at_rev("origin.txt", rev + 1)
        .await
        .unwrap();
    assert!(
        properties.contains("name=\"svn:executable\""),
        "{properties}"
    );
    assert_eq!(
        svn.cat("origin.txt", rev + 1).await.unwrap(),
        "SVN origin\n"
    );
    for sha in [&mode_sha, &successor] {
        let count: i64 = pair.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }
    let repeat = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_VERIFIED_NO_DELTA", "source_commit":mode_sha,
            "queued_successor":successor, "old_oracle":"unsupported_git_semantics_before_write",
            "new_oracle":"mode_only_commit_sets_svn_executable",
            "pinned_svn_revision":rev, "mode_revision":rev + 1,
            "target_byte_tree":tree_hashes(&svn_tree(&pair, rev + 2).await),
            "source_git_entry":git_output(&pair.developer, &["ls-tree", &mode_sha, "origin.txt"])
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_regular_content_already_represented_is_verified() {
    let pair = QualifiedPair::new().await;
    let source_sha = pair.developer_commit(
        "origin.txt",
        "same regular content\n",
        "Regular content delta",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let pause_dir = pair.tmp.path().join("before-outbound-checkout");
    std::fs::create_dir(&pause_dir).unwrap();
    let pause = TestOutboundPause::new(
        "REPOSYNC_TEST_BEFORE_GIT_TO_SVN_CHECKOUT",
        &source_sha,
        &pair.bridge,
        &pause_dir,
    );
    let (cycle, represented_rev) = tokio::join!(pair.engine.run_sync_cycle(), async {
        wait_outbound_pause(&pause_dir).await;
        let rev = svn_commit_file(
            &pair.wc,
            "origin.txt",
            "same regular content\n",
            "Independent matching SVN content",
        );
        std::fs::write(pause_dir.join("release"), b"").unwrap();
        rev
    });
    drop(pause);
    let cycle = cycle.unwrap();
    assert_eq!(cycle.git_to_svn_count, 0);
    assert_eq!(
        SvnClient::new(&pair.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        represented_rev
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        source_sha
    );
    let key = format!("handled_git_no_target_pair_{source_sha}");
    let receipt: serde_json::Value = serde_json::from_str(
        &pair
            .engine
            .db()
            .get_state(&key)
            .unwrap()
            .expect("semantic no-target receipt"),
    )
    .unwrap();
    assert_eq!(receipt["version"], 3);
    assert_eq!(receipt["outcome"], "no_svn_delta");
    assert_eq!(receipt["target"]["svn_revision"], represented_rev);
    assert_eq!(
        receipt["target"]["semantic_projection"],
        "regular_file_bytes_no_properties_v1"
    );
    assert_eq!(receipt["target"]["paths"]["origin.txt"]["git_mode"], 33188);
    assert_eq!(
        receipt["target"]["paths"]["origin.txt"]["svn_executable"],
        false
    );
    let old_v2 = serde_json::json!({
        "version":2,"repo_id":"pair","git_sha":source_sha,
        "outcome":"no_svn_delta","projection":receipt["projection"],
        "target":{"svn_revision":represented_rev,"svn_uuid":receipt["target"]["svn_uuid"],
                  "svn_url":receipt["target"]["svn_url"],"paths":{"origin.txt":receipt["target"]["paths"]["origin.txt"]["sha256"]}}
    });
    let v3 = pair.engine.db().get_state(&key).unwrap().unwrap();
    pair.engine
        .db()
        .set_state(&key, &old_v2.to_string())
        .unwrap();
    assert!(matches!(pair.engine.run_sync_cycle().await,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "unverified_no_target_receipt"));
    pair.engine.db().set_state(&key, &v3).unwrap();
    assert_eq!(pair.engine.db().get_state(&key).unwrap(), Some(v3));
    let svn = svn_tree(&pair, represented_rev).await;
    assert_eq!(svn, tracked_tree(&pair.developer));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_REPRESENTED_CONTENT", "source_commit":source_sha,
            "pinned_svn_revision":represented_rev, "semantic_receipt":receipt,
            "old_v2_unverified":true, "full_svn_bytes":tree_hashes(&svn),
            "full_git_bytes":tree_hashes(&tracked_tree(&pair.developer)),
            "git_entry":git_output(&pair.developer, &["ls-tree", &source_sha, "origin.txt"])
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r01_target_changes_during_no_delta_proof_blocks_successor() {
    let pair = QualifiedPair::new().await;
    let first = pair.developer_commit("origin.txt", "represented first\n", "Regular content first");
    let successor = pair.developer_commit("later.txt", "queued successor\n", "Queued after first");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let checkout_pause = pair.tmp.path().join("before-checkout");
    let verify_pause = pair.tmp.path().join("before-verify");
    std::fs::create_dir(&checkout_pause).unwrap();
    std::fs::create_dir(&verify_pause).unwrap();
    let checkout_guard = TestOutboundPause::new(
        "REPOSYNC_TEST_BEFORE_GIT_TO_SVN_CHECKOUT",
        &first,
        &pair.bridge,
        &checkout_pause,
    );
    let verify_guard = TestOutboundPause::new(
        "REPOSYNC_TEST_BEFORE_NO_TARGET_VERIFY",
        &first,
        &pair.bridge,
        &verify_pause,
    );
    let old_checkpoint = pair.engine.db().get_repo_watermark("pair").unwrap();
    let old_mapping_count = pair.snapshot().await.mapping_count;
    let (result, (represented_rev, mismatched_rev)) =
        tokio::join!(pair.engine.run_sync_cycle(), async {
            wait_outbound_pause(&checkout_pause).await;
            let represented = svn_commit_file(
                &pair.wc,
                "origin.txt",
                "represented first\n",
                "Independent representation",
            );
            std::fs::write(checkout_pause.join("release"), b"").unwrap();
            wait_outbound_pause(&verify_pause).await;
            let mismatch = svn_commit_file(
                &pair.wc,
                "origin.txt",
                "different newer target\n",
                "Intervening target change",
            );
            std::fs::write(verify_pause.join("release"), b"").unwrap();
            (represented, mismatch)
        });
    drop(checkout_guard);
    drop(verify_guard);
    assert!(matches!(result,
        Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "unverified_no_target"));
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap(),
        old_checkpoint
    );
    assert_eq!(pair.snapshot().await.mapping_count, old_mapping_count);
    assert_eq!(
        SvnClient::new(&pair.svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        mismatched_rev
    );
    assert_eq!(mismatched_rev, represented_rev + 1);
    for sha in [&first, &successor] {
        assert_eq!(
            pair.engine
                .db()
                .get_state(&format!("handled_git_no_target_pair_{sha}"))
                .unwrap(),
            None
        );
        let count: i64 = pair.engine.db().conn().query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
            [sha], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }
    let svn = svn_tree(&pair, mismatched_rev).await;
    assert_eq!(svn["origin.txt"], b"different newer target\n");
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R01_TARGET_MISMATCH", "first":first, "queued_successor":successor,
            "represented_revision":represented_rev, "mismatched_revision":mismatched_rev,
            "failed_without_receipt_or_checkpoint_advance":true,
            "target_byte_tree":tree_hashes(&svn),
            "source_git_entry":git_output(&pair.developer, &["ls-tree", &first, "origin.txt"])
        })
    );
}

#[cfg(feature = "reliability-fixture")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_pinned_old_topology_read_safe_inventory() {
    let tmp = TempDir::new().unwrap();
    assert_fixture_owned(tmp.path());
    let old_root = tmp.path().join("pinned-old-topology");
    let generator =
        std::env::var("REPOSYNC_OLD_GENERATOR").expect("pinned old generator must be packaged");
    let generation = Command::new(&generator)
        .args([
            "generate_legacy_topology",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("REPOSYNC_OLD_TOPOLOGY_DIR", &old_root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture Developer")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture Developer")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        generation.status.success(),
        "pinned old topology: {} {}",
        String::from_utf8_lossy(&generation.stdout),
        String::from_utf8_lossy(&generation.stderr)
    );
    let old_evidence = String::from_utf8_lossy(&generation.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("OLD_TOPOLOGY_EVIDENCE "))
        .map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap())
        .expect("old production topology evidence missing");
    assert_eq!(old_evidence["pair"]["svn_rev"], 2);
    assert_eq!(old_evidence["pair_two"]["svn_rev"], 2);
    assert_ne!(
        old_evidence["pair"]["git_sha"],
        old_evidence["pair_two"]["git_sha"]
    );
    assert_eq!(old_evidence["disabled"]["enabled"], false);
    let original = old_root.join("install");
    let copy = tmp.path().join("quiesced-copy");
    copy_install_tree(&original, &copy);
    assert_eq!(
        tree_hashes(&exported_tree(&original)),
        tree_hashes(&exported_tree(&copy))
    );
    let inventory_script = std::env::var("REPOSYNC_INVENTORY_SCRIPT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/reliability-inventory.py"
        )
        .to_string()
    });
    let python_bin = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("python3"))
        .find(|path| path.is_file())
        .expect("fixture Python interpreter");
    let python = |args: &[&str]| {
        Command::new(&python_bin)
            .arg(&inventory_script)
            .args(args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PATH", "/nonexistent")
            .output()
            .unwrap()
    };
    let seal_output = python(&["--seal-copy", copy.to_str().unwrap()]);
    assert!(
        seal_output.status.success(),
        "seal: {}",
        String::from_utf8_lossy(&seal_output.stderr)
    );
    let seal_path = tmp.path().join("seal.json");
    std::fs::write(&seal_path, &seal_output.stdout).unwrap();
    let report_output = python(&[
        "--copy",
        copy.to_str().unwrap(),
        "--manifest",
        seal_path.to_str().unwrap(),
    ]);
    assert!(
        report_output.status.success(),
        "inventory: {}",
        String::from_utf8_lossy(&report_output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&report_output.stdout).unwrap();
    let repositories = report["repositories"].as_array().unwrap();
    assert_eq!(repositories.len(), 3);
    for (id, classification) in [
        ("pair", "qualified_fixture_shape"),
        ("pair_two", "qualified_fixture_shape"),
        ("pair_disabled", "not_qualified"),
    ] {
        let row = repositories.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["classification"], classification);
        assert_eq!(row["source"]["svn_uuid"], "UNKNOWN_LOCAL_ONLY");
        assert_eq!(row["credentials"]["repo_svn_secret_present"], true);
        assert_eq!(row["credentials"]["repo_git_secret_present"], true);
        if id != "pair_disabled" {
            assert_eq!(row["checkpoints"]["repository_svn_revision"], 2);
            assert_eq!(
                row["checkpoints"]["scoped_git_kv"],
                row["checkpoints"]["repository_git_column"]
            );
            assert_eq!(
                row["target"]["local_ref"],
                row["checkpoints"]["repository_git_column"]
            );
            assert!(row["applied_mappings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["svn_rev"] == 2
                    && entry["git_sha"] == row["checkpoints"]["repository_git_column"]));
        }
    }
    let report_text = String::from_utf8(report_output.stdout.clone()).unwrap();
    for secret in [
        "synthetic-svn-pair",
        "synthetic-git-pair",
        "synthetic-svn-pair_two",
        "synthetic-git-pair_two",
        "synthetic-svn-pair_disabled",
        "synthetic-git-pair_disabled",
    ] {
        assert!(
            !report_text.contains(secret),
            "inventory leaked a synthetic credential"
        );
    }
    let repeated = python(&[
        "--copy",
        copy.to_str().unwrap(),
        "--manifest",
        seal_path.to_str().unwrap(),
    ]);
    assert!(repeated.status.success());
    assert_eq!(
        repeated.stdout, report_output.stdout,
        "inventory is not deterministic"
    );
    let after_seal = python(&["--seal-copy", copy.to_str().unwrap()]);
    assert_eq!(
        after_seal.stdout, seal_output.stdout,
        "input hashes or permissions changed"
    );
    assert_eq!(
        tree_hashes(&exported_tree(&original)),
        tree_hashes(&exported_tree(&copy))
    );

    // These are explicit synthetic fault overlays, not states claimed to have
    // been emitted by unchanged old production code.
    let degraded = tmp.path().join("synthetic-pruned-overlay");
    copy_install_tree(&original, &degraded);
    {
        let db = rusqlite::Connection::open(degraded.join("reposync.db")).unwrap();
        assert_eq!(db.execute("DELETE FROM sync_records WHERE repo_id = 'pair' AND svn_rev = 2 AND direction = 'svn_to_git'", []).unwrap(), 1);
    }
    let degraded_seal = python(&["--seal-copy", degraded.to_str().unwrap()]);
    assert!(degraded_seal.status.success());
    let degraded_manifest = tmp.path().join("pruned-seal.json");
    std::fs::write(&degraded_manifest, degraded_seal.stdout).unwrap();
    let degraded_report = python(&[
        "--copy",
        degraded.to_str().unwrap(),
        "--manifest",
        degraded_manifest.to_str().unwrap(),
    ]);
    assert!(degraded_report.status.success());
    let degraded_json: serde_json::Value = serde_json::from_slice(&degraded_report.stdout).unwrap();
    assert_eq!(
        degraded_json["repositories"][0]["classification"],
        "needs_reconciliation"
    );

    let missing_receipt = tmp.path().join("synthetic-missing-receipt-overlay");
    copy_install_tree(&original, &missing_receipt);
    let synthetic_cursor = "a".repeat(40);
    {
        let db = rusqlite::Connection::open(missing_receipt.join("reposync.db")).unwrap();
        db.execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&synthetic_cursor],
        )
        .unwrap();
        db.execute(
            "UPDATE kv_state SET value = ?1 WHERE key = 'last_git_sha_pair'",
            [&synthetic_cursor],
        )
        .unwrap();
    }
    let missing_seal = python(&["--seal-copy", missing_receipt.to_str().unwrap()]);
    assert!(missing_seal.status.success());
    let missing_manifest = tmp.path().join("missing-seal.json");
    std::fs::write(&missing_manifest, missing_seal.stdout).unwrap();
    let missing_report = python(&[
        "--copy",
        missing_receipt.to_str().unwrap(),
        "--manifest",
        missing_manifest.to_str().unwrap(),
    ]);
    assert!(missing_report.status.success());
    let missing_json: serde_json::Value = serde_json::from_slice(&missing_report.stdout).unwrap();
    assert_eq!(
        missing_json["repositories"][0]["classification"],
        "needs_reconciliation"
    );
    assert!(missing_json["repositories"][0]["missing_proof"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry == "no_target_receipt_or_applied_mapping_missing"));

    let unverified_receipt = tmp.path().join("synthetic-v1-receipt-overlay");
    copy_install_tree(&original, &unverified_receipt);
    {
        let db = rusqlite::Connection::open(unverified_receipt.join("reposync.db")).unwrap();
        let sha = old_evidence["pair"]["git_sha"].as_str().unwrap();
        let value = serde_json::json!({"version":1,"repo_id":"pair","git_sha":sha,
            "outcome":"no_svn_delta","projection":"{\"allowed_paths\":[],\"blocked_patterns\":[]}"});
        db.execute(
            "INSERT INTO kv_state (key,value,updated_at) VALUES (?1,?2,'')",
            rusqlite::params![
                format!("handled_git_no_target_pair_{sha}"),
                value.to_string()
            ],
        )
        .unwrap();
    }
    let receipt_seal = python(&["--seal-copy", unverified_receipt.to_str().unwrap()]);
    assert!(receipt_seal.status.success());
    let receipt_manifest = tmp.path().join("receipt-seal.json");
    std::fs::write(&receipt_manifest, receipt_seal.stdout).unwrap();
    let receipt_report = python(&[
        "--copy",
        unverified_receipt.to_str().unwrap(),
        "--manifest",
        receipt_manifest.to_str().unwrap(),
    ]);
    assert!(receipt_report.status.success());
    let receipt_json: serde_json::Value = serde_json::from_slice(&receipt_report.stdout).unwrap();
    assert_eq!(
        receipt_json["repositories"][0]["classification"],
        "needs_reconciliation"
    );
    assert_eq!(
        receipt_json["repositories"][0]["no_target_receipts"][0]["target_proof_present"],
        false
    );

    let unknown = tmp.path().join("synthetic-effect-unknown-overlay");
    copy_install_tree(&original, &unknown);
    {
        let db = rusqlite::Connection::open(unknown.join("reposync.db")).unwrap();
        db.execute("INSERT INTO kv_state (key,value,updated_at) VALUES ('effect_unknown_pair','synthetic-test-only','')", []).unwrap();
    }
    let unknown_seal = python(&["--seal-copy", unknown.to_str().unwrap()]);
    assert!(unknown_seal.status.success());
    let unknown_manifest = tmp.path().join("unknown-seal.json");
    std::fs::write(&unknown_manifest, unknown_seal.stdout).unwrap();
    let unknown_report = python(&[
        "--copy",
        unknown.to_str().unwrap(),
        "--manifest",
        unknown_manifest.to_str().unwrap(),
    ]);
    assert!(unknown_report.status.success());
    let unknown_json: serde_json::Value = serde_json::from_slice(&unknown_report.stdout).unwrap();
    assert_eq!(
        unknown_json["repositories"][0]["classification"],
        "external_effect_unknown"
    );

    let wal_copy = tmp.path().join("synthetic-incomplete-wal-overlay");
    copy_install_tree(&original, &wal_copy);
    std::fs::write(
        wal_copy.join("reposync.db-wal"),
        b"synthetic incomplete WAL",
    )
    .unwrap();
    assert!(!python(&["--seal-copy", wal_copy.to_str().unwrap()])
        .status
        .success());
    let wrong_schema = tmp.path().join("synthetic-future-schema-overlay");
    copy_install_tree(&original, &wrong_schema);
    {
        let db = rusqlite::Connection::open(wrong_schema.join("reposync.db")).unwrap();
        db.execute_batch("PRAGMA user_version = 13").unwrap();
    }
    let wrong_seal = python(&["--seal-copy", wrong_schema.to_str().unwrap()]);
    assert!(wrong_seal.status.success());
    let wrong_manifest = tmp.path().join("wrong-seal.json");
    std::fs::write(&wrong_manifest, wrong_seal.stdout).unwrap();
    assert!(!python(&[
        "--copy",
        wrong_schema.to_str().unwrap(),
        "--manifest",
        wrong_manifest.to_str().unwrap()
    ])
    .status
    .success());

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R10_PINNED_OLD_TOPOLOGY_INVENTORY", "old_generation":old_evidence,
            "old_generator_sha256":hex::encode(sha2::Sha256::digest(std::fs::read(&generator).unwrap())),
            "original_copy_file_count":report["file_count"],
            "input_hashes_and_permissions_unchanged":true,
            "repeated_report_equal":true, "no_git_or_svn_cli_on_inventory_path":true,
            "credential_values_redacted":true,
            "classifications":repositories.iter().map(|row| serde_json::json!({
                "id":row["id"], "classification":row["classification"],
                "svn_revision":row["checkpoints"]["repository_svn_revision"],
                "mapped_rows":row["applied_mappings"].as_array().unwrap().len()
            })).collect::<Vec<_>>(),
            "synthetic_pruned_reconciliation":true,
            "synthetic_missing_receipt_reconciliation":true,
            "synthetic_v1_unverified_receipt_reconciliation":true,
            "synthetic_external_effect_unknown":true,
            "incomplete_wal_refused":true, "future_schema_refused":true,
            "production_eligibility":"NOT_ESTABLISHED"
        })
    );
}

#[cfg(feature = "reliability-fixture")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r10_inventory_authority_and_confined_reads() {
    let tmp = TempDir::new().unwrap();
    assert_fixture_owned(tmp.path());
    let old_root = tmp.path().join("pinned-old-authority");
    let generator =
        std::env::var("REPOSYNC_OLD_GENERATOR").expect("pinned old generator must be packaged");
    let generated = Command::new(&generator)
        .args([
            "generate_legacy_topology",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("REPOSYNC_OLD_TOPOLOGY_DIR", &old_root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture Developer")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture Developer")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "pinned old topology generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let inventory = std::env::var("REPOSYNC_INVENTORY_SCRIPT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/reliability-inventory.py"
        )
        .to_string()
    });
    let probes = std::env::var("REPOSYNC_INVENTORY_PROBES_SCRIPT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/reliability-inventory-probes.py"
        )
        .to_string()
    });
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("python3"))
        .find(|path| path.is_file())
        .expect("fixture Python interpreter");
    let work = tmp.path().join("inventory-overlays");
    let result = Command::new(python)
        .args([
            &probes,
            "--inventory-script",
            &inventory,
            "--old-install",
            old_root.join("install").to_str().unwrap(),
            "--work",
            work.to_str().unwrap(),
        ])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PATH", "/nonexistent")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "inventory probes: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let evidence: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(evidence["case"], "R10_INVENTORY_AUTHORITY_CONFINEMENT");
    assert_eq!(evidence["outside_canary_open_count"], 0);
    assert!(evidence["reports"].as_object().unwrap().len() >= 14);
    eprintln!("RELIABILITY_EVIDENCE {}", evidence);
}

fn svn_youngest(url: &str) -> i64 {
    let repo = url.strip_prefix("file://").unwrap();
    let output = Command::new("svnlook")
        .args(["youngest", repo])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap()
}

fn reopen_pair(fixture: &QualifiedPair) -> SyncEngine {
    open_persisted_pair(
        fixture.engine.config().clone(),
        &fixture.db_path,
        &fixture.bridge,
        &fixture.svn_url,
        &fixture.repo_id,
    )
}

fn open_persisted_pair(
    config: AppConfig,
    db_path: &Path,
    bridge: &Path,
    svn_url: &str,
    repo_id: &str,
) -> SyncEngine {
    let db = Database::new(db_path).unwrap();
    db.initialize().unwrap();
    db.hold_interrupted_svn_commits().unwrap();
    db.hold_interrupted_git_pushes().unwrap();
    let git = GitClient::new(bridge).unwrap();
    let mut engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(svn_url, "", ""),
        git,
        Arc::new(make_identity_mapper()),
    );
    engine.set_repo_id(repo_id.to_owned());
    engine
}

fn git_to_svn_mappings(db: &Database, repo_id: &str) -> i64 {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='git_to_svn'",
            [repo_id],
            |row| row.get(0),
        )
        .unwrap()
}

struct SvnCommitFaultGuard {
    scoped_key: String,
}

impl SvnCommitFaultGuard {
    fn set(key: &'static str, repo: &str) -> Self {
        let scoped_key = format!("{}__{}", key, repo);
        std::env::set_var(&scoped_key, "1");
        Self { scoped_key }
    }
}

impl Drop for SvnCommitFaultGuard {
    fn drop(&mut self) {
        std::env::remove_var(&self.scoped_key);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64c_lost_reply_holds_without_pretending_success() {
    let fixture = QualifiedPair::new_with_repo_id("64c-lost-reply").await;
    let repo_id = fixture.repo_id.as_str();
    let sha = fixture.developer_commit("feature.txt", "one\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fixture.svn_url);
    let mappings_before = git_to_svn_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", repo_id);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::SvnCommitHeld { reason, .. }) if reason == "lost_commit_reply"
        ),
        "{result:?}"
    );
    drop(_fault);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    assert_eq!(
        git_to_svn_mappings(fixture.engine.db(), repo_id),
        mappings_before
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op.state,
        reposync_core::db::svn_commit_operations::SvnCommitOperationState::ReconciliationRequired
    );
    assert_eq!(op.source_git_sha, sha);
    assert!(!op.resume_authorized);
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repository(repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required"
    );
    assert_eq!(
        fixture.engine.get_status().unwrap().state,
        SyncState::ReconciliationRequired
    );
    let status = fixture
        .engine
        .db()
        .get_svn_commit_operation(repo_id, &op.id)
        .unwrap()
        .unwrap();
    assert!(status.lifecycle_is_held());
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64C_LOST_REPLY",
            "operation_id":op.id,
            "svn_before":svn_before,
            "svn_after":svn_before + 1,
            "watermark_before":watermark_before,
            "mappings_before_after":mappings_before,
            "lifecycle":"reconciliation_required"
        })
    );
}

trait HeldHint {
    fn lifecycle_is_held(&self) -> bool;
}

impl HeldHint for reposync_core::db::svn_commit_operations::SvnCommitOperation {
    fn lifecycle_is_held(&self) -> bool {
        self.state
            == reposync_core::db::svn_commit_operations::SvnCommitOperationState::ReconciliationRequired
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64c_unique_match_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_repo_id("64c-unique-match").await;
    let repo_id = fixture.repo_id.as_str();
    let sha = fixture.developer_commit("feature.txt", "one\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    let svn_before = svn_youngest(&fixture.svn_url);
    let mappings_before = git_to_svn_mappings(fixture.engine.db(), repo_id);
    let engine = reopen_pair(&fixture);
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    let result = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        engine.db(),
        repo_id,
        &op.id,
        &svn,
        &serde_json::json!({"allowed_paths":Vec::<String>::new(),"blocked_patterns":Vec::<String>::new()})
            .to_string(),
    )
    .await
    .unwrap();
    assert!(result.finalized, "{result:?}");
    assert_eq!(
        result.operation.state,
        reposync_core::db::svn_commit_operations::SvnCommitOperationState::Completed
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before);
    assert_eq!(
        git_to_svn_mappings(engine.db(), repo_id),
        mappings_before + 1
    );
    assert_eq!(engine.db().get_repo_watermark(repo_id).unwrap().1, sha);
    let mapped: i64 = engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='git_to_svn' AND svn_rev=?2 AND git_sha=?3",
            rusqlite::params![repo_id, svn_before, sha],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mapped, 1);
    let again = engine.run_sync_cycle().await.unwrap();
    assert_eq!(again.git_to_svn_count, 0);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before);
    assert_eq!(
        git_to_svn_mappings(engine.db(), repo_id),
        mappings_before + 1
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64C_UNIQUE_MATCH",
            "operation_id":op.id,
            "svn_before_after":svn_before,
            "finalized":true,
            "second_cycle_writes":0
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64c_conflict_and_mismatch_stay_held() {
    let fixture = QualifiedPair::new_with_repo_id("64c-conflict-held").await;
    let repo_id = fixture.repo_id.as_str();
    fixture.developer_commit("feature.txt", "one\n", "First Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    let watermark = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let update = Command::new("svn")
        .args(["update", fixture.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success());
    svn_commit_file(
        &fixture.wc,
        "origin.txt",
        "interfering write\n",
        "Unrelated SVN advance",
    );
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    let result = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        fixture.engine.db(),
        repo_id,
        &op.id,
        &svn,
        &serde_json::json!({"allowed_paths":Vec::<String>::new(),"blocked_patterns":Vec::<String>::new()})
            .to_string(),
    )
    .await
    .unwrap();
    assert!(!result.finalized);
    assert!(!result.resume_authorized);
    assert!(matches!(
        result.inspect,
        reposync_core::svn_commit::SvnCommitInspect::Conflict { .. }
    ));
    let held = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        reposync_core::db::svn_commit_operations::SvnCommitOperationState::ReconciliationRequired
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark
    );
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::SvnCommitHeld { .. })),
        "{blocked:?}"
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64C_CONFLICT_HELD",
            "operation_id":op.id,
            "finalized":false,
            "resume_authorized":false,
            "watermark_unchanged":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64c_absent_unchanged_may_resume_one_write() {
    let fixture = QualifiedPair::new_with_repo_id("64c-resume-one").await;
    let repo_id = fixture.repo_id.as_str();
    let sha = fixture.developer_commit("feature.txt", "resume me\n", "Resume Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fixture.svn_url);
    let mappings_before = git_to_svn_mappings(fixture.engine.db(), repo_id);
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_CRASH_BEFORE", repo_id);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::SvnCommitHeld { reason, .. })
                if reason == "intent_recorded_write_not_issued"
        ),
        "{result:?}"
    );
    drop(_fault);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before);
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    let reconciled = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        fixture.engine.db(),
        repo_id,
        &op.id,
        &svn,
        &serde_json::json!({"allowed_paths":Vec::<String>::new(),"blocked_patterns":Vec::<String>::new()})
            .to_string(),
    )
    .await
    .unwrap();
    assert!(!reconciled.finalized);
    assert!(reconciled.resume_authorized);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before);
    let resumed = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(resumed.git_to_svn_count, 1);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    assert_eq!(
        git_to_svn_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap().1,
        sha
    );
    assert!(fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .is_none());
    let quiet = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(quiet.git_to_svn_count, 0);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64C_RESUME_ONE_WRITE",
            "operation_id":op.id,
            "svn_before":svn_before,
            "svn_after":svn_before + 1,
            "quiet_second_cycle":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64c_ordinary_success_is_truthful_and_terminal() {
    let fixture = QualifiedPair::new_with_repo_id("64c-ordinary").await;
    let repo_id = fixture.repo_id.as_str();
    let sha = fixture.developer_commit("feature.txt", "ok\n", "Ordinary Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fixture.svn_url);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.git_to_svn_count, 1);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    let latest = fixture
        .engine
        .db()
        .latest_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        latest.state,
        reposync_core::db::svn_commit_operations::SvnCommitOperationState::Completed
    );
    assert_eq!(latest.source_git_sha, sha);
    assert!(fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .is_none());
    let quiet = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(quiet.git_to_svn_count, 0);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64C_ORDINARY",
            "operation_id":latest.id,
            "lifecycle":"completed",
            "quiet_after_terminal":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc03_success_stores_observed_not_intended_svn_tree() {
    let fixture = QualifiedPair::new_with_repo_id("rsc03-observed-tree").await;
    let repo_id = fixture.repo_id.as_str();
    fixture.developer_commit("feature.txt", "observed tree\n", "RS-C03 observed tree");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let svn_before = svn_youngest(&fixture.svn_url);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.git_to_svn_count, 1);
    let svn_after = svn_youngest(&fixture.svn_url);
    assert_eq!(svn_after, svn_before + 1);
    let latest = fixture
        .engine
        .db()
        .latest_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        latest.state,
        reposync_core::db::svn_commit_operations::SvnCommitOperationState::Completed
    );
    let confirmed = latest
        .last_confirmed_svn_tree
        .clone()
        .expect("completed write must record observed SVN tree");
    assert!(!confirmed.is_empty());
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    // Team sync records trees as SVN stores them; the independent read uses
    // the same form.
    assert!(latest
        .intended_svn_tree
        .starts_with(reposync_core::svn_commit::STORED_TREE_PREFIX));
    let independently_observed = reposync_core::svn_commit::observed_svn_tree_like(
        &svn,
        svn_after,
        &latest.intended_svn_tree,
    )
    .await
    .unwrap();
    assert_eq!(
        confirmed, independently_observed,
        "checkpoint must store re-read SVN evidence, not substitute intended tree"
    );
    assert_eq!(confirmed, latest.intended_svn_tree);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC03_OBSERVED_TREE",
            "operation_id":latest.id,
            "svn_rev":svn_after,
            "confirmed_tree_matches_independent_export":true
        })
    );
}

// ---------------------------------------------------------------------------
// RS-C02 / #89: projected changeset before SVN WC mutation
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Rsc02WorkingCopyProbeState {
    working_copy: Option<PathBuf>,
    filtered: Vec<Option<std::process::Output>>,
}

/// Observe the real reused WC at the existing all-filtered event, while its
/// TempDir is still alive. This never changes engine behavior or WC contents.
#[derive(Clone, Default)]
struct Rsc02WorkingCopyProbe(Arc<std::sync::Mutex<Rsc02WorkingCopyProbeState>>);

#[derive(Default)]
struct Rsc02EventFields {
    message: String,
    working_copy: Option<PathBuf>,
}

impl tracing::field::Visit for Rsc02EventFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "wc_path" => self.working_copy = Some(PathBuf::from(format!("{value:?}"))),
            _ => {}
        }
    }
}

impl tracing::Subscriber for Rsc02WorkingCopyProbe {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Rsc02EventFields::default();
        event.record(&mut fields);
        let mut state = self.0.lock().unwrap();
        if fields
            .message
            .contains("checking out SVN HEAD into temp working copy")
        {
            state.working_copy = Some(
                fields
                    .working_copy
                    .expect("checkout event must identify WC"),
            );
        }
        if fields
            .message
            .contains("skipping entire commit: all files are outside the active projection")
        {
            let status = state.working_copy.as_ref().map(|wc| {
                assert!(
                    wc.join(".svn").is_dir(),
                    "observe the actual initialized WC"
                );
                Command::new("svn")
                    .args(["status", "--no-ignore", "--non-interactive", "--"])
                    .arg(format!("{}@", wc.display()))
                    .output()
                    .expect("inspect the owned WC before filtered receipt")
            });
            state.filtered.push(status);
        }
    }
}

impl Rsc02WorkingCopyProbe {
    fn assert_filtered_pristine(&self, initialized: bool) {
        let state = self.0.lock().unwrap();
        assert_eq!(
            state.filtered.len(),
            1,
            "must observe the all-filtered boundary"
        );
        if initialized {
            let status = state.filtered[0]
                .as_ref()
                .expect("reused WC must be observed");
            assert!(
                status.status.success(),
                "{}",
                String::from_utf8_lossy(&status.stderr)
            );
            assert!(
                status.stderr.is_empty(),
                "status warnings cannot prove a pristine WC"
            );
            assert!(
                status.stdout.is_empty(),
                "filtered WC has residue: {}",
                String::from_utf8_lossy(&status.stdout)
            );
        } else {
            assert!(state.working_copy.is_none());
            assert!(
                state.filtered[0].is_none(),
                "all-filtered first commit must not initialize WC"
            );
        }
    }
}

async fn assert_rsc02_revision(
    pair: &QualifiedPair,
    revision: i64,
    expected_tree: &BTreeMap<String, Vec<u8>>,
    expected_paths: &[(&str, &str)],
) {
    assert_eq!(
        &svn_tree(pair, revision).await,
        expected_tree,
        "full SVN tree at r{revision}"
    );
    let output = Command::new("svnlook")
        .args([
            "changed",
            "-r",
            &revision.to_string(),
            pair.svn_repo_root.strip_prefix("file://").unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut actual: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let (action, path) = line.split_at(4);
            (action.trim().to_string(), path.to_string())
        })
        .collect();
    let mut expected: Vec<_> = expected_paths
        .iter()
        .map(|(a, p)| (a.to_string(), p.to_string()))
        .collect();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected, "exact SVN changed paths at r{revision}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_filtered_then_allowed_cycle_leaves_no_blocked_residue() {
    use tracing::instrument::WithSubscriber;
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine
        .set_path_rules(Vec::new(), vec!["secret/".into()]);
    let svn_before = svn_youngest(&pair.svn_url);
    let before_tree = svn_tree(&pair, svn_before).await;
    // One cycle: allowed (initializes reused WC) → all-filtered → allowed.
    // The middle commit must not leave blocked residue for the successor.
    let primed = pair.developer_commit("public0.txt", "prime wc\n", "Prime reused SVN WC");
    let filtered = pair.developer_commit(
        "secret/leak.txt",
        "blocked residue must not publish\n",
        "All-filtered blocked path",
    );
    let allowed = pair.developer_commit(
        "public.txt",
        "allowed successor\n",
        "Allowed commit after filtered",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let probe = Rsc02WorkingCopyProbe::default();
    assert_eq!(
        pair.engine
            .run_sync_cycle()
            .with_subscriber(probe.clone())
            .await
            .unwrap()
            .git_to_svn_count,
        2
    );
    probe.assert_filtered_pristine(true);
    assert_eq!(svn_youngest(&pair.svn_url), svn_before + 2);
    let mut after_prime = before_tree.clone();
    after_prime.insert("public0.txt".into(), b"prime wc\n".to_vec());
    assert_rsc02_revision(&pair, svn_before + 1, &after_prime, &[("A", "public0.txt")]).await;
    let mut after_allowed = after_prime;
    after_allowed.insert("public.txt".into(), b"allowed successor\n".to_vec());
    assert_rsc02_revision(
        &pair,
        svn_before + 2,
        &after_allowed,
        &[("A", "public.txt")],
    )
    .await;
    let receipt_key = format!("handled_git_no_target_pair_{filtered}");
    let receipt: serde_json::Value =
        serde_json::from_str(&pair.engine.db().get_state(&receipt_key).unwrap().unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "filtered");
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(tree.get("public0.txt"), Some(&b"prime wc\n".to_vec()));
    assert_eq!(
        tree.get("public.txt"),
        Some(&b"allowed successor\n".to_vec())
    );
    assert!(!tree.contains_key("secret/leak.txt"));
    assert_eq!(tree.get("origin.txt"), before_tree.get("origin.txt"));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, allowed);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| p.path.as_str())
        .collect();
    assert_eq!(journal_paths, vec!["public.txt"]);
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap().1,
        allowed
    );
    let mut restarted = reopen_pair(&pair);
    restarted.set_path_rules(Vec::new(), vec!["secret/".into()]);
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let after_restart = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(after_restart, tree);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_FILTERED_THEN_ALLOWED",
            "primed":primed, "filtered":filtered, "allowed":allowed,
            "svn_rev_delta":2, "blocked_residue":false,
            "journal_paths":journal_paths, "restart_quiet":true,
            "actual_filtered_wc_status_pristine":true,
            "each_revision_full_tree_and_changed_paths_verified":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs89_rsc02_filtered_restart_allowed_preserves_receipt_and_tree() {
    use tracing::instrument::WithSubscriber;
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit("handled.txt", "baseline\n", "Establish outbound baseline");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let blocked = vec!["secret/".to_string()];
    pair.engine.set_path_rules(Vec::new(), blocked.clone());
    let before_rev = svn_youngest(&pair.svn_repo_root);
    let before_tree = svn_tree(&pair, before_rev).await;
    let before_watermark = pair.engine.db().get_repo_watermark("pair").unwrap();
    let before_mappings = git_to_svn_mappings(pair.engine.db(), "pair");
    let filtered =
        pair.developer_commit("secret/leak.txt", "excluded\n", "All-filtered first cycle");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let probe = Rsc02WorkingCopyProbe::default();
    assert_eq!(
        pair.engine
            .run_sync_cycle()
            .with_subscriber(probe.clone())
            .await
            .unwrap()
            .git_to_svn_count,
        0
    );
    probe.assert_filtered_pristine(false);
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev);
    assert_eq!(svn_tree(&pair, before_rev).await, before_tree);
    assert_eq!(
        git_to_svn_mappings(pair.engine.db(), "pair"),
        before_mappings
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark("pair").unwrap(),
        (before_watermark.0, filtered.clone())
    );
    let key = format!("handled_git_no_target_pair_{filtered}");
    let receipt = pair.engine.db().get_state(&key).unwrap().unwrap();
    let decoded: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(decoded["outcome"], "filtered");
    assert_eq!(decoded["git_sha"], filtered);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(decoded["projection"].as_str().unwrap()).unwrap(),
        serde_json::json!({"allowed_paths":[],"blocked_patterns":blocked})
    );
    let mut restarted = reopen_pair(&pair);
    restarted.set_path_rules(Vec::new(), blocked.clone());
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(
        restarted.db().get_state(&key).unwrap().as_deref(),
        Some(receipt.as_str())
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev);
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        filtered
    );
    let allowed = pair.developer_commit(
        "public.txt",
        "allowed after restart\n",
        "Allowed second cycle",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        restarted.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let mut expected = before_tree;
    expected.insert("public.txt".into(), b"allowed after restart\n".to_vec());
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev + 1);
    assert_rsc02_revision(&pair, before_rev + 1, &expected, &[("A", "public.txt")]).await;
    assert_eq!(
        restarted.db().get_repo_watermark("pair").unwrap().1,
        allowed
    );
    assert_eq!(
        git_to_svn_mappings(restarted.db(), "pair"),
        before_mappings + 1
    );
    assert_eq!(
        restarted.db().get_state(&key).unwrap().as_deref(),
        Some(receipt.as_str())
    );
    let mut repeated = reopen_pair(&pair);
    repeated.set_path_rules(Vec::new(), blocked);
    let checkpoint = repeated.db().get_repo_watermark("pair").unwrap();
    assert_eq!(repeated.run_sync_cycle().await.unwrap().git_to_svn_count, 0);
    assert_eq!(
        repeated.db().get_repo_watermark("pair").unwrap(),
        checkpoint
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev + 1);
    assert_eq!(svn_tree(&pair, before_rev + 1).await, expected);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({"case":"RS89_TWO_CYCLES_RESTART","filtered":filtered,"allowed":allowed,"no_wc_initialized_for_filtered":true,"filtered_receipt_unchanged":true,"svn_revision_delta":1,"full_tree_and_paths":true,"repeat_quiet":true})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs89_rsc02_mixed_lost_reply_reconciles_only_projected_paths() {
    use reposync_core::db::svn_commit_operations::SvnCommitOperationState;
    let mut pair = QualifiedPair::new_with_repo_id("rs89-mixed-lost-reply").await;
    pair.developer_commit_tree(
        &[
            ("team/base.txt", Some("base\n")),
            ("team/retained.exe", Some("blocked suffix baseline\n")),
            ("secret/keep.txt", Some("excluded baseline\n")),
            ("team-other/keep.txt", Some("sibling baseline\n")),
        ],
        "Seed excluded files and directories",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let allowed = vec!["team".to_string()];
    let blocked = vec!["*.exe".to_string()];
    pair.engine.set_path_rules(allowed.clone(), blocked.clone());
    let projection =
        serde_json::json!({"allowed_paths":allowed,"blocked_patterns":blocked}).to_string();
    let before_rev = svn_youngest(&pair.svn_repo_root);
    let mut expected = svn_tree(&pair, before_rev).await;
    let watermark = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
    let mappings = git_to_svn_mappings(pair.engine.db(), &pair.repo_id);
    let mixed = pair.developer_commit_tree(
        &[
            ("team/allowed.txt", Some("published exactly once\n")),
            ("team/retained.exe", Some("blocked replacement\n")),
            ("secret/keep.txt", None),
            ("team-other/keep.txt", Some("sibling replacement\n")),
        ],
        "Mixed projected commit with lost reply",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", &pair.repo_id);
    let result = pair.engine.run_sync_cycle().await;
    drop(fault);
    assert!(
        matches!(&result, Err(SyncError::SvnCommitHeld{reason,..}) if reason=="lost_commit_reply"),
        "{result:?}"
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev + 1);
    expected.insert(
        "team/allowed.txt".into(),
        b"published exactly once\n".to_vec(),
    );
    assert_rsc02_revision(
        &pair,
        before_rev + 1,
        &expected,
        &[("A", "team/allowed.txt")],
    )
    .await;
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        watermark
    );
    assert_eq!(
        git_to_svn_mappings(pair.engine.db(), &pair.repo_id),
        mappings
    );
    let op = pair
        .engine
        .db()
        .active_svn_commit_operation(&pair.repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(op.state, SvnCommitOperationState::ReconciliationRequired);
    assert_eq!(op.source_git_sha, mixed);
    assert_eq!(op.projection, projection);
    assert_eq!(
        op.intended_changed_paths
            .iter()
            .map(|p| (p.action.as_str(), p.path.as_str()))
            .collect::<Vec<_>>(),
        vec![("A", "team/allowed.txt")]
    );
    let mut restarted = reopen_pair(&pair);
    restarted.set_path_rules(allowed.clone(), blocked.clone());
    let svn = SvnClient::new(&pair.svn_url, "", "");
    let reconciled = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        restarted.db(),
        &pair.repo_id,
        &op.id,
        &svn,
        &projection,
    )
    .await
    .unwrap();
    assert!(reconciled.finalized, "{reconciled:?}");
    assert!(!reconciled.resume_authorized);
    assert_eq!(
        reconciled.operation.state,
        SvnCommitOperationState::Completed
    );
    assert_eq!(
        reconciled.operation.last_confirmed_svn_rev,
        Some(before_rev + 1)
    );
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        before_rev + 1,
        "reconciliation must not publish again"
    );
    assert_eq!(
        git_to_svn_mappings(restarted.db(), &pair.repo_id),
        mappings + 1
    );
    assert_eq!(
        restarted.db().get_repo_watermark(&pair.repo_id).unwrap().1,
        mixed
    );
    assert!(restarted
        .db()
        .active_svn_commit_operation(&pair.repo_id)
        .unwrap()
        .is_none());
    let again = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        restarted.db(),
        &pair.repo_id,
        &op.id,
        &svn,
        &projection,
    )
    .await
    .unwrap();
    assert!(again.finalized);
    assert_eq!(
        git_to_svn_mappings(restarted.db(), &pair.repo_id),
        mappings + 1
    );
    let checkpoint = restarted.db().get_repo_watermark(&pair.repo_id).unwrap();
    let mut repeated = reopen_pair(&pair);
    repeated.set_path_rules(allowed, blocked);
    assert_eq!(repeated.run_sync_cycle().await.unwrap().git_to_svn_count, 0);
    assert_eq!(
        repeated.db().get_repo_watermark(&pair.repo_id).unwrap(),
        checkpoint
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before_rev + 1);
    assert_eq!(svn_tree(&pair, before_rev + 1).await, expected);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({"case":"RS89_FILTERED_LOST_REPLY","operation_id":op.id,"mixed":mixed,"journal_paths":["team/allowed.txt"],"excluded_files_and_dirs_preserved":true,"svn_revision_delta":1,"mapping_added_once":true,"repeat_quiet":true})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_mixed_commit_preserves_excluded_and_rejects_sibling_prefix() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "secret/keep.txt",
        "keep original\n",
        "Seed excluded file into SVN",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine
        .set_path_rules(vec!["team".into()], vec!["*.exe".into()]);
    let mixed = pair.developer_commit_tree(
        &[
            ("secret/keep.txt", Some("mutated must not publish\n")),
            ("team/ok.txt", Some("in scope\n")),
            ("team-other/leak.txt", Some("sibling trap\n")),
            ("team/skip.exe", Some("blocked suffix inside allow\n")),
        ],
        "Mixed allowed, sibling, and blocked",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(
        tree.get("secret/keep.txt"),
        Some(&b"keep original\n".to_vec())
    );
    assert_eq!(tree.get("team/ok.txt"), Some(&b"in scope\n".to_vec()));
    assert!(!tree.contains_key("team-other/leak.txt"));
    assert!(!tree.contains_key("team/skip.exe"));
    assert_eq!(tree.get("origin.txt"), Some(&b"SVN origin\n".to_vec()));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, mixed);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| p.path.as_str())
        .collect();
    assert_eq!(journal_paths, vec!["team/ok.txt"]);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_MIXED_AND_SIBLING",
            "mixed":mixed, "journal_paths":journal_paths,
            "excluded_preserved":true, "sibling_rejected":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_out_of_scope_delete_leaves_svn_file() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["keep/".into()], Vec::new());
    let sha = pair.developer_commit_tree(
        &[
            ("origin.txt", None),
            ("keep/new.txt", Some("in scope add\n")),
        ],
        "Out-of-scope delete plus allowed add",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(tree.get("origin.txt"), Some(&b"SVN origin\n".to_vec()));
    assert_eq!(tree.get("keep/new.txt"), Some(&b"in scope add\n".to_vec()));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, sha);
    assert!(journal
        .intended_changed_paths
        .iter()
        .all(|p| p.path != "origin.txt"));
    assert!(journal
        .intended_changed_paths
        .iter()
        .any(|p| p.path == "keep/new.txt" && p.action != "D"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_OUT_OF_SCOPE_DELETE",
            "sha":sha, "origin_preserved":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_allowed_old_to_blocked_new_projects_delete_only() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "team/seed.txt",
        "seed payload\n",
        "Seed allowed path in SVN",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let svn_before = svn_youngest(&pair.svn_url);
    let sha = pair.developer_git_mv(
        "team/seed.txt",
        "team-other/new.txt",
        "Allowed-old to sibling-blocked-new rename",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    assert_eq!(svn_youngest(&pair.svn_url), svn_before + 1);
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert!(!tree.contains_key("team/seed.txt"));
    assert!(!tree.contains_key("team-other/new.txt"));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, sha);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| (p.path.as_str(), p.action.as_str()))
        .collect();
    assert_eq!(journal_paths, vec![("team/seed.txt", "D")]);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_ALLOWED_TO_BLOCKED",
            "sha":sha,
            "journal_paths":journal_paths,
            "blocked_new_absent":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_allowed_to_blocked_does_not_read_out_of_scope_blob() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "team/seed.txt",
        "seed payload\n",
        "Seed allowed path in SVN",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let sha = pair.developer_git_mv(
        "team/seed.txt",
        "team-other/new.txt",
        "Allowed-old to sibling-blocked-new rename",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    pair.engine.set_git_blob_read_recording(true);
    pair.engine
        .set_git_content_read_test_fault(&sha, &pair.bridge, "team-other/new.txt");
    let result = pair.engine.run_sync_cycle().await;
    pair.engine.clear_git_content_read_test_fault();
    let reads = pair.engine.git_blob_reads_recorded();
    assert_eq!(
        result.unwrap().git_to_svn_count,
        1,
        "must not read out-of-scope rename destination blob"
    );
    assert!(
        !reads.iter().any(|path| path == "team-other/new.txt"),
        "out-of-scope blob read paths: {reads:?}"
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert!(!tree.contains_key("team/seed.txt"));
    assert!(!tree.contains_key("team-other/new.txt"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_NO_OUT_OF_SCOPE_READ",
            "sha":sha,
            "git_blob_reads":reads,
            "out_of_scope_blob_unread":!reads.iter().any(|p| p == "team-other/new.txt")
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_blocked_old_to_allowed_new_projects_add_only() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "team-other/keep.txt",
        "out-of-scope original\n",
        "Seed excluded path in SVN",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let before_tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    let sha = pair.developer_git_mv(
        "team-other/keep.txt",
        "team/new.txt",
        "Blocked-old to allowed-new rename",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(
        tree.get("team-other/keep.txt"),
        before_tree.get("team-other/keep.txt")
    );
    assert_eq!(
        tree.get("team/new.txt"),
        Some(&b"out-of-scope original\n".to_vec())
    );
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, sha);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| (p.path.as_str(), p.action.as_str()))
        .collect();
    assert_eq!(journal_paths, vec![("team/new.txt", "A")]);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_BLOCKED_TO_ALLOWED",
            "sha":sha,
            "journal_paths":journal_paths,
            "blocked_old_preserved":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_both_endpoints_allowed_moves_in_svn() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit("team/a.txt", "rename me\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let sha = pair.developer_git_mv("team/a.txt", "team/b.txt", "Both endpoints allowed rename");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert!(!tree.contains_key("team/a.txt"));
    assert_eq!(tree.get("team/b.txt"), Some(&b"rename me\n".to_vec()));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, sha);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| (p.path.as_str(), p.action.as_str()))
        .collect();
    assert_eq!(
        journal_paths,
        vec![("team/a.txt", "D"), ("team/b.txt", "A")]
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_BOTH_ALLOWED",
            "sha":sha,
            "journal_paths":journal_paths
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_no_path_rules_removes_source() {
    let pair = QualifiedPair::new().await;
    pair.developer_commit("old.txt", "rename me\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let sha = pair.developer_git_mv("old.txt", "new.txt", "Default-policy rename");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert!(!tree.contains_key("old.txt"));
    assert_eq!(tree.get("new.txt"), Some(&b"rename me\n".to_vec()));
    let journal = pair
        .engine
        .db()
        .latest_svn_commit_operation("pair")
        .unwrap()
        .unwrap();
    assert_eq!(journal.source_git_sha, sha);
    let journal_paths: Vec<_> = journal
        .intended_changed_paths
        .iter()
        .map(|p| (p.path.as_str(), p.action.as_str()))
        .collect();
    assert_eq!(journal_paths, vec![("new.txt", "A"), ("old.txt", "D")]);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_NO_PATH_RULES",
            "sha":sha,
            "journal_paths":journal_paths,
            "old_path_removed":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_rename_both_endpoints_blocked_leaves_pristine_wc() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "team-other/a.txt",
        "stay put\n",
        "Seed out-of-scope rename source",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine
        .set_path_rules(vec!["team".into()], vec!["secret/".into()]);
    let svn_before = svn_youngest(&pair.svn_url);
    let before_tree = svn_tree(&pair, svn_before).await;
    let filtered = pair.developer_git_mv(
        "team-other/a.txt",
        "secret/b.txt",
        "Both endpoints blocked rename",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(svn_youngest(&pair.svn_url), svn_before);
    let after_tree = svn_tree(&pair, svn_youngest(&pair.svn_url)).await;
    assert_eq!(after_tree, before_tree);
    let receipt_key = format!("handled_git_no_target_pair_{filtered}");
    let receipt: serde_json::Value =
        serde_json::from_str(&pair.engine.db().get_state(&receipt_key).unwrap().unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "filtered");
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_BOTH_BLOCKED",
            "filtered":filtered,
            "svn_unchanged":true,
            "pristine_wc":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_git_rename_svn_edit_source_path_conflict() {
    let pair = QualifiedPair::new().await;
    pair.developer_commit("old.txt", "shared seed\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(
        update.success(),
        "svn update before conflicting edit failed"
    );
    svn_commit_file(
        &pair.wc,
        "old.txt",
        "SVN edited old path\n",
        "SVN edits rename source",
    );
    let sha = pair.developer_git_mv("old.txt", "new.txt", "Git renames old path");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    let svn_tree_before = svn_tree(&pair, before.svn_rev).await;
    assert!(
        svn_tree_before.contains_key("old.txt"),
        "SVN fixture must contain old.txt before conflicting cycle"
    );
    assert!(
        !svn_tree_before.contains_key("new.txt"),
        "SVN fixture must not contain new.txt before conflicting cycle"
    );
    let sync_result = pair.engine.run_sync_cycle().await;
    assert!(
        sync_result.is_err(),
        "expected sync cycle to fail once rename/source-path conflict is detected, got {sync_result:?}"
    );
    assert_eq!(
        pair.engine
            .db()
            .get_repository(&pair.repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "error",
        "failed conflict cycle should leave per-repo sync_status=error"
    );
    assert_eq!(pair.engine.get_status().unwrap().state, SyncState::Error);
    let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
    let source_conflict = conflicts
        .iter()
        .find(|c| c.file_path == "old.txt")
        .unwrap_or_else(|| {
            panic!(
                "expected persisted conflict row for rename source path old.txt, got {:?}",
                conflicts
                    .iter()
                    .map(|c| (&c.file_path, c.conflict_type.as_str()))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        source_conflict.conflict_type, "edit_delete",
        "rename source conflict should persist as edit_delete"
    );
    assert_eq!(source_conflict.status, "detected");
    assert_eq!(
        conflicts
            .iter()
            .filter(|c| c.file_path == "old.txt")
            .count(),
        1,
        "retry-stable conflict row for rename source old.txt"
    );
    let after = pair.snapshot().await;
    assert_eq!(
        after.watermark, before.watermark,
        "conflict cycle must not advance repo watermark"
    );
    assert_eq!(
        after.mapping_count, before.mapping_count,
        "conflict cycle must not create sync mappings"
    );
    assert_eq!(
        after.repo_sync_count, before.repo_sync_count,
        "conflict cycle must not increment repo sync count"
    );
    assert_eq!(
        after.svn_rev, before.svn_rev,
        "conflict cycle must not publish SVN changes"
    );
    let svn_tree_after = svn_tree(&pair, after.svn_rev).await;
    assert_eq!(
        svn_tree_after.get("old.txt").map(|bytes| bytes.as_slice()),
        Some(b"SVN edited old path\n" as &[u8]),
        "SVN rename source edit must survive a failed conflict cycle"
    );
    assert!(
        !svn_tree_after.contains_key("new.txt"),
        "Git rename destination must not be half-applied to SVN"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RENAME_SOURCE_PATH_CONFLICT",
            "sha":sha,
            "conflicts_detected":conflicts.len(),
            "conflict_paths":conflicts.iter().map(|c| c.file_path.clone()).collect::<Vec<_>>(),
            "conflict_types":conflicts.iter().map(|c| c.conflict_type.clone()).collect::<Vec<_>>(),
            "sync_apply_failed":true,
            "watermark_unchanged":before.watermark == after.watermark,
            "svn_tree_unchanged":svn_tree_before == svn_tree_after
        })
    );
}

async fn assert_git_rename_svn_divergence_stops_before_apply(
    pair: &QualifiedPair,
    conflict_path: &str,
    before: &PairSnapshot,
) {
    let sync_result = pair.engine.run_sync_cycle().await;
    assert!(
        sync_result.is_err(),
        "expected sync cycle to stop before apply, got {sync_result:?}"
    );
    let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
    let row = conflicts
        .iter()
        .find(|c| c.file_path == conflict_path)
        .unwrap_or_else(|| {
            panic!(
                "expected persisted conflict for {conflict_path}, got {:?}",
                conflicts
                    .iter()
                    .map(|c| (&c.file_path, c.conflict_type.as_str()))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(row.status, "detected");
    assert_eq!(
        conflicts
            .iter()
            .filter(|c| c.file_path == conflict_path)
            .count(),
        1,
        "retry-stable conflict row for {conflict_path}"
    );
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev, "SVN must not be published");
    assert_eq!(
        after.remote_sha, before.remote_sha,
        "Git must not be pushed"
    );
    assert_eq!(after.watermark, before.watermark);
    let retry = pair.engine.run_sync_cycle().await;
    assert!(
        retry.is_err(),
        "second cycle must remain stable (no apply retry loop), got {retry:?}"
    );
    let after_retry = pair.snapshot().await;
    assert_eq!(after_retry.svn_rev, before.svn_rev);
    assert_eq!(after_retry.remote_sha, before.remote_sha);
    let conflicts_retry = pair.engine.db().list_conflicts(None, 10).unwrap();
    assert_eq!(
        conflicts_retry
            .iter()
            .filter(|c| c.file_path == conflict_path)
            .count(),
        1,
        "idempotent conflict persistence across rename retries"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_svn_delete_git_rename_in_scope_conflict_stops_before_apply() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit("team/old.txt", "seed\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    svn_delete_file(&pair.wc, "team/old.txt", "SVN deletes rename source");
    let _sha = pair.developer_git_mv("team/old.txt", "team/new.txt", "Git renames in scope");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    assert_git_rename_svn_divergence_stops_before_apply(&pair, "team/old.txt", &before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_svn_rename_git_rename_conflict_stops_before_apply() {
    let mut pair = QualifiedPair::new().await;
    pair.developer_commit("team/old.txt", "seed\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["team".into()], Vec::new());
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    svn_rename_file(
        &pair.wc,
        "team/old.txt",
        "team/svn-other.txt",
        "SVN renames to different destination",
    );
    let _sha = pair.developer_git_mv("team/old.txt", "team/new.txt", "Git renames elsewhere");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    assert_git_rename_svn_divergence_stops_before_apply(&pair, "team/old.txt", &before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_empty_rules_svn_delete_git_rename_conflict_stops_before_apply() {
    let pair = QualifiedPair::new().await;
    pair.developer_commit("old.txt", "seed\n", "Seed rename source");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    svn_delete_file(&pair.wc, "old.txt", "SVN deletes rename source");
    let _sha = pair.developer_git_mv("old.txt", "new.txt", "Git renames with empty rules");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    assert_git_rename_svn_divergence_stops_before_apply(&pair, "old.txt", &before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_content_conflict_stops_before_apply() {
    let pair = QualifiedPair::new().await;
    pair.developer_commit("shared.txt", "base line\n", "Seed shared file");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    svn_commit_file(
        &pair.wc,
        "shared.txt",
        "SVN edited shared\n",
        "SVN edits shared path",
    );
    pair.developer_commit("shared.txt", "Git edited shared\n", "Git edits shared path");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let before = pair.snapshot().await;
    let sync_result = pair.engine.run_sync_cycle().await;
    assert!(
        sync_result.is_err(),
        "expected content conflict to stop before apply, got {sync_result:?}"
    );
    let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
    assert_eq!(
        conflicts
            .iter()
            .filter(|c| c.file_path == "shared.txt")
            .count(),
        1,
        "retry-stable conflict row for shared.txt, got {:?}",
        conflicts
            .iter()
            .map(|c| (&c.file_path, c.conflict_type.as_str()))
            .collect::<Vec<_>>()
    );
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.remote_sha, before.remote_sha);
    assert_eq!(after.watermark, before.watermark);
    let retry = pair.engine.run_sync_cycle().await;
    assert!(
        retry.is_err(),
        "second cycle must remain blocked, got {retry:?}"
    );
    let conflicts_retry = pair.engine.db().list_conflicts(None, 10).unwrap();
    assert_eq!(
        conflicts_retry
            .iter()
            .filter(|c| c.file_path == "shared.txt")
            .count(),
        1,
        "idempotent conflict persistence across retries"
    );
    let after_retry = pair.snapshot().await;
    assert_eq!(
        after_retry.svn_rev, before.svn_rev,
        "retry must not publish SVN"
    );
    assert_eq!(
        after_retry.remote_sha, before.remote_sha,
        "retry must not publish Git remote"
    );
    let svn_tree_retry = svn_tree(&pair, after_retry.svn_rev).await;
    let svn_tree_before = svn_tree(&pair, before.svn_rev).await;
    assert_eq!(
        svn_tree_retry.get("shared.txt").map(|b| b.as_slice()),
        svn_tree_before.get("shared.txt").map(|b| b.as_slice()),
        "SVN shared.txt must stay at pre-conflict bytes after retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_persisted_conflict_gate_survives_git_force_push_back() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    pair.developer_commit("shared.txt", "base line\n", "Seed shared file");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    svn_commit_file(
        &pair.wc,
        "shared.txt",
        "SVN edited shared\n",
        "SVN edits shared path",
    );
    let pre_divergence_remote = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let svn_after_edit = pair.snapshot().await;
    pair.developer_commit("shared.txt", "Git edited shared\n", "Git edits shared path");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_ne!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        pre_divergence_remote,
        "divergent Git commit must advance the remote"
    );
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("first conflict cycle must finish within bounded time");
    assert!(
        matches!(first, Err(SyncError::UnresolvableConflict { .. })),
        "expected content conflict before apply, got {first:?}"
    );
    let after_conflict = pair.snapshot().await;
    assert_eq!(after_conflict.svn_rev, svn_after_edit.svn_rev);
    git_cli(
        &pair.developer,
        &["reset", "--hard", &pre_divergence_remote],
    );
    git_cli(&pair.developer, &["push", "--force", "origin", "main"]);
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        pre_divergence_remote,
        "Git remote must be restored to pre-divergence tip"
    );
    let gated = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("persisted-conflict gate cycle must finish within bounded time");
    match gated {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("persisted conflict row(s) block apply"),
                "expected persisted-row gate refusal, got detail={detail:?}"
            );
        }
        other => panic!(
            "persisted conflict row must block apply when live detection is empty, got {other:?}"
        ),
    }
    let after_gate = pair.snapshot().await;
    assert_eq!(after_gate.svn_rev, svn_after_edit.svn_rev);
    assert_eq!(after_gate.remote_sha, pre_divergence_remote);
    assert_eq!(after_gate.watermark, svn_after_edit.watermark);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_PERSISTED_GATE_FORCE_PUSH_BACK",
            "remote_restored_sha":pre_divergence_remote,
            "svn_unchanged":after_gate.svn_rev == svn_after_edit.svn_rev,
            "remote_unchanged":after_gate.remote_sha == pre_divergence_remote,
            "persisted_gate_detail":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_resume_authorized_push_blocked_by_persisted_conflict() {
    if !svn_available() {
        return;
    }
    let fixture = QualifiedPair::new_with_repo_id("rsc02-resume-conflict-gate").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "resume blocked by conflict row\n",
        "RS-C02 resume gate",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_CRASH_BEFORE", repo_id);
    let crashed = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        fixture.engine.run_sync_cycle(),
    )
    .await
    .expect("held push cycle must finish within bounded time");
    assert!(
        matches!(
            &crashed,
            Err(SyncError::GitPushHeld { reason, .. })
                if reason == "intent_recorded_push_not_issued"
        ),
        "{crashed:?}"
    );
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(attempt.resume_authorized, "{attempt:?}");
    let mut conflict = reposync_core::models::Conflict::new("shared.txt".into());
    conflict.repo_id = Some(repo_id.to_string());
    fixture.engine.db().insert_conflict(&conflict).unwrap();
    let blocked = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        fixture.engine.run_sync_cycle(),
    )
    .await
    .expect("resume with persisted conflict must finish within bounded time");
    assert!(
        matches!(blocked, Err(SyncError::UnresolvableConflict { .. })),
        "resume_authorized push must consult persisted conflicts, got {blocked:?}"
    );
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_before,
        "persisted conflict must block the authorized SVN→Git push"
    );
    assert!(
        fixture
            .engine
            .db()
            .active_git_push_operation(repo_id)
            .unwrap()
            .is_some(),
        "push operation {:?} must remain held",
        op.id
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_RESUME_BLOCKED_BY_PERSISTED_CONFLICT",
            "operation_id":op.id,
            "remote_unchanged":true,
            "resume_authorized":true
        })
    );
}

// ---------------------------------------------------------------------------
// RS-C14 / #64: branch-relative path identity for lost-reply reconciliation
// ---------------------------------------------------------------------------

async fn finalize_lost_reply_without_second_commit(
    fixture: &QualifiedPair,
    repo_id: &str,
    filename: &str,
    content: &str,
    case: &str,
) {
    let _sha = fixture.developer_commit(filename, content, "Git change for path identity");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op.target_svn_root_url, fixture.svn_repo_root,
        "journal must persist repository root URL"
    );
    assert!(!op.target_svn_root_url.is_empty());
    let svn_before = svn_youngest(&fixture.svn_repo_root);
    let mappings_before = git_to_svn_mappings(fixture.engine.db(), repo_id);
    let engine = reopen_pair(fixture);
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    let result = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        engine.db(),
        repo_id,
        &op.id,
        &svn,
        &serde_json::json!({"allowed_paths":Vec::<String>::new(),"blocked_patterns":Vec::<String>::new()})
            .to_string(),
    )
    .await
    .unwrap();
    assert!(result.finalized, "{result:?}");
    assert_eq!(svn_youngest(&fixture.svn_repo_root), svn_before);
    assert_eq!(
        git_to_svn_mappings(engine.db(), repo_id),
        mappings_before + 1
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case": case,
            "operation_id": op.id,
            "target_svn_branch_path": op.target_svn_branch_path,
            "svn_before_after": svn_before,
            "finalized": true,
            "second_commit": false
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc14_repo_root_lost_reply_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_repo_id("64c-rsc14-root").await;
    finalize_lost_reply_without_second_commit(
        &fixture,
        "64c-rsc14-root",
        "feature.txt",
        "repo root path\n",
        "64C_RSC14_REPO_ROOT",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc14_trunk_lost_reply_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_svn_branch("64c-rsc14-trunk", "trunk").await;
    finalize_lost_reply_without_second_commit(
        &fixture,
        "64c-rsc14-trunk",
        "feature.txt",
        "trunk path\n",
        "64C_RSC14_TRUNK",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc14_branch_lost_reply_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_svn_branch("64c-rsc14-branch", "branches/feature").await;
    finalize_lost_reply_without_second_commit(
        &fixture,
        "64c-rsc14-branch",
        "feature.txt",
        "branch path\n",
        "64C_RSC14_BRANCH",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc14_nested_project_lost_reply_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_svn_branch("64c-rsc14-nested", "projects/app").await;
    finalize_lost_reply_without_second_commit(
        &fixture,
        "64c-rsc14-nested",
        "src/main.txt",
        "nested project path\n",
        "64C_RSC14_NESTED",
    )
    .await;
}

// ---------------------------------------------------------------------------
// RS-C04 / #64: SVN→Git durable push intent before publication
// ---------------------------------------------------------------------------

fn svn_to_git_mappings(db: &Database, repo_id: &str) -> i64 {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='svn_to_git'",
            [repo_id],
            |row| row.get(0),
        )
        .unwrap()
}

struct GitPushFaultGuard {
    scoped_key: String,
}

impl GitPushFaultGuard {
    fn set(key: &'static str, repo: &str) -> Self {
        let scoped_key = format!("{}__{}", key, repo);
        std::env::set_var(&scoped_key, "1");
        Self { scoped_key }
    }
}

impl Drop for GitPushFaultGuard {
    fn drop(&mut self) {
        std::env::remove_var(&self.scoped_key);
    }
}

impl HeldHint for reposync_core::db::git_push_operations::GitPushOperation {
    fn lifecycle_is_held(&self) -> bool {
        self.state
            == reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_success_stores_observed_not_intended_git_tree() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-observed-tree").await;
    let repo_id = fixture.repo_id.as_str();
    let svn_before = svn_youngest(&fixture.svn_url);
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "observed git tree\n",
        "RS-C04 observed git tree",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before + 1);
    let remote_after = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_before, remote_after);
    let latest = fixture
        .engine
        .db()
        .latest_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        latest.state,
        reposync_core::db::git_push_operations::GitPushOperationState::Completed
    );
    let confirmed_tree = latest
        .last_confirmed_git_tree
        .clone()
        .expect("completed push must record observed Git tree");
    let confirmed_sha = latest
        .last_confirmed_git_sha
        .clone()
        .expect("completed push must record observed Git SHA");
    assert_eq!(confirmed_sha, remote_after);
    let git = GitClient::new(&fixture.bridge).unwrap();
    let independently_observed =
        reposync_core::git_push::observed_git_tree(&git, &confirmed_sha).unwrap();
    assert_eq!(
        confirmed_tree, independently_observed,
        "checkpoint must store re-read Git tree evidence, not substitute intended tree"
    );
    assert_eq!(confirmed_tree, latest.intended_local_git_tree);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_OBSERVED_TREE",
            "operation_id":latest.id,
            "git_sha":confirmed_sha,
            "confirmed_tree_matches_independent_read":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_lost_reply_holds_without_pretending_success() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-lost-reply").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "lost reply\n",
        "RS-C04 lost reply",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::GitPushHeld { reason, .. }) if reason == "lost_push_reply"
        ),
        "{result:?}"
    );
    drop(_fault);
    let remote_after = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_before, remote_after, "remote push must have landed");
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        op.state,
        reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    assert!(!op.resume_authorized);
    assert_eq!(
        fixture
            .engine
            .db()
            .get_repository(repo_id)
            .unwrap()
            .unwrap()
            .sync_status,
        "reconciliation_required"
    );
    assert_eq!(
        fixture.engine.get_status().unwrap().state,
        SyncState::ReconciliationRequired
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_LOST_REPLY",
            "operation_id":op.id,
            "remote_before":remote_before,
            "remote_after":remote_after,
            "watermark_before":watermark_before,
            "mappings_before_after":mappings_before,
            "lifecycle":"reconciliation_required"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_observed_tree_mismatch_stays_held() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-tree-mismatch").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "tree mismatch\n",
        "RS-C04 tree mismatch",
    );
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_OBSERVED_TREE_MISMATCH", repo_id);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &result,
            Err(SyncError::GitPushHeld { reason, .. }) if reason == "observed_tree_mismatch"
        ),
        "{result:?}"
    );
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert!(op.lifecycle_is_held());
    assert_eq!(svn_to_git_mappings(fixture.engine.db(), repo_id), 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_TREE_MISMATCH",
            "operation_id":op.id,
            "lifecycle":"reconciliation_required"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_held_cycle_does_not_blind_repush() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-no-blind-repush").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "no blind repush\n",
        "RS-C04 no blind repush",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let remote_after_first = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_before, remote_after_first);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "held push must block another cycle instead of blind re-push: {blocked:?}"
    );
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_after_first
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_NO_BLIND_REPUSH",
            "remote_before":remote_before,
            "remote_after_first":remote_after_first,
            "second_cycle_blocked":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_unique_match_reconcile_finalizes_without_second_push() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-unique-reconcile").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "reconcile me\n",
        "RS-C04 unique reconcile",
    );
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let remote_after_push = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    let git = GitClient::new(&fixture.bridge).unwrap();
    let result = reposync_core::git_push::apply_git_push_reconciliation(
        fixture.engine.db(),
        repo_id,
        &op.id,
        &git,
    )
    .unwrap();
    assert!(result.finalized, "{result:?}");
    assert_eq!(
        result.operation.state,
        reposync_core::db::git_push_operations::GitPushOperationState::Completed
    );
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_after_push
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    assert_ne!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        !matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "completed reconcile must unblock the worker: {blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_UNIQUE_MATCH",
            "operation_id":op.id,
            "remote_after_push":remote_after_push,
            "finalized":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_mismatch_reconcile_stays_held_without_mutation() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-mismatch-reconcile").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "mismatch reconcile\n",
        "RS-C04 mismatch reconcile",
    );
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    let watermark = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let mappings = svn_to_git_mappings(fixture.engine.db(), repo_id);
    git_cli(&fixture.bridge, &["fetch", "origin"]);
    std::fs::write(fixture.bridge.join("interference.txt"), "other\n").unwrap();
    git_cli(&fixture.bridge, &["add", "interference.txt"]);
    git_cli(
        &fixture.bridge,
        &["commit", "-m", "Interfering Git advance"],
    );
    git_cli(&fixture.bridge, &["push", "origin", "main"]);
    let git = GitClient::new(&fixture.bridge).unwrap();
    let result = reposync_core::git_push::apply_git_push_reconciliation(
        fixture.engine.db(),
        repo_id,
        &op.id,
        &git,
    )
    .unwrap();
    assert!(!result.finalized);
    assert!(!result.resume_authorized);
    assert!(matches!(
        result.inspect,
        reposync_core::git_push::GitPushInspect::Conflict { .. }
    ));
    let held = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark
    );
    assert_eq!(svn_to_git_mappings(fixture.engine.db(), repo_id), mappings);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "{blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_MISMATCH_HELD",
            "operation_id":op.id,
            "finalized":false,
            "watermark_unchanged":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc04_restart_held_until_reconcile() {
    let fixture = QualifiedPair::new_with_repo_id("rsc04-restart-held").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "restart held\n",
        "RS-C04 restart held",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let remote_after_push = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_before, remote_after_push);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    fixture.engine.db().hold_interrupted_git_pushes().unwrap();
    let held = fixture
        .engine
        .db()
        .get_git_push_operation(repo_id, &op.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before
    );
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "{blocked:?}"
    );
    let git = GitClient::new(&fixture.bridge).unwrap();
    let reconciled = reposync_core::git_push::apply_git_push_reconciliation(
        fixture.engine.db(),
        repo_id,
        &op.id,
        &git,
    )
    .unwrap();
    assert!(reconciled.finalized);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_after_push
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RSC04_RESTART_RECONCILE",
            "operation_id":op.id,
            "held_until_reconcile":true,
            "finalized":true
        })
    );
}

async fn auto_reconcile_fixture(
    fixture: &QualifiedPair,
) -> reposync_core::auto_reconcile::AutoReconcileResult {
    let repo = fixture
        .engine
        .db()
        .get_repository(&fixture.repo_id)
        .unwrap()
        .unwrap();
    let svn = SvnClient::new(&fixture.svn_url, "", "");
    reposync_core::auto_reconcile::reconcile_held_external_writes(
        fixture.engine.db(),
        &repo,
        &svn,
        Some(fixture.bridge.as_path()),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64d_git_push_lost_reply_auto_finalizes_without_second_push() {
    let fixture = QualifiedPair::new_with_repo_id("64d-auto-git-push").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "auto reconcile me\n",
        "RS-64D auto git push",
    );
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let remote_after_push = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(attempt.finalized, "{attempt:?}");
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_after_push
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    assert_ne!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        !matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "auto-reconcile finalize must unblock: {blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64D_AUTO_GIT_PUSH",
            "operation_id":op.id,
            "remote_after_push":remote_after_push,
            "finalized":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64d_svn_commit_lost_reply_auto_finalizes_without_second_commit() {
    let fixture = QualifiedPair::new_with_repo_id("64d-auto-svn-commit").await;
    let repo_id = fixture.repo_id.as_str();
    let sha = fixture.developer_commit("feature.txt", "one\n", "Auto reconcile Git change");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let _fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    let svn_before = svn_youngest(&fixture.svn_url);
    let mappings_before = git_to_svn_mappings(fixture.engine.db(), repo_id);
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::GitToSvnCommit)
        .expect("git-to-svn auto-reconcile attempt");
    assert!(attempt.finalized, "{attempt:?}");
    assert_eq!(svn_youngest(&fixture.svn_url), svn_before);
    assert_eq!(
        git_to_svn_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap().1,
        sha
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64D_AUTO_SVN_COMMIT",
            "operation_id":op.id,
            "svn_before_after":svn_before,
            "finalized":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64d_mismatch_auto_reconcile_stays_held_without_mutation() {
    let fixture = QualifiedPair::new_with_repo_id("64d-auto-mismatch").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "mismatch auto\n",
        "RS-64D mismatch auto",
    );
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let watermark = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let mappings = svn_to_git_mappings(fixture.engine.db(), repo_id);
    git_cli(&fixture.bridge, &["fetch", "origin"]);
    std::fs::write(fixture.bridge.join("interference.txt"), "other\n").unwrap();
    git_cli(&fixture.bridge, &["add", "interference.txt"]);
    git_cli(
        &fixture.bridge,
        &["commit", "-m", "Interfering Git advance"],
    );
    git_cli(&fixture.bridge, &["push", "origin", "main"]);
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(!attempt.finalized);
    assert!(!attempt.resume_authorized);
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark
    );
    assert_eq!(svn_to_git_mappings(fixture.engine.db(), repo_id), mappings);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "{blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64D_MISMATCH_HELD",
            "finalized":false,
            "watermark_unchanged":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64d_restart_still_auto_reconciles() {
    let fixture = QualifiedPair::new_with_repo_id("64d-auto-restart").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "restart auto\n",
        "RS-64D restart auto",
    );
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    fixture.engine.db().hold_interrupted_git_pushes().unwrap();
    let held = fixture
        .engine
        .db()
        .get_git_push_operation(repo_id, &op.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "{blocked:?}"
    );
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(attempt.finalized, "{attempt:?}");
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64D_RESTART_AUTO",
            "operation_id":op.id,
            "held_until_auto_reconcile":true,
            "finalized":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64d_concurrent_cycle_blocked_while_held_without_resume() {
    let fixture = QualifiedPair::new_with_repo_id("64d-auto-blocked").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "blocked auto\n",
        "RS-64D blocked auto",
    );
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_LOST_REPLY", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let held = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert!(
        held.state
            == reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    assert!(!held.resume_authorized);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "{blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64D_CYCLE_BLOCKED",
            "operation_id":held.id,
            "resume_authorized":false,
            "second_cycle_blocked":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64e_absent_unchanged_svn_to_git_resumes_one_recorded_push() {
    let fixture = QualifiedPair::new_with_repo_id("64e-resume-git-push").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "resume recorded push\n",
        "RS-64E resume recorded git push",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_CRASH_BEFORE", repo_id);
    let crashed = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(
            &crashed,
            Err(SyncError::GitPushHeld { reason, .. })
                if reason == "intent_recorded_push_not_issued"
        ),
        "{crashed:?}"
    );
    drop(_fault);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_before,
        "crash-before-push must not have published"
    );
    let intended = git_output(&fixture.bridge, &["rev-parse", "HEAD"]);
    assert_ne!(intended, remote_before);
    let op = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(op.intended_local_git_sha, intended);
    assert!(!op.resume_authorized);
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(!attempt.finalized, "{attempt:?}");
    assert!(attempt.resume_authorized, "{attempt:?}");
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_before,
        "observe-first authorize must not issue the push"
    );
    let resumed = fixture.engine.run_sync_cycle().await;
    assert!(
        resumed.is_ok(),
        "authorized resume must issue the recorded push instead of unpublished_local_history: {resumed:?}"
    );
    let resumed = resumed.unwrap();
    assert_eq!(resumed.svn_to_git_count, 1);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        intended,
        "the one recorded intended commit must be the published tip"
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before + 1
    );
    assert_ne!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    assert!(fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .is_none());
    assert!(
        reposync_core::history_inspect::load_history_block(
            fixture.engine.db(),
            &reposync_core::history_inspect::history_block_key(Some(repo_id)),
        )
        .unwrap()
        .is_none(),
        "resume must not persist a history block"
    );
    let quiet = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(quiet.svn_to_git_count, 0);
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        intended
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64E_RESUME_RECORDED_GIT_PUSH",
            "operation_id":op.id,
            "intended":intended,
            "remote_before":remote_before,
            "issued_recorded_push":true,
            "quiet_second_cycle":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64e_authorized_svn_to_git_resume_stays_held_on_conflict() {
    let fixture = QualifiedPair::new_with_repo_id("64e-resume-conflict").await;
    let repo_id = fixture.repo_id.as_str();
    svn_commit_file(
        &fixture.wc,
        "feature.txt",
        "resume then conflict\n",
        "RS-64E resume conflict",
    );
    let remote_before = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    let mappings_before = svn_to_git_mappings(fixture.engine.db(), repo_id);
    let watermark_before = fixture.engine.db().get_repo_watermark(repo_id).unwrap();
    let _fault = GitPushFaultGuard::set("REPOSYNC_GIT_PUSH_CRASH_BEFORE", repo_id);
    let _ = fixture.engine.run_sync_cycle().await;
    drop(_fault);
    let intended = git_output(&fixture.bridge, &["rev-parse", "HEAD"]);
    let result = auto_reconcile_fixture(&fixture).await;
    let attempt = result
        .attempts
        .iter()
        .find(|a| a.kind == reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush)
        .expect("svn-to-git auto-reconcile attempt");
    assert!(attempt.resume_authorized, "{attempt:?}");
    git_cli(&fixture.developer, &["fetch", "origin"]);
    git_cli(&fixture.developer, &["reset", "--hard", "origin/main"]);
    std::fs::write(fixture.developer.join("interference.txt"), "other\n").unwrap();
    git_cli(&fixture.developer, &["add", "interference.txt"]);
    git_cli(
        &fixture.developer,
        &["commit", "-m", "Interfering Git advance"],
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    let remote_after_interference = git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_after_interference, remote_before);
    assert_ne!(remote_after_interference, intended);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::GitPushHeld { .. })),
        "conflict after authorize must stay held without a push: {blocked:?}"
    );
    assert_eq!(
        git_output(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        remote_after_interference
    );
    assert_eq!(
        svn_to_git_mappings(fixture.engine.db(), repo_id),
        mappings_before
    );
    assert_eq!(
        fixture.engine.db().get_repo_watermark(repo_id).unwrap(),
        watermark_before
    );
    let held = fixture
        .engine
        .db()
        .active_git_push_operation(repo_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        held.state,
        reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
    );
    assert!(!held.resume_authorized);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64E_RESUME_CONFLICT_HELD",
            "operation_id":held.id,
            "finalized":false,
            "resume_authorized":false,
            "watermark_unchanged":true
        })
    );
}

struct CycleMappingFaultGuard {
    var: String,
}

impl CycleMappingFaultGuard {
    fn set(var: &str, repo_id: &str) -> Self {
        let scoped = format!("{}__{}", var, repo_id);
        std::env::set_var(&scoped, "1");
        Self { var: scoped }
    }
}

impl Drop for CycleMappingFaultGuard {
    fn drop(&mut self) {
        std::env::remove_var(&self.var);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_64f_cycle_mapping_checkpoint_fail_holds_without_advance() {
    let fixture = QualifiedPair::new_with_repo_id("64f-cycle-mapping-hold").await;
    let repo_id = fixture.repo_id.as_str();
    let before = fixture.snapshot().await;
    let revision = svn_property_only_revision(&fixture.wc);
    assert_eq!(revision, before.svn_rev + 1);
    let _fault = CycleMappingFaultGuard::set("REPOSYNC_CYCLE_MAPPING_CHECKPOINT_FAIL", repo_id);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::CycleMappingHeld { .. })),
        "{result:?}"
    );
    drop(_fault);
    let after = fixture.snapshot().await;
    assert_eq!(after.watermark, before.watermark);
    let held = fixture
        .engine
        .db()
        .active_team_cycle_mapping_operation(repo_id)
        .unwrap()
        .expect("held cycle mapping");
    assert_eq!(
        held.state,
        reposync_core::db::team_cycle_mapping_operations::TeamCycleMappingState::ReconciliationRequired
    );
    assert!(!held.resume_authorized);
    let blocked = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(blocked, Err(SyncError::CycleMappingHeld { .. })),
        "{blocked:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"64F_CYCLE_MAPPING_HOLD",
            "operation_id":held.id,
            "revision":revision,
            "watermark_unchanged":true,
            "second_cycle_blocked":true
        })
    );
}

fn git_canary_token(repo_id: &str) -> String {
    format!("canary-git-token-{repo_id}")
}

fn svn_canary_password(repo_id: &str) -> String {
    format!("canary-svn-password-{repo_id}")
}

fn git_origin_url(bridge: &Path) -> String {
    git_output(bridge, &["remote", "get-url", "origin"])
}

/// The engine holds exactly its own scoped Git token in memory, and no token
/// at all is written to the workdir's Git configuration.
fn assert_git_token_is_only_scoped_canary(
    scoped: &ScopedCredentialRepo,
    repo_id: &str,
    forbidden: &[&str],
) {
    assert_eq!(
        scoped.engine.fixture_git_http_token_marker(),
        git_canary_token(repo_id),
        "engine for {repo_id} must hold its scoped canary"
    );
    let url = git_origin_url(&scoped.bridge);
    assert_eq!(url, format!("https://git.invalid/{repo_id}/repo.git"));
    let config = std::fs::read_to_string(scoped.bridge.join(".git/config")).unwrap();
    assert!(
        !config.contains("canary-git-token") && !config.contains("x-access-token"),
        "Git configuration for {repo_id} holds a credential: {config}"
    );
    for other in forbidden {
        assert!(
            !config.contains(other),
            "Git configuration for {repo_id} leaked forbidden canary {other}"
        );
    }
}

struct ScopedCredentialRepo {
    _repo_id: String,
    bridge: PathBuf,
    engine: SyncEngine,
}

struct TwoRepoCredentialFixture {
    _tmp: TempDir,
    db_path: PathBuf,
    repos: BTreeMap<String, ScopedCredentialRepo>,
}

impl TwoRepoCredentialFixture {
    async fn new() -> Self {
        assert!(
            svn_available(),
            "SVN tools are required for candidate evidence"
        );
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("team-credentials.db");
        let db = setup_db(&db_path);
        let now = chrono::Utc::now().to_rfc3339();
        db.set_state("secret_git_token", "canary-git-token-global")
            .unwrap();
        db.set_state("secret_svn_password", "canary-svn-password-global")
            .unwrap();

        let mut repos = BTreeMap::new();
        for repo_id in ["repo_a", "repo_b"] {
            let root = tmp.path().join(repo_id);
            std::fs::create_dir_all(&root).unwrap();
            let svn_repo_root = create_svn_repo(&root);
            let wc = root.join("wc");
            svn_checkout(&svn_repo_root, &wc);
            svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
            svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
            let baseline_svn_rev = svn_youngest(&svn_repo_root);
            let bridge = root.join("bridge");
            let bare = root.join("origin.git");
            let git = setup_git_with_bare_origin(&bridge, &bare);
            let initial = get_head_sha(&bridge);
            drop(git);

            db.insert_repository(&Repository {
                id: repo_id.into(),
                name: repo_id.into(),
                svn_url: svn_repo_root.clone(),
                svn_branch: String::new(),
                svn_username: "fixture".into(),
                git_provider: "local".into(),
                git_api_url: String::new(),
                git_repo: bare.to_string_lossy().to_string(),
                git_branch: "main".into(),
                sync_mode: "team".into(),
                poll_interval_secs: 5,
                lfs_threshold_mb: 0,
                auto_merge: false,
                enabled: true,
                created_by: None,
                parent_id: None,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_svn_rev: baseline_svn_rev - 1,
                last_git_sha: initial.clone(),
                last_sync_at: None,
                sync_status: "idle".into(),
                total_syncs: 0,
                total_errors: 0,
                allowed_paths: None,
                blocked_patterns: None,
                consecutive_errors: 0,
                teams_webhook_url: None,
            })
            .unwrap();
            seed_svn_to_git_baseline(&db, repo_id, baseline_svn_rev, &initial);

            db.set_state(
                &format!("secret_git_token_{repo_id}"),
                &git_canary_token(repo_id),
            )
            .unwrap();
            db.set_state(
                &format!("secret_svn_password_{repo_id}"),
                &svn_canary_password(repo_id),
            )
            .unwrap();

            let http_origin = format!("https://git.invalid/{repo_id}/repo.git");
            git_cli(&bridge, &["remote", "set-url", "origin", &http_origin]);

            let mut config = make_app_config(&svn_repo_root, tmp.path());
            config.svn.layout = reposync_core::config::SvnLayout::Custom;
            let engine_db = setup_db(&db_path);
            let mut engine = SyncEngine::new(
                config,
                engine_db,
                SvnClient::new(&svn_repo_root, "fixture", ""),
                GitClient::new(&bridge).unwrap(),
                Arc::new(make_identity_mapper()),
            );
            engine.set_repo_id(repo_id.into());
            repos.insert(
                repo_id.into(),
                ScopedCredentialRepo {
                    _repo_id: repo_id.into(),
                    bridge,
                    engine,
                },
            );
        }

        Self {
            _tmp: tmp,
            db_path,
            repos,
        }
    }

    fn repo(&self, repo_id: &str) -> &ScopedCredentialRepo {
        self.repos.get(repo_id).expect("missing scoped repo")
    }

    async fn reload_all(&mut self) {
        for repo in self.repos.values_mut() {
            // Credential hot-reload runs at cycle start even when remote
            // inspection later blocks on the synthetic HTTP origin.
            let _ = repo.engine.run_sync_cycle().await;
        }
    }

    fn reopen_engine(&self, repo_id: &str) -> SyncEngine {
        let scoped = self.repo(repo_id);
        let repo_row = setup_db(&self.db_path)
            .get_repository(repo_id)
            .unwrap()
            .unwrap();
        let mut config = make_app_config(&repo_row.svn_url, self._tmp.path());
        config.svn.layout = reposync_core::config::SvnLayout::Custom;
        let mut engine = SyncEngine::new(
            config,
            setup_db(&self.db_path),
            SvnClient::new(&repo_row.svn_url, "fixture", ""),
            GitClient::new(&scoped.bridge).unwrap(),
            Arc::new(make_identity_mapper()),
        );
        engine.set_repo_id(repo_id.into());
        engine
    }
}

/// RS-11 / #63: team-mode sync reload must resolve only the managed repo's
/// credentials, never a sibling repo's or a stale global canary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_two_repos_reload_uses_scoped_credentials() {
    let mut fixture = TwoRepoCredentialFixture::new().await;
    fixture.reload_all().await;

    let all_canaries = [
        "canary-git-token-global".to_string(),
        git_canary_token("repo_a"),
        git_canary_token("repo_b"),
        "canary-svn-password-global".to_string(),
        svn_canary_password("repo_a"),
        svn_canary_password("repo_b"),
    ];
    for repo_id in ["repo_a", "repo_b"] {
        let scoped = fixture.repo(repo_id);
        let own_git = git_canary_token(repo_id);
        let own_svn = svn_canary_password(repo_id);
        let forbidden_for_repo: Vec<&str> = all_canaries
            .iter()
            .filter(|token| **token != own_git && **token != own_svn)
            .map(String::as_str)
            .collect();
        assert_git_token_is_only_scoped_canary(scoped, repo_id, &forbidden_for_repo);
        assert_eq!(scoped.engine.fixture_svn_password_marker(), own_svn);
    }

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_TEAM_CREDENTIAL_ISOLATION",
            "repo_a_git":git_origin_url(&fixture.repo("repo_a").bridge),
            "repo_b_git":git_origin_url(&fixture.repo("repo_b").bridge),
            "global_canary_present":true,
            "sibling_leak":false
        })
    );
}

/// RS-11 / #63: rotating one repo's credentials must not change the sibling,
/// and reopening the engine after DB rotation still reloads the scoped value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_rotation_and_reopen_reload_scoped_credentials() {
    let mut fixture = TwoRepoCredentialFixture::new().await;
    fixture.reload_all().await;
    let repo_b_before = git_origin_url(&fixture.repo("repo_b").bridge);
    let repo_b_token_before = fixture
        .repo("repo_b")
        .engine
        .fixture_git_http_token_marker();
    assert_eq!(repo_b_token_before, git_canary_token("repo_b"));

    let rotated_git = "canary-git-token-repo_a-rotated";
    let rotated_svn = "canary-svn-password-repo_a-rotated";
    setup_db(&fixture.db_path)
        .set_state("secret_git_token_repo_a", rotated_git)
        .unwrap();
    setup_db(&fixture.db_path)
        .set_state("secret_svn_password_repo_a", rotated_svn)
        .unwrap();

    let reopened = fixture.reopen_engine("repo_a");
    let _ = reopened.run_sync_cycle().await;
    assert_eq!(
        reopened.fixture_git_http_token_marker(),
        rotated_git,
        "rotated git canary must be held after reopen"
    );
    assert!(
        !std::fs::read_to_string(fixture.repo("repo_a").bridge.join(".git/config"))
            .unwrap()
            .contains("canary-git-token"),
        "rotated git canary must not be written to the Git configuration"
    );
    assert_eq!(reopened.fixture_svn_password_marker(), rotated_svn);
    assert_eq!(
        git_origin_url(&fixture.repo("repo_b").bridge),
        repo_b_before,
        "sibling origin must be unchanged after repo_a rotation"
    );
    assert!(!repo_b_before.contains(rotated_git));
    let _ = fixture.repo("repo_b").engine.run_sync_cycle().await;
    assert_eq!(
        fixture
            .repo("repo_b")
            .engine
            .fixture_git_http_token_marker(),
        repo_b_token_before,
        "sibling must stay on its own canary after repo_a rotation"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_TEAM_CREDENTIAL_ROTATION_RELOAD",
            "repo_a_rotated_git":rotated_git,
            "repo_b_unchanged":true,
            "reopened_engine":true
        })
    );
}

/// RS-11 / #63: explicit per-repo revocation must clear the Git token the
/// engine holds in memory (and any userinfo in the origin URL) and must not
/// fall back to the global canary while the sibling keeps its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_revocation_clears_without_global_fallback() {
    let mut fixture = TwoRepoCredentialFixture::new().await;
    fixture.reload_all().await;
    let repo_b_before = git_origin_url(&fixture.repo("repo_b").bridge);
    // The engine that is revoked must hold the token first, or "it is gone"
    // proves nothing.
    assert_eq!(
        fixture
            .repo("repo_a")
            .engine
            .fixture_git_http_token_marker(),
        git_canary_token("repo_a"),
        "repo_a must hold its own git token before the revocation"
    );

    setup_db(&fixture.db_path)
        .set_state("secret_git_token_repo_a", "")
        .unwrap();
    setup_db(&fixture.db_path)
        .set_state("secret_svn_password_repo_a", "")
        .unwrap();

    // The same engine, still holding the token, runs its next cycle.
    let _ = fixture.repo("repo_a").engine.run_sync_cycle().await;
    assert_eq!(
        fixture
            .repo("repo_a")
            .engine
            .fixture_git_http_token_marker(),
        "",
        "the revocation must clear the git token the running engine held"
    );
    assert_eq!(
        fixture.repo("repo_a").engine.fixture_svn_password_marker(),
        ""
    );

    let reopened = fixture.reopen_engine("repo_a");
    let _ = reopened.run_sync_cycle().await;
    let repo_a_url = git_origin_url(&fixture.repo("repo_a").bridge);
    assert!(
        !repo_a_url.contains("x-access-token:"),
        "revoked repo must not keep git credentials in its origin URL: {repo_a_url}"
    );
    assert!(
        !repo_a_url.contains("canary-git-token-global"),
        "revoked repo must not borrow global git canary: {repo_a_url}"
    );
    assert_eq!(
        reopened.fixture_git_http_token_marker(),
        "",
        "revoked repo must hold no git token, its own or the global one"
    );
    assert_eq!(reopened.fixture_svn_password_marker(), "");
    assert_eq!(
        git_origin_url(&fixture.repo("repo_b").bridge),
        repo_b_before,
        "sibling credentials must survive repo_a revocation"
    );
    let _ = fixture.repo("repo_b").engine.run_sync_cycle().await;
    assert_eq!(
        fixture
            .repo("repo_b")
            .engine
            .fixture_git_http_token_marker(),
        git_canary_token("repo_b"),
        "sibling token must survive repo_a revocation"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_TEAM_CREDENTIAL_REVOCATION",
            "repo_a_cleared":true,
            "global_fallback":false,
            "repo_b_unchanged":true
        })
    );
}

/// RS-11 / #63: a credential-chain miss must not wipe the in-memory SVN and
/// Git secrets that were already loaded from scoped keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_missed_lookup_preserves_embedded_credentials() {
    let mut fixture = TwoRepoCredentialFixture::new().await;
    fixture.reload_all().await;

    let scoped = fixture.repo("repo_a");
    let svn_before = scoped.engine.fixture_svn_password_marker().to_string();
    let git_before = git_origin_url(&scoped.bridge);
    assert_eq!(
        scoped.engine.fixture_git_http_token_marker(),
        git_canary_token("repo_a")
    );

    let db = setup_db(&fixture.db_path);
    for key in [
        "secret_git_token_repo_a",
        "secret_svn_password_repo_a",
        "secret_git_token",
        "secret_svn_password",
    ] {
        db.conn()
            .execute("DELETE FROM kv_state WHERE key = ?1", [key])
            .unwrap();
    }

    let _ = scoped.engine.run_sync_cycle().await;
    assert_eq!(
        scoped.engine.fixture_svn_password_marker(),
        svn_before,
        "missed SVN lookup must keep the in-memory password"
    );
    assert_eq!(
        git_origin_url(&scoped.bridge),
        git_before,
        "missed git lookup must leave the origin URL as it was"
    );
    assert_eq!(
        scoped.engine.fixture_git_http_token_marker(),
        git_canary_token("repo_a"),
        "missed git lookup must keep the in-memory token"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_TEAM_CREDENTIAL_MISSED_LOOKUP_PRESERVED",
            "svn_preserved":true,
            "git_token_preserved":true
        })
    );
}

/// RS-11 / #63: legacy CLI `sync now` without a repo id must keep config/env
/// SVN secrets when plaintext kv_state keys are absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_config_credentials_survive_reload_without_repo_id() {
    assert!(
        svn_available(),
        "SVN tools are required for candidate evidence"
    );
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");

    let bridge = tmp.path().join("bridge");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&bridge, &bare);
    let db = setup_db(&tmp.path().join("cli-credentials.db"));
    db.set_state("last_svn_rev", "1").unwrap();
    db.set_state("last_git_hash", &get_head_sha(&bridge))
        .unwrap();

    let config_svn_password = "cli-config-svn-password";
    let mut config = make_app_config(&svn_url, tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    config.svn.password = Some(config_svn_password.into());

    let engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(&svn_url, "fixture", config_svn_password),
        git_client,
        Arc::new(make_identity_mapper()),
    );

    let _ = engine.run_sync_cycle().await;
    assert_eq!(
        engine.fixture_svn_password_marker(),
        config_svn_password,
        "config/env SVN password must survive reload without kv_state secrets"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_TEAM_CREDENTIAL_CONFIG_SURVIVES_RELOAD",
            "repo_id":null,
            "svn_preserved":true
        })
    );
}

/// RS-11 / #63: an explicit empty key on a parent must block global fallback
/// for a keyless child during credential reload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_parent_revocation_blocks_global_for_child() {
    assert!(
        svn_available(),
        "SVN tools are required for candidate evidence"
    );
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("parent-child-credentials.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    db.set_state("secret_git_token", "canary-git-token-global")
        .unwrap();
    db.set_state("secret_svn_password", "canary-svn-password-global")
        .unwrap();

    let root = tmp.path().join("child");
    std::fs::create_dir_all(&root).unwrap();
    let svn_repo_root = create_svn_repo(&root);
    let wc = root.join("wc");
    svn_checkout(&svn_repo_root, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
    let baseline_svn_rev = svn_youngest(&svn_repo_root);
    let bridge = root.join("bridge");
    let bare = root.join("origin.git");
    let git = setup_git_with_bare_origin(&bridge, &bare);
    let initial = get_head_sha(&bridge);
    drop(git);

    db.insert_repository(&Repository {
        id: "parent".into(),
        name: "parent".into(),
        svn_url: svn_repo_root.clone(),
        svn_branch: String::new(),
        svn_username: "fixture".into(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        last_svn_rev: baseline_svn_rev - 1,
        last_git_sha: initial.clone(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.insert_repository(&Repository {
        id: "child".into(),
        name: "child".into(),
        svn_url: svn_repo_root.clone(),
        svn_branch: String::new(),
        svn_username: "fixture".into(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: Some("parent".into()),
        created_at: now.clone(),
        updated_at: now.clone(),
        last_svn_rev: baseline_svn_rev - 1,
        last_git_sha: initial.clone(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    seed_svn_to_git_baseline(&db, "child", baseline_svn_rev, &initial);
    db.set_state("secret_git_token_parent", "").unwrap();
    db.set_state("secret_svn_password_parent", "").unwrap();

    let http_origin = "https://git.invalid/child/repo.git";
    git_cli(&bridge, &["remote", "set-url", "origin", http_origin]);

    let mut config = make_app_config(&svn_repo_root, tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut engine = SyncEngine::new(
        config,
        setup_db(&db_path),
        SvnClient::new(&svn_repo_root, "fixture", ""),
        GitClient::new(&bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    engine.set_repo_id("child".into());

    let _ = engine.run_sync_cycle().await;
    let child_url = git_origin_url(&bridge);
    assert!(
        !child_url.contains("canary-git-token-global"),
        "revoked parent must block global git fallback: {child_url}"
    );
    assert!(
        !child_url.contains("x-access-token:"),
        "child must not embed credentials after parent revocation: {child_url}"
    );
    assert_eq!(
        engine.fixture_svn_password_marker(),
        "",
        "child must not inherit global SVN password after parent revocation"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_PARENT_REVOCATION_BLOCKS_CHILD_GLOBAL",
            "parent_revoked":true,
            "global_fallback":false
        })
    );
}

fn rs11_embedded_git_fixture(embedded_token: &str) -> (TempDir, PathBuf, PathBuf, String) {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("embedded-git.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    let repo_id = "embedded_fixture".to_string();
    let bridge = tmp.path().join("bridge");
    let bare = tmp.path().join("origin.git");
    let _git = setup_git_with_bare_origin(&bridge, &bare);
    db.insert_repository(&Repository {
        id: repo_id.clone(),
        name: "embedded fixture".into(),
        svn_url: "file:///dev/null".into(),
        svn_branch: String::new(),
        svn_username: "fixture".into(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    let url = format!("https://x-access-token:{embedded_token}@git.invalid/repo.git");
    git_cli(&bridge, &["remote", "set-url", "origin", &url]);
    (tmp, bridge, db_path, repo_id)
}

/// RS-11 / #63: scheduler credential prep must preserve URL-embedded git tokens
/// when the credential chain misses (post-encrypt install).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_scheduler_chain_miss_preserves_embedded_git_token() {
    let embedded = "embedded-scheduler-token";
    let (_tmp, bridge, db_path, repo_id) = rs11_embedded_git_fixture(embedded);
    let before = git_origin_url(&bridge);

    let db = setup_db(&db_path);
    for key in ["secret_git_token", &format!("secret_git_token_{}", repo_id)] {
        db.conn()
            .execute("DELETE FROM kv_state WHERE key = ?1", [key])
            .unwrap();
    }

    let git = GitClient::new(&bridge).unwrap();
    apply_managed_git_credentials(&git, &db, &repo_id, "origin").unwrap();

    assert_eq!(
        git_origin_url(&bridge),
        before,
        "scheduler chain miss must not strip embedded git token"
    );
    assert!(before.contains(embedded));

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_SCHEDULER_CHAIN_MISS_PRESERVES_EMBEDDED_GIT",
            "embedded_preserved":true
        })
    );
}

/// RS-11 / #63: import credential prep must preserve URL-embedded git tokens
/// when the credential chain misses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_import_chain_miss_preserves_embedded_git_token() {
    let embedded = "embedded-import-token";
    let (_tmp, bridge, db_path, repo_id) = rs11_embedded_git_fixture(embedded);
    let before = git_origin_url(&bridge);

    let db = setup_db(&db_path);
    for key in ["secret_git_token", &format!("secret_git_token_{}", repo_id)] {
        db.conn()
            .execute("DELETE FROM kv_state WHERE key = ?1", [key])
            .unwrap();
    }

    let git = GitClient::new(&bridge).unwrap();
    let state = db.resolve_credential_chain_state(&repo_id, "secret_git_token");
    assert!(!state.explicitly_revoked);
    apply_git_credential_chain_state(&git, "origin", &state).unwrap();

    assert_eq!(
        git_origin_url(&bridge),
        before,
        "import chain miss must not strip embedded git token"
    );
    assert!(before.contains(embedded));

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_IMPORT_CHAIN_MISS_PRESERVES_EMBEDDED_GIT",
            "embedded_preserved":true
        })
    );
}

/// RS-11 / #63: a credential-chain DB error must not strip URL-embedded git
/// tokens (fail-safe `NotFound` handling).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_chain_db_error_preserves_embedded_git_token() {
    let embedded = "embedded-db-error-token";
    let (_tmp, bridge, db_path, repo_id) = rs11_embedded_git_fixture(embedded);
    let before = git_origin_url(&bridge);

    let db = setup_db(&db_path);
    // Force a genuine kv_state lookup failure (not a plain miss).
    db.conn().execute("DROP TABLE kv_state", []).unwrap();

    let git = GitClient::new(&bridge).unwrap();
    let state = db.resolve_credential_chain_state(&repo_id, "secret_git_token");
    assert!(
        !state.explicitly_revoked,
        "DB lookup error must not be treated as revocation"
    );
    assert!(state.value.is_none());

    apply_managed_git_credentials(&git, &db, &repo_id, "origin").unwrap();

    assert_eq!(
        git_origin_url(&bridge),
        before,
        "chain DB error must not strip embedded git token"
    );
    assert!(before.contains(embedded));

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_CHAIN_DB_ERROR_PRESERVES_EMBEDDED_GIT",
            "embedded_preserved":true,
            "db_lookup_error":true
        })
    );
}

/// RS-11 / #63: scheduler credential prep must strip URL-embedded git tokens
/// on explicit per-repo revocation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_scheduler_revocation_strips_embedded_git_token() {
    let embedded = "embedded-scheduler-revoke-token";
    let (_tmp, bridge, db_path, repo_id) = rs11_embedded_git_fixture(embedded);
    assert!(git_origin_url(&bridge).contains(embedded));

    let db = setup_db(&db_path);
    db.set_state(&format!("secret_git_token_{}", repo_id), "")
        .unwrap();

    let git = GitClient::new(&bridge).unwrap();
    apply_managed_git_credentials(&git, &db, &repo_id, "origin").unwrap();

    let after = git_origin_url(&bridge);
    assert!(
        !after.contains("x-access-token:"),
        "scheduler revocation must strip embedded git token: {after}"
    );
    assert_eq!(after, "https://git.invalid/repo.git");

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_SCHEDULER_REVOCATION_STRIPS_EMBEDDED_GIT",
            "embedded_cleared":true
        })
    );
}

/// RS-11 / #63: daemon startup must not apply the first managed repo's git
/// credential chain to the legacy config remote at `data_dir/git-repo`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_startup_config_remote_ignores_managed_chain() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("config-remote.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    for repo_id in ["repo_a", "repo_b"] {
        db.insert_repository(&Repository {
            id: repo_id.into(),
            name: repo_id.into(),
            svn_url: "file:///dev/null".into(),
            svn_branch: String::new(),
            svn_username: "fixture".into(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: "origin.git".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        db.set_state(
            &format!("secret_git_token_{repo_id}"),
            &git_canary_token(repo_id),
        )
        .unwrap();
    }

    let config_git_repo = tmp.path().join("git-repo");
    std::fs::create_dir_all(&config_git_repo).unwrap();
    let bare = tmp.path().join("config-origin.git");
    std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .args([
            "clone",
            bare.to_str().unwrap(),
            config_git_repo.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    let config_origin = "https://git.invalid/config/repo.git";
    git_cli(
        &config_git_repo,
        &["remote", "set-url", "origin", config_origin],
    );

    let git = GitClient::new(&config_git_repo).unwrap();
    apply_config_remote_git_credentials(&git, None).unwrap();

    let url = git_origin_url(&config_git_repo);
    assert_eq!(url, config_origin);
    assert!(
        !url.contains(&git_canary_token("repo_a")),
        "config remote must not embed first managed repo token: {url}"
    );
    assert!(
        !url.contains(&git_canary_token("repo_b")),
        "config remote must not embed sibling managed repo token: {url}"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_STARTUP_CONFIG_REMOTE_IGNORES_MANAGED_CHAIN",
            "config_remote_unchanged":true,
            "foreign_token_embedded":false
        })
    );
}

/// RS-11 / #63: legacy CLI `sync now` without a repo id must not keep a managed
/// repo's token on the config remote after reload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_cli_sync_now_keeps_config_remote_without_foreign_token() {
    assert!(
        svn_available(),
        "SVN tools are required for candidate evidence"
    );
    let fixture = TwoRepoCredentialFixture::new().await;
    let config_git_repo = fixture._tmp.path().join("git-repo");
    std::fs::create_dir_all(&config_git_repo).unwrap();
    let bare = fixture._tmp.path().join("config-origin.git");
    std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .args([
            "clone",
            bare.to_str().unwrap(),
            config_git_repo.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    let config_origin = "https://git.invalid/config/repo.git";
    git_cli(
        &config_git_repo,
        &["remote", "set-url", "origin", config_origin],
    );
    apply_config_remote_git_credentials(&GitClient::new(&config_git_repo).unwrap(), None).unwrap();

    let repo_a = fixture.repo("repo_a");
    let engine_db = setup_db(&fixture.db_path);
    for key in ["secret_git_token", "secret_svn_password"] {
        engine_db
            .conn()
            .execute("DELETE FROM kv_state WHERE key = ?1", [key])
            .unwrap();
    }

    let mut config = make_app_config(&repo_a.engine.config().svn.url, fixture._tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    config.github.token = None;
    let engine = SyncEngine::new(
        config,
        engine_db,
        SvnClient::new(&repo_a.engine.config().svn.url, "fixture", ""),
        GitClient::new(&config_git_repo).unwrap(),
        Arc::new(make_identity_mapper()),
    );

    let _ = engine.run_sync_cycle().await;
    let url = git_origin_url(&config_git_repo);
    assert_eq!(url, config_origin);
    assert!(
        !url.contains(&git_canary_token("repo_a")),
        "sync now must not keep first managed repo token on config remote: {url}"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_CLI_SYNC_NOW_NO_FOREIGN_CONFIG_TOKEN",
            "repo_id":null,
            "foreign_token_preserved":false
        })
    );
}

/// RS-11 / #63: daemon startup seeding and scheduler prep must keep an explicit
/// child revocation after a parent still holds credentials.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs11_startup_child_revocation_preserved() {
    assert!(
        svn_available(),
        "SVN tools are required for candidate evidence"
    );
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("child-revocation.db");
    let db = setup_db(&db_path);
    let now = chrono::Utc::now().to_rfc3339();
    let root = tmp.path().join("child");
    std::fs::create_dir_all(&root).unwrap();
    let svn_repo_root = create_svn_repo(&root);
    let wc = root.join("wc");
    svn_checkout(&svn_repo_root, &wc);
    svn_commit_file(&wc, ".gitkeep", "", "Initial SVN anchor");
    svn_commit_file(&wc, "origin.txt", "SVN origin\n", "Verified SVN origin");
    let baseline_svn_rev = svn_youngest(&svn_repo_root);
    let bridge = root.join("bridge");
    let bare = root.join("origin.git");
    let git = setup_git_with_bare_origin(&bridge, &bare);
    let initial = get_head_sha(&bridge);
    drop(git);

    db.insert_repository(&Repository {
        id: "parent".into(),
        name: "parent".into(),
        svn_url: svn_repo_root.clone(),
        svn_branch: String::new(),
        svn_username: "fixture".into(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        last_svn_rev: baseline_svn_rev - 1,
        last_git_sha: initial.clone(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    db.insert_repository(&Repository {
        id: "child".into(),
        name: "child".into(),
        svn_url: svn_repo_root.clone(),
        svn_branch: String::new(),
        svn_username: "fixture".into(),
        git_provider: "local".into(),
        git_api_url: String::new(),
        git_repo: bare.to_string_lossy().to_string(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: Some("parent".into()),
        created_at: now.clone(),
        updated_at: now.clone(),
        last_svn_rev: baseline_svn_rev - 1,
        last_git_sha: initial.clone(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    })
    .unwrap();
    seed_svn_to_git_baseline(&db, "child", baseline_svn_rev, &initial);
    db.set_state("secret_git_token_parent", "parent-git-token")
        .unwrap();
    db.set_state("secret_svn_password_parent", "parent-svn-password")
        .unwrap();
    db.set_state("secret_git_token_child", "").unwrap();
    db.set_state("secret_svn_password_child", "").unwrap();

    seed_per_repo_credentials(&db).unwrap();
    assert_eq!(
        db.get_state("secret_git_token_child").unwrap().as_deref(),
        Some("")
    );
    assert_eq!(
        db.get_state("secret_svn_password_child")
            .unwrap()
            .as_deref(),
        Some("")
    );

    let http_origin = "https://git.invalid/child/repo.git";
    git_cli(&bridge, &["remote", "set-url", "origin", http_origin]);
    let git = GitClient::new(&bridge).unwrap();
    apply_managed_git_credentials(&git, &db, "child", "origin").unwrap();

    let child_url = git_origin_url(&bridge);
    assert!(
        !child_url.contains("parent-git-token"),
        "scheduler prep must not embed parent token over child revocation: {child_url}"
    );
    assert!(
        !child_url.contains("x-access-token:"),
        "child revocation must leave origin without embedded git credentials: {child_url}"
    );

    let mut config = make_app_config(&svn_repo_root, tmp.path());
    config.svn.layout = reposync_core::config::SvnLayout::Custom;
    let mut engine = SyncEngine::new(
        config,
        setup_db(&db_path),
        SvnClient::new(&svn_repo_root, "fixture", ""),
        GitClient::new(&bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    engine.set_repo_id("child".into());
    let _ = engine.run_sync_cycle().await;

    assert_eq!(engine.fixture_svn_password_marker(), "");
    let after_cycle = git_origin_url(&bridge);
    assert!(
        !after_cycle.contains("parent-git-token"),
        "scheduler cycle must not resurrect parent git token: {after_cycle}"
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS11_STARTUP_CHILD_REVOCATION_PRESERVED",
            "child_revoked_after_startup":true,
            "scheduler_cycle_respected_revocation":true
        })
    );
}

// Refs #63: generation-scoped no-target receipts must not suppress after a bump.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_generation_stale_receipt_does_not_suppress_after_bump() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::bump_repo_echo_generation;

    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Nonempty filtered Git commit",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let receipt_key = format!("handled_git_no_target_pair_{filtered}");
    assert!(pair.engine.db().get_state(&receipt_key).unwrap().is_some());

    bump_repo_echo_generation(pair.engine.db(), "pair").unwrap();

    let successor = pair.developer_commit(
        "allow/work.txt",
        "post-bump work\n",
        "Ordinary work after echo generation bump",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1,
        "stale generation-1 receipt must not suppress a new commit after bump"
    );
    let svn_rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let tree = svn_tree(&pair, svn_rev).await;
    assert_eq!(
        tree.get("allow/work.txt"),
        Some(&b"post-bump work\n".to_vec())
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_GENERATION_STALE_RECEIPT",
            "filtered":filtered,
            "successor":successor,
            "svn_tree":tree_hashes(&tree)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_generation_reset_split_cursor_not_ambiguous() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::bump_repo_echo_generation;

    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let _filtered_gen1 = pair.developer_commit(
        "blocked.txt",
        "filtered generation one\n",
        "Filtered Git commit generation one",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    git_cli(&pair.developer, &["pull", "--rebase", "origin", "main"]);
    bump_repo_echo_generation(pair.engine.db(), "pair").unwrap();
    let _filtered_gen2 = pair.developer_commit(
        "blocked2.txt",
        "filtered generation two\n",
        "Filtered Git commit after generation bump",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0,
        "generation-scoped no-target receipt must be written after bump"
    );
    svn_commit_file(
        &pair.wc,
        "allow/incoming.txt",
        "svn side change\n",
        "SVN change after split-prone no-target",
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
        1,
        "SVN->Git must apply after generation-scoped no-target receipt"
    );
    assert!(
        pair.engine.run_sync_cycle().await.is_ok(),
        "checkpoint must not stay ambiguous_checkpoint after split cursor"
    );
    git_cli(&pair.developer, &["pull", "--rebase", "origin", "main"]);

    let allowed = pair.developer_commit(
        "allow/work.txt",
        "post-reset work\n",
        "Ordinary work after reset and split",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let applied = pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count;
    assert_eq!(applied, 1);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0,
        "echo must not duplicate SVN commit for the same Git SHA"
    );
    let svn_rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let tree = svn_tree(&pair, svn_rev).await;
    assert_eq!(
        tree.get("allow/work.txt"),
        Some(&b"post-reset work\n".to_vec())
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_GENERATION_RESET_SPLIT_CURSOR",
            "allowed":allowed,
            "svn_tree":tree_hashes(&tree)
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_generation_same_receipt_still_suppresses_echo() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Nonempty filtered Git commit",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0,
        "same-generation no-target receipt must keep suppressing echo"
    );
    let svn_rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let tree = svn_tree(&pair, svn_rev).await;
    assert!(!tree.contains_key("blocked.txt"));
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_GENERATION_SAME_RECEIPT_SUPPRESSES",
            "filtered":filtered,
            "svn_tree":tree_hashes(&tree)
        })
    );
}

/// RS-05 / #63: late-pair admission — pair B keeps syncing while pair C stays
/// pending import with no global SVN cursor adoption.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rs05_late_pair_bc_pending_isolation() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    let fixture = QualifiedPair::new_with_repo_id("pair_b").await;
    fixture.engine.db().set_state("last_svn_rev", "12").unwrap();
    fixture.engine.db().set_watermark("svn_rev", "12").unwrap();

    let pending_root = fixture.tmp.path().join("pair_c");
    std::fs::create_dir_all(&pending_root).unwrap();
    let pending_svn = create_svn_repo(&pending_root);
    let pending_wc = pending_root.join("wc");
    svn_checkout(&pending_svn, &pending_wc);
    svn_commit_file(&pending_wc, "seed.txt", "seed\n", "Late pair C seed");
    let pending_bridge = pending_root.join("bridge");
    let pending_bare = pending_root.join("origin.git");
    let pending_git = init_git_from_svn_export(&pending_wc, &pending_bridge, &pending_bare);
    let pending_head = get_head_sha(&pending_bridge);
    drop(pending_git);

    let shared_db = Database::new(&fixture.db_path).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    shared_db
        .insert_repository(&Repository {
            id: "pair_c".into(),
            name: "Late pair C".into(),
            svn_url: pending_svn.clone(),
            svn_branch: String::new(),
            svn_username: String::new(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: pending_bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: pending_head,
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();

    assert_eq!(
        resolve_repo_import_baseline(&shared_db, "pair_c").unwrap(),
        RepoImportBaseline::Pending
    );

    let pending_svn_before = svn_youngest(&pending_svn);
    let mut pending_engine = SyncEngine::new(
        make_app_config(&pending_svn, &pending_root),
        shared_db,
        SvnClient::new(&pending_svn, "", ""),
        GitClient::new(&pending_bridge).unwrap(),
        Arc::new(make_identity_mapper()),
    );
    pending_engine.set_repo_id("pair_c".into());
    let pending_result = pending_engine.run_sync_cycle().await;
    assert!(
        matches!(
            &pending_result,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "import_baseline_pending"
        ),
        "late pair C must stay pending: {pending_result:?}"
    );
    assert_eq!(svn_youngest(&pending_svn), pending_svn_before);

    let healthy_rev = svn_commit_file(
        &fixture.wc,
        "pair_b_work.txt",
        "pair B still syncs\n",
        "Pair B work while C pending",
    );
    let healthy_stats = fixture.engine.run_sync_cycle().await.unwrap();
    assert_eq!(healthy_stats.svn_to_git_count, 1);
    assert_eq!(
        fixture.engine.db().get_repo_watermark("pair_b").unwrap().0,
        healthy_rev
    );

    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS05_LATE_PAIR_BC_PENDING",
            "pair_b":"syncing",
            "pair_c":"import_baseline_pending",
            "global_svn_rev":12,
            "healthy_revision":healthy_rev
        })
    );
}

// Refs #63: stale generation-1 no-target receipt must not suppress echo for the
// same Git SHA after a bump when inbound checkpoint rewinds behind emitted tip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_generation_stale_receipt_same_sha_split_inbound_checkpoint() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::bump_repo_echo_generation;

    let mut pair = QualifiedPair::new().await;
    let handled = pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Nonempty filtered Git commit",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let receipt_key = format!("handled_git_no_target_pair_{filtered}");
    assert!(pair.engine.db().get_state(&receipt_key).unwrap().is_some());

    let (_, emitted_tip) = pair.engine.db().get_repo_watermark("pair").unwrap();
    assert_eq!(emitted_tip, filtered);

    bump_repo_echo_generation(pair.engine.db(), "pair").unwrap();

    set_inbound_git_sha_kv_only(pair.engine.db(), "pair", &handled);
    let (_, table_tip) = pair.engine.db().get_repo_watermark("pair").unwrap();
    assert_eq!(
        table_tip, filtered,
        "emitted tip must stay at the handled filtered SHA"
    );
    assert_eq!(
        inbound_git_sha_kv(pair.engine.db(), "pair"),
        Some(handled.clone()),
        "inbound scoped checkpoint rewinds independently of repositories.last_git_sha"
    );
    assert_ne!(table_tip, handled);

    pair.engine
        .set_path_rules(vec!["blocked.txt".into()], vec![]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1,
        "stale generation-1 receipt must not suppress the same Git SHA after bump"
    );
    let svn_rev = SvnClient::new(&pair.svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    let tree = svn_tree(&pair, svn_rev).await;
    assert_eq!(
        tree.get("blocked.txt"),
        Some(&b"filtered content\n".to_vec())
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_GENERATION_STALE_RECEIPT_SAME_SHA",
            "handled":handled,
            "filtered":filtered,
            "emitted_tip":table_tip,
            "kv_inbound_checkpoint":handled,
            "filtered_no_target_git_sha":filtered,
            "column_git_sha":table_tip,
            "svn_tree":tree_hashes(&tree)
        })
    );
}

// Refs #63: duplicate / edited echo markers must not skip without a receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_marker_duplicate_git_trailer_applies_without_receipt() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let fixture = QualifiedPair::new_with_repo_id("echo-dup-git").await;
    svn_commit_file(
        &fixture.wc,
        "dup-seed.txt",
        "seed\n",
        "SVN seed for duplicate marker",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    git_cli(&fixture.developer, &["pull", "--rebase", "origin", "main"]);
    let svn_after_first = svn_youngest(&fixture.svn_url);
    let echoed_sha = get_head_sha(&fixture.bridge);

    let duplicated_message = get_git_commit_message(&fixture.bridge, 0);
    assert!(
        duplicated_message.contains("[reposync]"),
        "SVN→Git bridge commit must carry the sync marker in the message"
    );
    let second = fixture.developer_commit_tree(
        &[("second.txt", Some("second body\n"))],
        &duplicated_message,
    );
    assert_ne!(echoed_sha, second);
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1,
        "duplicated marker text on a new SHA must apply once without a receipt"
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        0,
        "receipt-backed echo must not apply twice"
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_after_first + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_MARKER_DUPLICATE",
            "echoed_sha":echoed_sha,
            "second":second,
            "svn_revision":svn_after_first + 1
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_marker_edited_svn_trailer_applies_without_receipt() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let fixture = QualifiedPair::new_with_repo_id("echo-edit-svn").await;
    svn_commit_file(
        &fixture.wc,
        "seed2.txt",
        "seed\n",
        "SVN before forged trailer",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        0,
        "receipt-backed SVN→Git echo must not replay"
    );
    let svn_after_echo = svn_youngest(&fixture.svn_url);
    let forged_message =
        "New SVN work\n\n[reposync] synced from Git aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    svn_commit_file(&fixture.wc, "forged.txt", "forged body\n", forged_message);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1,
        "edited/forged SVN marker without receipt must still import once"
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        0
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_after_echo + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_MARKER_EDITED",
            "svn_revision":svn_after_echo + 1
        })
    );
}

// Refs #63: identity change must invalidate generation-scoped receipts (reimport path).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_identity_reimport_bumps_stale_no_target_receipt() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::repo_echo_generation;

    let mut pair = QualifiedPair::new().await;
    let repo_id = pair.repo_id.clone();
    let handled = pair.developer_commit("handled.txt", "baseline\n", "Establish outbound cursor");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit("blocked.txt", "filtered\n", "Filtered before reimport");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    let receipt_key = format!("handled_git_no_target_{repo_id}_{filtered}");
    assert!(pair.engine.db().get_state(&receipt_key).unwrap().is_some());

    let generation_before = repo_echo_generation(pair.engine.db(), &repo_id).unwrap();
    pair.engine
        .db()
        .reset_repo_sync_mappings_for_reimport(&repo_id)
        .unwrap();
    let generation_after = repo_echo_generation(pair.engine.db(), &repo_id).unwrap();
    assert_eq!(generation_after, generation_before + 1);

    let mapping_rows: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
            [&repo_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        mapping_rows, 0,
        "reimport reset must clear durable mapping receipts before identity reuse"
    );

    let successor = pair.developer_commit(
        "allow/work.txt",
        "post-reimport work\n",
        "Ordinary work after reimport reset bump",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    use reposync_core::echo_suppression::{
        classify_incoming_git_commit, EchoDisposition, TeamEchoContext,
    };
    use reposync_core::models::{SyncDirection, SyncRecord, SyncRecordStatus};
    use uuid::Uuid;
    let now = chrono::Utc::now();
    pair.engine
        .db()
        .insert_sync_record(&SyncRecord {
            id: Uuid::new_v4().to_string(),
            repo_id: Some(repo_id.clone()),
            svn_revision: Some(2),
            git_hash: Some(handled.clone()),
            direction: SyncDirection::GitToSvn,
            author: "dev".into(),
            message: "re-established handled outbound".into(),
            timestamp: now,
            synced_at: now,
            status: SyncRecordStatus::Applied,
        })
        .unwrap();
    set_repo_git_checkpoint_kv(pair.engine.db(), &repo_id, &handled);
    let svn_tip = svn_youngest(&pair.svn_url);
    pair.engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_svn_rev = ?1 WHERE id = ?2",
            rusqlite::params![svn_tip, repo_id],
        )
        .unwrap();
    pair.engine
        .db()
        .set_state(&format!("last_svn_rev_{repo_id}"), &svn_tip.to_string())
        .unwrap();
    let projection = serde_json::json!({
        "allowed_paths": ["allow/"],
        "blocked_patterns": []
    })
    .to_string();
    let ctx = TeamEchoContext {
        db: pair.engine.db(),
        repo_id: &repo_id,
        no_target_projection: &projection,
    };
    assert_eq!(
        classify_incoming_git_commit(&ctx, &filtered, "no marker")
            .unwrap()
            .unwrap(),
        EchoDisposition::ApplyGenuine,
        "generation-bumped stale no-target receipt must not suppress filtered SHA"
    );
    assert_eq!(
        classify_incoming_git_commit(&ctx, &successor, "no marker")
            .unwrap()
            .unwrap(),
        EchoDisposition::ApplyGenuine
    );
    git_cli(&pair.bridge, &["pull", "--rebase", "origin", "main"]);
    let svn_before = svn_youngest(&pair.svn_url);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1,
        "successor must apply once after reimport reset and generation bump"
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    assert_eq!(svn_youngest(&pair.svn_url), svn_before + 1);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_IDENTITY_REIMPORT_RESET",
            "filtered":filtered,
            "successor":successor,
            "generation_before":generation_before,
            "generation_after":generation_after,
            "sync_records_cleared":true,
            "successor_applied_to_svn":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_identity_svn_uuid_auto_bump_not_implemented() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::repo_echo_generation;

    let fixture = QualifiedPair::new_with_repo_id("echo-uuid").await;
    let repo_id = fixture.repo_id.clone();
    svn_commit_file(&fixture.wc, "uuid-a.txt", "repo A\n", "SVN on repo A");
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let generation_before = repo_echo_generation(fixture.engine.db(), &repo_id).unwrap();
    let svn_repo_path = fixture.tmp.path().join("svn_repo");
    let uuid_a = Command::new("svnlook")
        .args(["uuid", svn_repo_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(uuid_a.status.success());

    let new_root = fixture.tmp.path().join("svn_repo_b");
    std::fs::create_dir_all(&new_root).unwrap();
    let svn_url_b = create_svn_repo(&new_root);
    let uuid_b = Command::new("svnlook")
        .args(["uuid", new_root.join("svn_repo").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(uuid_b.status.success());
    assert_ne!(
        String::from_utf8_lossy(&uuid_a.stdout).trim(),
        String::from_utf8_lossy(&uuid_b.stdout).trim()
    );

    let mut row = fixture
        .engine
        .db()
        .get_repository(&repo_id)
        .unwrap()
        .expect("repository row");
    row.svn_url = svn_url_b.clone();
    fixture.engine.db().update_repository(&row).unwrap();

    let generation_after_url_swap = repo_echo_generation(fixture.engine.db(), &repo_id).unwrap();
    assert_eq!(
        generation_after_url_swap, generation_before,
        "automatic UUID-change detection must not bump echo generation yet"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_IDENTITY_SVN_UUID_AUTO",
            "status":"NOT_IMPLEMENTED",
            "generation_before":generation_before,
            "generation_after_url_swap":generation_after_url_swap,
            "uuid_a":String::from_utf8_lossy(&uuid_a.stdout).trim(),
            "uuid_b":String::from_utf8_lossy(&uuid_b.stdout).trim()
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_identity_path_recreation_stale_svn_receipt_not_valid() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }
    use reposync_core::echo_receipt_scope::{
        bump_repo_echo_generation, handled_svn_no_target_state_key,
    };

    let fixture = QualifiedPair::new_with_repo_id("echo-path").await;
    let repo_id = fixture.repo_id.clone();
    let path = "incarn.txt";
    svn_commit_file(
        &fixture.wc,
        path,
        "first incarnation\n",
        "Add incarnation file",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    svn_delete_file(&fixture.wc, path, "Delete incarnation file");
    svn_commit_file(
        &fixture.wc,
        path,
        "second incarnation\n",
        "Recreate same path",
    );
    let recreated_rev = svn_youngest(&fixture.svn_url);
    let imported = fixture
        .engine
        .run_sync_cycle()
        .await
        .unwrap()
        .svn_to_git_count;
    assert!(
        imported >= 1,
        "path delete/recreate must still import as new SVN work (got {imported})"
    );
    let bridge_tree = tracked_tree(&fixture.bridge);
    assert_eq!(
        bridge_tree.get(path),
        Some(&b"second incarnation\n".to_vec()),
        "recreated path must reach the bridge Git tree via SVN→Git"
    );

    let stale_rev = recreated_rev - 1;
    let generation = bump_repo_echo_generation(fixture.engine.db(), &repo_id).unwrap();
    let stale_key = handled_svn_no_target_state_key(&repo_id, generation - 1, stale_rev);
    fixture
        .engine
        .db()
        .set_state(
            &stale_key,
            &serde_json::json!({
                "version": 1,
                "repo_id": repo_id,
                "svn_revision": stale_rev,
                "outcome": "filtered",
                "projection": "{}",
                "generation": generation - 1,
            })
            .to_string(),
        )
        .unwrap();
    svn_commit_file(
        &fixture.wc,
        "after-bump.txt",
        "post bump\n",
        "SVN after path-incarnation bump",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1,
        "stale generation SVN no-target receipt must not suppress after bump"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_IDENTITY_PATH_RECREATION",
            "recreated_rev":recreated_rev,
            "generation":generation,
            "automatic_path_incarnation_bump":"NOT_IMPLEMENTED"
        })
    );
}

// Refs #63: unproved SVN-emitted column with proved KV must stay ambiguous.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_split_cursor_unproved_emitted_column_ambiguous_checkpoint() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let fixture = QualifiedPair::new().await;
    let handled = fixture.developer_commit(
        "handled.txt",
        "handled baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .git_to_svn_count,
        1
    );
    let unproved = fixture.developer_commit(
        "ordinary.txt",
        "unproved middle\n",
        "Ordinary Git commit without mapping",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    git_cli(&fixture.bridge, &["pull", "--rebase", "origin", "main"]);
    svn_commit_file(
        &fixture.wc,
        "svn-echo.txt",
        "svn side\n",
        "SVN work before forged echo tip",
    );
    assert_eq!(
        fixture
            .engine
            .run_sync_cycle()
            .await
            .unwrap()
            .svn_to_git_count,
        1
    );
    let svn_after_echo = svn_youngest(&fixture.svn_url);
    let echo_tip = get_head_sha(&fixture.bridge);
    assert_ne!(echo_tip, handled);
    assert_ne!(echo_tip, unproved);
    let echo_message = get_git_commit_message(&fixture.bridge, 0);
    assert!(
        echo_message.contains("[reposync]"),
        "SVN→Git bridge commit must carry the sync marker"
    );
    set_inbound_git_sha_kv_only(fixture.engine.db(), "pair", &handled);
    assert_eq!(
        inbound_git_sha_kv(fixture.engine.db(), "pair"),
        Some(handled.clone())
    );
    {
        let conn = fixture.engine.db().conn();
        conn.execute(
            "DELETE FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'svn_to_git'",
            [&echo_tip],
        )
        .unwrap();
        conn.execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&echo_tip],
        )
        .unwrap();
    }
    let applied_echo_rows: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'svn_to_git' AND status = 'applied'",
        [&echo_tip],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(applied_echo_rows, 0);
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"),
        "unproved emitted column must not admit handled..echo replay: {result:?}"
    );
    assert_eq!(svn_youngest(&fixture.svn_url), svn_after_echo);
    let outbound_rows: i64 = fixture.engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id = 'pair' AND git_sha = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
        [&echo_tip],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(outbound_rows, 0);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_SPLIT_CURSOR_UNPROVED_COLUMN",
            "kv_inbound_checkpoint":handled,
            "unproved_middle":unproved,
            "column_git_sha":echo_tip,
            "svn_revision_unchanged":svn_after_echo
        })
    );
}

// Refs #63: agreeing column and scoped KV without outbound proof stay ambiguous.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_legacy_unified_cursor_without_provenance_ambiguous_checkpoint() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let fixture = QualifiedPair::new().await;
    let forged = fixture.developer_commit(
        "forged.txt",
        "no applied mapping\n",
        "Unproven unified legacy cursor",
    );
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    set_inbound_git_sha_kv_only(fixture.engine.db(), "pair", &forged);
    fixture
        .engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&forged],
        )
        .unwrap();
    let result = fixture.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"),
        "unified legacy cursor without scoped provenance must not be trusted: {result:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_LEGACY_UNIFIED_CURSOR_UNPROVEN",
            "forged_sha":forged
        })
    );
}

/// #65: managed remove + restore re-adopts sync checkpoints and resumes incremental sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_r65_managed_remove_restore_resumes_sync() {
    if !svn_available() {
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"R65_MANAGED_RESTORE_SYNC","skipped":"svn_unavailable"})
        );
        return;
    }
    use reposync_core::db::managed_remove::{
        ManagedRemoveRemoteOutcome, RemovalAdvance, RestoreAdvance,
    };

    let pair = QualifiedPair::new().await;
    let repo_id = pair.repo_id.clone();
    let baseline_maps: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
            [&repo_id],
            |row| row.get(0),
        )
        .unwrap();
    let baseline_watermark = pair.engine.db().get_repo_watermark(&repo_id).unwrap();
    let data_dir = pair.engine.config().daemon.data_dir.clone();

    let RemovalAdvance::Cleanup { operation } = pair
        .engine
        .db()
        .prepare_managed_remove(&repo_id, "admin", "remove-1")
        .unwrap()
    else {
        panic!("expected cleanup advance");
    };
    reposync_core::managed_remove::remove_owned_repo_tree(&data_dir, &repo_id).unwrap();
    pair.engine
        .db()
        .complete_managed_remove(
            &repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();
    assert!(pair.engine.db().get_repository(&repo_id).unwrap().is_none());

    let RestoreAdvance::Restored { repo: restored } = pair
        .engine
        .db()
        .restore_managed_registration(&repo_id)
        .unwrap()
    else {
        panic!("expected restore");
    };
    assert!(!restored.enabled);
    assert_eq!(
        resolve_repo_import_baseline(pair.engine.db(), &repo_id).unwrap(),
        RepoImportBaseline::Verified {
            svn_rev: baseline_watermark.0,
            git_sha: baseline_watermark.1.clone(),
        }
    );
    let maps_after_restore: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
            [&repo_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(maps_after_restore, baseline_maps);

    let mut enabled = pair.engine.db().get_repository(&repo_id).unwrap().unwrap();
    enabled.enabled = true;
    enabled.last_sync_at = Some("2020-01-01T00:00:00Z".into());
    pair.engine.db().update_repository(&enabled).unwrap();

    svn_commit_file(
        &pair.wc,
        "after-restore.txt",
        "after restore\n",
        "SVN after restore",
    );
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
        1
    );
    let after_watermark = pair.engine.db().get_repo_watermark(&repo_id).unwrap();
    assert_eq!(after_watermark.0, baseline_watermark.0 + 1);
    assert_ne!(after_watermark.1, baseline_watermark.1);
    let maps_after_sync: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
            [&repo_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(maps_after_sync, baseline_maps + 1);
    assert_eq!(
        std::fs::read_to_string(pair.bridge.join("after-restore.txt")).unwrap(),
        "after restore\n"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"R65_MANAGED_RESTORE_SYNC",
            "baseline_svn":baseline_watermark.0,
            "after_svn":after_watermark.0,
            "maps":maps_after_restore
        })
    );
}

// Refs #63: column-only install bootstrap must not self-deadlock on Database::conn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_column_bootstrap_sync_cycle_bounded_no_db_mutex_hang() {
    if !svn_available() {
        eprintln!("SKIP: svn/svnadmin not available");
        return;
    }

    let fixture = QualifiedPair::new().await;
    clear_inbound_git_sha_kv(fixture.engine.db(), "pair");
    let cycle = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.engine.run_sync_cycle(),
    )
    .await;
    assert!(
        cycle.is_ok(),
        "sync cycle must finish within bounded time (must not deadlock on database mutex reentrancy)"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_COLUMN_BOOTSTRAP_BOUNDED",
            "cycle_completed":true,
            "cycle_ok":cycle.unwrap().is_ok()
        })
    );
}

// Refs #63: post-history column-only cursor must block without hanging the sync cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_shape1_column_only_unproved_blocks_sync_cycle_bounded() {
    if !svn_available() {
        return;
    }
    let fixture = QualifiedPair::new().await;
    let handled = fixture
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT git_sha FROM sync_records WHERE repo_id = 'pair' AND direction = 'svn_to_git' AND status = 'applied' ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let unproved = fixture.developer_commit("shape1.txt", "n\n", "unproved tip");
    git_cli(&fixture.developer, &["push", "origin", "main"]);
    clear_inbound_git_sha_kv(fixture.engine.db(), "pair");
    fixture
        .engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&unproved],
        )
        .unwrap();
    let cycle = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.engine.run_sync_cycle(),
    )
    .await
    .expect("sync cycle must not hang");
    assert!(
        matches!(
            cycle,
            Err(SyncError::HistoryBlocked { ref reason, .. })
                if reason == "ambiguous_checkpoint"
        ),
        "unproved column-only cursor after history must block: {cycle:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_SHAPE1_COLUMN_ONLY_UNPROVED",
            "handled":handled,
            "unproved":unproved
        })
    );
}

// Refs #63: stale or bogus unified receipts must not admit team_git_checkpoint P.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_unified_bogus_no_target_receipt_ambiguous_checkpoint() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let handled = inbound_git_sha_kv(pair.engine.db(), "pair").unwrap();
    let child = pair.developer_commit(
        "blocked.txt",
        "bogus probe\n",
        "Unified bogus receipt probe",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    let bogus = serde_json::json!({
        "version": 1,
        "repo_id": "pair",
        "git_sha": child,
        "outcome": "bogus",
        "projection": "not-the-policy",
        "generation": 99,
    });
    pair.engine
        .db()
        .set_state(
            &format!("handled_git_no_target_pair_{child}"),
            &bogus.to_string(),
        )
        .unwrap();
    pair.engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&child],
        )
        .unwrap();
    pair.engine
        .db()
        .set_state("last_git_sha_pair", &child)
        .unwrap();
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"),
        "bogus unified receipt must not admit checkpoint: {result:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_UNIFIED_BOGUS_RECEIPT",
            "handled":handled,
            "child":child,
            "blocked":"ambiguous_checkpoint"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_echo_unified_stale_filtered_receipt_after_bump_ambiguous_checkpoint() {
    if !svn_available() {
        return;
    }
    use reposync_core::echo_receipt_scope::bump_repo_echo_generation;

    let mut pair = QualifiedPair::new().await;
    pair.developer_commit(
        "handled.txt",
        "ordinary baseline\n",
        "Establish applied outbound cursor",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    pair.engine.set_path_rules(vec!["allow/".into()], vec![]);
    let filtered = pair.developer_commit(
        "blocked.txt",
        "filtered content\n",
        "Filtered before generation bump",
    );
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        0
    );
    bump_repo_echo_generation(pair.engine.db(), "pair").unwrap();
    set_inbound_git_sha_kv_only(pair.engine.db(), "pair", &filtered);
    pair.engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
            [&filtered],
        )
        .unwrap();
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(result, Err(SyncError::HistoryBlocked { ref reason, .. }) if reason == "ambiguous_checkpoint"),
        "stale generation-1 filtered receipt on unified cursor must block: {result:?}"
    );
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"ECHO_UNIFIED_STALE_FILTERED_AFTER_BUMP",
            "filtered":filtered,
            "blocked":"ambiguous_checkpoint"
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_null_repo_id_conflict_blocks_scoped_engine() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    pair.engine
        .db()
        .conn()
        .execute(
            "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
         VALUES ('legacy-null', 'orphan.txt', 'content', 'detected', '2020-01-01T00:00:00Z', NULL)",
            [],
        )
        .unwrap();
    let before = pair.snapshot().await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("cycle must finish within bounded time");
    match result {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("persisted conflict row(s) block apply"),
                "expected persisted gate, got {detail:?}"
            );
        }
        other => panic!("NULL repo_id row must block scoped engine, got {other:?}"),
    }
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.remote_sha, before.remote_sha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_unscoped_engine_blocks_on_persisted_conflict() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    let db = Database::new(&pair.db_path).unwrap();
    db.initialize().unwrap();
    db.conn()
        .execute(
            "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
         VALUES ('scoped-row', 'held.txt', 'content', 'detected', '2020-01-01T00:00:00Z', ?1)",
            [&pair.repo_id],
        )
        .unwrap();
    let git = GitClient::new(&pair.bridge).unwrap();
    let engine = SyncEngine::new(
        pair.engine.config().clone(),
        db,
        SvnClient::new(&pair.svn_url, "", ""),
        git,
        Arc::new(make_identity_mapper()),
    );
    let before = pair.snapshot().await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(120), engine.run_sync_cycle())
        .await
        .expect("unscoped cycle must finish within bounded time");
    match result {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("persisted conflict row(s) block apply"),
                "expected persisted gate, got {detail:?}"
            );
        }
        other => panic!("unscoped engine must block on any persisted conflict, got {other:?}"),
    }
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.remote_sha, before.remote_sha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_persisted_gate_blocks_svn_only_with_git_at_handled_tip() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    pair.developer_commit("baseline.txt", "handled tip\n", "Seed handled Git tip");
    git_cli(&pair.developer, &["push", "origin", "main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let handled_remote = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let update = Command::new("svn")
        .args(["update", pair.wc.to_str().unwrap(), "--non-interactive"])
        .status()
        .unwrap();
    assert!(update.success(), "svn update failed");
    pair.engine
        .db()
        .conn()
        .execute(
            "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
         VALUES ('persisted-unrelated', 'unrelated-held.txt', 'content', 'detected', '2020-01-01T00:00:00Z', ?1)",
            [&pair.repo_id],
        )
        .unwrap();
    svn_commit_file(
        &pair.wc,
        "svn-only.txt",
        "SVN-only pending edit\n",
        "SVN-only edit while Git stays at handled tip",
    );
    let before = pair.snapshot().await;
    assert_eq!(before.remote_sha, handled_remote);
    let gated = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("persisted-gate isolation cycle must finish within bounded time");
    match gated {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("persisted conflict row(s) block apply"),
                "expected persisted-row gate refusal, got detail={detail:?}"
            );
        }
        other => panic!(
            "persisted gate must block SVN-only apply when unrelated row remains, got {other:?}"
        ),
    }
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.remote_sha, handled_remote);
    assert_eq!(after.watermark, before.watermark);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case":"RS_C02_PERSISTED_GATE_SVN_ONLY_HANDLED_TIP",
            "handled_remote":handled_remote,
            "svn_unchanged":after.svn_rev == before.svn_rev,
            "remote_unchanged":after.remote_sha == handled_remote,
            "persisted_gate_detail":true
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_legacy_null_conflict_attributed_on_single_repo() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    pair.engine
        .db()
        .conn()
        .execute(
            "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
         VALUES ('legacy-null', 'orphan.txt', 'content', 'detected', '2020-01-01T00:00:00Z', NULL)",
            [],
        )
        .unwrap();
    let before = pair.snapshot().await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("cycle must finish within bounded time");
    match result {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("persisted conflict row(s) block apply"),
                "expected persisted gate, got {detail:?}"
            );
            assert!(
                !detail.contains("unattributed legacy conflict row id(s)"),
                "single-repo database must attribute NULL repo_id before gate, got {detail:?}"
            );
        }
        other => panic!("attributed legacy row must still block its repository, got {other:?}"),
    }
    let repo_id: Option<String> = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT repo_id FROM conflicts WHERE id = 'legacy-null'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(repo_id.as_deref(), Some(pair.repo_id.as_str()));
    let after = pair.snapshot().await;
    assert_eq!(after.svn_rev, before.svn_rev);
    assert_eq!(after.remote_sha, before.remote_sha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_rsc02_ambiguous_null_repo_id_surfaces_row_ids() {
    if !svn_available() {
        return;
    }
    let pair = QualifiedPair::new().await;
    let now = chrono::Utc::now().to_rfc3339();
    pair.engine
        .db()
        .insert_repository(&Repository {
            id: "second-pair".into(),
            name: "second pair".into(),
            svn_url: pair.svn_repo_root.clone(),
            svn_branch: String::new(),
            svn_username: "fixture".into(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: pair.bare.to_string_lossy().to_string(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 5,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 0,
            last_git_sha: String::new(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
    pair.engine
        .db()
        .conn()
        .execute(
            "INSERT INTO conflicts (id, file_path, conflict_type, status, created_at, repo_id)
         VALUES ('legacy-null', 'orphan.txt', 'content', 'detected', '2020-01-01T00:00:00Z', NULL)",
            [],
        )
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        pair.engine.run_sync_cycle(),
    )
    .await
    .expect("cycle must finish within bounded time");
    match result {
        Err(SyncError::UnresolvableConflict { detail, .. }) => {
            assert!(
                detail.contains("id=legacy-null") && detail.contains("path=orphan.txt"),
                "ambiguous NULL row must name id and path for operators, got {detail:?}"
            );
            assert!(
                detail.contains("unattributed legacy conflict row id(s)"),
                "operator detail must use unattributed legacy row id(s) hint, got {detail:?}"
            );
        }
        other => panic!("NULL row with ambiguous ownership must block, got {other:?}"),
    }
}

// #113 uses this existing #62 SVN-origin fixture and the production engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs113_engine_literal_names_rename_delete_repeat_preserve_exact_projection() {
    let pair = QualifiedPair::new_with_repo_id("rs113-literal").await;
    let names = [
        "ordinary.txt",
        "-dash",
        "--username",
        "x@HEAD",
        " space 雪 ",
        "xml&<name>",
        "space name",
        "nested/深@1",
    ];
    let changes: Vec<_> = names
        .iter()
        .map(|name| (*name, Some("literal payload\n")))
        .collect();
    let first = pair.developer_commit_tree(&changes, "#113 literal names");
    git_cli(&pair.developer, &["push", "origin", "HEAD:main"]);
    let before = svn_youngest(&pair.svn_repo_root);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.git_to_svn_count, 1);
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let svn = SvnClient::new(&pair.svn_url, "", "");
    for name in names {
        assert_eq!(
            svn.cat(name, before + 1).await.unwrap(),
            "literal payload\n",
            "{name:?}"
        );
    }
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .1,
        first
    );
    std::fs::create_dir_all(pair.developer.join("renamed")).unwrap();
    git_cli(&pair.developer, &["mv", "--", "space name", "renamed/雪@9"]);
    git_cli(&pair.developer, &["rm", "--", "-dash"]);
    let second = pair.developer_commit_tree(&[], "#113 rename/delete");
    git_cli(&pair.developer, &["push", "origin", "HEAD:main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let after = svn_youngest(&pair.svn_repo_root);
    assert_eq!(after, before + 2);
    assert_eq!(
        svn.cat("renamed/雪@9", after).await.unwrap(),
        "literal payload\n"
    );
    assert!(svn.cat("space name", after).await.is_err());
    assert!(svn.cat("-dash", after).await.is_err());
    let repeated = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (repeated.git_to_svn_count, repeated.svn_to_git_count),
        (0, 0)
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), after);
    // Outbound publication advances the Git cursor; the inbound SVN cursor
    // deliberately remains at its last imported revision (existing contract).
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        (before, second.clone())
    );
    let mapped_revision: i64 = pair.engine.db().conn().query_row("SELECT svn_rev FROM sync_records WHERE repo_id=?1 AND git_sha=?2 AND direction='git_to_svn' AND status='applied'", rusqlite::params![&pair.repo_id, &second], |row| row.get(0)).unwrap();
    assert_eq!(mapped_revision, after);
    let mapped: i64 = pair.engine.db().conn().query_row("SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND git_sha=?2 AND direction='git_to_svn' AND status='applied'", rusqlite::params![&pair.repo_id, &second], |row| row.get(0)).unwrap();
    assert_eq!(mapped, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs113_engine_unsupported_component_preserves_svn_and_applied_checkpoints() {
    let pair = QualifiedPair::new_with_repo_id("rs113-refuse").await;
    let checkpoint = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
    let before = svn_youngest(&pair.svn_repo_root);
    let sha = pair.developer_commit_tree(
        &[
            ("ordinary.txt", Some("must not publish")),
            ("bad:component", Some("refused")),
        ],
        "#113 unsupported component",
    );
    git_cli(&pair.developer, &["push", "origin", "HEAD:main"]);
    let error = pair.engine.run_sync_cycle().await.unwrap_err().to_string();
    assert!(
        error.contains("confined repository-relative path"),
        "{error}"
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before);
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        checkpoint
    );
    let applied: i64 = pair.engine.db().conn().query_row("SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND git_sha=?2 AND direction='git_to_svn' AND status='applied'", rusqlite::params![&pair.repo_id, &sha], |row| row.get(0)).unwrap();
    assert_eq!(applied, 0);
    assert!(SvnClient::new(&pair.svn_url, "", "")
        .cat("ordinary.txt", before)
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs113_engine_encoded_branch_does_not_drop_changes_or_select_decoy() {
    let pair =
        QualifiedPair::new_with_svn_branch("rs113-encoded-branch", "branches/a%40b 雪#?").await;
    let root = SvnClient::new(&pair.svn_repo_root, "", "");
    root.create_branch(
        "a@b 雪#?",
        "branches/a%40b 雪#?",
        "branches",
        svn_youngest(&pair.svn_repo_root),
    )
    .await
    .unwrap();
    let decoy_url = branch_svn_url(&pair.svn_repo_root, "branches/a@b 雪#?");
    let decoy_wc = pair.tmp.path().join("decoy");
    SvnClient::new(&decoy_url, "", "")
        .checkout_head(&decoy_wc)
        .await
        .unwrap();
    let decoy_rev = svn_commit_file(
        &decoy_wc,
        "origin.txt",
        "decoy must remain unchanged\n",
        "different decoy history",
    );
    let inbound = svn_commit_file(
        &pair.wc,
        "origin.txt",
        "literal branch inbound\n",
        "intended literal branch history",
    );
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(
        std::fs::read_to_string(pair.bridge.join("origin.txt")).unwrap(),
        "literal branch inbound\n"
    );
    let sha = get_head_sha(&pair.bridge);
    let mapped: i64 = pair.engine.db().conn().query_row("SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='svn_to_git' AND svn_rev=?2 AND git_sha=?3 AND status='applied'",rusqlite::params![&pair.repo_id,inbound,&sha],|r|r.get(0)).unwrap();
    assert_eq!(mapped, 1);
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        (inbound, sha)
    );
    git_cli(&pair.developer, &["pull", "--ff-only"]);
    let outgoing = pair.developer_commit(
        "outbound.txt",
        "only intended target\n",
        "outbound literal target",
    );
    git_cli(&pair.developer, &["push", "origin", "HEAD:main"]);
    assert_eq!(
        pair.engine.run_sync_cycle().await.unwrap().git_to_svn_count,
        1
    );
    let newest = svn_youngest(&pair.svn_repo_root);
    let intended = SvnClient::new(&pair.svn_url, "", "");
    let decoy = SvnClient::new(&decoy_url, "", "");
    assert_eq!(
        intended.cat("outbound.txt", newest).await.unwrap(),
        "only intended target\n"
    );
    assert_eq!(
        decoy.cat("origin.txt", newest).await.unwrap(),
        "decoy must remain unchanged\n"
    );
    assert!(decoy.cat("outbound.txt", newest).await.is_err());
    assert_eq!(decoy.last_changed_revision().await.unwrap(), decoy_rev);
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .1,
        outgoing
    );
    let repeat = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), newest);
    let held_sha = pair.developer_commit(
        "held.txt",
        "reconcile exact target\n",
        "lost reply on literal branch",
    );
    git_cli(&pair.developer, &["push", "origin", "HEAD:main"]);
    let before_hold = pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap();
    let fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_LOST_REPLY", &pair.repo_id);
    let held = pair.engine.run_sync_cycle().await;
    drop(fault);
    assert!(
        matches!(held, Err(SyncError::SvnCommitHeld { .. })),
        "{held:?}"
    );
    assert_eq!(
        pair.engine.db().get_repo_watermark(&pair.repo_id).unwrap(),
        before_hold
    );
    let after_effect = svn_youngest(&pair.svn_repo_root);
    assert_eq!(after_effect, newest + 1);
    let repo = pair
        .engine
        .db()
        .get_repository(&pair.repo_id)
        .unwrap()
        .unwrap();
    let reconciled =
        reposync_core::auto_reconcile::reconcile_held_external_writes_with_resolved_credentials(
            pair.engine.db(),
            &repo,
            Some(&pair.bridge),
        )
        .await
        .unwrap();
    assert_eq!(reconciled.attempts.len(), 1);
    assert!(reconciled.attempts[0].finalized, "{reconciled:?}");
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .1,
        held_sha
    );
    assert_eq!(
        intended.cat("held.txt", after_effect).await.unwrap(),
        "reconcile exact target\n"
    );
    assert!(decoy.cat("held.txt", after_effect).await.is_err());
    let repeat = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), after_effect);
}

#[path = "team_mode_e2e/svn_content_parity.rs"]
mod svn_content_parity;

#[path = "team_mode_e2e/svn_operations_parity.rs"]
mod svn_operations_parity;

#[path = "team_mode_e2e/lfs_ongoing.rs"]
mod lfs_ongoing;

#[path = "team_mode_e2e/tag_sync.rs"]
mod tag_sync;

#[path = "team_mode_e2e/git_to_svn_named_holds.rs"]
mod git_to_svn_named_holds;
