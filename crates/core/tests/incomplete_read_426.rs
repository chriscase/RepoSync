//! Synthetic local Team-mode repositories for #426. Never run against a remote host.
use reposync_core::{
    config::{AppConfig, IdentityConfig},
    db::Database,
    git::GitClient,
    identity::IdentityMapper,
    svn::SvnClient,
    sync_engine::SyncEngine,
};
use std::{fs, path::Path, process::Command, sync::Arc};

fn run(dir: &Path, program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("NOT RUN: {program}: {e}"));
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn setup() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let url = format!("file://{}", dir.join("svn").display());
    run(dir, "svnadmin", &["create", "svn"]);
    run(dir, "svn", &["checkout", &url, "wc"]);
    fs::write(dir.join("wc/seed"), "seed").unwrap();
    run(dir, "svn", &["add", "wc/seed"]);
    run(dir, "svn", &["commit", "wc", "-m", "Seed"]);
    run(dir, "git", &["init", "--bare", "-b", "main", "origin.git"]);
    run(dir, "git", &["init", "-b", "main", "work"]);
    let git = dir.join("work");
    run(&git, "git", &["config", "user.name", "Alice"]);
    run(&git, "git", &["config", "user.email", "alice@example.com"]);
    run(&git, "git", &["remote", "add", "origin", "../origin.git"]);
    fs::write(git.join("seed"), "seed").unwrap();
    run(&git, "git", &["add", "seed"]);
    run(&git, "git", &["commit", "-m", "Seed"]);
    run(&git, "git", &["push", "-u", "origin", "main"]);
    let db = Database::new(dir.join("db")).unwrap();
    db.initialize().unwrap();
    db.set_state(
        "last_git_hash",
        run(&git, "git", &["rev-parse", "HEAD"]).trim(),
    )
    .unwrap();
    db.set_state("last_svn_rev", "1").unwrap();
    (tmp, url)
}

fn engine(dir: &Path, svn: SvnClient) -> SyncEngine {
    let config: AppConfig = toml::from_str(&format!(
        r#"
[daemon]
data_dir = "{}"
[svn]
url = "{}"
username = ""
password_env = "REPOSYNC_TEST_SVN_PW"
[github]
repo = "test/{}"
token_env = "REPOSYNC_TEST_GH_TOKEN"
"#,
        dir.display(),
        svn.url(),
        dir.file_name().unwrap().to_string_lossy()
    ))
    .unwrap();
    let mapper = IdentityMapper::new(&IdentityConfig {
        email_domain: Some("example.com".into()),
        ..Default::default()
    })
    .unwrap();
    SyncEngine::new(
        config,
        Database::new(dir.join("db")).unwrap(),
        svn,
        GitClient::new(dir.join("work")).unwrap(),
        Arc::new(mapper),
    )
}

fn add_files(dir: &Path, msg: &str) {
    let wc = dir.join("wc");
    fs::write(wc.join("a"), "first\n").unwrap();
    fs::write(wc.join("b"), "second\n").unwrap();
    run(&wc, "svn", &["add", "a", "b"]);
    run(&wc, "svn", &["commit", "-m", msg]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_revert_is_not_an_echo_but_its_source_and_svn_copy_are() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    add_files(dir, "");
    let sync = engine(dir, SvnClient::new(&url, "", ""));
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
    let git = dir.join("work");
    assert_eq!(
        run(&git, "git", &["log", "-1", "--format=%s"]).trim(),
        "[reposync] synced from SVN r2"
    );
    assert_eq!(sync.run_sync_cycle().await.unwrap().git_to_svn_count, 0);
    run(&git, "git", &["revert", "--no-edit", "HEAD"]);
    let revert = run(&git, "git", &["log", "-1", "--format=%B"]);
    assert!(revert.starts_with("Revert \"[reposync] synced from SVN r2\"\n\nThis reverts commit "));
    run(&git, "git", &["push"]);
    assert_eq!(sync.run_sync_cycle().await.unwrap().git_to_svn_count, 1);
    assert_eq!(run(dir, "svn", &["ls", &url]), "seed\n");
    let log = run(dir, "svn", &["log", "-r", "3", &url]);
    assert!(log.contains(revert.trim()));
    assert!(log.contains("[reposync] synced from Git "));
    let repeat = sync.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "3");
    assert_eq!(
        run(
            &dir.join("origin.git"),
            "git",
            &["rev-list", "--count", "main"]
        )
        .trim(),
        "3"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_trailer_and_unrecorded_final_trailer_are_human_work() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    add_files(
        dir,
        "Human\n\n[reposync] synced from Git abcdef12\n\nNot an echo",
    );
    let sync = engine(dir, SvnClient::new(&url, "", ""));
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
    let git = dir.join("work");
    fs::write(git.join("a"), "edited\n").unwrap();
    run(
        &git,
        "git",
        &[
            "commit",
            "-am",
            "Another person\n\n[reposync] synced from SVN r2",
        ],
    );
    // A real receipt exists for this pair and r2, but not for this SHA.
    // Even a matching SHA and revision on a *different* pair cannot suppress it.
    let sha = run(&git, "git", &["rev-parse", "HEAD"]);
    sync.db().conn().execute(
        "INSERT INTO sync_records (id,repo_id,svn_rev,git_sha,direction,status,timestamp,synced_at)
         VALUES ('another','other-pair',2,?1,'svn_to_git','applied','2026-01-01','2026-01-01')",
        [sha.trim()]).unwrap();
    run(&git, "git", &["push"]);
    assert_eq!(sync.run_sync_cycle().await.unwrap().git_to_svn_count, 1);
    assert_eq!(run(dir, "svn", &["cat", &format!("{url}/a")]), "edited\n");
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "3");
}

