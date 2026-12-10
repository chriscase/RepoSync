//! Git LFS on a Team pair that is already syncing (acceptance row GIT-LFS-ONGOING).
//!
//! Every test drives the real engine with real `git`, `git-lfs` and `svn`. The Git
//! remote is the pair's bare repository served over HTTP by the fixture server,
//! which also serves Git LFS (batch API, download and upload) from a folder the
//! test can read and change: that folder is what "the object is on the remote"
//! means here. The remote asks for the pair's token, so every transfer also proves
//! that the engine's Git LFS commands carry it.
//!
//! A test that claims a refusal checks that SVN's youngest revision, the Git
//! remote tip and the number of mapping records are what they were before.

use super::svn_content_parity::{assert_quiet, binary, commit, pair, put, svn};
use super::*;

const TOKEN: &str = "lfs-ongoing-token";
/// `Basic` credential for `x-access-token:<TOKEN>`.
const DEVELOPER_HEADER: &str = "Authorization: Basic eC1hY2Nlc3MtdG9rZW46bGZzLW9uZ29pbmctdG9rZW4=";
const POINTER_HEADER: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
const TRACK_BIN: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";

struct ServerGuard(std::process::Child);
impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The pair's Git remote, served over HTTP with Git LFS.
struct LfsRemote {
    _server: ServerGuard,
    /// One file per object the LFS server holds, named by its oid.
    objects: PathBuf,
    url: String,
}

impl LfsRemote {
    fn object(&self, oid: &str) -> Option<Vec<u8>> {
        std::fs::read(self.objects.join(oid)).ok()
    }
}

fn start_server(pair: &QualifiedPair, forged_upload_href: Option<&str>) -> (ServerGuard, u16) {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/git_http_auth_server.py");
    let mut server = Command::new("python3");
    server
        .arg(script)
        .env("GIT_PROJECT_ROOT", pair.tmp.path())
        .env("GIT_LFS_OBJECT_ROOT", pair.tmp.path().join("lfs-objects"))
        .env("GIT_TEST_TOKEN", TOKEN)
        .env_remove("GIT_HTTP_PORT")
        .env_remove("GIT_HTTP_ACCEPT_ANY_AUTH")
        .env_remove("GIT_HTTP_REDIRECT_TO")
        .env_remove("GIT_HTTP_REQUEST_LOG")
        .env_remove("GIT_LFS_FORGED_ACTION_HREF")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(href) = forged_upload_href {
        server.env("GIT_LFS_FORGED_ACTION_HREF", href);
    }
    let mut child = server.spawn().expect("spawn the Git HTTP and LFS server");
    let mut listening = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut listening,
    )
    .unwrap();
    let guard = ServerGuard(child);
    let port: u16 = listening
        .split("127.0.0.1:")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("the server did not report its port: {listening}"));
    (guard, port)
}

/// Serve the pair's bare repository over HTTP with Git LFS, point the engine's
/// checkout and the developer's clone at it, and give the pair the token.
fn serve(pair: &QualifiedPair) -> LfsRemote {
    serve_with(pair, None)
}

