//! `reposync recover-svn-lineage site-preview` and `site-apply` through the
//! shipped binary, on a disposable legacy site with six pairs.
#[path = "../../core/tests/legacy_site_upgrade/fixture.rs"]
mod fixture;

use std::process::{Command, Output};

use fixture::{run, Site};

fn reposync(site: &Site, action: &str, extra: &[&str]) -> (bool, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = Command::new(env!("CARGO_BIN_EXE_reposync"))
        .args(["recover-svn-lineage", action, "--database"])
        .arg(site.db_path())
        .arg("--git-mirror")
        .arg(&site.mirror)
        .args(extra)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C.UTF-8")
        .output()
        .unwrap();
    (
        status.success(),
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn lineages(site: &Site) -> i64 {
    site.conn()
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='canonical_lineage'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        .min(1)
        * site
            .conn()
            .query_row("SELECT count(*) FROM canonical_lineage", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
}

const CONFIRM: [&str; 2] = ["--confirm-stopped-writers", "--attest-known-good-install"];

#[test]
fn site_preview_then_apply_enrolls_every_pair_in_one_run() {
    let site = Site::six_pairs();
    let (ok, stdout, stderr) = reposync(&site, "site-preview", &[]);
    assert!(ok, "{stdout}\n{stderr}");
    assert_eq!(stdout.matches("  verified: ").count(), 6, "{stdout}");
    assert_eq!(
        stdout.matches("as a copy of /trunk@").count(),
        4,
        "{stdout}"
    );
    assert_eq!(
        stdout.matches("as a copy of /branches/release-1@").count(),
        1,
        "{stdout}"
    );
    assert!(stdout.contains("No database or repository change was made."));
    // Every pair reports how its Git commits are accounted for and where it resumes.
    assert_eq!(
        stdout.matches("  Git commits of this pair: ").count(),
        6,
        "{stdout}"
    );
    assert_eq!(
        stdout.matches(" carried to SVN by it, 0 neither").count(),
        6
    );
    assert_eq!(
        stdout
            .matches("  apply starts this pair above SVN r")
            .count(),
        6,
        "{stdout}"
    );
    assert!(!stdout.contains("never carried"), "{stdout}");
    let token = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Review digest: "))
        .unwrap()
        .to_owned();
    assert_eq!(lineages(&site), 0);

    // Apply needs the reviewed token and both confirmations.
    let (ok, _, _) = reposync(&site, "site-apply", &["--reviewed-digest", &token]);
    assert!(!ok);
    let last = if token.ends_with('0') { '1' } else { '0' };
    let wrong = format!("{}{last}", &token[..token.len() - 1]);
    let extra = [["--reviewed-digest", &wrong].as_slice(), &CONFIRM].concat();
    let (ok, _, stderr) = reposync(&site, "site-apply", &extra);
    assert!(
        !ok && stderr.contains("The review digest does not match the current evidence")
            && stderr.contains("Nothing was written. Run site-preview again"),
        "{stderr}"
    );
    assert_eq!(lineages(&site), 0);

    let extra = [["--reviewed-digest", &token].as_slice(), &CONFIRM].concat();
    let (ok, stdout, stderr) = reposync(&site, "site-apply", &extra);
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("Site enrolled: 6 pairs"), "{stdout}");
    assert_eq!(lineages(&site), 6);

    // The site workflow runs once, on the original catalog.
    let (ok, _, stderr) = reposync(&site, "site-preview", &[]);
    assert!(!ok && stderr.contains("not_original_install"), "{stderr}");
}

#[test]
fn one_refused_pair_fails_the_site_preview_with_a_report_for_every_pair() {
    let site = Site::six_pairs();
    let other = site.git_tip("main");
    run(
        "git",
        Some(&site.bare),
        &["update-ref", "refs/heads/feature-x", &other],
    );
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();
    let (ok, stdout, stderr) = reposync(&site, "site-preview", &[]);
    assert!(!ok);
    assert_eq!(stdout.matches("  verified: ").count(), 5, "{stdout}");
    assert!(
        stdout.contains("  REFUSED (git_history_mismatch): "),
        "{stdout}"
    );
    assert!(!stdout.contains("Review digest"), "{stdout}");
    assert!(
        stderr.contains("1 of 6 pairs could not be verified. Nothing was written."),
        "{stderr}"
    );
    assert_eq!(std::fs::read(site.db_path()).unwrap(), before);
}

#[test]
fn the_preview_lists_the_paths_of_a_content_refusal_and_what_it_accepted_as_svn_only() {
    let site = Site::six_pairs();
    // A company file the old bridge moved past without carrying it.
    let revision = site.svn_work("feature-y", "company file", |wc| {
        std::fs::write(wc.join("extra file.txt"), "company\n").unwrap();
        run("svn", Some(wc), &["add", "-q", "extra file.txt"]);
    });
    let id = &site.pair("feature-y").id;
    site.conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=?2 WHERE id=?1",
            rusqlite::params![id, revision],
        )
        .unwrap();
    site.conn()
        .execute(
            "UPDATE kv_state SET value=?2 WHERE key='last_svn_rev_'||?1",
            rusqlite::params![id, revision.to_string()],
        )
        .unwrap();
    // An empty directory and an ignore list on another branch.
    site.svn_work("release-2", "company directory", |wc| {
        run("svn", Some(wc), &["mkdir", "-q", "kept"]);
        run(
            "svn",
            Some(wc),
            &["propset", "-q", "svn:ignore", "*.o", "."],
        );
    });
    site.legacy_cycle("release-2");
    // A rule on the repository root, above every branch.
    run(
        "svnmucc",
        None,
        &[
            "-m",
            "site rules",
            "propset",
            "svn:auto-props",
            "*.c = svn:eol-style=native",
            &site.svn_root,
        ],
    );
    site.pause_all();
    site.refresh_mirror();
    let before = std::fs::read(site.db_path()).unwrap();
    let (ok, stdout, stderr) = reposync(&site, "site-preview", &[]);
    assert!(!ok);
    assert!(
        stdout.contains(
            "  REFUSED (content_differs): The files of the SVN branch at its verified frontier and of the Git branch tip differ.\n  The paths, revisions or records this is about:\n    only in SVN: extra file.txt\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("  Directories without files, in SVN only. Git cannot hold them and they are not synced:\n    kept\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("They stay in SVN and are not synced: svn:ignore (1)\n"),
        "{stdout}"
    );
    // Shown for each of the five verified pairs, and not a refusal.
    assert_eq!(
        stdout
            .matches("is held by name and nothing is written:\n    /: *.c = svn:eol-style=native\n")
            .count(),
        5,
        "{stdout}"
    );
    assert!(
        stderr.contains("1 of 6 pairs could not be verified. Nothing was written."),
        "{stderr}"
    );
    assert_eq!(std::fs::read(site.db_path()).unwrap(), before);
}
