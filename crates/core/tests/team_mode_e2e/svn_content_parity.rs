//! SVN content reaches Git byte for byte in Team mode.
//!
//! Every test drives the real engine against a real `file://` SVN repository and a
//! local bare Git origin. After each cycle the whole tree is compared, not one file:
//! what `svn export --ignore-keywords` yields at the SVN head must equal, path for path
//! and byte for byte, the tree at the tip of the Git remote branch.
//!
//! The executable bit and the file type are compared too: an SVN link (`svn:special`)
//! is a Git link (mode 120000) with the same target, and nothing else.

use super::*;

pub(super) fn put(pair: &QualifiedPair, path: &str, bytes: &[u8]) {
    let target = pair.wc.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
}

/// Commit everything in the working copy as one revision.
pub(super) fn commit(pair: &QualifiedPair, message: &str) -> i64 {
    svn_cli(&pair.wc, &["add", "--force", "--quiet", "."]);
    let revision = svn_commit_wc(&pair.wc, message);
    svn_cli(&pair.wc, &["update", "--quiet"]);
    revision
}

pub(super) fn svn(pair: &QualifiedPair, args: &[&str]) {
    svn_cli(&pair.wc, args);
}

/// The files SVN holds at `revision`, read without following links.
fn svn_content_at(pair: &QualifiedPair, revision: i64) -> BTreeMap<String, Vec<u8>> {
    svn_tree_at(pair, revision)
        .into_iter()
        .map(|(name, (bytes, _))| (name, bytes))
        .collect()
}

/// The files and links SVN holds at `revision`, each with the Git mode it stands for:
/// a link's bytes are its target, read without following it.
pub(super) fn svn_tree_at(
    pair: &QualifiedPair,
    revision: i64,
) -> BTreeMap<String, (Vec<u8>, &'static str)> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<String, (Vec<u8>, &'static str)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &path, files);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            if kind.is_symlink() {
                use std::os::unix::ffi::OsStrExt;
                let target = std::fs::read_link(&path).unwrap();
                files.insert(name, (target.as_os_str().as_bytes().to_vec(), "120000"));
                continue;
            }
            use std::os::unix::fs::PermissionsExt;
            let executable = std::fs::symlink_metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0;
            let mode = if executable { "100755" } else { "100644" };
            files.insert(name, (std::fs::read(&path).unwrap(), mode));
        }
    }
    let destination = pair
        .tmp
        .path()
        .join(format!("content-{revision}-{}", uuid::Uuid::new_v4()));
    let output = Command::new("svn")
        .args([
            "export",
            "--quiet",
            "--ignore-keywords",
            "--ignore-externals",
            "-r",
            &revision.to_string(),
            &format!("{}@{revision}", pair.svn_url),
            destination.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "svn export r{revision}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut files = BTreeMap::new();
    visit(&destination, &destination, &mut files);
    files
}

fn describe(bytes: Option<&Vec<u8>>) -> String {
    match bytes {
        None => "absent".into(),
        Some(bytes) => format!(
            "{} bytes, sha256 {}",
            bytes.len(),
            hex::encode(sha2::Sha256::digest(bytes))
        ),
    }
}

/// Both sides hold the same paths with the same bytes and the same type: a regular
/// file, an executable file or a link, whose bytes are its target. The Git side is
/// read from the remote, not from the engine's checkout.
pub(super) fn assert_sides_equal(pair: &QualifiedPair, step: &str) {
    let head = svn_youngest(&pair.svn_repo_root);
    let svn_side = svn_content_at(pair, head);
    let git_side = tracked_tree_at(&pair.bare, "refs/heads/main");
    let names: std::collections::BTreeSet<&String> =
        svn_side.keys().chain(git_side.keys()).collect();
    let different: Vec<String> = names
        .into_iter()
        .filter(|name| svn_side.get(*name) != git_side.get(*name))
        .map(|name| {
            format!(
                "{name}: SVN {} / Git {}",
                describe(svn_side.get(name)),
                describe(git_side.get(name))
            )
        })
        .collect();
    assert!(
        different.is_empty(),
        "after {step}, SVN r{head} and the Git remote differ:\n{}",
        different.join("\n")
    );
    // Git holds each path with the type SVN gives it: a link where SVN has a link,
    // and a file that is executable exactly where SVN says so.
    let svn_modes: BTreeMap<String, &str> = svn_tree_at(pair, head)
        .into_iter()
        .map(|(name, (_, mode))| (name, mode))
        .collect();
    let listing = git_output(&pair.bare, &["ls-tree", "-r", "refs/heads/main"]);
    let git_modes: BTreeMap<String, &str> = listing
        .lines()
        .map(|line| {
            let (meta, name) = line.split_once('\t').unwrap();
            (name.to_string(), meta.split(' ').next().unwrap())
        })
        .collect();
    if git_modes.keys().all(|name| !name.starts_with('"')) {
        assert_eq!(svn_modes, git_modes, "after {step}, file modes differ");
    } else {
        // Git quotes names outside ASCII in this listing; compare the modes alone.
        let mut svn_side: Vec<&str> = svn_modes.values().copied().collect();
        let mut git_side: Vec<&str> = git_modes.values().copied().collect();
        svn_side.sort_unstable();
        git_side.sort_unstable();
        assert_eq!(svn_side, git_side, "after {step}, file modes differ");
    }
    assert_eq!(
        git_output(&pair.bridge, &["status", "--porcelain"]),
        "",
        "after {step}, the engine checkout is not clean"
    );
    assert_eq!(
        get_head_sha(&pair.bridge),
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        "after {step}, the engine checkout is not at the remote tip"
    );
}

/// Run one cycle that must carry `revisions` SVN revisions to Git and leave both sides equal.
pub(super) async fn sync_to_git(pair: &QualifiedPair, revisions: usize, step: &str) {
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{step}: cycle failed: {error}"));
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (revisions, 0),
        "{step}: unexpected cycle counts"
    );
    assert_sides_equal(pair, step);
}

pub(super) async fn pair(label: &str) -> QualifiedPair {
    QualifiedPair::new_with_svn_branch(&unique_pair_id(label), "trunk").await
}