fn serve_with(pair: &QualifiedPair, forged_upload_href: Option<&str>) -> LfsRemote {
    assert!(
        reposync_core::lfs::git_lfs_available_for_test("lfs_ongoing"),
        "these tests need git-lfs"
    );
    let objects = pair.tmp.path().join("lfs-objects");
    std::fs::create_dir_all(&objects).unwrap();
    git_cli(&pair.bare, &["config", "http.receivepack", "true"]);
    let (server, port) = start_server(pair, forged_upload_href);
    let url = format!("http://127.0.0.1:{port}/origin.git");
    git_cli(&pair.bridge, &["remote", "set-url", "origin", &url]);
    git_cli(&pair.developer, &["remote", "set-url", "origin", &url]);
    git_cli(
        &pair.developer,
        &["config", "http.extraHeader", DEVELOPER_HEADER],
    );
    git_cli(&pair.developer, &["lfs", "install", "--local"]);
    pair.engine
        .db()
        .set_state(&format!("secret_git_token_{}", pair.repo_id), TOKEN)
        .unwrap();
    LfsRemote {
        _server: server,
        objects,
        url,
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn pointer_for(bytes: &[u8]) -> Vec<u8> {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        sha256(bytes),
        bytes.len()
    )
    .into_bytes()
}

fn remote_tip(pair: &QualifiedPair) -> String {
    git_output(&pair.bare, &["rev-parse", "refs/heads/main"])
}

fn mapping_count(pair: &QualifiedPair) -> i64 {
    pair.engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1",
            [&pair.repo_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// What a refusal must leave as it was.
#[derive(Debug, PartialEq, Eq)]
struct Untouched {
    svn_youngest: i64,
    git_tip: String,
    mappings: i64,
}

fn observe(pair: &QualifiedPair) -> Untouched {
    Untouched {
        svn_youngest: svn_youngest(&pair.svn_repo_root),
        git_tip: remote_tip(pair),
        mappings: mapping_count(pair),
    }
}

fn svn_bytes(pair: &QualifiedPair, path: &str) -> Vec<u8> {
    let output = Command::new("svn")
        .args(["cat", &format!("{}/{path}", pair.svn_url)])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn cat {path}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// The blob the Git remote stores for `path` at the branch tip.
fn remote_blob(pair: &QualifiedPair, path: &str) -> Vec<u8> {
    tracked_tree_at(&pair.bare, "refs/heads/main")
        .remove(path)
        .unwrap_or_else(|| panic!("'{path}' is not at the Git remote tip"))
}

/// `path` is on the Git remote as the pointer for exactly SVN's bytes, and the
/// LFS server holds that object.
fn assert_pointer_with_object(pair: &QualifiedPair, remote: &LfsRemote, path: &str, step: &str) {
    let from_svn = svn_bytes(pair, path);
    let blob = remote_blob(pair, path);
    assert_eq!(
        String::from_utf8_lossy(&blob),
        String::from_utf8_lossy(&pointer_for(&from_svn)),
        "{step}: '{path}' on the Git remote is not the pointer for SVN's bytes"
    );
    assert_eq!(
        remote
            .object(&sha256(&from_svn))
            .map(|bytes| sha256(&bytes)),
        Some(sha256(&from_svn)),
        "{step}: the LFS server does not hold the object for '{path}'"
    );
}

/// Both sides hold the same files once every Git LFS pointer on the Git remote is
/// replaced by the object the LFS server holds for it. The root attributes file
/// may carry lines in Git that SVN does not have (the engine's own LFS rules).
fn assert_sides_equal_through_remote_lfs(pair: &QualifiedPair, remote: &LfsRemote, step: &str) {
    let mut svn_side: BTreeMap<String, Vec<u8>> =
        super::svn_content_parity::svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))
            .into_iter()
            .map(|(name, (bytes, _))| (name, bytes))
            .collect();
    let mut git_side = BTreeMap::new();
    for (name, blob) in tracked_tree_at(&pair.bare, "refs/heads/main") {
        let bytes = match reposync_core::lfs::canonical_lfs_pointer(&blob) {
            Some(pointer) => remote.object(&pointer.oid).unwrap_or_else(|| {
                panic!("{step}: no object on the LFS server for the pointer at '{name}'")
            }),
            None => {
                assert!(
                    !blob.starts_with(POINTER_HEADER),
                    "{step}: '{name}' is a partial pointer"
                );
                blob
            }
        };
        git_side.insert(name, bytes);
    }
    let git_attributes = git_side.remove(".gitattributes").unwrap_or_default();
    let svn_attributes = svn_side.remove(".gitattributes").unwrap_or_default();
    for line in String::from_utf8(svn_attributes).unwrap().lines() {
        assert!(
            String::from_utf8_lossy(&git_attributes)
                .lines()
                .any(|kept| kept == line.trim()),
            "{step}: SVN's attribute line {line:?} is missing from Git"
        );
    }
    let names: std::collections::BTreeSet<&String> =
        svn_side.keys().chain(git_side.keys()).collect();
    let different: Vec<&String> = names
        .into_iter()
        .filter(|name| svn_side.get(*name) != git_side.get(*name))
        .collect();
    assert!(
        different.is_empty(),
        "{step}: the sides differ at {different:?}"
    );
    assert_eq!(
        git_output(&pair.bridge, &["status", "--porcelain"]),
        "",
        "{step}: the engine checkout is not clean"
    );
    assert_eq!(get_head_sha(&pair.bridge), remote_tip(pair), "{step}");
}

/// A new clone of the remote can download every object and `git lfs fsck` passes.
/// Returns the clone, whose files are the real bytes.
fn fresh_clone(pair: &QualifiedPair, remote: &LfsRemote, step: &str) -> PathBuf {
    let clone = pair
        .tmp
        .path()
        .join(format!("fresh-{}", uuid::Uuid::new_v4().simple()));
    let output = Command::new("git")
        .args(["-c", &format!("http.extraHeader={DEVELOPER_HEADER}")])
        .args(["clone", "--quiet", "-b", "main", &remote.url])
        .arg(&clone)
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{step}: clone: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git_cli(&clone, &["config", "http.extraHeader", DEVELOPER_HEADER]);
    git_cli(&clone, &["lfs", "install", "--local"]);
    git_cli(&clone, &["lfs", "pull"]);
    git_cli(&clone, &["lfs", "fsck"]);
    clone
}

fn developer_write(pair: &QualifiedPair, path: &str, bytes: &[u8]) {
    let target = pair.developer.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
}

/// Commit everything in the developer's clone. The push is left to the caller.
fn developer_commit_all(pair: &QualifiedPair, message: &str) -> String {
    git_cli(&pair.developer, &["add", "--all"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", message]);
    get_head_sha(&pair.developer)
}

fn developer_push(pair: &QualifiedPair) {
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
}

fn developer_pull(pair: &QualifiedPair) {
    git_cli(
        &pair.developer,
        &["pull", "--quiet", "--ff-only", "origin", "main"],
    );
}

/// One cycle that must carry exactly these counts.
async fn cycle(pair: &QualifiedPair, svn_to_git: usize, git_to_svn: usize, step: &str) {
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{step}: cycle failed: {error}"));
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (svn_to_git, git_to_svn),
        "{step}: unexpected cycle counts"
    );
}

/// One cycle that must stop with the named hold and change nothing.
async fn assert_held(pair: &QualifiedPair, reason: &str, before: &Untouched, step: &str) -> String {
    let error = pair
        .engine
        .run_sync_cycle()
        .await
        .expect_err("the cycle must hold");
    let detail = match &error {
        SyncError::HistoryBlocked {
            reason: held,
            detail,
        } if held == reason => detail.clone(),
        other => panic!("{step}: expected the hold {reason}, got {other:?}"),
    };
    assert_eq!(history_block_json(pair)["reason"], reason, "{step}");
    assert_eq!(
        &observe(pair),
        before,
        "{step}: the refusal changed something"
    );
    assert_eq!(
        git_output(&pair.bridge, &["status", "--porcelain"]),
        "",
        "{step}: the engine checkout is not clean after the refusal"
    );
    detail
}

/// A folder that holds `git` and nothing else: with it as `PATH`, `git lfs` is not
/// a command, as on a host where git-lfs was never installed.
fn path_without_git_lfs(pair: &QualifiedPair) -> std::ffi::OsString {
    let dir = pair.tmp.path().join("bin-without-git-lfs");
    std::fs::create_dir_all(&dir).unwrap();
    let git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let link = dir.join("git");
    if !link.exists() {
        std::os::unix::fs::symlink(git.trim(), &link).unwrap();
    }
    let probe = Command::new("git")
        .args(["lfs", "version"])
        .env("PATH", &dir)
        .output()
        .unwrap();
    assert!(
        !probe.status.success(),
        "git lfs must not be found through the reduced PATH"
    );
    dir.into_os_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn git_adds_then_modifies_an_lfs_file() {
    let pair = pair("lfs-git-add-modify").await;
    let remote = serve(&pair);

    // One commit tracks `*.bin` with Git LFS and adds a binary.
    let first = binary(40, 20_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "assets/model.bin", &first);
    developer_write(&pair, "notes.txt", b"about the model\n");
    let before = observe(&pair);
    let sha = developer_commit_all(&pair, "add an LFS binary");
    developer_push(&pair);
    assert_eq!(remote_blob(&pair, "assets/model.bin"), pointer_for(&first));

    cycle(&pair, 0, 1, "LFS add").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before.svn_youngest + 1);
    assert_eq!(mapping_count(&pair), before.mappings + 1);
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 1);
    let in_svn = svn_bytes(&pair, "assets/model.bin");
    assert_eq!(
        (sha256(&in_svn), in_svn.len()),
        (sha256(&first), first.len())
    );
    assert_pointer_with_object(&pair, &remote, "assets/model.bin", "LFS add");
    assert_eq!(remote_tip(&pair), sha, "Git gets no commit of its own");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "LFS add");
    assert_quiet(&pair, "LFS add").await;
    assert_eq!(mapping_count(&pair), before.mappings + 1);

    // The same file changes in Git.
    let second = binary(41, 31_000);
    developer_write(&pair, "assets/model.bin", &second);
    let sha = developer_commit_all(&pair, "modify the LFS binary");
    developer_push(&pair);
    cycle(&pair, 0, 1, "LFS modify").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before.svn_youngest + 2);
    assert_eq!(mapping_count(&pair), before.mappings + 2);
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 1);
    let in_svn = svn_bytes(&pair, "assets/model.bin");
    assert_eq!(
        (sha256(&in_svn), in_svn.len()),
        (sha256(&second), second.len())
    );
    assert_pointer_with_object(&pair, &remote, "assets/model.bin", "LFS modify");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "LFS modify");
    assert_quiet(&pair, "LFS modify").await;

    let clone = fresh_clone(&pair, &remote, "after LFS modify");
    assert_eq!(
        std::fs::read(clone.join("assets/model.bin")).unwrap(),
        second
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pointer_pushed_without_its_object_holds_until_the_object_is_uploaded() {
    let pair = pair("lfs-missing-object").await;
    let remote = serve(&pair);
    // The checkout already has the LFS filters, as on a pair that has carried
    // an LFS file before: advancing it runs the smudge filter.
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    let bytes = binary(42, 12_345);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "orphan.bin", &bytes);
    let before_push = observe(&pair);
    let sha = developer_commit_all(&pair, "pointer without its object");
    // Without the pre-push hook Git LFS uploads nothing.
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    assert_eq!(remote_blob(&pair, "orphan.bin"), pointer_for(&bytes));
    assert!(remote.object(&sha256(&bytes)).is_none());

    let before = observe(&pair);
    assert_eq!(before.svn_youngest, before_push.svn_youngest);
    let detail = assert_held(&pair, "lfs_object_missing", &before, "missing object").await;
    assert!(
        detail.contains("orphan.bin") && detail.contains(&sha256(&bytes)),
        "{detail}"
    );
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 0);
    // A repeat holds again and still writes nothing.
    assert_held(
        &pair,
        "lfs_object_missing",
        &before,
        "missing object, repeat",
    )
    .await;

    // The developer uploads the object; the pair's next cycle carries the commit.
    git_cli(&pair.developer, &["lfs", "push", "--all", "origin", "main"]);
    assert!(remote.object(&sha256(&bytes)).is_some());
    cycle(&pair, 0, 1, "after the upload").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before.svn_youngest + 1);
    assert_eq!(mapping_count(&pair), before.mappings + 1);
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 1);
    assert_eq!(svn_bytes(&pair, "orphan.bin"), bytes);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "after the upload");
    assert_quiet(&pair, "after the upload").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_object_the_server_holds_with_other_bytes_holds_the_pair() {
    let pair = pair("lfs-corrupt-object").await;
    let remote = serve(&pair);
    let bytes = binary(43, 9_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "damaged.bin", &bytes);
    let sha = developer_commit_all(&pair, "an object that will be damaged");
    developer_push(&pair);
    // Same length, other content: only the hash can tell.
    let object = remote.objects.join(sha256(&bytes));
    std::fs::write(&object, binary(44, 9_000)).unwrap();

    let before = observe(&pair);
    let detail = assert_held(&pair, "lfs_object_missing", &before, "damaged object").await;
    assert!(detail.contains("damaged.bin"), "{detail}");
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 0);

    // A damaged copy in the engine's own store is not trusted either.
    std::fs::write(&object, &bytes).unwrap();
    let local = reposync_core::lfs::local_lfs_object_path(&pair.bridge, &sha256(&bytes));
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, binary(45, 9_000)).unwrap();
    cycle(&pair, 0, 1, "after the server's object was repaired").await;
    assert_eq!(svn_bytes(&pair, "damaged.bin"), bytes);
    assert_eq!(std::fs::read(&local).unwrap(), bytes);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "after repair");
    assert_quiet(&pair, "after repair").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_adds_a_large_file_on_a_pair_imported_without_lfs() {
    let mut pair = pair("lfs-svn-large").await;
    let remote = serve(&pair);
    // The threshold is raised after the import: the checkout has no LFS filters.
    assert!(reposync_core::lfs::repo_lfs_ready(&pair.bridge).is_err());
    pair.engine.set_lfs_threshold_bytes(4096);

    let large = binary(50, 20_000);
    put(&pair, "media/large.dat", &large);
    put(&pair, "media/small.dat", &binary(51, 100));
    let svn_before = svn_youngest(&pair.svn_repo_root);
    commit(&pair, "a large and a small file");
    let mappings = mapping_count(&pair);
    cycle(&pair, 1, 0, "large SVN file").await;
    assert_eq!(mapping_count(&pair), mappings + 1);

    assert!(reposync_core::lfs::repo_lfs_ready(&pair.bridge).is_ok());
    assert_pointer_with_object(&pair, &remote, "media/large.dat", "large SVN file");
    assert_eq!(remote_blob(&pair, "media/small.dat"), binary(51, 100));
    let attributes = String::from_utf8(remote_blob(&pair, ".gitattributes")).unwrap();
    assert_eq!(
        attributes, "/media/large.dat filter=lfs diff=lfs merge=lfs -text\n",
        "the rule names the one path, not the extension"
    );
    assert_sides_equal_through_remote_lfs(&pair, &remote, "large SVN file");
    // The engine's commit and its attributes file do not come back to SVN.
    assert_quiet(&pair, "large SVN file").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), svn_before + 1);

    // A later small file of the same extension, and an edit of the first small
    // one, stay ordinary blobs.
    put(&pair, "media/other.dat", &binary(52, 300));
    put(&pair, "media/small.dat", &binary(53, 200));
    commit(&pair, "more small files");
    cycle(&pair, 1, 0, "small files of the same extension").await;
    assert_eq!(remote_blob(&pair, "media/other.dat"), binary(52, 300));
    assert_eq!(remote_blob(&pair, "media/small.dat"), binary(53, 200));
    assert_sides_equal_through_remote_lfs(&pair, &remote, "small files");

    let clone = fresh_clone(&pair, &remote, "large SVN file");
    assert_eq!(std::fs::read(clone.join("media/large.dat")).unwrap(), large);
    assert_quiet(&pair, "small files").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_edits_a_file_git_holds_as_a_pointer_and_the_round_trip_does_not_echo() {
    let pair = pair("lfs-round-trip").await;
    let remote = serve(&pair);
    let start = observe(&pair);

    // Git adds the file through LFS. The pair has no threshold.
    let first = binary(60, 15_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "scene.bin", &first);
    developer_commit_all(&pair, "Git adds an LFS file");
    developer_push(&pair);
    cycle(&pair, 0, 1, "Git add").await;
    assert_quiet(&pair, "Git add").await;

    // SVN edits it: Git gets a new pointer and the remote the new object.
    svn(&pair, &["update", "--quiet"]);
    let second = binary(61, 17_000);
    put(&pair, "scene.bin", &second);
    commit(&pair, "SVN edits the LFS file");
    cycle(&pair, 1, 0, "SVN edit").await;
    assert_pointer_with_object(&pair, &remote, "scene.bin", "SVN edit");
    assert_eq!(remote_blob(&pair, "scene.bin"), pointer_for(&second));
    assert_sides_equal_through_remote_lfs(&pair, &remote, "SVN edit");
    assert_quiet(&pair, "SVN edit").await;
    let clone = fresh_clone(&pair, &remote, "SVN edit");
    assert_eq!(std::fs::read(clone.join("scene.bin")).unwrap(), second);

    // Git edits it again: SVN gets the bytes.
    developer_pull(&pair);
    assert_eq!(
        std::fs::read(pair.developer.join("scene.bin")).unwrap(),
        second
    );
    let third = binary(62, 16_000);
    developer_write(&pair, "scene.bin", &third);
    developer_commit_all(&pair, "Git edits the LFS file");
    developer_push(&pair);
    cycle(&pair, 0, 1, "Git edit").await;
    assert_eq!(svn_bytes(&pair, "scene.bin"), third);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "Git edit");
    assert_quiet(&pair, "Git edit").await;

    // Three changes were made by people, one per step, and nothing else exists:
    // SVN has the two Git changes and its own edit, Git its two commits and one
    // from SVN, and each change has one mapping.
    assert_eq!(svn_youngest(&pair.svn_repo_root), start.svn_youngest + 3);
    assert_eq!(
        git_output(
            &pair.bare,
            &[
                "rev-list",
                "--count",
                &format!("{}..refs/heads/main", start.git_tip)
            ],
        ),
        "3"
    );
    assert_eq!(mapping_count(&pair), start.mappings + 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_git_lfs_a_git_pointer_is_held_before_svn_is_written() {
    let pair = pair("lfs-absent-git").await;
    let remote = serve(&pair);
    let bytes = binary(70, 8_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "tool.bin", &bytes);
    let sha = developer_commit_all(&pair, "an LFS file for a host without git-lfs");
    developer_push(&pair);

    pair.engine
        .set_lfs_probe_search_path(Some(path_without_git_lfs(&pair)));
    let before = observe(&pair);
    let detail = assert_held(&pair, "lfs_unavailable", &before, "no git-lfs, Git to SVN").await;
    assert!(
        detail.contains("Install git-lfs") && detail.contains("tool.bin"),
        "{detail}"
    );
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 0);
    assert!(
        reposync_core::lfs::repo_lfs_ready(&pair.bridge).is_err(),
        "nothing was installed in the checkout"
    );

    // With git-lfs installed the same commit is carried.
    pair.engine.set_lfs_probe_search_path(None);
    cycle(&pair, 0, 1, "git-lfs installed").await;
    assert_eq!(svn_bytes(&pair, "tool.bin"), bytes);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "git-lfs installed");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_git_lfs_a_pair_with_a_threshold_is_held_before_git_is_written() {
    let mut pair = pair("lfs-absent-svn").await;
    let remote = serve(&pair);
    pair.engine.set_lfs_threshold_bytes(4096);
    pair.engine
        .set_lfs_probe_search_path(Some(path_without_git_lfs(&pair)));

    let large = binary(71, 20_000);
    put(&pair, "big.iso", &large);
    commit(&pair, "a large file for a host without git-lfs");
    let before = observe(&pair);
    let detail = assert_held(&pair, "lfs_unavailable", &before, "no git-lfs, SVN to Git").await;
    assert!(detail.contains("Install git-lfs"), "{detail}");
    assert!(!pair.bridge.join("big.iso").exists());
    assert!(!pair.bridge.join(".gitattributes").exists());

    // A Git commit with no LFS content waits too: the pair cannot keep its
    // threshold on this host.
    developer_write(&pair, "plain.txt", b"plain\n");
    let sha = developer_commit_all(&pair, "plain Git change");
    developer_push(&pair);
    let before = observe(&pair);
    assert_held(
        &pair,
        "lfs_unavailable",
        &before,
        "no git-lfs, both pending",
    )
    .await;
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 0);

    // A pair with no threshold and a rule in Git needs git-lfs for that file only.
    pair.engine.set_lfs_probe_search_path(None);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count + stats.git_to_svn_count, 2);
    assert_pointer_with_object(&pair, &remote, "big.iso", "git-lfs installed");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "git-lfs installed");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_git_lfs_an_svn_edit_of_a_pointer_file_is_held() {
    let pair = pair("lfs-absent-svn-edit").await;
    let remote = serve(&pair);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "part.bin", &binary(72, 6_000));
    developer_commit_all(&pair, "Git adds an LFS file");
    developer_push(&pair);
    cycle(&pair, 0, 1, "Git add").await;

    // The pair has no threshold, so only this file's rule asks for Git LFS.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "part.bin", &binary(73, 7_000));
    commit(&pair, "SVN edits the LFS file");
    pair.engine
        .set_lfs_probe_search_path(Some(path_without_git_lfs(&pair)));
    let before = observe(&pair);
    assert_held(
        &pair,
        "lfs_unavailable",
        &before,
        "SVN edit without git-lfs",
    )
    .await;

    pair.engine.set_lfs_probe_search_path(None);
    cycle(&pair, 1, 0, "git-lfs installed").await;
    assert_pointer_with_object(&pair, &remote, "part.bin", "git-lfs installed");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "git-lfs installed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_only_moves_a_file_into_lfs_writes_nothing_to_svn() {
    let pair = pair("lfs-migrate").await;
    let remote = serve(&pair);
    let bytes = binary(80, 10_000);

    // The file starts as an ordinary blob, then the rule arrives on its own.
    developer_write(&pair, "texture.bin", &bytes);
    developer_commit_all(&pair, "an ordinary binary");
    developer_push(&pair);
    cycle(&pair, 0, 1, "ordinary binary").await;
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    git_cli(&pair.developer, &["add", ".gitattributes"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "track *.bin"]);
    developer_push(&pair);
    cycle(&pair, 0, 1, "the rule").await;
    assert_eq!(remote_blob(&pair, "texture.bin"), bytes);

    // Now the blob becomes a pointer and nothing else changes.
    git_cli(&pair.developer, &["add", "--renormalize", "texture.bin"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "move into LFS"],
    );
    let sha = get_head_sha(&pair.developer);
    developer_push(&pair);
    assert_eq!(remote_blob(&pair, "texture.bin"), pointer_for(&bytes));
    let before = observe(&pair);

    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 0);
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        before.svn_youngest,
        "the migration wrote to SVN"
    );
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 0);
    // It is recorded as handled with no SVN target, with the proof of equality.
    let receipt: String = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT value FROM kv_state WHERE key LIKE 'handled_git_no_target_%' AND key LIKE ?1",
            [format!("%{sha}")],
            |row| row.get(0),
        )
        .expect("a no-target receipt for the migration commit");
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["outcome"], "no_svn_delta", "{receipt}");
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .1,
        sha
    );
    assert_eq!(svn_bytes(&pair, "texture.bin"), bytes);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "migration");
    assert_quiet(&pair, "migration").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn other_filters_and_partial_pointers_stay_held() {
    let pair = pair("lfs-other-filter").await;
    let _remote = serve(&pair);
    let bytes = binary(81, 5_000);

    // Pointer text under a filter that is not Git LFS.
    developer_write(&pair, ".gitattributes", b"*.enc filter=crypt\n");
    developer_write(&pair, "secret.enc", &pointer_for(&bytes));
    developer_commit_all(&pair, "pointer text under another filter");
    // Git LFS's own pre-push hook would refuse to push pointer text with no object.
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    let before = observe(&pair);
    assert_held(
        &pair,
        "unsupported_git_semantics",
        &before,
        "another filter",
    )
    .await;

    // A pointer cut short under the LFS filter is not replaced by anything.
    let pair = pair_with_partial_pointer().await;
    let before = observe(&pair);
    let detail = assert_held(
        &pair,
        "unsupported_git_semantics",
        &before,
        "partial pointer",
    )
    .await;
    assert!(detail.contains("cut.bin"), "{detail}");
}

