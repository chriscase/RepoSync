//! Ordinary SVN operations on a Team pair: copy, move, replace, merge, tag, an
//! outside-path revision, `svn:externals`, and Git-side line endings.
//!
//! Git has no copy, move or merge records of the SVN kind. What crosses is the content
//! each operation leaves behind: a copy arrives as new files, a move as a deletion and
//! new files, a merge as the file changes it made. Every test here drives the real
//! engine against a real `file://` SVN repository and a bare Git origin, compares the
//! whole tree on both sides after the operation, and then makes one more ordinary
//! change on each side to show that the pair keeps syncing.
//!
//! A revision that leaves nothing to write to Git is recorded by one
//! `svn_to_git_no_target` audit row. For a revision outside the pair's SVN path (a
//! tag, a commit to another branch) the row covers the whole run of such revisions,
//! and the pair's SVN checkpoint stays on the last revision that changed its path.
//! A merge record alone is a property change inside the path: the checkpoint moves
//! to it.
//!
//! `svn:externals` is the one thing here that does not cross. The pair stops at the
//! revision with the named hold `svn_externals` until SVN no longer declares one.

use super::svn_content_parity::{
    assert_quiet, assert_sides_equal, binary, commit, developer_commit_all, developer_pull,
    developer_push, git_mode, mark_svn_revision_handled, pair, put, svn, svn_tree_at, sync_to_git,
    sync_to_svn,
};
use super::*;

