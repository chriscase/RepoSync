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

/// The id of the blob the Git remote stores for `path` at the branch tip.
fn remote_blob_id(pair: &QualifiedPair, path: &str) -> String {
    let literal = format!(":(literal){path}");
    let entry = git_output(&pair.bare, &["ls-tree", "refs/heads/main", "--", &literal]);
    entry
        .split_whitespace()
        .nth(2)
        .unwrap_or_else(|| panic!("'{path}' is not at the Git remote tip: {entry:?}"))
        .to_string()
}

/// The paths at which the commit at the Git remote's tip differs from its
/// parent, sorted. No rename is inferred.
fn paths_changed_by_remote_tip(pair: &QualifiedPair) -> Vec<String> {
    let output = Command::new("git")
        .current_dir(&pair.bare)
        .args(["diff-tree", "-r", "--no-renames", "--name-only", "-z"])
        .args(["refs/heads/main^", "refs/heads/main"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let mut paths: Vec<String> = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8(path.to_vec()).unwrap())
        .collect();
    paths.sort();
    paths
}

/// Write `path` in the engine's checkout again with the bytes it already
/// holds. Its timestamp is then not older than the index, so Git compares the
/// file through the clean filter instead of trusting its cache: the state in
/// which a `git add` of everything would take the file. What the engine
/// commits must not depend on it, so the tests bring it about every time.
fn make_git_compare(pair: &QualifiedPair, path: &str) {
    let target = pair.bridge.join(path);
    let bytes = std::fs::read(&target).unwrap();
    std::fs::write(&target, bytes).unwrap();
}

/// A pair whose Git remote stores `sprite.bin` whole under a `*.bin` Git LFS
/// rule: the rule arrived in a later commit and the file was not converted.
async fn pair_with_a_file_stored_whole_under_an_lfs_rule(
    label: &str,
    bytes: &[u8],
) -> (QualifiedPair, LfsRemote) {
    let pair = pair(label).await;
    let remote = serve(&pair);
    developer_write(&pair, "sprite.bin", bytes);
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
    (pair, remote)
}

/// A file Git stores whole under a Git LFS rule stays exactly as Git has it
/// while SVN revisions that do not touch it are carried: an SVN-derived commit
/// holds the paths its revision changed and nothing else. The file is
/// converted when, and only when, an SVN revision writes that path.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_revision_converts_a_file_git_stored_whole_under_an_lfs_rule_only_by_writing_it() {
    let bytes = binary(92, 10_000);
    let (pair, remote) =
        pair_with_a_file_stored_whole_under_an_lfs_rule("lfs-unconverted", &bytes).await;
    let whole = remote_blob_id(&pair, "sprite.bin");
    // Git's report of the file is not local work: the pair goes on, and a
    // repeat is idle.
    assert_quiet(&pair, "unconverted file").await;
    make_git_compare(&pair, "sprite.bin");
    assert_eq!(
        bridge_status(&pair),
        "M sprite.bin",
        "Git reports the unconverted file as modified"
    );
    assert_quiet(&pair, "unconverted file reported as modified").await;

    // SVN revisions that do not touch the file: each is carried, and the file
    // is the same blob in every new commit, whether or not Git would compare it.
    svn(&pair, &["update", "--quiet"]);
    for (round, compared) in [(1, true), (2, false), (3, true), (4, true)] {
        let step = format!("unrelated SVN change {round}");
        let name = format!("notes/readme-{round}.txt");
        put(&pair, &name, format!("unrelated {round}\n").as_bytes());
        commit(&pair, &step);
        if compared {
            make_git_compare(&pair, "sprite.bin");
        }
        cycle(&pair, 1, 0, &step).await;
        assert_eq!(
            paths_changed_by_remote_tip(&pair),
            [name.as_str()],
            "{step}"
        );
        assert_eq!(remote_blob_id(&pair, "sprite.bin"), whole, "{step}");
        assert_eq!(remote_blob(&pair, "sprite.bin"), bytes, "{step}");
        assert_eq!(get_head_sha(&pair.bridge), remote_tip(&pair), "{step}");
        assert_eq!(
            std::fs::read(pair.bridge.join("sprite.bin")).unwrap(),
            bytes,
            "{step}"
        );
        assert_quiet(&pair, &step).await;
        assert_eq!(remote_blob_id(&pair, "sprite.bin"), whole, "{step}, repeat");
    }
    assert_eq!(svn_bytes(&pair, "sprite.bin"), bytes);

    // An SVN revision that edits the file writes that path: it is cleaned into
    // a pointer like any file under the rule, and its object is uploaded.
    let edited = binary(93, 11_000);
    put(&pair, "sprite.bin", &edited);
    commit(&pair, "SVN edits the file");
    cycle(&pair, 1, 0, "SVN edits the file").await;
    assert_eq!(paths_changed_by_remote_tip(&pair), ["sprite.bin"]);
    assert_eq!(remote_blob(&pair, "sprite.bin"), pointer_for(&edited));
    assert_pointer_with_object(&pair, &remote, "sprite.bin", "converted");
    assert_sides_equal_through_remote_lfs(&pair, &remote, "converted");
    assert_quiet(&pair, "converted").await;
    fresh_clone(&pair, &remote, "converted");
}