/// Bytes that no text encoding accepts: every byte value, NULs and a PNG signature.
pub(super) fn binary(seed: u8, len: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0".to_vec();
    bytes.extend((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)));
    bytes
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_file_alone_is_added_edited_and_deleted() {
    let pair = pair("content-binary-alone").await;
    put(&pair, "logo.png", &binary(1, 4096));
    commit(&pair, "add binary");
    sync_to_git(&pair, 1, "binary add").await;

    put(&pair, "logo.png", &binary(2, 5000));
    commit(&pair, "edit binary");
    sync_to_git(&pair, 1, "binary edit").await;

    svn(&pair, &["rm", "--quiet", "logo.png"]);
    commit(&pair, "delete binary");
    sync_to_git(&pair, 1, "binary delete").await;
    assert!(!pair.bridge.join("logo.png").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_and_text_in_one_revision_both_arrive() {
    let pair = pair("content-binary-mixed").await;
    put(&pair, "assets/icon.bin", &binary(3, 2000));
    put(&pair, "assets/readme.txt", b"about the icon\n");
    commit(&pair, "add binary and text");
    sync_to_git(&pair, 1, "mixed add").await;

    put(&pair, "assets/icon.bin", &binary(4, 2100));
    put(&pair, "assets/readme.txt", b"about the new icon\n");
    commit(&pair, "edit binary and text");
    sync_to_git(&pair, 1, "mixed edit").await;

    svn(&pair, &["rm", "--quiet", "assets/icon.bin"]);
    put(&pair, "assets/readme.txt", b"the icon is gone\n");
    commit(&pair, "delete binary, edit text");
    sync_to_git(&pair, 1, "mixed delete").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_that_are_not_utf8_survive_add_and_edit() {
    let pair = pair("content-latin1").await;
    // "café\n" and "naïve\n" in Latin-1, then a UTF-16 file with a byte order mark.
    put(&pair, "latin1.txt", b"caf\xe9\nna\xefve\nplain line\n");
    put(&pair, "utf16.txt", b"\xff\xfeh\0i\0\n\0");
    commit(&pair, "add non-UTF-8 text");
    sync_to_git(&pair, 1, "Latin-1 add").await;

    put(
        &pair,
        "latin1.txt",
        b"caf\xe9\nna\xefve\nplain line changed\nd\xe9j\xe0\n",
    );
    commit(&pair, "edit non-UTF-8 text");
    sync_to_git(&pair, 1, "Latin-1 edit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn line_endings_are_kept_exactly() {
    let pair = pair("content-line-endings").await;
    put(&pair, "crlf.txt", b"one\r\ntwo\r\nthree\r\n");
    put(&pair, "mixed.txt", b"unix\nwindows\r\nold mac\rend");
    put(&pair, "no-newline.txt", b"no newline at end");
    commit(&pair, "add line endings");
    sync_to_git(&pair, 1, "CRLF add").await;

    put(
        &pair,
        "crlf.txt",
        b"one\r\ntwo changed\r\nthree\r\nfour\r\n",
    );
    put(&pair, "mixed.txt", b"unix\r\nwindows\nold mac\rend\n");
    put(&pair, "no-newline.txt", b"now with a newline\n");
    commit(&pair, "edit line endings");
    sync_to_git(&pair, 1, "CRLF edit").await;

    // CRLF to LF and back is a change in nothing but carriage returns.
    put(&pair, "crlf.txt", b"one\ntwo changed\nthree\nfour\n");
    commit(&pair, "CRLF to LF");
    sync_to_git(&pair, 1, "CRLF to LF").await;
    put(
        &pair,
        "crlf.txt",
        b"one\r\ntwo changed\r\nthree\r\nfour\r\n",
    );
    commit(&pair, "LF to CRLF");
    sync_to_git(&pair, 1, "LF to CRLF").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_files_are_added_filled_emptied_and_deleted() {
    let pair = pair("content-empty").await;
    put(&pair, "empty.txt", b"");
    commit(&pair, "add empty file");
    sync_to_git(&pair, 1, "empty add").await;
    assert_eq!(std::fs::read(pair.bridge.join("empty.txt")).unwrap(), b"");

    put(&pair, "empty.txt", b"no longer empty\n");
    commit(&pair, "fill empty file");
    sync_to_git(&pair, 1, "empty filled").await;

    put(&pair, "empty.txt", b"");
    commit(&pair, "empty the file");
    sync_to_git(&pair, 1, "file emptied").await;

    svn(&pair, &["rm", "--quiet", "empty.txt"]);
    commit(&pair, "delete empty file");
    sync_to_git(&pair, 1, "empty delete").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_copies_and_replacements_carry_exact_content() {
    let pair = pair("content-structure").await;
    put(&pair, "src/a.bin", &binary(5, 1500));
    put(&pair, "src/b.txt", b"b\r\n");
    put(&pair, "src/deep/c.txt", b"c\n");
    put(&pair, "swap", b"a file that becomes a directory\n");
    put(&pair, "tree/leaf.txt", b"a directory that becomes a file\n");
    commit(&pair, "seed");
    sync_to_git(&pair, 1, "seed").await;

    svn(&pair, &["mv", "--quiet", "src/a.bin", "src/renamed.bin"]);
    commit(&pair, "rename binary");
    sync_to_git(&pair, 1, "file rename").await;

    svn(&pair, &["mv", "--quiet", "src/b.txt", "src/b2.txt"]);
    put(&pair, "src/b2.txt", b"b\r\nand more\r\n");
    commit(&pair, "rename and edit");
    sync_to_git(&pair, 1, "rename with edit").await;

    svn(&pair, &["cp", "--quiet", "src/renamed.bin", "copy.bin"]);
    commit(&pair, "copy file");
    sync_to_git(&pair, 1, "file copy").await;

    svn(&pair, &["cp", "--quiet", "src", "src-copy"]);
    commit(&pair, "copy directory");
    sync_to_git(&pair, 1, "directory copy").await;

    svn(&pair, &["mv", "--quiet", "src", "lib"]);
    commit(&pair, "rename directory");
    sync_to_git(&pair, 1, "directory rename").await;

    // Replace: delete and add the same path in one revision.
    svn(&pair, &["rm", "--quiet", "copy.bin"]);
    put(&pair, "copy.bin", b"now text\n");
    commit(&pair, "replace file");
    sync_to_git(&pair, 1, "file replace").await;

    svn(&pair, &["rm", "--quiet", "swap"]);
    commit(&pair, "remove file before directory");
    put(&pair, "swap/inside.txt", b"inside\n");
    svn(&pair, &["rm", "--quiet", "tree"]);
    commit(&pair, "file to directory, and a directory removed");
    put(&pair, "tree", b"now a file\n");
    commit(&pair, "directory to file");
    sync_to_git(&pair, 3, "file and directory swaps").await;

    svn(&pair, &["rm", "--quiet", "src-copy"]);
    commit(&pair, "delete directory");
    sync_to_git(&pair, 1, "directory delete").await;
    assert!(!pair.bridge.join("src-copy").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn names_that_need_escaping_are_carried() {
    let pair = pair("content-names").await;
    for name in [
        "with space.txt",
        "100%.txt",
        "hash#tag.txt",
        "at@sign.txt",
        "dir with space/plus+and&.txt",
        "question?.txt",
        "-leading-dash.txt",
    ] {
        put(&pair, name, format!("{name}\r\n").as_bytes());
    }
    // `svn add --force .` covers names a bare argument would misread.
    commit(&pair, "add escaped names");
    sync_to_git(&pair, 1, "escaped names add").await;

    put(&pair, "100%.txt", b"edited\n");
    put(&pair, "at@sign.txt", &binary(6, 300));
    commit(&pair, "edit escaped names");
    sync_to_git(&pair, 1, "escaped names edit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn names_outside_ascii_are_carried() {
    let pair = pair("content-unicode-names").await;
    put(&pair, "雪 snow.txt", "snow\r\n".as_bytes());
    put(&pair, "深/caf\u{e9}.bin", &binary(15, 200));
    commit(&pair, "add names outside ASCII");
    sync_to_git(&pair, 1, "non-ASCII names add").await;

    put(&pair, "雪 snow.txt", b"melted\n");
    svn(&pair, &["rm", "--quiet", "深/caf\u{e9}.bin"]);
    commit(&pair, "edit and delete names outside ASCII");
    sync_to_git(&pair, 1, "non-ASCII names edit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backlog_of_revisions_arrives_in_order() {
    let pair = pair("content-backlog").await;
    put(&pair, "data.bin", &binary(7, 800));
    commit(&pair, "r+1");
    put(&pair, "notes.txt", b"caf\xe9\r\n");
    commit(&pair, "r+2");
    put(&pair, "data.bin", &binary(8, 900));
    put(&pair, "empty", b"");
    commit(&pair, "r+3");
    svn(&pair, &["rm", "--quiet", "notes.txt"]);
    commit(&pair, "r+4");
    put(&pair, "notes.txt", b"back again\n");
    commit(&pair, "r+5");
    let before = count_git_commits(&pair.bridge);
    sync_to_git(&pair, 5, "five pending revisions").await;
    assert_eq!(count_git_commits(&pair.bridge), before + 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_property_only_revision_changes_nothing_in_git() {
    let pair = pair("content-props").await;
    put(&pair, "tool.sh", b"#!/bin/sh\necho hi\n");
    put(&pair, "data.bin", &binary(9, 600));
    commit(&pair, "add files");
    sync_to_git(&pair, 1, "add").await;
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);

    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:mime-type",
            "image/png",
            "data.bin",
        ],
    );
    svn(&pair, &["propset", "--quiet", "owner", "nobody", "tool.sh"]);
    commit(&pair, "properties only");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );
    assert_sides_equal(&pair, "property-only revision");

    // The next content revision is not held up by it.
    put(&pair, "data.bin", &binary(10, 700));
    commit(&pair, "content after properties");
    sync_to_git(&pair, 1, "content after properties").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_git_ignores_is_still_carried() {
    let pair = pair("content-ignored").await;
    put(&pair, ".gitignore", b"*.log\nbuild/\n");
    commit(&pair, "add ignore rules");
    sync_to_git(&pair, 1, "ignore rules").await;

    put(&pair, "run.log", b"a log SVN holds\n");
    put(&pair, "build/out.bin", &binary(11, 400));
    commit(&pair, "add files Git would ignore");
    sync_to_git(&pair, 1, "ignored names add").await;

    put(&pair, "run.log", b"a log SVN holds, edited\n");
    commit(&pair, "edit ignored file");
    sync_to_git(&pair, 1, "ignored name edit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_files_and_a_large_binary_arrive_within_limits() {
    let pair = pair("content-large").await;
    for index in 0..1000 {
        put(
            &pair,
            &format!("many/d{}/f{index}.txt", index % 20),
            format!("file {index}\r\n").as_bytes(),
        );
    }
    commit(&pair, "a thousand files");
    let started = std::time::Instant::now();
    sync_to_git(&pair, 1, "1,000 files").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(120),
        "1,000 files took {:?}",
        started.elapsed()
    );

    put(&pair, "big.bin", &binary(12, 50 * 1024 * 1024));
    commit(&pair, "a 50 MB binary");
    let started = std::time::Instant::now();
    sync_to_git(&pair, 1, "50 MB binary").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(120),
        "50 MB binary took {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_untracked_file_in_the_way_stops_the_pair_untouched() {
    let pair = pair("content-untracked").await;
    // Excluded locally, so the checkout counts as clean and the cycle reaches
    // the write. A visible untracked file is refused earlier as a dirty checkout.
    std::fs::write(pair.bridge.join(".git/info/exclude"), "stray.txt\n").unwrap();
    std::fs::write(pair.bridge.join("stray.txt"), b"left by someone else\n").unwrap();
    put(&pair, "stray.txt", b"from SVN\n");
    put(&pair, "other.txt", b"also from SVN\n");
    let revision = commit(&pair, "collides with an untracked file");
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let head = get_head_sha(&pair.bridge);

    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}")) && detail.contains("stray.txt")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );
    assert_eq!(get_head_sha(&pair.bridge), head);
    assert_eq!(
        std::fs::read(pair.bridge.join("stray.txt")).unwrap(),
        b"left by someone else\n"
    );
    assert!(!pair.bridge.join("other.txt").exists());
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .0,
        revision - 1
    );

    // A file left by an interrupted run of this same revision holds SVN's bytes
    // and does not stop it.
    std::fs::write(pair.bridge.join("stray.txt"), b"from SVN\n").unwrap();
    sync_to_git(&pair, 1, "retry with SVN's own bytes in place").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_git_rule_that_rewrites_content_is_not_published() {
    let pair = pair("content-rewrite").await;
    // A line-ending rule makes Git store other bytes than the checkout holds.
    put(&pair, ".gitattributes", b"*.txt text eol=lf\n");
    commit(&pair, "add a line-ending rule");
    sync_to_git(&pair, 1, "line-ending rule").await;

    put(&pair, "windows.txt", b"one\r\ntwo\r\n");
    let revision = commit(&pair, "CRLF file under the rule");
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let head = get_head_sha(&pair.bridge);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}"))
                && detail.contains("windows.txt")
                && detail.contains("does not hold the bytes SVN stores")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );
    assert_eq!(get_head_sha(&pair.bridge), head);
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    assert!(!pair.bridge.join("windows.txt").exists());
    let audited: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'svn_to_git_content_mismatch' AND svn_rev = ?1",
            [revision],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_ending_only_edit_under_a_git_rule_is_not_recorded_as_synced() {
    let pair = pair("content-eol-only").await;
    put(&pair, ".gitattributes", b"*.txt text eol=lf\n");
    put(&pair, "notes.txt", b"one\ntwo\n");
    commit(&pair, "a line-ending rule and an LF file");
    sync_to_git(&pair, 1, "LF file under the rule").await;

    // Only carriage returns change. Git's rule strips them when the file is
    // staged, so Git sees nothing to commit while SVN holds other bytes.
    put(&pair, "notes.txt", b"one\r\ntwo\r\n");
    let revision = commit(&pair, "LF to CRLF");
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}"))
                && detail.contains("notes.txt")
                && detail.contains("leave nothing to commit")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );
    assert_eq!(get_head_sha(&pair.bridge), tip);
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .0,
        revision - 1,
        "the revision must stay pending"
    );
    let no_target: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'svn_to_git_no_target' AND svn_rev = ?1",
            [revision],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(no_target, 0);
}

/// A line-ending rule that arrives from SVN after a CRLF file was stored. The
/// commit for the revision that adds the rule holds that revision's paths
/// only, so the engine does not renormalise the CRLF file. Git reports that
/// file as changed, or not, as its stat cache has it; the file holds its
/// committed bytes, which are SVN's, so the revision crosses either way and
/// the pair keeps running. The team stores the file with the rule's line
/// endings by a commit of its own, which syncs.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_ending_rule_added_later_does_not_renormalise_a_stored_file() {
    let pair = pair("content-eol-later").await;
    put(&pair, "windows.txt", b"one\r\ntwo\r\n");
    put(&pair, "other.md", b"one\n");
    commit(&pair, "a CRLF file");
    sync_to_git(&pair, 1, "CRLF file").await;
    let stored = git_output(&pair.bare, &["rev-parse", "refs/heads/main:windows.txt"]);

    put(&pair, ".gitattributes", b"*.txt text eol=lf\n");
    commit(&pair, "a line-ending rule over the stored file");
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("the rule crosses to Git");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(
        git_output(
            &pair.bare,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "refs/heads/main"
            ]
        ),
        ".gitattributes",
        "the commit holds the revision's path only"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main:windows.txt"]),
        stored,
        "the stored file was not renormalised"
    );
    assert_remote_equals_svn(&pair, "rule from SVN");
    assert_quiet(&pair, "rule from SVN").await;
    assert_quiet(&pair, "rule from SVN, again").await;

    // The team's own commit stores the file as the rule wants it.
    developer_pull(&pair);
    git_cli(&pair.developer, &["add", "--renormalize", "."]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "store LF line endings"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "normalised in Git").await;
    assert_eq!(
        svn_content_at(&pair, svn_youngest(&pair.svn_repo_root))["windows.txt"],
        b"one\ntwo\n"
    );
    assert_quiet(&pair, "normalised in Git").await;
}

/// SVN's head and the tip of the Git remote hold the same files, and the
/// engine's checkout is at that tip. Unlike [`assert_sides_equal`] this does
/// not ask Git whether the checkout is clean: a file stored before a rule that
/// converts it may be reported as modified while it holds its committed bytes.
fn assert_remote_equals_svn(pair: &QualifiedPair, step: &str) {
    let head = svn_youngest(&pair.svn_repo_root);
    assert_eq!(
        svn_content_at(pair, head),
        tracked_tree_at(&pair.bare, "refs/heads/main"),
        "after {step}, SVN r{head} and the Git remote differ"
    );
    assert_eq!(
        get_head_sha(&pair.bridge),
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        "after {step}, the engine checkout is not at the remote tip"
    );
    // Every tracked file of the checkout holds its committed bytes.
    for (name, bytes) in tracked_tree_at(&pair.bridge, "HEAD") {
        assert_eq!(
            std::fs::read(pair.bridge.join(&name)).unwrap(),
            bytes,
            "after {step}, '{name}' in the engine checkout"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wide_revision_with_no_common_directory_arrives() {
    let pair = pair("content-wide").await;
    // Files nobody changes later, some of them large: a later revision must not
    // have to fetch them.
    put(&pair, "untouched/big.bin", &binary(20, 8 * 1024 * 1024));
    for index in 0..30 {
        put(&pair, &format!("top{index}.txt"), b"seed\n");
        put(&pair, &format!("d{index}/only.txt"), b"seed\n");
        put(
            &pair,
            &format!("crowd/f{index}.bin"),
            &binary(index as u8, 64),
        );
    }
    commit(&pair, "seed a wide tree");
    sync_to_git(&pair, 1, "wide seed").await;

    // More than sixteen files with no directory in common: files at the top,
    // one file in each of many directories, and many files in one directory.
    for index in 0..10 {
        put(&pair, &format!("top{index}.txt"), b"changed\r\n");
        put(&pair, &format!("d{index}/only.txt"), b"");
        put(
            &pair,
            &format!("crowd/f{index}.bin"),
            &binary(100 + index as u8, 80),
        );
    }
    svn(&pair, &["rm", "--quiet", "crowd/f29.bin", "top29.txt"]);
    commit(&pair, "a wide change");
    sync_to_git(&pair, 1, "wide change").await;
}

/// Turn Git LFS on for a pair: the filters are installed in the engine's checkout
/// itself, so that they apply whatever the machine's own Git configuration says.
fn enable_lfs(pair: &mut QualifiedPair) {
    git_cli(&pair.bridge, &["lfs", "install", "--local"]);
    pair.engine.set_lfs_threshold_bytes(4096);
}

/// With Git LFS on, Git's root attributes file is SVN's plus the engine's tracking
/// lines. Every other path must still equal SVN byte for byte once LFS pointers
/// are resolved.
///
/// The Git side is what the engine published: the tree at the tip of the remote
/// branch, with each Git LFS pointer replaced by the object the remote's LFS
/// store holds for it, proven against the pointer's `oid`. It is not read from
/// the engine's checkout, whose file under an LFS rule may hold either the
/// object's bytes (after an SVN revision was written there) or the pointer's
/// (after a reset, which never smudges). That the checkout holds one of the two
/// is checked for every path as well.
fn assert_sides_equal_through_lfs(pair: &QualifiedPair, step: &str) -> String {
    let head = svn_youngest(&pair.svn_repo_root);
    let mut svn_side = svn_content_at(pair, head);
    let mut git_side = BTreeMap::new();
    for (name, blob) in tracked_tree_at(&pair.bare, "refs/heads/main") {
        let resolved = match reposync_core::lfs::canonical_lfs_pointer(&blob) {
            Some(pointer) => {
                let stored = pair
                    .bare
                    .join("lfs/objects")
                    .join(&pointer.oid[..2])
                    .join(&pointer.oid[2..4])
                    .join(&pointer.oid);
                let object = std::fs::read(&stored).unwrap_or_else(|error| {
                    panic!("after {step}, the Git remote has no LFS object for '{name}': {error}")
                });
                assert_eq!(
                    hex::encode(sha2::Sha256::digest(&object)),
                    pointer.oid,
                    "after {step}, the LFS object for '{name}' is not the one its pointer names"
                );
                assert_eq!(
                    object.len() as u64,
                    pointer.size,
                    "after {step}, the LFS object for '{name}' has another size than its pointer says"
                );
                object
            }
            None => {
                assert!(
                    !reposync_core::lfs::begins_like_lfs_pointer(&blob),
                    "after {step}, '{name}' on the Git remote is pointer text Git LFS does not write"
                );
                blob.clone()
            }
        };
        let in_checkout = std::fs::read(pair.bridge.join(&name)).unwrap();
        assert!(
            in_checkout == resolved || in_checkout == blob,
            "after {step}, '{name}' in the engine checkout holds neither its content nor its blob"
        );
        git_side.insert(name, resolved);
    }
    let attributes = String::from_utf8(git_side.remove(".gitattributes").unwrap()).unwrap();
    let from_svn = svn_side
        .remove(".gitattributes")
        .map(|bytes| String::from_utf8(bytes).unwrap())
        .unwrap_or_default();
    for line in from_svn.lines() {
        assert!(
            attributes.lines().any(|kept| kept == line.trim()),
            "after {step}, SVN's attribute line {line:?} is missing from Git: {attributes}"
        );
    }
    let names: std::collections::BTreeSet<&String> =
        svn_side.keys().chain(git_side.keys()).collect();
    let different: Vec<String> = names
        .into_iter()
        .filter(|name| svn_side.get(*name) != git_side.get(*name))
        .map(|name| {
            format!(
                "{name}: SVN {} / Git {}",
                describe(svn_side.get(name)),
                describe(git_side.get(name))
            )
        })
        .collect();
    assert!(
        different.is_empty(),
        "after {step}, SVN r{head} and the Git remote (through LFS) differ:\n{}",
        different.join("\n")
    );
    assert_eq!(
        git_output(&pair.bridge, &["status", "--porcelain"]),
        "",
        "after {step}, the engine checkout is not clean"
    );
    assert_eq!(
        get_head_sha(&pair.bridge),
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        "after {step}, the engine checkout is not at the remote tip"
    );
    attributes
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_attribute_changes_keep_the_engines_lfs_lines() {
    let mut pair = pair("content-lfs-attributes").await;
    enable_lfs(&mut pair);

    // SVN adds its own attributes file and a file above the threshold at once.
    put(&pair, ".gitattributes", b"*.md linguist-documentation\n");
    put(&pair, "model.bin", &binary(30, 20_000));
    put(&pair, "small.dat", &binary(31, 100));
    commit(&pair, "attributes and a large file");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    let attributes = assert_sides_equal_through_lfs(&pair, "attributes with a large file");
    let lfs_line = attributes
        .lines()
        .find(|line| line.contains("filter=lfs"))
        .unwrap_or_else(|| panic!("no LFS line: {attributes}"))
        .to_string();
    let stored = tracked_tree_at(&pair.bare, "refs/heads/main");
    assert!(stored["model.bin"].starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
    assert_eq!(stored["small.dat"], binary(31, 100));

    // A later SVN edit of the attributes file does not drop the engine's line.
    put(
        &pair,
        ".gitattributes",
        b"*.md linguist-documentation\n*.rst linguist-documentation\n",
    );
    commit(&pair, "edit attributes");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    let attributes = assert_sides_equal_through_lfs(&pair, "attributes edit");
    assert!(
        attributes.lines().any(|line| line == lfs_line),
        "{attributes}"
    );

    // Nor does deleting it in SVN, and the large file still changes as a pointer.
    svn(&pair, &["rm", "--quiet", ".gitattributes"]);
    put(&pair, "model.bin", &binary(32, 30_000));
    commit(&pair, "delete attributes, edit the large file");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    let attributes = assert_sides_equal_through_lfs(&pair, "attributes delete");
    assert!(
        attributes.lines().any(|line| line == lfs_line),
        "{attributes}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_revision_with_a_first_large_file_leaves_the_checkout_clean() {
    let mut pair = pair("content-lfs-rollback").await;
    enable_lfs(&mut pair);
    // A rule only this checkout has: Git strips carriage returns from text files.
    std::fs::write(
        pair.bridge.join(".git/info/attributes"),
        "*.txt text eol=lf\n",
    )
    .unwrap();
    put(&pair, "first-large.bin", &binary(33, 20_000));
    put(&pair, "windows.txt", b"one\r\ntwo\r\n");
    let revision = commit(&pair, "a large file and a CRLF file");
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);

    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}")) && detail.contains("windows.txt")),
        "unexpected error: {error:?}"
    );
    // Nothing is left behind, including the attributes file the LFS step created.
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    assert!(!pair.bridge.join(".gitattributes").exists());
    assert!(!pair.bridge.join("first-large.bin").exists());
    assert_eq!(get_head_sha(&pair.bridge), tip);
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );

    // With the rule gone the same revision goes through on the next cycle.
    std::fs::remove_file(pair.bridge.join(".git/info/attributes")).unwrap();
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(stats.svn_to_git_count, 1);
    assert_sides_equal_through_lfs(&pair, "retry after the rule was removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn git_changes_still_reach_svn_between_content_revisions() {
    let pair = pair("content-both-ways").await;
    put(&pair, "shared.bin", &binary(13, 512));
    commit(&pair, "binary from SVN");
    sync_to_git(&pair, 1, "SVN binary").await;

    git_cli(&pair.developer, &["pull", "--quiet", "origin", "main"]);
    pair.developer_commit("from-git.txt", "written in Git\n", "Git change");
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    assert_sides_equal(&pair, "Git change to SVN");

    svn(&pair, &["update", "--quiet"]);
    put(&pair, "shared.bin", &binary(14, 640));
    put(&pair, "from-git.txt", b"edited in SVN\r\n");
    commit(&pair, "SVN edits both");
    sync_to_git(&pair, 1, "SVN edit after Git change").await;
}

/// One cycle that carries `commits` Git commits to SVN and leaves both sides equal.
pub(super) async fn sync_to_svn(pair: &QualifiedPair, commits: usize, step: &str) {
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .unwrap_or_else(|error| panic!("{step}: cycle failed: {error}"));
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (0, commits),
        "{step}: unexpected cycle counts"
    );
    assert_sides_equal(pair, step);
}

/// A cycle with nothing pending does nothing: no echo of the last change.
pub(super) async fn assert_quiet(pair: &QualifiedPair, step: &str) {
    let revision = svn_youngest(&pair.svn_repo_root);
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        (stats.svn_to_git_count, stats.git_to_svn_count),
        (0, 0),
        "{step}: a repeat cycle did work"
    );
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        revision,
        "{step}: echo in SVN"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip,
        "{step}: echo in Git"
    );
}

pub(super) fn developer_pull(pair: &QualifiedPair) {
    git_cli(
        &pair.developer,
        &["pull", "--quiet", "--ff-only", "origin", "main"],
    );
}

pub(super) fn developer_push(pair: &QualifiedPair) {
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
}

fn svn_has_executable(pair: &QualifiedPair, path: &str) -> bool {
    svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))[path].1 == "100755"
}

