//! Site-level form of `recover-svn-lineage`: every registered pair of one
//! stopped legacy installation is verified and enrolled together.
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{anyhow, bail, ensure, Context, Result};
use reposync_core::db::legacy_site_enrollment::{
    prepare_site_cutover, read_offline_site_inputs, LegacySitePins, SiteTransport, REFUSED_PREFIX,
};
use reposync_core::errors::DatabaseError;
use reposync_core::legacy_site_recovery::{SitePairOutcome, SiteRefusal, VerifiedSite};
use reposync_core::legacy_site_tree::PathList;

use crate::svn_recovery_args::{RecoveryInputs, SiteInputs};

fn refusal(reason: SiteRefusal) -> anyhow::Error {
    anyhow!(
        "Site verification refused ({}): {} Nothing was written. See docs/troubleshooting.md.",
        reason.name(),
        reason.explain()
    )
}

fn database_failure(error: DatabaseError) -> anyhow::Error {
    // Only fixed refusal names cross this boundary. Raw SQLite and VCS
    // diagnostics can contain private locations.
    if let DatabaseError::Other(message) = &error {
        if let Some(reason) = message
            .strip_prefix(REFUSED_PREFIX)
            .and_then(SiteRefusal::from_name)
        {
            return refusal(reason);
        }
        for prefix in [
            "historical lineage enrollment refused: ",
            "registered lineage verification refused: ",
        ] {
            if let Some(reason) = message.strip_prefix(prefix) {
                return anyhow!("Site verification refused: {reason} Nothing was written.");
            }
        }
    }
    anyhow!("Cannot read or claim the stopped installation. Check the database, its schema and that the old service is stopped. Nothing was written.")
}

/// One class of paths: a sentence, at most twenty paths, and how many more.
fn paths(heading: &str, list: &PathList) {
    if list.is_empty() {
        return;
    }
    println!("  {heading}");
    for path in &list.sample {
        println!("    {}", path.escape_debug());
    }
    if list.total > list.sample.len() {
        println!("    and {} more", list.total - list.sample.len());
    }
}

fn report(site: &VerifiedSite) -> usize {
    println!("Known-good original installation before replacement");
    match site.svn_uuid() {
        Some(uuid) => println!(
            "One SVN repository (UUID {}), every pair read at r{}.",
            uuid.escape_debug(),
            site.reviewed_svn_floor()
        ),
        None => println!("The SVN repository could not be pinned."),
    }
    let mut refused = 0;
    for report in site.reports() {
        println!(
            "Pair {}  SVN {}  Git refs/heads/{}",
            report.repo_id.escape_debug(),
            report.svn_branch.escape_debug(),
            report.git_branch.escape_debug()
        );
        match &report.outcome {
            SitePairOutcome::Verified(proof) => {
                let lineage = &proof.lineage;
                match (&lineage.copy_from_path, lineage.copy_from_rev) {
                    (Some(path), Some(revision)) => println!(
                        "  verified: branch created at r{} as a copy of {}@{} (pair {}), Git fork {}",
                        lineage.incarnation_created_rev,
                        path.escape_debug(),
                        revision,
                        proof.lineage_parent.as_deref().unwrap_or("-").escape_debug(),
                        proof.fork_git_sha.as_deref().unwrap_or("-")
                    ),
                    _ => println!(
                        "  verified: branch created at r{}",
                        lineage.incarnation_created_rev
                    ),
                }
                println!(
                    "  retained records: {}; SVN r{} equals Git commit {}; later SVN revisions waiting for resumed sync: {}",
                    proof.record_count,
                    proof.frontier_svn_rev,
                    proof.git_tip,
                    proof.pending_svn_revisions
                );
                let git = &proof.git_commits;
                println!(
                    "  Git commits of this pair: {} written by the old bridge, {} carried to SVN by it, {} neither",
                    git.emitted, git.applied, git.content_only
                );
                if git.shared_with_parent > 0 {
                    println!(
                        "  {} more came from the parent pair's branch by a merge or fast-forward and are that pair's history",
                        git.shared_with_parent
                    );
                }
                if git.content_only > 0 {
                    println!("  The old bridge never carried these commits. Their content is in SVN only because the SVN tree at r{} equals the Git tip. They will not be replayed. Check that this is what you expect:", proof.frontier_svn_rev);
                    for sha in &git.content_only_sample {
                        println!("    {sha}");
                    }
                    if git.content_only > git.content_only_sample.len() {
                        println!(
                            "    and {} older",
                            git.content_only - git.content_only_sample.len()
                        );
                    }
                }
                if proof.marker_proved > 0 {
                    println!(
                        "  bridge commits recognized by their marker, without a retained record: {}",
                        proof.marker_proved
                    );
                }
                if !proof.svn_properties.is_empty() {
                    let names: Vec<String> = proof
                        .svn_properties
                        .iter()
                        .map(|(name, nodes)| format!("{} ({nodes})", name.escape_debug()))
                        .collect();
                    println!(
                        "  SVN properties, with the number of files and directories that carry each. They stay in SVN and are not synced: {}",
                        names.join(", ")
                    );
                }
                paths(
                    "svn:auto-props rules in force for this branch, each with the directory that carries it. SVN applies them to a file that is new in SVN. After the upgrade, a new file from Git that SVN would store with other bytes under such a rule (svn:eol-style, svn:keywords) is held by name and nothing is written:",
                    &proof.svn_auto_props,
                );
                paths(
                    "Keywords in expanded form in the Git fork commit, as the old import wrote them. The fork is history and is accepted so. The branch tip holds none:",
                    &proof.fork_keyword_expanded,
                );
                paths(
                    "Executable on one side only, with equal content. The upgrade leaves each as it is, and a later edit of the content does not change it. A rename decides the bit like any change of it: after `svn mv` of a file executable in Git only, the renamed file is not executable in Git, and after a Git rename of a file executable in SVN only, svn:executable is gone from the renamed file. To make the sides agree, set or remove svn:executable in SVN, or change the mode in Git, after the upgrade:",
                    &proof.executable_only,
                );
                paths(
                    "Directories without files, in SVN only. Git cannot hold them and they are not synced:",
                    &proof.svn_only_directories,
                );
                println!(
                    "  apply starts this pair above SVN r{} and Git commit {}",
                    proof.enrolled_svn_rev, proof.git_tip
                );
            }
            SitePairOutcome::NoHistory => {
                println!("  no retained history: nothing to enroll for this pair")
            }
            SitePairOutcome::Refused(reason) => {
                refused += 1;
                println!("  REFUSED ({}): {}", reason.name(), reason.explain());
                paths(
                    "The paths, revisions or records this is about:",
                    &report.refused_paths,
                );
            }
        }
    }
    refused
}