/// One SVN revision deletes a file, removes a directory and adds files whose
/// names are options, patterns and non-ASCII text, while the checkout holds an
/// unrelated file that Git would take if everything were staged. The commit
/// holds exactly the revision's paths.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_revision_with_deletions_and_odd_names_is_staged_exactly() {
    let bytes = binary(94, 6_000);
    let (pair, _remote) =
        pair_with_a_file_stored_whole_under_an_lfs_rule("lfs-exact-staging", &bytes).await;
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "old.txt", b"to be deleted\n");
    put(&pair, "gone dir/a.txt", b"a\n");
    put(&pair, "gone dir/sub/b.txt", b"b\n");
    put(&pair, "a1.txt", b"matched by a pattern-like name\n");
    put(&pair, "kept.txt", b"kept\n");
    commit(&pair, "files to delete later");
    make_git_compare(&pair, "sprite.bin");
    cycle(&pair, 1, 0, "files to delete later").await;
    let whole = remote_blob_id(&pair, "sprite.bin");
    let kept = remote_blob_id(&pair, "kept.txt");
    let pattern_matched = remote_blob_id(&pair, "a1.txt");

    let added = [
        "-n",
        "--all",
        "a*.txt",
        "sp ace/[x]?.txt",
        "caf\u{e9}/na\u{ef}ve \u{2603}.txt",
        "old.txt.d/inside.txt",
    ];
    svn(&pair, &["rm", "--quiet", "--", "old.txt", "gone dir"]);
    for name in added {
        put(&pair, name, format!("new at {name}\n").as_bytes());
    }
    commit(&pair, "deletions and odd names");
    make_git_compare(&pair, "sprite.bin");
    assert_eq!(bridge_status(&pair), "M sprite.bin");
    cycle(&pair, 1, 0, "deletions and odd names").await;

    let mut expected: Vec<String> = added.iter().map(|name| name.to_string()).collect();
    expected.extend(["old.txt", "gone dir/a.txt", "gone dir/sub/b.txt"].map(str::to_string));
    expected.sort();
    assert_eq!(paths_changed_by_remote_tip(&pair), expected);
    let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
    for name in added {
        assert_eq!(
            tree.get(name).map(Vec::as_slice),
            Some(format!("new at {name}\n").as_bytes()),
            "{name}"
        );
    }
    for gone in ["old.txt", "gone dir/a.txt", "gone dir/sub/b.txt"] {
        assert!(!tree.contains_key(gone), "{gone} is still in Git");
    }
    assert_eq!(remote_blob_id(&pair, "sprite.bin"), whole);
    assert_eq!(remote_blob_id(&pair, "kept.txt"), kept);
    assert_eq!(remote_blob_id(&pair, "a1.txt"), pattern_matched);
    assert_eq!(get_head_sha(&pair.bridge), remote_tip(&pair));
    assert!(!pair.bridge.join("gone dir").exists());
    assert_quiet(&pair, "deletions and odd names").await;
    assert_eq!(remote_blob_id(&pair, "sprite.bin"), whole);
}

// ---------------------------------------------------------------------------
// The checkout never smudges: what each kind of blob gives SVN, decided before
// the checkout moves
// ---------------------------------------------------------------------------

/// Skip exactly `held`, which must be the oldest pending commit the service offers.
fn skip_held(pair: &QualifiedPair, held: &str) {
    use reposync_core::skip_commit::{build_skip_context, execute_exact_skip, SkipCommitRequest};
    let tip = remote_tip(pair);
    let context = build_skip_context(pair.engine.db(), &pair.repo_id, &pair.bridge, Some(&tip))
        .unwrap_or_else(|refusal| panic!("no skip context: {}", refusal.message()));
    assert_eq!(
        context
            .pending_commits
            .iter()
            .find(|commit| !commit.excluded)
            .map(|commit| commit.sha.as_str()),
        Some(held),
        "the held commit is the first one offered for a skip"
    );
    execute_exact_skip(
        pair.engine.db(),
        &pair.repo_id,
        &pair.bridge,
        &tip,
        None,
        &SkipCommitRequest {
            pinned_cursor: context.pinned_cursor,
            selected_commits: vec![held.to_string()],
            expected_remote_tip: tip.clone(),
            expected_bridge_tip: None,
            reason: "the pointer is not carried".into(),
        },
    )
    .unwrap_or_else(|refusal| panic!("skip refused: {}", refusal.message()));
}

/// Commit `bytes` at `path` in the developer's clone and push the commit without
/// Git LFS's pre-push hook, so that nothing is uploaded. The Git remote must then
/// store exactly `bytes` there: the clean filter leaves pointer text as it is.
fn developer_push_exact(pair: &QualifiedPair, path: &str, bytes: &[u8], message: &str) -> String {
    developer_write(pair, path, bytes);
    git_cli(&pair.developer, &["add", "--", path]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", message]);
    let sha = get_head_sha(&pair.developer);
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    assert_eq!(
        String::from_utf8_lossy(&remote_blob(pair, path)),
        String::from_utf8_lossy(bytes),
        "the Git remote stores '{path}' exactly as it was written"
    );
    sha
}

/// Track `*.bin` with Git LFS in a commit of its own and carry it.
async fn track_bin(pair: &QualifiedPair) {
    developer_write(pair, ".gitattributes", TRACK_BIN.as_bytes());
    git_cli(&pair.developer, &["add", ".gitattributes"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "track *.bin"]);
    developer_push(pair);
    cycle(pair, 0, 1, "the rule").await;
}

/// Three cycles in a row stop with the same named hold. Each leaves SVN, the Git
/// remote and the mappings as they were and the checkout clean. The checkout is
/// on the Git remote's tip: it moves without running the LFS filter, so it can
/// hold any blob, and a commit can only be skipped once the checkout has it.
async fn assert_held_three_times(pair: &QualifiedPair, reason: &str, step: &str) -> String {
    let before = observe(pair);
    let mut detail = String::new();
    for attempt in ["first", "second", "third"] {
        detail = assert_held(pair, reason, &before, &format!("{step}, {attempt} cycle")).await;
        assert_eq!(
            get_head_sha(&pair.bridge),
            before.git_tip,
            "{step}, {attempt} cycle: the checkout is not on the remote tip"
        );
    }
    detail
}

fn svn_has(pair: &QualifiedPair, path: &str) -> bool {
    super::svn_content_parity::svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))
        .contains_key(path)
}

