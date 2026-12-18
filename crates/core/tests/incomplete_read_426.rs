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
async fn embedded_trailers_are_human_work() {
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
            "Another person\n\n[reposync] synced from SVN r2\n\nquoted, not a trailer",
        ],
    );
    run(&git, "git", &["push"]);
    assert_eq!(sync.run_sync_cycle().await.unwrap().git_to_svn_count, 1);
    assert_eq!(run(dir, "svn", &["cat", &format!("{url}/a")]), "edited\n");
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "3");
}

// 90-day retention prunes sync_records. The tool's own Git copy must still be
// recognised by its trailer and never be sent back to SVN, even after the Git
// cursor is reset behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pruned_receipt_does_not_replay_the_tools_own_git_copy() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    let git = dir.join("work");
    let seed = run(&git, "git", &["rev-parse", "HEAD"]);
    add_files(dir, "Both files");
    let sync = engine(dir, SvnClient::new(&url, "", ""));
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
    sync.db()
        .conn()
        .execute("DELETE FROM sync_records", [])
        .unwrap();
    sync.db().set_state("last_git_hash", seed.trim()).unwrap();
    let repeat = sync.run_sync_cycle().await.unwrap();
    assert_eq!((repeat.svn_to_git_count, repeat.git_to_svn_count), (0, 0));
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "2");
}

// Commits written by a Team import end in the import trailer block. After a Git
// cursor reset they are the tool's own work too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_trailer_block_is_the_tools_own_work() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    let git = dir.join("work");
    fs::write(git.join("imported"), "from an import\n").unwrap();
    run(&git, "git", &["add", "imported"]);
    run(
        &git,
        "git",
        &[
            "commit",
            "-m",
            "Seed\n\n[reposync] imported from SVN r1\nSVN-Author: alice\nSVN-Date: 2026-01-01T00:00:00.000000Z",
        ],
    );
    run(&git, "git", &["push"]);
    let sync = engine(dir, SvnClient::new(&url, "", ""));
    let stats = sync.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "1");
}

// An empty revision (svndumpfilter, svnsync) reads with <msg> and no <paths>.
// It is complete and must not hold the pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_revision_does_not_hold_the_pair() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    let dump = "SVN-fs-dump-format-version: 2\n\nRevision-number: 2\n\
                Prop-content-length: 57\nContent-length: 57\n\n\
                K 7\nsvn:log\nV 8\nfiltered\nK 10\nsvn:author\nV 1\nz\nPROPS-END\n\n";
    let mut child = std::process::Command::new("svnadmin")
        .current_dir(dir)
        .args(["load", "-q", "svn"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), dump.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    let xml = run(dir, "svn", &["log", "--xml", "--verbose", "-r", "2", &url]);
    assert!(
        xml.contains("<msg>filtered</msg>") && !xml.contains("<paths"),
        "{xml}"
    );
    add_files(dir, "After the gap");
    let sync = engine(dir, SvnClient::new(&url, "", ""));
    sync.run_sync_cycle().await.unwrap();
    assert_eq!(
        sync.db().get_state("last_svn_rev").unwrap().as_deref(),
        Some("3")
    );
    assert_eq!(
        run(&dir.join("origin.git"), "git", &["show", "main:a"]),
        "first\n"
    );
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
    let truncated = xml[..end - 1].to_owned();
    let warnings = LogWarnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let mut svn = SvnClient::new(&url, "", "");
    // The second reply answers the one-revision re-read of r2. A re-read that
    // is itself incomplete, or is not exactly that one revision, rescues nothing.
    for (first, second, reason) in [
        (&no_msg, &no_msg, "msg"),
        (&no_msg, &no_msg, "msg"),
        (&truncated, &truncated, "parse error"),
        (&no_msg, &short, "msg"),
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

// One exact re-read of the faulting revision repairs it. The range after it is
// left for the next poll, and each revision is applied once.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_reread_repairs_only_the_faulting_revision() {
    let (tmp, url) = setup();
    let dir = tmp.path();
    add_files(dir, "Both files");
    fs::write(dir.join("wc/b"), "later\n").unwrap();
    run(dir, "svn", &["commit", "wc", "-m", "Later"]);
    let range = run(
        dir,
        "svn",
        &["log", "--verbose", "--xml", "-r", "2:3", &url],
    );
    let only_r2 = run(dir, "svn", &["log", "--verbose", "--xml", "-r", "2", &url]);
    let mut svn = SvnClient::new(&url, "", "");
    svn.set_sync_log_fixture(Some((range.replace("<msg>Both files</msg>", ""), only_r2)));
    // A Git change waiting while only part of the SVN range is known must not
    // be checked or applied against revisions this cycle never read.
    // Pushed from another clone, so the engine's mirror is behind origin and
    // the partial cycle must still pull before it commits SVN -> Git.
    run(dir, "git", &["clone", "-q", "origin.git", "other"]);
    let other = dir.join("other");
    run(&other, "git", &["config", "user.name", "Bob"]);
    run(&other, "git", &["config", "user.email", "bob@example.com"]);
    fs::write(other.join("c"), "from git\n").unwrap();
    run(&other, "git", &["add", "c"]);
    run(&other, "git", &["commit", "-qm", "From Git"]);
    run(&other, "git", &["push", "-q"]);
    let sync = engine(dir, svn.clone());
    let partial = sync.run_sync_cycle().await.unwrap();
    assert_eq!((partial.svn_to_git_count, partial.git_to_svn_count), (1, 0));
    assert_eq!(
        sync.db().get_state("last_svn_rev").unwrap().as_deref(),
        Some("2")
    );
    assert_eq!(run(dir, "svnlook", &["youngest", "svn"]).trim(), "3");
    svn.set_sync_log_fixture(None);
    let sync = engine(dir, svn);
    let whole = sync.run_sync_cycle().await.unwrap();
    assert_eq!((whole.svn_to_git_count, whole.git_to_svn_count), (1, 1));
    assert_eq!(run(dir, "svn", &["cat", &format!("{url}/c")]), "from git\n");
    assert_eq!(sync.run_sync_cycle().await.unwrap().svn_to_git_count, 0);
    assert_eq!(
        sync.db().get_state("last_svn_rev").unwrap().as_deref(),
        Some("3")
    );
    assert_eq!(sync.db().count_sync_records().unwrap(), 3);
    assert_eq!(
        run(&dir.join("origin.git"), "git", &["show", "main:b"]),
        "later\n"
    );
}