pub(super) fn git_mode(pair: &QualifiedPair, path: &str) -> String {
    git_output(&pair.bare, &["ls-tree", "refs/heads/main", "--", path])
        .split(' ')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_executable_bit_crosses_from_svn_to_git() {
    let pair = pair("mode-svn-to-git").await;
    // Added executable, with content.
    put(&pair, "bin/run.sh", b"#!/bin/sh\necho one\n");
    put(&pair, "plain.txt", b"plain\n");
    svn(&pair, &["add", "--quiet", "bin", "plain.txt"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "bin/run.sh"],
    );
    commit(&pair, "add an executable file");
    sync_to_git(&pair, 1, "executable add").await;
    assert_eq!(git_mode(&pair, "bin/run.sh"), "100755");
    assert_quiet(&pair, "executable add").await;

    // Only the bit changes: set on one file, cleared on another. This is a Git
    // commit, not a revision with nothing for Git.
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "plain.txt"],
    );
    svn(
        &pair,
        &["propdel", "--quiet", "svn:executable", "bin/run.sh"],
    );
    commit(&pair, "swap the executable bit");
    sync_to_git(&pair, 1, "mode-only revision").await;
    assert_eq!(git_mode(&pair, "bin/run.sh"), "100644");
    assert_eq!(git_mode(&pair, "plain.txt"), "100755");
    assert_quiet(&pair, "mode-only revision").await;

    // An edit keeps the bit; an edit together with clearing it drops it.
    put(&pair, "plain.txt", b"plain, edited\n");
    commit(&pair, "edit an executable file");
    sync_to_git(&pair, 1, "edit of an executable file").await;
    assert_eq!(git_mode(&pair, "plain.txt"), "100755");
    put(&pair, "plain.txt", b"plain, edited again\n");
    svn(
        &pair,
        &["propdel", "--quiet", "svn:executable", "plain.txt"],
    );
    commit(&pair, "edit and clear the bit");
    sync_to_git(&pair, 1, "edit with the bit cleared").await;
    assert_eq!(git_mode(&pair, "plain.txt"), "100644");
    assert_quiet(&pair, "edit with the bit cleared").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_executable_bit_crosses_from_git_to_svn() {
    let pair = pair("mode-git-to-svn").await;
    // Added executable, with content.
    pair.developer_commit("tool.sh", "#!/bin/sh\necho one\n", "add a script");
    git_cli(&pair.developer, &["update-index", "--chmod=+x", "tool.sh"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "make it executable"],
    );
    // A new file that is executable from its first commit, next to one that is not.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(pair.developer.join("bin")).unwrap();
        let script = pair.developer.join("bin/new.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(pair.developer.join("notes.txt"), "notes\n").unwrap();
        git_cli(&pair.developer, &["add", "bin/new.sh", "notes.txt"]);
        git_cli(
            &pair.developer,
            &["commit", "--quiet", "-m", "add more files"],
        );
        assert!(
            git_output(&pair.developer, &["ls-tree", "HEAD", "bin/new.sh"]).starts_with("100755 ")
        );
    }
    developer_push(&pair);
    sync_to_svn(&pair, 3, "Git executable add and mode-only commit").await;
    assert!(svn_has_executable(&pair, "tool.sh"));
    assert!(svn_has_executable(&pair, "bin/new.sh"));
    assert!(!svn_has_executable(&pair, "notes.txt"));
    assert_quiet(&pair, "Git executable add").await;

    // Clear the bit alone, then edit an executable file.
    git_cli(&pair.developer, &["update-index", "--chmod=-x", "tool.sh"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "clear the bit"],
    );
    std::fs::write(
        pair.developer.join("bin/new.sh"),
        "#!/bin/sh\necho edited\n",
    )
    .unwrap();
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-am", "edit an executable file"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 2, "Git clears the bit and edits").await;
    assert!(!svn_has_executable(&pair, "tool.sh"));
    assert!(svn_has_executable(&pair, "bin/new.sh"));
    assert_quiet(&pair, "Git clears the bit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_executable_file_is_edited_on_each_side_in_turn() {
    let pair = pair("mode-both-ways").await;
    put(&pair, "run.sh", b"#!/bin/sh\necho svn 1\n");
    svn(&pair, &["add", "--quiet", "run.sh"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "run.sh"],
    );
    commit(&pair, "SVN adds an executable file");
    sync_to_git(&pair, 1, "SVN add").await;

    developer_pull(&pair);
    std::fs::write(pair.developer.join("run.sh"), "#!/bin/sh\necho git 1\n").unwrap();
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-am", "Git edits it"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git edit of an executable file").await;
    assert!(svn_has_executable(&pair, "run.sh"));
    assert_quiet(&pair, "Git edit").await;

    svn(&pair, &["update", "--quiet"]);
    put(&pair, "run.sh", b"#!/bin/sh\necho svn 2\n");
    commit(&pair, "SVN edits it");
    sync_to_git(&pair, 1, "SVN edit of an executable file").await;
    assert_eq!(git_mode(&pair, "run.sh"), "100755");

    developer_pull(&pair);
    git_cli(&pair.developer, &["update-index", "--chmod=-x", "run.sh"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "Git clears the bit"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git clears the bit").await;
    assert!(!svn_has_executable(&pair, "run.sh"));

    svn(&pair, &["update", "--quiet"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "run.sh"],
    );
    commit(&pair, "SVN sets the bit again");
    sync_to_git(&pair, 1, "SVN sets the bit").await;
    assert_eq!(git_mode(&pair, "run.sh"), "100755");
    assert_quiet(&pair, "last change").await;
}

/// A file SVN marks executable while Git holds it without the bit, as pairs synced
/// before the bit was carried have. A Git edit that does not touch the mode must not
/// take the property away in SVN.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_edit_without_a_mode_change_leaves_svns_executable_bit() {
    let pair = pair("mode-preexisting").await;
    put(&pair, "legacy.sh", b"#!/bin/sh\necho one\n");
    commit(&pair, "add a script");
    sync_to_git(&pair, 1, "script add").await;
    // Make the sides differ in the bit only, behind the engine's back: SVN gets
    // the property in a revision the engine is told it has already handled.
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "legacy.sh"],
    );
    let revision = commit(&pair, "set the bit");
    pair.engine
        .db()
        .advance_svn_watermark(&pair.repo_id, revision)
        .unwrap();
    pair.engine
        .db()
        .set_state(
            &format!("last_svn_rev_{}", pair.repo_id),
            &revision.to_string(),
        )
        .unwrap();
    assert!(svn_has_executable(&pair, "legacy.sh"));
    assert_eq!(git_mode(&pair, "legacy.sh"), "100644");

    developer_pull(&pair);
    std::fs::write(pair.developer.join("legacy.sh"), "#!/bin/sh\necho two\n").unwrap();
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-am", "edit, mode untouched"],
    );
    developer_push(&pair);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    assert!(
        svn_has_executable(&pair, "legacy.sh"),
        "an edit that left the mode alone removed svn:executable"
    );
    let head = svn_youngest(&pair.svn_repo_root);
    assert_eq!(
        svn_content_at(&pair, head)["legacy.sh"],
        b"#!/bin/sh\necho two\n"
    );
}

pub(super) fn mark_svn_revision_handled(pair: &QualifiedPair, revision: i64) {
    pair.engine
        .db()
        .advance_svn_watermark(&pair.repo_id, revision)
        .unwrap();
    pair.engine
        .db()
        .set_state(
            &format!("last_svn_rev_{}", pair.repo_id),
            &revision.to_string(),
        )
        .unwrap();
}

