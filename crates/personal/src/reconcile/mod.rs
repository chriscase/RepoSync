//! Forward-only recovery of a refused Personal SVN-origin push.
mod inspect;
mod operator;
pub use operator::run_offline;
mod publish;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use reposync_core::db::git_push_operations::{GitPushOperation, GitPushOperationState};
use reposync_core::db::personal_scope::PERSONAL_SCOPE_KEY as SCOPE;
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::personal_config::PersonalConfig;
use reposync_core::svn::SvnClient;
use serde::{Deserialize, Serialize};

const ACTIVE: &str = "personal_reconcile_v1:active";
const AWAITING_PR: &str = "personal_reconcile_v1:awaiting_pr";
pub const HELD: &str = "Personal pair held. Stop the daemon and run reposync personal reconcile";
type Paths = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct Revision {
    number: i64,
    author: String,
    message: String,
    git_message: String,
    paths: BTreeSet<String>,
    // Regular file contents as immutable Git blob IDs.
    blobs: Paths,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    operation: String,
    branch: String,
    origin_fingerprint: String,
    base: String,
    tip: String,
    uuid: String,
    url: String,
    youngest: i64,
    revisions: Vec<Revision>,
    // Last Git commit to touch each path, including intermediate edits.
    git_paths: Paths,
    // Pinned SVN content of Git-touched files; absence means a new Git file.
    svn_files: Paths,
    landed: Vec<String>,
    overlaps: BTreeSet<String>,
    unsupported: BTreeSet<String>,
    conflicts: Paths,
    #[serde(default)]
    decision: Option<Decision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice<T = Vec<u8>> {
    Svn,
    Git,
    Content(T),
}

#[derive(Serialize, Deserialize)]
struct Decision {
    choice: Option<Choice<String>>,
    commits: Vec<String>,
    svn_writes: Paths,
    svn_tree: Option<String>,
    #[serde(default)]
    prs: Vec<ReconciledPr>,
}

#[derive(Serialize, Deserialize)]
struct ReconciledPr {
    number: u64,
    title: String,
    branch: String,
    merge_sha: String,
}

pub struct Reconciler<'a> {
    pub db: &'a Database,
    pub config: &'a PersonalConfig,
    pub svn: &'a SvnClient,
    pub git: &'a GitClient,
    #[cfg(debug_assertions)]
    fault: Option<Fault>,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    AfterSvn,
    AfterGit,
}

pub fn held(db: &Database) -> Result<bool> {
    Ok(db.get_state(ACTIVE)?.is_some())
}

pub fn reconciled_merge(db: &Database, sha: &str) -> Result<bool> {
    Ok(db
        .get_state(&format!("personal_reconcile_v1:landed:{sha}"))?
        .is_some())
}

/// While PR discovery is unavailable, a full SVN snapshot would remove the
/// still-unreplayed Git files. Only the normal PR reader may make progress.
pub fn awaiting_pr(db: &Database) -> Result<bool> {
    let Some(raw) = db.get_state(AWAITING_PR)? else {
        return Ok(false);
    };
    for sha in serde_json::from_str::<Vec<String>>(&raw)? {
        if !db.is_personal_pr_synced(&sha)? && !db.is_completed_personal_pr_member(&sha)? {
            return Ok(true);
        }
    }
    db.delete_kv_state(AWAITING_PR)?;
    Ok(false)
}

impl<'a> Reconciler<'a> {
    pub fn new(
        db: &'a Database,
        config: &'a PersonalConfig,
        svn: &'a SvnClient,
        git: &'a GitClient,
    ) -> Self {
        Self {
            db,
            config,
            svn,
            git,
            #[cfg(debug_assertions)]
            fault: None,
        }
    }