async fn pair_with_partial_pointer() -> QualifiedPair {
    let pair = pair("lfs-partial-pointer").await;
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    git_cli(&pair.developer, &["add", ".gitattributes"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "track *.bin"]);
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
    cycle(&pair, 0, 1, "the rule").await;
    // The clean filter leaves text that is not a complete pointer as it is.
    let mut partial = pointer_for(&binary(82, 4_000));
    partial.truncate(partial.len() - 12);
    developer_write(&pair, "cut.bin", &partial);
    git_cli(&pair.developer, &["add", "cut.bin"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "a partial pointer"],
    );
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
    pair
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_the_server_refuses_holds_before_the_branch_moves() {
    let mut pair = pair("lfs-upload-refused").await;
    // Every upload is sent to a port nothing listens on.
    let remote = serve_with(&pair, Some("http://127.0.0.1:9/refused"));
    pair.engine.set_lfs_threshold_bytes(4096);
    let large = binary(90, 20_000);
    put(&pair, "refused.dat", &large);
    commit(&pair, "a large file the server will not take");
    let before = observe(&pair);
    let detail = assert_held(&pair, "lfs_upload_failed", &before, "refused upload").await;
    assert!(detail.contains("could not be uploaded"), "{detail}");
    assert!(remote.object(&sha256(&large)).is_none());
    assert_eq!(get_head_sha(&pair.bridge), before.git_tip);
    assert!(!pair.bridge.join("refused.dat").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_that_git_would_commit_whole_is_held() {
    let mut pair = pair("lfs-fat-blob").await;
    let remote = serve(&pair);
    pair.engine.set_lfs_threshold_bytes(4096);
    // The checkout has an LFS clean filter that does not make pointers.
    let passthrough =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/passthrough_filter_process.py");
    git_cli(&pair.bridge, &["config", "filter.lfs.clean", "cat"]);
    git_cli(&pair.bridge, &["config", "filter.lfs.smudge", "cat"]);
    git_cli(
        &pair.bridge,
        &[
            "config",
            "filter.lfs.process",
            &format!("python3 {}", passthrough.display()),
        ],
    );
    let large = binary(91, 20_000);
    put(&pair, "whole.dat", &large);
    commit(&pair, "a large file");
    let before = observe(&pair);
    let detail = assert_held(&pair, "lfs_pointer_not_committed", &before, "fat blob").await;
    assert!(detail.contains("whole.dat"), "{detail}");
    assert_eq!(get_head_sha(&pair.bridge), before.git_tip);
    assert!(remote.object(&sha256(&large)).is_none());

    // With the real filters the same revision is carried as a pointer.
    git_cli(&pair.bridge, &["lfs", "install", "--local", "--force"]);
    cycle(&pair, 1, 0, "real filters").await;
    assert_pointer_with_object(&pair, &remote, "whole.dat", "real filters");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_svn_revision_converts_a_file_git_stored_whole_under_an_lfs_rule() {
    let pair = pair("lfs-unconverted").await;
    let remote = serve(&pair);
    let bytes = binary(92, 10_000);
    developer_write(&pair, "sprite.bin", &bytes);
    developer_commit_all(&pair, "an ordinary binary");
    developer_push(&pair);
    cycle(&pair, 0, 1, "ordinary binary").await;
    // The rule arrives and the file is not converted: Git now reports it as
    // modified in every checkout that has the LFS filters.
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    git_cli(&pair.developer, &["add", ".gitattributes"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "track *.bin"]);
    developer_push(&pair);
    cycle(&pair, 0, 1, "the rule").await;
    assert_eq!(remote_blob(&pair, "sprite.bin"), bytes);
    // That report is not local work: the pair goes on, and a repeat is idle.
    assert_quiet(&pair, "unconverted file").await;

    // The next SVN revision is committed with `git add`, which converts the
    // file as it would for any committer. Its object reaches the remote too.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "readme.txt", b"unrelated\n");
    commit(&pair, "an unrelated SVN change");
    cycle(&pair, 1, 0, "unrelated SVN change").await;
    assert_eq!(remote_blob(&pair, "sprite.bin"), pointer_for(&bytes));
    assert_pointer_with_object(&pair, &remote, "sprite.bin", "converted");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "converted");
    assert_quiet(&pair, "converted").await;
}
