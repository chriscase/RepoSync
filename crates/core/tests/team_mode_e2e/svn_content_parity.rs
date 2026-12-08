//! SVN content reaches Git byte for byte in Team mode.
//!
//! Every test drives the real engine against a real `file://` SVN repository and a
//! local bare Git origin. After each cycle the whole tree is compared, not one file:
//! what `svn export --ignore-keywords` yields at the SVN head must equal, path for path
//! and byte for byte, the tree at the tip of the Git remote branch.
//!
//! The executable bit is compared too. File type is out of scope here: Git holds every
//! file as a regular file.

use super::*;

fn put(pair: &QualifiedPair, path: &str, bytes: &[u8]) {
    let target = pair.wc.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
}

/// Commit everything in the working copy as one revision.
fn commit(pair: &QualifiedPair, message: &str) -> i64 {
    svn_cli(&pair.wc, &["add", "--force", "--quiet", "."]);
    let revision = svn_commit_wc(&pair.wc, message);
    svn_cli(&pair.wc, &["update", "--quiet"]);
    revision
}

fn svn(pair: &QualifiedPair, args: &[&str]) {
    svn_cli(&pair.wc, args);
}

/// The files SVN holds at `revision`, read without following links.
fn svn_content_at(pair: &QualifiedPair, revision: i64) -> BTreeMap<String, Vec<u8>> {
    svn_tree_at(pair, revision)
        .into_iter()
        .map(|(name, (bytes, _))| (name, bytes))
        .collect()
}

/// The files SVN holds at `revision` with whether each is executable.
fn svn_tree_at(pair: &QualifiedPair, revision: i64) -> BTreeMap<String, (Vec<u8>, bool)> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<String, (Vec<u8>, bool)>) {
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
            let bytes = if kind.is_symlink() {
                let mut stored = b"link ".to_vec();
                stored.extend_from_slice(
                    std::fs::read_link(&path)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .as_bytes(),
                );
                stored
            } else {
                std::fs::read(&path).unwrap()
            };
            use std::os::unix::fs::PermissionsExt;
            let executable = !kind.is_symlink()
                && std::fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0;
            files.insert(name, (bytes, executable));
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

/// Both sides hold the same files with the same bytes, and Git holds them as regular
/// files. The Git side is read from the remote, not from the engine's checkout.
fn assert_sides_equal(pair: &QualifiedPair, step: &str) {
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
    // Git holds each file as a regular file, executable exactly where SVN says so.
    let svn_modes: BTreeMap<String, &str> = svn_tree_at(pair, head)
        .into_iter()
        .map(|(name, (_, executable))| (name, if executable { "100755" } else { "100644" }))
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
async fn sync_to_git(pair: &QualifiedPair, revisions: usize, step: &str) {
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

async fn pair(label: &str) -> QualifiedPair {
    QualifiedPair::new_with_svn_branch(&unique_pair_id(label), "trunk").await
}

/// Bytes that no text encoding accepts: every byte value, NULs and a PNG signature.
fn binary(seed: u8, len: usize) -> Vec<u8> {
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
fn assert_sides_equal_through_lfs(pair: &QualifiedPair, step: &str) -> String {
    let head = svn_youngest(&pair.svn_repo_root);
    let mut svn_side = svn_content_at(pair, head);
    let mut git_side = BTreeMap::new();
    let names = git_output(&pair.bridge, &["ls-tree", "-r", "--name-only", "HEAD"]);
    for name in names.lines() {
        // The checkout holds the real bytes of a file Git stores as a pointer.
        git_side.insert(
            name.to_string(),
            std::fs::read(pair.bridge.join(name)).unwrap(),
        );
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
    assert!(svn_side == git_side, "after {step}, the sides differ");
    assert_eq!(git_output(&pair.bridge, &["status", "--porcelain"]), "");
    assert_eq!(
        get_head_sha(&pair.bridge),
        git_output(&pair.bare, &["rev-parse", "refs/heads/main"])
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
async fn sync_to_svn(pair: &QualifiedPair, commits: usize, step: &str) {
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
async fn assert_quiet(pair: &QualifiedPair, step: &str) {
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

fn developer_pull(pair: &QualifiedPair) {
    git_cli(
        &pair.developer,
        &["pull", "--quiet", "--ff-only", "origin", "main"],
    );
}

fn developer_push(pair: &QualifiedPair) {
    git_cli(&pair.developer, &["push", "--quiet", "origin", "main"]);
}

fn svn_has_executable(pair: &QualifiedPair, path: &str) -> bool {
    svn_tree_at(pair, svn_youngest(&pair.svn_repo_root))[path].1
}

fn git_mode(pair: &QualifiedPair, path: &str) -> String {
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

fn mark_svn_revision_handled(pair: &QualifiedPair, revision: i64) {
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