    #[cfg(debug_assertions)]
    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.fault = Some(fault);
        self
    }

    fn operation(&self) -> Result<GitPushOperation> {
        let op = self
            .db
            .active_personal_git_push_operation()?
            .context("no refused Personal push to reconcile")?;
        ensure!(
            op.repo_id == SCOPE
                && op.state == GitPushOperationState::ReconciliationRequired
                && !op.resume_authorized
                && op.initiator_id == "personal_worker"
                && op.pre_push_git_remote == "origin"
                && op.pre_push_git_branch == self.config.github.default_branch,
            "hold is not a refused Personal branch-advance push"
        );
        ensure!(
            self.db.active_personal_svn_commit_operation()?.is_none(),
            "an independent SVN write is held"
        );
        for key in reposync_core::db::personal_scope::personal_history_block_keys() {
            if let Some(block) = reposync_core::history_inspect::load_history_block(self.db, &key)?
            {
                ensure!(
                    !reposync_core::history_inspect::is_durable_history_record(&block),
                    "independent durable history hold: {}",
                    block["reason"]
                );
            }
        }
        Ok(op)
    }

    fn load(&self) -> Result<Plan> {
        let raw = self
            .db
            .get_state(ACTIVE)?
            .context("hold is not a Personal simultaneous-change reconciliation")?;
        let plan: Plan = serde_json::from_str(&raw)?;
        ensure!(
            self.operation()?.id == plan.operation
                && self.config.github.default_branch == plan.branch,
            "held push or configured Git branch changed"
        );
        Ok(plan)
    }

    pub async fn preview(&self) -> Result<String> {
        let plan = self.load()?;
        self.check_tips(&plan).await?;
        let mut lines = vec![format!(
            "Pending SVN through r{} and Git {}..{}",
            plan.youngest, plan.base, plan.tip
        )];
        for rev in &plan.revisions {
            lines.push(format!(
                "SVN r{}  {}",
                rev.number,
                rev.paths.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        for (path, sha) in &plan.git_paths {
            lines.push(format!("Git {sha}  {path}"));
        }
        for path in &plan.overlaps {
            lines.push(format!("Overlap  {path}"));
        }
        if !plan.unsupported.is_empty() {
            lines.push(format!(
                "Held for unsupported path semantics: {}",
                plan.unsupported
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        } else if !plan.overlaps.is_empty() {
            let svn_paths: BTreeSet<_> =
                plan.revisions.iter().flat_map(|r| r.blobs.keys()).collect();
            for (label, keep_svn) in [("--accept svn", true), ("--accept git", false)] {
                let mut git_files = Vec::new();
                for path in &svn_paths {
                    if keep_svn || !plan.overlaps.contains(*path) {
                        git_files.push(path.as_str());
                    }
                }
                let mut svn_files = Vec::new();
                for path in plan.git_paths.keys() {
                    if keep_svn && plan.overlaps.contains(path) {
                        continue;
                    }
                    if blob_at(self.git.repo(), &plan.tip, path)?.as_ref()
                        != plan.svn_files.get(path)
                    {
                        svn_files.push(path.as_str());
                    }
                }
                let svn = if svn_files.is_empty() {
                    "no new SVN revision".into()
                } else {
                    format!("one new SVN revision for {}", svn_files.join(", "))
                };
                lines.push(format!("{label}  Append {} SVN-derived Git commit(s); copy SVN content to Git for [{}]; {svn}.",
                    plan.revisions.len(), git_files.join(", ")));
            }
            if plan.overlaps.len() == 1 {
                lines.push(format!("--content-file FILE  Use FILE for {} on both sides. Copy disjoint files from their source.",
                    plan.overlaps.first().unwrap()));
            }
        }
        if plan.decision.is_some() {
            lines.push("A journaled decision is pending. Restart the daemon or repeat the same choice to resume.".into());
        }
        Ok(lines.join("\n"))
    }

    pub async fn apply(&self, choice: Choice) -> Result<()> {
        let mut plan = self.load()?;
        ensure!(
            !plan.overlaps.is_empty() && plan.unsupported.is_empty(),
            "hold is not a supported file-content conflict"
        );
        self.check_tips(&plan).await?;
        let choice = match choice {
            Choice::Svn => Choice::Svn,
            Choice::Git => Choice::Git,
            Choice::Content(bytes) => {
                ensure!(
                    plan.overlaps.len() == 1,
                    "--content-file requires a single overlapping file"
                );
                let path = plan.overlaps.first().context("missing overlapping path")?;
                let policy = reposync_core::file_policy::FilePolicy::from(&self.config.options);
                ensure!(
                    inspect::regular(&policy, path, &bytes),
                    "manual result requires LFS or is excluded by file policy"
                );
                Choice::Content(self.git.repo().blob(&bytes)?.to_string())
            }
        };
        self.run(&mut plan, Some(choice)).await
    }

    /// Called before ordinary inspection (which rejects the unpublished commit)
    /// and again after the first refusal, before either leg can run.
    pub async fn recover(&self) -> Result<usize> {
        let mut plan = if held(self.db)? {
            self.load()?
        } else {
            let Some(op) = self.db.active_personal_git_push_operation()? else {
                return Ok(0);
            };
            if op.state != GitPushOperationState::ReconciliationRequired
                || !op.outcome_detail.as_deref().is_some_and(|s| {
                    s.starts_with("git push failed after intent was recorded:")
                        || s == "Personal remote advanced before SVN push"
                })
            {
                return Ok(0);
            }
            let op = self.operation()?;
            let Some(plan) = self.inspect(&op).await? else {
                return Ok(0);
            };
            self.record_hold(&plan)?;
            plan
        };
        if (!plan.overlaps.is_empty() || !plan.unsupported.is_empty()) && plan.decision.is_none() {
            anyhow::bail!(HELD);
        }
        let choice = plan.decision.as_ref().and_then(|d| d.choice.clone());
        self.run(&mut plan, choice).await?;
        Ok(plan.revisions.len())
    }

    fn origin_fingerprint(&self) -> Result<String> {
        let remote = self.git.repo().find_remote("origin")?;
        let url = remote.url().context("origin URL is missing")?;
        ensure!(
            remote.pushurl().is_none_or(|push| push == url),
            "origin has a distinct push target"
        );
        Ok(
            reposync_core::db::git_push_operations::git_push_target_fingerprint(
                SCOPE,
                url,
                &self.config.github.default_branch,
            ),
        )
    }

    fn branch_tip(&self) -> Result<String> {
        self.git
            .ls_remote_ref("origin", &self.config.github.default_branch)?
            .context("configured Git branch is missing")
    }

    fn git_command(&self, args: &[&str]) -> Result<()> {
        let out = reposync_core::git::subprocess_auth::git_cli_output(
            self.git.repo_path(),
            args,
            self.git.stored_http_auth_token().as_deref(),
        )?;
        ensure!(
            out.status.success(),
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }
}

fn blob_at(repo: &git2::Repository, sha: &str, path: &str) -> Result<Option<String>> {
    let tree = repo.find_commit(sha.parse()?)?.tree()?;
    match tree.get_path(Path::new(path)) {
        Ok(entry) if entry.kind() == Some(git2::ObjectType::Blob) => {
            Ok(Some(entry.id().to_string()))
        }
        Ok(_) => Ok(None),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
