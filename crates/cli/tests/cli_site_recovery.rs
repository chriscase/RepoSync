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