/// Run `svn` against repository URLs, with no working copy.
fn svn_remote(args: &[&str]) {
    let output = Command::new("svn")
        .args(args)
        .args(["--non-interactive", "--username", "fixture"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn url(pair: &QualifiedPair, path: &str) -> String {
    format!("{}/{path}", pair.svn_repo_root)
}

/// A working copy of a path outside the pair's own.
fn checkout_of(pair: &QualifiedPair, path: &str, name: &str) -> PathBuf {
    let wc = pair.tmp.path().join(name);
    svn_checkout(&url(pair, path), &wc);
    wc
}

fn write_in(wc: &Path, path: &str, bytes: &[u8]) {
    let target = wc.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
}

fn commit_in(wc: &Path, message: &str) -> i64 {
    svn_cli(wc, &["add", "--force", "--quiet", "."]);
    let revision = svn_commit_wc(wc, message);
    svn_cli(wc, &["update", "--quiet"]);
    revision
}

/// Commit the pair's working copy without fetching externals afterwards.
fn commit_ignoring_externals(pair: &QualifiedPair, message: &str) -> i64 {
    svn(pair, &["add", "--force", "--quiet", "."]);
    let revision = svn_commit_wc(&pair.wc, message);
    svn(pair, &["update", "--quiet", "--ignore-externals"]);
    revision
}

fn svn_position(pair: &QualifiedPair) -> i64 {
    pair.engine
        .db()
        .get_repo_watermark(&pair.repo_id)
        .unwrap()
        .0
}

fn git_tip(pair: &QualifiedPair) -> String {
    git_output(&pair.bare, &["rev-parse", "refs/heads/main"])
}

fn audit_rows(pair: &QualifiedPair, action: &str, revision: i64, success: bool) -> Vec<String> {
    let conn = pair.engine.db().conn();
    let mut statement = conn
        .prepare(
            "SELECT COALESCE(details, '') FROM audit_log
             WHERE repo_id = ?1 AND action = ?2 AND svn_rev = ?3 AND success = ?4 ORDER BY id",
        )
        .unwrap();
    let rows = statement
        .query_map(
            rusqlite::params![&pair.repo_id, action, revision, success as i32],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    rows.map(Result::unwrap).collect()
}

/// Where a revision that leaves nothing for Git lies.
#[derive(Clone, Copy, PartialEq)]
enum Nothing {
    /// Outside the pair's SVN path: the checkpoint does not move.
    OutsideThePath,
    /// A property change inside the path: the checkpoint moves to the revision.
    InsideThePath,
}

/// A cycle over revisions that leave nothing to write to Git: Git is not written, the
/// checkpoint is where `kind` says, and exactly one audit row records `revision`.
async fn sync_nothing_for_git(pair: &QualifiedPair, revision: i64, kind: Nothing, step: &str) {
    let tip = git_tip(pair);
    let position = svn_position(pair);
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{step}: cycle failed: {error}"));
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (0, 0),
        "{step}: unexpected cycle counts"
    );
    assert_eq!(git_tip(pair), tip, "{step}: Git was written");
    let expected = match kind {
        Nothing::OutsideThePath => position,
        Nothing::InsideThePath => revision,
    };
    assert_eq!(svn_position(pair), expected, "{step}: SVN checkpoint");
    assert_eq!(
        audit_rows(pair, "svn_to_git_no_target", revision, true).len(),
        1,
        "{step}: one no-target audit row for r{revision}"
    );
    assert_sides_equal(pair, step);
    assert_quiet(pair, step).await;
    assert_eq!(svn_position(pair), expected, "{step}: SVN checkpoint");
    assert_eq!(
        audit_rows(pair, "svn_to_git_no_target", revision, true).len(),
        1,
        "{step}: a repeat cycle recorded r{revision} again"
    );
}

/// One more ordinary change on each side, each carried across.
async fn keeps_syncing(pair: &QualifiedPair, label: &str) {
    svn(pair, &["update", "--quiet"]);
    put(
        pair,
        &format!("after/{label}-svn.txt"),
        format!("SVN change after {label}\n").as_bytes(),
    );
    commit(pair, &format!("SVN change after {label}"));
    sync_to_git(pair, 1, &format!("SVN change after {label}")).await;

    developer_pull(pair);
    pair.developer_commit(
        &format!("after/{label}-git.txt"),
        &format!("Git change after {label}\n"),
        &format!("Git change after {label}"),
    );
    developer_push(pair);
    sync_to_svn(pair, 1, &format!("Git change after {label}")).await;
    assert_quiet(pair, &format!("after {label}")).await;
    svn(pair, &["update", "--quiet"]);
}

fn git_file(pair: &QualifiedPair, path: &str) -> Option<Vec<u8>> {
    tracked_tree_at(&pair.bare, "refs/heads/main").remove(path)
}

/// Text, binary, CRLF, an executable file and a link, in two directories.
async fn seeded(label: &str) -> QualifiedPair {
    let pair = pair(label).await;
    put(&pair, "src/main.c", b"int main(void) { return 0; }\n");
    put(&pair, "src/logo.png", &binary(21, 3000));
    put(&pair, "src/win.txt", b"one\r\ntwo\r\n");
    put(&pair, "src/deep/notes.txt", b"notes\n");
    put(&pair, "src/run.sh", b"#!/bin/sh\necho run\n");
    put(&pair, "readme.txt", b"read me\n");
    svn(&pair, &["add", "--force", "--quiet", "."]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "src/run.sh"],
    );
    std::os::unix::fs::symlink("main.c", pair.wc.join("src/link")).unwrap();
    commit(&pair, "seed");
    sync_to_git(&pair, 1, "seed").await;
    pair
}

// ---------------------------------------------------------------------------
// SVN-COPY
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn svn_copies_inside_the_pair_path_arrive_as_new_files() {
    let pair = seeded("op-copy-inside").await;

    svn(&pair, &["cp", "--quiet", "src/main.c", "src/copy.c"]);
    commit(&pair, "copy a file");
    sync_to_git(&pair, 1, "file copy").await;
    assert_eq!(
        git_file(&pair, "src/copy.c"),
        git_file(&pair, "src/main.c"),
        "the copy holds the source's bytes"
    );

    // A copy edited before it is committed arrives with the edit; the source is unchanged.
    svn(&pair, &["cp", "--quiet", "src/main.c", "src/edited.c"]);
    put(&pair, "src/edited.c", b"int main(void) { return 1; }\n");
    commit(&pair, "copy and edit in one revision");
    sync_to_git(&pair, 1, "file copy with edit").await;
    assert_eq!(
        git_file(&pair, "src/main.c").unwrap(),
        b"int main(void) { return 0; }\n"
    );

    // A directory copy brings every file, with its executable bit and its link.
    svn(&pair, &["cp", "--quiet", "src", "src2"]);
    commit(&pair, "copy a directory");
    sync_to_git(&pair, 1, "directory copy").await;
    assert_eq!(git_mode(&pair, "src2/run.sh"), "100755");
    assert_eq!(git_mode(&pair, "src2/link"), "120000");
    assert_eq!(
        git_file(&pair, "src2/logo.png"),
        git_file(&pair, "src/logo.png")
    );

    // A copy of an older revision of a file brings the older bytes.
    put(&pair, "readme.txt", b"read me, second edition\n");
    let edited = commit(&pair, "edit the readme");
    svn(
        &pair,
        &[
            "cp",
            "--quiet",
            &format!("readme.txt@{}", edited - 1),
            "readme-first.txt",
        ],
    );
    commit(&pair, "copy an older revision");
    sync_to_git(&pair, 2, "copy of an older revision").await;
    assert_eq!(git_file(&pair, "readme-first.txt").unwrap(), b"read me\n");

    keeps_syncing(&pair, "copies").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_copies_from_outside_the_pair_path_arrive_as_new_files() {
    let pair = seeded("op-copy-outside").await;
    let vendor = pair.tmp.path().join("vendor-import");
    write_in(&vendor, "lib/api.h", b"#define API 1\r\n");
    write_in(&vendor, "lib/blob.bin", &binary(22, 1200));
    write_in(&vendor, "lib/sub/more.txt", b"more\n");
    write_in(&vendor, "single.txt", b"a single vendor file\n");
    svn_remote(&[
        "import",
        "--quiet",
        "-m",
        "vendor drop",
        vendor.to_str().unwrap(),
        &url(&pair, "vendor"),
    ]);
    let vendor_revision = svn_youngest(&pair.svn_repo_root);
    // The vendor drop itself is outside the pair's path.
    sync_nothing_for_git(
        &pair,
        vendor_revision,
        Nothing::OutsideThePath,
        "vendor drop outside the path",
    )
    .await;

    // From a working copy: a file and a directory copied in from outside.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &["cp", "--quiet", "^/vendor/single.txt", "single.txt"],
    );
    svn(&pair, &["cp", "--quiet", "^/vendor/lib", "third-party"]);
    commit(&pair, "copy vendor content into trunk");
    sync_to_git(&pair, 1, "copy from outside").await;
    assert_eq!(
        git_file(&pair, "third-party/api.h").unwrap(),
        b"#define API 1\r\n"
    );
    assert_eq!(
        git_file(&pair, "third-party/sub/more.txt").unwrap(),
        b"more\n"
    );
    assert_eq!(
        git_file(&pair, "single.txt").unwrap(),
        b"a single vendor file\n"
    );

    // Server side, with no working copy.
    svn_remote(&[
        "cp",
        "--quiet",
        "-m",
        "server-side copy into trunk",
        &url(&pair, "vendor/lib"),
        &url(&pair, "trunk/third-party-2"),
    ]);
    sync_to_git(&pair, 1, "server-side copy from outside").await;
    assert_eq!(
        git_file(&pair, "third-party-2/blob.bin").unwrap(),
        binary(22, 1200)
    );

    keeps_syncing(&pair, "outside-copies").await;
}

// ---------------------------------------------------------------------------
// SVN-MOVE
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn svn_moves_arrive_as_the_old_path_gone_and_the_new_path_present() {
    let pair = seeded("op-move").await;

    svn(&pair, &["mv", "--quiet", "readme.txt", "README"]);
    commit(&pair, "rename a file");
    sync_to_git(&pair, 1, "file rename").await;
    assert!(git_file(&pair, "readme.txt").is_none());
    assert_eq!(git_file(&pair, "README").unwrap(), b"read me\n");

    svn(&pair, &["mv", "--quiet", "src/main.c", "src/app.c"]);
    put(&pair, "src/app.c", b"int main(void) { return 2; }\n");
    commit(&pair, "rename and edit in one revision");
    sync_to_git(&pair, 1, "file rename with edit").await;
    assert_eq!(
        git_file(&pair, "src/app.c").unwrap(),
        b"int main(void) { return 2; }\n"
    );

    // The executable file keeps its bit across a move into another directory.
    svn(&pair, &["mkdir", "--quiet", "bin"]);
    svn(&pair, &["mv", "--quiet", "src/run.sh", "bin/run.sh"]);
    commit(&pair, "move a file to a new directory");
    sync_to_git(&pair, 1, "file move across directories").await;
    assert_eq!(git_mode(&pair, "bin/run.sh"), "100755");

    // A directory move, with an edit, an addition and a deletion inside it.
    svn(&pair, &["mv", "--quiet", "src", "lib"]);
    put(&pair, "lib/win.txt", b"one\r\ntwo\r\nthree\r\n");
    put(&pair, "lib/new.txt", b"added inside the moved directory\n");
    svn(&pair, &["rm", "--quiet", "lib/deep/notes.txt"]);
    commit(&pair, "move a directory and change it");
    sync_to_git(&pair, 1, "directory move with changes").await;
    assert!(tracked_tree_at(&pair.bare, "refs/heads/main")
        .keys()
        .all(|path| !path.starts_with("src/")));
    assert_eq!(git_mode(&pair, "lib/link"), "120000");

    // A move out of the pair's path is a deletion; a move into it is an addition.
    svn_remote(&[
        "mv",
        "--quiet",
        "--parents",
        "-m",
        "move out of trunk",
        &url(&pair, "trunk/lib/logo.png"),
        &url(&pair, "attic/logo.png"),
    ]);
    sync_to_git(&pair, 1, "move out of the path").await;
    assert!(git_file(&pair, "lib/logo.png").is_none());
    svn_remote(&[
        "mv",
        "--quiet",
        "-m",
        "move back into trunk",
        &url(&pair, "attic/logo.png"),
        &url(&pair, "trunk/logo.png"),
    ]);
    sync_to_git(&pair, 1, "move into the path").await;
    assert_eq!(git_file(&pair, "logo.png").unwrap(), binary(21, 3000));

    // Two files swap names in one revision.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "a.txt", b"was a\n");
    put(&pair, "b.txt", b"was b\n");
    commit(&pair, "two files");
    svn(&pair, &["mv", "--quiet", "a.txt", "tmp.txt"]);
    svn(&pair, &["mv", "--quiet", "b.txt", "a.txt"]);
    svn(&pair, &["mv", "--quiet", "tmp.txt", "b.txt"]);
    commit(&pair, "swap two names");
    sync_to_git(&pair, 2, "name swap").await;
    assert_eq!(git_file(&pair, "a.txt").unwrap(), b"was b\n");
    assert_eq!(git_file(&pair, "b.txt").unwrap(), b"was a\n");

    keeps_syncing(&pair, "moves").await;
}

// ---------------------------------------------------------------------------
// SVN-REPLACE
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn svn_replacements_arrive_as_the_new_content() {
    let pair = seeded("op-replace").await;

    // Delete and add the same path in one revision.
    svn(&pair, &["rm", "--quiet", "readme.txt"]);
    put(&pair, "readme.txt", b"a new file under the old name\n");
    svn(&pair, &["add", "--quiet", "readme.txt"]);
    commit(&pair, "replace a file");
    sync_to_git(&pair, 1, "file replaced").await;
    assert_eq!(
        git_file(&pair, "readme.txt").unwrap(),
        b"a new file under the old name\n"
    );

    // Replaced by a copy of another file.
    svn(&pair, &["rm", "--quiet", "readme.txt"]);
    svn(&pair, &["cp", "--quiet", "src/win.txt", "readme.txt"]);
    commit(&pair, "replace a file with a copy");
    sync_to_git(&pair, 1, "file replaced by a copy").await;
    assert_eq!(git_file(&pair, "readme.txt").unwrap(), b"one\r\ntwo\r\n");

    // A file replaced by a directory, in one revision.
    svn(&pair, &["rm", "--quiet", "readme.txt"]);
    put(&pair, "readme.txt/part1.txt", b"part one\n");
    put(&pair, "readme.txt/part2.bin", &binary(23, 500));
    svn(&pair, &["add", "--quiet", "readme.txt"]);
    commit(&pair, "file to directory");
    sync_to_git(&pair, 1, "file replaced by a directory").await;
    assert_eq!(
        git_file(&pair, "readme.txt/part1.txt").unwrap(),
        b"part one\n"
    );

    // And back: the directory replaced by a file, in one revision.
    svn(&pair, &["rm", "--quiet", "readme.txt"]);
    let _ = std::fs::remove_dir_all(pair.wc.join("readme.txt"));
    put(&pair, "readme.txt", b"a file again\n");
    svn(&pair, &["add", "--quiet", "readme.txt"]);
    commit(&pair, "directory to file");
    sync_to_git(&pair, 1, "directory replaced by a file").await;
    assert_eq!(git_file(&pair, "readme.txt").unwrap(), b"a file again\n");

    // A directory replaced by a copy of another directory.
    svn(&pair, &["mkdir", "--quiet", "other"]);
    put(&pair, "other/only.txt", b"only in other\n");
    commit(&pair, "another directory");
    svn(&pair, &["rm", "--quiet", "src"]);
    let _ = std::fs::remove_dir_all(pair.wc.join("src"));
    svn(&pair, &["cp", "--quiet", "other", "src"]);
    commit(&pair, "directory replaced by a copy");
    sync_to_git(&pair, 2, "directory replaced by a copy").await;
    let tree = tracked_tree_at(&pair.bare, "refs/heads/main");
    assert_eq!(
        tree.keys()
            .filter(|path| path.starts_with("src/"))
            .collect::<Vec<_>>(),
        ["src/only.txt"]
    );

    keeps_syncing(&pair, "replacements").await;
}

// ---------------------------------------------------------------------------
// SVN-MERGE-NORMAL, SVN-MERGE-REVERSE, SVN-MERGE-CHERRY, SVN-MERGEINFO-ONLY
// ---------------------------------------------------------------------------

/// Branch the pair's path to `branches/feature` and return a working copy of the branch.
async fn branched(pair: &QualifiedPair) -> PathBuf {
    svn_remote(&[
        "cp",
        "--quiet",
        "--parents",
        "-m",
        "branch",
        &url(pair, "trunk"),
        &url(pair, "branches/feature"),
    ]);
    let branch_revision = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(
        pair,
        branch_revision,
        Nothing::OutsideThePath,
        "branch creation",
    )
    .await;
    checkout_of(pair, "branches/feature", "feature-wc")
}

fn has_mergeinfo(pair: &QualifiedPair) -> bool {
    let output = Command::new("svn")
        .args(["propget", "svn:mergeinfo", &pair.svn_url])
        .output()
        .unwrap();
    output.status.success() && !output.stdout.is_empty()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_svn_merge_from_a_branch_arrives_as_its_file_changes() {
    let pair = seeded("op-merge").await;
    let feature = branched(&pair).await;

    // Three branch revisions: an edit, an addition with a binary, a deletion with a move.
    write_in(&feature, "src/main.c", b"int main(void) { return 42; }\n");
    let first = commit_in(&feature, "feature: edit");
    write_in(&feature, "src/feature.c", b"void feature(void) {}\n");
    write_in(&feature, "assets/icon.bin", &binary(24, 900));
    let second = commit_in(&feature, "feature: add");
    svn_cli(&feature, &["rm", "--quiet", "src/deep/notes.txt"]);
    svn_cli(&feature, &["mv", "--quiet", "readme.txt", "README.md"]);
    let third = commit_in(&feature, "feature: delete and rename");
    // Branch work is outside the pair's path.
    sync_nothing_for_git(&pair, third, Nothing::OutsideThePath, "branch commits").await;

    // Trunk moves on meanwhile.
    put(&pair, "trunk-only.txt", b"written on trunk\n");
    commit(&pair, "trunk work");
    sync_to_git(&pair, 1, "trunk work").await;

    // Cherry-pick one branch revision.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "merge",
            "--quiet",
            "-c",
            &second.to_string(),
            "^/branches/feature",
        ],
    );
    commit(&pair, "cherry-pick the addition");
    sync_to_git(&pair, 1, "cherry-pick merge").await;
    assert!(has_mergeinfo(&pair));
    assert_eq!(
        git_file(&pair, "src/feature.c").unwrap(),
        b"void feature(void) {}\n"
    );
    assert_eq!(git_file(&pair, "assets/icon.bin").unwrap(), binary(24, 900));
    assert_eq!(
        git_file(&pair, "src/main.c").unwrap(),
        b"int main(void) { return 0; }\n",
        "the revision that was not picked did not arrive"
    );

    // Merge everything else from the branch.
    svn(&pair, &["update", "--quiet"]);
    svn(&pair, &["merge", "--quiet", "^/branches/feature"]);
    let merged = commit(&pair, "merge the feature branch");
    sync_to_git(&pair, 1, "full merge").await;
    assert_eq!(
        git_file(&pair, "src/main.c").unwrap(),
        b"int main(void) { return 42; }\n"
    );
    assert!(git_file(&pair, "src/deep/notes.txt").is_none());
    assert!(git_file(&pair, "readme.txt").is_none());
    assert_eq!(git_file(&pair, "README.md").unwrap(), b"read me\n");
    assert_eq!(
        git_file(&pair, "trunk-only.txt").unwrap(),
        b"written on trunk\n"
    );

    // Reverse-merge one earlier trunk revision: the merge is undone in Git too.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &["merge", "--quiet", "-c", &format!("-{merged}"), "."],
    );
    commit(&pair, "undo the merge");
    sync_to_git(&pair, 1, "reverse merge").await;
    assert_eq!(
        git_file(&pair, "src/main.c").unwrap(),
        b"int main(void) { return 0; }\n"
    );
    assert_eq!(git_file(&pair, "src/deep/notes.txt").unwrap(), b"notes\n");
    assert_eq!(git_file(&pair, "readme.txt").unwrap(), b"read me\n");
    assert!(git_file(&pair, "README.md").is_none());
    let _ = first;

    keeps_syncing(&pair, "merges").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_record_alone_changes_nothing_in_git() {
    let pair = seeded("op-mergeinfo").await;
    let feature = branched(&pair).await;
    write_in(&feature, "src/feature.c", b"void feature(void) {}\n");
    let branch_revision = commit_in(&feature, "feature work");

    // Record the branch revision as merged without taking its changes.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "merge",
            "--quiet",
            "--record-only",
            "-c",
            &branch_revision.to_string(),
            "^/branches/feature",
        ],
    );
    let recorded = commit(&pair, "record a merge");
    assert!(has_mergeinfo(&pair));
    sync_nothing_for_git(
        &pair,
        recorded,
        Nothing::InsideThePath,
        "merge record alone",
    )
    .await;
    assert!(git_file(&pair, "src/feature.c").is_none());

    // A merge record on a subdirectory and a file, with one real edit beside it.
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:mergeinfo",
            &format!("/branches/feature/src:{branch_revision}"),
            "src",
        ],
    );
    put(&pair, "readme.txt", b"read me again\n");
    commit(&pair, "merge record and an edit");
    sync_to_git(&pair, 1, "merge record with an edit").await;

    keeps_syncing(&pair, "merge-record").await;
}

