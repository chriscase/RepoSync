//! Git→SVN tag sync (#416) on a real Team pair: a real `file://` SVN
//! repository with `trunk`, a bare Git origin and the real engine.
//!
//! Off by default: a pair that never turned it on fetches no tag and writes
//! nothing for one. Turned on, a Git tag on a mapped commit becomes an SVN
//! copy `tags/NAME` of `trunk` at the mapped revision; a moved tag replaces
//! the engine's copy in one revision; a deleted tag deletes it. A
//! `tags/NAME` the engine did not create is never touched, and commits keep
//! syncing whatever the tags do.

use reposync_core::db::pair_tags::{state, TagSyncSettings};
use reposync_core::tag_sync::{reason, TagSyncFault};

use super::svn_content_parity::{developer_push, pair, sync_to_svn};
use super::*;

fn enable(pair: &QualifiedPair, path: Option<&str>) {
    assert!(pair
        .engine
        .db()
        .set_tag_sync_settings(
            &pair.repo_id,
            &TagSyncSettings {
                sync_tags: true,
                svn_tags_path: path.map(str::to_string),
            },
        )
        .unwrap());
}

fn tag(pair: &QualifiedPair, args: &[&str]) {
    let mut all = vec!["tag"];
    all.extend_from_slice(args);
    git_cli(&pair.developer, &all);
}

fn push_tags(pair: &QualifiedPair) {
    git_cli(
        &pair.developer,
        &[
            "push",
            "--quiet",
            "--force",
            "origin",
            "refs/tags/*:refs/tags/*",
        ],
    );
}

fn delete_remote_tag(pair: &QualifiedPair, name: &str) {
    git_cli(
        &pair.developer,
        &["push", "--quiet", "origin", &format!(":refs/tags/{name}")],
    );
    tag(pair, &["-d", name]);
}

fn svn_url(pair: &QualifiedPair, path: &str) -> String {
    format!("{}/{path}", pair.svn_repo_root)
}