/// The mirror case: Git holds a file as executable and SVN does not mark it. An SVN
/// edit of its content is not a mode change and leaves Git's bit alone; an SVN
/// property change then decides it.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_edit_without_a_property_change_leaves_gits_executable_bit() {
    let pair = pair("mode-preexisting-git").await;
    put(&pair, "legacy.sh", b"#!/bin/sh\necho one\n");
    svn(&pair, &["add", "--quiet", "legacy.sh"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "legacy.sh"],
    );
    commit(&pair, "add an executable script");
    sync_to_git(&pair, 1, "script add").await;
    // SVN drops the property in a revision the engine is told it has handled.
    svn(
        &pair,
        &["propdel", "--quiet", "svn:executable", "legacy.sh"],
    );
    let revision = commit(&pair, "clear the bit");
    mark_svn_revision_handled(&pair, revision);

    put(&pair, "legacy.sh", b"#!/bin/sh\necho two\n");
    commit(&pair, "edit content only");
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(git_mode(&pair, "legacy.sh"), "100755");
    assert_eq!(
        tracked_tree_at(&pair.bare, "refs/heads/main")["legacy.sh"],
        b"#!/bin/sh\necho two\n"
    );

    // A property change is SVN deciding the mode.
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:mime-type",
            "text/x-sh",
            "legacy.sh",
        ],
    );
    commit(&pair, "a property change");
    sync_to_git(&pair, 1, "property change decides the mode").await;
    assert_eq!(git_mode(&pair, "legacy.sh"), "100644");
}

/// A file Git edits that SVN does not have is added to SVN, with Git's bit.
#[tokio::test(flavor = "multi_thread")]
async fn an_executable_file_missing_in_svn_is_added_with_its_bit() {
    let pair = pair("mode-missing-in-svn").await;
    {
        use std::os::unix::fs::PermissionsExt;
        let script = pair.developer.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho one\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        git_cli(&pair.developer, &["add", "run.sh"]);
        git_cli(
            &pair.developer,
            &["commit", "--quiet", "-m", "add an executable script"],
        );
    }
    developer_push(&pair);
    sync_to_svn(&pair, 1, "script add").await;
    // SVN loses the file in a revision the engine is told it has handled.
    svn(&pair, &["update", "--quiet"]);
    svn(&pair, &["rm", "--quiet", "run.sh"]);
    let revision = commit(&pair, "remove the script");
    mark_svn_revision_handled(&pair, revision);

    std::fs::write(pair.developer.join("run.sh"), "#!/bin/sh\necho two\n").unwrap();
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-am", "edit, mode untouched"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "edit of a file SVN does not have").await;
    assert!(svn_has_executable(&pair, "run.sh"));
}

// ---------------------------------------------------------------------------
// Links, and paths that change between a file, a link and a folder.
// ---------------------------------------------------------------------------

/// A file outside both repositories. No link may ever cause it to be read or written.
struct Sentinel {
    path: PathBuf,
}

const SENTINEL_BYTES: &[u8] = b"OUTSIDE-SENTINEL-7f3a must never be copied\n";

impl Sentinel {
    fn new(pair: &QualifiedPair) -> Self {
        let path = pair.tmp.path().join("outside-sentinel.txt");
        std::fs::write(&path, SENTINEL_BYTES).unwrap();
        Self { path }
    }

    fn target(&self) -> &str {
        self.path.to_str().unwrap()
    }

    /// The file is as it was, and its content is on neither side.
    fn assert_untouched(&self, pair: &QualifiedPair, step: &str) {
        assert_eq!(
            std::fs::read(&self.path).unwrap(),
            SENTINEL_BYTES,
            "{step}: the file outside the repositories changed"
        );
        let holds = |bytes: &Vec<u8>| {
            bytes
                .windows(SENTINEL_BYTES.len())
                .any(|window| window == SENTINEL_BYTES)
        };
        let head = svn_youngest(&pair.svn_repo_root);
        assert!(
            !svn_content_at(pair, head).values().any(holds),
            "{step}: SVN holds the content behind a link"
        );
        assert!(
            !tracked_tree_at(&pair.bare, "refs/heads/main")
                .values()
                .any(holds),
            "{step}: Git holds the content behind a link"
        );
    }
}

/// Put a link at `path` under `root`, replacing a file or link that is there.
fn link_at(root: &Path, path: &str, target: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    if std::fs::symlink_metadata(&full).is_ok() {
        std::fs::remove_file(&full).unwrap();
    }
    std::os::unix::fs::symlink(target, &full).unwrap();
}

fn svn_mode(pair: &QualifiedPair, path: &str) -> &'static str {
    svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))[path].1
}

fn svn_link_target(pair: &QualifiedPair, path: &str) -> String {
    let (bytes, mode) = svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))
        .remove(path)
        .unwrap_or_else(|| panic!("{path} is not in SVN"));
    assert_eq!(mode, "120000", "{path} is not a link in SVN");
    String::from_utf8(bytes).unwrap()
}

fn git_link_target(pair: &QualifiedPair, path: &str) -> String {
    assert_eq!(
        git_mode(pair, path),
        "120000",
        "{path} is not a link in Git"
    );
    String::from_utf8(tracked_tree_at(&pair.bare, "refs/heads/main")[path].clone()).unwrap()
}

