//! A disposable legacy/team-install site: one SVN repository, one Git
//! repository, a trunk pair and branch pairs created the way the installed
//! release created them (`svn copy` plus a Git branch, "start from now").
//!
//! The rows written here follow the installed release's own writers
//! (`import.rs`, `sync_engine.rs` and `create_branch_pair` on
//! `legacy/team-install`): a full import writes `commit_map` and
//! `sync_records`; every later sync writes `sync_records` only, in both
//! directions; an SVN revision the bridge committed is never added to
//! `last_svn_rev`.

#![allow(dead_code)] // Shared with the CLI's binary test, which uses part of it.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{params, Connection};
use tempfile::TempDir;

pub const MARKER: &str = "[reposync]";

pub fn run(tool: &str, dir: Option<&Path>, args: &[&str]) -> String {
    run_untrimmed(tool, dir, args).trim().to_owned()
}

/// The command's output with its leading and trailing blanks, which carry
/// meaning in a column format.
fn run_untrimmed(tool: &str, dir: Option<&Path>, args: &[&str]) -> String {
    let mut command = Command::new(tool);
    command
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture Developer")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture Developer")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("LC_ALL", "C.UTF-8");
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{tool} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Stage the whole work tree from its bytes. Git's index remembers each
/// file's size and modification time and does not read a file again while
/// they look unchanged. A fixture rewrites a file with content of the same
/// size within the same second, on an inode the file system reuses, so the
/// index would take a changed file for an unchanged one. An empty index
/// remembers nothing and every file is read.
pub fn stage_all(work: &Path) {
    run("git", Some(work), &["read-tree", "--empty"]);
    run("git", Some(work), &["add", "-A"]);
}

/// Decode the percent escapes of a URL path.
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            out.push(u8::from_str_radix(&path[at + 1..at + 3], 16).unwrap());
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// A repository URL for a path given as plain text.
fn url_join(base: &str, path: &str) -> String {
    let mut url = reqwest::Url::parse(base).unwrap();
    url.path_segments_mut().unwrap().extend(path.split('/'));
    url.to_string()
}

type Nodes = std::collections::BTreeMap<String, (char, Vec<u8>)>;

pub struct Pair {
    pub id: String,
    pub svn_branch: String,
    pub git_branch: String,
    /// SVN working copy of this pair's branch, used as the company developer.
    pub wc: PathBuf,
    /// Git clone on this pair's branch, used as the team developer.
    pub clone: PathBuf,
    /// The bridge's own clone, where the installed release kept it:
    /// `<data>/repos/<id>/git-repo`, with HEAD on the pair's branch.
    pub bridge: PathBuf,
}

pub struct Site {
    pub tmp: TempDir,
    pub svn_dir: PathBuf,
    pub svn_root: String,
    pub bare: PathBuf,
    pub git_api_url: String,
    pub data: PathBuf,
    pub mirror: PathBuf,
    pub pairs: Vec<Pair>,
}

fn file_url(path: &Path) -> String {
    reqwest::Url::from_file_path(path).unwrap().to_string()
}