pub(crate) async fn run(inputs: SiteInputs, reviewed: Option<(i64, String)>) -> Result<()> {
    ensure!(
        inputs.database.file_name() == Some(OsStr::new("reposync.db")),
        "supply the original data directory's reposync.db"
    );
    // The same key placement rules as the single-pair workflow.
    let key_inputs = RecoveryInputs {
        database: inputs.database.clone(),
        pair: String::new(),
        git_mirror: inputs.git_mirror.clone(),
        review_key_file: inputs.review_key_file.clone(),
        svn_backup: None,
        historical_root_url: None,
    };
    let review_key = key_inputs.review_key()?;
    let (pins, transport) = read_offline_site_inputs(&inputs.database, review_key.as_ref())
        .map_err(database_failure)?;
    let floor = reviewed.as_ref().map(|(revision, _)| *revision);
    let site = transport
        .verify(&pins, &inputs.git_mirror, floor)
        .await
        .map_err(|e| {
            refusal(SiteRefusal::classify(
                &e,
                SiteRefusal::SourceChangedDuringReview,
            ))
        })?;
    let refused = report(&site);
    let Some(digest) = site.review_sha256() else {
        bail!(
            "Site verification refused: {refused} of {} pairs could not be verified. Nothing was written.",
            site.reports().len()
        );
    };
    let Some((_, reviewed)) = reviewed else {
        println!("Review digest: r{}.{}", site.reviewed_svn_floor(), digest);
        println!("Site preview complete. No database or repository change was made.");
        return Ok(());
    };
    ensure!(
        digest == reviewed,
        "The review digest does not match the current evidence: the token is incomplete or mistyped, or SVN, Git or the database changed after the preview. Nothing was written. Run site-preview again and apply with the whole new token."
    );
    let runtime = tokio::runtime::Handle::current();
    let enrolled = tokio::task::spawn_blocking(move || {
        let parent = inputs.database.parent().unwrap_or_else(|| Path::new("."));
        let data_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let review_key = key_inputs
            .review_key()
            .map_err(|_| DatabaseError::Other("cannot reopen the private review key".into()))?;
        let verify = |pins: &LegacySitePins, transport: &SiteTransport| {
            runtime
                .block_on(transport.verify(pins, &inputs.git_mirror, floor))
                .map_err(|e| {
                    DatabaseError::Other(format!(
                        "{REFUSED_PREFIX}{}",
                        SiteRefusal::classify(&e, SiteRefusal::SourceChangedDuringReview)
                    ))
                })
        };
        prepare_site_cutover(data_dir, &reviewed, review_key.as_ref(), verify)
    })
    .await
    .context("site verification worker stopped")?
    .map_err(database_failure)?;
    println!(
        "Site enrolled: {enrolled} pairs recorded in one transaction. Every pair remains paused."
    );
    Ok(())
}