/// Stage everything in the developer clone and commit it.
pub(super) fn developer_commit_all(pair: &QualifiedPair, message: &str) {
    git_cli(&pair.developer, &["add", "--all"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", message]);
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_links_become_git_links() {
    let pair = pair("link-svn-to-git").await;
    let sentinel = Sentinel::new(&pair);
    put(&pair, "docs/v1.txt", b"version one\n");
    put(&pair, "docs/v2.txt", b"version two\n");
    put(&pair, "plain.txt", b"a file that becomes a link\n");
    link_at(&pair.wc, "docs/latest", "v1.txt");
    link_at(&pair.wc, "current", "docs");
    link_at(&pair.wc, "ghost", "no such file");
    link_at(&pair.wc, "absolute", sentinel.target());
    link_at(&pair.wc, "docs/upward", "../../../outside-sentinel.txt");
    link_at(&pair.wc, "becomes-file", "docs/v1.txt");
    commit(&pair, "add links");
    sync_to_git(&pair, 1, "SVN adds links").await;
    assert_eq!(git_link_target(&pair, "docs/latest"), "v1.txt");
    assert_eq!(git_link_target(&pair, "current"), "docs");
    assert_eq!(git_link_target(&pair, "ghost"), "no such file");
    assert_eq!(git_link_target(&pair, "absolute"), sentinel.target());
    assert_eq!(
        git_link_target(&pair, "docs/upward"),
        "../../../outside-sentinel.txt"
    );
    sentinel.assert_untouched(&pair, "SVN adds links");
    assert_quiet(&pair, "SVN adds links").await;

    // Retarget one link, delete another.
    link_at(&pair.wc, "docs/latest", "v2.txt");
    svn(&pair, &["rm", "--quiet", "ghost"]);
    commit(&pair, "retarget and delete");
    sync_to_git(&pair, 1, "SVN retargets and deletes a link").await;
    assert_eq!(git_link_target(&pair, "docs/latest"), "v2.txt");
    assert_quiet(&pair, "SVN retargets a link").await;

    // A file becomes a link and a link becomes a file, in one revision.
    svn(&pair, &["rm", "--quiet", "plain.txt", "becomes-file"]);
    link_at(&pair.wc, "plain.txt", "docs/v2.txt");
    put(&pair, "becomes-file", b"no longer a link\n");
    commit(&pair, "swap file and link");
    sync_to_git(&pair, 1, "SVN swaps a file and a link").await;
    assert_eq!(git_link_target(&pair, "plain.txt"), "docs/v2.txt");
    assert_eq!(git_mode(&pair, "becomes-file"), "100644");
    sentinel.assert_untouched(&pair, "SVN swaps a file and a link");
    assert_quiet(&pair, "SVN swaps a file and a link").await;

    // A developer's clone of the result holds the same links.
    developer_pull(&pair);
    assert_eq!(
        std::fs::read_link(pair.developer.join("docs/latest")).unwrap(),
        Path::new("v2.txt")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_swaps_between_file_folder_and_link_arrive_as_one_commit_each() {
    let pair = pair("swap-svn-to-git").await;
    put(&pair, "to-folder", b"a file that becomes a folder\n");
    put(&pair, "to-file/leaf.txt", b"a folder that becomes a file\n");
    put(&pair, "to-file/deep/more.txt", b"more\n");
    put(
        &pair,
        "to-link/inside.txt",
        b"a folder that becomes a link\n",
    );
    link_at(&pair.wc, "link-to-folder", "to-folder");
    commit(&pair, "seed");
    sync_to_git(&pair, 1, "seed").await;

    svn(
        &pair,
        &[
            "rm",
            "--quiet",
            "to-folder",
            "to-file",
            "to-link",
            "link-to-folder",
        ],
    );
    put(&pair, "to-folder/inside.txt", b"inside\n");
    put(&pair, "to-file", b"now a file\n");
    link_at(&pair.wc, "to-link", "to-file");
    put(&pair, "link-to-folder/child.txt", b"child\n");
    commit(&pair, "swap everything in one revision");
    sync_to_git(&pair, 1, "SVN swaps types in one revision").await;
    assert_eq!(git_mode(&pair, "to-file"), "100644");
    assert_eq!(git_link_target(&pair, "to-link"), "to-file");
    assert_eq!(git_mode(&pair, "to-folder/inside.txt"), "100644");
    assert_eq!(git_mode(&pair, "link-to-folder/child.txt"), "100644");
    assert_quiet(&pair, "SVN swaps types in one revision").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn git_links_become_svn_links() {
    let pair = pair("link-git-to-svn").await;
    let sentinel = Sentinel::new(&pair);
    let dev = pair.developer.clone();
    std::fs::create_dir_all(dev.join("docs")).unwrap();
    std::fs::write(dev.join("docs/v1.txt"), "version one\n").unwrap();
    std::fs::write(dev.join("docs/v2.txt"), "version two\n").unwrap();
    std::fs::write(dev.join("plain.txt"), "a file that becomes a link\n").unwrap();
    link_at(&dev, "docs/latest", "v1.txt");
    link_at(&dev, "current", "docs");
    link_at(&dev, "ghost", "no such file");
    link_at(&dev, "absolute", sentinel.target());
    link_at(&dev, "docs/upward", "../../../outside-sentinel.txt");
    link_at(&dev, "becomes-file", "docs/v1.txt");
    developer_commit_all(&pair, "add links");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git adds links").await;
    assert_eq!(svn_link_target(&pair, "docs/latest"), "v1.txt");
    assert_eq!(svn_link_target(&pair, "current"), "docs");
    assert_eq!(svn_link_target(&pair, "ghost"), "no such file");
    assert_eq!(svn_link_target(&pair, "absolute"), sentinel.target());
    assert_eq!(
        svn_link_target(&pair, "docs/upward"),
        "../../../outside-sentinel.txt"
    );
    sentinel.assert_untouched(&pair, "Git adds links");
    assert_quiet(&pair, "Git adds links").await;

    // Retarget one link, delete another.
    link_at(&dev, "docs/latest", "v2.txt");
    std::fs::remove_file(dev.join("ghost")).unwrap();
    developer_commit_all(&pair, "retarget and delete");
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    sync_to_svn(&pair, 1, "Git retargets and deletes a link").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    assert_eq!(svn_link_target(&pair, "docs/latest"), "v2.txt");
    assert_quiet(&pair, "Git retargets a link").await;

    // A file becomes a link and a link becomes a file, in one commit and one revision.
    link_at(&dev, "plain.txt", "docs/v2.txt");
    std::fs::remove_file(dev.join("becomes-file")).unwrap();
    std::fs::write(dev.join("becomes-file"), "no longer a link\n").unwrap();
    developer_commit_all(&pair, "swap file and link");
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    sync_to_svn(&pair, 1, "Git swaps a file and a link").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    assert_eq!(svn_link_target(&pair, "plain.txt"), "docs/v2.txt");
    assert_eq!(svn_mode(&pair, "becomes-file"), "100644");
    sentinel.assert_untouched(&pair, "Git swaps a file and a link");
    assert_quiet(&pair, "Git swaps a file and a link").await;

    // An SVN user's working copy of the result holds the same links.
    svn(&pair, &["update", "--quiet"]);
    assert_eq!(
        std::fs::read_link(pair.wc.join("docs/latest")).unwrap(),
        Path::new("v2.txt")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn git_swaps_between_file_folder_and_link_land_as_one_revision_each() {
    let pair = pair("swap-git-to-svn").await;
    let dev = pair.developer.clone();
    std::fs::create_dir_all(dev.join("to-file/deep")).unwrap();
    std::fs::create_dir_all(dev.join("to-link")).unwrap();
    std::fs::write(dev.join("to-folder"), "a file that becomes a folder\n").unwrap();
    std::fs::write(
        dev.join("to-file/leaf.txt"),
        "a folder that becomes a file\n",
    )
    .unwrap();
    std::fs::write(dev.join("to-file/deep/more.txt"), "more\n").unwrap();
    std::fs::write(
        dev.join("to-link/inside.txt"),
        "a folder that becomes a link\n",
    )
    .unwrap();
    link_at(&dev, "link-to-folder", "to-folder");
    developer_commit_all(&pair, "seed");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;

    std::fs::remove_file(dev.join("to-folder")).unwrap();
    std::fs::remove_dir_all(dev.join("to-file")).unwrap();
    std::fs::remove_dir_all(dev.join("to-link")).unwrap();
    std::fs::remove_file(dev.join("link-to-folder")).unwrap();
    std::fs::create_dir_all(dev.join("to-folder")).unwrap();
    std::fs::create_dir_all(dev.join("link-to-folder")).unwrap();
    std::fs::write(dev.join("to-folder/inside.txt"), "inside\n").unwrap();
    std::fs::write(dev.join("to-file"), "now a file\n").unwrap();
    link_at(&dev, "to-link", "to-file");
    std::fs::write(dev.join("link-to-folder/child.txt"), "child\n").unwrap();
    developer_commit_all(&pair, "swap everything in one commit");
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    sync_to_svn(&pair, 1, "Git swaps types in one commit").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    assert_eq!(svn_mode(&pair, "to-file"), "100644");
    assert_eq!(svn_link_target(&pair, "to-link"), "to-file");
    assert_eq!(svn_mode(&pair, "to-folder/inside.txt"), "100644");
    assert_eq!(svn_mode(&pair, "link-to-folder/child.txt"), "100644");
    assert_quiet(&pair, "Git swaps types in one commit").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_an_executable_file_and_a_plain_file_cross_together() {
    use std::os::unix::fs::PermissionsExt;
    let pair = pair("link-mixed").await;
    let dev = pair.developer.clone();
    std::fs::write(dev.join("run.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(dev.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dev.join("notes.txt"), "notes\n").unwrap();
    link_at(&dev, "run", "run.sh");
    developer_commit_all(&pair, "a link, a script and a file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git mixed commit").await;
    assert_eq!(svn_mode(&pair, "run.sh"), "100755");
    assert_eq!(svn_mode(&pair, "notes.txt"), "100644");
    assert_eq!(svn_link_target(&pair, "run"), "run.sh");
    assert_quiet(&pair, "Git mixed commit").await;

    svn(&pair, &["update", "--quiet"]);
    put(&pair, "tool.sh", b"#!/bin/sh\necho tool\n");
    put(&pair, "more.txt", b"more\n");
    link_at(&pair.wc, "tool", "tool.sh");
    svn(&pair, &["add", "--quiet", "tool.sh", "more.txt", "tool"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "tool.sh"],
    );
    commit(&pair, "a link, a script and a file from SVN");
    sync_to_git(&pair, 1, "SVN mixed revision").await;
    assert_eq!(git_mode(&pair, "tool.sh"), "100755");
    assert_eq!(git_mode(&pair, "more.txt"), "100644");
    assert_eq!(git_link_target(&pair, "tool"), "tool.sh");
    assert_quiet(&pair, "SVN mixed revision").await;

    // Each side then edits what the other added, links included.
    developer_pull(&pair);
    link_at(&dev, "tool", "run.sh");
    developer_commit_all(&pair, "Git retargets SVN's link");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git retargets SVN's link").await;
    assert_eq!(svn_link_target(&pair, "tool"), "run.sh");
    svn(&pair, &["update", "--quiet"]);
    link_at(&pair.wc, "run", "tool.sh");
    commit(&pair, "SVN retargets Git's link");
    sync_to_git(&pair, 1, "SVN retargets Git's link").await;
    assert_eq!(git_link_target(&pair, "run"), "tool.sh");
    assert_quiet(&pair, "links retargeted on each side").await;
}

/// SVN content Git does not have is never deleted to make room for a Git file.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_file_does_not_replace_an_svn_folder_with_other_content() {
    let pair = pair("swap-folder-other-content").await;
    pair.developer_commit("tree/leaf.txt", "leaf\n", "add a folder");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "folder add").await;
    // SVN gains a file in that folder in a revision the engine is told it has handled.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "tree/only-in-svn.txt", b"SVN only\n");
    let revision = commit(&pair, "a file Git never receives");
    mark_svn_revision_handled(&pair, revision);

    git_cli(&pair.developer, &["rm", "--quiet", "-r", "tree"]);
    std::fs::write(pair.developer.join("tree"), "now a file\n").unwrap();
    developer_commit_all(&pair, "folder to file");
    let sha = get_head_sha(&pair.developer);
    developer_push(&pair);
    let error = pair
        .engine
        .run_sync_cycle()
        .await
        .expect_err("the folder still holds SVN content");
    let text = error.to_string();
    assert!(
        text.contains("tree/only-in-svn.txt") && text.contains(&sha),
        "the hold names the path and the commit: {text}"
    );
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        revision,
        "SVN is untouched"
    );
    let tree = svn_content_at(&pair, revision);
    assert_eq!(tree["tree/only-in-svn.txt"], b"SVN only\n");
    assert_eq!(tree["tree/leaf.txt"], b"leaf\n");
}

/// A link target SVN cannot store stops the pair with the path and the commit named.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_link_with_a_line_break_in_its_target_is_held() {
    let pair = pair("link-bad-target").await;
    link_at(&pair.developer, "odd", "two\nlines");
    developer_commit_all(&pair, "a link SVN cannot store");
    let sha = get_head_sha(&pair.developer);
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    let error = pair
        .engine
        .run_sync_cycle()
        .await
        .expect_err("SVN cannot store this target");
    let text = error.to_string();
    assert!(
        text.contains("'odd'") && text.contains(&sha),
        "the hold names the path and the commit: {text}"
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), before);
}

/// A Git link that SVN already holds as the same link is recorded as handled with no
/// SVN revision, and a link that differs only in its target is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_link_svn_already_holds_needs_no_revision() {
    let pair = pair("link-already-there").await;
    put(&pair, "data.txt", b"data\n");
    link_at(&pair.wc, "same", "data.txt");
    link_at(&pair.wc, "as-text", "data.txt");
    svn(&pair, &["add", "--quiet", "data.txt", "same"]);
    // The text SVN stores for a link, as a regular file: not a link.
    std::fs::remove_file(pair.wc.join("as-text")).unwrap();
    put(&pair, "as-text", b"link data.txt");
    let revision = commit(&pair, "SVN adds what Git is about to add");
    mark_svn_revision_handled(&pair, revision);

    std::fs::write(pair.developer.join("data.txt"), "data\n").unwrap();
    link_at(&pair.developer, "same", "data.txt");
    developer_commit_all(&pair, "the same file and link");
    developer_push(&pair);
    pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        revision,
        "nothing to write"
    );
    assert_quiet(&pair, "a link SVN already holds").await;

    // Git's link where SVN holds the link text as a file is a real change.
    link_at(&pair.developer, "as-text", "data.txt");
    developer_commit_all(&pair, "a link where SVN has a file");
    developer_push(&pair);
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    assert_eq!(svn_link_target(&pair, "as-text"), "data.txt");
    assert_eq!(svn_link_target(&pair, "same"), "data.txt");
}

/// A change of type on one side and an edit on the other is a conflict on that path,
/// whichever side changes the type. Nothing is written to either side.
#[tokio::test(flavor = "multi_thread")]
async fn a_type_change_against_an_edit_is_a_conflict() {
    for git_changes_type in [true, false] {
        let pair = pair("link-conflict").await;
        put(&pair, "shared.txt", b"one\n");
        put(&pair, "other.txt", b"other\n");
        commit(&pair, "seed");
        sync_to_git(&pair, 1, "seed").await;
        developer_pull(&pair);

        if git_changes_type {
            put(&pair, "shared.txt", b"one\nedited in SVN\n");
            link_at(&pair.developer, "shared.txt", "other.txt");
        } else {
            svn(&pair, &["rm", "--quiet", "shared.txt"]);
            link_at(&pair.wc, "shared.txt", "other.txt");
            std::fs::write(pair.developer.join("shared.txt"), "one\nedited in Git\n").unwrap();
        }
        let revision = commit(&pair, "SVN changes the file");
        developer_commit_all(&pair, "Git changes the file");
        developer_push(&pair);
        let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
        let error = pair
            .engine
            .run_sync_cycle()
            .await
            .expect_err("both sides changed the path");
        assert!(error.to_string().contains("shared.txt"), "{error}");
        let conflicts = pair.engine.db().list_conflicts(None, 10).unwrap();
        assert_eq!(
            conflicts.len(),
            1,
            "Git changes the type: {git_changes_type}"
        );
        assert_eq!(conflicts[0].file_path, "shared.txt");
        assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            tip
        );
    }
}

/// An executable Git file that SVN already holds with `svn:executable` needs no
/// revision either, whatever other properties SVN has on it.
#[tokio::test(flavor = "multi_thread")]
async fn an_executable_git_file_svn_already_holds_needs_no_revision() {
    use std::os::unix::fs::PermissionsExt;
    let pair = pair("mode-already-there").await;
    put(&pair, "run.sh", b"#!/bin/sh\n");
    put(&pair, "notes.txt", b"notes\n");
    svn(&pair, &["add", "--quiet", "run.sh", "notes.txt"]);
    svn(
        &pair,
        &["propset", "--quiet", "svn:executable", "*", "run.sh"],
    );
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:mime-type",
            "text/plain",
            "notes.txt",
        ],
    );
    let revision = commit(&pair, "SVN adds what Git is about to add");
    mark_svn_revision_handled(&pair, revision);

    let script = pair.developer.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(pair.developer.join("notes.txt"), "notes\n").unwrap();
    developer_commit_all(&pair, "the same files");
    developer_push(&pair);
    pair.engine.run_sync_cycle().await.unwrap();
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        revision,
        "nothing to write"
    );
    assert_sides_equal(&pair, "files SVN already holds");
    assert_quiet(&pair, "files SVN already holds").await;
}

/// A revision Git would not hold exactly is refused, and the checkout is put back as it
/// was even when the revision swaps a folder with a file or a link.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_revision_that_swaps_a_folder_leaves_the_checkout_as_it_was() {
    for swap in [
        "folder to file",
        "folder to link",
        "file to folder",
        "link to folder",
    ] {
        let pair = pair(&format!("refused-{}", swap.replace(' ', "-"))).await;
        put(&pair, ".gitattributes", b"*.txt text eol=lf\n");
        put(&pair, "folder/leaf.bin", b"leaf\n");
        put(&pair, "folder/deep/more.bin", b"more\n");
        put(&pair, "file", b"a file\n");
        link_at(&pair.wc, "link", "file");
        commit(&pair, "seed");
        sync_to_git(&pair, 1, "seed").await;

        match swap {
            "folder to file" => {
                svn(&pair, &["rm", "--quiet", "folder"]);
                put(&pair, "folder", b"now a file\n");
            }
            "folder to link" => {
                svn(&pair, &["rm", "--quiet", "folder"]);
                link_at(&pair.wc, "folder", "file");
            }
            "file to folder" => {
                svn(&pair, &["rm", "--quiet", "file"]);
                put(&pair, "file/inside.bin", b"inside\n");
            }
            _ => {
                svn(&pair, &["rm", "--quiet", "link"]);
                put(&pair, "link/inside.bin", b"inside\n");
            }
        }
        // Git's line-ending rule stores other bytes than SVN holds for this file.
        put(&pair, "windows.txt", b"one\r\ntwo\r\n");
        let revision = commit(&pair, swap);
        let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
        let head = get_head_sha(&pair.bridge);
        for attempt in ["first", "second"] {
            let error = pair.engine.run_sync_cycle().await.unwrap_err();
            assert!(
                matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
                    if detail.contains(&format!("r{revision}")) && detail.contains("windows.txt")),
                "{swap}, {attempt} cycle: unexpected error: {error:?}"
            );
            assert_eq!(
                git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
                tip,
                "{swap}, {attempt} cycle: nothing is pushed"
            );
            assert_eq!(get_head_sha(&pair.bridge), head, "{swap}, {attempt} cycle");
            assert_eq!(
                git_output(&pair.bridge, &["status", "--porcelain"]),
                "",
                "{swap}, {attempt} cycle: the checkout is as it was"
            );
        }
        assert_eq!(
            std::fs::read(pair.bridge.join("folder/deep/more.bin")).unwrap(),
            b"more\n",
            "{swap}"
        );
        assert_eq!(
            std::fs::read_link(pair.bridge.join("link")).unwrap(),
            Path::new("file"),
            "{swap}"
        );
        assert!(
            std::fs::symlink_metadata(pair.bridge.join("file"))
                .unwrap()
                .is_file(),
            "{swap}"
        );
    }
}

/// Link targets SVN cannot store are held by name before anything is written.
#[tokio::test(flavor = "multi_thread")]
async fn git_links_with_targets_svn_cannot_store_are_held() {
    use std::os::unix::ffi::OsStrExt;
    let long = "x".repeat(3000);
    let targets: [&[u8]; 2] = [b"caf\xe9", long.as_bytes()];
    for target in targets {
        let pair = pair("link-unstorable-target").await;
        std::os::unix::fs::symlink(
            std::ffi::OsStr::from_bytes(target),
            pair.developer.join("odd"),
        )
        .unwrap();
        developer_commit_all(&pair, "a link SVN cannot store");
        let sha = get_head_sha(&pair.developer);
        developer_push(&pair);
        let before = svn_youngest(&pair.svn_repo_root);
        let error = pair
            .engine
            .run_sync_cycle()
            .await
            .expect_err("SVN cannot store this target");
        let text = error.to_string();
        assert!(
            text.contains("'odd'") && text.contains(&sha) && text.contains("cannot store"),
            "the hold names the path and the commit: {text}"
        );
        assert_eq!(svn_youngest(&pair.svn_repo_root), before);
    }
}