fn bridge_status(pair: &QualifiedPair) -> String {
    git_output(&pair.bridge, &["status", "--porcelain"])
}

fn in_local_store(pair: &QualifiedPair, oid: &str) -> bool {
    reposync_core::lfs::local_lfs_object_path(&pair.bridge, oid).exists()
}

/// Finding 1, the object absent. A complete pointer under an LFS rule declares
/// 3 GiB. The checkout has the LFS filters and hooks, as after an import with
/// LFS, so a reset that smudged would ask for the object and stop half way. The
/// reset does not smudge: the checkout holds the pointer and stays clean.
#[tokio::test(flavor = "multi_thread")]
async fn a_pointer_above_the_size_cap_is_held_with_nothing_downloaded_and_a_skip_releases_the_pair()
{
    let pair = pair("lfs-too-large").await;
    let _remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;

    let oid = sha256(b"an object nobody has");
    let pointer =
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 3221225472\n");
    let held = developer_push_exact(&pair, "huge.bin", pointer.as_bytes(), "a pointer for 3 GiB");
    let detail = assert_held_three_times(&pair, "lfs_object_too_large", "3 GiB pointer").await;
    assert!(
        detail.contains("huge.bin")
            && detail.contains(&held)
            && detail.contains("3221225472")
            && detail.contains("Nothing was downloaded")
            && detail.contains("Skipping this commit"),
        "{detail}"
    );
    assert_eq!(
        std::fs::read(pair.bridge.join("huge.bin")).unwrap(),
        pointer.as_bytes(),
        "the checkout holds the blob's own bytes"
    );
    assert!(!in_local_store(&pair, &oid));
    assert!(!svn_has(&pair, "huge.bin"));
    assert_eq!(git_to_svn_applied_count(&pair, &held), 0);

    // The skip the hold text promises releases the pair, by itself.
    let svn_before = svn_youngest(&pair.svn_repo_root);
    skip_held(&pair, &held);
    cycle(&pair, 0, 0, "the skip alone").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), svn_before);
    assert_eq!(get_head_sha(&pair.bridge), held);
    // The checkout holds the blob's own bytes: nothing was smudged.
    assert_eq!(
        std::fs::read(pair.bridge.join("huge.bin")).unwrap(),
        pointer.as_bytes()
    );
    assert_eq!(bridge_status(&pair), "");
    assert!(!svn_has(&pair, "huge.bin"), "pointer text reached SVN");
    assert!(!in_local_store(&pair, &oid));
    assert_quiet(&pair, "after the skip").await;

    // Later work flows in both directions.
    developer_write(&pair, "after.txt", b"after the skip\n");
    let later = developer_commit_all(&pair, "a later Git change");
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    cycle(&pair, 0, 1, "a later Git commit").await;
    assert_eq!(git_to_svn_applied_count(&pair, &later), 1);
    assert_eq!(svn_bytes(&pair, "after.txt"), b"after the skip\n");
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "from-svn.txt", b"from SVN\n");
    commit(&pair, "a later SVN change");
    cycle(&pair, 1, 0, "a later SVN revision").await;
    assert_eq!(remote_blob(&pair, "from-svn.txt"), b"from SVN\n");
    assert_eq!(remote_blob(&pair, "huge.bin"), pointer.as_bytes());
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "at the end").await;
}

/// Finding 1, the object present. The LFS server holds the object; above the cap
/// it is never downloaded, and "Nothing was downloaded" is true.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_above_the_size_cap_is_not_downloaded_although_the_server_holds_it() {
    let pair = pair("lfs-too-large-present").await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;

    let bytes = binary(100, 5_000);
    let oid = sha256(&bytes);
    developer_write(&pair, "big.bin", &bytes);
    let held = developer_commit_all(&pair, "an object above the cap");
    developer_push(&pair);
    assert!(remote.object(&oid).is_some());
    assert_eq!(remote_blob(&pair, "big.bin"), pointer_for(&bytes));

    // The cap is 1 GiB; the fixture lowers it so that no such file is needed.
    pair.engine.set_lfs_object_max_bytes(Some(1_000));
    let detail = assert_held_three_times(&pair, "lfs_object_too_large", "above the cap").await;
    assert!(
        detail.contains("big.bin")
            && detail.contains(&held)
            && detail.contains("Nothing was downloaded"),
        "{detail}"
    );
    assert!(
        !in_local_store(&pair, &oid),
        "the object was downloaded although the hold says it was not"
    );
    assert_eq!(
        std::fs::read(pair.bridge.join("big.bin")).unwrap(),
        pointer_for(&bytes),
        "the checkout holds the pointer, not the object"
    );
    assert!(!svn_has(&pair, "big.bin"));

    // The skip releases this pair too; the file stays out of SVN.
    skip_held(&pair, &held);
    cycle(&pair, 0, 0, "the skip alone").await;
    assert_eq!(
        std::fs::read(pair.bridge.join("big.bin")).unwrap(),
        pointer_for(&bytes),
        "the checkout holds the pointer, not the object"
    );
    assert!(!in_local_store(&pair, &oid));
    assert_eq!(bridge_status(&pair), "");
    assert!(!svn_has(&pair, "big.bin"));

    // An object within the cap is carried as before.
    pair.engine.set_lfs_object_max_bytes(None);
    let small = binary(101, 4_000);
    developer_write(&pair, "small.bin", &small);
    developer_commit_all(&pair, "an object within the cap");
    developer_push(&pair);
    cycle(&pair, 0, 1, "within the cap").await;
    assert_eq!(svn_bytes(&pair, "small.bin"), small);
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "within the cap").await;
}

