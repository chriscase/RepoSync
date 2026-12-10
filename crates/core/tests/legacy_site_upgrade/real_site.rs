//! What a site that ran for years holds: ordinary file names, attribute
//! files, links, SVN properties, merges between branches, empty directories
//! and executable files the old bridge carried without their bit. Each is
//! verified, upgraded and then synced by the current engine in both
//! directions, or refused under a name with the paths it is about.

use std::path::Path;

use super::*;

fn write(root: &Path, file: &str, body: &str) {
    let target = root.join(file);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, body).unwrap();
}

fn svn(wc: &Path, args: &[&str]) {
    run("svn", Some(wc), args);
}

/// Put every new file of the working copy under version control.
fn svn_add_all(wc: &Path) {
    svn(wc, &["add", "-q", "--force", "."]);
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Trunk and one branch pair, with work from both sides already synced.
fn trunk_and_branch() -> Site {
    let mut site = Site::new();
    site.import_trunk(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
    site.create_branch_pair("main", "rel");
    for name in ["main", "rel"] {
        site.svn_commit(name, &format!("{name}-svn.txt"), "company\n");
        site.git_commit(name, &format!("{name}-git.txt"), "team\n");
        site.legacy_cycle(name);
    }
    site
}

/// Preview, review, apply and start: the whole upgrade of a site whose
/// every pair verifies.
async fn upgrade(site: &Site) -> (VerifiedSite, Database) {
    site.pause_all();
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();
    let verified = preview(site).await.unwrap();
    untouched(site, &before);
    let digest = reviewed(site, &verified);
    let enrolled = apply(site, verified.reviewed_svn_floor(), &digest)
        .await
        .unwrap();
    assert_eq!(enrolled, site.pairs.len());
    let db = start_upgraded(site);
    (verified, db)
}

async fn cycle(engine: &SyncEngine) -> (usize, usize) {
    cycle_counts(engine.run_sync_cycle().await)
}

fn status(site: &Site, name: &str) -> String {
    site.conn()
        .query_row(
            "SELECT sync_status FROM repositories WHERE id=?1",
            [&site.pair(name).id],
            |r| r.get(0),
        )
        .unwrap()
}

/// Both sides hold the same files with the same stored bytes, and the pair
/// is idle with nothing left to carry.
async fn settled(site: &Site, engine: &SyncEngine, name: &str) {
    assert_eq!(cycle(engine).await, (0, 0), "{name}");
    let [svn, git] = site.sides(name);
    assert_eq!(svn, git, "{name}");
    assert_eq!(status(site, name), "idle", "{name}");
}

/// Move the stored cursors over work the old bridge never synced, as a
/// bridge that skipped it would have left them.
fn skip_cursors(site: &Site, name: &str) {
    let pair = site.pair(name);
    let conn = site.conn();
    conn.execute(
        "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3 WHERE id=?1",
        rusqlite::params![pair.id, site.youngest(), site.git_tip(name)],
    )
    .unwrap();
    conn.execute(
        "UPDATE kv_state SET value=?2 WHERE key='last_svn_rev_'||?1",
        rusqlite::params![pair.id, site.youngest().to_string()],
    )
    .unwrap();
}

fn report<'a>(
    site: &Site,
    verified: &'a VerifiedSite,
    name: &str,
) -> &'a reposync_core::legacy_site_recovery::SitePairReport {
    let id = &site.pair(name).id;
    verified
        .reports()
        .iter()
        .find(|r| &r.repo_id == id)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_names_attribute_files_and_links_are_compared_as_bytes_and_sync_after_upgrade() {
    let site = trunk_and_branch();
    // Names a company uses, an attributes file with a rule, an ignore file
    // and a link, from SVN.
    site.svn_work("main", "company files", |wc| {
        write(wc, "Release Notes.txt", "notes\n");
        write(wc, "c++.txt", "plus\n");
        write(wc, "a@b.txt", "at\n");
        write(wc, "naïve é.txt", "accents\n");
        write(wc, "docs/read me/x y.txt", "nested\n");
        write(wc, ".gitattributes", "* text=auto\n");
        write(wc, ".gitignore", "*.log\n");
        std::os::unix::fs::symlink("Release Notes.txt", wc.join("current")).unwrap();
        svn_add_all(wc);
    });
    site.legacy_cycle("main");
    // And the same kinds of names from Git.
    site.git_work("main", "team files", |clone| {
        write(clone, "team notes+.txt", "team\n");
        write(clone, "dir with space/b@c.txt", "team at\n");
        write(clone, "grüße.txt", "team accents\n");
    });
    site.legacy_cycle("main");
    let [svn, git] = site.sides("main");
    assert_eq!(svn, git);

    let (verified, _db) = upgrade(&site).await;
    let proof = verified_proof(&site, &verified, "main");
    assert!(proof.executable_only.is_empty() && proof.svn_only_directories.is_empty());
    assert_eq!(
        proof.svn_properties.keys().collect::<Vec<_>>(),
        ["svn:special"]
    );

    // One more change of these files from each side.
    let main = engine(&site, &site.pair("main").id);
    assert_eq!(cycle(&main).await, (0, 0));
    site.svn_work("main", "company edits", |wc| {
        write(wc, "Release Notes.txt", "notes, second edition\n");
        write(wc, "a@b.txt", "at, again\n");
        write(wc, "naïve é.txt", "more accents\n");
        write(wc, ".gitattributes", "* text=auto\n*.bin binary\n");
        write(wc, "docs/read me/new file @ 2.txt", "new\n");
        std::fs::remove_file(wc.join("current")).unwrap();
        std::os::unix::fs::symlink("c++.txt", wc.join("current")).unwrap();
        svn_add_all(wc);
    });
    assert_eq!(cycle(&main).await, (1, 0));
    site.git_work("main", "team edits", |clone| {
        write(clone, "c++.txt", "plus plus\n");
        write(clone, "grüße.txt", "team, again\n");
        write(clone, "dir with space/b@c.txt", "team at, again\n");
        write(clone, "new dir/ü@1 +.txt", "team new\n");
        write(clone, ".gitignore", "*.log\n*.tmp\n");
    });
    assert_eq!(cycle(&main).await, (0, 1));
    settled(&site, &main, "main").await;
    let [svn, _] = site.sides("main");
    assert_eq!(svn["current"], b"c++.txt");
    assert_eq!(svn["new dir/ü@1 +.txt"], b"team new\n");
    assert_eq!(svn["docs/read me/new file @ 2.txt"], b"new\n");
    assert_eq!(svn[".gitattributes"], b"* text=auto\n*.bin binary\n");
    // The untouched branch pair resumes as before.
    syncs_both_ways_without_replay(&site, "rel", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn svn_properties_stay_in_svn_and_a_later_svn_merge_syncs_after_upgrade() {
    let site = trunk_and_branch();
    // The branch carries what years of SVN use leave: an ignore list, a
    // line-ending rule, a keyword file and the record of a merge from trunk.
    site.svn_work("rel", "company properties", |wc| {
        write(wc, "k.txt", "$Id$\nline\n");
        svn_add_all(wc);
        svn(wc, &["propset", "-q", "svn:keywords", "Id", "k.txt"]);
        svn(wc, &["propset", "-q", "svn:eol-style", "native", "a.txt"]);
        svn(wc, &["propset", "-q", "svn:ignore", "*.o", "."]);
    });
    site.legacy_cycle("rel");
    site.svn_commit("main", "m1.txt", "trunk work one\n");
    site.legacy_cycle("main");
    site.svn_work("rel", "merge trunk into the branch", |wc| {
        svn(wc, &["merge", "-q", "^/trunk"]);
    });
    site.legacy_cycle("rel");
    site.git_commit("rel", "t.txt", "team\n");
    site.legacy_cycle("rel");
    let [svn_side, git_side] = site.sides("rel");
    assert_eq!(svn_side, git_side);
    assert_eq!(git_side["k.txt"], b"$Id$\nline\n");
    assert_eq!(git_side["m1.txt"], b"trunk work one\n");

    let (verified, _db) = upgrade(&site).await;
    let proof = verified_proof(&site, &verified, "rel");
    assert_eq!(
        proof.svn_properties.keys().collect::<Vec<_>>(),
        [
            "svn:eol-style",
            "svn:ignore",
            "svn:keywords",
            "svn:mergeinfo"
        ]
    );

    let (main, rel) = (
        engine(&site, &site.pair("main").id),
        engine(&site, &site.pair("rel").id),
    );
    assert_eq!(cycle(&main).await, (0, 0));
    assert_eq!(cycle(&rel).await, (0, 0));
    // The keyword file and the line-ending file change from each side.
    site.svn_work("rel", "company edits", |wc| {
        write(wc, "k.txt", "$Id$\nline, company\n");
        write(wc, "a.txt", "one\ncompany\n");
    });
    assert_eq!(cycle(&rel).await, (1, 0));
    site.git_work("rel", "team edits", |clone| {
        write(clone, "k.txt", "$Id$\nline, company and team\n");
        write(clone, "a.txt", "one\ncompany\nteam\n");
    });
    assert_eq!(cycle(&rel).await, (0, 1));
    settled(&site, &rel, "rel").await;
    // A later merge in SVN changes files and svn:mergeinfo together.
    site.svn_commit("main", "m2.txt", "trunk work two\n");
    assert_eq!(cycle(&main).await, (1, 0));
    let merged = |site: &Site| {
        run(
            "svn",
            None,
            &["propget", "svn:mergeinfo", &site.branch_url("branches/rel")],
        )
    };
    let before = merged(&site);
    site.svn_work("rel", "merge trunk again", |wc| {
        svn(wc, &["merge", "-q", "^/trunk"]);
    });
    assert_ne!(merged(&site), before);
    assert_eq!(cycle(&rel).await, (1, 0));
    settled(&site, &rel, "rel").await;
    let [_, git_side] = site.sides("rel");
    assert_eq!(git_side["m2.txt"], b"trunk work two\n");
    // A merge that only records itself changes svn:mergeinfo and no file.
    site.svn_commit("main", "m3.txt", "trunk work three\n");
    assert_eq!(cycle(&main).await, (1, 0));
    let tip = site.git_tip("rel");
    let before = merged(&site);
    site.svn_work("rel", "record a merge", |wc| {
        svn(wc, &["merge", "-q", "--record-only", "^/trunk"]);
    });
    assert_ne!(merged(&site), before);
    rel.run_sync_cycle().await.unwrap();
    assert_eq!(site.git_tip("rel"), tip);
    settled(&site, &rel, "rel").await;
    settled(&site, &main, "main").await;
    // And the properties are where they were.
    let wc = &site.pair("rel").wc;
    svn(wc, &["update", "-q"]);
    assert_eq!(
        run("svn", Some(wc), &["propget", "svn:keywords", "k.txt"]),
        "Id"
    );
    assert_eq!(
        run("svn", Some(wc), &["propget", "svn:eol-style", "a.txt"]),
        "native"
    );
    assert_eq!(run("svn", Some(wc), &["propget", "svn:ignore", "."]), "*.o");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_executable_on_one_side_only_keeps_its_bit_and_its_content_syncs_after_upgrade() {
    let mut site = trunk_and_branch();
    site.create_branch_pair("main", "advice");
    // A team commit adds a script. The old bridge carried its bytes and
    // never set svn:executable.
    for name in ["rel", "advice"] {
        site.git_work(name, "team script", |clone| {
            write(clone, "run.sh", "#!/bin/sh\necho one\n");
            set_executable(&clone.join("run.sh"));
        });
        site.legacy_cycle(name);
    }
    // The company marks a file executable. The old bridge saw a property
    // change and no content.
    site.svn_work("rel", "company marks a tool", |wc| {
        svn(wc, &["propset", "-q", "svn:executable", "*", "a.txt"]);
    });
    site.legacy_cycle("rel");
    site.svn_commit("rel", "later.txt", "company later\n");
    site.legacy_cycle("rel");
    let [svn_side, git_side] = site.sides("rel");
    assert_eq!(svn_side, git_side);
    let differing = |site: &Site| {
        site.executables("rel")
            .map(|side| side.into_iter().collect::<Vec<_>>())
    };
    assert_eq!(differing(&site), [vec!["a.txt"], vec!["run.sh"]]);

    // On `advice` the newest Git commit is the one that added the script.
    // The receipt for that commit would have to say SVN holds the bit.
    site.pause_all();
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();
    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "advice"),
        Some(SiteRefusal::ExecutableBitDiffers)
    );
    assert_eq!(
        report(&site, &verified, "advice").refused_paths.sample,
        ["executable in Git only: run.sh"]
    );
    assert_eq!(refusal(&site, &verified, "rel"), None);
    // The documented way out: set the property in SVN and let the old
    // service see that revision.
    site.svn_work("advice", "mark the script executable", |wc| {
        svn(wc, &["propset", "-q", "svn:executable", "*", "run.sh"]);
    });
    site.legacy_cycle("advice");

    let (verified, _db) = upgrade(&site).await;
    assert!(verified_proof(&site, &verified, "advice")
        .executable_only
        .is_empty());
    let proof = verified_proof(&site, &verified, "rel");
    assert_eq!(
        proof.executable_only.sample,
        [
            "executable in SVN only: a.txt",
            "executable in Git only: run.sh"
        ]
    );

    let rel = engine(&site, &site.pair("rel").id);
    assert_eq!(cycle(&rel).await, (0, 0));
    assert_eq!(differing(&site), [vec!["a.txt"], vec!["run.sh"]]);
    // An edit of the content from SVN leaves each bit where it is.
    site.svn_work("rel", "company edits both", |wc| {
        write(wc, "run.sh", "#!/bin/sh\necho two\n");
        write(wc, "a.txt", "one\ncompany\n");
    });
    assert_eq!(cycle(&rel).await, (1, 0));
    assert_eq!(differing(&site), [vec!["a.txt"], vec!["run.sh"]]);
    // And so does an edit from Git.
    site.git_work("rel", "team edits both", |clone| {
        write(clone, "run.sh", "#!/bin/sh\necho three\n");
        write(clone, "a.txt", "one\ncompany\nteam\n");
    });
    assert_eq!(cycle(&rel).await, (0, 1));
    settled(&site, &rel, "rel").await;
    assert_eq!(differing(&site), [vec!["a.txt"], vec!["run.sh"]]);
    let [svn_side, _] = site.sides("rel");
    assert_eq!(svn_side["run.sh"], b"#!/bin/sh\necho three\n");
    assert_eq!(svn_side["a.txt"], b"one\ncompany\nteam\n");
    // A change that decides the bit is carried: the company sets it on the
    // script, and the team sets it on the tool.
    site.svn_work("rel", "company marks the script", |wc| {
        svn(wc, &["propset", "-q", "svn:executable", "*", "run.sh"]);
    });
    rel.run_sync_cycle().await.unwrap();
    site.git_work("rel", "team marks the tool", |clone| {
        set_executable(&clone.join("a.txt"));
    });
    rel.run_sync_cycle().await.unwrap();
    settled(&site, &rel, "rel").await;
    assert_eq!(
        differing(&site),
        [vec!["a.txt", "run.sh"], vec!["a.txt", "run.sh"]]
    );
    syncs_both_ways_without_replay(&site, "advice", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directories_without_files_exist_in_svn_only_and_sync_goes_on_around_them() {
    let site = trunk_and_branch();
    let branch = site.branch_url("branches/rel");
    // One directory made empty, one emptied by a deletion, one nested.
    run(
        "svn",
        None,
        &[
            "mkdir",
            "-q",
            "--parents",
            "-m",
            "directories",
            &format!("{branch}/kept"),
            &format!("{branch}/outer/inner"),
        ],
    );
    site.legacy_cycle("rel");
    site.svn_work("rel", "a file in a new directory", |wc| {
        write(wc, "emptied/f.txt", "short lived\n");
        svn_add_all(wc);
    });
    site.legacy_cycle("rel");
    site.svn_work("rel", "and gone again", |wc| {
        svn(wc, &["rm", "-q", "emptied/f.txt"]);
    });
    site.legacy_cycle("rel");
    let [svn_side, git_side] = site.sides("rel");
    assert_eq!(svn_side, git_side);

    let (verified, _db) = upgrade(&site).await;
    assert_eq!(
        verified_proof(&site, &verified, "rel")
            .svn_only_directories
            .sample,
        ["emptied", "kept", "outer"]
    );
    let rel = engine(&site, &site.pair("rel").id);
    assert_eq!(cycle(&rel).await, (0, 0));
    // Git puts a file into one of them, SVN into another.
    site.git_work("rel", "team file in an SVN directory", |clone| {
        write(clone, "kept/in.txt", "team\n");
        write(clone, "outer/inner/deep.txt", "team deep\n");
    });
    assert_eq!(cycle(&rel).await, (0, 1));
    site.svn_work("rel", "company file in the emptied directory", |wc| {
        write(wc, "emptied/again.txt", "company\n");
        svn_add_all(wc);
    });
    assert_eq!(cycle(&rel).await, (1, 0));
    // One more empty directory after the upgrade changes nothing in Git.
    let tip = site.git_tip("rel");
    run(
        "svn",
        None,
        &["mkdir", "-q", "-m", "another", &format!("{branch}/later")],
    );
    rel.run_sync_cycle().await.unwrap();
    assert_eq!(site.git_tip("rel"), tip);
    settled(&site, &rel, "rel").await;
    let [svn_side, _] = site.sides("rel");
    assert_eq!(svn_side["kept/in.txt"], b"team\n");
    assert_eq!(svn_side["outer/inner/deep.txt"], b"team deep\n");
    assert_eq!(svn_side["emptied/again.txt"], b"company\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_forward_between_a_branch_and_its_parent_leaves_the_fork_where_it_was() {
    let mut site = trunk_and_branch();
    // A branch with no work of its own is fast-forwarded to trunk in Git,
    // and the company merges trunk into it in SVN.
    site.create_branch_pair("main", "forward");
    let fork = site.git_tip("forward");
    site.svn_commit("main", "m1.txt", "trunk work\n");
    site.legacy_cycle("main");
    site.git_commit("main", "m2.txt", "trunk team work\n");
    site.legacy_cycle("main");
    let clone = &site.pair("main").clone;
    run(
        "git",
        Some(clone),
        &["pull", "-q", "--ff-only", "origin", "main"],
    );
    run(
        "git",
        Some(clone),
        &["push", "-q", "origin", "main:forward"],
    );
    assert_eq!(site.git_tip("forward"), site.git_tip("main"));
    site.svn_work("forward", "merge trunk", |wc| {
        svn(wc, &["merge", "-q", "^/trunk"]);
    });
    site.legacy_cycle("forward");
    let [svn_side, git_side] = site.sides("forward");
    assert_eq!(svn_side, git_side);

    // The other way round: a branch with work from both sides, and trunk,
    // unchanged since, is fast-forwarded to it. The company merges the
    // branch into trunk in SVN.
    site.create_branch_pair("main", "back");
    let back_fork = site.git_tip("back");
    site.svn_commit("back", "k1.txt", "branch work\n");
    site.legacy_cycle("back");
    site.git_commit("back", "k2.txt", "branch team work\n");
    site.legacy_cycle("back");
    let clone = &site.pair("back").clone;
    run(
        "git",
        Some(clone),
        &["pull", "-q", "--ff-only", "origin", "back"],
    );
    run("git", Some(clone), &["push", "-q", "origin", "back:main"]);
    assert_eq!(site.git_tip("back"), site.git_tip("main"));
    site.svn_work("main", "merge the branch", |wc| {
        svn(wc, &["merge", "-q", "^/branches/back"]);
    });
    site.legacy_cycle("main");
    let [svn_side, git_side] = site.sides("main");
    assert_eq!(svn_side, git_side);

    let (verified, _db) = upgrade(&site).await;
    let forward = verified_proof(&site, &verified, "forward");
    assert_eq!(forward.fork_git_sha.as_deref(), Some(fork.as_str()));
    // Trunk's two commits are trunk's history, not commits nobody carried.
    assert_eq!(
        (
            forward.git_commits.shared_with_parent,
            forward.git_commits.content_only
        ),
        (2, 0)
    );
    let back = verified_proof(&site, &verified, "back");
    assert_eq!(back.fork_git_sha.as_deref(), Some(back_fork.as_str()));
    assert_eq!((back.git_commits.emitted, back.git_commits.applied), (1, 1));

    for name in ["forward", "back", "main"] {
        syncs_both_ways_without_replay(&site, name, 0).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_content_refusal_names_its_class_and_its_paths() {
    let site = Site::six_pairs();
    // Paths on one side only and changed content, more than a report lists.
    site.svn_work("feature-y", "company work the bridge skipped", |wc| {
        write(wc, "a.txt", "diverged\n");
        for n in 0..25 {
            write(wc, &format!("only-{n:02}.txt"), "company\n");
        }
        svn_add_all(wc);
    });
    site.git_work("feature-y", "team work the bridge skipped", |clone| {
        write(clone, "git only.txt", "team\n");
    });
    skip_cursors(&site, "feature-y");
    // A link in SVN where Git holds a file with the link's target as text.
    site.svn_work("release-2", "company link", |wc| {
        std::os::unix::fs::symlink("a.txt", wc.join("lnk")).unwrap();
        svn_add_all(wc);
    });
    site.git_work("release-2", "team file", |clone| {
        write(clone, "lnk", "a.txt");
    });
    skip_cursors(&site, "release-2");
    // A keyword file whose Git copy holds the expanded keyword. SVN stores
    // the keyword unexpanded, and the engine compares what SVN stores.
    site.svn_work("feature-x", "keyword file", |wc| {
        write(wc, "k.txt", "$Id$\n");
        svn_add_all(wc);
        svn(wc, &["propset", "-q", "svn:keywords", "Id", "k.txt"]);
    });
    site.legacy_cycle("feature-x");
    site.git_commit(
        "feature-x",
        "k.txt",
        "$Id: k.txt 12 2020-01-01 00:00:00Z dev $\n",
    );
    site.legacy_cycle("feature-x");
    // A submodule entry in Git.
    let clone = &site.pair("release-1").clone;
    let tip = site.git_tip("release-1");
    run(
        "git",
        Some(clone),
        &["pull", "-q", "--ff-only", "origin", "release-1"],
    );
    run(
        "git",
        Some(clone),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{tip},vendor/lib"),
        ],
    );
    run(
        "git",
        Some(clone),
        &["commit", "-q", "-m", "team submodule"],
    );
    run("git", Some(clone), &["push", "-q", "origin", "release-1"]);
    skip_cursors(&site, "release-1");
    site.pause_all();
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();

    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "feature-y"),
        Some(SiteRefusal::ContentDiffers)
    );
    let paths = &report(&site, &verified, "feature-y").refused_paths;
    assert_eq!((paths.total, paths.sample.len()), (27, 20));
    assert_eq!(
        paths.sample[..3],
        [
            "content differs: a.txt",
            "only in Git: git only.txt",
            "only in SVN: only-00.txt"
        ]
    );
    assert_eq!(
        refusal(&site, &verified, "release-2"),
        Some(SiteRefusal::ContentDiffers)
    );
    assert_eq!(
        report(&site, &verified, "release-2").refused_paths.sample,
        ["a link in SVN and a file in Git: lnk"]
    );
    assert_eq!(
        refusal(&site, &verified, "feature-x"),
        Some(SiteRefusal::ContentDiffers)
    );
    assert_eq!(
        report(&site, &verified, "feature-x").refused_paths.sample,
        ["keyword expanded in Git: k.txt"]
    );
    assert_eq!(
        refusal(&site, &verified, "release-1"),
        Some(SiteRefusal::GitEntryUnsupported)
    );
    assert_eq!(
        report(&site, &verified, "release-1").refused_paths.sample,
        ["vendor/lib"]
    );
    assert_eq!(refusal(&site, &verified, "main"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handled_commit_records_in_the_old_database_are_refused_at_preview_by_name() {
    let site = Site::six_pairs();
    let id = site.pair("release-1").id.clone();
    for key in [
        format!("handled_git_baseline_{id}"),
        format!("handled_git_no_target_{id}_{}", "0".repeat(40)),
        format!("handled_svn_no_target_{id}_7"),
    ] {
        let conn = site.conn();
        conn.execute(
            "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,'x',datetime('now'))",
            [&key],
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(site.db_path()).unwrap();
        let verified = preview(&site).await.unwrap();
        untouched(&site, &before);
        // No token is printed for a site apply would then refuse.
        assert_eq!(verified.review_sha256(), None, "{key}");
        assert_eq!(
            refusal(&site, &verified, "release-1"),
            Some(SiteRefusal::HandledStatePresent),
            "{key}"
        );
        assert_eq!(refusal(&site, &verified, "main"), None, "{key}");
        site.conn()
            .execute("DELETE FROM kv_state WHERE key=?1", [&key])
            .unwrap();
    }
    assert!(preview(&site).await.unwrap().review_sha256().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn externals_and_names_the_engine_does_not_write_are_refused_until_they_are_removed() {
    let site = trunk_and_branch();
    // A name the current engine refuses to write, carried by the old bridge.
    site.svn_work("main", "company file with a colon", |wc| {
        write(wc, "notes/a:b.txt", "colon\n");
        svn_add_all(wc);
    });
    site.legacy_cycle("main");
    // External definitions on the branch and on a directory with a space.
    site.svn_work("rel", "company externals", |wc| {
        write(wc, "third party/readme.txt", "vendor\n");
        svn_add_all(wc);
        svn(
            wc,
            &["propset", "-q", "svn:externals", "^/trunk vendor", "."],
        );
        svn(
            wc,
            &[
                "propset",
                "-q",
                "svn:externals",
                "^/trunk lib",
                "third party",
            ],
        );
    });
    site.legacy_cycle("rel");
    site.pause_all();
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();
    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    assert_eq!(verified.review_sha256(), None);
    assert_eq!(
        refusal(&site, &verified, "main"),
        Some(SiteRefusal::PathNameUnsupported)
    );
    assert_eq!(
        report(&site, &verified, "main").refused_paths.sample,
        ["notes/a:b.txt"]
    );
    assert_eq!(
        refusal(&site, &verified, "rel"),
        Some(SiteRefusal::SvnExternalsPresent)
    );
    assert_eq!(
        report(&site, &verified, "rel").refused_paths.sample,
        [".", "third party"]
    );

    // The documented way out of each, through the old service.
    site.svn_work("main", "rename the file", |wc| {
        svn(wc, &["mv", "-q", "notes/a:b.txt@", "notes/a-b.txt"]);
    });
    site.legacy_cycle("main");
    site.svn_work("rel", "drop the externals", |wc| {
        svn(wc, &["propdel", "-q", "svn:externals", "."]);
        svn(wc, &["propdel", "-q", "svn:externals", "third party"]);
    });
    site.legacy_cycle("rel");
    let (_verified, _db) = upgrade(&site).await;
    for name in ["main", "rel"] {
        syncs_both_ways_without_replay(&site, name, 0).await;
    }
    let [_, git] = site.sides("main");
    assert_eq!(git["notes/a-b.txt"], b"colon\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_with_lfs_configured_is_compared_blob_against_stored_bytes() {
    let mut site = trunk_and_branch();
    site.create_branch_pair("main", "pointers");
    site.conn()
        .execute("UPDATE repositories SET lfs_threshold_mb=5", [])
        .unwrap();
    // Git holds an LFS pointer and its attributes line where SVN holds the file.
    site.svn_work("pointers", "company binary", |wc| {
        write(wc, "big.bin", "the bytes themselves\n");
        svn_add_all(wc);
    });
    site.git_work("pointers", "team pointer", |clone| {
        write(
            clone,
            "big.bin",
            "version https://git-lfs.github.com/spec/v1\noid sha256:98ea6e4f216f2fb4b69fff9b3a44842c38686ca685f3f55dc48c5d3fb1107be4\nsize 21\n",
        );
        write(
            clone,
            ".gitattributes",
            "big.bin filter=lfs diff=lfs merge=lfs -text\n",
        );
    });
    skip_cursors(&site, "pointers");
    site.pause_all();
    site.refresh_mirror();
    let verified = preview(&site).await.unwrap();
    assert_eq!(
        refusal(&site, &verified, "pointers"),
        Some(SiteRefusal::ContentDiffers)
    );
    assert_eq!(
        report(&site, &verified, "pointers").refused_paths.sample,
        ["only in Git: .gitattributes", "content differs: big.bin"]
    );
    // A pair that has the setting and never stored a file through LFS is
    // equal on both sides. Without the refused pair the site upgrades.
    assert_eq!(refusal(&site, &verified, "main"), None);
    assert_eq!(refusal(&site, &verified, "rel"), None);
    let id = site.pair("pointers").id.clone();
    site.conn()
        .execute("DELETE FROM repositories WHERE id=?1", [&id])
        .unwrap();
    site.pairs.retain(|pair| pair.id != id);
    let (_verified, _db) = upgrade(&site).await;
    for name in ["main", "rel"] {
        syncs_both_ways_without_replay(&site, name, 0).await;
    }
}

/// A company commit to the history working copy of a trunk not yet imported.
fn history_commit(wc: &Path, message: &str, change: impl FnOnce(&Path)) {
    change(wc);
    svn_add_all(wc);
    svn(wc, &["commit", "-q", "-m", message]);
    svn(wc, &["update", "-q"]);
}

/// Trunk as a company had it for years before the bridge: ordinary names,
/// properties, an empty directory and a keyword file, all in revisions the
/// old full import then imported one by one.
fn trunk_with_years_of_history() -> Site {
    let mut site = Site::new();
    site.import_trunk_history(|wc| {
        history_commit(wc, "names", |wc| {
            write(wc, "Release Notes.txt", "notes\n");
            write(wc, "c++.txt", "plus\n");
            write(wc, "grüße.txt", "accents\n");
            write(wc, "docs/read me/x y.txt", "nested\n");
            write(wc, "a.txt", "one\n");
        });
        history_commit(wc, "properties", |wc| {
            write(wc, "unix.txt", "line one\nline two\n");
            write(wc, "plain.txt", "no keyword text here\n");
            svn_add_all(wc);
            svn(wc, &["propset", "-q", "svn:ignore", "*.o\nbuild", "."]);
            svn(
                wc,
                &["propset", "-q", "svn:eol-style", "native", "unix.txt"],
            );
            svn(wc, &["propset", "-q", "svn:keywords", "Id", "plain.txt"]);
            svn(
                wc,
                &["propset", "-q", "svn:mergeinfo", "/branches/old:1", "."],
            );
            svn(
                wc,
                &["propset", "-q", "svn:mime-type", "text/plain", "a.txt"],
            );
            let rule = "*.png = svn:mime-type=image/png";
            svn(wc, &["propset", "-q", "svn:auto-props", rule, "."]);
        });
        history_commit(wc, "an empty directory", |wc| {
            svn(wc, &["mkdir", "-q", "--parents", "empty/inner"]);
        });
        history_commit(wc, "a keyword file", |wc| {
            write(wc, "src/ver.txt", "$Id$\n$Rev$ of the build\nbody\n");
            svn_add_all(wc);
            svn(
                wc,
                &["propset", "-q", "svn:keywords", "Id Rev", "src/ver.txt"],
            );
        });
        history_commit(wc, "later work", |wc| {
            write(wc, "a.txt", "two\n");
            svn(wc, &["mv", "-q", "c++.txt", "c++ old.txt"]);
        });
    });
    // A rule for the whole repository, set on its root after the import.
    run(
        "svnmucc",
        None,
        &[
            "-m",
            "site rules",
            "propset",
            "svn:auto-props",
            "*.sh = svn:executable\n*.c = svn:eol-style=native;svn:keywords=Id",
            &site.svn_root,
        ],
    );
    site
}

fn pruned_import_records(site: &Site) -> (i64, i64) {
    let id = &site.pair("main").id;
    site.conn()
        .query_row(
            "SELECT (SELECT count(*) FROM commit_map WHERE repo_id=?1),
                (SELECT count(*) FROM sync_records r JOIN commit_map m
                    ON m.repo_id=r.repo_id AND m.svn_rev=r.svn_rev WHERE r.repo_id=?1)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

const PAIRS: [&str; 5] = ["main", "rel-a", "rel-b", "fix-a", "ff"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trunk_imported_from_years_of_ordinary_history_upgrades_with_its_branches() {
    let mut site = trunk_with_years_of_history();
    // The import wrote the keyword file as `svn export` gives it.
    let [svn_side, git_side] = site.sides("main");
    assert_eq!(svn_side["src/ver.txt"], b"$Id$\n$Rev$ of the build\nbody\n");
    let imported = String::from_utf8(git_side["src/ver.txt"].clone()).unwrap();
    assert!(
        imported.starts_with("$Id: ver.txt 5 ") && imported.contains("\n$Rev: 5 $ of the build\n"),
        "{imported}"
    );
    // Years of syncing, with branches copied from trunk and from a branch.
    site.svn_commit("main", "b.txt", "company\n");
    site.git_commit("main", "team.txt", "team\n");
    site.legacy_cycle("main");
    for (parent, name) in [("main", "rel-a"), ("main", "rel-b"), ("rel-a", "fix-a")] {
        site.create_branch_pair(parent, name);
        site.svn_commit(name, &format!("{name}-svn.txt"), "company branch\n");
        site.git_commit(name, &format!("{name}-git.txt"), "team branch\n");
        site.legacy_cycle(name);
        site.svn_commit("main", "b.txt", &format!("after {name}\n"));
        site.legacy_cycle("main");
    }
    // One more branch, with no work of its own, is fast-forwarded to trunk
    // in Git while the company merges trunk into it in SVN. Its fork stays
    // the commit it was created from, behind newer commits it shares with
    // trunk.
    site.create_branch_pair("main", "ff");
    let ff_fork = site.git_tip("ff");
    site.svn_commit("main", "m1.txt", "trunk work\n");
    site.legacy_cycle("main");
    let clone = &site.pair("main").clone;
    run(
        "git",
        Some(clone),
        &["pull", "-q", "--ff-only", "origin", "main"],
    );
    run("git", Some(clone), &["push", "-q", "origin", "main:ff"]);
    site.svn_work("ff", "merge trunk", |wc| {
        svn(wc, &["merge", "-q", "^/trunk"]);
    });
    site.legacy_cycle("ff");
    // The old service deleted every sync record of that time. The import's
    // mappings stay: one for each of the six imported revisions.
    site.age(120);
    assert!(site.legacy_maintenance() > 0);
    assert_eq!(pruned_import_records(&site), (6, 0));
    site.svn_commit("main", "recent.txt", "company recent\n");
    site.legacy_cycle("main");
    site.pause_all();
    site.refresh_mirror();

    // Names, properties and the empty directory of the imported history
    // refuse nothing. The one thing that differs is named with its path, on
    // trunk and on every branch that was copied while Git held it so.
    let before = std::fs::read(site.db_path()).unwrap();
    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    assert_eq!(verified.review_sha256(), None);
    for name in PAIRS {
        assert_eq!(
            refusal(&site, &verified, name),
            Some(SiteRefusal::ContentDiffers),
            "{name}"
        );
        assert_eq!(
            refused_paths(&site, &verified, name),
            ["keyword expanded in Git: src/ver.txt"],
            "{name}"
        );
    }

    // The remedy: on each branch one team commit that puts the stored form,
    // and one cycle of the old service, which finds nothing to commit to SVN
    // and moves on.
    for name in PAIRS {
        let revisions = site.youngest();
        site.git_work(name, "keywords as SVN stores them", |clone| {
            write(clone, "src/ver.txt", "$Id$\n$Rev$ of the build\nbody\n");
        });
        site.legacy_cycle(name);
        assert_eq!(site.youngest(), revisions, "{name}");
    }
    let (verified, _db) = upgrade(&site).await;
    for name in PAIRS {
        let proof = verified_proof(&site, &verified, name);
        // What the comparison accepted is shown.
        for property in [
            "svn:ignore",
            "svn:eol-style",
            "svn:keywords",
            "svn:mergeinfo",
            "svn:mime-type",
        ] {
            assert!(
                proof.svn_properties.contains_key(property),
                "{name} {property}"
            );
        }
        assert_eq!(proof.svn_properties["svn:keywords"], 2, "{name}");
        assert_eq!(proof.svn_only_directories.sample, ["empty"], "{name}");
        // The rules SVN applies to a new file, on the root and on the branch.
        let branch = &site.pair(name).svn_branch;
        assert_eq!(
            proof.svn_auto_props.sample,
            [
                "/: *.c = svn:eol-style=native;svn:keywords=Id".to_owned(),
                "/: *.sh = svn:executable".to_owned(),
                format!("/{branch}: *.png = svn:mime-type=image/png"),
            ],
            "{name}"
        );
        // The fork of a copied branch is an old commit and still holds the
        // expanded form. The tip does not.
        let expected: &[&str] = if name == "main" {
            &[]
        } else {
            &["src/ver.txt"]
        };
        assert_eq!(proof.fork_keyword_expanded.sample, expected, "{name}");
        if name == "ff" {
            assert_eq!(proof.fork_git_sha.as_deref(), Some(ff_fork.as_str()));
            assert_eq!(proof.git_commits.shared_with_parent, 1);
        }
        let import = &proof.provenance["import"];
        if name == "main" {
            assert_eq!(import["mapping_count"], 6);
            assert_eq!(import["through_revision"], 6);
        } else {
            assert!(import.is_null(), "{name}");
        }
    }
    // Every pair then syncs both ways, the keyword file included.
    for name in PAIRS {
        syncs_both_ways_without_replay(&site, name, 0).await;
        let engine = engine(&site, &site.pair(name).id);
        site.svn_work(name, "company edits the keyword file", |wc| {
            write(
                wc,
                "src/ver.txt",
                "$Id$\n$Rev$ of the build\ncompany body\n",
            );
        });
        assert_eq!(cycle(&engine).await, (1, 0), "{name}");
        site.git_work(name, "team edits the keyword file", |clone| {
            write(
                clone,
                "src/ver.txt",
                "$Id$\n$Rev$ of the build\nteam body\n",
            );
            write(clone, "Release Notes.txt", "team notes\n");
        });
        assert_eq!(cycle(&engine).await, (0, 1), "{name}");
        settled(&site, &engine, name).await;
        let [svn_side, _] = site.sides(name);
        assert_eq!(
            svn_side["src/ver.txt"], b"$Id$\n$Rev$ of the build\nteam body\n",
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_mapping_that_is_not_this_pair_s_own_is_refused_with_its_revisions() {
    let site = Site::six_pairs();
    let id = site.pair("main").id.clone();
    let mappings: Vec<(i64, String)> = site
        .conn()
        .prepare("SELECT svn_rev,git_sha FROM commit_map WHERE repo_id=?1 ORDER BY svn_rev")
        .unwrap()
        .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(mappings.len(), 3);
    let short = |index: usize| &mappings[index].1[..8];
    let original = std::fs::read(site.db_path()).unwrap();
    let restore = || std::fs::write(site.db_path(), &original).unwrap();
    let only_main = |verified: &VerifiedSite| {
        assert_eq!(
            refusal(&site, verified, "main"),
            Some(SiteRefusal::ImportMappingMismatch)
        );
        refused_paths(&site, verified, "main")
    };

    // Two mappings name each other's commit.
    site.conn()
        .execute(
            "UPDATE commit_map SET git_sha=?2 WHERE repo_id=?1 AND svn_rev=2",
            rusqlite::params![id, mappings[2].1],
        )
        .unwrap();
    site.conn()
        .execute(
            "UPDATE commit_map SET git_sha=?2 WHERE repo_id=?1 AND svn_rev=3",
            rusqlite::params![id, mappings[1].1],
        )
        .unwrap();
    site.conn()
        .execute("DELETE FROM sync_records WHERE svn_rev IN (2,3)", [])
        .unwrap();
    let before = std::fs::read(site.db_path()).unwrap();
    let verified = preview(&site).await.unwrap();
    untouched(&site, &before);
    assert_eq!(
        only_main(&verified),
        [
            format!(
                "r2 -> {}: names a commit whose message does not name this revision",
                short(2)
            ),
            format!(
                "r3 -> {}: names a commit whose message does not name this revision",
                short(1)
            ),
        ]
    );
    // A branch of a refused trunk waits for it.
    assert_eq!(
        refusal(&site, &verified, "release-1"),
        Some(SiteRefusal::ParentPairRefused)
    );

    // A mapping for a revision of another path, one for a commit that is
    // not in the Git branch, and one a retained record contradicts.
    restore();
    let branches_created: i64 = run(
        "svn",
        None,
        &[
            "log",
            "-q",
            "--limit",
            "1",
            "-r",
            "1:HEAD",
            &site.branch_url("branches"),
        ],
    )
    .lines()
    .find_map(|line| line.strip_prefix('r')?.split(' ').next()?.parse().ok())
    .unwrap();
    site.conn()
        .execute(
            "INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at)
         VALUES(?1,?2,?3,'svn_to_git','t')",
            rusqlite::params![id, branches_created, site.git_tip("main")],
        )
        .unwrap();
    site.conn()
        .execute(
            "UPDATE commit_map SET git_sha='0123456789012345678901234567890123456789'
         WHERE repo_id=?1 AND svn_rev=1",
            [&id],
        )
        .unwrap();
    site.conn()
        .execute("DELETE FROM sync_records WHERE svn_rev=1", [])
        .unwrap();
    let verified = preview(&site).await.unwrap();
    assert_eq!(
        only_main(&verified),
        [
            "r1 -> 01234567: names a commit that is not in the Git branch".to_owned(),
            format!(
                "r{branches_created} -> {}: is not a revision of this SVN branch",
                &site.git_tip("main")[..8]
            ),
        ]
    );
    restore();
    site.conn()
        .execute(
            "UPDATE commit_map SET git_sha=?2 WHERE repo_id=?1 AND svn_rev=3",
            rusqlite::params![id, mappings[1].1],
        )
        .unwrap();
    let verified = preview(&site).await.unwrap();
    assert_eq!(
        only_main(&verified),
        ["r3: a retained sync record gives this revision another commit or direction"]
    );

    // The site as it was verifies.
    restore();
    let verified = preview(&site).await.unwrap();
    assert!(verified.review_sha256().is_some());
}