impl Site {
    /// An installed v14 catalog with no registrations yet.
    pub fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let svn_dir = root.join("svn");
        run("svnadmin", None, &["create", svn_dir.to_str().unwrap()]);
        let bare = root.join("git/fixture/project.git");
        std::fs::create_dir_all(&bare).unwrap();
        run(
            "git",
            None,
            &[
                "init",
                "--bare",
                "--initial-branch",
                "main",
                bare.to_str().unwrap(),
            ],
        );
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let conn = Connection::open(data.join("reposync.db")).unwrap();
        conn.execute_batch(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../daemon/tests/fixtures/schema-v12.sql"
        )))
        .unwrap();
        // The two statements the installed branches registered as v13 and v14.
        // Their recorded text, including its spacing, is how the candidate
        // recognizes the installed catalog.
        conn.execute_batch(concat!(
            "CREATE INDEX IF NOT EXISTS idx_sync_records_repo_dir_status_rev\n",
            "            ON sync_records (repo_id, direction, status, svn_rev);\n",
            "ALTER TABLE repositories ADD COLUMN cloned_from_id TEXT;\n",
            "CREATE INDEX IF NOT EXISTS idx_repositories_cloned_from\n",
            "            ON repositories(cloned_from_id);\n",
            "PRAGMA user_version=14;"
        ))
        .unwrap();
        Self {
            svn_root: file_url(&svn_dir),
            git_api_url: file_url(&root.join("git")),
            mirror: root.join("mirror.git"),
            svn_dir,
            bare,
            data,
            pairs: Vec::new(),
            tmp,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data.join("reposync.db")
    }

    pub fn conn(&self) -> Connection {
        Connection::open(self.db_path()).unwrap()
    }

    pub fn pair(&self, name: &str) -> &Pair {
        self.pairs
            .iter()
            .find(|pair| pair.git_branch == name)
            .unwrap()
    }

    pub fn branch_url(&self, svn_branch: &str) -> String {
        format!("{}/{}", self.svn_root, svn_branch)
    }

    pub fn youngest(&self) -> i64 {
        run(
            "svnlook",
            None,
            &["youngest", self.svn_dir.to_str().unwrap()],
        )
        .parse()
        .unwrap()
    }

    pub fn git_tip(&self, branch: &str) -> String {
        run(
            "git",
            Some(&self.bare),
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
    }

    fn insert_pair(&mut self, svn_branch: &str, git_branch: &str, parent: Option<&str>) -> usize {
        let id = uuid::Uuid::new_v4().to_string();
        self.conn()
            .execute(
                "INSERT INTO repositories(id,name,svn_url,svn_branch,svn_username,git_provider,
                    git_api_url,git_repo,git_branch,sync_mode,enabled,created_at,updated_at,
                    sync_status,parent_id)
                 VALUES(?1,?2,?3,?4,'','gitea',?5,'fixture/project',?6,'direct',1,
                    datetime('now'),datetime('now'),'idle',?7)",
                params![
                    id,
                    format!("Project / {git_branch}"),
                    self.svn_root,
                    svn_branch,
                    self.git_api_url,
                    git_branch,
                    parent
                ],
            )
            .unwrap();
        let root = self.tmp.path().canonicalize().unwrap();
        self.pairs.push(Pair {
            bridge: self.data.join("repos").join(&id).join("git-repo"),
            id,
            svn_branch: svn_branch.into(),
            git_branch: git_branch.into(),
            wc: root.join(format!("wc-{git_branch}")),
            clone: root.join(format!("dev-{git_branch}")),
        });
        self.pairs.len() - 1
    }

    fn checkouts(&self, index: usize) {
        let pair = &self.pairs[index];
        if !pair.wc.exists() {
            run(
                "svn",
                None,
                &[
                    "checkout",
                    "-q",
                    &self.branch_url(&pair.svn_branch),
                    pair.wc.to_str().unwrap(),
                ],
            );
        }
        if !pair.clone.exists() {
            run(
                "git",
                None,
                &[
                    "clone",
                    "-q",
                    "--branch",
                    &pair.git_branch,
                    self.bare.to_str().unwrap(),
                    pair.clone.to_str().unwrap(),
                ],
            );
        }
        if !pair.bridge.exists() {
            std::fs::create_dir_all(&pair.bridge).unwrap();
            run(
                "git",
                None,
                &[
                    "clone",
                    "-q",
                    self.bare.to_str().unwrap(),
                    pair.bridge.to_str().unwrap(),
                ],
            );
            run(
                "git",
                Some(&pair.bridge),
                &[
                    "symbolic-ref",
                    "HEAD",
                    &format!("refs/heads/{}", pair.git_branch),
                ],
            );
            self.bridge_pull(pair);
        }
    }

    /// The installed release's pull: fetch, then a hard reset to the remote branch.
    fn bridge_pull(&self, pair: &Pair) {
        run("git", Some(&pair.bridge), &["fetch", "-q", "origin"]);
        run(
            "git",
            Some(&pair.bridge),
            &[
                "reset",
                "-q",
                "--hard",
                &format!("origin/{}", pair.git_branch),
            ],
        );
    }

    /// Register trunk and run the installed release's full history import:
    /// one Git commit per trunk revision, in `commit_map` and `sync_records`.
    pub fn import_trunk(&mut self, files: &[(&str, &str)]) {
        let trunk = self.branch_url("trunk");
        let seed = self.tmp.path().join("seed");
        for (index, (name, body)) in files.iter().enumerate() {
            std::fs::write(&seed, body).unwrap();
            let target = format!("{trunk}/{name}");
            let mut args = vec!["-m", "company work"];
            if index == 0 {
                args.extend(["mkdir", &trunk]);
            }
            args.extend(["put", seed.to_str().unwrap(), &target]);
            run("svnmucc", None, &args);
        }
        self.run_full_import();
    }

    /// Register trunk after years of company history and run the installed
    /// release's full history import. `history` gets a working copy of the
    /// new, empty trunk and commits to it as the company did.
    pub fn import_trunk_history(&mut self, history: impl FnOnce(&Path)) {
        let trunk = self.branch_url("trunk");
        run("svn", None, &["mkdir", "-q", "-m", "create trunk", &trunk]);
        let wc = self.tmp.path().join("history-wc");
        run(
            "svn",
            None,
            &["checkout", "-q", &trunk, wc.to_str().unwrap()],
        );
        history(&wc);
        self.run_full_import();
    }

    /// The installed full import of trunk: every revision exported the way
    /// the installed release did it, with plain `svn export`, which expands
    /// keywords, and committed with the import trailer.
    fn run_full_import(&mut self) {
        let trunk = self.branch_url("trunk");
        let index = self.insert_pair("trunk", "main", None);
        let work = self.tmp.path().join("import-work");
        run(
            "git",
            None,
            &[
                "init",
                "-q",
                "--initial-branch",
                "main",
                work.to_str().unwrap(),
            ],
        );
        run(
            "git",
            Some(&work),
            &["remote", "add", "origin", self.bare.to_str().unwrap()],
        );
        let id = self.pairs[index].id.clone();
        let conn = self.conn();
        let head = self.youngest();
        let started = chrono::Utc::now().to_rfc3339();
        let mut last = String::new();
        for rev in 1..=head {
            self.export_into(&trunk, rev, &work);
            stage_all(&work);
            run(
                "git",
                Some(&work),
                &[
                    "commit",
                    "-q",
                    // A revision that holds no file yet has an empty commit.
                    "--allow-empty",
                    "-m",
                    &format!("company work\n\n{MARKER} imported from SVN r{rev}"),
                ],
            );
            last = run("git", Some(&work), &["rev-parse", "HEAD"]);
            conn.execute(
                "INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at,svn_author,git_author)
                 VALUES(?1,?2,?3,'svn_to_git',?4,'fixture','Fixture <fixture@example.invalid>')",
                params![id, rev, last, chrono::Utc::now().to_rfc3339()],
            )
            .unwrap();
            self.record(&conn, &id, rev, &last, "svn_to_git");
        }
        run("git", Some(&work), &["push", "-q", "origin", "main"]);
        let completed = chrono::Utc::now().to_rfc3339();
        // The installed import kept one unkeyed progress row, one unkeyed
        // audit row and two unkeyed watermarks, then the per-repository ones.
        conn.execute(
            "INSERT INTO import_progress(phase,current_rev,total_revs,commits_created,batches_pushed,
                started_at,completed_at,updated_at) VALUES('completed',?1,?1,?1,1,?2,?3,?3)",
            params![head, started, completed],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audit_log(action,direction,svn_rev,details,created_at,success)
             VALUES('import_full','svn_to_git',?1,?2,?3,1)",
            params![
                head,
                format!("Full history import: {head} commits from {head} revisions"),
                completed
            ],
        )
        .unwrap();
        for (source, value) in [("svn_rev", head.to_string()), ("git_sha", last.clone())] {
            conn.execute(
                "INSERT INTO watermarks(source,value,updated_at) VALUES(?1,?2,?3)",
                params![source, value, completed],
            )
            .unwrap();
        }
        self.set_kv(&conn, &format!("last_svn_rev_{id}"), &head.to_string());
        self.set_kv(&conn, &format!("last_git_sha_{id}"), &last);
        conn.execute(
            "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3,last_sync_at=datetime('now') WHERE id=?1",
            params![id, head, last],
        )
        .unwrap();
        self.checkouts(index);
    }

    fn set_kv(&self, conn: &Connection, key: &str, value: &str) {
        conn.execute(
            "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )
        .unwrap();
    }

    fn record(&self, conn: &Connection, id: &str, rev: i64, sha: &str, direction: &str) {
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,author,message,timestamp,synced_at,status)
             VALUES(?1,?2,?3,?4,?5,'fixture','work',?6,?6,'applied')",
            params![uuid::Uuid::new_v4().to_string(), id, rev, sha, direction, now],
        )
        .unwrap();
    }

    /// Replace the tracked files of a Git work tree with one SVN snapshot.
    fn export_into(&self, url: &str, rev: i64, work: &Path) {
        for entry in std::fs::read_dir(work).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != ".git" {
                let path = entry.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(path).unwrap();
                } else {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
        run(
            "svn",
            None,
            &[
                "export",
                "-q",
                "--force",
                "-r",
                &rev.to_string(),
                &format!("{url}@{rev}"),
                work.to_str().unwrap(),
            ],
        );
    }

    /// The installed `create_branch_pair` in "start from now" mode: `svn copy`
    /// of the parent's branch, a Git branch from the parent's tip, a child
    /// registration and a watermark at the repository's youngest revision.
    pub fn create_branch_pair(&mut self, parent: &str, name: &str) {
        let (parent_id, parent_svn, parent_git) = {
            let parent = self.pair(parent);
            (
                parent.id.clone(),
                parent.svn_branch.clone(),
                parent.git_branch.clone(),
            )
        };
        let branches = self.branch_url("branches");
        if Command::new("svn")
            .args(["info", &branches])
            .output()
            .unwrap()
            .status
            .code()
            != Some(0)
        {
            run(
                "svn",
                None,
                &[
                    "mkdir",
                    "--parents",
                    &branches,
                    "-m",
                    "Create directory branches",
                ],
            );
        }
        let source_rev = self.youngest();
        let svn_branch = format!("branches/{name}");
        run(
            "svn",
            None,
            &[
                "copy",
                "-r",
                &source_rev.to_string(),
                &self.branch_url(&parent_svn),
                &self.branch_url(&svn_branch),
                "-m",
                &format!("Create branch {name} from {parent_svn} at r{source_rev}"),
            ],
        );
        let tip = self.git_tip(&parent_git);
        run(
            "git",
            Some(&self.bare),
            &["update-ref", &format!("refs/heads/{name}"), &tip],
        );
        let index = self.insert_pair(&svn_branch, name, Some(&parent_id));
        self.conn()
            .execute(
                "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3,last_sync_at=datetime('now') WHERE id=?1",
                params![self.pairs[index].id, self.youngest(), tip],
            )
            .unwrap();
        self.checkouts(index);
    }

    /// A company developer commits one file to the pair's SVN branch.
    pub fn svn_commit(&self, pair: &str, file: &str, body: &str) -> i64 {
        let pair = self.pair(pair);
        run("svn", Some(&pair.wc), &["update", "-q"]);
        std::fs::write(pair.wc.join(file), body).unwrap();
        run("svn", Some(&pair.wc), &["add", "-q", "--force", file]);
        run(
            "svn",
            Some(&pair.wc),
            &["commit", "-q", "-m", &format!("company change to {file}")],
        );
        self.youngest()
    }

    /// A company developer changes the pair's SVN working copy and commits.
    pub fn svn_work(&self, pair: &str, message: &str, change: impl FnOnce(&Path)) -> i64 {
        let pair = self.pair(pair);
        run("svn", Some(&pair.wc), &["update", "-q"]);
        change(&pair.wc);
        run("svn", Some(&pair.wc), &["commit", "-q", "-m", message]);
        self.youngest()
    }

    /// A team developer changes the pair's clone, commits everything and pushes.
    pub fn git_work(&self, pair: &str, message: &str, change: impl FnOnce(&Path)) -> String {
        let pair = self.pair(pair);
        run(
            "git",
            Some(&pair.clone),
            &["pull", "-q", "--ff-only", "origin", &pair.git_branch],
        );
        change(&pair.clone);
        stage_all(&pair.clone);
        run("git", Some(&pair.clone), &["commit", "-q", "-m", message]);
        run(
            "git",
            Some(&pair.clone),
            &["push", "-q", "origin", &pair.git_branch],
        );
        run("git", Some(&pair.clone), &["rev-parse", "HEAD"])
    }

    /// Two company revisions with an empty diff: an empty directory is added,
    /// then removed. The fixture treats both as the installed engine treats
    /// a metadata-only revision (empty diff and no changed file listed): the
    /// SVN cursor advances and no record is written. The installed engine
    /// reaches the same stored shape when it cannot read the Git head for a
    /// revision that changed nothing.
    pub fn svn_empty_directory_round_trip(&self, pair: &str) {
        let url = format!("{}/scratch", self.branch_url(&self.pair(pair).svn_branch));
        run(
            "svn",
            None,
            &["mkdir", "-q", "-m", "scratch directory", &url],
        );
        self.legacy_cycle(pair);
        run(
            "svn",
            None,
            &["rm", "-q", "-m", "drop scratch directory", &url],
        );
        self.legacy_cycle(pair);
    }

    /// A team developer commits one file to the pair's Git branch and pushes.
    pub fn git_commit(&self, pair: &str, file: &str, body: &str) -> String {
        self.git_commit_with_message(pair, file, body, &format!("team change to {file}"))
    }

    /// [`Self::git_commit`] with the commit message given. Two commits with
    /// the same parent, tree, author and message made in the same second are
    /// one commit: a test that needs them distinct names each one.
    pub fn git_commit_with_message(
        &self,
        pair: &str,
        file: &str,
        body: &str,
        message: &str,
    ) -> String {
        let pair = self.pair(pair);
        run(
            "git",
            Some(&pair.clone),
            &["pull", "-q", "--ff-only", "origin", &pair.git_branch],
        );
        std::fs::write(pair.clone.join(file), body).unwrap();
        // Staged from its bytes: see `stage_all`.
        run(
            "git",
            Some(&pair.clone),
            &["rm", "-q", "--cached", "--ignore-unmatch", "--", file],
        );
        run("git", Some(&pair.clone), &["add", "--", file]);
        run("git", Some(&pair.clone), &["commit", "-q", "-m", message]);
        run(
            "git",
            Some(&pair.clone),
            &["push", "-q", "origin", &pair.git_branch],
        );
        run("git", Some(&pair.clone), &["rev-parse", "HEAD"])
    }

    /// One cycle of the installed engine for one pair: SVN revisions above
    /// the watermark go to Git first, then Git commits above the cursor go to
    /// SVN. Both skip anything carrying the bridge's marker.
    pub fn legacy_cycle(&self, pair: &str) {
        self.cycle(pair, true);
    }

    /// The same cycle, except that its Git-to-SVN step fails on the first
    /// team commit (SVN refuses the commit). The installed engine returns
    /// the error before it writes a record or a cursor for that commit, and
    /// marks the pair `error` until its next successful cycle.
    pub fn legacy_cycle_git_half_fails(&self, pair: &str) {
        self.cycle(pair, false);
    }

    fn cycle(&self, pair: &str, git_half_succeeds: bool) {
        let pair = self.pair(pair);
        let conn = self.conn();
        let url = self.branch_url(&pair.svn_branch);
        let (last_rev, last_sha): (i64, String) = conn
            .query_row(
                "SELECT last_svn_rev,last_git_sha FROM repositories WHERE id=?1",
                [&pair.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let head = self.youngest();
        self.bridge_pull(pair);
        let pending_git: Vec<String> = run(
            "git",
            Some(&pair.bridge),
            &["rev-list", "--reverse", &format!("{last_sha}..HEAD")],
        )
        .lines()
        .map(str::to_owned)
        .collect();
        for rev in last_rev + 1..=head {
            let log = run(
                "svn",
                None,
                &[
                    "log",
                    "-q",
                    "-r",
                    &rev.to_string(),
                    &format!("{url}@{head}"),
                ],
            );
            if !log.contains(&format!("r{rev} ")) {
                continue; // This revision changed another path.
            }
            let message = run(
                "svn",
                None,
                &[
                    "propget",
                    "--revprop",
                    "-r",
                    &rev.to_string(),
                    "svn:log",
                    &self.svn_root,
                ],
            );
            if message.contains(MARKER) {
                continue;
            }
            let diff = run(
                "svn",
                None,
                &["diff", "-c", &rev.to_string(), &format!("{url}@{rev}")],
            );
            if diff.is_empty() {
                // A revision with an empty diff (an empty directory, a branch
                // creation) is skipped as metadata-only: the installed engine
                // advances the watermark and writes no record.
                self.set_kv(
                    &conn,
                    &format!("last_svn_rev_{}", pair.id),
                    &rev.to_string(),
                );
                conn.execute(
                    "UPDATE repositories SET last_svn_rev=MAX(last_svn_rev,?2) WHERE id=?1",
                    params![pair.id, rev],
                )
                .unwrap();
                continue;
            }
            let changed = run_untrimmed(
                "svn",
                None,
                &[
                    "diff",
                    "--summarize",
                    "-c",
                    &rev.to_string(),
                    &format!("{url}@{rev}"),
                ],
            );
            for line in changed.lines() {
                // A change of properties alone has nothing in the first
                // column and carries no content. A property change on the
                // branch itself names no file.
                if line.starts_with(' ') {
                    continue;
                }
                let Some(path) = line[1..].trim().strip_prefix(&format!("{url}/")) else {
                    continue;
                };
                // The summary names each path as a URL.
                let path = &percent_decode(path);
                let target = pair.bridge.join(path);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                if line.starts_with('D') {
                    if target.is_dir() {
                        std::fs::remove_dir_all(target).unwrap();
                    } else if target.exists() {
                        std::fs::remove_file(target).unwrap();
                    }
                    continue;
                }
                run(
                    "svn",
                    None,
                    &[
                        "export",
                        "-q",
                        "--force",
                        // The installed bridge applied the revision's diff,
                        // which is in SVN's stored form and holds nothing
                        // of an external.
                        "--ignore-keywords",
                        "--ignore-externals",
                        &format!("{}@{rev}", url_join(&url, path)),
                        // A local name may hold an `@` of its own.
                        &format!("{}@", target.display()),
                    ],
                );
            }
            stage_all(&pair.bridge);
            if run("git", Some(&pair.bridge), &["status", "--porcelain"]).is_empty() {
                // The installed engine recorded a revision that changed nothing
                // in Git as applied at the unchanged Git head.
                let head = run("git", Some(&pair.bridge), &["rev-parse", "HEAD"]);
                self.record(&conn, &pair.id, rev, &head, "svn_to_git");
                self.set_kv(
                    &conn,
                    &format!("last_svn_rev_{}", pair.id),
                    &rev.to_string(),
                );
                conn.execute(
                    "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3,last_sync_at=datetime('now'),
                        total_syncs=total_syncs+1 WHERE id=?1",
                    params![pair.id, rev, head],
                )
                .unwrap();
                continue;
            }
            run(
                "git",
                Some(&pair.bridge),
                &[
                    "commit",
                    "-q",
                    "-m",
                    &format!("{message}\n\n{MARKER} synced from SVN r{rev}"),
                ],
            );
            run(
                "git",
                Some(&pair.bridge),
                &["push", "-q", "origin", &pair.git_branch],
            );
            let sha = run("git", Some(&pair.bridge), &["rev-parse", "HEAD"]);
            self.record(&conn, &pair.id, rev, &sha, "svn_to_git");
            self.set_kv(
                &conn,
                &format!("last_svn_rev_{}", pair.id),
                &rev.to_string(),
            );
            conn.execute(
                "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3,last_sync_at=datetime('now'),
                    total_syncs=total_syncs+1 WHERE id=?1",
                params![pair.id, rev, sha],
            )
            .unwrap();
            self.audit(&conn, &pair.id, "svn_to_git", rev, &sha);
        }
        for sha in pending_git {
            let message = run(
                "git",
                Some(&pair.bridge),
                &["log", "-1", "--format=%B", &sha],
            );
            if message.contains(MARKER) {
                continue;
            }
            if !git_half_succeeds {
                self.set_kv(&conn, "sync_state", "error");
                self.set_kv(&conn, "last_sync_at", &chrono::Utc::now().to_rfc3339());
                conn.execute(
                    "UPDATE repositories SET sync_status='error',total_errors=total_errors+1 WHERE id=?1",
                    [&pair.id],
                )
                .unwrap();
                return;
            }
            run("svn", Some(&pair.wc), &["update", "-q"]);
            // The first parent's side of a merge, as the installed bridge read it.
            let files = run(
                "git",
                Some(&pair.bridge),
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff-tree",
                    "--no-commit-id",
                    "--name-only",
                    "-r",
                    "-m",
                    "--first-parent",
                    &sha,
                ],
            );
            for file in files.lines() {
                let body = Command::new("git")
                    .current_dir(&pair.bridge)
                    .args(["show", &format!("{sha}:{file}")])
                    .output()
                    .unwrap();
                assert!(body.status.success());
                // The installed bridge wrote the bytes and never set
                // `svn:executable`.
                let target = pair.wc.join(file);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(target, body.stdout).unwrap();
                run(
                    "svn",
                    Some(&pair.wc),
                    &["add", "-q", "--force", "--parents", &format!("{file}@")],
                );
            }
            if run("svn", Some(&pair.wc), &["status", "-q"]).is_empty() {
                // "Nothing to commit": SVN already holds these files. The
                // installed engine writes no record and moves both copies
                // of the Git cursor to this commit.
                self.set_kv(&conn, "last_git_hash", &sha);
                self.set_kv(&conn, &format!("last_git_sha_{}", pair.id), &sha);
                conn.execute(
                    "UPDATE repositories SET last_git_sha=?2,last_sync_at=datetime('now') WHERE id=?1",
                    params![pair.id, sha],
                )
                .unwrap();
                continue;
            }
            run(
                "svn",
                Some(&pair.wc),
                &[
                    "commit",
                    "-q",
                    "-m",
                    &format!(
                        "{}\n\n{MARKER} synced from Git {}",
                        message.trim(),
                        &sha[..8]
                    ),
                ],
            );
            let rev = self.youngest();
            self.record(&conn, &pair.id, rev, &sha, "git_to_svn");
            self.set_kv(&conn, "last_git_hash", &sha);
            self.set_kv(&conn, &format!("last_git_sha_{}", pair.id), &sha);
            conn.execute(
                "UPDATE repositories SET last_git_sha=?2,last_sync_at=datetime('now'),
                    total_syncs=total_syncs+1 WHERE id=?1",
                params![pair.id, sha],
            )
            .unwrap();
            self.audit(&conn, &pair.id, "git_to_svn", rev, &sha);
        }
        self.set_kv(&conn, "sync_state", "idle");
        self.set_kv(&conn, "last_sync_at", &chrono::Utc::now().to_rfc3339());
        conn.execute(
            "UPDATE repositories SET sync_status='idle' WHERE id=?1",
            [&pair.id],
        )
        .unwrap();
    }

    /// Move every stored timestamp `days` into the past: the same site, as
    /// if its work so far had happened that long ago.
    pub fn age(&self, days: u32) {
        let conn = self.conn();
        let shift = format!("-{days} days");
        for (table, column) in [
            ("sync_records", "synced_at"),
            ("sync_records", "timestamp"),
            ("commit_map", "synced_at"),
            ("audit_log", "created_at"),
        ] {
            conn.execute(
                &format!(
                    "UPDATE {table} SET {column}=strftime('%Y-%m-%dT%H:%M:%S+00:00',{column},?1)"
                ),
                [&shift],
            )
            .unwrap();
        }
    }

    /// The installed daemon's periodic maintenance, `run_maintenance(90)`,
    /// with its two statements verbatim. It ran about every ten minutes.
    /// `commit_map` is never pruned.
    pub fn legacy_maintenance(&self) -> usize {
        let conn = self.conn();
        let cutoff = format!("-{} days", 90);
        conn.execute(
            "DELETE FROM audit_log WHERE created_at < datetime('now', ?1)",
            params![cutoff],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM sync_records WHERE synced_at < datetime('now', ?1)",
            params![cutoff],
        )
        .unwrap()
    }

    /// Two company revisions that change a property and no file. Their diff
    /// is not empty, so the installed engine records each as applied at the
    /// unchanged Git head.
    pub fn svn_property_round_trip(&self, pair: &str) {
        let wc = &self.pair(pair).wc;
        for args in [
            ["propset", "-q", "reviewed", "yes", "."].as_slice(),
            &["propdel", "-q", "reviewed", "."],
        ] {
            run("svn", Some(wc), &["update", "-q"]);
            run("svn", Some(wc), args);
            run("svn", Some(wc), &["commit", "-q", "-m", "review property"]);
            self.legacy_cycle(pair);
        }
    }

    fn audit(&self, conn: &Connection, id: &str, direction: &str, rev: i64, sha: &str) {
        conn.execute(
            "INSERT INTO audit_log(action,direction,svn_rev,git_sha,author,details,created_at,success,repo_id)
             VALUES('sync_cycle',?2,?3,?4,'fixture','synced',datetime('now'),1,?1)",
            params![id, direction, rev, sha],
        )
        .unwrap();
    }

    /// Every file of the pair's SVN branch at HEAD, as SVN stores it, and of
    /// its Git branch tip, as Git stores it. A link is its target.
    pub fn sides(&self, pair: &str) -> [std::collections::BTreeMap<String, Vec<u8>>; 2] {
        let [svn, git] = self.nodes(pair);
        let content = |nodes: Nodes| nodes.into_iter().map(|(k, v)| (k, v.1)).collect();
        [content(svn), content(git)]
    }

    /// The files each side marks executable.
    pub fn executables(&self, pair: &str) -> [std::collections::BTreeSet<String>; 2] {
        self.nodes(pair).map(|nodes| {
            nodes
                .into_iter()
                .filter(|(_, (kind, _))| *kind == 'x')
                .map(|(path, _)| path)
                .collect()
        })
    }

    /// Each side's files: `x` executable, `l` link, `-` plain, and the bytes.
    fn nodes(&self, pair: &str) -> [Nodes; 2] {
        let pair = self.pair(pair);
        let svn = self
            .tmp
            .path()
            .join(format!("sides-{}", uuid::Uuid::new_v4()));
        run(
            "svn",
            None,
            &[
                "export",
                "-q",
                "--ignore-keywords",
                "--native-eol",
                "LF",
                &self.branch_url(&pair.svn_branch),
                svn.to_str().unwrap(),
            ],
        );
        fn files(root: &Path, dir: &Path, out: &mut Nodes) {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::PermissionsExt;
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(&path).unwrap();
                    out.insert(name, ('l', target.as_os_str().as_bytes().to_vec()));
                } else if meta.is_dir() {
                    files(root, &path, out);
                } else {
                    let kind = if meta.permissions().mode() & 0o111 != 0 {
                        'x'
                    } else {
                        '-'
                    };
                    out.insert(name, (kind, std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut in_svn = Nodes::new();
        files(&svn, &svn, &mut in_svn);
        let mut in_git = Nodes::new();
        let listing = run(
            "git",
            Some(&self.bare),
            &[
                "ls-tree",
                "-r",
                "-z",
                &format!("refs/heads/{}", pair.git_branch),
            ],
        );
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            let (head, path) = entry.split_once('\t').unwrap();
            let fields: Vec<&str> = head.split(' ').collect();
            let body = Command::new("git")
                .current_dir(&self.bare)
                .args(["cat-file", "blob", fields[2]])
                .output()
                .unwrap();
            assert!(body.status.success());
            let kind = match fields[0] {
                "100755" => 'x',
                "120000" => 'l',
                _ => '-',
            };
            in_git.insert(path.to_owned(), (kind, body.stdout));
        }
        [in_svn, in_git]
    }

    /// Pause every pair the way an operator does before stopping the service.
    pub fn pause_all(&self) {
        self.conn()
            .execute("UPDATE repositories SET enabled=0,sync_status='idle'", [])
            .unwrap();
    }

    /// A complete bare mirror of the team repository, as the runbook asks.
    pub fn refresh_mirror(&self) {
        if self.mirror.exists() {
            std::fs::remove_dir_all(&self.mirror).unwrap();
        }
        run(
            "git",
            None,
            &[
                "clone",
                "-q",
                "--mirror",
                "--no-local",
                self.bare.to_str().unwrap(),
                self.mirror.to_str().unwrap(),
            ],
        );
    }

    /// The site the readiness review described: trunk plus five branch pairs
    /// on one SVN repository. Three branches are copies of trunk at different
    /// revisions, one is a copy of another branch, and every pair has work
    /// from both sides already synchronized by the installed release.
    pub fn six_pairs() -> Self {
        let mut site = Self::new();
        site.import_trunk(&[("a.txt", "one\n"), ("a.txt", "two\n"), ("b.txt", "three\n")]);
        site.svn_commit("main", "c.txt", "company main\n");
        site.git_commit("main", "d.txt", "team main\n");
        site.legacy_cycle("main");
        // Each branch pair ends in a different stored cursor shape.
        for (parent, name, company, team) in [
            ("main", "release-1", true, true),
            ("main", "release-2", true, true),
            ("release-1", "hotfix-1", true, false),
            ("main", "feature-x", false, true),
            ("main", "feature-y", false, false),
        ] {
            site.create_branch_pair(parent, name);
            if name == "hotfix-1" {
                // Recorded at the unchanged Git head, which is still the fork.
                site.svn_property_round_trip(name);
            }
            if company {
                site.svn_commit(name, &format!("{name}-svn.txt"), "company branch\n");
                site.legacy_cycle(name);
            }
            if team {
                site.git_commit(name, &format!("{name}-git.txt"), "team branch\n");
                site.legacy_cycle(name);
            }
            // Trunk moves on between branches, so each copy has another source revision.
            site.svn_commit("main", "a.txt", &format!("after {name}\n"));
            site.legacy_cycle("main");
        }
        // release-2 last published from SVN to Git, release-1 from Git to SVN.
        site.svn_commit("release-2", "late.txt", "company late\n");
        site.legacy_cycle("release-2");
        site.svn_empty_directory_round_trip("release-1");
        // Trunk had work on both sides in its last cycle. The old engine then
        // leaves its Git cursor on the team commit, below the branch tip.
        site.svn_commit("main", "e.txt", "company same cycle\n");
        site.git_commit("main", "f.txt", "team same cycle\n");
        site.legacy_cycle("main");
        site.pause_all();
        site.refresh_mirror();
        site
    }
}