/// The forms Git LFS 3.4.1 reads as a pointer (`git lfs pointer --check` exits 0
/// and `git lfs smudge` writes the object) that RepoSync does not carry.
fn pointer_forms(oid: &str, size: usize) -> Vec<(&'static str, Vec<u8>)> {
    const V1: &str = "version https://git-lfs.github.com/spec/v1";
    let forms = [
        (
            "hawser",
            format!("version https://hawser.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n"),
        ),
        (
            "git-media",
            format!("version http://git-media.io/v/2\noid sha256:{oid}\nsize {size}\n"),
        ),
        (
            "no-final-newline",
            format!("{V1}\noid sha256:{oid}\nsize {size}"),
        ),
        (
            "crlf",
            format!("{V1}\r\noid sha256:{oid}\r\nsize {size}\r\n"),
        ),
        (
            "trailing-blank-line",
            format!("{V1}\noid sha256:{oid}\nsize {size}\n\n"),
        ),
        (
            "leading-blank-line",
            format!("\n{V1}\noid sha256:{oid}\nsize {size}\n"),
        ),
        (
            "leading-zero-size",
            format!("{V1}\noid sha256:{oid}\nsize 0{size}\n"),
        ),
        (
            "extension-line",
            format!("{V1}\next-0-other sha256:{oid}\noid sha256:{oid}\nsize {size}\n"),
        ),
    ];
    forms
        .into_iter()
        .map(|(name, text)| (name, text.into_bytes()))
        .collect()
}

/// Findings 2 and 3. Each form is committed under the LFS rule on a checkout that
/// has the LFS filters. With the object on the server a smudging reset would
/// write the object and leave the file modified; without it the reset would fail.
/// Neither happens: the reset runs no filter, so the checkout holds the blob's
/// own bytes and is clean; the commit is held by name; SVN never receives
/// pointer text; and the skip the hold promises releases the pair.
async fn pointer_forms_are_held(label: &str, object_present: bool) {
    let pair = pair(label).await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;

    let mut payloads = Vec::new();
    for (index, (name, _)) in pointer_forms(&"0".repeat(64), 1).into_iter().enumerate() {
        let payload = binary(110 + index as u8, 3_000 + index);
        let oid = sha256(&payload);
        let text = pointer_forms(&oid, payload.len()).remove(index).1;
        // Git LFS itself reads the form as a pointer: that is why it must be held.
        assert!(
            reposync_core::lfs::git_lfs_reads_as_pointer(&pair.developer, &text, None).unwrap(),
            "{name}: Git LFS does not read this form as a pointer"
        );
        assert!(reposync_core::lfs::canonical_lfs_pointer(&text).is_none());
        if object_present {
            std::fs::write(remote.objects.join(&oid), &payload).unwrap();
        }
        let path = format!("form-{name}.bin");
        let held = developer_push_exact(&pair, &path, &text, &format!("pointer form {name}"));
        let detail = assert_held_three_times(&pair, "lfs_pointer_not_canonical", name).await;
        assert!(
            detail.contains(&path)
                && detail.contains(&held)
                && detail.contains("Nothing was downloaded")
                && detail.contains("Skipping this commit"),
            "{name}: {detail}"
        );
        assert_eq!(
            std::fs::read(pair.bridge.join(&path)).unwrap(),
            text,
            "{name}: the checkout does not hold the blob's own bytes"
        );
        assert!(!in_local_store(&pair, &oid), "{name}: downloaded");
        assert!(!svn_has(&pair, &path), "{name}: pointer text reached SVN");
        assert_eq!(git_to_svn_applied_count(&pair, &held), 0, "{name}");

        let svn_before = svn_youngest(&pair.svn_repo_root);
        skip_held(&pair, &held);
        cycle(&pair, 0, 0, &format!("{name}: the skip alone")).await;
        assert_eq!(svn_youngest(&pair.svn_repo_root), svn_before, "{name}");
        assert_eq!(get_head_sha(&pair.bridge), held, "{name}");
        assert_eq!(
            std::fs::read(pair.bridge.join(&path)).unwrap(),
            text,
            "{name}: the checkout does not hold the blob's own bytes"
        );
        assert_eq!(
            bridge_status(&pair),
            "",
            "{name}: the checkout is not clean"
        );
        assert!(!svn_has(&pair, &path), "{name}: pointer text reached SVN");
        assert!(!in_local_store(&pair, &oid), "{name}: downloaded");
        assert_quiet(&pair, &format!("{name}: after the skip")).await;
        payloads.push((path, payload));
    }

    // The Git side stores one of the files through Git LFS in the usual form:
    // that commit is carried, and SVN gets the object's bytes.
    let (path, payload) = &payloads[0];
    developer_write(&pair, path, payload);
    developer_commit_all(&pair, "the file again, through Git LFS");
    developer_push(&pair);
    assert_eq!(remote_blob(&pair, path), pointer_for(payload));
    cycle(&pair, 0, 1, "the usual form").await;
    assert_eq!(&svn_bytes(&pair, path), payload);
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "the usual form").await;

    // SVN work still reaches Git, and the skipped files stay as they are.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "from-svn.txt", b"from SVN\n");
    commit(&pair, "a later SVN change");
    cycle(&pair, 1, 0, "a later SVN revision").await;
    assert_eq!(remote_blob(&pair, "from-svn.txt"), b"from SVN\n");
    for (path, _) in &payloads[1..] {
        assert!(!svn_has(&pair, path), "{path} reached SVN");
    }
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "at the end").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pointer_forms_git_lfs_reads_are_held_by_name_when_the_object_is_on_the_server() {
    pointer_forms_are_held("lfs-forms-present", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pointer_forms_git_lfs_reads_are_held_by_name_when_the_object_is_missing() {
    pointer_forms_are_held("lfs-forms-absent", false).await;
}

/// Finding 2 as it was reproduced: the pre-release `hawser` version line, the
/// object on the server. SVN received the 128 bytes of pointer text with a
/// mapping. It now receives nothing until the file is stored in the usual form.
#[tokio::test(flavor = "multi_thread")]
async fn a_pointer_with_the_hawser_version_line_never_reaches_svn_as_text() {
    let pair = pair("lfs-hawser").await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;
    let payload = binary(120, 6_000);
    let oid = sha256(&payload);
    std::fs::write(remote.objects.join(&oid), &payload).unwrap();
    let text = format!(
        "version https://hawser.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        payload.len()
    );
    let held = developer_push_exact(&pair, "old.bin", text.as_bytes(), "a hawser pointer");
    let mappings = mapping_count(&pair);
    let detail = assert_held_three_times(&pair, "lfs_pointer_not_canonical", "hawser").await;
    assert!(
        detail.contains("old.bin") && detail.contains(&held),
        "{detail}"
    );
    assert!(!svn_has(&pair, "old.bin"));
    assert_eq!(mapping_count(&pair), mappings);
    assert!(!in_local_store(&pair, &oid));
    assert_eq!(
        std::fs::read(pair.bridge.join("old.bin")).unwrap(),
        text.as_bytes()
    );
    assert_eq!(bridge_status(&pair), "");
}

/// A blob padded with blank lines beyond what Git LFS reads is still a pointer to
/// Git LFS, and its clean filter would rewrite the blob. It is held like the
/// others, and after the skip the checkout holds the blob's bytes: Git may then
/// report the untouched file as modified, which the engine recognises without
/// running a filter, so the pair is not stopped as `local_dirty`.
#[tokio::test(flavor = "multi_thread")]
async fn a_padded_pointer_is_held_and_after_the_skip_is_not_local_work() {
    let pair = pair("lfs-padded").await;
    let _remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;
    let payload = binary(121, 2_000);
    let mut text = pointer_for(&payload);
    text.extend(vec![b'\n'; 2_000]);
    assert!(reposync_core::lfs::git_lfs_reads_as_pointer(&pair.developer, &text, None).unwrap());
    // Git LFS's clean filter would turn this text into another pointer, so the
    // blob is written as it is.
    developer_write(&pair, "padded.bin", &text);
    git_cli(
        &pair.developer,
        &[
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.required=false",
            "add",
            "--",
            "padded.bin",
        ],
    );
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "a padded pointer"],
    );
    let held = get_head_sha(&pair.developer);
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    assert_eq!(remote_blob(&pair, "padded.bin"), text);

    // The checkout moves and holds the blob's bytes, which Git may report as
    // modified at once. Every cycle still raises the same hold, not `local_dirty`.
    let before = observe(&pair);
    for attempt in ["first", "second", "third"] {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "lfs_pointer_not_canonical"
                    && detail.contains("padded.bin")
                    && detail.contains(&held)),
            "{attempt}: {error:?}"
        );
        assert_eq!(observe(&pair), before, "{attempt}");
        assert_eq!(get_head_sha(&pair.bridge), held, "{attempt}");
        assert_eq!(
            std::fs::read(pair.bridge.join("padded.bin")).unwrap(),
            text,
            "{attempt}"
        );
        // Written again with the same bytes, so that Git compares the file.
        std::fs::write(pair.bridge.join("padded.bin"), &text).unwrap();
        assert_eq!(bridge_status(&pair), "M padded.bin", "{attempt}");
    }
    skip_held(&pair, &held);
    cycle(&pair, 0, 0, "the skip alone").await;
    assert_eq!(std::fs::read(pair.bridge.join("padded.bin")).unwrap(), text);
    assert_eq!(bridge_status(&pair), "M padded.bin");
    assert_quiet(&pair, "reported as modified").await;
    assert_quiet(&pair, "reported as modified, repeat").await;
    assert!(!svn_has(&pair, "padded.bin"));
    // A file there that really differs is local work.
    std::fs::write(pair.bridge.join("padded.bin"), b"changed by hand\n").unwrap();
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::HistoryBlocked { reason, .. } if reason == "local_dirty"),
        "{error:?}"
    );
}