// ---------------------------------------------------------------------------
// SVN-TAG-COPY, SVN-EMPTY-REV
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_svn_tag_of_the_pair_path_changes_nothing_in_git() {
    let pair = seeded("op-tag").await;
    svn_remote(&[
        "cp",
        "--quiet",
        "--parents",
        "-m",
        "tag 1.0",
        &url(&pair, "trunk"),
        &url(&pair, "tags/1.0"),
    ]);
    let tagged = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(&pair, tagged, Nothing::OutsideThePath, "tag").await;
    let row = &audit_rows(&pair, "svn_to_git_no_target", tagged, true)[0];
    assert!(
        row.contains(&format!("r{tagged}")),
        "the audit row names the revision: {row}"
    );
    assert_eq!(
        git_output(&pair.bare, &["tag", "--list"]),
        "",
        "an SVN tag is not a Git tag"
    );

    // A tag made from a working copy with a local change is still outside the path.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &["cp", "--quiet", ".", "^/tags/1.1", "-m", "tag 1.1"],
    );
    let tagged = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(&pair, tagged, Nothing::OutsideThePath, "second tag").await;

    // Deleting a tag is outside the path too.
    svn_remote(&["rm", "--quiet", "-m", "drop tag", &url(&pair, "tags/1.0")]);
    let dropped = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(&pair, dropped, Nothing::OutsideThePath, "tag deletion").await;

    keeps_syncing(&pair, "tags").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revisions_outside_the_pair_path_are_passed_and_recorded() {
    let pair = seeded("op-outside").await;
    svn_remote(&[
        "mkdir",
        "--quiet",
        "--parents",
        "-m",
        "another project",
        &url(&pair, "branches/other"),
    ]);
    let other = checkout_of(&pair, "branches/other", "other-wc");
    write_in(&other, "outside.txt", b"outside\n");
    let outside = commit_in(&other, "outside the pair path");
    // Two revisions in a row touched nothing in the path: one row, at the last of them.
    sync_nothing_for_git(
        &pair,
        outside,
        Nothing::OutsideThePath,
        "revisions outside the path",
    )
    .await;
    assert!(
        audit_rows(&pair, "svn_to_git_no_target", outside - 1, true).is_empty(),
        "a run of outside revisions is recorded once"
    );
    let row = &audit_rows(&pair, "svn_to_git_no_target", outside, true)[0];
    assert!(
        row.contains(&format!("r{}", outside - 1)) && row.contains(&format!("r{outside}")),
        "the audit row names the whole run: {row}"
    );
    assert!(git_file(&pair, "outside.txt").is_none());

    // An outside revision between two content revisions, all pending in one cycle.
    put(&pair, "first.txt", b"first\n");
    let first = commit(&pair, "first content revision");
    write_in(&other, "outside.txt", b"outside again\n");
    let between = commit_in(&other, "outside, between two content revisions");
    put(&pair, "second.txt", b"second\n");
    let second = commit(&pair, "second content revision");
    sync_to_git(&pair, 2, "content around an outside revision").await;
    assert_eq!(svn_position(&pair), second);
    assert_eq!(first + 2, second);
    assert_eq!(
        audit_rows(&pair, "svn_to_git_no_target", between, true).len(),
        1,
        "the outside revision between r{first} and r{second} is recorded"
    );
    assert!(git_file(&pair, "outside.txt").is_none());
    assert_quiet(&pair, "content around an outside revision").await;

    // A Git change still crosses while outside revisions are pending.
    write_in(&other, "outside.txt", b"outside a third time\n");
    let pending_outside = commit_in(&other, "outside, with a Git change pending");
    developer_pull(&pair);
    pair.developer_commit("from-git.txt", "from Git\n", "a Git change");
    developer_push(&pair);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    assert_sides_equal(&pair, "Git change with an outside revision pending");
    assert_eq!(
        audit_rows(&pair, "svn_to_git_no_target", pending_outside, true).len(),
        1
    );
    assert_quiet(&pair, "Git change with an outside revision pending").await;

    // An outside revision that follows the service's own SVN revision directly.
    developer_pull(&pair);
    pair.developer_commit("from-git-2.txt", "from Git again\n", "another Git change");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git change before an outside revision").await;
    write_in(&other, "outside.txt", b"outside a fourth time\n");
    let after_own = commit_in(&other, "outside, after the service's own revision");
    sync_nothing_for_git(
        &pair,
        after_own,
        Nothing::OutsideThePath,
        "outside revision after the service's own",
    )
    .await;

    keeps_syncing(&pair, "outside-revisions").await;
}