fn svn_text(args: &[&str]) -> Result<String, String> {
    let output = Command::new("svn")
        .args(args)
        .arg("--non-interactive")
        .output()
        .unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

fn svn_exists(pair: &QualifiedPair, path: &str) -> bool {
    svn_text(&["info", &svn_url(pair, path)]).is_ok()
}

/// The names directly under `path` in HEAD.
fn svn_list(pair: &QualifiedPair, path: &str) -> Vec<String> {
    svn_text(&["list", &svn_url(pair, path)])
        .map(|text| {
            text.lines()
                .map(|l| l.trim_end_matches('/').to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// One changed path of an SVN revision: action, path, and the copy source.
#[derive(Debug, PartialEq, Eq)]
struct Changed {
    action: String,
    path: String,
    copy_from: Option<(String, i64)>,
}

/// A revision's changed paths and message.
fn svn_revision(pair: &QualifiedPair, revision: i64) -> (Vec<Changed>, String) {
    let xml = svn_text(&[
        "log",
        "--xml",
        "-v",
        "-r",
        &revision.to_string(),
        &pair.svn_repo_root,
    ])
    .unwrap();
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let changed = doc
        .descendants()
        .filter(|n| n.has_tag_name("path"))
        .map(|n| Changed {
            action: n.attribute("action").unwrap().to_string(),
            path: n.text().unwrap().to_string(),
            copy_from: n.attribute("copyfrom-path").map(|p| {
                (
                    p.to_string(),
                    n.attribute("copyfrom-rev").unwrap().parse().unwrap(),
                )
            }),
        })
        .collect();
    let message = doc
        .descendants()
        .find(|n| n.has_tag_name("msg"))
        .and_then(|n| n.text())
        .unwrap_or_default()
        .to_string();
    (changed, message)
}

/// The revision that last changed `path`.
fn svn_last_changed(pair: &QualifiedPair, path: &str) -> i64 {
    svn_text(&[
        "info",
        "--show-item",
        "last-changed-revision",
        &svn_url(pair, path),
    ])
    .unwrap()
    .trim()
    .parse()
    .unwrap()
}

/// Every revision after `after` that touched `path` or below it.
fn revisions_touching(pair: &QualifiedPair, after: i64, path: &str) -> Vec<i64> {
    let youngest = svn_youngest(&pair.svn_repo_root);
    ((after + 1)..=youngest)
        .filter(|revision| {
            svn_revision(pair, *revision)
                .0
                .iter()
                .any(|c| c.path == format!("/{path}") || c.path.starts_with(&format!("/{path}/")))
        })
        .collect()
}

fn mapped(pair: &QualifiedPair, sha: &str) -> i64 {
    pair.engine
        .db()
        .mapped_svn_revision_for_git_commit(&pair.repo_id, sha)
        .unwrap()
        .unwrap_or_else(|| panic!("{sha} is not mapped"))
}

fn row(pair: &QualifiedPair, name: &str) -> Option<reposync_core::db::pair_tags::PairTag> {
    pair.engine.db().pair_tag(&pair.repo_id, name).unwrap()
}

fn audit_count(pair: &QualifiedPair, action: &str) -> i64 {
    pair.engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE repo_id = ?1 AND action = ?2",
            rusqlite::params![pair.repo_id, action],
            |row| row.get(0),
        )
        .unwrap()
}

fn bridge_tag_refs(pair: &QualifiedPair) -> String {
    git_output(
        &pair.bridge,
        &["for-each-ref", "refs/tags", "refs/reposync/tags"],
    )
}

async fn cycle(pair: &QualifiedPair) -> (usize, usize) {
    let stats = pair.engine.run_sync_cycle().await.unwrap();
    (stats.svn_to_git_count, stats.git_to_svn_count)
}

/// The copy `tags/NAME` in HEAD was added in one revision as a copy of
/// `/trunk` at `source`, and that revision is the row's.
fn assert_copy(pair: &QualifiedPair, name: &str, source: i64) -> i64 {
    let path = format!("tags/{name}");
    let created = svn_last_changed(pair, &path);
    let (changed, _) = svn_revision(pair, created);
    let entry = changed
        .iter()
        .find(|c| c.path == format!("/{path}"))
        .unwrap_or_else(|| panic!("r{created} does not change /{path}: {changed:?}"));
    assert!(
        matches!(entry.action.as_str(), "A" | "R"),
        "{entry:?} is not an add or a replace"
    );
    assert_eq!(entry.copy_from, Some(("/trunk".to_string(), source)));
    let row = row(pair, name).unwrap();
    assert_eq!(row.state, state::CREATED);
    assert_eq!(row.svn_path.as_deref(), Some(path.as_str()));
    assert_eq!(row.svn_revision_created, Some(created));
    assert_eq!(row.svn_source_revision, Some(source));
    created
}

#[tokio::test(flavor = "multi_thread")]
async fn tag_sync_is_off_by_default_and_fetches_no_tag() {
    let pair = pair("tags-off").await;
    let base = pair.imported_base.clone();
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    tag(&pair, &["-a", "labtag", "-m", "a release", &base]);
    tag(&pair, &["light", &c1]);
    developer_push(&pair);
    push_tags(&pair);
    let before = svn_youngest(&pair.svn_repo_root);

    sync_to_svn(&pair, 1, "commit beside tags").await;
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    assert_eq!(svn_list(&pair, ""), vec!["trunk".to_string()]);
    assert_eq!(bridge_tag_refs(&pair), "", "no tag was fetched");
    assert!(pair
        .engine
        .db()
        .pair_tags(&pair.repo_id)
        .unwrap()
        .is_empty());
    let settings = pair
        .engine
        .db()
        .tag_sync_settings(&pair.repo_id)
        .unwrap()
        .unwrap();
    assert!(!settings.sync_tags);

    // A tag alone needs no sync and changes nothing; commits keep going.
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), before + 1);
    pair.developer_commit("b.txt", "two\n", "second");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "one more commit").await;
    assert_eq!(svn_list(&pair, ""), vec!["trunk".to_string()]);
    assert_eq!(bridge_tag_refs(&pair), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn lightweight_and_annotated_tags_become_copies_at_the_mapped_revision() {
    let pair = pair("tags-create").await;
    enable(&pair, None);
    let base = pair.imported_base.clone();
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["v1", &c1]);
    tag(
        &pair,
        &["-a", "v0.9", "-m", "Release zero nine\n\nNotes line", &base],
    );
    push_tags(&pair);

    // The commit and both tags in one cycle; `tags` did not exist yet.
    sync_to_svn(&pair, 1, "commit then tags").await;
    let r1 = mapped(&pair, &c1);
    let r0 = mapped(&pair, &base);
    let created_v1 = assert_copy(&pair, "v1", r1);
    let created_v09 = assert_copy(&pair, "v0.9", r0);
    assert_ne!(created_v1, created_v09, "one revision for each tag");
    let (_, message) = svn_revision(&pair, created_v09);
    assert!(
        message
            .starts_with("Release zero nine\n\nNotes line\n\n[reposync] created tag v0.9 from Git"),
        "{message}"
    );
    assert!(message.contains("RepoSync-Tag-Write: "));
    let (_, message) = svn_revision(&pair, created_v1);
    assert!(
        message.starts_with("Tag v1\n\n[reposync] created tag v1 from Git"),
        "{message}"
    );
    assert_eq!(audit_count(&pair, "tag_created"), 2);
    let tagger: String = pair
        .engine
        .db()
        .conn()
        .query_row(
            "SELECT details FROM audit_log WHERE repo_id = ?1 AND action = 'tag_created' AND details LIKE '%v0.9%'",
            [&pair.repo_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        tagger.contains("tagger Fixture Developer <fixture@example.invalid>"),
        "{tagger}"
    );
    // The trunk is untouched by the tags and the tag files are trunk's.
    assert_eq!(
        svn_text(&["cat", &svn_url(&pair, "tags/v1/a.txt")]).unwrap(),
        "one\n"
    );
    assert!(!svn_exists(&pair, "tags/v0.9/a.txt"));

    // A repeat cycle writes nothing.
    let youngest = svn_youngest(&pair.svn_repo_root);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), youngest);
    assert_eq!(audit_count(&pair, "tag_created"), 2);
    // Tags go Git→SVN only: an SVN-made tag does not come back.
    svn_text(&[
        "copy",
        "-m",
        "hand tag",
        &svn_url(&pair, "trunk"),
        &svn_url(&pair, "tags/by-hand"),
    ])
    .unwrap();
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(git_output(&pair.bare, &["tag", "--list"])
        .lines()
        .all(|t| t != "by-hand"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_on_a_commit_not_synced_yet_waits_then_is_created() {
    let pair = pair("tags-wait").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    let c2 = pair.developer_commit("b.txt", "two\n", "second");
    developer_push(&pair);
    tag(&pair, &["v2", &c2]);
    push_tags(&pair);

    pair.engine.set_pending_commit_cap_override(Some(1));
    assert_eq!(cycle(&pair).await, (0, 1));
    mapped(&pair, &c1);
    let waiting = row(&pair, "v2").unwrap();
    assert_eq!(
        (waiting.state.as_str(), waiting.reason.as_deref()),
        (state::WAITING, Some(reason::COMMIT_NOT_SYNCED_YET))
    );
    assert!(!svn_exists(&pair, "tags/v2"));
    assert_eq!(audit_count(&pair, "tag_held"), 0);

    assert_eq!(cycle(&pair).await, (0, 1));
    pair.engine.set_pending_commit_cap_override(None);
    assert_copy(&pair, "v2", mapped(&pair, &c2));
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_and_deleting_a_tag_replace_and_remove_the_engine_copy() {
    let pair = pair("tags-move").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["-a", "rel", "-m", "first release", &c1]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "first").await;
    let first = assert_copy(&pair, "rel", mapped(&pair, &c1));

    let c2 = pair.developer_commit("a.txt", "two\n", "second");
    developer_push(&pair);
    tag(&pair, &["-f", "-a", "rel", "-m", "second release", &c2]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "second").await;
    let r2 = mapped(&pair, &c2);
    let moved = assert_copy(&pair, "rel", r2);
    // One revision deletes and copies again.
    let (changed, message) = svn_revision(&pair, moved);
    assert_eq!(
        changed,
        vec![Changed {
            action: "R".into(),
            path: "/tags/rel".into(),
            copy_from: Some(("/trunk".into(), r2)),
        }]
    );
    assert!(
        message.starts_with("second release\n\n[reposync] moved tag rel"),
        "{message}"
    );
    assert_eq!(revisions_touching(&pair, first, "tags"), vec![moved]);
    assert_eq!(
        svn_text(&["cat", &svn_url(&pair, "tags/rel/a.txt")]).unwrap(),
        "two\n"
    );
    assert_eq!(
        row(&pair, "rel").unwrap().svn_copy_git_sha.as_deref(),
        Some(c2.as_str())
    );
    assert_eq!(audit_count(&pair, "tag_moved"), 1);

    delete_remote_tag(&pair, "rel");
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(!svn_exists(&pair, "tags/rel"));
    assert!(svn_exists(&pair, "tags"));
    assert!(row(&pair, "rel").is_none());
    assert_eq!(audit_count(&pair, "tag_deleted"), 1);
    assert_eq!(bridge_tag_refs(&pair), "", "the deleted tag was pruned");
    // And the pair still syncs commits.
    pair.developer_commit("c.txt", "three\n", "third");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "after the tag").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hand_made_svn_tag_is_held_untouched_and_commits_keep_syncing() {
    let pair = pair("tags-collide").await;
    enable(&pair, None);
    for name in ["v1", "other"] {
        svn_text(&[
            "copy",
            "--parents",
            "-m",
            "hand tag",
            &svn_url(&pair, "trunk"),
            &svn_url(&pair, &format!("tags/{name}")),
        ])
        .unwrap();
    }
    let hand_v1 = svn_last_changed(&pair, "tags/v1");
    let hand_other = svn_last_changed(&pair, "tags/other");

    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["v1", &c1]);
    push_tags(&pair);
    let before = svn_youngest(&pair.svn_repo_root);
    sync_to_svn(&pair, 1, "commit beside a colliding tag").await;
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        before + 1,
        "only the commit"
    );
    let held = row(&pair, "v1").unwrap();
    assert_eq!(
        (
            held.state.as_str(),
            held.reason.as_deref(),
            held.svn_path.as_deref()
        ),
        (state::HELD, Some(reason::TAG_EXISTS_IN_SVN), None)
    );
    assert_eq!(
        pair.engine.db().held_pair_tag_count(&pair.repo_id).unwrap(),
        1
    );
    assert_eq!(audit_count(&pair, "tag_held"), 1);

    // Held, not retried noisily; commits keep syncing.
    pair.developer_commit("b.txt", "two\n", "second");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "commit while held").await;
    assert_eq!(audit_count(&pair, "tag_held"), 1);
    // Moving or deleting the Git tag never touches a copy the engine did not make.
    let c3 = pair.developer_commit("c.txt", "three\n", "third");
    developer_push(&pair);
    tag(&pair, &["-f", "v1", &c3]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "commit after moving the held tag").await;
    delete_remote_tag(&pair, "v1");
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(row(&pair, "v1").is_none());
    assert_eq!(svn_last_changed(&pair, "tags/v1"), hand_v1);
    assert_eq!(svn_last_changed(&pair, "tags/other"), hand_other);
    assert!(revisions_touching(&pair, hand_other, "tags").is_empty());

    // Once SVN no longer has the path, a new Git tag of that name is created.
    svn_text(&["rm", "-m", "clear", &svn_url(&pair, "tags/v1")]).unwrap();
    tag(&pair, &["v1", &c3]);
    push_tags(&pair);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_copy(&pair, "v1", mapped(&pair, &c3));
    assert_eq!(svn_last_changed(&pair, "tags/other"), hand_other);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_on_another_branch_is_reported_once_and_not_written() {
    let pair = pair("tags-other-branch").await;
    enable(&pair, None);
    git_cli(&pair.developer, &["checkout", "--quiet", "-b", "side"]);
    let side = pair.developer_commit("side.txt", "side\n", "side work");
    git_cli(&pair.developer, &["push", "--quiet", "origin", "side"]);
    git_cli(&pair.developer, &["checkout", "--quiet", "main"]);
    tag(&pair, &["side-tag", &side]);
    push_tags(&pair);
    let before = svn_youngest(&pair.svn_repo_root);

    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(cycle(&pair).await, (0, 0));
    let held = row(&pair, "side-tag").unwrap();
    assert_eq!(
        (held.state.as_str(), held.reason.as_deref()),
        (state::HELD, Some(reason::COMMIT_NOT_ON_PAIR_BRANCH))
    );
    assert_eq!(audit_count(&pair, "tag_held"), 1, "reported once");
    assert_eq!(svn_youngest(&pair.svn_repo_root), before);
    pair.developer_commit("a.txt", "one\n", "main work");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "main keeps syncing").await;
    assert!(!svn_exists(&pair, "tags/side-tag"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_intent_and_confirmation_never_makes_a_second_copy() {
    let pair = pair("tags-crash").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["after-write", &c1]);
    push_tags(&pair);

    // SVN has the copy; the engine stops before confirming it.
    pair.engine
        .set_tag_sync_test_fault(Some(TagSyncFault::StopAfterWrite));
    sync_to_svn(&pair, 1, "commit, then a stopped tag write").await;
    let written = svn_last_changed(&pair, "tags/after-write");
    let pending = row(&pair, "after-write").unwrap();
    assert_eq!(pending.state, state::PENDING);
    assert!(pending.intent.is_some());
    pair.engine.set_tag_sync_test_fault(None);
    let youngest = svn_youngest(&pair.svn_repo_root);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(
        svn_youngest(&pair.svn_repo_root),
        youngest,
        "no second copy"
    );
    assert_eq!(
        assert_copy(&pair, "after-write", mapped(&pair, &c1)),
        written
    );
    assert_eq!(audit_count(&pair, "tag_created"), 1);

    // The intent is recorded; the engine stops before the SVN write.
    tag(&pair, &["before-write", &c1]);
    push_tags(&pair);
    pair.engine
        .set_tag_sync_test_fault(Some(TagSyncFault::StopAfterIntent));
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(row(&pair, "before-write").unwrap().state, state::PENDING);
    assert!(!svn_exists(&pair, "tags/before-write"));
    pair.engine.set_tag_sync_test_fault(None);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_copy(&pair, "before-write", mapped(&pair, &c1));
    assert_eq!(
        revisions_touching(&pair, youngest, "tags/before-write").len(),
        1
    );

    // The same for a delete: SVN deleted the copy, the engine did not record it.
    delete_remote_tag(&pair, "after-write");
    pair.engine
        .set_tag_sync_test_fault(Some(TagSyncFault::StopAfterWrite));
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(!svn_exists(&pair, "tags/after-write"));
    assert_eq!(row(&pair, "after-write").unwrap().state, state::PENDING);
    pair.engine.set_tag_sync_test_fault(None);
    let youngest = svn_youngest(&pair.svn_repo_root);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(svn_youngest(&pair.svn_repo_root), youngest);
    assert!(row(&pair, "after-write").is_none());
    assert_eq!(audit_count(&pair, "tag_deleted"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tag_names_that_are_not_one_plain_segment_are_held() {
    let pair = pair("tags-names").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    for name in ["release/1.0", "caf\u{e9}", "a@b", "v1.0+build-7_rc"] {
        tag(&pair, &[name, &c1]);
    }
    push_tags(&pair);
    sync_to_svn(&pair, 1, "commit and odd tag names").await;
    let reason_of = |name: &str| row(&pair, name).unwrap().reason;
    assert_eq!(
        reason_of("release/1.0").as_deref(),
        Some(reason::TAG_NAME_NESTED)
    );
    assert_eq!(
        reason_of("caf\u{e9}").as_deref(),
        Some(reason::TAG_NAME_NOT_SVN_SAFE)
    );
    assert_eq!(
        reason_of("a@b").as_deref(),
        Some(reason::TAG_NAME_NOT_SVN_SAFE)
    );
    assert_copy(&pair, "v1.0+build-7_rc", mapped(&pair, &c1));
    assert_eq!(svn_list(&pair, "tags"), vec!["v1.0+build-7_rc".to_string()]);
    assert_eq!(audit_count(&pair, "tag_held"), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_set_tags_path_is_used_and_turning_tag_sync_off_leaves_copies() {
    let pair = pair("tags-off-again").await;
    enable(&pair, Some("releases/tags"));
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["v1", &c1]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "tag into a set path").await;
    let created = svn_last_changed(&pair, "releases/tags/v1");
    let (changed, _) = svn_revision(&pair, created);
    assert!(changed
        .iter()
        .any(|c| c.path == "/releases" && c.action == "A"));
    assert!(changed.iter().any(|c| c.path == "/releases/tags/v1"
        && c.copy_from == Some(("/trunk".into(), mapped(&pair, &c1)))));
    assert!(!svn_exists(&pair, "tags"));

    // Off: the copy and its record stay, whatever Git does with the tag.
    assert!(pair
        .engine
        .db()
        .set_tag_sync_settings(
            &pair.repo_id,
            &TagSyncSettings {
                sync_tags: false,
                svn_tags_path: Some("releases/tags".into()),
            },
        )
        .unwrap());
    delete_remote_tag(&pair, "v1");
    pair.developer_commit("b.txt", "two\n", "second");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "commit with tag sync off").await;
    assert_eq!(svn_last_changed(&pair, "releases/tags/v1"), created);
    assert_eq!(row(&pair, "v1").unwrap().state, state::CREATED);
}

fn last_report(pair: &QualifiedPair) -> reposync_core::tag_sync::TagSyncReport {
    pair.engine
        .last_tag_sync_report()
        .expect("a tag sync pass ran")
}

fn svnmucc(args: &[&str]) {
    let output = Command::new("svnmucc")
        .arg("--non-interactive")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A hook that, once, commits a directory inside the copy about to be
/// replaced or deleted: someone changing it between the check and the write.
fn change_once_before_write(pair: &QualifiedPair) -> reposync_core::tag_sync::BeforeTagWrite {
    let root = pair.svn_repo_root.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::sync::Arc::new(move |path: &str| {
        if done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        svn_text(&[
            "mkdir",
            "-m",
            "by hand meanwhile",
            &format!("{root}/{path}/hand"),
        ])
        .unwrap();
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_steady_cycle_with_many_held_tags_does_no_per_tag_work() {
    const HELD: usize = 40;
    let pair = pair("tags-steady").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    git_cli(&pair.developer, &["checkout", "--quiet", "-b", "side"]);
    let side = pair.developer_commit("side.txt", "side\n", "side work");
    git_cli(&pair.developer, &["push", "--quiet", "origin", "side"]);
    git_cli(&pair.developer, &["checkout", "--quiet", "main"]);
    // HELD hand-made SVN tags in the way, and HELD tags on another branch.
    let trunk = svn_url(&pair, "trunk");
    let hand: Vec<String> = (0..HELD)
        .map(|i| svn_url(&pair, &format!("tags/hand-{i}")))
        .collect();
    let mut actions = vec!["-m", "hand tags", "mkdir"];
    let tags = svn_url(&pair, "tags");
    actions.push(&tags);
    for url in &hand {
        actions.extend(["cp", "HEAD", &trunk, url]);
    }
    svnmucc(&actions);
    for i in 0..HELD {
        tag(&pair, &[&format!("hand-{i}"), &c1]);
        tag(&pair, &[&format!("side-{i}"), &side]);
    }
    tag(&pair, &["ok", &c1]);
    push_tags(&pair);

    sync_to_svn(&pair, 1, "commit beside many tags").await;
    let first = last_report(&pair);
    assert_eq!((first.created, first.held), (1, 2 * HELD), "{first:?}");
    assert_copy(&pair, "ok", mapped(&pair, &c1));
    let held_audits = audit_count(&pair, "tag_held");
    assert_eq!(held_audits, 2 * HELD as i64);

    // The pass after a write looks again, with one SVN listing and one Git
    // reachability question per commit asked about, whatever the tags.
    let youngest = svn_youngest(&pair.svn_repo_root);
    assert_eq!(cycle(&pair).await, (0, 0));
    let looked = last_report(&pair);
    assert_eq!(looked.skipped, None, "{looked:?}");
    assert_eq!(
        (looked.git_commands, looked.svn_commands),
        (4, 2),
        "fetch, listing, two reachability questions; svn info, svn list: {looked:?}"
    );
    assert_eq!(looked.held, 0, "nothing new to report");

    // Nothing changed since: the fetch, one listing and `svn info`, no more.
    for _ in 0..2 {
        assert_eq!(cycle(&pair).await, (0, 0));
        let steady = last_report(&pair);
        assert_eq!(steady.skipped.as_deref(), Some("unchanged"), "{steady:?}");
        assert_eq!(
            (steady.git_commands, steady.svn_commands),
            (2, 1),
            "{steady:?}"
        );
    }
    assert_eq!(svn_youngest(&pair.svn_repo_root), youngest);
    assert_eq!(audit_count(&pair, "tag_held"), held_audits);

    // Anything else in SVN moves the youngest revision: the pass looks
    // again, still at a cost that does not grow with the tags.
    svn_text(&["mkdir", "-m", "elsewhere", &svn_url(&pair, "elsewhere")]).unwrap();
    assert_eq!(cycle(&pair).await, (0, 0));
    let again = last_report(&pair);
    assert_eq!(again.skipped, None, "{again:?}");
    assert_eq!(
        (again.git_commands, again.svn_commands),
        (4, 2),
        "{again:?}"
    );
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(last_report(&pair).skipped.as_deref(), Some("unchanged"));
    assert_eq!(audit_count(&pair, "tag_held"), held_audits);
    for i in [0, HELD - 1] {
        let side_row = row(&pair, &format!("side-{i}")).unwrap();
        assert_eq!(
            side_row.reason.as_deref(),
            Some(reason::COMMIT_NOT_ON_PAIR_BRANCH)
        );
        let hand_row = row(&pair, &format!("hand-{i}")).unwrap();
        assert_eq!(hand_row.reason.as_deref(), Some(reason::TAG_EXISTS_IN_SVN));
    }

    // A moved tag is seen at once.
    let c2 = pair.developer_commit("b.txt", "two\n", "second");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "second").await;
    tag(&pair, &["-f", "ok", &c2]);
    push_tags(&pair);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(last_report(&pair).moved, 1);
    assert_copy(&pair, "ok", mapped(&pair, &c2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tags_path_inside_another_pairs_branch_holds_every_tag() {
    let pair = pair("tags-overlap").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["v1", &c1]);
    push_tags(&pair);
    // Another pair of the same repository syncs `tags` as its branch, with
    // the repository address spelled with a trailing slash.
    let mut other = pair
        .engine
        .db()
        .get_repository(&pair.repo_id)
        .unwrap()
        .unwrap();
    other.id = "tags-as-branch".into();
    other.name = "tags-as-branch".into();
    other.git_repo = "other/tags-as-branch".into();
    other.svn_url = format!("{}/", pair.svn_repo_root);
    other.svn_branch = "tags".into();
    pair.engine.db().insert_repository(&other).unwrap();

    sync_to_svn(&pair, 1, "commit beside an overlapping tags path").await;
    let held = row(&pair, "v1").unwrap();
    assert_eq!(
        (held.state.as_str(), held.reason.as_deref()),
        (state::HELD, Some(reason::TAGS_PATH_OVERLAPS_PAIR))
    );
    assert!(!svn_exists(&pair, "tags"));
    assert_eq!(audit_count(&pair, "tag_held"), 1);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(audit_count(&pair, "tag_held"), 1);
    assert!(!svn_exists(&pair, "tags"));

    // The other pair moves to a branch beside the tags: the tag is copied.
    pair.engine
        .db()
        .conn()
        .execute(
            "UPDATE repositories SET svn_branch = 'branches/other' WHERE id = 'tags-as-branch'",
            [],
        )
        .unwrap();
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_copy(&pair, "v1", mapped(&pair, &c1));
}

#[tokio::test(flavor = "multi_thread")]
async fn svn_refuses_a_move_or_delete_when_the_copy_changed_after_the_check() {
    let pair = pair("tags-race").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["rel", &c1]);
    tag(&pair, &["gone", &c1]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "first").await;
    let rel = assert_copy(&pair, "rel", mapped(&pair, &c1));
    assert_copy(&pair, "gone", mapped(&pair, &c1));

    // Move: someone commits into tags/rel between the check and the write.
    let c2 = pair.developer_commit("a.txt", "two\n", "second");
    developer_push(&pair);
    sync_to_svn(&pair, 1, "second").await;
    tag(&pair, &["-f", "rel", &c2]);
    push_tags(&pair);
    pair.engine
        .set_tag_sync_before_write(Some(change_once_before_write(&pair)));
    assert_eq!(cycle(&pair).await, (0, 0));
    let held = row(&pair, "rel").unwrap();
    assert_eq!(
        (
            held.state.as_str(),
            held.reason.as_deref(),
            held.intent.is_none()
        ),
        (state::HELD, Some(reason::SVN_TAG_CHANGED_OUTSIDE), true)
    );
    assert!(svn_exists(&pair, "tags/rel/hand"), "the hand change stays");
    let touching = revisions_touching(&pair, rel, "tags/rel");
    assert_eq!(touching.len(), 1, "only the hand change: {touching:?}");
    assert_eq!(audit_count(&pair, "tag_moved"), 0);
    // And it stays held: the next pass sees the change itself.
    assert_eq!(cycle(&pair).await, (0, 0));
    assert_eq!(
        row(&pair, "rel").unwrap().reason.as_deref(),
        Some(reason::SVN_TAG_CHANGED_OUTSIDE)
    );
    assert_eq!(revisions_touching(&pair, rel, "tags/rel"), touching);

    // Delete: the same race. The Git tag is gone, so the row goes too.
    let gone = svn_last_changed(&pair, "tags/gone");
    pair.engine
        .set_tag_sync_before_write(Some(change_once_before_write(&pair)));
    delete_remote_tag(&pair, "gone");
    assert_eq!(cycle(&pair).await, (0, 0));
    pair.engine.set_tag_sync_before_write(None);
    assert!(svn_exists(&pair, "tags/gone/hand"));
    assert_eq!(revisions_touching(&pair, gone, "tags/gone").len(), 1);
    assert!(row(&pair, "gone").is_none());
    assert_eq!(audit_count(&pair, "tag_deleted"), 0);
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(svn_exists(&pair, "tags/gone/hand"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_whose_git_tag_is_gone_goes_once_its_copy_is_deleted_or_changed() {
    let pair = pair("tags-rows-go").await;
    enable(&pair, None);
    let c1 = pair.developer_commit("a.txt", "one\n", "first");
    developer_push(&pair);
    tag(&pair, &["remade", &c1]);
    tag(&pair, &["changed", &c1]);
    push_tags(&pair);
    sync_to_svn(&pair, 1, "first").await;
    assert_copy(&pair, "remade", mapped(&pair, &c1));
    assert_copy(&pair, "changed", mapped(&pair, &c1));

    // The delete reaches SVN, the engine stops before recording it, and
    // someone makes tags/remade again by hand before the next cycle.
    delete_remote_tag(&pair, "remade");
    pair.engine
        .set_tag_sync_test_fault(Some(TagSyncFault::StopAfterWrite));
    assert_eq!(cycle(&pair).await, (0, 0));
    pair.engine.set_tag_sync_test_fault(None);
    assert!(!svn_exists(&pair, "tags/remade"));
    svn_text(&[
        "copy",
        "-m",
        "made again by hand",
        &svn_url(&pair, "trunk"),
        &svn_url(&pair, "tags/remade"),
    ])
    .unwrap();
    let remade = svn_last_changed(&pair, "tags/remade");
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(row(&pair, "remade").is_none(), "the delete is confirmed");
    assert_eq!(audit_count(&pair, "tag_deleted"), 1);
    assert_eq!(svn_last_changed(&pair, "tags/remade"), remade);

    // A copy changed by hand whose Git tag is then deleted: reported once,
    // left as it is, and the row goes.
    svn_text(&[
        "mkdir",
        "-m",
        "into the tag",
        &svn_url(&pair, "tags/changed/extra"),
    ])
    .unwrap();
    let changed = svn_last_changed(&pair, "tags/changed");
    let held = audit_count(&pair, "tag_held");
    delete_remote_tag(&pair, "changed");
    assert_eq!(cycle(&pair).await, (0, 0));
    assert!(row(&pair, "changed").is_none());
    assert_eq!(audit_count(&pair, "tag_held"), held + 1);
    assert_eq!(svn_last_changed(&pair, "tags/changed"), changed);

    // Nothing is left to look at: no SVN command beyond `svn info`.
    assert_eq!(cycle(&pair).await, (0, 0));
    let steady = last_report(&pair);
    assert_eq!(steady.skipped.as_deref(), Some("unchanged"), "{steady:?}");
    assert_eq!(steady.svn_commands, 1);
    assert!(pair
        .engine
        .db()
        .pair_tags(&pair.repo_id)
        .unwrap()
        .is_empty());
    assert_eq!(svn_last_changed(&pair, "tags/remade"), remade);
    assert_eq!(svn_last_changed(&pair, "tags/changed"), changed);
}