/// Git deletes a file where SVN holds a folder Git never received: held, SVN untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_delete_where_svn_holds_a_folder_is_held() {
    let pair = pair("delete-over-folder").await;
    pair.developer_commit("a", "a file\n", "add a file");
    pair.developer_commit("other.txt", "one\n", "add another");
    developer_push(&pair);
    sync_to_svn(&pair, 2, "seed").await;
    svn(&pair, &["update", "--quiet"]);
    svn(&pair, &["rm", "--quiet", "a"]);
    put(&pair, "a/svn-only.txt", b"SVN only\n");
    let revision = commit(&pair, "a folder Git never receives");
    mark_svn_revision_handled(&pair, revision);

    git_cli(&pair.developer, &["rm", "--quiet", "a"]);
    std::fs::write(pair.developer.join("other.txt"), "two\n").unwrap();
    developer_commit_all(&pair, "delete the file and edit another");
    let sha = get_head_sha(&pair.developer);
    developer_push(&pair);
    let error = pair
        .engine
        .run_sync_cycle()
        .await
        .expect_err("SVN holds a folder where Git deletes a file");
    let text = error.to_string();
    assert!(
        text.contains("'a'") && text.contains(&sha) && text.contains("folder"),
        "the hold names the path and the commit: {text}"
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
    assert_eq!(svn_content_at(&pair, revision)["other.txt"], b"one\n");
}

/// A Git commit that touches a submodule is held under its own reason, naming the path,
/// the commit and the commit the submodule points at. Skipping it releases the pair.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_submodule_is_held_by_name_and_released_by_a_skip() {
    use reposync_core::skip_commit::{execute_exact_skip, SkipCommitRequest};
    let pair = pair("submodule").await;
    pair.developer_commit("plain.txt", "one\n", "a plain file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let cursor = get_head_sha(&pair.developer);

    let pointed_at = "1".repeat(40);
    git_cli(
        &pair.developer,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{pointed_at},vendor/module"),
        ],
    );
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "add a submodule"],
    );
    let held = get_head_sha(&pair.developer);
    std::fs::write(pair.developer.join("plain.txt"), "two\n").unwrap();
    git_cli(&pair.developer, &["add", "plain.txt"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "edit after"]);
    let tip = get_head_sha(&pair.developer);
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);

    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "git_submodule"
                    && detail.contains("'vendor/module'")
                    && detail.contains(&held)
                    && detail.contains(&pointed_at)),
            "{attempt} cycle: unexpected error: {error:?}"
        );
        assert_eq!(svn_youngest(&pair.svn_repo_root), before, "{attempt} cycle");
    }

    execute_exact_skip(
        pair.engine.db(),
        &pair.repo_id,
        &pair.bridge,
        &tip,
        None,
        &SkipCommitRequest {
            pinned_cursor: cursor,
            selected_commits: vec![held.clone()],
            expected_remote_tip: tip.clone(),
            expected_bridge_tip: None,
            reason: "submodule does not cross".into(),
        },
    )
    .unwrap_or_else(|refusal| panic!("skip refused: {}", refusal.message()));
    // The sides now differ by the submodule alone, so equality is read by hand.
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the commit after the skipped one syncs");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    pair.engine.run_sync_cycle().await.expect("quiet cycle");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let tree = svn_content_at(&pair, svn_youngest(&pair.svn_repo_root));
    assert_eq!(tree["plain.txt"], b"two\n");
    assert!(
        !tree.keys().any(|path| path.starts_with("vendor")),
        "SVN does not hold the submodule: {:?}",
        tree.keys()
    );

    // Removing the submodule needs nothing from SVN, which never held it.
    git_cli(
        &pair.developer,
        &["rm", "--quiet", "--cached", "vendor/module"],
    );
    std::fs::write(pair.developer.join("plain.txt"), "three\n").unwrap();
    git_cli(&pair.developer, &["add", "plain.txt"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "remove the submodule"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "submodule removed").await;
    assert_quiet(&pair, "submodule removed").await;
}

/// The skipped commit is the newest one. SVN work after the skip still crosses, a later
/// Git commit still crosses, and a restarted service agrees.
#[tokio::test(flavor = "multi_thread")]
async fn a_skip_of_the_newest_git_commit_keeps_the_pair_running() {
    use reposync_core::skip_commit::{execute_exact_skip, SkipCommitRequest};
    let mut pair = pair("skip-at-tip").await;
    pair.developer_commit("plain.txt", "one\n", "a plain file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let cursor = get_head_sha(&pair.developer);

    let pointed_at = "2".repeat(40);
    git_cli(
        &pair.developer,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{pointed_at},module"),
        ],
    );
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "add a submodule"],
    );
    let held = get_head_sha(&pair.developer);
    developer_push(&pair);
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::HistoryBlocked { reason, .. } if reason == "git_submodule"),
        "unexpected error: {error:?}"
    );
    execute_exact_skip(
        pair.engine.db(),
        &pair.repo_id,
        &pair.bridge,
        &held,
        None,
        &SkipCommitRequest {
            pinned_cursor: cursor,
            selected_commits: vec![held.clone()],
            expected_remote_tip: held.clone(),
            expected_bridge_tip: None,
            reason: "submodule does not cross".into(),
        },
    )
    .unwrap_or_else(|refusal| panic!("skip refused: {}", refusal.message()));
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet after skip");

    // SVN work after the skip reaches Git.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "from-svn.txt", b"from SVN\n");
    commit(&pair, "SVN work after the skip");
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the SVN revision crosses");
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the cycle after it is quiet");
    assert_eq!(
        git_output(&pair.bare, &["show", "refs/heads/main:from-svn.txt"]),
        "from SVN"
    );

    // A restarted service, then Git work after the skip reaches SVN.
    pair.engine = reopen_pair(&pair);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet after restart");
    developer_pull(&pair);
    std::fs::write(pair.developer.join("plain.txt"), "two\n").unwrap();
    git_cli(&pair.developer, &["add", "plain.txt"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "edit after"]);
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the Git commit crosses");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let tree = svn_content_at(&pair, before + 1);
    assert_eq!(tree["plain.txt"], b"two\n");
    assert_eq!(tree["from-svn.txt"], b"from SVN\n");
    assert!(!tree.contains_key("module"));
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet at the end");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
}

/// Skip the oldest pending commits exactly as the service lists them for a person.
fn skip_listed(pair: &QualifiedPair, held: &[&str]) {
    use reposync_core::skip_commit::{build_skip_context, execute_exact_skip, SkipCommitRequest};
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    let context = build_skip_context(pair.engine.db(), &pair.repo_id, &pair.bridge, Some(&tip))
        .unwrap_or_else(|refusal| panic!("no skip context: {}", refusal.message()));
    let listed: Vec<&str> = context
        .pending_commits
        .iter()
        .map(|commit| commit.sha.as_str())
        .collect();
    assert_eq!(
        &listed[..held.len().min(listed.len())],
        held,
        "the held commits are the first ones offered for a skip"
    );
    execute_exact_skip(
        pair.engine.db(),
        &pair.repo_id,
        &pair.bridge,
        &tip,
        None,
        &SkipCommitRequest {
            pinned_cursor: context.pinned_cursor,
            selected_commits: held.iter().map(|sha| sha.to_string()).collect(),
            expected_remote_tip: tip.clone(),
            expected_bridge_tip: None,
            reason: "submodule does not cross".into(),
        },
    )
    .unwrap_or_else(|refusal| panic!("skip refused: {}", refusal.message()));
}

/// Commit a submodule entry at `path` in the developer clone, push it, and return the commit.
fn push_submodule(pair: &QualifiedPair, path: &str, pointed_at: &str) -> String {
    git_cli(
        &pair.developer,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{pointed_at},{path}"),
        ],
    );
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "submodule pointer"],
    );
    developer_push(pair);
    get_head_sha(&pair.developer)
}

async fn assert_held_on_submodule(pair: &QualifiedPair, held: &str) {
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::HistoryBlocked { reason, detail }
            if reason == "git_submodule" && detail.contains(held)),
        "unexpected error: {error:?}"
    );
}

/// The pair's latest change came from SVN when the held commit arrives, and again
/// between two skips. Each skip is accepted and the pair keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn a_skip_is_accepted_after_svn_revisions_and_a_second_time() {
    let mut pair = pair("skip-after-svn").await;
    pair.developer_commit("plain.txt", "one\n", "a plain file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "from-svn.txt", b"first\n");
    commit(&pair, "SVN work before the held commit");
    sync_to_git(&pair, 1, "SVN before").await;

    developer_pull(&pair);
    let first = push_submodule(&pair, "module", &"3".repeat(40));
    assert_held_on_submodule(&pair, &first).await;
    skip_listed(&pair, &[&first]);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet after skip");

    svn(&pair, &["update", "--quiet"]);
    put(&pair, "from-svn.txt", b"second\n");
    commit(&pair, "SVN work between the skips");
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the SVN revision crosses");
    pair.engine = reopen_pair(&pair);

    developer_pull(&pair);
    let second = push_submodule(&pair, "module", &"4".repeat(40));
    assert_held_on_submodule(&pair, &second).await;
    skip_listed(&pair, &[&second]);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet after the second skip");

    std::fs::write(pair.developer.join("plain.txt"), "two\n").unwrap();
    git_cli(&pair.developer, &["add", "plain.txt"]);
    git_cli(&pair.developer, &["commit", "--quiet", "-m", "edit after"]);
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the Git commit crosses");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let tree = svn_content_at(&pair, before + 1);
    assert_eq!(tree["plain.txt"], b"two\n");
    assert_eq!(tree["from-svn.txt"], b"second\n");
    assert!(!tree.contains_key("module"));
    pair.engine = reopen_pair(&pair);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("quiet at the end");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
}

/// A skipped submodule later replaced by real files: the files reach SVN and the sides
/// are equal again.
#[tokio::test(flavor = "multi_thread")]
async fn a_skipped_submodule_replaced_by_a_folder_brings_the_files_to_svn() {
    let pair = pair("submodule-to-folder").await;
    pair.developer_commit("plain.txt", "one\n", "a plain file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "seed").await;
    let held = push_submodule(&pair, "vendor/mod", &"5".repeat(40));
    assert_held_on_submodule(&pair, &held).await;
    skip_listed(&pair, &[&held]);

    git_cli(
        &pair.developer,
        &["rm", "--quiet", "--cached", "vendor/mod"],
    );
    std::fs::create_dir_all(pair.developer.join("vendor/mod/src")).unwrap();
    std::fs::write(pair.developer.join("vendor/mod/readme.txt"), "vendored\n").unwrap();
    std::fs::write(pair.developer.join("vendor/mod/src/lib.txt"), "code\n").unwrap();
    developer_commit_all(&pair, "vendor the code in");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "submodule replaced by a folder").await;
    let tree = svn_content_at(&pair, svn_youngest(&pair.svn_repo_root));
    assert_eq!(tree["vendor/mod/readme.txt"], b"vendored\n");
    assert_eq!(tree["vendor/mod/src/lib.txt"], b"code\n");
    assert_quiet(&pair, "submodule replaced by a folder").await;
}

/// The Git remote's entry at `path`, as `ls-tree` prints it (mode, type, object).
fn remote_entry(pair: &QualifiedPair, path: &str) -> String {
    git_output(&pair.bare, &["ls-tree", "refs/heads/main", "--", path])
        .split('\t')
        .next()
        .unwrap()
        .to_string()
}

/// A pair in which SVN holds `seed`, Git holds the same, and a Git commit that
/// was held and skipped then put a submodule entry at `gitlink`, in place of
/// whatever Git held there. Returns what the entry points at.
async fn pair_with_skipped_submodule(
    label: &str,
    seed: &[(&str, &[u8])],
    gitlink: &str,
) -> (QualifiedPair, String) {
    let pair = pair(label).await;
    for (path, bytes) in seed {
        put(&pair, path, bytes);
    }
    commit(&pair, "seed from SVN");
    sync_to_git(&pair, 1, "seed").await;
    let pointed_at = skip_submodule_at(&pair, gitlink).await;
    (pair, pointed_at)
}

/// A Git commit puts a submodule entry at `gitlink`, in place of the file or
/// the directory Git held there; it is held and then skipped. Returns what
/// the entry points at.
async fn skip_submodule_at(pair: &QualifiedPair, gitlink: &str) -> String {
    developer_pull(pair);
    let in_the_way = pair.developer.join(gitlink);
    if in_the_way.is_dir() {
        git_cli(
            &pair.developer,
            &["rm", "--quiet", "-r", "--cached", gitlink],
        );
        std::fs::remove_dir_all(&in_the_way).unwrap();
    } else if in_the_way.exists() {
        git_cli(&pair.developer, &["rm", "--quiet", "--cached", gitlink]);
        std::fs::remove_file(&in_the_way).unwrap();
    }
    let pointed_at = "6".repeat(40);
    let held = push_submodule(pair, gitlink, &pointed_at);
    assert_held_on_submodule(pair, &held).await;
    skip_listed(pair, &[&held]);
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("quiet after the skip");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(
        remote_entry(pair, gitlink),
        format!("160000 commit {pointed_at}")
    );
    svn(pair, &["update", "--quiet"]);
    pointed_at
}

/// The SVN revision `revision` is refused on three cycles in a row with
/// `message`, and nothing moves: the Git remote keeps its tip and the
/// submodule entry at `gitlink`, SVN gets no revision from the engine, and the
/// engine's checkout stays clean at the remote tip.
async fn assert_refused_with_submodule_untouched(
    pair: &QualifiedPair,
    revision: i64,
    gitlink: &str,
    pointed_at: &str,
    message: &str,
) {
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    for attempt in ["first", "second", "third"] {
        let error = pair.engine.run_sync_cycle().await.expect_err(attempt);
        assert!(
            matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
                if detail.contains(&format!("r{revision}")) && detail.contains(message)),
            "{attempt} cycle: unexpected error: {error:?}"
        );
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            tip,
            "{attempt} cycle: the Git remote moved"
        );
        assert_eq!(
            remote_entry(pair, gitlink),
            format!("160000 commit {pointed_at}"),
            "{attempt} cycle: the submodule entry"
        );
        assert_eq!(
            svn_youngest(&pair.svn_repo_root),
            revision,
            "{attempt} cycle: the engine wrote to SVN"
        );
        assert_eq!(
            git_output(&pair.bridge, &["status", "--porcelain"]),
            "",
            "{attempt} cycle: the engine checkout is not clean"
        );
        assert_eq!(get_head_sha(&pair.bridge), tip, "{attempt} cycle");
        assert_eq!(
            pair.engine
                .db()
                .get_repo_watermark(&pair.repo_id)
                .unwrap()
                .0,
            revision - 1,
            "{attempt} cycle: the revision was recorded as synced"
        );
    }
}