// ---------------------------------------------------------------------------
// SVN-EXTERNALS
// ---------------------------------------------------------------------------

fn assert_held_on_externals(error: &SyncError, revision: i64, directory: &str) {
    assert!(
        matches!(error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("SVN r{revision} could not be applied"))
                && detail.contains("svn_externals")
                && detail.contains(&format!("'{directory}'"))),
        "unexpected error: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_externals_hold_the_pair_until_they_are_removed() {
    let pair = seeded("op-externals").await;
    svn_remote(&[
        "mkdir",
        "--quiet",
        "--parents",
        "-m",
        "a shared library elsewhere",
        &url(&pair, "shared/lib"),
    ]);
    let shared = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(
        &pair,
        shared,
        Nothing::OutsideThePath,
        "shared library outside the path",
    )
    .await;

    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:externals",
            "^/shared/lib ext",
            "src",
        ],
    );
    // The same revision also holds an ordinary edit: nothing of it may arrive alone.
    put(&pair, "readme.txt", b"edited with the externals revision\n");
    let revision = commit(&pair, "pull a shared library in as an external");
    let tip = git_tip(&pair);
    let position = svn_position(&pair);
    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert_held_on_externals(&error, revision, "src");
        assert_eq!(git_tip(&pair), tip, "{attempt} cycle: nothing is pushed");
        assert_eq!(get_head_sha(&pair.bridge), tip);
        assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
        assert_eq!(
            svn_position(&pair),
            position,
            "{attempt} cycle: the revision stays pending"
        );
    }
    let held = audit_rows(&pair, "svn_to_git_externals_held", revision, false);
    assert!(
        !held.is_empty() && held[0].contains("svn_externals") && held[0].contains("'src'"),
        "the hold is in the audit log: {held:?}"
    );

    // Removing the property in SVN releases the pair: the held revision's own file
    // change arrives, and so does the revision that removed the property.
    svn(&pair, &["propdel", "--quiet", "svn:externals", "src"]);
    let _ = std::fs::remove_dir_all(pair.wc.join("src/ext"));
    let removed = commit(&pair, "drop the external");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_sides_equal(&pair, "externals removed");
    assert_eq!(svn_position(&pair), removed);
    assert_eq!(
        git_file(&pair, "readme.txt").unwrap(),
        b"edited with the externals revision\n"
    );
    assert_quiet(&pair, "externals removed").await;

    keeps_syncing(&pair, "externals").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_externals_on_the_pair_root_and_on_a_new_directory_hold_the_pair() {
    // On the root of the pair's path.
    let pair = seeded("op-externals-root").await;
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:externals",
            "https://svn.example.invalid/repo/lib ext",
            ".",
        ],
    );
    let revision = commit_ignoring_externals(&pair, "an external on the root");
    // A Git commit is waiting as well.
    developer_pull(&pair);
    pair.developer_commit(
        "git-side.txt",
        "written in Git\n",
        "Git change during the hold",
    );
    developer_push(&pair);
    let tip = git_tip(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_held_on_externals(&error, revision, ".");
    assert_eq!(git_tip(&pair), tip);
    assert_eq!(svn_position(&pair), revision - 1);
    // Git changes do not cross either while the pair is held: SVN history stays in order.
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        revision,
        "the waiting Git commit was written to SVN during the hold"
    );

    svn(&pair, &["propdel", "--quiet", "svn:externals", "."]);
    commit_ignoring_externals(&pair, "drop the external");
    // Released: the waiting Git commit crosses now, after the SVN revisions.
    sync_to_svn(&pair, 1, "root external removed").await;
    assert_eq!(
        svn_tree_at(&pair, svn_youngest(&pair.svn_repo_root))["git-side.txt"].0,
        b"written in Git\n"
    );
    assert_quiet(&pair, "root external removed").await;
    svn(&pair, &["update", "--quiet"]);

    // On a directory added in the same revision, nested below another new directory.
    put(&pair, "vendor/inner/file.txt", b"inner\n");
    svn(&pair, &["add", "--force", "--quiet", "."]);
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:externals",
            "https://svn.example.invalid/repo/lib ext",
            "vendor/inner",
        ],
    );
    let revision = commit_ignoring_externals(&pair, "a new directory with an external");
    let tip = git_tip(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_held_on_externals(&error, revision, "vendor/inner");
    assert_eq!(git_tip(&pair), tip);
    assert!(!pair.bridge.join("vendor").exists());

    svn(
        &pair,
        &["propdel", "--quiet", "svn:externals", "vendor/inner"],
    );
    commit_ignoring_externals(&pair, "drop the external");
    sync_to_git(&pair, 1, "new directory external removed").await;
    assert_eq!(
        git_file(&pair, "vendor/inner/file.txt").unwrap(),
        b"inner\n"
    );

    keeps_syncing(&pair, "externals-root").await;
}

