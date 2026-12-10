//! The real daemon binary, stopped the way `docker stop` and `systemctl stop`
//! stop it (SIGTERM) and the way a crash stops it (SIGKILL).
//!
//! A clean stop must release the durable writer lease well inside the ten
//! seconds Docker waits before SIGKILL. An unclean stop leaves the lease; the
//! next start takes it over when the recorded holder provably no longer
//! exists, and refuses while it may.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

/// A clean stop of an idle daemon takes milliseconds. The limit leaves room
/// for a loaded machine and still proves the stop fits inside the ten seconds
/// Docker waits before SIGKILL.
const STOP_LIMIT: Duration = Duration::from_secs(8);

struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Site {
    root: tempfile::TempDir,
    config: PathBuf,
}

fn site() -> Site {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let config = root.path().join("config.toml");
    // No registered repository: the scheduler has nothing to contact. Port 0:
    // the kernel picks a free port at bind, and nothing here connects to it.
    std::fs::write(
        &config,
        format!(
            r#"[daemon]
poll_interval_secs = 3600
log_level = "info"
data_dir = "{data}"

[svn]
url = "file://{root}/no-such-svn"
username = "svc"
password_env = "REPOSYNC_SVN_PASSWORD"

[github]
provider = "gitea"
api_url = "http://127.0.0.1:9/api/v1"
git_base_url = "http://127.0.0.1:9"
repo = "lab/none"
token_env = "REPOSYNC_GITHUB_TOKEN"
default_branch = "main"

[identity]
email_domain = "lab.invalid"

[web]
listen = "127.0.0.1:0"
session_secret_env = "REPOSYNC_SESSION_SECRET"
auth_mode = "simple"
admin_password_env = "REPOSYNC_ADMIN_PASSWORD"

[sync]
mode = "direct"
"#,
            data = data.display(),
            root = root.path().display(),
        ),
    )
    .unwrap();
    Site { root, config }
}

impl Site {
    fn db(&self) -> PathBuf {
        self.root.path().join("data/reposync.db")
    }