/// SVN holds a file where a skipped Git commit put a submodule. When SVN then
/// deletes the file, the commit made from that revision must not take the
/// submodule entry out of Git: the revision is refused on every cycle and Git
/// is left as it is.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_delete_does_not_remove_a_git_submodule_of_the_same_name() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-delete",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    svn(&pair, &["rm", "--quiet", "sub"]);
    let revision = commit(&pair, "delete the file");
    assert_refused_with_submodule_untouched(
        &pair,
        revision,
        "sub",
        &pointed_at,
        "'sub' was deleted in SVN and is still in the Git commit",
    )
    .await;
}

/// The same when the revision that deletes the file also changes another: a
/// commit is made, read back, refused and removed again.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_delete_with_another_change_does_not_remove_a_git_submodule() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-delete-and-edit",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    svn(&pair, &["rm", "--quiet", "sub"]);
    put(&pair, "plain.txt", b"two\n");
    let revision = commit(&pair, "delete the file and edit another");
    assert_refused_with_submodule_untouched(
        &pair,
        revision,
        "sub",
        &pointed_at,
        "'sub' was deleted in SVN and is still in the Git commit",
    )
    .await;
    assert_eq!(
        git_output(&pair.bare, &["show", "refs/heads/main:plain.txt"]),
        "one"
    );
}

/// SVN edits the file whose place in Git a submodule took: nothing is written
/// over the submodule and the revision is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_edit_does_not_replace_a_git_submodule_of_the_same_name() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-edit",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    put(&pair, "sub", b"edited in SVN\n");
    put(&pair, "plain.txt", b"two\n");
    let revision = commit(&pair, "edit the file");
    assert_refused_with_submodule_untouched(
        &pair,
        revision,
        "sub",
        &pointed_at,
        "'sub' is a file in SVN and a Git submodule in Git",
    )
    .await;
    assert_eq!(
        git_output(&pair.bare, &["show", "refs/heads/main:plain.txt"]),
        "one"
    );
}

/// SVN adds a file at a path that lies inside a Git submodule: nothing is
/// written there and the revision is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_file_inside_a_git_submodule_is_refused() {
    let (pair, pointed_at) =
        pair_with_skipped_submodule("gitlink-svn-inside", &[("plain.txt", b"one\n")], "sub").await;
    put(&pair, "sub/x.txt", b"from SVN\n");
    put(&pair, "plain.txt", b"two\n");
    let revision = commit(&pair, "add a file where Git has a submodule");
    assert_refused_with_submodule_untouched(
        &pair,
        revision,
        "sub",
        &pointed_at,
        "'sub/x.txt' lies inside the Git submodule 'sub'",
    )
    .await;
    assert!(!pair.bridge.join("sub/x.txt").exists());
    assert_eq!(
        git_output(&pair.bare, &["show", "refs/heads/main:plain.txt"]),
        "one"
    );
}

/// A team commit in Git that takes the submodule entry out.
fn developer_removes_submodule(pair: &QualifiedPair, gitlink: &str) {
    developer_pull(pair);
    git_cli(&pair.developer, &["rm", "--quiet", "--cached", gitlink]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "remove the submodule"],
    );
    developer_push(pair);
}

/// What releases a refused deletion: a team commit in Git that removes the
/// submodule. Git then holds nothing at the path, as SVN does, and the
/// revision is carried.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_svn_delete_is_released_by_removing_the_submodule_in_git() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-delete-release",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    svn(&pair, &["rm", "--quiet", "sub"]);
    let revision = commit(&pair, "delete the file");
    assert_refused_with_submodule_untouched(
        &pair,
        revision,
        "sub",
        &pointed_at,
        "'sub' was deleted in SVN and is still in the Git commit",
    )
    .await;

    developer_removes_submodule(&pair, "sub");
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("released by the Git commit");
    // Neither side has anything left to give the other at the path.
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .0,
        revision
    );
    assert_sides_equal(&pair, "submodule removed in Git");
    assert_quiet(&pair, "submodule removed in Git").await;
}

/// Changing SVN again does not release a refused revision: with the file put
/// back in SVN, the deletion is still the next revision and is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_svn_delete_is_not_released_by_undoing_it_in_svn() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-delete-undone",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    svn(&pair, &["rm", "--quiet", "sub"]);
    let revision = commit(&pair, "delete the file");
    put(&pair, "sub", b"a file in SVN\n");
    commit(&pair, "put the file back");
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.expect_err(attempt);
        assert!(
            matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
                if detail.contains(&format!("r{revision}"))
                    && detail.contains("'sub' was deleted in SVN and is still in the Git commit")),
            "{attempt} cycle: unexpected error: {error:?}"
        );
    }
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
        tip
    );
    assert_eq!(
        remote_entry(&pair, "sub"),
        format!("160000 commit {pointed_at}")
    );
    assert_eq!(
        pair.engine
            .db()
            .get_repo_watermark(&pair.repo_id)
            .unwrap()
            .0,
        revision - 1
    );
}

/// The pair is stopped with one conflict recorded on `path`.
async fn assert_conflict_on(pair: &QualifiedPair, path: &str) {
    for attempt in ["first", "second"] {
        let error = pair.engine.run_sync_cycle().await.expect_err(attempt);
        assert!(
            matches!(&error, SyncError::UnresolvableConflict { file_path, .. } if file_path == path),
            "{attempt} cycle: unexpected error: {error:?}"
        );
    }
    let recorded: i64 = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM conflicts WHERE file_path = ?1",
            [path],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 1, "one conflict on '{path}'");
}

/// When SVN edited the file whose place the submodule took, removing the
/// submodule in Git does not let the revision through on its own: both sides
/// changed the path, and that is recorded as a conflict on it, which a person
/// resolves like any other.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_svn_edit_becomes_a_conflict_when_the_submodule_is_removed_in_git() {
    let (pair, _) = pair_with_skipped_submodule(
        "gitlink-svn-edit-release",
        &[("sub", b"a file in SVN\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    put(&pair, "sub", b"edited in SVN\n");
    let revision = commit(&pair, "edit the file");
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}"))
                && detail.contains("'sub' is a file in SVN and a Git submodule in Git")),
        "unexpected error: {error:?}"
    );

    developer_removes_submodule(&pair, "sub");
    assert_conflict_on(&pair, "sub").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
    assert_eq!(
        svn_content_at(&pair, revision)["sub"],
        b"edited in SVN\n",
        "SVN keeps its edit until the conflict is decided"
    );
}

/// The same for a file SVN added inside the submodule: once a team commit
/// removes the submodule, the two changes meet as a conflict on the
/// submodule's path.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_svn_file_inside_a_submodule_becomes_a_conflict_when_it_is_removed_in_git() {
    let (pair, _) = pair_with_skipped_submodule(
        "gitlink-svn-inside-release",
        &[("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    put(&pair, "sub/x.txt", b"from SVN\n");
    let revision = commit(&pair, "add a file where Git has a submodule");
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::GitError(reposync_core::errors::GitError::ApplyFailed(detail))
            if detail.contains(&format!("r{revision}"))
                && detail.contains("'sub/x.txt' lies inside the Git submodule 'sub'")),
        "unexpected error: {error:?}"
    );

    developer_removes_submodule(&pair, "sub");
    assert_conflict_on(&pair, "sub").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
}

/// SVN deletes a directory in which a skipped Git commit put a submodule. The
/// revision syncs: Git loses the files SVN deleted and keeps the submodule
/// entry, which SVN never held, in the directory that is otherwise empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_submodule_survives_the_deletion_of_its_svn_directory() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-dir-delete",
        &[
            ("dir/a.txt", b"a\n"),
            ("dir/deep/b.txt", b"b\n"),
            ("plain.txt", b"one\n"),
        ],
        "dir/mod",
    )
    .await;
    svn(&pair, &["rm", "--quiet", "dir"]);
    let revision = commit(&pair, "delete the directory");
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("the directory deletion syncs");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(
        git_output(
            &pair.bare,
            &["ls-tree", "-r", "--name-only", "refs/heads/main"]
        )
        .lines()
        .filter(|path| path.starts_with("dir"))
        .collect::<Vec<_>>(),
        ["dir/mod"]
    );
    assert_eq!(
        remote_entry(&pair, "dir/mod"),
        format!("160000 commit {pointed_at}")
    );
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    let stats = pair.engine.run_sync_cycle().await.expect("quiet after it");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), revision);
}

/// SVN deletes a directory at whose own path a skipped Git commit put a
/// submodule. Git holds nothing of SVN's there any more, so the revision
/// changes nothing in Git and is recorded as carried, as for any directory
/// deletion: Git keeps what SVN never held. The submodule's directory in the
/// engine's checkout is not removed, so the checkout stays clean and the pair
/// keeps running in both directions.
async fn svn_deletes_the_directory_a_submodule_replaced(pair: QualifiedPair, pointed_at: &str) {
    let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
    svn(&pair, &["rm", "--quiet", "sub"]);
    let revision = commit(&pair, "delete the directory");
    for attempt in ["first", "second", "third"] {
        let stats = pair
            .engine
            .run_sync_cycle()
            .await
            .unwrap_or_else(|error| panic!("{attempt} cycle: {error}"));
        assert_eq!(
            (stats.svn_to_git_count, stats.git_to_svn_count),
            (0, 0),
            "{attempt} cycle: Git has nothing to lose"
        );
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            tip,
            "{attempt} cycle: the Git remote moved"
        );
        assert_eq!(
            remote_entry(&pair, "sub"),
            format!("160000 commit {pointed_at}"),
            "{attempt} cycle: the submodule entry"
        );
        assert_eq!(
            git_output(&pair.bridge, &["status", "--porcelain"]),
            "",
            "{attempt} cycle: the engine checkout is not clean"
        );
        assert!(pair.bridge.join("sub").is_dir(), "{attempt} cycle");
        assert_eq!(get_head_sha(&pair.bridge), tip, "{attempt} cycle");
        assert_eq!(
            svn_youngest(&pair.svn_repo_root),
            revision,
            "{attempt} cycle"
        );
        assert_eq!(
            pair.engine
                .db()
                .get_repo_watermark(&pair.repo_id)
                .unwrap()
                .0,
            revision,
            "{attempt} cycle: the revision is carried"
        );
    }

    // Both directions still run.
    put(&pair, "plain.txt", b"two\n");
    commit(&pair, "edit after the deletion");
    let stats = pair.engine.run_sync_cycle().await.expect("SVN to Git");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(
        git_output(&pair.bare, &["show", "refs/heads/main:plain.txt"]),
        "two"
    );
    assert_eq!(
        remote_entry(&pair, "sub"),
        format!("160000 commit {pointed_at}")
    );
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    developer_pull(&pair);
    pair.developer_commit("from-git.txt", "from Git\n", "a Git commit after it");
    developer_push(&pair);
    let stats = pair.engine.run_sync_cycle().await.expect("Git to SVN");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    let tree = svn_content_at(&pair, svn_youngest(&pair.svn_repo_root));
    assert_eq!(tree["from-git.txt"], b"from Git\n");
    assert!(!tree.keys().any(|path| path.starts_with("sub")));
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_svn_delete_of_a_directory_a_submodule_replaced_leaves_the_submodule() {
    let (pair, pointed_at) = pair_with_skipped_submodule(
        "gitlink-svn-own-dir-delete",
        &[("sub/a.txt", b"a\n"), ("plain.txt", b"one\n")],
        "sub",
    )
    .await;
    svn_deletes_the_directory_a_submodule_replaced(pair, &pointed_at).await;
}

/// The same when the directory SVN held was empty, which Git never showed.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_delete_of_an_empty_directory_a_submodule_replaced_leaves_the_submodule() {
    let pair = pair("gitlink-svn-empty-dir-delete").await;
    put(&pair, "plain.txt", b"one\n");
    svn(&pair, &["mkdir", "--quiet", "sub"]);
    commit(&pair, "seed from SVN with an empty directory");
    sync_to_git(&pair, 1, "seed").await;
    let pointed_at = skip_submodule_at(&pair, "sub").await;
    svn_deletes_the_directory_a_submodule_replaced(pair, &pointed_at).await;
}