/// The error of a cycle whose Git commit SVN's working copy refuses to take.
fn assert_git_to_svn_refused_on_externals(error: &SyncError) {
    let text = error.to_string();
    assert!(
        text.contains("unsupported SVN external or special node"),
        "unexpected error: {error:?}"
    );
    assert!(!text.contains("svn_externals"), "{text}");
}

fn externals_held_rows(pair: &QualifiedPair) -> i64 {
    pair.engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM audit_log
             WHERE repo_id = ?1 AND action = 'svn_to_git_externals_held'",
            rusqlite::params![&pair.repo_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_external_that_is_already_there_holds_only_when_it_changes() {
    let pair = seeded("op-externals-older").await;
    svn_remote(&[
        "mkdir",
        "--quiet",
        "--parents",
        "-m",
        "a shared library elsewhere",
        &url(&pair, "shared/lib"),
    ]);
    let shared = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(&pair, shared, Nothing::OutsideThePath, "shared library").await;
    let feature = branched(&pair).await;

    // The pair's root and one directory below it carry an external from a revision
    // the engine is told it has already handled: a pair that passed the revision
    // before the engine looked for externals.
    svn(&pair, &["update", "--quiet"]);
    for directory in [".", "src"] {
        svn(
            &pair,
            &[
                "propset",
                "--quiet",
                "svn:externals",
                "^/shared/lib ext",
                directory,
            ],
        );
    }
    let set = commit(&pair, "externals from before");
    mark_svn_revision_handled(&pair, set);
    assert_sides_equal(&pair, "older externals");

    // Another property of the same directories changes: alone, then with an edit.
    svn(&pair, &["propset", "--quiet", "svn:ignore", "*.o", "."]);
    svn(&pair, &["propset", "--quiet", "svn:ignore", "*.tmp", "src"]);
    let ignored = commit(&pair, "ignore build output");
    sync_nothing_for_git(
        &pair,
        ignored,
        Nothing::InsideThePath,
        "svn:ignore beside an older external",
    )
    .await;
    svn(
        &pair,
        &["propset", "--quiet", "svn:ignore", "*.o\n*.a", "."],
    );
    put(&pair, "readme.txt", b"edited beside an older external\n");
    commit(&pair, "ignore more, and an edit");
    sync_to_git(&pair, 1, "svn:ignore and an edit beside an older external").await;

    // A merge changes svn:mergeinfo on the root, which carries the external.
    write_in(&feature, "src/feature.c", b"void feature(void) {}\n");
    let first = commit_in(&feature, "feature work");
    write_in(&feature, "src/more.c", b"void more(void) {}\n");
    let second = commit_in(&feature, "more feature work");
    sync_nothing_for_git(&pair, second, Nothing::OutsideThePath, "branch commits").await;
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "merge",
            "--quiet",
            "-c",
            &first.to_string(),
            "^/branches/feature",
        ],
    );
    commit(&pair, "merge one feature revision");
    sync_to_git(&pair, 1, "merge beside an older external").await;
    assert!(has_mergeinfo(&pair));
    assert_eq!(
        git_file(&pair, "src/feature.c").unwrap(),
        b"void feature(void) {}\n"
    );
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "merge",
            "--quiet",
            "--record-only",
            "-c",
            &second.to_string(),
            "^/branches/feature",
        ],
    );
    let recorded = commit(&pair, "record a merge");
    sync_nothing_for_git(
        &pair,
        recorded,
        Nothing::InsideThePath,
        "merge record beside an older external",
    )
    .await;
    assert_eq!(externals_held_rows(&pair), 0, "nothing was held so far");

    // Git to SVN is refused for as long as the path holds an external.
    developer_pull(&pair);
    pair.developer_commit("git-side.txt", "written in Git\n", "a Git change");
    developer_push(&pair);
    let head = svn_youngest(&pair.svn_repo_root);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_git_to_svn_refused_on_externals(&error);
    assert_eq!(svn_youngest(&pair.svn_repo_root), head);
    assert_eq!(externals_held_rows(&pair), 0);

    // A revision that changes the value of an external is held, and named.
    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:externals",
            "^/shared/lib other",
            "src",
        ],
    );
    put(&pair, "readme.txt", b"edited with the changed external\n");
    let changed = commit(&pair, "point the external elsewhere");
    let tip = git_tip(&pair);
    let position = svn_position(&pair);
    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert_held_on_externals(&error, changed, "src");
        assert!(
            error
                .to_string()
                .contains("sets svn:externals on 'src'. An external"),
            "only the directory whose external changed is named: {error}"
        );
        assert_eq!(git_tip(&pair), tip, "{attempt} cycle: nothing is pushed");
        assert_eq!(svn_position(&pair), position);
        assert_eq!(svn_youngest(&pair.svn_repo_root), changed);
    }

    // Emptying the properties lets SVN to Git continue, but the properties are
    // still there, so Git to SVN is still refused.
    for directory in [".", "src"] {
        svn(
            &pair,
            &["propset", "--quiet", "svn:externals", "", directory],
        );
    }
    let _ = std::fs::remove_dir_all(pair.wc.join("ext"));
    let _ = std::fs::remove_dir_all(pair.wc.join("src/ext"));
    let _ = std::fs::remove_dir_all(pair.wc.join("src/other"));
    let emptied = commit(&pair, "empty the externals");
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_git_to_svn_refused_on_externals(&error);
    assert_eq!(svn_position(&pair), emptied);
    assert_eq!(svn_youngest(&pair.svn_repo_root), emptied);
    assert_eq!(
        git_file(&pair, "readme.txt").unwrap(),
        b"edited with the changed external\n"
    );

    // Removing them releases the pair in both directions.
    for directory in [".", "src"] {
        svn(&pair, &["propdel", "--quiet", "svn:externals", directory]);
    }
    commit(&pair, "drop the externals");
    sync_to_svn(&pair, 1, "externals removed").await;
    assert_eq!(
        svn_tree_at(&pair, svn_youngest(&pair.svn_repo_root))["git-side.txt"].0,
        b"written in Git\n"
    );
    assert_quiet(&pair, "externals removed").await;

    keeps_syncing(&pair, "older-externals").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copied_or_replaced_directory_with_an_external_holds_the_pair() {
    let pair = seeded("op-externals-copied").await;
    svn_remote(&[
        "mkdir",
        "--quiet",
        "--parents",
        "-m",
        "a shared library elsewhere",
        &url(&pair, "shared/lib"),
    ]);
    let shared = svn_youngest(&pair.svn_repo_root);
    sync_nothing_for_git(&pair, shared, Nothing::OutsideThePath, "shared library").await;
    let older_external = |pair: &QualifiedPair| {
        svn(pair, &["update", "--quiet"]);
        svn(
            pair,
            &[
                "propset",
                "--quiet",
                "svn:externals",
                "^/shared/lib ext",
                "src",
            ],
        );
        let set = commit(pair, "an external from before");
        mark_svn_revision_handled(pair, set);
        set
    };
    let drop_externals = |pair: &QualifiedPair, directories: &[&str]| {
        svn(pair, &["update", "--quiet"]);
        for directory in directories {
            svn(pair, &["propdel", "--quiet", "svn:externals", directory]);
            let _ = std::fs::remove_dir_all(pair.wc.join(directory).join("ext"));
        }
        commit(pair, "drop the externals")
    };

    // A copy of the directory is a new directory that declares the external.
    older_external(&pair);
    svn(&pair, &["cp", "--quiet", "src", "copy"]);
    let copied = commit(&pair, "copy a directory that has an external");
    let tip = git_tip(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_held_on_externals(&error, copied, "copy");
    assert_eq!(git_tip(&pair), tip);
    let dropped = drop_externals(&pair, &["src", "copy"]);
    pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(svn_position(&pair), dropped);
    assert_sides_equal(&pair, "copy released");
    assert_eq!(
        git_file(&pair, "copy/main.c").unwrap(),
        b"int main(void) { return 0; }\n"
    );
    assert_quiet(&pair, "copy released").await;

    // A directory put in the place of itself, with the same external, is new too.
    let set = older_external(&pair);
    // One revision deletes the directory and copies it back from the revision before:
    // no file and no property differs, and only the SVN log shows the replacement.
    let source = format!("{}/src", pair.svn_url);
    let output = Command::new("svnmucc")
        .args(["--non-interactive", "--username", "fixture", "-m"])
        .args(["replace the directory with itself", "rm", &source])
        .args(["cp", &set.to_string(), &source, &source])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svnmucc: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let restored = svn_youngest(&pair.svn_repo_root);
    let tip = git_tip(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert_held_on_externals(&error, restored, "src");
    assert_eq!(git_tip(&pair), tip);
    drop_externals(&pair, &["src"]);
    pair.engine.run_sync_cycle().await.unwrap();
    assert_sides_equal(&pair, "restored directory released");
    assert_quiet(&pair, "restored directory released").await;

    keeps_syncing(&pair, "copied-externals").await;
}

// ---------------------------------------------------------------------------
// GIT-EOL
// ---------------------------------------------------------------------------

fn developer_write(pair: &QualifiedPair, path: &str, bytes: &[u8]) {
    let target = pair.developer.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn git_line_endings_reach_svn_exactly() {
    let pair = pair("op-git-eol").await;
    // The lab's case: an LF file, then the same file with CRLF, as two commits.
    developer_write(&pair, "eol.txt", b"line\n");
    developer_commit_all(&pair, "lf");
    developer_write(&pair, "eol.txt", b"line\r\n");
    developer_commit_all(&pair, "crlf");
    developer_push(&pair);
    sync_to_svn(&pair, 2, "LF then CRLF").await;
    assert_eq!(git_file(&pair, "eol.txt").unwrap(), b"line\r\n");
    assert_quiet(&pair, "LF then CRLF").await;

    // CRLF, mixed, lone carriage returns and no final newline, added together.
    developer_write(&pair, "crlf.txt", b"one\r\ntwo\r\nthree\r\n");
    developer_write(&pair, "mixed.txt", b"unix\nwindows\r\nold mac\rend");
    developer_write(&pair, "cr.txt", b"one\rtwo\r");
    developer_commit_all(&pair, "line endings of every kind");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git CRLF and mixed add").await;
    assert_quiet(&pair, "Git CRLF and mixed add").await;

    // Edits that change only line endings, in both directions.
    developer_write(&pair, "crlf.txt", b"one\ntwo\nthree\n");
    developer_write(&pair, "mixed.txt", b"unix\r\nwindows\nold mac\rend\n");
    developer_commit_all(&pair, "change only line endings");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git line-ending-only edit").await;
    assert_quiet(&pair, "Git line-ending-only edit").await;

    // An SVN edit to the CRLF file keeps its line endings on the way back.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "eol.txt", b"line\r\nsecond line\r\n");
    commit(&pair, "SVN edit to the CRLF file");
    sync_to_git(&pair, 1, "SVN edit to a CRLF file").await;
    assert_eq!(
        git_file(&pair, "eol.txt").unwrap(),
        b"line\r\nsecond line\r\n"
    );

    keeps_syncing(&pair, "git-eol").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn git_line_endings_follow_an_svn_line_ending_rule_or_are_held() {
    let pair = pair("op-git-eol-style").await;
    put(&pair, "native.txt", b"one\ntwo\n");
    put(&pair, "windows.txt", b"one\r\ntwo\r\n");
    put(&pair, "unix.txt", b"one\ntwo\n");
    svn(&pair, &["add", "--force", "--quiet", "."]);
    for (file, style) in [
        ("native.txt", "native"),
        ("windows.txt", "CRLF"),
        ("unix.txt", "LF"),
    ] {
        svn(&pair, &["propset", "--quiet", "svn:eol-style", style, file]);
    }
    commit(&pair, "files with svn:eol-style");
    sync_to_git(&pair, 1, "svn:eol-style files").await;
    assert_eq!(git_file(&pair, "native.txt").unwrap(), b"one\ntwo\n");
    assert_eq!(git_file(&pair, "windows.txt").unwrap(), b"one\r\ntwo\r\n");

    // A Git edit in the form SVN stores crosses, and the rule stays in SVN.
    developer_pull(&pair);
    developer_write(&pair, "native.txt", b"one\ntwo\nthree\n");
    developer_write(&pair, "windows.txt", b"one\r\ntwo\r\nthree\r\n");
    developer_write(&pair, "unix.txt", b"one\ntwo\nthree\n");
    developer_commit_all(&pair, "edits in the stored form");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git edits in the stored form").await;
    assert_quiet(&pair, "Git edits in the stored form").await;
    for file in ["native.txt", "windows.txt", "unix.txt"] {
        let output = Command::new("svn")
            .args([
                "propget",
                "svn:eol-style",
                &format!("{}/{file}", pair.svn_url),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success() && !output.stdout.is_empty(),
            "{file} lost svn:eol-style"
        );
    }

    // A Git edit with CRLF in a file SVN stores with LF is held by name before SVN is
    // written: SVN would store other bytes than Git holds.
    developer_write(&pair, "native.txt", b"one\r\ntwo\r\nthree\r\nfour\r\n");
    developer_commit_all(&pair, "CRLF into a native file");
    let sha = get_head_sha(&pair.developer);
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "svn_would_store_other_bytes"
                    && detail.contains("'native.txt'")
                    && detail.contains(&sha)),
            "{attempt} cycle: unexpected error: {error:?}"
        );
        assert_eq!(svn_youngest(&pair.svn_repo_root), before, "SVN untouched");
    }
}