/// Finding 4, and the same text arriving from Git. Pointer text on a path that no
/// LFS rule covers is literal text in both directions. With `hooks`, the checkout
/// has Git LFS's hooks, as an import with LFS leaves them: the pre-push hook
/// refuses pointer text it has no object for, so the engine's push must not run
/// it. Without, the pair has only carried an LFS file before.
async fn pointer_text_without_a_rule_is_literal(label: &str, hooks: bool) {
    let pair = pair(label).await;
    let remote = serve(&pair);
    if hooks {
        git_cli(&pair.bridge, &["lfs", "install", "--local"]);
        assert!(pair.bridge.join(".git/hooks/pre-push").exists());
    }
    // The pair carries an LFS file first.
    let asset = binary(130, 9_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "asset.bin", &asset);
    developer_commit_all(&pair, "an LFS file");
    developer_push(&pair);
    cycle(&pair, 0, 1, "an LFS file").await;
    assert_eq!(svn_bytes(&pair, "asset.bin"), asset);
    assert!(reposync_core::lfs::repo_lfs_ready(&pair.bridge).is_ok());
    if !hooks {
        for hook in ["pre-push", "post-checkout", "post-commit", "post-merge"] {
            assert!(
                !pair.bridge.join(".git/hooks").join(hook).exists(),
                "ongoing sync wrote the {hook} hook"
            );
        }
    }

    // SVN adds a text file that holds complete pointer text, for an object that
    // exists nowhere, and one in the pre-release form.
    svn(&pair, &["update", "--quiet"]);
    let from_svn = pointer_for(&binary(131, 7_000));
    let hawser = format!(
        "version https://hawser.github.com/spec/v1\noid sha256:{}\nsize 12\n",
        sha256(b"nowhere")
    );
    put(&pair, "notes/pointer.txt", &from_svn);
    put(&pair, "notes/old-pointer.txt", hawser.as_bytes());
    commit(&pair, "text files that hold pointer text");
    cycle(&pair, 1, 0, "pointer text from SVN").await;
    assert_eq!(remote_blob(&pair, "notes/pointer.txt"), from_svn);
    assert_eq!(
        remote_blob(&pair, "notes/old-pointer.txt"),
        hawser.as_bytes()
    );
    assert_eq!(get_head_sha(&pair.bridge), remote_tip(&pair));
    assert_eq!(bridge_status(&pair), "");
    // The Git commit does not come back to SVN.
    assert_quiet(&pair, "pointer text from SVN").await;

    // Later SVN revisions flow.
    put(&pair, "notes/more.txt", b"more\n");
    commit(&pair, "a later SVN revision");
    cycle(&pair, 1, 0, "a later SVN revision").await;
    assert_eq!(remote_blob(&pair, "notes/more.txt"), b"more\n");
    assert_quiet(&pair, "a later SVN revision").await;

    // The same from Git: pointer text on a path with no rule reaches SVN as text.
    developer_pull(&pair);
    let from_git = pointer_for(&binary(132, 8_000));
    let sha = developer_push_exact(
        &pair,
        "docs/pointer.md",
        &from_git,
        "pointer text in a text file",
    );
    cycle(&pair, 0, 1, "pointer text from Git").await;
    assert_eq!(git_to_svn_applied_count(&pair, &sha), 1);
    assert_eq!(svn_bytes(&pair, "docs/pointer.md"), from_git);
    assert_eq!(
        std::fs::read(pair.bridge.join("docs/pointer.md")).unwrap(),
        from_git
    );
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "pointer text from Git").await;

    // And the LFS file still crosses as its object after all of it.
    svn(&pair, &["update", "--quiet"]);
    let edited = binary(133, 9_500);
    put(&pair, "asset.bin", &edited);
    commit(&pair, "SVN edits the LFS file");
    cycle(&pair, 1, 0, "SVN edits the LFS file").await;
    assert_pointer_with_object(&pair, &remote, "asset.bin", "SVN edits the LFS file");
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "at the end").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pointer_text_without_a_rule_is_literal_text_on_a_pair_that_carried_an_lfs_file() {
    pointer_text_without_a_rule_is_literal("lfs-literal-carried", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pointer_text_without_a_rule_is_literal_text_on_a_pair_imported_with_lfs() {
    pointer_text_without_a_rule_is_literal("lfs-literal-imported", true).await;
}

/// Two pairs share one hooks directory (`core.hooksPath`), as on a host that
/// sets one for every repository. Ongoing LFS sync on one pair writes no hook
/// there. And when the directory does hold Git LFS's hooks (an import with LFS
/// writes them), the other pair's push of pointer text is not refused by them.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_hooks_directory_gets_no_hooks_and_cannot_refuse_another_pairs_push() {
    let first = pair("lfs-shared-hooks-a").await;
    let second = pair("lfs-shared-hooks-b").await;
    let first_remote = serve(&first);
    let _second_remote = serve(&second);
    let shared = first.tmp.path().join("shared-hooks");
    std::fs::create_dir_all(&shared).unwrap();
    for pair in [&first, &second] {
        git_cli(
            &pair.bridge,
            &["config", "core.hooksPath", shared.to_str().unwrap()],
        );
    }
    let hooks = || -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&shared)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    // The first pair uses LFS in both directions.
    let asset = binary(140, 9_000);
    developer_write(&first, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&first, "asset.bin", &asset);
    developer_commit_all(&first, "an LFS file");
    developer_push(&first);
    cycle(&first, 0, 1, "first pair, Git to SVN").await;
    svn(&first, &["update", "--quiet"]);
    put(&first, "asset.bin", &binary(141, 9_100));
    commit(&first, "SVN edits the LFS file");
    cycle(&first, 1, 0, "first pair, SVN to Git").await;
    assert_pointer_with_object(&first, &first_remote, "asset.bin", "first pair");
    assert!(reposync_core::lfs::repo_lfs_ready(&first.bridge).is_ok());
    assert_eq!(
        hooks(),
        Vec::<String>::new(),
        "ongoing sync wrote hooks into the shared directory"
    );

    // The second pair pushes as before.
    let text = pointer_for(&binary(142, 5_000));
    put(&second, "notes/pointer.txt", &text);
    commit(&second, "pointer text in a text file");
    cycle(&second, 1, 0, "second pair, no hooks").await;
    assert_eq!(remote_blob(&second, "notes/pointer.txt"), text);

    // Git LFS's hooks arrive in the shared directory, as an import with LFS
    // writes them. The second pair's next push of pointer text still goes out.
    git_cli(&first.bridge, &["lfs", "install", "--local", "--force"]);
    assert!(hooks().contains(&"pre-push".to_string()));
    let text = pointer_for(&binary(143, 5_000));
    put(&second, "notes/second.txt", &text);
    commit(&second, "more pointer text");
    cycle(&second, 1, 0, "second pair, hooks present").await;
    assert_eq!(remote_blob(&second, "notes/second.txt"), text);
    assert_eq!(bridge_status(&second), "");
    assert_quiet(&second, "second pair").await;
    put(&second, "notes/third.txt", b"plain\n");
    commit(&second, "a later revision");
    cycle(&second, 1, 0, "second pair, later revision").await;
    assert_quiet(&second, "second pair, at the end").await;
}