    fn log(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn start(&self, log: &str) -> Owned {
        let out = std::fs::File::create(self.log(log)).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_reposync-daemon"));
        command
            .arg("--config")
            .arg(&self.config)
            .current_dir(self.root.path())
            .env("REPOSYNC_SVN_PASSWORD", "svn-fixture-value")
            .env("REPOSYNC_GITHUB_TOKEN", "git-fixture-value")
            .env(
                "REPOSYNC_SESSION_SECRET",
                "0123456789abcdef0123456789abcdef",
            )
            .env("REPOSYNC_ADMIN_PASSWORD", "admin-fixture-value")
            .env("NO_COLOR", "1")
            .env_remove("REPOSYNC_FENCE_HOST")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        for proxy in [
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "https_proxy",
            "http_proxy",
            "all_proxy",
        ] {
            command.env_remove(proxy);
        }
        Owned(command.spawn().unwrap())
    }

    fn fence_rows(&self) -> Vec<(String, String)> {
        let conn =
            Connection::open_with_flags(self.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        let mut query = conn
            .prepare(
                "SELECT key,value FROM kv_state WHERE key LIKE 'writer_fence_v1:%' ORDER BY key",
            )
            .unwrap();
        let rows = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    fn lease(&self) -> Option<serde_json::Value> {
        self.fence_rows()
            .into_iter()
            .find(|(key, _)| key == "writer_fence_v1:lease")
            .map(|(_, value)| serde_json::from_str(&value).unwrap())
    }

    fn log_text(&self, name: &str) -> String {
        String::from_utf8_lossy(&std::fs::read(self.log(name)).unwrap_or_default()).into_owned()
    }

    /// The daemon holds the lease and is serving (its last startup step).
    fn wait_serving(&self, daemon: &mut Owned, log: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = daemon.0.try_wait().unwrap() {
                panic!("daemon exited early: {status}\n{}", self.log_text(log));
            }
            if self.log_text(log).contains("starting web server")
                && self.db().exists()
                && self
                    .lease()
                    .is_some_and(|lease| lease["holder_pid"] == daemon.0.id())
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not start:\n{}",
                self.log_text(log)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn signal(child: &Child, signal: libc::c_int) {
    // SAFETY: the PID is a child this test owns and has not reaped.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, tail) = stat.rsplit_once(')').unwrap();
    tail.split_ascii_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}

/// Point the lease that a killed daemon left behind at another PID, as if that
/// PID number had been handed to another process since.
fn rename_holder(db: &Path, pid: u32, recorded_start: Option<u64>) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "UPDATE kv_state SET value=json_set(value,'$.holder_pid',?1)
         WHERE key IN ('writer_fence_v1:lease','writer_fence_v1:holder_start')",
        [pid],
    )
    .unwrap();
    if let Some(start) = recorded_start {
        conn.execute(
            "UPDATE kv_state SET value=json_set(value,'$.start_ticks',?1)
             WHERE key='writer_fence_v1:holder_start'",
            [start as i64],
        )
        .unwrap();
    }
    // The strict native record names the killed daemon's PID. A takeover
    // refuses evidence that no longer matches its lease, which is not the
    // subject here.
    conn.execute(
        "DELETE FROM kv_state WHERE key='writer_fence_v1:native'",
        [],
    )
    .unwrap();
}

#[test]
fn sigterm_releases_the_data_directory_well_inside_the_docker_stop_timeout() {
    let site = site();
    let mut daemon = site.start("first.log");
    site.wait_serving(&mut daemon, "first.log");
    let rows = site.fence_rows();
    assert!(
        rows.iter()
            .any(|(key, _)| key == "writer_fence_v1:holder_start"),
        "the holder records its start identity with the lease: {rows:?}"
    );

    let asked = Instant::now();
    signal(&daemon.0, libc::SIGTERM);
    // An idle daemon stops in milliseconds. Before the web server listened for
    // SIGTERM this took the whole five-second wait for the web task.
    let status = wait_exit(&mut daemon.0, STOP_LIMIT).unwrap_or_else(|| {
        panic!(
            "daemon still running {:?} after SIGTERM:\n{}",
            asked.elapsed(),
            site.log_text("first.log")
        )
    });
    assert!(status.success(), "{status}\n{}", site.log_text("first.log"));
    assert_eq!(
        site.fence_rows(),
        Vec::<(String, String)>::new(),
        "a clean stop leaves no lease behind"
    );
    let log = site.log_text("first.log");
    assert!(log.contains("web server stopped gracefully"), "{log}");

    // The next start is an ordinary first claim, not a takeover.
    let mut again = site.start("second.log");
    site.wait_serving(&mut again, "second.log");
    assert!(!site.log_text("second.log").contains("taking over"));
    signal(&again.0, libc::SIGTERM);
    assert!(wait_exit(&mut again.0, STOP_LIMIT).is_some());
}

#[test]
fn killed_daemon_whose_pid_was_reused_is_taken_over_and_a_possibly_live_holder_is_refused() {
    let site = site();
    let mut daemon = site.start("first.log");
    site.wait_serving(&mut daemon, "first.log");
    let killed_start = start_ticks(daemon.0.id());
    signal(&daemon.0, libc::SIGKILL);
    daemon.0.wait().unwrap();
    let left = site.lease().expect("an unclean stop leaves the lease");
    let epoch = left["epoch"].as_u64().unwrap();

    // An unrelated live process now has the holder's PID number.
    let mut other = Owned(Command::new("sleep").arg("600").spawn().unwrap());
    let other_pid = other.0.id();
    assert_ne!(start_ticks(other_pid), killed_start);

    // Recorded start time equals that process's: it may be the holder. Refuse.
    rename_holder(&site.db(), other_pid, Some(start_ticks(other_pid)));
    let mut refused = site.start("refused.log");
    let status = wait_exit(&mut refused.0, Duration::from_secs(60)).expect("refusal exits");
    assert!(!status.success());
    let log = site.log_text("refused.log");
    assert!(
        log.contains(&format!(
            "Another RepoSync writer holds the data directory (host {}, PID {other_pid}, epoch {epoch})",
            left["holder_host"].as_str().unwrap()
        )),
        "{log}"
    );
    assert!(log.contains("did not release the data directory"), "{log}");
    assert!(log.contains("docs/troubleshooting.md"), "{log}");
    assert_eq!(site.lease().unwrap()["epoch"], epoch);

    // Recorded start time is the killed daemon's: the PID was reused. Take over.
    rename_holder(&site.db(), other_pid, Some(killed_start));
    let mut next = site.start("takeover.log");
    site.wait_serving(&mut next, "takeover.log");
    let log = site.log_text("takeover.log");
    assert!(
        log.contains("taking over stale writer fence lease: the holder's PID was reused"),
        "{log}"
    );
    let lease = site.lease().unwrap();
    assert_eq!(lease["epoch"], epoch + 1);
    assert_eq!(lease["holder_pid"], next.0.id());
    assert!(other.0.try_wait().unwrap().is_none(), "bystander untouched");

    signal(&next.0, libc::SIGTERM);
    let status = wait_exit(&mut next.0, STOP_LIMIT).expect("clean stop");
    assert!(status.success());
    assert!(site.fence_rows().is_empty());
    let _ = other.0.kill();
}

/// A binary older than the start record renews the lease the way every such
/// binary does: the lease value with the same epoch and `acquired_at`, and the
/// row stamped with its clock. It does not know the start record.
fn renew_as_older_binary(db: &Path) {
    let conn = Connection::open(db).unwrap();
    let now = "2026-12-10T12:00:00.123456789+00:00";
    assert_eq!(
        conn.execute(
            "UPDATE kv_state SET value=json_set(value,'$.renewed_at',?1), updated_at=?1
             WHERE key='writer_fence_v1:lease'",
            [now],
        )
        .unwrap(),
        1
    );
}

/// The reviewed sequence at the level of the real binary: a daemon that
/// recorded its start is killed; a binary without the record then runs with
/// the same PID number and renews the lease; a third start must not read the
/// stale record as proof that the PID was reused.
#[test]
fn lease_renewed_by_a_binary_without_the_start_record_is_refused_while_its_pid_lives() {
    let site = site();
    let mut daemon = site.start("first.log");
    site.wait_serving(&mut daemon, "first.log");
    let killed_start = start_ticks(daemon.0.id());
    signal(&daemon.0, libc::SIGKILL);
    daemon.0.wait().unwrap();
    let left = site.lease().expect("an unclean stop leaves the lease");
    let epoch = left["epoch"].as_u64().unwrap();

    // The live process that has the holder's PID number now stands in for the
    // older binary. Its start time is not the recorded one.
    let mut older = Owned(Command::new("sleep").arg("600").spawn().unwrap());
    let older_pid = older.0.id();
    assert_ne!(start_ticks(older_pid), killed_start);
    rename_holder(&site.db(), older_pid, Some(killed_start));
    let record = site
        .fence_rows()
        .into_iter()
        .find(|(key, _)| key == "writer_fence_v1:holder_start")
        .expect("the killed daemon's start record is still there");
    renew_as_older_binary(&site.db());
    let renewed = site.lease().unwrap();
    assert_eq!(renewed["epoch"], epoch);
    assert_eq!(renewed["acquired_at"], left["acquired_at"]);
    assert_ne!(renewed["renewed_at"], left["renewed_at"]);
    assert!(site.fence_rows().contains(&record), "record left as it was");

    let mut refused = site.start("refused.log");
    let status = wait_exit(&mut refused.0, Duration::from_secs(60)).expect("refusal exits");
    assert!(!status.success());
    let log = site.log_text("refused.log");
    assert!(
        log.contains(&format!(
            "Another RepoSync writer holds the data directory (host {}, PID {older_pid}, epoch {epoch})",
            left["holder_host"].as_str().unwrap()
        )),
        "{log}"
    );
    assert!(!log.contains("taking over"), "{log}");
    assert_eq!(site.lease().unwrap(), renewed);
    assert!(older.0.try_wait().unwrap().is_none(), "holder untouched");

    // The old rule still ends the refusal: the PID is free.
    older.0.kill().unwrap();
    older.0.wait().unwrap();
    let mut next = site.start("takeover.log");
    site.wait_serving(&mut next, "takeover.log");
    let log = site.log_text("takeover.log");
    assert!(
        log.contains("taking over stale writer fence lease"),
        "{log}"
    );
    assert!(!log.contains("PID was reused"), "{log}");
    assert_eq!(site.lease().unwrap()["epoch"], epoch + 1);
    signal(&next.0, libc::SIGTERM);
    let status = wait_exit(&mut next.0, STOP_LIMIT).expect("clean stop");
    assert!(status.success());
    assert!(site.fence_rows().is_empty());
}
