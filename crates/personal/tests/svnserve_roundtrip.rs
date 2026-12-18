//! Personal-mode ordinary sync against authenticated loopback svnserve (issue #62 / R01).

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use reposync_core::config::GitProvider;
use reposync_core::db::Database;
use reposync_core::git::github::GitHubClient;
use reposync_core::git::GitClient;
use reposync_core::history_inspect::inspect_personal_history;
use reposync_core::personal_config::{
    CommitFormatConfig, DeveloperConfig, PersonalConfig, PersonalGitHubConfig,
    PersonalOptionsConfig, PersonalSection, PersonalSvnConfig,
};
use reposync_core::svn::SvnClient;
use reposync_personal::commit_format::CommitFormatter;
use reposync_personal::engine::PersonalSyncEngine;
use reposync_personal::git_to_svn::GitToSvnSync;
use reposync_personal::initial_import::{ImportMode, InitialImport};
use tempfile::TempDir;

const CASE_PERSONAL_ROUNDTRIP: &str = "R01_SVNSERVE_PERSONAL_ROUNDTRIP";
const CASE_PERSONAL_BOTH_SIDES: &str = "SVNSERVE_PERSONAL_BOTH_SIDES_HELD";

fn emit_evidence(case: &str, status: &str, detail: serde_json::Value) {
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({
            "case": case,
            "status": status,
            "detail": detail,
        })
    );
}

fn toolchain_available() -> Option<String> {
    for tool in ["svn", "svnadmin", "svnlook", "svnserve", "git"] {
        let ok = Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return Some(tool.to_string());
        }
    }
    None
}

fn write_svnserve_auth(repo_dir: &Path, username: &str, password: &str) {
    let conf_dir = repo_dir.join("conf");
    std::fs::create_dir_all(&conf_dir).unwrap();
    std::fs::write(
        conf_dir.join("svnserve.conf"),
        "[general]\n\
anon-access = none\n\
auth-access = write\n\
password-db = passwd\n\
realm = test\n",
    )
    .unwrap();
    std::fs::write(
        conf_dir.join("passwd"),
        format!("[users]\n{username} = {password}\n"),
    )
    .unwrap();
    let hook = repo_dir.join("hooks/pre-revprop-change");
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn wait_for_svnserve(port: u16) {
    for attempt in 0..40 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25 * (attempt as u64 + 1)));
    }
    panic!("svnserve did not accept connections on port {port}");
}

struct SvnserveDaemon {
    child: Child,
    port: u16,
}