/// SVN holds pointer text at a path that Git gives to Git LFS. The clean filter
/// leaves such text as it is, so Git would store a pointer to an object nobody
/// has. The hold says so, under its own name, and names the remedy that works.
#[tokio::test(flavor = "multi_thread")]
async fn svn_pointer_text_under_an_lfs_rule_is_held_under_its_own_name() {
    let pair = pair("lfs-svn-pointer-text").await;
    let _remote = serve(&pair);
    track_bin(&pair).await;
    svn(&pair, &["update", "--quiet"]);
    let text = pointer_for(&binary(150, 5_000));
    put(&pair, "fake.bin", &text);
    commit(&pair, "pointer text under an LFS rule");

    let before = observe(&pair);
    let head = get_head_sha(&pair.bridge);
    for attempt in ["first", "second", "third"] {
        let detail = assert_held(&pair, "lfs_pointer_text_in_svn", &before, attempt).await;
        assert!(
            detail.contains("fake.bin") && detail.contains("pointer text in SVN itself"),
            "{attempt}: {detail}"
        );
        assert_eq!(get_head_sha(&pair.bridge), head, "{attempt}");
        assert!(!pair.bridge.join("fake.bin").exists(), "{attempt}");
    }

    // The remedy the hold names: Git stops giving that path to Git LFS.
    developer_write(
        &pair,
        ".gitattributes",
        format!("{TRACK_BIN}/fake.bin !filter !diff !merge\n").as_bytes(),
    );
    developer_commit_all(&pair, "fake.bin is not an LFS file");
    developer_push(&pair);
    cycle(&pair, 1, 1, "after the rule was lifted").await;
    assert_eq!(remote_blob(&pair, "fake.bin"), text);
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "after the rule was lifted").await;
}

