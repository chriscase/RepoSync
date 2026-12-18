//! Personal sync engine — orchestrates SVN↔Git synchronization.
//!
//! Simplified state machine for single-developer sync:
//! `Idle → PollingSvn → ApplyingSvnToGit → PollingGitPRs → ApplyingGitToSvn → Idle`

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use std::sync::Mutex;
use tracing::{error, info, warn};

use reposync_core::db::personal_scope::personal_scope_key;
use reposync_core::db::Database;
use reposync_core::git::client::GitClient;
use reposync_core::git::github::GitHubClient;
use reposync_core::git::{
    resolve_git_http_auth_token_for_workdir, sync_git_http_auth_from_resolution,
};
use reposync_core::history_inspect::inspect_personal_history_with_http_auth;
use reposync_core::models::PersonalSyncStats;
use reposync_core::personal_config::PersonalConfig;
use reposync_core::svn::SvnClient;

use crate::git_to_svn::GitToSvnSync;
use crate::svn_to_git::SvnToGitSync;

/// Current state of the personal sync engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonalSyncState {
    Idle,
    PollingSvn,
    ApplyingSvnToGit,
    PollingGitPRs,
    ApplyingGitToSvn,
    #[allow(dead_code)]
    ConflictDetected,
    Error,
}

impl std::fmt::Display for PersonalSyncState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "idle"),
            Self::PollingSvn => write!(f, "polling_svn"),
            Self::ApplyingSvnToGit => write!(f, "applying_svn_to_git"),
            Self::PollingGitPRs => write!(f, "polling_git_prs"),
            Self::ApplyingGitToSvn => write!(f, "applying_git_to_svn"),
            Self::ConflictDetected => write!(f, "conflict_detected"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// The personal sync engine orchestrates all sync operations.
pub struct PersonalSyncEngine {
    config: PersonalConfig,
    db: Arc<Database>,
    svn_client: SvnClient,
    git_client: Arc<Mutex<GitClient>>,
    github_client: Arc<GitHubClient>,
    running: Arc<AtomicBool>,
    state: Arc<std::sync::Mutex<PersonalSyncState>>,
    svn_wc_path: PathBuf,
    git_repo_path: PathBuf,
}

impl PersonalSyncEngine {
    /// Create a new personal sync engine.
    pub fn new(
        config: PersonalConfig,
        db: Database,
        svn_client: SvnClient,
        git_client: GitClient,
        github_client: GitHubClient,
    ) -> Self {
        let data_dir = &config.personal.data_dir;
        let svn_wc_path = data_dir.join("svn-wc");
        let git_repo_path = git_client.repo_path().to_path_buf();

        // LFS preflight: a threshold or any explicit pattern enables LFS.
        let lfs_policy = reposync_core::file_policy::FilePolicy::from(&config.options);
        if lfs_policy.lfs_enabled() {
            match reposync_core::lfs::preflight_check() {
                Ok(version) => {
                    info!(
                        version = %version,
                        lfs_threshold = lfs_policy.lfs_threshold(),
                        lfs_patterns = config.options.lfs_patterns.len(),
                        "Git LFS is available"
                    );
                }
                Err(e) => {
                    warn!(
                        lfs_threshold = lfs_policy.lfs_threshold(),
                        lfs_patterns = config.options.lfs_patterns.len(),
                        error = %e,
                        "Git LFS is enabled but git-lfs is not available — \
                         import and sync of qualifying files will fail closed"
                    );
                }
            }
        }

        Self {
            config,
            db: Arc::new(db),
            svn_client,
            git_client: Arc::new(Mutex::new(git_client)),
            github_client: Arc::new(github_client),
            running: Arc::new(AtomicBool::new(false)),
            state: Arc::new(std::sync::Mutex::new(PersonalSyncState::Idle)),
            svn_wc_path,
            git_repo_path,
        }
    }

    /// Run a single sync cycle (SVN→Git then Git→SVN via PRs).
    pub async fn run_cycle(&self) -> Result<PersonalSyncStats> {
        if self.running.swap(true, Ordering::SeqCst) {
            anyhow::bail!("sync cycle already in progress");
        }

        let _guard = RunningGuard {
            flag: self.running.clone(),
        };

        let mut stats = PersonalSyncStats {
            started_at: Some(chrono::Utc::now()),
            ..Default::default()
        };

        // Prove and finalize any held Git→SVN journal before P/O/R/L inspection.
        // Promotion uses SVN inspect-before-author (GitHub fallback only after proof).
        if let Err(e) = self.promote_held_git_to_svn_before_history_inspect().await {
            self.set_state(PersonalSyncState::Error);
            error!(error = %e, "held personal git-to-svn promotion failed");
            self.db
                .insert_audit_log(
                    "git_to_svn",
                    Some("git_to_svn"),
                    None,
                    None,
                    None,
                    Some(&e.to_string()),
                    false,
                )
                .ok();
            return Err(e);
        }

        stats.svn_to_git_count = self.recover_refused_push().await? as u64;

        // Same P/O/R/L inspection as team Git→SVN, before any reset/replay.
        let checkpoint = self.inspect_git_history().inspect_err(|e| {
            self.set_state(PersonalSyncState::Error);
            error!(error = %e, "personal Git history inspection blocked");
            self.db
                .insert_audit_log(
                    "history_blocked",
                    Some("git_to_svn"),
                    None,
                    None,
                    None,
                    Some(&e.to_string()),
                    false,
                )
                .ok();
        })?;

        // Phase 1: SVN → Git
        self.set_state(PersonalSyncState::PollingSvn);
        match if crate::reconcile::awaiting_pr(&self.db)? {
            Ok(0)
        } else {
            self.sync_svn_to_git(checkpoint).await
        } {
            Ok(count) => {
                stats.svn_to_git_count += count;
                info!(count, "SVN→Git sync completed");
            }
            Err(e) => {
                self.set_state(PersonalSyncState::Error);
                error!(error = %e, "SVN→Git sync failed");
                self.db
                    .insert_audit_log(
                        "svn_to_git",
                        Some("svn_to_git"),
                        None,
                        None,
                        None,
                        Some(&e.to_string()),
                        false,
                    )
                    .ok();
                // Don't abort — still try Git→SVN
                warn!("continuing to Git→SVN despite SVN→Git error");
            }
        }

        stats.svn_to_git_count += self.recover_refused_push().await? as u64;

        // Phase 2: Git → SVN (via merged PRs)
        self.set_state(PersonalSyncState::PollingGitPRs);
        match self.sync_git_to_svn().await {
            Ok((pr_count, commit_count)) => {
                stats.prs_processed = pr_count;
                stats.git_to_svn_count = commit_count;
                info!(
                    prs = pr_count,
                    commits = commit_count,
                    "Git→SVN sync completed"
                );
            }
            Err(e) => {
                self.set_state(PersonalSyncState::Error);
                error!(error = %e, "Git→SVN sync failed");
                let detail = match e.downcast_ref::<reposync_core::errors::GitHubError>() {
                    Some(reason @ reposync_core::errors::GitHubError::IncompletePrDiscovery) => {
                        reason.to_string()
                    }
                    _ => e.to_string(),
                };
                self.db
                    .insert_audit_log(
                        "git_to_svn",
                        Some("git_to_svn"),
                        None,
                        None,
                        None,
                        Some(&detail),
                        false,
                    )
                    .ok();
            }
        }

        stats.completed_at = Some(chrono::Utc::now());
        self.set_state(PersonalSyncState::Idle);

        // Audit log
        let detail = format!(
            "svn→git: {}, git→svn: {} ({} PRs)",
            stats.svn_to_git_count, stats.git_to_svn_count, stats.prs_processed
        );
        self.db
            .insert_audit_log("sync_cycle", None, None, None, None, Some(&detail), true)
            .ok();

        Ok(stats)
    }

    async fn recover_refused_push(&self) -> Result<usize> {
        if self.db.active_personal_git_push_operation()?.is_none() {
            return Ok(0);
        }
        let git = GitClient::new(&self.git_repo_path)?;
        sync_git_http_auth_from_resolution(
            &git,
            &self.git_repo_path,
            &self.db,
            personal_scope_key(),
            self.config.github.token.as_deref(),
        )?;
        let result =
            crate::reconcile::Reconciler::new(&self.db, &self.config, &self.svn_client, &git)
                .recover()
                .await;
        if result.is_err() && crate::reconcile::held(&self.db)? {
            self.set_state(PersonalSyncState::ConflictDetected);
        }
        result
    }

    /// SVN → Git sync phase.
    async fn sync_svn_to_git(&self, checkpoint: Option<String>) -> Result<u64> {
        self.set_state(PersonalSyncState::ApplyingSvnToGit);

        let syncer = SvnToGitSync::new(
            self.svn_client.clone(),
            self.git_client.clone(),
            self.db.clone(),
            self.config.clone(),
        )
        .with_admitted_checkpoint(checkpoint);

        let count = syncer.sync().await?;
        Ok(count as u64)
    }

    /// Git → SVN sync phase (via merged PRs).
    async fn sync_git_to_svn(&self) -> Result<(u64, u64)> {
        // The syncer promotes any held journal before polling and fetches PR
        // commits only when their merge reaches the front of the ordered queue.
        self.set_state(PersonalSyncState::ApplyingGitToSvn);

        let syncer = GitToSvnSync::new(
            self.svn_client.clone(),
            (*self.github_client).clone(),
            self.db.clone(),
            &self.config,
            self.svn_wc_path.clone(),
            self.git_repo_path.clone(),
        );

        let result = syncer.sync().await?;
        Ok((result.prs_synced, result.commits_synced))
    }

    /// Get the current engine state.
    #[allow(dead_code)]
    pub fn get_state(&self) -> PersonalSyncState {
        // unwrap_or_else handles the (rare) case where the mutex was poisoned
        // by a panic in another thread; we recover the inner value.
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Check if a sync cycle is currently running.
    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn set_state(&self, new_state: PersonalSyncState) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        info!(from = %*state, to = %new_state, "state transition");
        *state = new_state;
    }

    async fn promote_held_git_to_svn_before_history_inspect(&self) -> Result<()> {
        let syncer = GitToSvnSync::new(
            self.svn_client.clone(),
            (*self.github_client).clone(),
            self.db.clone(),
            &self.config,
            self.svn_wc_path.clone(),
            self.git_repo_path.clone(),
        );
        syncer
            .promote_held_git_to_svn_reconciliation_if_proven()
            .await?;
        Ok(())
    }

    /// Inspect the configured Git branch against the last handled SHA before
    /// SVN→Git or Git→SVN writes. Webhook `forced` is not consulted here.
    fn inspect_git_history(&self) -> Result<Option<String>> {
        let config_token = self.config.github.token.as_deref();
        let (git_path, http_auth_token) = {
            let git = self
                .git_client
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let git_path = git.repo_path().to_path_buf();
            sync_git_http_auth_from_resolution(
                &git,
                &git_path,
                &self.db,
                personal_scope_key(),
                config_token,
            )?;
            let http_auth_token = resolve_git_http_auth_token_for_workdir(
                &self.db,
                personal_scope_key(),
                config_token,
                &git_path,
            );
            (git_path, http_auth_token)
        };
        inspect_personal_history_with_http_auth(
            &self.db,
            &git_path,
            &self.config.github.default_branch,
            personal_scope_key(),
            http_auth_token.as_deref(),
            config_token,
        )
        .map(|admitted| admitted.map(|a| a.checkpoint))
        .map_err(|e| anyhow::anyhow!(e))
    }
}

/// RAII guard that resets the running flag when dropped.
struct RunningGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}