impl SvnserveDaemon {
    fn start(root: &Path) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let port_arg = port.to_string();
        let child = Command::new("svnserve")
            .args([
                "-d",
                "--foreground",
                "-r",
                root.to_str().unwrap(),
                "--listen-host",
                "127.0.0.1",
                "--listen-port",
                port_arg.as_str(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_svnserve(port);
        Self { child, port }
    }

    fn repo_url(&self, name: &str) -> String {
        format!("svn://127.0.0.1:{}/{}", self.port, name)
    }
}

impl Drop for SvnserveDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn svn_checkout(url: &str, wc_path: &Path, username: &str, password: &str) {
    let status = Command::new("svn")
        .args([
            "checkout",
            url,
            wc_path.to_str().unwrap(),
            "--username",
            username,
            "--password",
            password,
            "--non-interactive",
            "--no-auth-cache",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .unwrap();
    assert!(status.success(), "svn checkout failed for {url}");
}

fn svn_commit_file(
    wc_path: &Path,
    filename: &str,
    content: &str,
    message: &str,
    username: &str,
    password: &str,
) -> i64 {
    let file_path = wc_path.join(filename);
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&file_path, content).unwrap();
    let status_output = Command::new("svn")
        .args(["status", file_path.to_str().unwrap()])
        .output()
        .unwrap();
    if String::from_utf8_lossy(&status_output.stdout).contains('?') {
        assert!(Command::new("svn")
            .args(["add", file_path.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc_path.to_str().unwrap(),
            "--username",
            username,
            "--password",
            password,
            "--non-interactive",
            "--no-auth-cache",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Committed revision ")
                .map(|rev| rev.trim_end_matches('.').parse::<i64>().unwrap())
        })
        .expect("committed revision")
}

fn setup_db(path: &Path) -> Database {
    let db = Database::new(path).unwrap();
    db.initialize().unwrap();
    db
}

fn make_config(
    svn_url: &str,
    username: &str,
    password: &str,
    data_dir: &Path,
    api_url: &str,
) -> PersonalConfig {
    PersonalConfig {
        personal: PersonalSection {
            poll_interval_secs: 5,
            log_level: "debug".into(),
            data_dir: data_dir.to_path_buf(),
            status_port: None,
        },
        svn: PersonalSvnConfig {
            url: svn_url.into(),
            username: username.into(),
            password_env: "REPOSYNC_TEST_SVN_PW".into(),
            password: Some(password.into()),
        },
        github: PersonalGitHubConfig {
            api_url: api_url.into(),
            git_base_url: None,
            repo: "test/test-repo".into(),
            token_env: "REPOSYNC_TEST_GH_TOKEN".into(),
            default_branch: "main".into(),
            auto_create: false,
            private: true,
            token: Some("fixture-token".into()),
        },
        developer: DeveloperConfig {
            name: "Test User".into(),
            email: "test@example.com".into(),
            svn_username: username.into(),
        },
        commit_format: CommitFormatConfig::default(),
        options: PersonalOptionsConfig::default(),
        identity: None,
    }
}

#[derive(Clone)]
struct PublishedPr {
    merge: String,
    member: String,
}

struct Provider {
    addr: std::net::SocketAddr,
    pr: Arc<std::sync::Mutex<Option<PublishedPr>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Provider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pr = Arc::new(std::sync::Mutex::new(None::<PublishedPr>));
        let published = pr.clone();
        let worker = std::thread::spawn(move || {
            use std::io::BufRead;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .unwrap()
                    == 0
                {
                    break;
                }
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .split('?')
                    .next()
                    .unwrap();
                let pr = published.lock().unwrap().clone();
                let json = if path.ends_with("/pulls") {
                    let prs:Vec<_> = pr.into_iter().map(|PublishedPr { merge, member }| serde_json::json!({
                        "number":9,"title":"Merged PR","html_url":"local","state":"closed","merged":true,
                        "merge_commit_sha":merge,"head":{"ref":"feature","sha":member},"base":{"ref":"main","sha":merge}
                    })).collect();
                    serde_json::json!(prs)
                } else if path.ends_with("/pulls/9/commits") {
                    serde_json::json!([github_commit(pr.unwrap().member, "Merged pull request")])
                } else if path.contains("/commits/") {
                    let mut commit =
                        serde_json::json!(github_commit(pr.unwrap().merge, "Merged pull request"));
                    commit["parents"] = serde_json::json!([]);
                    commit
                } else {
                    serde_json::json!({})
                };
                let body = json.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        Self {
            addr,
            pr,
            worker: Some(worker),
        }
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.addr).unwrap());
        self.worker.take().unwrap().join().unwrap();
    }
}

fn github_commit(sha: String, message: &str) -> reposync_core::git::github::GitHubCommit {
    use reposync_core::git::github::{GitHubCommit, GitHubCommitDetail, GitHubGitActor};
    GitHubCommit {
        sha,
        commit: GitHubCommitDetail {
            message: message.into(),
            author: GitHubGitActor {
                name: "Test User".into(),
                email: "test@example.com".into(),
                date: None,
            },
            committer: GitHubGitActor {
                name: "Test User".into(),
                email: "test@example.com".into(),
                date: None,
            },
        },
        author: None,
    }
}

fn git_head_sha(repo: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_show_blob(repo: &Path, object: &str, path: &str) -> String {
    let spec = format!("{}:{}", object, path);
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["show", &spec])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git show {} in {}",
        spec,
        repo.display()
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn personal_commit_map_git_sha(db: &Database, direction: &str, git_sha: &str) -> bool {
    db.list_commit_map(50)
        .unwrap()
        .iter()
        .any(|row| row.direction == direction && row.git_sha == git_sha)
}

const FIXTURE_USER: &str = "personal";
const FIXTURE_PASS: &str = "personal-svnserve-secret";

/// A Personal pair after a snapshot import and one quiet cycle: SVN over svnserve, a bare
/// Git remote, and the engine's own clone.
struct PersonalFixture {
    provider: Provider,
    tmp: TempDir,
    _daemon: SvnserveDaemon,
    svn_url: String,
    wc: std::path::PathBuf,
    svn_after_seed: i64,
    git_work: std::path::PathBuf,
    bare: std::path::PathBuf,
    db_path: std::path::PathBuf,
    api_url: String,
    config: PersonalConfig,
    engine: PersonalSyncEngine,
}

async fn personal_fixture() -> PersonalFixture {
    let tmp = TempDir::new().unwrap();
    let svn_root = tmp.path().join("svnserve-root");
    std::fs::create_dir_all(&svn_root).unwrap();
    let _daemon = SvnserveDaemon::start(&svn_root);
    let (user, pass) = (FIXTURE_USER, FIXTURE_PASS);
    let repo_dir = svn_root.join("personal_repo");
    assert!(Command::new("svnadmin")
        .args(["create", repo_dir.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    write_svnserve_auth(&repo_dir, user, pass);
    let svn_url = _daemon.repo_url("personal_repo");
    let wc = tmp.path().join("wc");
    svn_checkout(&svn_url, &wc, user, pass);
    svn_commit_file(&wc, "seed.txt", "personal seed\n", "Seed", user, pass);
    let svn_after_seed = svn_commit_file(&wc, ".gitkeep", "", "Anchor", user, pass);

    let git_work = tmp.path().join("git-repo");
    let bare = tmp.path().join("origin.git");
    git2::Repository::init_bare(&bare).unwrap();
    let git_client = GitClient::init(&git_work).unwrap();
    {
        let repo = git2::Repository::open(&git_work).unwrap();
        repo.remote("origin", bare.to_str().unwrap()).unwrap();
    }
    Command::new("git")
        .args(["-C", git_work.to_str().unwrap(), "checkout", "-b", "main"])
        .status()
        .unwrap();
    let git_client = Arc::new(std::sync::Mutex::new(git_client));

    let db_path = tmp.path().join("personal.db");
    let db = setup_db(&db_path);
    let provider = Provider::start();
    let api_url = format!("http://{}", provider.addr);
    let config = make_config(&svn_url, user, pass, tmp.path(), &api_url);
    let formatter = CommitFormatter::new(&config.commit_format);
    let importer = InitialImport {
        svn_client: &SvnClient::new(&svn_url, user, pass),
        git_client: &git_client,
        github_client: &GitHubClient::new(&api_url, "fixture-token", GitProvider::GitHub),
        db: &db,
        config: &config,
        formatter: &formatter,
    };
    importer
        .import(ImportMode::Snapshot)
        .await
        .expect("snapshot import");

    inspect_personal_history(&db, &git_work, "main", "personal")
        .expect("inspect")
        .expect("admitted");

    let engine = PersonalSyncEngine::new(
        config.clone(),
        Database::new(&db_path).unwrap(),
        SvnClient::new(&svn_url, user, pass),
        GitClient::new(&git_work).unwrap(),
        GitHubClient::new(&api_url, "fixture-token", GitProvider::GitHub),
    );
    engine.run_cycle().await.expect("post-import cycle");

    PersonalFixture {
        provider,
        tmp,
        _daemon,
        svn_url,
        wc,
        svn_after_seed,
        git_work,
        bare,
        db_path,
        api_url,
        config,
        engine,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenario_r01_svnserve_personal_roundtrip() {
    if let Some(missing) = toolchain_available() {
        emit_evidence(
            CASE_PERSONAL_ROUNDTRIP,
            "NOT RUN",
            serde_json::json!({"reason": "missing_tool", "tool": missing}),
        );
        panic!("NOT RUN: missing {missing}");
    }

    let PersonalFixture {
        provider: _provider,
        tmp,
        _daemon,
        svn_url,
        wc,
        svn_after_seed,
        git_work,
        bare: _,
        db_path,
        api_url,
        config,
        engine,
    } = personal_fixture().await;
    let (user, pass) = (FIXTURE_USER, FIXTURE_PASS);

    let svn_personal_rev = svn_commit_file(
        &wc,
        "from_svn_personal.txt",
        "svn leg\n",
        "SVN personal delta",
        user,
        pass,
    );
    let svn_stats = engine.run_cycle().await.expect("SVN→Git personal cycle");
    assert_eq!(svn_stats.svn_to_git_count, 1);
    let db_after_svn = Database::new(&db_path).unwrap();
    let svn_to_git_head = git_head_sha(&git_work);
    assert_eq!(
        git_show_blob(&git_work, &svn_to_git_head, "from_svn_personal.txt"),
        "svn leg\n"
    );
    let svn_to_git_map = db_after_svn
        .list_commit_map(20)
        .unwrap()
        .into_iter()
        .find(|row| row.direction == "svn_to_git" && row.svn_rev == svn_personal_rev)
        .expect("svn_to_git commit_map row")
        .git_sha;
    assert_eq!(svn_to_git_map, svn_to_git_head);

    std::fs::write(git_work.join("from_git_personal.txt"), "git leg\n").unwrap();
    let git_client = GitClient::new(&git_work).unwrap();
    let git_sha = git_client
        .commit(
            "Git personal delta",
            "Test User",
            "test@example.com",
            "Test User",
            "test@example.com",
        )
        .unwrap()
        .to_string();
    git_client.push("origin", "main").unwrap();

    let svn_wc = tmp.path().join("svn-wc");
    svn_checkout(&svn_url, &svn_wc, user, pass);
    let svn_wc_path = svn_wc.clone();
    let db_arc = Arc::new(Database::new(&db_path).unwrap());
    let syncer = GitToSvnSync::new(
        SvnClient::new(&svn_url, user, pass),
        GitHubClient::new(&api_url, "fixture-token", GitProvider::GitHub),
        db_arc.clone(),
        &config,
        svn_wc,
        git_work.clone(),
    );
    let svn_rev = syncer
        .replay_commit(
            &github_commit(git_sha.clone(), "Git personal delta"),
            9,
            "feature/personal",
        )
        .await
        .expect("git→svn replay");
    assert!(svn_rev > svn_after_seed);
    assert!(
        personal_commit_map_git_sha(&db_arc, "git_to_svn", &git_sha),
        "git_to_svn commit_map must record the replayed SHA directly"
    );
    assert_eq!(
        std::fs::read_to_string(svn_wc_path.join("from_git_personal.txt")).unwrap(),
        "git leg\n"
    );
    assert_eq!(
        git_show_blob(&git_work, &git_sha, "from_git_personal.txt"),
        "git leg\n"
    );

    emit_evidence(
        CASE_PERSONAL_ROUNDTRIP,
        "PASS",
        serde_json::json!({
            "mode": "personal",
            "svn_url_scheme": "svn",
            "svn_to_git_count": svn_stats.svn_to_git_count,
            "git_to_svn_rev": svn_rev,
            "git_sha": git_sha,
            "git_head_after": git_head_sha(&git_work),
            "svn_to_git_tree_checked": true,
            "git_to_svn_tree_checked": true,
            "commit_map_checked": true,
        }),
    );
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Other Developer",
            "-c",
            "user.email=other@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[cfg(debug_assertions)]
use reposync_personal::reconcile::Fault;
use reposync_personal::reconcile::{run_offline, Choice, Reconciler};

impl PersonalFixture {
    async fn simultaneous(svn_path: &str, git_path: &str) -> (Self, String, i64) {
        Self::simultaneous_with_pr(svn_path, git_path, false).await
    }

    async fn simultaneous_with_pr(
        svn_path: &str,
        git_path: &str,
        merge_commit: bool,
    ) -> (Self, String, i64) {
        if let Some(tool) = toolchain_available() {
            emit_evidence(
                CASE_PERSONAL_BOTH_SIDES,
                "NOT RUN",
                serde_json::json!({"missing":tool}),
            );
            panic!("NOT RUN: missing {tool}");
        }
        let fx = personal_fixture().await;
        drop(reposync_core::data_dir::acquire(&fx.config.personal.data_dir).unwrap());
        let other = fx.tmp.path().join("other");
        git_in(
            fx.tmp.path(),
            &[
                "clone",
                "-q",
                "-b",
                "main",
                fx.bare.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        if merge_commit {
            git_in(&other, &["switch", "-qc", "feature"]);
        }
        std::fs::write(other.join(git_path), "changed in Git\n").unwrap();
        git_in(&other, &["add", "-A"]);
        git_in(&other, &["commit", "-qm", "Merged pull request"]);
        let member = git_in(&other, &["rev-parse", "HEAD"]);
        if merge_commit {
            git_in(&other, &["switch", "-q", "main"]);
            git_in(
                &other,
                &["merge", "-q", "--no-ff", "feature", "-m", "Merge PR"],
            );
        }
        git_in(&other, &["push", "-q", "origin", "main"]);
        let merged = git_in(&other, &["rev-parse", "HEAD"]);
        *fx.provider.pr.lock().unwrap() = Some(PublishedPr {
            merge: merged.clone(),
            member,
        });
        let rev = svn_commit_file(
            &fx.wc,
            svn_path,
            "changed in SVN\n",
            "SVN edit",
            FIXTURE_USER,
            FIXTURE_PASS,
        );
        (fx, merged, rev)
    }

    fn svnlook(&self, cmd: &str, args: &[&str]) -> String {
        let out = Command::new("svnlook")
            .arg(cmd)
            .arg(self.tmp.path().join("svnserve-root/personal_repo"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        String::from_utf8(out.stdout).unwrap()
    }
    fn youngest(&self) -> i64 {
        self.svnlook("youngest", &[]).trim().parse().unwrap()
    }
    fn tip(&self) -> String {
        git_in(&self.bare, &["rev-parse", "main"])
    }
    fn db(&self) -> Database {
        Database::new(&self.db_path).unwrap()
    }
    fn svn(&self) -> SvnClient {
        SvnClient::new(&self.svn_url, FIXTURE_USER, FIXTURE_PASS)
    }
    async fn quiet(&self) {
        let head = self.tip();
        let rev = self.youngest();
        let stats = self.engine.run_cycle().await.unwrap();
        assert_eq!(
            (
                stats.svn_to_git_count,
                stats.git_to_svn_count,
                stats.prs_processed
            ),
            (0, 0, 0)
        );
        assert_eq!((self.tip(), self.youngest()), (head, rev));
        assert!(self
            .db()
            .active_personal_git_push_operation()
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn personal_disjoint_changes_rebuild_then_replay_the_pr_once() {
    let (fx, merged, rev) = PersonalFixture::simultaneous("svn.txt", "git.txt").await;
    let next = svn_commit_file(
        &fx.wc,
        "more.txt",
        "second SVN change",
        "another revision",
        FIXTURE_USER,
        FIXTURE_PASS,
    );
    let stats = fx.engine.run_cycle().await.unwrap();
    assert_eq!(
        (
            stats.svn_to_git_count,
            stats.git_to_svn_count,
            stats.prs_processed
        ),
        (2, 1, 1)
    );
    assert_eq!(git_in(&fx.bare, &["rev-parse", "main^^"]), merged);
    assert_eq!(fx.youngest(), next + 1);
    assert!(fx
        .svnlook("log", &["-r", &(next + 1).to_string()])
        .contains("Merged pull request"));
    for (path, text) in [
        ("svn.txt", "changed in SVN\n"),
        ("more.txt", "second SVN change"),
        ("git.txt", "changed in Git\n"),
    ] {
        assert_eq!(git_show_blob(&fx.bare, "main", path), text);
        assert_eq!(fx.svnlook("cat", &[path]), text);
    }
    let rows = fx.db().list_commit_map(10).unwrap();
    for (r, sha, dir) in [
        (rev, git_in(&fx.bare, &["rev-parse", "main^"]), "svn_to_git"),
        (next, fx.tip(), "svn_to_git"),
        (next + 1, merged, "git_to_svn"),
    ] {
        assert_eq!(
            rows.iter()
                .filter(|m| m.svn_rev == r && m.git_sha == sha && m.direction == dir)
                .count(),
            1
        );
    }
    fx.quiet().await;
    emit_evidence(
        CASE_PERSONAL_BOTH_SIDES,
        "PASS",
        serde_json::json!({"disjoint":"reconciled","svn_revisions":2,"pr_revisions":1}),
    );
}

fn snapshot(db: &Database) -> Vec<String> {
    let conn = db.conn();
    let tables = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut values = Vec::new();
    for table in tables {
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let count = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            values.push(format!(
                "{table} {:?}",
                (0..count)
                    .map(|i| row.get_ref(i).unwrap())
                    .collect::<Vec<_>>()
            ));
        }
    }
    values
}

// Ordinary startup registers one fenced writer per process, as in the shipped
// CLI. Keep the short offline write sessions from separate test pairs exclusive.
static OFFLINE_WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

enum Publication {
    Complete,
    #[cfg(debug_assertions)]
    StopAfter(Fault),
}

async fn resolution(choice: Choice, expected: &str, publication: Publication) {
    let (fx, merged, rev) = PersonalFixture::simultaneous("seed.txt", "seed.txt").await;
    let e = fx.engine.run_cycle().await.unwrap_err();
    assert!(format!("{e:#}").contains("personal reconcile"), "{e:#}");
    let db = fx.db();
    let rows = db.list_conflicts(Some("detected"), 10).unwrap();
    assert_eq!(rows.len(), 1);
    let conflict = &rows[0];
    assert_eq!(
        conflict.repo_id.as_deref(),
        Some(reposync_core::db::personal_scope::PERSONAL_SCOPE_KEY)
    );
    assert_eq!(conflict.file_path, "seed.txt");
    assert_eq!(conflict.svn_rev, Some(rev));
    assert_eq!(conflict.git_sha.as_ref(), Some(&merged));
    assert_eq!(conflict.git_content.as_deref(), Some("changed in Git\n"));
    assert_eq!(conflict.svn_content.as_deref(), Some("changed in SVN\n"));
    assert_eq!(fx.svnlook("cat", &["seed.txt"]), "changed in SVN\n");
    let before = snapshot(&db);
    assert!(run_offline(&fx.config, None)
        .await
        .unwrap()
        .contains("Overlap  seed.txt"));
    assert_eq!(snapshot(&db), before);
    assert_eq!(fx.tip(), merged);
    assert_eq!(fx.youngest(), rev);
    let write_svn = choice != Choice::Svn;
    match publication {
        #[cfg(debug_assertions)]
        Publication::StopAfter(fault) => {
            let svn = fx.svn();
            let git = GitClient::new(&fx.git_work).unwrap();
            let e = Reconciler::new(&db, &fx.config, &svn, &git)
                .with_fault(fault)
                .apply(choice)
                .await
                .unwrap_err();
            assert!(format!("{e:#}").contains("injected stop"), "{e:#}");
            match fault {
                Fault::AfterSvn => assert_eq!((fx.youngest(), fx.tip()), (rev + 1, merged.clone())),
                Fault::AfterGit => {
                    assert_eq!(fx.youngest(), rev);
                    assert_ne!(fx.tip(), merged);
                }
            }
            let restarted = PersonalSyncEngine::new(
                fx.config.clone(),
                fx.db(),
                fx.svn(),
                GitClient::new(&fx.git_work).unwrap(),
                GitHubClient::new(&fx.api_url, "fixture-token", GitProvider::GitHub),
            );
            restarted.run_cycle().await.unwrap();
        }
        Publication::Complete => {
            let _writer = OFFLINE_WRITER.lock().await;
            run_offline(&fx.config, Some(choice)).await.unwrap();
        }
    }
    assert_eq!(fx.youngest(), rev + i64::from(write_svn));
    if write_svn {
        assert!(fx.svnlook("log", &[]).contains("RepoSync-Operation:"));
    }
    assert_eq!(fx.svnlook("cat", &["seed.txt"]), expected);
    assert_eq!(git_show_blob(&fx.bare, "main", "seed.txt"), expected);
    assert_eq!(git_in(&fx.bare, &["rev-parse", "main^"]), merged);
    assert!(db.list_conflicts(Some("detected"), 10).unwrap().is_empty());
    assert!(personal_commit_map_git_sha(&db, "git_to_svn", &merged));
    fx.quiet().await;
    emit_evidence(
        CASE_PERSONAL_BOTH_SIDES,
        "PASS",
        serde_json::json!({"same_file":"resolved","preview":"read_only"}),
    );
}

#[tokio::test]
async fn personal_accept_svn() {
    resolution(Choice::Svn, "changed in SVN\n", Publication::Complete).await;
}
#[tokio::test]
async fn personal_accept_git() {
    resolution(Choice::Git, "changed in Git\n", Publication::Complete).await;
}

#[tokio::test]
async fn personal_resolved_merge_is_visible_to_ordinary_pr_replay() {
    let (fx, merged, rev) =
        PersonalFixture::simultaneous_with_pr("seed.txt", "seed.txt", true).await;
    fx.engine.run_cycle().await.unwrap_err();
    {
        let _writer = OFFLINE_WRITER.lock().await;
        run_offline(&fx.config, Some(Choice::Svn)).await.unwrap();
    }
    let db = fx.db();
    let member = git_in(&fx.bare, &["rev-parse", "main^^2"]);
    assert_ne!(merged, member);
    assert!(db.is_personal_pr_synced(&merged).unwrap());
    let receipts = db.list_pr_syncs(10).unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].merge_sha, merged);
    assert_eq!(receipts[0].pr_number, 9);

    // Simulate the receipt visibility of an earlier binary.
    db.delete_kv_state(&format!("personal_reconcile_v1:landed:{merged}"))
        .unwrap();
    fx.quiet().await;
    assert_eq!(fx.youngest(), rev);
    assert_eq!(fx.svnlook("cat", &["seed.txt"]), "changed in SVN\n");
    assert_eq!(
        git_show_blob(&fx.bare, "main", "seed.txt"),
        "changed in SVN\n"
    );
}
#[tokio::test]
async fn personal_manual_content() {
    resolution(
        Choice::Content(b"result".to_vec()),
        "result",
        Publication::Complete,
    )
    .await;
}
#[cfg(debug_assertions)]
#[tokio::test]
async fn personal_resume_after_svn_publication() {
    resolution(
        Choice::Content(b"result".to_vec()),
        "result",
        Publication::StopAfter(Fault::AfterSvn),
    )
    .await;
}
#[cfg(debug_assertions)]
#[tokio::test]
async fn personal_resume_after_git_publication() {
    resolution(
        Choice::Git,
        "changed in Git\n",
        Publication::StopAfter(Fault::AfterGit),
    )
    .await;
}

#[tokio::test]
async fn personal_refuses_drift_since_preview() {
    for move_git in [false, true] {
        let (fx, _, _) = PersonalFixture::simultaneous("seed.txt", "seed.txt").await;
        fx.engine.run_cycle().await.unwrap_err();
        let (db, svn, git) = (fx.db(), fx.svn(), GitClient::new(&fx.git_work).unwrap());
        let reconcile = Reconciler::new(&db, &fx.config, &svn, &git);
        reconcile.preview().await.unwrap();
        if move_git {
            let other = fx.tmp.path().join("other");
            git_in(&other, &["commit", "--allow-empty", "-qm", "new Git tip"]);
            git_in(&other, &["push", "origin", "main"]);
        } else {
            svn_commit_file(
                &fx.wc,
                "new",
                "new",
                "later SVN change",
                FIXTURE_USER,
                FIXTURE_PASS,
            );
        }
        let before = (fx.tip(), fx.youngest());
        let error = reconcile.apply(Choice::Svn).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("moved since preview"),
            "{error:#}"
        );
        assert_eq!((fx.tip(), fx.youngest()), before);
        assert_eq!(db.list_conflicts(Some("detected"), 10).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn personal_property_change_remains_held() {
    let (fx, merged, _) = PersonalFixture::simultaneous("other.txt", "git.txt").await;
    assert!(Command::new("svn")
        .current_dir(&fx.wc)
        .args(["propset", "custom:note", "value", "seed.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("svn")
        .current_dir(&fx.wc)
        .args([
            "commit",
            "-m",
            "property",
            "--username",
            FIXTURE_USER,
            "--password",
            FIXTURE_PASS,
            "--non-interactive"
        ])
        .status()
        .unwrap()
        .success());
    let rev = fx.youngest();
    fx.engine.run_cycle().await.unwrap_err();
    let (db, svn, git) = (fx.db(), fx.svn(), GitClient::new(&fx.git_work).unwrap());
    let reconcile = Reconciler::new(&db, &fx.config, &svn, &git);
    let preview = reconcile.preview().await.unwrap();
    assert!(
        preview.contains("unsupported") && preview.contains("seed.txt"),
        "{preview}"
    );
    assert!(reconcile.apply(Choice::Git).await.is_err());
    assert_eq!((fx.tip(), fx.youngest()), (merged, rev));
}

#[tokio::test]
async fn personal_held_pair_refuses_preview_and_apply_with_daemon_lock() {
    let (fx, merged, rev) = PersonalFixture::simultaneous("seed.txt", "seed.txt").await;
    fx.engine.run_cycle().await.unwrap_err();
    let _writer = OFFLINE_WRITER.lock().await;
    let _owner = Database::open_personal_writer(&fx.config.personal.data_dir).unwrap();
    let before = snapshot(&fx.db());
    for choice in [None, Some(Choice::Git)] {
        let error = run_offline(&fx.config, choice).await.unwrap_err();
        assert!(format!("{error:#}").contains("holds the lock"), "{error:#}");
    }
    assert_eq!(snapshot(&fx.db()), before);
    assert_eq!((fx.tip(), fx.youngest()), (merged, rev));
}

#[tokio::test]
async fn personal_adopts_a_pre_upgrade_refused_push_with_unpublished_history() {
    use reposync_personal::svn_to_git::SvnToGitSync;
    let (fx, merged, rev) = PersonalFixture::simultaneous("svn.txt", "git.txt").await;
    let db = Arc::new(fx.db());
    inspect_personal_history(&db, &fx.git_work, "main", "personal").unwrap();
    let git = Arc::new(std::sync::Mutex::new(GitClient::new(&fx.git_work).unwrap()));
    let syncer = SvnToGitSync::new(fx.svn(), git.clone(), db.clone(), fx.config.clone());
    syncer
        .sync()
        .await
        .expect_err("journal before replaying the Git advance");
    // Reproduce the stored outcome of the earlier worker against an actual
    // non-fast-forward rejection, followed by the old history gate.
    let op = db.active_personal_git_push_operation().unwrap().unwrap();
    let refusal = git.lock().unwrap().push("origin", "main").unwrap_err();
    db.hold_svn_to_git_reconciliation(
        &op.repo_id,
        &op.id,
        &format!("git push failed after intent was recorded: {refusal}"),
    )
    .unwrap();
    let history = inspect_personal_history(&db, &fx.git_work, "main", &op.repo_id).unwrap_err();
    assert!(history.to_string().contains("unpublished_local_history"));
    let stats = fx.engine.run_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 1));
    assert_eq!(fx.youngest(), rev + 1);
    assert_eq!(git_in(&fx.bare, &["rev-parse", "main^"]), merged);
    assert_eq!(fx.svnlook("cat", &["git.txt"]), "changed in Git\n");
    fx.quiet().await;
}

#[tokio::test]
async fn personal_direct_commit_cannot_be_published_to_svn_by_accept() {
    let (fx, merged, rev) = PersonalFixture::simultaneous("seed.txt", "seed.txt").await;
    *fx.provider.pr.lock().unwrap() = None;
    fx.engine.run_cycle().await.unwrap_err();
    let (db, svn, git) = (fx.db(), fx.svn(), GitClient::new(&fx.git_work).unwrap());
    let reconcile = Reconciler::new(&db, &fx.config, &svn, &git);
    let error = reconcile.apply(Choice::Git).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("merged PR discovery"),
        "{error:#}"
    );
    assert_eq!((fx.tip(), fx.youngest()), (merged, rev));
}