/// An object that is lost for good: the commit that points at it can be skipped,
/// as its hold says, and a later commit that stores the file again is carried.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_whose_object_is_lost_can_be_skipped() {
    let pair = pair("lfs-lost-object").await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;
    let lost = binary(160, 7_000);
    let held = developer_push_exact(&pair, "lost.bin", &pointer_for(&lost), "a lost object");
    assert!(remote.object(&sha256(&lost)).is_none());
    let detail = assert_held_three_times(&pair, "lfs_object_missing", "lost object").await;
    assert!(
        detail.contains("lost.bin") && detail.contains("skipping this commit"),
        "{detail}"
    );
    assert_eq!(
        std::fs::read(pair.bridge.join("lost.bin")).unwrap(),
        pointer_for(&lost)
    );

    skip_held(&pair, &held);
    cycle(&pair, 0, 0, "the skip alone").await;
    assert!(!svn_has(&pair, "lost.bin"));
    assert_eq!(bridge_status(&pair), "");

    let again = binary(161, 7_100);
    developer_write(&pair, "lost.bin", &again);
    developer_commit_all(&pair, "the file again");
    developer_push(&pair);
    cycle(&pair, 0, 1, "the file again").await;
    assert_eq!(svn_bytes(&pair, "lost.bin"), again);
    assert_sides_equal_through_remote_lfs(&pair, &remote, "the file again");
    assert_quiet(&pair, "the file again").await;
}

/// A file the pair holds on (`lfs_pointer_not_canonical`) is never rewritten in
/// Git by the SVN revisions carried meanwhile. SVN-to-Git runs before the Git
/// commit is replayed, so an SVN revision is carried in the cycle that raises
/// the hold: its commit holds its own paths only, and `padded.bin` is the same
/// blob at the remote tip in every cycle, with the hold active and after the
/// skip. Nothing of the file is uploaded and SVN never gets it, until a later
/// Git commit stores it through Git LFS in the usual form.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_padded_pointer_is_not_rewritten_by_svn_revisions_carried_meanwhile() {
    let pair = pair("lfs-padded-svn").await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    track_bin(&pair).await;
    let payload = binary(141, 2_000);
    let mut text = pointer_for(&payload);
    text.extend(vec![b'\n'; 2_000]);
    developer_write(&pair, "padded.bin", &text);
    git_cli(
        &pair.developer,
        &[
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.required=false",
            "add",
            "--",
            "padded.bin",
        ],
    );
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "a padded pointer"],
    );
    let held = get_head_sha(&pair.developer);
    git_cli(
        &pair.developer,
        &["push", "--quiet", "--no-verify", "origin", "main"],
    );
    let padded = remote_blob_id(&pair, "padded.bin");
    // The hold, in a cycle that must change nothing. The checkout holds the
    // blob's bytes, which Git may report as modified; that is not asserted.
    async fn held_and_unchanged(pair: &QualifiedPair, held: &str, step: &str) {
        let before = observe(pair);
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "lfs_pointer_not_canonical" && detail.contains(held)),
            "{step}: {error:?}"
        );
        assert_eq!(observe(pair), before, "{step}: the hold changed something");
    }
    held_and_unchanged(&pair, &held, "the hold alone").await;

    let assert_untouched = |step: &str| {
        assert_eq!(remote_blob_id(&pair, "padded.bin"), padded, "{step}");
        assert_eq!(remote_blob(&pair, "padded.bin"), text, "{step}");
        assert!(!svn_has(&pair, "padded.bin"), "{step}");
        // Neither the padded text nor the payload was uploaded as an LFS
        // object. (The checkout's local store is not looked at: any `git
        // status` there runs the clean filter, which keeps what it hashes.)
        for bytes in [&text, &payload] {
            assert!(remote.object(&sha256(bytes)).is_none(), "{step}");
        }
        assert_eq!(get_head_sha(&pair.bridge), remote_tip(&pair), "{step}");
        assert_eq!(
            std::fs::read(pair.bridge.join("padded.bin")).unwrap(),
            text,
            "{step}"
        );
    };

    // Three cycles with the hold active, an SVN revision arriving before each.
    svn(&pair, &["update", "--quiet"]);
    for round in 1..=3 {
        let step = format!("held, SVN revision {round}");
        let name = format!("notes/{round}.txt");
        let content = format!("unrelated {round}\n");
        put(&pair, &name, content.as_bytes());
        let revision = commit(&pair, &step);
        make_git_compare(&pair, "padded.bin");
        assert_eq!(bridge_status(&pair), "M padded.bin", "{step}");
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "lfs_pointer_not_canonical" && detail.contains(&held)),
            "{step}: {error:?}"
        );
        // The SVN revision was carried, as a commit of its own path alone.
        assert_eq!(remote_blob(&pair, &name), content.as_bytes(), "{step}");
        assert_eq!(
            paths_changed_by_remote_tip(&pair),
            [name.as_str()],
            "{step}"
        );
        assert_eq!(svn_youngest(&pair.svn_repo_root), revision, "{step}");
        assert_untouched(&step);
        // A cycle with nothing new from SVN holds again and changes nothing.
        make_git_compare(&pair, "padded.bin");
        held_and_unchanged(&pair, &held, &format!("{step}, repeat")).await;
        assert_untouched(&format!("{step}, repeat"));
    }

    // After the skip the file stays in Git as the developer committed it, also
    // when the next SVN revisions are carried.
    skip_held(&pair, &held);
    cycle(&pair, 0, 0, "the skip alone").await;
    assert_untouched("after the skip");
    for round in 4..=5 {
        let step = format!("skipped, SVN revision {round}");
        let name = format!("notes/{round}.txt");
        put(&pair, &name, b"after the skip\n");
        commit(&pair, &step);
        make_git_compare(&pair, "padded.bin");
        cycle(&pair, 1, 0, &step).await;
        assert_eq!(
            paths_changed_by_remote_tip(&pair),
            [name.as_str()],
            "{step}"
        );
        assert_untouched(&step);
        assert_quiet(&pair, &step).await;
        assert_untouched(&format!("{step}, repeat"));
    }

    // A later Git commit that stores the file as an ordinary Git LFS pointer
    // is carried: SVN gets the object's bytes.
    developer_pull(&pair);
    developer_write(&pair, "padded.bin", &payload);
    developer_commit_all(&pair, "the file through Git LFS");
    developer_push(&pair);
    assert_eq!(remote_blob(&pair, "padded.bin"), pointer_for(&payload));
    cycle(&pair, 0, 1, "the file through Git LFS").await;
    assert_eq!(svn_bytes(&pair, "padded.bin"), payload);
    assert_quiet(&pair, "the file through Git LFS").await;
}