// Count actual structured warning events without installing a global logger.
#[cfg(debug_assertions)]
#[derive(Clone, Default)]
struct LogWarnings(Arc<std::sync::atomic::AtomicUsize>);
#[cfg(debug_assertions)]
impl tracing::Subscriber for LogWarnings {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        *m.level() == tracing::Level::WARN && m.fields().field("first_paths").is_some()
    }
    fn event(&self, event: &tracing::Event<'_>) {
        if self.enabled(event.metadata()) {
            for name in ["pair", "revision", "missing", "second_paths", "xml"] {
                assert!(event.metadata().fields().field(name).is_some());
            }
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_poll_preserves_cursor_and_refs_then_recovers_exactly_once() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    add_files(dir, "Both files");
    let git = dir.join("work");
    let bare = dir.join("origin.git");
    let original = run(&git, "git", &["rev-parse", "HEAD"]);
    fs::write(dir.join("wc/b"), "later\n").unwrap();
    run(dir, "svn", &["commit", "wc", "-m", "Later"]);
    let xml = run(
        dir,
        "svn",
        &["log", "--verbose", "--xml", "-r", "2:3", &url],
    );
    let no_msg = xml.replace("<msg>Both files</msg>", "");
    let (start, end) = (
        xml.find("<paths>").unwrap() + "<paths>".len(),
        xml.find("</path>").unwrap() + 7,
    );
    let short = format!("{}{}", &xml[..start], &xml[end..]);
    let no_paths = format!(
        "{}{}",
        &xml[..xml.find("<paths>").unwrap()],
        &xml[xml.find("</paths>").unwrap() + 8..]
    );
    let truncated = xml[..end - 1].to_owned();
    let warnings = LogWarnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let mut svn = SvnClient::new(&url, "", "");
    for (first, second, reason) in [
        (&no_msg, &no_msg, "msg"),
        (&no_msg, &no_msg, "msg"),
        (&no_paths, &no_paths, "paths"),
        (&truncated, &truncated, "parse error"),
        (&short, &xml, "paths count mismatch"),
        (&xml, &short, "paths count mismatch"),
    ] {
        svn.set_sync_log_fixture(Some((first.clone(), second.clone())));
        let sync = engine(dir, svn.clone());
        let err = sync.run_sync_cycle().await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        assert!(!err.is_permanent());
        assert_eq!(
            sync.db().get_state("last_svn_rev").unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(sync.db().count_sync_records().unwrap(), 0);
        assert_eq!(run(&git, "git", &["rev-parse", "HEAD"]), original);
        assert_eq!(run(&bare, "git", &["rev-parse", "main"]), original);
    }
    assert_eq!(warnings.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    svn.set_sync_log_fixture(None);
    let sync = engine(dir, svn);
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 2);
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 0);
    assert_eq!(
        sync.db().get_state("last_svn_rev").unwrap().as_deref(),
        Some("3")
    );
    assert_eq!(sync.db().count_sync_records().unwrap(), 2);
    assert_eq!(run(&bare, "git", &["show", "main~1:b"]), "second\n");
    assert_eq!(run(&bare, "git", &["show", "main:a"]), "first\n");
    assert_eq!(run(&bare, "git", &["show", "main:b"]), "later\n");
    assert_eq!(
        run(&bare, "git", &["log", "-1", "--format=%B", "main~1"]).trim(),
        "Both files\n\n[reposync] synced from SVN r2"
    );
}
