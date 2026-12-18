//! #427: loopback SVN and a local bare Git remote. No external accounts.
#[path = "fixtures/owned_process_group.rs"]
mod owned_process_group;

use owned_process_group::OwnedProcessGroup;
use reposync_core::{
    config::{AppConfig, IdentityConfig, SvnLayout},
    db::{lineage_checkpoints::record_independently_established_svn_uuid, Database},
    errors::{SvnError, SyncError},
    file_policy::FilePolicy,
    git::GitClient,
    identity::IdentityMapper,
    import::{run_full_import, ImportConfig, ImportRunState},
    models::Repository,
    snapshot::{resolve_snapshot_pin, SnapshotRevision},
    svn::SvnClient,
    sync_engine::SyncEngine,
};
use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn run(at: &Path, program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .current_dir(at)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

type Checkpoint = ((i64, String), String, String, Vec<(i64, String)>);
struct Pair {
    server: Option<OwnedProcessGroup>,
    port: u16,
    svn: SvnClient,
    engine: SyncEngine,
    dir: TempDir,
}

impl Pair {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        run(p, "svnadmin", &["create", "repo"]);
        let uuid = run(p, "svnlook", &["uuid", "repo"]);
        fs::write(
            p.join("repo/conf/svnserve.conf"),
            "[general]\nanon-access = read\nauthz-db = authz\n",
        )
        .unwrap();
        fs::write(p.join("repo/conf/authz"), "[/]\n* = r\n").unwrap();
        let local = reqwest::Url::from_directory_path(p.join("repo"))
            .unwrap()
            .join("trunk")
            .unwrap();
        run(p, "svn", &["mkdir", local.as_str(), "-m", "layout"]);
        run(p, "svn", &["co", local.as_str(), "wc"]);
        let wc = p.join("wc");
        fs::write(wc.join(".gitkeep"), "").unwrap();
        run(&wc, "svn", &["add", ".gitkeep"]);
        run(&wc, "svn", &["ci", "-m", "anchor"]);
        fs::write(wc.join("seed"), "before").unwrap();
        run(&wc, "svn", &["add", "seed"]);
        run(&wc, "svn", &["ci", "-m", "verified baseline"]);
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("svn://127.0.0.1:{port}/repo");
        let svn = SvnClient::new(format!("{url}/trunk"), "", "");
        run(
            p,
            "git",
            &["init", "--bare", "--initial-branch=main", "bare"],
        );
        run(p, "git", &["init", "--initial-branch=main", "bridge"]);
        let bridge = p.join("bridge");
        let bare = p.join("bare");
        run(
            &bridge,
            "git",
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        fs::write(bridge.join(".gitkeep"), "").unwrap();
        run(&bridge, "git", &["add", ".gitkeep"]);
        run(
            &bridge,
            "git",
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "anchor",
            ],
        );
        run(&bridge, "git", &["push", "origin", "main"]);
        let db = Database::new(p.join("db")).unwrap();
        db.initialize().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: "pair".into(),
            name: "pair".into(),
            svn_url: url.clone(),
            svn_branch: "trunk".into(),
            svn_username: "".into(),
            git_provider: "local".into(),
            git_api_url: String::new(),
            git_repo: bare.to_string_lossy().into_owned(),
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
            last_svn_rev: 2,
            last_git_sha: run(&bridge, "git", &["rev-parse", "HEAD"]),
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
        record_independently_established_svn_uuid(&db, "pair", &uuid).unwrap();
        let mut config: AppConfig = toml::from_str(&format!(
            r#"
[daemon]
poll_interval_secs=5
log_level="debug"
data_dir="{}"
[svn]
url="{url}"
username=""
password_env="TEST_SVN"
[github]
repo="test/repo"
token_env="TEST_GIT"
"#,
            p.display()
        ))
        .unwrap();
        config.svn.layout = SvnLayout::Standard;
        config.svn.trunk_path = "trunk".into();
        config.svn.password = Some(String::new());
        config.github.token = Some(String::new());
        let mapper = IdentityMapper::new(&IdentityConfig {
            email_domain: Some("example.com".into()),
            ..Default::default()
        })
        .unwrap();
        let mut engine = SyncEngine::new(
            config,
            db,
            svn.clone(),
            GitClient::new(&bridge).unwrap(),
            Arc::new(mapper),
        );
        engine.set_repo_id("pair".into());
        let mut pair = Self {
            server: None,
            port,
            svn,
            engine,
            dir,
        };
        pair.start();
        assert_eq!(
            pair.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
            1
        );
        assert_eq!(pair.git("bare", &["show", "main:seed"]), "before");
        pair
    }

    fn start(&mut self) {
        assert!(self.server.is_none());
        let mut server = OwnedProcessGroup::spawn(
            Command::new("svnserve")
                .args([
                    "-d",
                    "--foreground",
                    "--listen-host",
                    "127.0.0.1",
                    "--listen-port",
                    &self.port.to_string(),
                    "-r",
                ])
                .arg(self.dir.path()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(server.try_wait().unwrap().is_none() && Instant::now() < deadline);
            std::thread::yield_now();
        }
        self.server = Some(server);
    }

    fn git(&self, repo: &str, args: &[&str]) -> String {
        run(&self.dir.path().join(repo), "git", args)
    }

    #[cfg(debug_assertions)]
    fn damage_log(&self, reply: String) {
        // Preserve the separate --stop-on-copy lineage check; damage every
        // ordinary page and its exact retry, including on engine clones.
        self.svn
            .set_log_test_reply(Some(Arc::new(move |args, actual| {
                if args.contains(&"--stop-on-copy") {
                    actual.to_owned()
                } else {
                    reply.clone()
                }
            })));
    }

    fn commit(&self) {
        let wc = self.dir.path().join("wc");
        fs::write(wc.join("visible"), "public value").unwrap();
        fs::write(wc.join("hidden"), "second value").unwrap();
        run(&wc, "svn", &["add", "visible", "hidden"]);
        run(&wc, "svn", &["ci", "-m", "both paths together"]);
        assert_eq!(run(self.dir.path(), "svnlook", &["youngest", "repo"]), "4");
    }

    fn reply(&self, range: &str) -> String {
        run(
            self.dir.path(),
            "svn",
            &["log", "--xml", "--verbose", "-r", range, self.svn.url()],
        )
    }

    fn state(&self) -> Checkpoint {
        let db = self.engine.db();
        let row = db.get_repository("pair").unwrap().unwrap();
        assert!(row.enabled && row.sync_status != "error_paused");
        let mappings = db
            .conn()
            .prepare(
                "SELECT svn_rev,git_sha FROM sync_records WHERE repo_id='pair' ORDER BY svn_rev",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        (
            db.get_repo_watermark("pair").unwrap(),
            self.git("bridge", &["rev-parse", "HEAD"]),
            self.git("bare", &["rev-parse", "main"]),
            mappings,
        )
    }

    async fn held(&self) {
        let before = self.state();
        let error = self
            .engine
            .run_sync_cycle()
            .await
            .expect_err("incomplete revision was admitted");
        assert!(
            matches!(error, SyncError::SvnError(_)) && !error.is_permanent(),
            "{error}"
        );
        assert!(matches!(
            error,
            SyncError::SvnError(SvnError::IncompleteLogEntry {
                revision: Some(4),
                ..
            })
        ));
        assert_eq!(self.state(), before);
    }

    async fn recovers(&self) {
        assert_eq!(
            self.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
            1
        );
        let after = self.state();
        assert_eq!(after.0, (4, after.2.clone()));
        assert_eq!(
            after
                .3
                .iter()
                .filter(|(r, sha)| *r == 4 && *sha == after.2)
                .count(),
            1
        );
        assert_eq!(self.git("bare", &["show", "main:visible"]), "public value");
        assert_eq!(self.git("bare", &["show", "main:hidden"]), "second value");
        assert_eq!(
            self.git(
                "bare",
                &["log", "--format=%B", "--grep=both paths together", "main"]
            )
            .matches("both paths together")
            .count(),
            1
        );
        assert_eq!(
            self.engine.run_sync_cycle().await.unwrap().svn_to_git_count,
            0
        );
        assert_eq!(after, self.state());
        assert_eq!(run(self.dir.path(), "svnlook", &["youngest", "repo"]), "4");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_restart_retries_once() {
    let mut f = Pair::new().await;
    f.commit();
    f.server = None;
    let before = f.state();
    let e = f.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(e, SyncError::SvnError(SvnError::CommandFailed { .. })) && !e.is_permanent(),
        "{e}"
    );
    assert_eq!(f.state(), before);
    f.start();
    f.recovers().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_path_blocks_entire_revision() {
    let mut f = Pair::new().await;
    f.commit();
    let authz = f.dir.path().join("repo/conf/authz");
    f.server = None;
    fs::write(&authz, "[/]\n* = r\n[/trunk/hidden]\n* =\n").unwrap();
    f.start();
    let xml = f.reply("4");
    assert!(
        xml.contains("/trunk/visible") && !xml.contains("/trunk/hidden") && !xml.contains("<msg"),
        "{xml}"
    );
    f.held().await;
    f.server = None;
    fs::write(&authz, "[/]\n* = r\n").unwrap();
    f.start();
    f.recovers().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_and_snapshot_refuse_missing_message() {
    let mut f = Pair::new().await;
    f.commit();
    f.server = None;
    fs::write(
        f.dir.path().join("repo/conf/authz"),
        "[/]\n* = r\n[/trunk/hidden]\n* =\n",
    )
    .unwrap();
    f.start();
    let p = f.dir.path().join("import");
    let bare = f.dir.path().join("import.git");
    git2::Repository::init_bare(&bare).unwrap();
    let repo = git2::Repository::init(&p).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    repo.remote("origin", bare.to_str().unwrap()).unwrap();
    let db = Database::in_memory().unwrap();
    db.initialize().unwrap();
    let result = run_full_import(
        &f.svn,
        &Arc::new(Mutex::new(GitClient::new(&p).unwrap())),
        f.engine.identity_mapper(),
        &db,
        &FilePolicy::new(0, Vec::new()),
        &ImportConfig {
            committer_name: "fixture".into(),
            committer_email: "fixture@example.test".into(),
            remote_name: "origin".into(),
            branch: "main".into(),
            push_token: None,
            message_prefix: None,
            trunk_path: String::new(),
        },
        ImportRunState {
            progress: Default::default(),
            ws_broadcast: None,
            repo_id: None,
            operation_id: None,
            cancel_signal: None,
        },
    )
    .await;
    let err = result.expect_err("import unexpectedly accepted partial history");
    assert!(
        matches!(
            err.downcast_ref::<SvnError>(),
            Some(SvnError::IncompleteLogEntry {
                revision: Some(4),
                ..
            })
        ),
        "{err:#}"
    );
    // A symbolic HEAD on the unborn main branch is not considered "empty"
    // by every libgit2 version. Check every ref and every object instead.
    for dest in [&p, &bare] {
        assert_eq!(run(dest, "git", &["for-each-ref"]), "");
        assert_eq!(
            run(
                dest,
                "git",
                &["cat-file", "--batch-all-objects", "--batch-check"]
            ),
            ""
        );
    }
    let err = resolve_snapshot_pin(&f.svn, SnapshotRevision::Head)
        .await
        .expect_err("partial ancestry accepted");
    assert!(
        matches!(
            err.downcast_ref::<SvnError>(),
            Some(SvnError::IncompleteLogEntry {
                revision: Some(4),
                ..
            })
        ),
        "{err:#}"
    );
}

// Exercise both identical failed reads, including a cut after the paths
// (a real message can be empty, but the element must be present).
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_log_retries_on_the_next_poll() {
    let f = Pair::new().await;
    f.commit();
    let xml = f.reply("4");
    for damaged in [
        xml[..xml.find("</msg>").unwrap()].to_string(),
        xml.replace("<msg>both paths together</msg>", ""),
    ] {
        f.damage_log(damaged);
        f.held().await;
    }
    f.svn.set_log_test_reply(None);
    f.recovers().await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefix_stops_before_gap_and_tail() {
    let f = Pair::new().await;
    f.commit();
    let wc = f.dir.path().join("wc");
    for message in ["incomplete", "tail"] {
        fs::write(wc.join("seed"), message).unwrap();
        run(&wc, "svn", &["ci", "-m", message]);
    }
    let xml = f.reply("4:6").replace("<msg>incomplete</msg>", "");
    f.damage_log(xml);
    assert_eq!(f.engine.run_sync_cycle().await.unwrap().svn_to_git_count, 1);
    assert_eq!(f.engine.db().get_repo_watermark("pair").unwrap().0, 4);
    assert_eq!(f.git("bare", &["show", "main:seed"]), "before");
    let passed: i64 = f
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE repo_id='pair'
         AND svn_rev>=5 AND action='svn_to_git_no_target'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(passed, 0);
    f.svn.set_log_test_reply(None);
    assert_eq!(f.engine.run_sync_cycle().await.unwrap().svn_to_git_count, 2);
    assert_eq!(f.engine.db().get_repo_watermark("pair").unwrap().0, 6);
    assert_eq!(f.git("bare", &["show", "main:seed"]), "tail");
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_fresh_read_repairs_an_entry_then_reads_the_tail() {
    let f = Pair::new().await;
    f.commit();
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let calls = ranges.clone();
    f.svn.set_log_test_reply(Some(Arc::new(move |args, xml| {
        let range = args[args.iter().position(|a| *a == "-r").unwrap() + 1];
        calls.lock().unwrap().push(range.to_owned());
        if range == "2:4" {
            xml.replace("<msg>verified baseline</msg>", "")
        } else {
            xml.to_owned()
        }
    })));
    let page = f.svn.log(2, 4).await.unwrap();
    assert_eq!(
        page.iter().map(|e| e.revision).collect::<Vec<_>>(),
        [2, 3, 4]
    );
    assert_eq!(page[1].message, "verified baseline");
    assert_eq!(*ranges.lock().unwrap(), ["2:4", "3", "4:4"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_git_change_waits_for_complete_svn_history() {
    let mut f = Pair::new().await;
    f.commit(); // complete prefix
    let wc = f.dir.path().join("wc");
    fs::write(wc.join("visible"), "SVN edit").unwrap();
    fs::write(wc.join("later"), "paired edit").unwrap();
    run(&wc, "svn", &["add", "later"]);
    run(&wc, "svn", &["ci", "-m", "partly hidden"]);
    f.server = None;
    let authz = f.dir.path().join("repo/conf/authz");
    fs::write(&authz, "[/]\n* = r\n[/trunk/later]\n* =\n").unwrap();
    f.start();
    assert!(f.reply("4:5").contains("<msg>both paths together</msg>"));
    let root = f.dir.path();
    run(root, "git", &["clone", "bare", "developer"]);
    fs::write(root.join("developer/seed"), "Git edit").unwrap();
    f.git("developer", &["add", "seed"]);
    f.git(
        "developer",
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "independent change",
        ],
    );
    f.git("developer", &["push", "origin", "main"]);
    let before = f.state();
    let error = f.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::SvnError(SvnError::IncompleteLogEntry {
                revision: Some(5),
                ..
            })
        ),
        "{error}"
    );
    assert_eq!(f.state(), before);
    assert_eq!(run(root, "svnlook", &["youngest", "repo"]), "5");
}

// An empty revision (no changed paths, as left by svndumpfilter or svnsync)
// comes back with <msg> and no <paths>. It is complete: a read that spans it
// must succeed, or a root-URL read would stall on every poll.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_revision_is_complete() {
    let f = Pair::new().await;
    let dump = "SVN-fs-dump-format-version: 2\n\nRevision-number: 4\n\
                Prop-content-length: 57\nContent-length: 57\n\n\
                K 7\nsvn:log\nV 8\nfiltered\nK 10\nsvn:author\nV 1\nz\nPROPS-END\n\n";
    let out = Command::new("svnadmin")
        .current_dir(f.dir.path())
        .args(["load", "-q", "repo"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(dump.as_bytes())?;
            child.wait_with_output()
        })
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let root = f.svn.url().trim_end_matches("/trunk").to_owned();
    let xml = run(
        f.dir.path(),
        "svn",
        &["log", "--xml", "--verbose", "-r", "4", &root],
    );
    assert!(
        xml.contains("<msg>filtered</msg>") && !xml.contains("<paths"),
        "{xml}"
    );
    let entries = SvnClient::new(root, "", "").log(1, 4).await.unwrap();
    let revisions: Vec<_> = entries.iter().map(|e| e.revision).collect();
    assert_eq!(revisions, [1, 2, 3, 4]);
    assert_eq!(entries[3].message, "filtered");
    assert!(entries[3].changed_paths.is_empty());
}