/// A Git edit to a file with `svn:keywords` lands in SVN and is verified against what
/// SVN stores, with other keyword files in the tree untouched. The sides stay equal.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_edit_to_a_keyword_file_is_verified_against_what_svn_stores() {
    let pair = pair("keywords-git-edit").await;
    put(&pair, "version.txt", b"$Id$\n$Rev$\nline\n");
    put(&pair, "other.txt", b"$Id$\nuntouched\n");
    put(&pair, "native.txt", b"one\ntwo\n");
    svn(
        &pair,
        &["add", "--quiet", "version.txt", "other.txt", "native.txt"],
    );
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:keywords",
            "Id Rev",
            "version.txt",
        ],
    );
    svn(
        &pair,
        &["propset", "--quiet", "svn:keywords", "Id", "other.txt"],
    );
    svn(
        &pair,
        &[
            "propset",
            "--quiet",
            "svn:eol-style",
            "native",
            "native.txt",
        ],
    );
    commit(&pair, "files with keywords and a native line-ending rule");
    sync_to_git(&pair, 1, "keyword files").await;

    developer_pull(&pair);
    std::fs::write(
        pair.developer.join("version.txt"),
        "$Id$\n$Rev$\nline edited in Git\n",
    )
    .unwrap();
    std::fs::write(pair.developer.join("native.txt"), "one\ntwo\nthree\n").unwrap();
    developer_commit_all(&pair, "edit a keyword file and a native file");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "Git edit to a keyword file").await;
    assert_quiet(&pair, "Git edit to a keyword file").await;

    // And back: an SVN edit to the same file still arrives unexpanded.
    svn(&pair, &["update", "--quiet"]);
    let expanded = std::fs::read_to_string(pair.wc.join("version.txt")).unwrap();
    assert!(
        expanded.contains("$Rev: "),
        "the working copy expands: {expanded}"
    );
    std::fs::write(
        pair.wc.join("version.txt"),
        expanded.replace("line edited in Git", "line edited in SVN"),
    )
    .unwrap();
    commit(&pair, "SVN edit to the keyword file");
    sync_to_git(&pair, 1, "SVN edit to a keyword file").await;
    assert_eq!(
        tracked_tree_at(&pair.bare, "refs/heads/main")["version.txt"],
        b"$Id$\n$Rev$\nline edited in SVN\n"
    );
    assert_quiet(&pair, "SVN edit to a keyword file").await;
}

/// SVN would store other bytes than Git holds (a fixed line-ending rule, or a keyword
/// Git holds expanded): held by name before anything is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_edit_svn_would_store_differently_is_held_before_the_commit() {
    for (name, property, value, seed, edit) in [
        (
            "windows.txt",
            "svn:eol-style",
            "CRLF",
            &b"one\r\ntwo\r\n"[..],
            &b"one\ntwo\nthree\n"[..],
        ),
        (
            "version.txt",
            "svn:keywords",
            "Rev",
            &b"$Rev$\nline\n"[..],
            &b"$Rev: 7 $\nline edited\n"[..],
        ),
    ] {
        let pair = pair("stored-differently").await;
        put(&pair, name, seed);
        svn(&pair, &["add", "--quiet", name]);
        svn(&pair, &["propset", "--quiet", property, value, name]);
        commit(&pair, "a file SVN translates");
        sync_to_git(&pair, 1, "translated file").await;

        developer_pull(&pair);
        std::fs::write(pair.developer.join(name), edit).unwrap();
        developer_commit_all(&pair, "edit it in Git");
        let sha = get_head_sha(&pair.developer);
        developer_push(&pair);
        let before = svn_youngest(&pair.svn_repo_root);
        for attempt in ["first", "second"] {
            let error = pair.engine.run_sync_cycle().await.unwrap_err();
            assert!(
                matches!(&error, SyncError::HistoryBlocked { reason, detail }
                    if reason == "svn_would_store_other_bytes"
                        && detail.contains(&format!("'{name}'"))
                        && detail.contains(&sha)),
                "{name}, {attempt} cycle: unexpected error: {error:?}"
            );
            assert_eq!(
                svn_youngest(&pair.svn_repo_root),
                before,
                "{name}: SVN untouched"
            );
        }
    }
}

/// SVN holds a keyword file whose stored text is already expanded (written by a client
/// that does not contract keywords). A Git commit that does not touch it still lands
/// and verifies, and one that edits it without contracting the keyword is held.
#[tokio::test(flavor = "multi_thread")]
async fn an_untouched_keyword_file_stored_expanded_does_not_stop_other_commits() {
    let pair = pair("keywords-stored-expanded").await;
    let raw = pair.tmp.path().join("raw-keyword.txt");
    std::fs::write(&raw, "$Id: old stuff $\n$Rev::       $\nline\n").unwrap();
    let url = format!("{}/kw.txt", pair.svn_url);
    let status = std::process::Command::new("svnmucc")
        .args(["-m", "stored expanded", "put"])
        .arg(&raw)
        .args([&url, "propset", "svn:keywords", "Id Rev", &url])
        .status()
        .unwrap();
    assert!(status.success());
    sync_to_git(&pair, 1, "keyword file stored expanded").await;

    developer_pull(&pair);
    pair.developer_commit("other.txt", "unrelated\n", "an unrelated Git commit");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "unrelated Git commit").await;
    assert_quiet(&pair, "unrelated Git commit").await;
}

/// A Git-to-SVN operation journalled before trees were recorded in stored form, whose
/// write never reached SVN, still resumes after the upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_journalled_in_the_older_form_still_resumes() {
    let pair = pair("resume-older-form").await;
    let repo_id = pair.repo_id.as_str();
    pair.developer_commit("feature.txt", "resume me\n", "a Git change");
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    let fault = SvnCommitFaultGuard::set("REPOSYNC_SVN_COMMIT_CRASH_BEFORE", repo_id);
    let result = pair.engine.run_sync_cycle().await;
    assert!(
        matches!(&result, Err(SyncError::SvnCommitHeld { reason, .. })
            if reason == "intent_recorded_write_not_issued"),
        "{result:?}"
    );
    drop(fault);
    // Rewrite the journal as the older build wrote it: unmarked tree hashes.
    let rewritten = pair
        .engine
        .db()
        .conn()
        .execute(
            "UPDATE kv_state SET value = replace(value, 'stored:', '') WHERE key LIKE 'git_to_svn_commit_v1:%' AND value LIKE '%stored:%'",
            [],
        )
        .unwrap();
    assert!(rewritten > 0);
    let op = pair
        .engine
        .db()
        .active_svn_commit_operation(repo_id)
        .unwrap()
        .unwrap();
    assert!(!op.intended_svn_tree.starts_with("stored:"));
    let svn = SvnClient::new(&pair.svn_url, "", "");
    let reconciled = reposync_core::svn_commit::apply_svn_commit_reconciliation(
        pair.engine.db(),
        repo_id,
        &op.id,
        &svn,
        &serde_json::json!({"allowed_paths":Vec::<String>::new(),"blocked_patterns":Vec::<String>::new()})
            .to_string(),
    )
    .await
    .unwrap();
    assert!(
        reconciled.resume_authorized,
        "the unwritten operation may resume"
    );
    let resumed = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("the resume lands");
    assert_eq!(resumed.git_to_svn_count, 1);
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    assert_sides_equal(&pair, "resumed operation");
    assert_quiet(&pair, "resumed operation").await;
}

/// A skip left SVN with a folder where Git had a file. A later Git commit that turns
/// the file into a folder adds to SVN's folder, and the commit verifies: SVN's other
/// files in that folder are kept and expected.
#[tokio::test(flavor = "multi_thread")]
async fn a_git_folder_over_a_folder_svn_kept_verifies() {
    let pair = pair("folder-svn-kept").await;
    pair.developer_commit("x/a", "a\n", "a folder");
    pair.developer_commit("x/b", "b\n", "more in it");
    developer_push(&pair);
    sync_to_svn(&pair, 2, "seed").await;

    // The folder becomes a file in the same commit as a submodule; the commit is skipped.
    git_cli(&pair.developer, &["rm", "--quiet", "-r", "x"]);
    std::fs::write(pair.developer.join("x"), "now a file\n").unwrap();
    git_cli(&pair.developer, &["add", "x"]);
    let held = push_submodule(&pair, "module", &"7".repeat(40));
    assert_held_on_submodule(&pair, &held).await;
    skip_listed(&pair, &[&held]);

    git_cli(&pair.developer, &["rm", "--quiet", "x"]);
    std::fs::create_dir(pair.developer.join("x")).unwrap();
    std::fs::write(pair.developer.join("x/c"), "c\n").unwrap();
    git_cli(&pair.developer, &["add", "x/c"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "a folder again"],
    );
    developer_push(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    pair.engine
        .run_sync_cycle()
        .await
        .expect("the commit lands and verifies");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    let tree = svn_content_at(&pair, before + 1);
    assert_eq!(tree["x/a"], b"a\n");
    assert_eq!(tree["x/b"], b"b\n");
    assert_eq!(tree["x/c"], b"c\n");
    pair.engine.run_sync_cycle().await.expect("quiet after");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
}

/// An SVN link named like a file Git reads for its own rules is not carried: the pair
/// stops at that revision by name and nothing is pushed.
#[tokio::test(flavor = "multi_thread")]
async fn an_svn_link_named_like_a_git_rules_file_stops_the_pair() {
    for name in [".gitignore", ".gitattributes", ".gitmodules"] {
        let pair = pair("control-name-link").await;
        let outside = pair.tmp.path().join("outside-rules");
        std::fs::write(&outside, "hidden.txt\n").unwrap();
        link_at(&pair.wc, &format!("sub/{name}"), outside.to_str().unwrap());
        put(&pair, "sub/hidden.txt", b"must not go missing\n");
        let revision = commit(&pair, "a link Git would read through");
        let tip = git_output(&pair.bare, &["rev-parse", "refs/heads/main"]);
        let error = pair.engine.run_sync_cycle().await.unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains(&format!("r{revision}")) && text.contains(&format!("sub/{name}")),
            "{name}: {text}"
        );
        assert_eq!(
            git_output(&pair.bare, &["rev-parse", "refs/heads/main"]),
            tip,
            "{name}: nothing is pushed"
        );
        assert_eq!(
            git_output(&pair.bridge, &["status", "--porcelain"]),
            "",
            "{name}: the checkout is as it was"
        );
    }
}

/// A line-ending rule that a developer commits in Git after a CRLF file was
/// stored, without renormalising the file. Git then reports the stored file
/// as modified in every checkout although nobody changed it: its bytes are
/// the committed bytes. That is not unpublished local work, so the pair keeps
/// running: the rule reaches SVN, a later SVN edit of another file crosses
/// with a commit that holds that file only, and the team's own renormalising
/// commit crosses to SVN, which then holds LF.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_ending_rule_committed_in_git_over_a_stored_file_does_not_stop_the_pair() {
    let pair = pair("content-eol-git-rule").await;
    put(&pair, "windows.txt", b"one\r\ntwo\r\n");
    put(&pair, "other.md", b"one\n");
    commit(&pair, "a CRLF file");
    sync_to_git(&pair, 1, "CRLF file").await;
    let stored = git_output(&pair.bare, &["rev-parse", "refs/heads/main:windows.txt"]);

    // The rule alone: the stored file is not renormalised.
    developer_pull(&pair);
    std::fs::write(pair.developer.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
    git_cli(&pair.developer, &["add", ".gitattributes"]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "a line-ending rule"],
    );
    developer_push(&pair);
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("the rule reaches SVN");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (0, 1));
    assert_remote_equals_svn(&pair, "rule from Git");
    for attempt in ["first", "second"] {
        let stats = pair
            .engine
            .run_sync_cycle()
            .await
            .unwrap_or_else(|error| panic!("{attempt} cycle after the rule: {error}"));
        assert_eq!(
            (stats.svn_to_git_count, stats.git_to_svn_count),
            (0, 0),
            "{attempt} cycle after the rule"
        );
    }
    let head = svn_youngest(&pair.svn_repo_root);
    assert_eq!(
        svn_content_at(&pair, head)["windows.txt"],
        b"one\r\ntwo\r\n"
    );
    assert_eq!(
        svn_content_at(&pair, head)[".gitattributes"],
        b"*.txt text eol=lf\n"
    );

    // An SVN edit of another file crosses, in a commit that holds it alone.
    svn(&pair, &["update", "--quiet"]);
    put(&pair, "other.md", b"one\ntwo\n");
    commit(&pair, "edit the other file");
    let stats = pair
        .engine
        .run_sync_cycle()
        .await
        .expect("the SVN edit crosses");
    assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
    assert_eq!(
        git_output(
            &pair.bare,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "refs/heads/main"
            ]
        ),
        "other.md"
    );
    assert_eq!(
        git_output(&pair.bare, &["rev-parse", "refs/heads/main:windows.txt"]),
        stored,
        "the stored file was not renormalised by the engine"
    );
    assert_remote_equals_svn(&pair, "SVN edit under the rule");
    let head = svn_youngest(&pair.svn_repo_root);
    assert_eq!(
        svn_content_at(&pair, head)["windows.txt"],
        b"one\r\ntwo\r\n"
    );
    assert_quiet(&pair, "SVN edit under the rule").await;

    // A genuine change in the engine checkout is still unpublished local work.
    std::fs::write(pair.bridge.join("windows.txt"), "one\r\nchanged\r\n").unwrap();
    let error = pair.engine.run_sync_cycle().await.unwrap_err();
    assert!(
        matches!(&error, SyncError::HistoryBlocked { reason, .. } if reason == "local_dirty"),
        "a modified file must be held: {error:?}"
    );
    std::fs::write(pair.bridge.join("windows.txt"), "one\r\ntwo\r\n").unwrap();
    assert_quiet(&pair, "the checkout holds the committed bytes again").await;

    // The team's renormalising commit crosses to SVN, which then holds LF.
    developer_pull(&pair);
    git_cli(&pair.developer, &["add", "--renormalize", "."]);
    git_cli(
        &pair.developer,
        &["commit", "--quiet", "-m", "store LF line endings"],
    );
    developer_push(&pair);
    sync_to_svn(&pair, 1, "renormalised in Git").await;
    assert_eq!(
        svn_content_at(&pair, svn_youngest(&pair.svn_repo_root))["windows.txt"],
        b"one\ntwo\n"
    );
    assert_quiet(&pair, "renormalised in Git").await;
}