/// The push that is resumed after an uncertain outcome runs no hook either,
/// and puts the commit's Git LFS objects on the remote first.
///
/// The checkout has Git LFS's hooks, as an import with LFS leaves them, and
/// the pair carries an LFS file. One SVN revision adds a file that holds
/// pointer text on a path with no LFS rule (Git LFS's pre-push hook refuses
/// such a push: it has no object for it) and edits the LFS file. The remote
/// refuses the first push; its outcome is uncertain to the engine. The object
/// uploaded by that attempt is then lost on the server. Once reconciliation
/// authorizes the resume, the next cycle uploads the object again and
/// publishes the recorded commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_push_runs_no_hook_and_uploads_the_objects_of_its_commit() {
    let pair = pair("lfs-resume").await;
    let remote = serve(&pair);
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    assert!(pair.bridge.join(".git/hooks/pre-push").exists());
    let asset = binary(150, 9_000);
    developer_write(&pair, ".gitattributes", TRACK_BIN.as_bytes());
    developer_write(&pair, "asset.bin", &asset);
    developer_commit_all(&pair, "an LFS file");
    developer_push(&pair);
    cycle(&pair, 0, 1, "an LFS file").await;

    svn(&pair, &["update", "--quiet"]);
    let pointer_text = pointer_for(&binary(151, 7_000));
    let edited = binary(152, 9_500);
    put(&pair, "notes/pointer.txt", &pointer_text);
    put(&pair, "asset.bin", &edited);
    let revision = commit(&pair, "pointer text without a rule, and an LFS edit");

    // The remote refuses the push once.
    let hook = pair.bare.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'refused by the fixture' >&2\nexit 1\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let before = observe(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitPushHeld { reason, .. } if reason == "push_outcome_uncertain"),
        "{error:?}"
    );
    assert_eq!(observe(&pair), before, "the refused push changed something");
    std::fs::remove_file(&hook).unwrap();
    // The first attempt uploaded the object before its push. The server loses it.
    let object = remote.objects.join(sha256(&edited));
    assert!(
        object.exists(),
        "the first attempt uploads before it pushes"
    );
    std::fs::remove_file(&object).unwrap();

    // While the outcome is unreconciled the pair stays held and pushes nothing.
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(matches!(&error, SyncError::GitPushHeld { .. }), "{error:?}");
    assert_eq!(observe(&pair), before);

    let op = pair
        .engine
        .db()
        .active_git_push_operation(&pair.repo_id)
        .unwrap()
        .unwrap();
    let intended = op.intended_local_git_sha.clone();
    // As the service does it: the remote is observed with the pair's token.
    let reconciler = GitClient::new(&pair.bridge).unwrap();
    reconciler.set_in_memory_http_auth(TOKEN);
    let result = reposync_core::git_push::apply_git_push_reconciliation(
        pair.engine.db(),
        &pair.repo_id,
        &op.id,
        &reconciler,
    )
    .unwrap();
    assert!(result.resume_authorized, "{result:?}");

    // The resumed push: no hook, the object uploaded again, the recorded commit
    // published, and nothing left to do afterwards.
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("the resumed push failed: {error}"));
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(remote_tip(&pair), intended);
    assert_eq!(remote_blob(&pair, "notes/pointer.txt"), pointer_text);
    assert_pointer_with_object(&pair, &remote, "asset.bin", "resumed push");
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
    assert!(pair
        .engine
        .db()
        .active_git_push_operation(&pair.repo_id)
        .unwrap()
        .is_none());
    assert_eq!(get_head_sha(&pair.bridge), intended);
    assert_eq!(bridge_status(&pair), "");
    assert_quiet(&pair, "resumed push").await;
}
