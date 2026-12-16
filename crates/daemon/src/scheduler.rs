//! Sync scheduler that runs sync cycles on a configurable interval and
//! supports webhook-triggered immediate syncs.
//!
//! The scheduler manages two kinds of sync:
//! 1. A global SyncEngine (from the TOML config) for backward compatibility.
//! 2. Per-repo sync cycles for every enabled repository in the database,
//!    each waiting out its own `poll_interval_secs` on the timer.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{broadcast, mpsc, Notify, RwLock};
use tokio::time;
use tracing::{debug, error, info, warn};

use reposync_core::config::AppConfig;
use reposync_core::db::import_operations::{resolve_repo_import_baseline, RepoImportBaseline};
use reposync_core::db::queries::AuditLogInput;
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::{ImportPhase, ImportProgress};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;

/// This repository, or a late-pair child it records, still owns a non-terminal
/// import or publish. That scope must not open a replacement database. A read
/// failure closes only this scope. Other repositories stay eligible.
fn held_scope_blocks_replacement_open(
    db: &Database,
    repo_id: &str,
    parent_id: Option<&str>,
) -> bool {
    match db.active_import_operation(repo_id) {
        Ok(Some(op)) if !op.state.is_terminal() => return true,
        Err(error) => {
            error!(
                repo_id,
                %error,
                "cannot establish import hold; refusing this repository's replacement database"
            );
            return true;
        }
        _ => {}
    }
    match db.latest_late_pair_publish_operation(repo_id) {
        Ok(Some(op)) if !op.state.is_terminal() => return true,
        Err(error) => {
            error!(
                repo_id,
                %error,
                "cannot read child admission publish; refusing this repository's replacement database"
            );
            return true;
        }
        _ => {}
    }
    let Some(parent_id) = parent_id else {
        return false;
    };
    match db.latest_late_pair_publish_operation(parent_id) {
        Ok(Some(op)) if !op.state.is_terminal() && op.child_repo_id.as_deref() == Some(repo_id) => {
            true
        }
        Err(error) => {
            error!(
                repo_id,
                parent_id,
                %error,
                "cannot read parent child-admission publish; refusing this repository's replacement database"
            );
            true
        }
        _ => false,
    }
}

/// `Database::new` checkpoints WAL. Skip that open while a held scope still
/// owns the in-process writer. A durable journal whose writer was released
/// does not block unrelated repositories.
fn busy_held_writer_blocks_replacement_open(db: &Database) -> bool {
    let repos = match db.list_repositories() {
        Ok(repos) => repos,
        Err(error) => {
            error!(
                %error,
                "cannot read repositories; refusing replacement database opens"
            );
            return true;
        }
    };
    repos.iter().any(|repo| {
        held_scope_blocks_replacement_open(db, &repo.id, repo.parent_id.as_deref())
            && reposync_core::busy::is_busy(&repo.id)
    })
}

/// Take every webhook signal already queued, without waiting, and return how
/// many there were. A burst of deliveries then costs one inspection.
fn drain_queued_webhooks(rx: &mut mpsc::Receiver<()>) -> usize {
    let mut folded = 0;
    while rx.try_recv().is_ok() {
        folded += 1;
    }
    folded
}

/// Tracks aggregate statistics across sync cycles.
#[allow(dead_code)]
pub struct SchedulerStats {
    pub total_cycles: AtomicU64,
    pub total_conflicts: AtomicU64,
    pub total_errors: AtomicU64,
    pub consecutive_errors: AtomicU64,
    /// Completed poll-interval ticks (sync attempts), including those that
    /// skip work under the memory guard.
    pub poll_ticks: AtomicU64,
    /// Periodic DB maintenance passes (retention + audit prune).
    pub maintenance_runs: AtomicU64,
}

impl SchedulerStats {
    fn new() -> Self {
        Self {
            total_cycles: AtomicU64::new(0),
            total_conflicts: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            consecutive_errors: AtomicU64::new(0),
            poll_ticks: AtomicU64::new(0),
            maintenance_runs: AtomicU64::new(0),
        }
    }
}

/// Target spacing for periodic DB maintenance (~10 minutes).
const MAINTENANCE_CADENCE: Duration = Duration::from_secs(600);

/// True when enough monotonic time has passed since the last maintenance pass.
///
/// Callers check this on each poll tick. Intervals longer than the cadence
/// therefore run maintenance at least once per tick, and shorter intervals
/// stay bounded near ten minutes. Never divides by the poll interval, so a
/// valid interval above 600 seconds cannot become a zero divisor.
fn maintenance_due(elapsed_since_last: Duration) -> bool {
    elapsed_since_last >= MAINTENANCE_CADENCE
}

/// Closing admission and spawning/registering a child share one synchronous
/// critical section. No scheduler await can lose the durable stop request.
#[derive(Default)]
pub(crate) struct SchedulerShutdownGate {
    closed: AtomicBool,
    admission: std::sync::Mutex<()>,
    join_failures: std::sync::Mutex<Vec<String>>,
}

impl SchedulerShutdownGate {
    pub(crate) fn request_stop(&self) {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.closed.store(true, Ordering::SeqCst);
    }

    fn is_requested(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn record_sync_join_failure(&self, failure: String) {
        self.join_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(failure);
    }

    pub(crate) fn sync_join_failures(&self) -> Vec<String> {
        self.join_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[cfg(test)]
struct ReconcileBarrier {
    entered: Notify,
    release: Notify,
}

/// The sync scheduler.
///
/// Runs sync cycles on a timer and also listens for webhook-triggered
/// immediate sync requests. The sync engine's own lock prevents concurrent
/// cycles, so the scheduler simply skips if the engine reports already running.
#[allow(dead_code)]
pub struct Scheduler {
    /// Global sync engine (TOML-configured, backward compat).
    sync_engine: Arc<SyncEngine>,
    poll_interval: Duration,
    sync_rx: mpsc::Receiver<()>,
    ws_broadcast: broadcast::Sender<String>,
    stats: Arc<SchedulerStats>,
    import_progress: Arc<RwLock<ImportProgress>>,
    /// Database connection for listing repos and reading credentials.
    db: Arc<Database>,
    /// Global config (for data_dir, identity, etc.).
    app_config: AppConfig,
    /// Handles for in-flight sync tasks, for graceful shutdown.
    pub sync_handles: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Cached identity mapper (shared across all repo sync cycles).
    cached_identity_mapper: std::sync::OnceLock<Arc<IdentityMapper>>,
    /// Maximum RSS in bytes. Sync cycles are skipped when exceeded. 0 = disabled.
    memory_limit_bytes: u64,
    shutdown_gate: Arc<SchedulerShutdownGate>,
    /// When each pair's last cycle was started, by the inspection that
    /// started it, whether or not the cycle succeeded: a failed cycle on a
    /// slow pair is retried after the pair's interval, or at once by a
    /// webhook or manual request. Kept in memory: after a restart every
    /// pair is due.
    last_cycle_started: std::sync::Mutex<std::collections::HashMap<String, time::Instant>>,
    #[cfg(test)]
    reconcile_barrier: std::sync::Mutex<Option<Arc<ReconcileBarrier>>>,
    #[cfg(test)]
    repo_cycle_entries: Arc<AtomicU64>,
    #[cfg(test)]
    sync_task_spawns: Arc<AtomicU64>,
    #[cfg(test)]
    pair_vcs_preparations: AtomicU64,
}

/// The daemon memory limit in bytes. A value too large to convert means no
/// practical limit, never a wrapped (tiny or zero) one.
fn memory_limit_bytes(memory_limit_mb: u64) -> u64 {
    memory_limit_mb.saturating_mul(1024 * 1024)
}

/// What woke the scheduler to inspect the pairs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspection {
    /// The poll timer. Each pair waits out its own poll interval.
    Timer,
    /// A webhook or a manual sync request. Every pair is inspected now.
    Immediate,
}

/// How much longer a pair must wait on the timer, or `None` when it is due.
///
/// A pair interval no longer than the service interval is due on every
/// timer inspection (after rounding, so is one shorter than one and a half
/// service intervals), as is a pair with no cycle started since the daemon
/// came up. Timer inspections are a whole number of service intervals
/// apart, give or take the work done before each one, so the pair's
/// interval is rounded to the nearest inspection: half a service interval
/// of slack keeps a pair from slipping a whole extra inspection.
fn own_interval_wait(
    pair_interval_secs: i64,
    service_interval: Duration,
    last_started: Option<time::Instant>,
    now: time::Instant,
) -> Option<Duration> {
    let own = Duration::from_secs(u64::try_from(pair_interval_secs).ok()?);
    if own <= service_interval {
        return None;
    }
    let elapsed = now.checked_duration_since(last_started?)?;
    let slack = service_interval / 2;
    let remaining = own.checked_sub(elapsed + slack)?;
    (!remaining.is_zero()).then_some(remaining)
}

/// The configuration a pair's sync engine runs with: the service
/// configuration with the pair's own settings applied.
fn pair_engine_config(
    app_config: &AppConfig,
    repo: &reposync_core::models::Repository,
) -> AppConfig {
    app_config.for_pair(repo)
}

/// Record a transition, not a poll. The marker belongs to this registration
/// (not a reusable display id); commit it together with the audit event so
/// a failed insert is retried and a daemon restart cannot duplicate the row.
fn record_settings_transition(
    db: &Database,
    id: &str,
    problem: Option<&str>,
) -> Result<(), reposync_core::errors::DatabaseError> {
    db.transaction(|tx| {
        let scope = reposync_core::db::repo_scope_identity::repository_scope_uuid(tx, id)?;
        let key = format!("scheduler:settings-refusal:v1:{scope}");
        let Some(details) = problem else {
            tx.execute("DELETE FROM kv_state WHERE key=?1", [&key])?;
            return Ok(());
        };
        let now = Utc::now().to_rfc3339();
        let changed = tx.execute(
            "INSERT INTO kv_state (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at
             WHERE value<>excluded.value",
            rusqlite::params![key, details, now],
        )?;
        if changed != 0 {
            tx.execute(
                "INSERT INTO audit_log (action, author, details, created_at, success, repo_id)
                 VALUES ('sync_refused', 'scheduler', ?1, ?2, 0, ?3)",
                rusqlite::params![details, now, id],
            )?;
        }
        Ok(())
    })
}

impl Scheduler {
    pub fn new(
        sync_engine: Arc<SyncEngine>,
        poll_interval: Duration,
        sync_rx: mpsc::Receiver<()>,
        ws_broadcast: broadcast::Sender<String>,
        import_progress: Arc<RwLock<ImportProgress>>,
        db: Database,
        app_config: AppConfig,
    ) -> Self {
        let memory_limit_bytes = memory_limit_bytes(app_config.daemon.memory_limit_mb);
        Self {
            sync_engine,
            poll_interval,
            sync_rx,
            ws_broadcast,
            stats: Arc::new(SchedulerStats::new()),
            import_progress,
            db: Arc::new(db),
            app_config,
            sync_handles: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cached_identity_mapper: std::sync::OnceLock::new(),
            memory_limit_bytes,
            shutdown_gate: Arc::new(SchedulerShutdownGate::default()),
            last_cycle_started: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(test)]
            reconcile_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            repo_cycle_entries: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sync_task_spawns: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            pair_vcs_preparations: AtomicU64::new(0),
        }
    }

    pub(crate) fn shutdown_gate(&self) -> Arc<SchedulerShutdownGate> {
        Arc::clone(&self.shutdown_gate)
    }

    fn shutdown_requested(&self) -> bool {
        self.shutdown_gate.is_requested()
    }

    /// The registry lock is acquired before spawning. A stop racing with that
    /// lock refuses the factory without invoking it. Once admitted, factory
    /// invocation, spawn and registration contain no await and are serialized
    /// with closing the gate.
    async fn spawn_registered_sync<F, M>(&self, make_work: M) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
        M: FnOnce() -> F + Send,
    {
        let mut handles = self.sync_handles.lock().await;
        let mut index = 0;
        while index < handles.len() {
            if handles[index].is_finished() {
                // Keep the handle in its registry until Ready is observed.
                // Cancellation of this borrowed join leaves it owned here.
                let end = (&mut handles[index]).await;
                let observed = handles.swap_remove(index);
                drop(observed);
                if let Err(error) = end {
                    let failure = format!("per-repo sync task join failed: {error}");
                    error!(%failure);
                    self.shutdown_gate.record_sync_join_failure(failure);
                }
            } else {
                index += 1;
            }
        }
        let _admission = match self.shutdown_gate.admission.lock() {
            Ok(guard) => guard,
            Err(_) => {
                // An interrupted admission critical section is not permission
                // to start another writer.
                self.shutdown_gate.closed.store(true, Ordering::SeqCst);
                error!("scheduler admission lock poisoned; refusing sync task");
                return false;
            }
        };
        if self.shutdown_requested() {
            return false;
        }
        handles.reserve(1);
        let work = make_work();
        handles.push(tokio::spawn(work));
        #[cfg(test)]
        self.sync_task_spawns.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// Main scheduler loop.
    ///
    /// Runs until the `shutdown` notify fires, then returns so the caller
    /// can perform a clean shutdown.
    pub async fn run(&mut self, shutdown: Arc<Notify>) {
        if self.shutdown_requested() {
            return;
        }
        info!(
            poll_interval_secs = self.poll_interval.as_secs(),
            "scheduler started"
        );

        let mut interval = time::interval(self.poll_interval);
        // The first tick fires immediately; consume it to allow the system
        // time to fully start before the first sync.
        interval.tick().await;

        // Maintenance is driven by a monotonic deadline, not tick-count
        // division of 600 / poll_interval (that truncated to zero for any
        // valid interval above ten minutes and panicked on checked_rem).
        let mut last_maintenance_at = time::Instant::now();

        loop {
            if self.shutdown_requested() {
                break;
            }
            tokio::select! {
                biased;
                // Shutdown signal takes priority
                _ = shutdown.notified() => {
                    self.shutdown_gate.request_stop();
                    info!("scheduler received shutdown signal");
                    break;
                }
                // Regular polling interval
                _ = interval.tick() => {
                    self.handle_interval_tick(&mut last_maintenance_at).await;
                }
                // Webhook-triggered immediate sync. GitHub `forced` is only a
                // hint on the webhook; this runs the same inspection as polling.
                Some(()) = self.sync_rx.recv() => {
                    // Signals that queued while waiting are folded into this
                    // one inspection; one arriving while it runs queues the next.
                    let folded = drain_queued_webhooks(&mut self.sync_rx);
                    if folded > 0 {
                        debug!(folded, "folded queued webhook signals into one inspection");
                    }
                    self.handle_webhook_tick().await;
                    // Reset the interval so we don't sync again too soon
                    interval.reset();
                }
            }
        }

        info!("scheduler stopped");
    }

    /// One poll-interval tick: optional memory skip, sync, then maintenance
    /// if the monotonic deadline has been reached.
    async fn handle_interval_tick(&self, last_maintenance_at: &mut time::Instant) {
        if self.shutdown_requested() {
            return;
        }
        self.stats.poll_ticks.fetch_add(1, Ordering::SeqCst);

        if self.over_memory_limit() {
            return;
        }

        // Observe-first auto-reconcile for held import and external-write
        // journals, then per-repo sync cycles.
        self.maybe_auto_reconcile_held_operations().await;
        if self.shutdown_requested() {
            return;
        }
        self.maybe_run_repo_cycles().await;
        if self.shutdown_requested() {
            return;
        }

        let now = time::Instant::now();
        let elapsed = now
            .checked_duration_since(*last_maintenance_at)
            .unwrap_or(MAINTENANCE_CADENCE);
        if maintenance_due(elapsed) {
            self.run_periodic_maintenance();
            *last_maintenance_at = now;
        }
    }

    /// Memory guard: sync cycles are skipped while RSS exceeds the limit.
    fn over_memory_limit(&self) -> bool {
        if self.memory_limit_bytes == 0 {
            return false;
        }
        let rss = crate::memory::process_rss_bytes();
        if rss <= self.memory_limit_bytes {
            return false;
        }
        warn!(
            rss_mb = rss / 1024 / 1024,
            limit_mb = self.memory_limit_bytes / 1024 / 1024,
            "memory limit exceeded ({} MB > {} MB), skipping sync cycle",
            rss / 1024 / 1024,
            self.memory_limit_bytes / 1024 / 1024,
        );
        true
    }

    async fn handle_webhook_tick(&self) {
        if self.shutdown_requested() {
            return;
        }
        // A webhook or manual request starts the same work as a poll, so
        // the same memory guard applies.
        if self.over_memory_limit() {
            return;
        }
        info!("immediate sync requested via webhook (same polling inspection)");
        self.maybe_auto_reconcile_held_operations().await;
        if self.shutdown_requested() {
            return;
        }
        self.run_repo_cycles(Inspection::Immediate).await;
    }

    fn run_periodic_maintenance(&self) {
        self.stats.maintenance_runs.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.db.run_maintenance(90) {
            warn!("periodic maintenance failed: {}", e);
        }
        if let Err(e) = self.db.prune_audit_log(1000) {
            warn!("audit log pruning failed: {}", e);
        }
        if let Err(e) = self.db.prune_sign_in_audit(1000) {
            warn!("sign-in log pruning failed: {}", e);
        }
    }

    /// Attempt to run a sync cycle for the global engine.
    /// If the engine is already running or an import is in progress, skip.
    #[allow(dead_code)]
    async fn maybe_run_cycle(&self, trigger: &str) {
        // The legacy global engine has no repository identity to compare to a
        // held per-repository import, so fail closed while any hold exists.
        match self.db.has_any_active_import_operation() {
            Ok(true) => {
                info!(trigger, "skipping global sync while import work is held");
                return;
            }
            Err(e) => {
                error!(trigger, error = %e, "cannot establish import holds; refusing global sync");
                return;
            }
            Ok(false) => {}
        }
        match self.db.has_any_blocking_svn_commit_hold() {
            Ok(true) => {
                info!(
                    trigger,
                    "skipping global sync while a git-to-svn commit is held"
                );
                return;
            }
            Err(e) => {
                error!(
                    trigger,
                    error = %e,
                    "cannot establish git-to-svn holds; refusing global sync"
                );
                return;
            }
            Ok(false) => {}
        }
        // Skip sync cycles while an import is active to avoid concurrent
        // git repo access ("file changed before we could read it" errors).
        {
            let phase = self.import_progress.read().await.phase.clone();
            if !matches!(
                phase,
                ImportPhase::Idle
                    | ImportPhase::Completed
                    | ImportPhase::Failed
                    | ImportPhase::Cancelled
            ) {
                info!(trigger, ?phase, "skipping sync cycle: import in progress");
                return;
            }
        }

        // The sync engine has its own atomic lock; check it first.
        if self.sync_engine.is_running() {
            warn!(trigger, "skipping sync cycle: previous cycle still running");
            return;
        }

        let cycle_num = self.stats.total_cycles.fetch_add(1, Ordering::SeqCst) + 1;
        info!(cycle = cycle_num, trigger, "starting sync cycle");

        // Broadcast sync started
        let start_msg = serde_json::json!({
            "type": "sync_started",
            "cycle": cycle_num,
            "trigger": trigger,
        });
        let _ = self.ws_broadcast.send(start_msg.to_string());

        // Run the sync cycle directly on the main tokio runtime. The sync
        // engine's DB is separate from the web DB, so there's no mutex
        // contention. The only blocking I/O is libgit2 (brief) and SVN CLI
        // (async via tokio::process::Command).
        let engine = self.sync_engine.clone();
        let sched_stats = self.stats.clone();
        let ws = self.ws_broadcast.clone();

        tokio::spawn(async move {
            match engine.run_sync_cycle().await {
                Ok(sync_stats) => {
                    sched_stats.consecutive_errors.store(0, Ordering::SeqCst);
                    sched_stats
                        .total_conflicts
                        .fetch_add(sync_stats.conflicts_detected as u64, Ordering::SeqCst);

                    info!(
                        cycle = cycle_num,
                        svn_to_git = sync_stats.svn_to_git_count,
                        git_to_svn = sync_stats.git_to_svn_count,
                        conflicts = sync_stats.conflicts_detected,
                        auto_resolved = sync_stats.conflicts_auto_resolved,
                        "sync cycle completed successfully"
                    );

                    let end_msg = serde_json::json!({
                        "type": "sync_completed",
                        "cycle": cycle_num,
                        "svn_to_git": sync_stats.svn_to_git_count,
                        "git_to_svn": sync_stats.git_to_svn_count,
                        "conflicts": sync_stats.conflicts_detected,
                    });
                    let _ = ws.send(end_msg.to_string());
                }
                Err(e) => {
                    let errors = sched_stats.total_errors.fetch_add(1, Ordering::SeqCst) + 1;
                    let consecutive = sched_stats
                        .consecutive_errors
                        .fetch_add(1, Ordering::SeqCst)
                        + 1;
                    error!(
                        cycle = cycle_num,
                        error = %e,
                        total_errors = errors,
                        consecutive_errors = consecutive,
                        "sync cycle failed"
                    );

                    let err_msg = serde_json::json!({
                        "type": "sync_failed",
                        "cycle": cycle_num,
                        "error": e.to_string(),
                    });
                    let _ = ws.send(err_msg.to_string());
                }
            }
        });
    }

    /// On each scheduler tick, attempt observe-first reconciliation for held
    /// `import_operation_v1`, `svn_commit`, and `svn_to_git_push` journals
    /// before ordinary sync cycles.
    ///
    /// Frequency is bounded by the scheduler poll interval and the per-repository
    /// busy slot: at most one reconcile attempt per tick per repository, and no
    /// attempt while another writer holds the slot.
    async fn maybe_auto_reconcile_held_operations(&self) {
        if self.shutdown_requested() {
            return;
        }
        #[cfg(test)]
        {
            let barrier = self
                .reconcile_barrier
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(barrier) = barrier {
                barrier.entered.notify_one();
                barrier.release.notified().await;
            }
        }
        if self.shutdown_requested() {
            return;
        }
        {
            let phase = self.import_progress.read().await.phase.clone();
            if !matches!(
                phase,
                ImportPhase::Idle
                    | ImportPhase::Completed
                    | ImportPhase::Failed
                    | ImportPhase::Cancelled
            ) {
                debug!("skipping auto-reconcile: import in progress");
                return;
            }
        }

        if self.shutdown_requested() {
            return;
        }
        let repos = match self.db.list_repositories() {
            Ok(r) => r,
            Err(e) => {
                error!(error = %e, "failed to list repositories for auto-reconcile");
                return;
            }
        };

        for repo in repos {
            if self.shutdown_requested() {
                break;
            }
            if !repo.enabled {
                continue;
            }
            match reposync_core::auto_reconcile::repo_has_reconciliation_hold(&self.db, &repo.id) {
                Ok(true) => {}
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish reconciliation hold; skipping auto-reconcile");
                    continue;
                }
                Ok(false) => continue,
            }
            match self.db.managed_remove_blocks_new_work(&repo.id) {
                Ok(true) => {
                    debug!(repo_name = %repo.name, "skipping auto-reconcile: managed removal");
                    continue;
                }
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish removal hold; skipping auto-reconcile");
                    continue;
                }
                Ok(false) => {}
            }

            let busy_guard = match reposync_core::busy::try_acquire(&repo.id) {
                Some(g) => g,
                None => {
                    debug!(
                        repo_name = %repo.name,
                        "skipping auto-reconcile: writer busy"
                    );
                    continue;
                }
            };

            let git_repo_path = self
                .app_config
                .daemon
                .data_dir
                .join("repos")
                .join(&repo.id)
                .join("git-repo");

            if self.shutdown_requested() {
                break;
            }
            let reconciled = reposync_core::auto_reconcile::reconcile_held_external_writes_with_resolved_credentials(
                &self.db,
                &repo,
                Some(git_repo_path.as_path()),
            )
            .await;

            match reconciled {
                Ok(result) => {
                    for attempt in &result.attempts {
                        let action = if attempt.skipped {
                            "auto_reconcile_skipped"
                        } else if attempt.finalized {
                            "auto_reconcile_finalized"
                        } else if attempt.resume_authorized {
                            "auto_reconcile_resume_authorized"
                        } else {
                            "auto_reconcile_still_held"
                        };
                        let details = serde_json::json!({
                            "kind": match attempt.kind {
                                reposync_core::auto_reconcile::HeldExternalWriteKind::ImportOperation =>
                                    "import_operation",
                                reposync_core::auto_reconcile::HeldExternalWriteKind::GitToSvnCommit =>
                                    "git_to_svn_commit",
                                reposync_core::auto_reconcile::HeldExternalWriteKind::SvnToGitPush =>
                                    "svn_to_git_push",
                            },
                            "operation_id": attempt.operation_id,
                            "finalized": attempt.finalized,
                            "resume_authorized": attempt.resume_authorized,
                            "skipped": attempt.skipped,
                            "skip_reason": attempt.skip_reason,
                        })
                        .to_string();
                        let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                            action,
                            direction: None,
                            svn_rev: None,
                            git_sha: None,
                            author: Some("scheduler"),
                            details: Some(&details),
                            success: attempt.finalized || attempt.resume_authorized,
                            repo_id: Some(&repo.id),
                        });
                        info!(
                            repo_name = %repo.name,
                            operation_id = %attempt.operation_id,
                            finalized = attempt.finalized,
                            resume_authorized = attempt.resume_authorized,
                            skipped = attempt.skipped,
                            "auto-reconcile attempt completed"
                        );
                    }
                }
                Err(e) => {
                    error!(
                        repo_name = %repo.name,
                        error = %e,
                        "auto-reconcile failed"
                    );
                    let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                        action: "auto_reconcile_failed",
                        direction: None,
                        svn_rev: None,
                        git_sha: None,
                        author: Some("scheduler"),
                        details: Some(&e.to_string()),
                        success: false,
                        repo_id: Some(&repo.id),
                    });
                }
            }

            drop(busy_guard);
        }
    }

    /// The timer's inspection: each pair waits out its own poll interval.
    async fn maybe_run_repo_cycles(&self) {
        self.run_repo_cycles(Inspection::Timer).await;
    }

    /// Check all enabled repositories and spawn sync cycles for those that
    /// are due. On the timer a pair is due once its own
    /// `poll_interval_secs` has passed since its last cycle started. A
    /// webhook or manual wake inspects every pair at once.
    async fn run_repo_cycles(&self, inspection: Inspection) {
        let inspection_started = time::Instant::now();
        if self.shutdown_requested() {
            return;
        }
        #[cfg(test)]
        self.repo_cycle_entries.fetch_add(1, Ordering::SeqCst);
        // Skip while an import is active.
        {
            let phase = self.import_progress.read().await.phase.clone();
            if !matches!(
                phase,
                ImportPhase::Idle
                    | ImportPhase::Completed
                    | ImportPhase::Failed
                    | ImportPhase::Cancelled
            ) {
                debug!("skipping per-repo sync: import in progress");
                return;
            }
        }
        if self.shutdown_requested() {
            return;
        }
        let repos = match self.db.list_repositories() {
            Ok(r) => r,
            Err(e) => {
                error!(error = %e, "failed to list repositories for per-repo sync");
                return;
            }
        };

        let now = Utc::now();
        if let Ok(mut started) = self.last_cycle_started.lock() {
            started.retain(|id, _| repos.iter().any(|repo| &repo.id == id));
        }

        for repo in repos {
            if self.shutdown_requested() {
                break;
            }
            if !repo.enabled {
                continue;
            }
            match self.db.managed_remove_blocks_new_work(&repo.id) {
                Ok(true) => {
                    debug!(repo_name = %repo.name, "skipping repository held by managed removal");
                    continue;
                }
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish removal hold; refusing repository sync");
                    continue;
                }
                Ok(false) => {}
            }
            match self.db.active_import_operation(&repo.id) {
                Ok(Some(op)) => {
                    debug!(repo_name = %repo.name, operation_id = %op.id,
                        "skipping repository held by import operation");
                    continue;
                }
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish import hold; refusing repository sync");
                    continue;
                }
                Ok(None) => {}
            }
            match self.db.active_svn_commit_operation(&repo.id) {
                Ok(Some(op))
                    if op.state
                        == reposync_core::db::svn_commit_operations::SvnCommitOperationState::ReconciliationRequired
                        && !op.resume_authorized =>
                {
                    debug!(repo_name = %repo.name, operation_id = %op.id,
                        "skipping repository held by git-to-svn commit reconciliation");
                    continue;
                }
                Ok(Some(op)) if !op.state.is_terminal() => {
                    debug!(repo_name = %repo.name, operation_id = %op.id,
                        "skipping repository with an unfinished git-to-svn commit");
                    continue;
                }
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish git-to-svn hold; refusing repository sync");
                    continue;
                }
                Ok(_) => {}
            }
            match self.db.active_git_push_operation(&repo.id) {
                Ok(Some(op))
                    if op.state
                        == reposync_core::db::git_push_operations::GitPushOperationState::ReconciliationRequired
                        && !op.resume_authorized =>
                {
                    debug!(repo_name = %repo.name, operation_id = %op.id,
                        "skipping repository held by svn-to-git push reconciliation");
                    continue;
                }
                Ok(Some(op)) if !op.state.is_terminal() => {
                    debug!(repo_name = %repo.name, operation_id = %op.id,
                        "skipping repository with an unfinished svn-to-git push");
                    continue;
                }
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e,
                        "cannot establish svn-to-git hold; refusing repository sync");
                    continue;
                }
                Ok(_) => {}
            }
            // Circuit breaker: skip repos that have been paused due to permanent errors
            if repo.sync_status == "error_paused" {
                debug!(repo_name = %repo.name, "skipping: circuit breaker active (error_paused)");
                continue;
            }

            // A repo that has never been initialized must not be touched
            // by the scheduler. The scheduler only knows how to do
            // *incremental* sync from a watermark; bootstrapping a fresh
            // repo (initial clone, full history replay, credential
            // setup) is the job of the /api/repos/:id/import handler
            // and its `run_full_import` path. If last_sync_at is NULL
            // AND last_svn_rev is 0, the user hasn't kicked an import
            // yet — leave it alone, don't clone, don't sync, don't
            // take the busy slot.
            match resolve_repo_import_baseline(&self.db, &repo.id) {
                Ok(RepoImportBaseline::Pending) => {
                    debug!(
                        repo_name = %repo.name,
                        "skipping: repo has never been initialized (awaiting import)"
                    );
                    continue;
                }
                Ok(RepoImportBaseline::ReconciliationRequired { reason, detail }) => {
                    debug!(
                        repo_name = %repo.name,
                        reason = %reason,
                        detail = %detail,
                        "skipping: repo import baseline requires reconciliation"
                    );
                    continue;
                }
                Ok(RepoImportBaseline::Verified { .. }) => {}
                Err(error) => {
                    error!(
                        repo_name = %repo.name,
                        error = %error,
                        "cannot resolve import baseline; refusing repository sync"
                    );
                    continue;
                }
            }

            // Check if it's time to sync based on poll_interval_secs and last_sync_at.
            let interval_secs = if repo.poll_interval_secs > 0 {
                repo.poll_interval_secs
            } else {
                self.poll_interval.as_secs() as i64
            };

            // An operator's "sync now" request skips this wait once. Every
            // hold, pause and ownership check around it still applies.
            let manual_request = self.db.manual_sync_requested(&repo.id);
            if inspection == Inspection::Timer && !manual_request {
                let last_started = self
                    .last_cycle_started
                    .lock()
                    .ok()
                    .and_then(|started| started.get(&repo.id).copied());
                if let Some(wait) = own_interval_wait(
                    repo.poll_interval_secs,
                    self.poll_interval,
                    last_started,
                    inspection_started,
                ) {
                    debug!(
                        repo_name = %repo.name,
                        wait_secs = wait.as_secs(),
                        interval_secs,
                        "repo is waiting out its own poll interval"
                    );
                    continue;
                }
            }
            // A stored last sync time the scheduler can read also holds a
            // pair back on the timer. A webhook or manual wake does not wait.
            if let (Inspection::Timer, Some(last_sync)) = (inspection, repo.last_sync_at.as_ref()) {
                if let Ok(last) = chrono::DateTime::parse_from_rfc3339(last_sync) {
                    let elapsed = now.signed_duration_since(last);
                    if elapsed.num_seconds() < interval_secs && !manual_request {
                        debug!(
                            repo_name = %repo.name,
                            elapsed_secs = elapsed.num_seconds(),
                            interval_secs,
                            "repo not due for sync yet"
                        );
                        continue;
                    }
                }
            }

            let repo_id = repo.id.clone();
            let repo_name = repo.name.clone();

            // Keep this repository's held import or late-pair scope. Do not
            // take its writer capability or open a replacement database for it.
            // Unrelated repositories continue on the admitted handle's checks.
            if held_scope_blocks_replacement_open(&self.db, &repo_id, repo.parent_id.as_deref()) {
                debug!(
                    repo_id = %repo_id,
                    "skipping held scope without opening a replacement database"
                );
                continue;
            }

            // Older registrations can predate validation. Refuse the same
            // problem shown on the pair page before any credentials or VCS
            // preparation, even when the audit store is unavailable.
            let problem = repo.sync_configuration_problem();
            if let Err(error) = record_settings_transition(&self.db, &repo_id, problem.as_deref()) {
                error!(repo_id = %repo_id, %error, "could not record sync settings transition");
            }
            if let Some(problem) = problem {
                let setting = problem.split_whitespace().next().unwrap_or("settings");
                if setting == "git_branch" {
                    warn!(
                        repo_id = %repo_id, setting, %problem,
                        "Git branch name is not usable; skipping sync until the pair is corrected"
                    );
                } else {
                    warn!(
                        repo_id = %repo_id, setting, %problem,
                        "refusing repository sync until the pair is corrected"
                    );
                }
                continue;
            }

            // RS-C07 (#64): acquire exclusive writer ownership before any
            // mutable prep that touches this repo's Git/SVN working tree.
            let busy_guard = match reposync_core::busy::try_acquire(&repo_id) {
                Some(g) => g,
                None => {
                    debug!(
                        repo_name = %repo_name,
                        "refusing sync prep: writer busy (sync or import in progress)"
                    );
                    let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                        action: "sync_refused",
                        direction: None,
                        svn_rev: None,
                        git_sha: None,
                        author: Some("scheduler"),
                        details: Some("writer busy; refused mutable prep"),
                        success: false,
                        repo_id: Some(&repo_id),
                    });
                    continue;
                }
            };

            // Retain durable exclusion before credentials, clone, checkout or
            // HEAD preparation, then move this same capability into the worker.
            let writer_window = match reposync_core::db::ordinary_writer_windows::begin_shared_ordinary_writer_window(self.db.clone(), Some(&repo_id)) {
                Ok(window) => window,
                Err(error) => {
                    debug!(repo_name=%repo_name,%error,"refusing sync preparation: durable writer exclusion");
                    continue;
                }
            };

            // No Git or SVN operation for this pair precedes this point.
            #[cfg(test)]
            self.pair_vcs_preparations.fetch_add(1, Ordering::Relaxed);

            // Read credentials from kv_state.
            // Chain: repo_id → parent → grandparent → … → global
            let svn_password = self
                .db
                .resolve_credential_chain(&repo.id, "secret_svn_password");
            let git_token_state = self
                .db
                .resolve_credential_chain_state(&repo.id, "secret_git_token");
            let git_token = git_token_state.value.clone();

            debug!(
                repo_name = %repo.name,
                svn_password_found = svn_password.is_some(),
                git_token_found = git_token.is_some(),
                git_token_revoked = git_token_state.explicitly_revoked,
                "resolved credentials via chain"
            );

            // Build SVN URL: repo.svn_url + repo.svn_branch
            let svn_url = match reposync_core::svn::operand::configured_branch_url(
                &repo.svn_url,
                &repo.svn_branch,
            ) {
                Ok(url) => url,
                Err(error) => {
                    warn!(repo_id = %repo.id, error = %error, "invalid literal SVN branch; skipping sync");
                    continue;
                }
            };

            if svn_password.is_none() {
                warn!(
                    repo_name = %repo.name,
                    repo_id = %repo.id,
                    parent_id = ?repo.parent_id,
                    "SVN password not found via credential chain"
                );
            }

            let svn_client = SvnClient::new(
                &svn_url,
                &repo.svn_username,
                svn_password.as_deref().unwrap_or(""),
            );

            // Git repo path: {data_dir}/repos/{repo_id}/git-repo
            let git_repo_path = self
                .app_config
                .daemon
                .data_dir
                .join("repos")
                .join(&repo.id)
                .join("git-repo");

            // Derive the clone URL from the repo's git_api_url and git_repo.
            let clone_url = reposync_core::git::remote_url::derive_git_remote_url(
                &repo.git_api_url,
                None,
                &repo.git_repo,
            );

            let git_client = if git_repo_path.join(".git").exists() {
                match GitClient::new(&git_repo_path) {
                    Ok(c) => c,
                    Err(e) => {
                        error!(repo_name = %repo.name, error = %e, "failed to open git repo");
                        continue;
                    }
                }
            } else {
                // Ensure parent dir exists, then clone or init.
                if let Err(e) = std::fs::create_dir_all(&git_repo_path) {
                    error!(repo_name = %repo.name, error = %e, "failed to create git repo dir");
                    continue;
                }
                match GitClient::clone_repo(&clone_url, &git_repo_path, git_token.as_deref()) {
                    Ok(c) => c,
                    Err(e) => {
                        warn!(
                            repo_name = %repo.name,
                            error = %e,
                            "clone failed, initializing empty git repo"
                        );
                        let _ = tokio::process::Command::new("git")
                            .args(["init", "--initial-branch", &repo.git_branch])
                            .current_dir(&git_repo_path)
                            .output()
                            .await;
                        let _ = tokio::process::Command::new("git")
                            .args(["remote", "add", "origin", &clone_url])
                            .current_dir(&git_repo_path)
                            .output()
                            .await;
                        match GitClient::new(&git_repo_path) {
                            Ok(c) => c,
                            Err(e) => {
                                error!(
                                    repo_name = %repo.name,
                                    error = %e,
                                    "failed to open newly initialized git repo"
                                );
                                continue;
                            }
                        }
                    }
                }
            };

            // Hold the token in memory for Git subprocesses; the origin URL
            // stays free of credentials (and is cleared on revocation).
            reposync_core::git::apply_git_credential_chain_state_for_sync(
                &git_client,
                "origin",
                &git_token_state,
            )
            .ok();

            // Ensure HEAD is aligned with the configured branch. After
            // cloning an empty remote, libgit2 may leave HEAD pointing
            // at the wrong default branch name (e.g. master instead of
            // main). This is a no-op once a real commit exists.
            git_client.ensure_head_on_branch(&repo.git_branch).ok();

            // Reuse cached identity mapper when possible (P7 optimization).
            let identity_mapper = match self.cached_identity_mapper.get() {
                Some(cached) => cached.clone(),
                None => match IdentityMapper::new(&self.app_config.identity) {
                    Ok(m) => {
                        let arc = Arc::new(m);
                        let _ = self.cached_identity_mapper.set(arc.clone());
                        arc
                    }
                    Err(e) => {
                        error!(repo_name = %repo.name, error = %e, "failed to create identity mapper");
                        continue;
                    }
                },
            };

            // A held writer still in this process makes Database::new's startup
            // WAL checkpoint unsafe. Unrelated work waits for that release
            // instead of being suppressed by a durable journal alone.
            if busy_held_writer_blocks_replacement_open(&self.db) {
                debug!(
                    repo_id = %repo_id,
                    "refusing replacement database open while a held writer is busy"
                );
                continue;
            }

            // Open a per-engine DB connection.
            let db_path = self.app_config.daemon.data_dir.join("reposync.db");
            let engine_db = match Database::new(&db_path) {
                Ok(d) => d,
                Err(e) => {
                    error!(repo_name = %repo.name, error = %e, "failed to open DB for repo sync");
                    continue;
                }
            };

            let repo_config = pair_engine_config(&self.app_config, &repo);

            let mut engine = SyncEngine::new(
                repo_config,
                engine_db,
                svn_client,
                git_client,
                identity_mapper,
            );
            engine.set_repo_id(repo.id.clone());
            if repo.lfs_threshold_mb > 0 {
                let threshold_bytes = repo.lfs_threshold_bytes();
                engine.set_lfs_threshold_bytes(threshold_bytes);
                debug!(
                    repo_name = %repo.name,
                    lfs_threshold_mb = repo.lfs_threshold_mb,
                    lfs_threshold_bytes = threshold_bytes,
                    "LFS enforcement enabled for sync engine"
                );
            }

            // Parse and set path validation rules. NULL and [] are no
            // restriction. A value that is not a JSON array of strings must
            // not become that empty unrestricted list.
            let allowed_paths: Vec<String> = match repo.allowed_paths.as_deref() {
                None => Vec::new(),
                Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
                    Ok(paths) => {
                        #[cfg(test)]
                        if let Some(seen) = PARSED_ALLOWED_PATHS.get() {
                            if let Ok(mut seen) = seen.lock() {
                                seen.push((repo.id.clone(), paths.clone()));
                            }
                        }
                        paths
                    }
                    Err(error) => {
                        error!(
                            repo_name = %repo.name,
                            repo_id = %repo.id,
                            setting = "allowed_paths",
                            error = %error,
                            "allowed_paths must be a JSON array of strings ([] means no path restriction); refusing repository sync"
                        );
                        continue;
                    }
                },
            };
            let blocked_patterns: Vec<String> = match repo.blocked_patterns.as_deref() {
                None => Vec::new(),
                Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
                    Ok(patterns) => {
                        #[cfg(test)]
                        if let Some(seen) = PARSED_BLOCKED_PATTERNS.get() {
                            if let Ok(mut seen) = seen.lock() {
                                seen.push((repo.id.clone(), patterns.clone()));
                            }
                        }
                        patterns
                    }
                    Err(error) => {
                        error!(
                            repo_name = %repo.name,
                            repo_id = %repo.id,
                            setting = "blocked_patterns",
                            error = %error,
                            "blocked_patterns must be a JSON array of strings ([] means no blocked patterns); refusing repository sync"
                        );
                        continue;
                    }
                },
            };
            if !allowed_paths.is_empty() || !blocked_patterns.is_empty() {
                engine.set_path_rules(allowed_paths, blocked_patterns);
                debug!(repo_name = %repo.name, "path validation rules configured");
            }

            let ws = self.ws_broadcast.clone();

            if self.shutdown_requested() {
                break;
            }
            let make_sync = || {
                if let Ok(mut started) = self.last_cycle_started.lock() {
                    started.insert(repo_id.clone(), inspection_started);
                }
                if manual_request {
                    if let Err(error) = self.db.start_requested_manual_sync(&repo_id) {
                        warn!(repo_id = %repo_id, %error, "could not record the start of the requested sync");
                    }
                }
                info!(
                    repo_name = %repo_name,
                    repo_id = %repo_id,
                    manual_request,
                    "starting per-repo sync cycle"
                );
                async move {
                    // Move the busy guard into the task so it's released when
                    // the cycle finishes (including on panic).
                    let _busy_guard = busy_guard;
                    let result = engine
                        .run_sync_cycle_with_writer_window(writer_window)
                        .await;

                    // Access the engine's DB for circuit breaker updates
                    let engine_db = engine.db();

                    match &result {
                        Ok(sync_stats) => {
                            // Reset consecutive errors on success
                            let _ = engine_db.reset_consecutive_errors(&repo_id);

                            info!(
                                repo_name = %repo_name,
                                svn_to_git = sync_stats.svn_to_git_count,
                                git_to_svn = sync_stats.git_to_svn_count,
                                conflicts = sync_stats.conflicts_detected,
                                "per-repo sync cycle completed"
                            );

                            let msg = serde_json::json!({
                                "type": "repo_sync_completed",
                                "repo_id": repo_id,
                                "repo_name": repo_name,
                                "svn_to_git": sync_stats.svn_to_git_count,
                                "git_to_svn": sync_stats.git_to_svn_count,
                                "conflicts": sync_stats.conflicts_detected,
                                "messages": sync_stats.recent_messages,
                                "commits": sync_stats.synced_commits,
                            });
                            let _ = ws.send(msg.to_string());
                        }
                        Err(e) => {
                            error!(
                                repo_name = %repo_name,
                                error = %e,
                                "per-repo sync cycle failed"
                            );

                            // Circuit breaker: only count permanent errors
                            if e.is_permanent() {
                                if let Ok(count) = engine_db.increment_consecutive_errors(&repo_id)
                                {
                                    if count >= 3 {
                                        warn!(
                                            repo_name = %repo_name,
                                            repo_id = %repo_id,
                                            consecutive_errors = count,
                                            "circuit breaker triggered: pausing repo after {} permanent errors",
                                            count
                                        );
                                        let _ = engine_db.conn().execute(
                                            "UPDATE repositories SET sync_status = 'error_paused' WHERE id = ?1",
                                            rusqlite::params![&repo_id],
                                        );
                                    }
                                }
                            }

                            // Suppress Teams notifications for transient push failures
                            // (non-fast-forward). These auto-resolve on the next cycle
                            // after pulling the remote changes. Sending error cards for
                            // every transient conflict creates noise.
                            let error_str = e.to_string();
                            let is_transient = error_str.contains("non-fast-forward")
                                || error_str.contains("E155011")  // SVN "out of date"
                                || error_str.contains("E155010")  // SVN "node not found"
                                || error_str.contains("E150000")  // SVN "can't find parent"
                                || error_str.contains("out of date")
                                || error_str.contains("parent directory");

                            if is_transient {
                                info!(
                                    repo_name = %repo_name,
                                    "transient sync error — will retry next cycle: {}",
                                    &error_str[..error_str.len().min(100)]
                                );
                            } else {
                                let sanitized_error =
                                    reposync_core::errors::sanitize_error_message(&error_str);
                                let msg = serde_json::json!({
                                    "type": "repo_sync_failed",
                                    "repo_id": repo_id,
                                    "repo_name": repo_name,
                                    "error": sanitized_error,
                                    "is_permanent": e.is_permanent(),
                                });
                                let _ = ws.send(msg.to_string());
                            }
                        }
                    }

                    // busy guard drops here, releasing the slot.
                }
            };
            let admitted = self.spawn_registered_sync(make_sync).await;
            if !admitted {
                break;
            }
        }
    }
}

/// Successful `blocked_patterns` parses observed by the loader tests.
/// Absent unless a test installs it, so other scheduler tests are unchanged.
#[cfg(test)]
static PARSED_BLOCKED_PATTERNS: std::sync::OnceLock<std::sync::Mutex<Vec<(String, Vec<String>)>>> =
    std::sync::OnceLock::new();

/// Successful `allowed_paths` parses observed by the loader tests.
#[cfg(test)]
static PARSED_ALLOWED_PATHS: std::sync::OnceLock<std::sync::Mutex<Vec<(String, Vec<String>)>>> =
    std::sync::OnceLock::new();

#[cfg(all(test, unix))]
mod r23_restored_database;

#[cfg(test)]
#[path = "scheduler/pair_settings_tests.rs"]
mod pair_settings_tests;

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use reposync_core::config::IdentityConfig;
    use reposync_core::models::Repository;

    #[tokio::test]
    async fn held_partial_import_is_skipped_on_actual_scheduler_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let config_file = tmp.path().join("config.toml");
        std::fs::write(&config_file, format!("[daemon]\ndata_dir = \"{}\"\n[svn]\nurl = \"file:///nonexistent\"\nusername = \"fixture\"\n[github]\nrepo = \"local/fixture\"\n", tmp.path().display())).unwrap();
        let config = AppConfig::load_from_file(&config_file).unwrap();
        let db_path = tmp.path().join("reposync.db");
        let db = Database::new(&db_path).unwrap();
        db.initialize().unwrap();
        let now = Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: "held-repo".into(),
            name: "held".into(),
            svn_url: "file:///nonexistent".into(),
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "gitea".into(),
            git_api_url: "file:///nonexistent".into(),
            git_repo: "local/fixture".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 1,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 2,
            last_git_sha: "verified-old".into(),
            last_sync_at: Some("2000-01-01T00:00:00Z".into()),
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        let operation = db
            .create_import_operation("held-repo", "legacy", "request", "target")
            .unwrap();
        db.finish_import_operation(
            "held-repo",
            &operation.id,
            reposync_core::db::import_operations::ImportOperationState::Cancelled,
            "verified partial prefix remains",
        )
        .unwrap();
        let dummy_git = tmp.path().join("dummy-git");
        assert!(std::process::Command::new("git")
            .args(["init", dummy_git.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        let engine = SyncEngine::new(
            config.clone(),
            Database::in_memory().unwrap(),
            SvnClient::new("file:///nonexistent", "fixture", ""),
            GitClient::new(&dummy_git).unwrap(),
            Arc::new(IdentityMapper::new(&IdentityConfig::default()).unwrap()),
        );
        let (_, rx) = mpsc::channel(1);
        let (ws, _) = broadcast::channel(1);
        let scheduler = Scheduler::new(
            Arc::new(engine),
            Duration::from_secs(1),
            rx,
            ws,
            Arc::new(RwLock::new(ImportProgress::default())),
            db,
            config,
        );
        scheduler.maybe_run_repo_cycles().await;
        assert!(scheduler.sync_handles.lock().await.is_empty());
        assert!(!tmp.path().join("repos/held-repo/git-repo").exists());
        assert_eq!(
            scheduler.db.get_repo_watermark("held-repo").unwrap(),
            (2, "verified-old".into())
        );
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64A_SCHEDULER",
            "operation_id":operation.id,"checkpoint":2,"worker_spawned":false,"workdir_created":false})
        );
    }

    fn insert_due_repo(db: &Database, repo_id: &str, enabled: bool) {
        let now = Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: repo_id.into(),
            name: repo_id.into(),
            svn_url: "file:///nonexistent".into(),
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "gitea".into(),
            git_api_url: "file:///nonexistent".into(),
            git_repo: format!("local/{repo_id}"),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 1,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 2,
            last_git_sha: "verified-old".into(),
            last_sync_at: Some("2000-01-01T00:00:00Z".into()),
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        db.set_state(&format!("last_svn_rev_{repo_id}"), "2")
            .unwrap();
    }

    fn init_git_repo(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(path)
            .status()
            .unwrap()
            .success());
    }

    async fn replay_hold_lets_unrelated_repo_run(enabled_a: bool) {
        let suffix = if enabled_a { "on" } else { "off" };
        let repo_a = format!("repo-a-{suffix}");
        let repo_b = format!("repo-b-{suffix}");
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) = scheduler_fixture(&tmp, &repo_b, "2000-01-01T00:00:00Z");
        init_git_repo(&tmp.path().join("repos").join(&repo_b).join("git-repo"));
        insert_due_repo(&scheduler.db, &repo_a, enabled_a);
        init_git_repo(&tmp.path().join("repos").join(&repo_a).join("git-repo"));
        let mut operation = scheduler
            .db
            .create_late_pair_publish_operation(
                &repo_a,
                "user",
                "request-a",
                "fingerprint-a",
                "feature-a",
                "branches/feature-a",
                &"a".repeat(40),
                &"b".repeat(40),
                1,
                1,
                "v1",
            )
            .unwrap();
        operation.state =
            reposync_core::db::late_pair_publish_operations::LatePairPublishState::ReplayInProgress;
        operation.outcome_detail = Some("replay failed before writer release".into());
        let operation = scheduler
            .db
            .update_late_pair_publish_operation(operation)
            .unwrap();
        assert!(reposync_core::busy::try_acquire(&repo_a).is_some());
        assert!(!super::busy_held_writer_blocks_replacement_open(
            &scheduler.db
        ));
        assert!(super::held_scope_blocks_replacement_open(
            &scheduler.db,
            &repo_a,
            None
        ));

        for _ in 0..2 {
            scheduler
                .db
                .conn()
                .execute(
                    "UPDATE repositories SET last_sync_at=?1, sync_status='idle', consecutive_errors=0 WHERE id=?2",
                    rusqlite::params!["2000-01-01T00:00:00Z", repo_b],
                )
                .unwrap();
            scheduler.maybe_auto_reconcile_held_operations().await;
            scheduler.maybe_run_repo_cycles().await;
            let handles: Vec<_> = scheduler.sync_handles.lock().await.drain(..).collect();
            assert_eq!(
                handles.len(),
                1,
                "initialized due B should reach execution while A stays held"
            );
            for handle in handles {
                let _ = handle.await;
            }
            let held = scheduler
                .db
                .latest_late_pair_publish_operation(&repo_a)
                .unwrap()
                .unwrap();
            assert_eq!(held.id, operation.id);
            assert_eq!(
                held.state,
                reposync_core::db::late_pair_publish_operations::LatePairPublishState::ReplayInProgress
            );
            assert_eq!(
                held.outcome_detail.as_deref(),
                Some("replay failed before writer release")
            );
            assert!(reposync_core::busy::try_acquire(&repo_a).is_some());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn released_replay_hold_lets_unrelated_due_repo_execute() {
        replay_hold_lets_unrelated_repo_run(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disabled_replay_hold_does_not_block_unrelated_due_repo() {
        replay_hold_lets_unrelated_repo_run(false).await;
    }

    pub(super) fn scheduler_fixture(
        tmp: &tempfile::TempDir,
        repo_id: &str,
        last_sync_at: &str,
    ) -> (Scheduler, std::path::PathBuf) {
        let config_file = tmp.path().join("config.toml");
        std::fs::write(
            &config_file,
            format!(
                "[daemon]\ndata_dir = \"{}\"\n[svn]\nurl = \"file:///nonexistent\"\nusername = \"fixture\"\n[github]\nrepo = \"local/fixture\"\n",
                tmp.path().display()
            ),
        )
        .unwrap();
        let config = AppConfig::load_from_file(&config_file).unwrap();
        let db_path = tmp.path().join("reposync.db");
        let db = Database::new(&db_path).unwrap();
        db.initialize().unwrap();
        let now = Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: repo_id.into(),
            name: "fixture".into(),
            svn_url: "file:///nonexistent".into(),
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "gitea".into(),
            git_api_url: "file:///nonexistent".into(),
            git_repo: "local/fixture".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 1,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: true,
            created_by: None,
            parent_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_svn_rev: 2,
            last_git_sha: "verified-old".into(),
            last_sync_at: Some(last_sync_at.into()),
            sync_status: "idle".into(),
            total_syncs: 0,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        })
        .unwrap();
        db.set_state(&format!("last_svn_rev_{repo_id}"), "2")
            .unwrap();
        let dummy_git = tmp.path().join("dummy-git");
        assert!(std::process::Command::new("git")
            .args(["init", dummy_git.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        let engine = SyncEngine::new(
            config.clone(),
            Database::in_memory().unwrap(),
            SvnClient::new("file:///nonexistent", "fixture", ""),
            GitClient::new(&dummy_git).unwrap(),
            Arc::new(IdentityMapper::new(&IdentityConfig::default()).unwrap()),
        );
        let (_, rx) = mpsc::channel(1);
        let (ws, _) = broadcast::channel(1);
        let git_repo_path = tmp.path().join("repos").join(repo_id).join("git-repo");
        let scheduler = Scheduler::new(
            Arc::new(engine),
            Duration::from_secs(1),
            rx,
            ws,
            Arc::new(RwLock::new(ImportProgress::default())),
            db,
            config,
        );
        (scheduler, git_repo_path)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rs113_actual_scheduler_selects_literal_branch_not_decoded_decoy() {
        check_literal_branch_sync("rs113-scheduler", false).await;
    }

    pub(super) async fn check_literal_branch_sync(id: &str, exercise_refusal: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let (mut scheduler, git_path) = scheduler_fixture(&tmp, id, "2000-01-01T00:00:00Z");
        scheduler.app_config.identity.email_domain = Some("example.invalid".into());
        let repository = tmp.path().join("svn");
        assert!(std::process::Command::new("svnadmin")
            .arg("create")
            .arg(&repository)
            .status()
            .unwrap()
            .success());
        let svnlook_uuid = std::process::Command::new("svnlook")
            .arg("uuid")
            .arg(&repository)
            .output()
            .expect("svnlook uuid of this scheduler fixture repository");
        assert!(
            svnlook_uuid.status.success(),
            "svnlook uuid failed for {}: {}",
            repository.display(),
            String::from_utf8_lossy(&svnlook_uuid.stderr)
        );
        let captured_uuid = String::from_utf8(svnlook_uuid.stdout)
            .expect("scheduler fixture SVN UUID is utf-8")
            .trim_end_matches(['\r', '\n'])
            .to_string();
        assert!(
            !captured_uuid.is_empty(),
            "scheduler fixture SVN UUID is empty for {}",
            repository.display()
        );
        reposync_core::db::lineage_checkpoints::record_independently_established_svn_uuid(
            &scheduler.db,
            id,
            &captured_uuid,
        )
        .unwrap_or_else(|error| {
            panic!("record independently established SVN UUID for {id}: {error}")
        });
        let root_url = format!("file://{}", repository.display());
        let svn = SvnClient::new(&root_url, "fixture", "");
        let wc = tmp.path().join("wc");
        svn.checkout_head(&wc).await.unwrap();
        let confined = reposync_core::svn::working_copy::ConfinedWorkingCopy::open(&wc).unwrap();
        for (name, bytes) in [
            (
                "branches/a%40b 雪#?/identity.txt",
                b"intended before\n".as_slice(),
            ),
            (
                "branches/a@b 雪#?/identity.txt",
                b"untouched decoy\n".as_slice(),
            ),
        ] {
            confined.write_file(name, bytes).unwrap();
            svn.add_with_retry(&wc, &[name]).await.unwrap();
        }
        let baseline = svn
            .commit(&wc, "distinct branch identities", "fixture")
            .await
            .unwrap();
        let bare_path = tmp.path().join("local/fixture.git");
        std::fs::create_dir_all(bare_path.parent().unwrap()).unwrap();
        fn git_at(path: &std::path::Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .current_dir(path)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        }
        git_at(tmp.path(), &["init", "--bare", bare_path.to_str().unwrap()]);
        std::fs::create_dir_all(&git_path).unwrap();
        git_at(&git_path, &["init"]);
        git_at(&git_path, &["config", "user.name", "Fixture"]);
        git_at(
            &git_path,
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(git_path.join("identity.txt"), "intended before\n").unwrap();
        git_at(&git_path, &["add", "--", "identity.txt"]);
        git_at(&git_path, &["commit", "-m", "verified fixture baseline"]);
        git_at(&git_path, &["branch", "-M", "main"]);
        git_at(
            &git_path,
            &["remote", "add", "origin", bare_path.to_str().unwrap()],
        );
        git_at(&git_path, &["push", "origin", "main"]);
        let oid = git_at(&git_path, &["rev-parse", "HEAD"]);
        let mut repo = scheduler.db.get_repository(id).unwrap().unwrap();
        repo.svn_url = root_url.clone();
        repo.svn_branch = "branches/a%40b 雪#?".into();
        repo.git_api_url = format!("file://{}", tmp.path().display());
        repo.last_svn_rev = baseline;
        repo.last_git_sha = oid.to_string();
        scheduler.db.update_repository(&repo).unwrap();
        let now = Utc::now();
        reposync_core::echo_receipt_scope::write_scoped_last_git_sha_kv(
            &scheduler.db.conn(),
            id,
            &oid.to_string(),
            &now.to_rfc3339(),
        )
        .unwrap();
        scheduler
            .db
            .set_state(&format!("last_svn_rev_{id}"), &baseline.to_string())
            .unwrap();
        scheduler
            .db
            .insert_sync_record(&reposync_core::models::SyncRecord {
                id: uuid::Uuid::new_v4().to_string(),
                repo_id: Some(id.into()),
                svn_revision: Some(baseline),
                git_hash: Some(oid.to_string()),
                direction: reposync_core::models::SyncDirection::SvnToGit,
                author: "fixture".into(),
                message: "verified fixture baseline".into(),
                timestamp: now,
                synced_at: now,
                status: reposync_core::models::SyncRecordStatus::Applied,
            })
            .unwrap();
        confined
            .write_file("branches/a%40b 雪#?/identity.txt", b"intended after\n")
            .unwrap();
        let revision = svn
            .commit(&wc, "intended branch only", "fixture")
            .await
            .unwrap();
        if exercise_refusal {
            super::pair_settings_tests::check_refusal_then_repair(&scheduler, &repo).await;
            assert_eq!(git_at(&git_path, &["rev-parse", "HEAD"]), oid);
            assert_eq!(git_at(&bare_path, &["rev-parse", "refs/heads/main"]), oid);
            assert_eq!(svn.info().await.unwrap().latest_rev, revision);
        }
        scheduler.maybe_run_repo_cycles().await;
        let mut handles = scheduler.sync_handles.lock().await;
        assert_eq!(handles.len(), 1, "actual scheduler must admit this worker");
        assert_eq!(scheduler.pair_vcs_preparations.load(Ordering::Relaxed), 1);
        (&mut handles[0]).await.unwrap();
        handles.clear();
        let observed_repo = scheduler.db.get_repository(id).unwrap().unwrap();
        assert_eq!(
            observed_repo.total_errors,
            0,
            "{observed_repo:?}; audit={:?}",
            scheduler.db.list_audit_log(10, 0).unwrap()
        );
        assert_eq!(
            std::fs::read(git_path.join("identity.txt")).unwrap(),
            b"intended after\n"
        );
        let checkpoint = scheduler.db.get_repo_watermark(id).unwrap();
        assert_eq!(checkpoint.0, revision);
        assert_ne!(checkpoint.1, oid.to_string());
        let applied: i64 = scheduler.db.conn().query_row("SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND svn_rev=?2 AND git_sha=?3 AND direction='svn_to_git' AND status='applied'",rusqlite::params![id,revision,checkpoint.1],|r|r.get(0)).unwrap();
        assert_eq!(applied, 1);
        assert_eq!(
            svn.cat("branches/a@b 雪#?/identity.txt", revision)
                .await
                .unwrap(),
            "untouched decoy\n"
        );
        assert_eq!(svn.info().await.unwrap().latest_rev, revision);
    }

    #[tokio::test]
    async fn candidate_64c07_busy_refusal_skips_mutable_prep_without_workdir() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, git_repo_path) =
            scheduler_fixture(&tmp, "busy-repo", "2000-01-01T00:00:00Z");
        let guard = reposync_core::busy::try_acquire("busy-repo").unwrap();
        assert!(!git_repo_path.exists());

        scheduler.maybe_run_repo_cycles().await;

        assert!(scheduler.sync_handles.lock().await.is_empty());
        assert!(
            !git_repo_path.exists(),
            "scheduler must not create git workdir while writer is busy"
        );
        assert_eq!(
            scheduler.db.get_repo_watermark("busy-repo").unwrap(),
            (2, "verified-old".into())
        );
        let audit = scheduler
            .db
            .list_audit_log(10, 0)
            .unwrap()
            .into_iter()
            .find(|entry| entry.action == "sync_refused")
            .expect("busy refusal must be recorded durably");
        assert!(audit
            .details
            .as_deref()
            .unwrap_or("")
            .contains("writer busy"));
        drop(guard);
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64C07_BUSY_SKIP",
            "workdir_created":false,"worker_spawned":false,"audit_action":"sync_refused"})
        );
    }

    #[tokio::test]
    async fn candidate_64c07_busy_refusal_leaves_existing_workdir_pristine() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, git_repo_path) =
            scheduler_fixture(&tmp, "pristine-repo", "2000-01-01T00:00:00Z");
        std::fs::create_dir_all(&git_repo_path).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "--initial-branch", "main"])
            .current_dir(&git_repo_path)
            .status()
            .unwrap()
            .success());
        std::fs::write(git_repo_path.join("sentinel.txt"), "unchanged").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "sentinel.txt"])
            .current_dir(&git_repo_path)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["commit", "-m", "baseline"])
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@test")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@test")
            .current_dir(&git_repo_path)
            .status()
            .unwrap()
            .success());
        let head_before = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&git_repo_path)
            .output()
            .unwrap();
        let guard = reposync_core::busy::try_acquire("pristine-repo").unwrap();

        scheduler.maybe_run_repo_cycles().await;

        assert!(scheduler.sync_handles.lock().await.is_empty());
        let head_after = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&git_repo_path)
            .output()
            .unwrap();
        assert_eq!(head_before.stdout, head_after.stdout);
        assert_eq!(
            std::fs::read_to_string(git_repo_path.join("sentinel.txt")).unwrap(),
            "unchanged"
        );
        drop(guard);
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64C07_PRISTINE_WC",
            "head_unchanged":true,"sentinel_unchanged":true,"worker_spawned":false})
        );
    }

    #[tokio::test]
    async fn candidate_64e_import_auto_reconcile_skips_when_writer_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) = scheduler_fixture(&tmp, "held-import-auto", "2000-01-01T00:00:00Z");
        let operation = scheduler
            .db
            .create_import_operation("held-import-auto", "legacy", "request", "fp")
            .unwrap();
        scheduler
            .db
            .finish_import_operation(
                "held-import-auto",
                &operation.id,
                reposync_core::db::import_operations::ImportOperationState::ReconciliationRequired,
                "lost reply",
            )
            .unwrap();
        assert_eq!(
            scheduler
                .db
                .active_import_operation("held-import-auto")
                .unwrap()
                .unwrap()
                .state,
            reposync_core::db::import_operations::ImportOperationState::ReconciliationRequired
        );
        let guard = reposync_core::busy::try_acquire("held-import-auto").unwrap();

        scheduler.maybe_auto_reconcile_held_operations().await;

        let audit = scheduler.db.list_audit_log(20, 0).unwrap();
        assert!(
            !audit
                .iter()
                .any(|entry| entry.action.starts_with("auto_reconcile")),
            "busy writer must defer import auto-reconcile until the slot is free"
        );
        drop(guard);
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64E_IMPORT_BUSY_DEFER","auto_reconcile_attempted":false})
        );
    }

    #[tokio::test]
    async fn candidate_64f_partial_import_with_resume_authorized_still_blocks_scheduler() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) =
            scheduler_fixture(&tmp, "held-import-resume-auth", "2000-01-01T00:00:00Z");
        let operation = scheduler
            .db
            .create_import_operation("held-import-resume-auth", "legacy", "request", "fp")
            .unwrap();
        scheduler
            .db
            .start_import_operation("held-import-resume-auth", &operation.id)
            .unwrap();
        scheduler
            .db
            .note_import_total("held-import-resume-auth", &operation.id, 52)
            .unwrap();
        scheduler
            .db
            .note_import_local(
                "held-import-resume-auth",
                &operation.id,
                50,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                50,
                50,
            )
            .unwrap();
        scheduler
            .db
            .begin_import_publication(
                "held-import-resume-auth",
                &operation.id,
                "refs/heads/main",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .unwrap();
        scheduler
            .db
            .confirm_import_publication(
                "held-import-resume-auth",
                &operation.id,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .unwrap();
        scheduler
            .db
            .finish_import_operation(
                "held-import-resume-auth",
                &operation.id,
                reposync_core::db::import_operations::ImportOperationState::ReconciliationRequired,
                "partial import held",
            )
            .unwrap();
        let mut held = scheduler
            .db
            .get_import_operation("held-import-resume-auth", &operation.id)
            .unwrap()
            .unwrap();
        held.resume_authorized = true;
        held.last_confirmed_svn_rev = Some(50);
        held.last_confirmed_git_sha = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
        scheduler
            .db
            .conn()
            .execute(
                "UPDATE kv_state SET value=?1 WHERE key=?2",
                rusqlite::params![
                    serde_json::to_string(&held).unwrap(),
                    format!("import_operation_v1:document:{}", operation.id)
                ],
            )
            .unwrap();

        scheduler.maybe_run_repo_cycles().await;

        assert!(scheduler.sync_handles.lock().await.is_empty());
        assert_eq!(
            scheduler
                .db
                .get_repo_watermark("held-import-resume-auth")
                .unwrap(),
            (2, "verified-old".into())
        );
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({
                "case":"64F_PARTIAL_RESUME_AUTH_STILL_BLOCKED",
                "operation_id":operation.id,
                "resume_authorized":true,
                "checkpoint":2,
                "worker_spawned":false
            })
        );
    }

    #[tokio::test]
    async fn candidate_64e_held_import_blocks_scheduler_sync_without_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) = scheduler_fixture(&tmp, "held-import-block", "2000-01-01T00:00:00Z");
        let operation = scheduler
            .db
            .create_import_operation("held-import-block", "legacy", "request", "fp")
            .unwrap();
        scheduler
            .db
            .finish_import_operation(
                "held-import-block",
                &operation.id,
                reposync_core::db::import_operations::ImportOperationState::ReconciliationRequired,
                "lost reply",
            )
            .unwrap();

        scheduler.maybe_run_repo_cycles().await;

        assert!(scheduler.sync_handles.lock().await.is_empty());
        assert_eq!(
            scheduler
                .db
                .get_repo_watermark("held-import-block")
                .unwrap(),
            (2, "verified-old".into())
        );
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({
                "case":"64E_IMPORT_CYCLE_BLOCKED",
                "operation_id":operation.id,
                "resume_authorized":false,
                "worker_spawned":false
            })
        );
    }

    #[tokio::test]
    async fn candidate_64d_auto_reconcile_skips_when_writer_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) = scheduler_fixture(&tmp, "held-auto", "2000-01-01T00:00:00Z");
        use reposync_core::db::git_push_operations::{GitPushIntent, GitPushOperationState};
        let intent = GitPushIntent {
            repo_id: "held-auto",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: "dddddddddddddddddddddddddddddddddddddddd",
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        };
        let push = scheduler.db.begin_svn_to_git_push(intent).unwrap();
        scheduler
            .db
            .hold_svn_to_git_reconciliation("held-auto", &push.id, "lost reply")
            .unwrap();
        assert_eq!(
            scheduler
                .db
                .active_git_push_operation("held-auto")
                .unwrap()
                .unwrap()
                .state,
            GitPushOperationState::ReconciliationRequired
        );
        let guard = reposync_core::busy::try_acquire("held-auto").unwrap();

        scheduler.maybe_auto_reconcile_held_operations().await;

        let audit = scheduler.db.list_audit_log(20, 0).unwrap();
        assert!(
            !audit
                .iter()
                .any(|entry| entry.action.starts_with("auto_reconcile")),
            "busy writer must defer auto-reconcile until the slot is free"
        );
        drop(guard);
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64D_BUSY_DEFER","auto_reconcile_attempted":false})
        );
    }

    #[tokio::test]
    async fn candidate_64d_auto_reconcile_records_attempt_without_workdir() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, _) = scheduler_fixture(&tmp, "held-no-wc", "2000-01-01T00:00:00Z");
        use reposync_core::db::git_push_operations::{GitPushIntent, GitPushOperationState};
        let intent = GitPushIntent {
            repo_id: "held-no-wc",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: "dddddddddddddddddddddddddddddddddddddddd",
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        };
        let push = scheduler.db.begin_svn_to_git_push(intent).unwrap();
        scheduler
            .db
            .hold_svn_to_git_reconciliation("held-no-wc", &push.id, "lost reply")
            .unwrap();
        assert_eq!(
            scheduler
                .db
                .active_git_push_operation("held-no-wc")
                .unwrap()
                .unwrap()
                .state,
            GitPushOperationState::ReconciliationRequired
        );

        scheduler.maybe_auto_reconcile_held_operations().await;

        let audit = scheduler
            .db
            .list_audit_log(20, 0)
            .unwrap()
            .into_iter()
            .find(|entry| entry.action == "auto_reconcile_skipped")
            .expect("auto-reconcile must record a skipped attempt when git workdir is absent");
        assert!(audit
            .details
            .as_deref()
            .unwrap_or("")
            .contains("git workdir unavailable"));
        assert_eq!(
            scheduler
                .db
                .active_git_push_operation("held-no-wc")
                .unwrap()
                .unwrap()
                .state,
            GitPushOperationState::ReconciliationRequired
        );
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64D_NO_WORKDIR","audit_action":"auto_reconcile_skipped"})
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn candidate_64c07_acquire_precedes_clone_prep_on_due_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let (scheduler, git_repo_path) =
            scheduler_fixture(&tmp, "due-repo", "2000-01-01T00:00:00Z");
        assert!(!git_repo_path.exists());

        scheduler.maybe_run_repo_cycles().await;

        // Without a competing writer, ownership is acquired before clone/init
        // prep and the cycle proceeds far enough to create the workdir.
        assert!(
            git_repo_path.exists(),
            "due repo should acquire ownership then perform mutable prep"
        );
        let handles: Vec<_> = scheduler.sync_handles.lock().await.drain(..).collect();
        assert!(
            !handles.is_empty(),
            "sync worker should spawn only after ownership is held through prep"
        );
        for handle in handles {
            let _ = handle.await;
        }
        eprintln!(
            "RELIABILITY_EVIDENCE {}",
            serde_json::json!({"case":"64C07_ACQUIRE_BEFORE_PREP",
            "workdir_created":true,"worker_spawned":true})
        );
    }
}

#[cfg(test)]
#[path = "scheduler/pair_refresh_tests.rs"]
mod pair_refresh_tests;

#[cfg(test)]
#[path = "scheduler/maintenance_cadence_tests.rs"]
mod maintenance_cadence_tests;

#[cfg(test)]
#[path = "scheduler/blocked_patterns_tests.rs"]
mod blocked_patterns_tests;

#[cfg(test)]
#[path = "scheduler/allowed_paths_tests.rs"]
mod allowed_paths_tests;

#[cfg(test)]
#[path = "scheduler/git_branch_guard_tests.rs"]
mod git_branch_guard_tests;

#[cfg(test)]
#[path = "scheduler/manual_sync_request_tests.rs"]
mod manual_sync_request_tests;

#[cfg(test)]
#[path = "scheduler/own_poll_interval_tests.rs"]
mod own_poll_interval_tests;

#[cfg(test)]
#[path = "scheduler/pair_engine_config_tests.rs"]
mod pair_engine_config_tests;

#[cfg(all(test, unix))]
#[path = "scheduler/notification_isolation_tests.rs"]
mod notification_isolation_tests;

/// UNRUN. Source-only regression for BOB-RS216-001. Not executed here.
#[cfg(test)]
mod shutdown_admission_tests {
    use super::*;
    use reposync_core::config::IdentityConfig;
    use std::time::Duration;

    fn test_scheduler(
        poll: Duration,
        sync_rx: mpsc::Receiver<()>,
    ) -> (tempfile::TempDir, Scheduler) {
        let tmp = tempfile::tempdir().unwrap();
        let config_file = tmp.path().join("config.toml");
        std::fs::write(
            &config_file,
            format!(
                "[daemon]\ndata_dir = \"{}\"\nmemory_limit_mb = 0\n[svn]\nurl = \"file:///nonexistent\"\nusername = \"fixture\"\n[github]\nrepo = \"local/fixture\"\n",
                tmp.path().display()
            ),
        )
        .unwrap();
        let config = AppConfig::load_from_file(&config_file).unwrap();
        let db = Database::new(&tmp.path().join("reposync.db")).unwrap();
        db.initialize().unwrap();
        let dummy_git = tmp.path().join("dummy-git");
        assert!(std::process::Command::new("git")
            .args(["init", dummy_git.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        let engine = SyncEngine::new(
            config.clone(),
            Database::in_memory().unwrap(),
            SvnClient::new("file:///nonexistent", "fixture", ""),
            GitClient::new(&dummy_git).unwrap(),
            Arc::new(IdentityMapper::new(&IdentityConfig::default()).unwrap()),
        );
        let (ws, _) = broadcast::channel(1);
        let scheduler = Scheduler::new(
            Arc::new(engine),
            poll,
            sync_rx,
            ws,
            Arc::new(RwLock::new(ImportProgress::default())),
            db,
            config,
        );
        (tmp, scheduler)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_flag_before_run_admits_nothing() {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, mut scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        scheduler.shutdown_gate().request_stop();
        scheduler.run(Arc::new(Notify::new())).await;
        assert_eq!(scheduler.repo_cycle_entries.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.sync_task_spawns.load(Ordering::SeqCst), 0);
        assert!(scheduler.sync_handles.lock().await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cooperative_shutdown_finishes_before_the_deadline() {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, mut scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        let gate = scheduler.shutdown_gate();
        let notify = Arc::new(Notify::new());
        let notify_run = Arc::clone(&notify);
        let handles = Arc::clone(&scheduler.sync_handles);
        let entries = Arc::clone(&scheduler.repo_cycle_entries);
        let mut task = crate::OwnedShutdownTask::new(
            "cooperative scheduler",
            tokio::spawn(async move {
                scheduler.run(notify_run).await;
            }),
        );
        let mut recorded = Vec::new();
        let outcome = crate::stop_scheduler_and_drain_sync_tasks(
            crate::SchedulerStopContext {
                notify: &notify,
                gate: &gate,
                sync_handles: &handles,
            },
            &mut task,
            Duration::from_secs(2),
            None,
            &mut |_level, reason| recorded.push(reason.to_string()),
            &mut || panic!("cooperative shutdown must not time out"),
            Duration::from_millis(50),
        )
        .await;
        assert!(outcome.failure.is_none());
        assert!(!outcome.stop_timeout_recorded);
        assert!(outcome.terminated_before_drain);
        assert!(task.join_observed());
        assert!(recorded.is_empty());
        assert_eq!(entries.load(Ordering::SeqCst), 0);
        assert!(handles.lock().await.is_empty());
    }

    #[tokio::test]
    async fn queued_webhook_signals_fold_into_one_inspection() {
        let (tx, mut rx) = mpsc::channel(16);
        for _ in 0..16 {
            tx.try_send(()).unwrap();
        }
        rx.recv().await.unwrap();
        assert_eq!(drain_queued_webhooks(&mut rx), 15);
        assert_eq!(drain_queued_webhooks(&mut rx), 0);
        // A signal sent after the drain is kept for the next inspection.
        tx.try_send(()).unwrap();
        assert_eq!(drain_queued_webhooks(&mut rx), 1);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn shutdown_during_reconcile_does_not_admit_and_drains_after_exit() {
        let barrier = Arc::new(ReconcileBarrier {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(()).expect("webhook slot");
        let (_tmp, mut scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        *scheduler.reconcile_barrier.lock().unwrap() = Some(Arc::clone(&barrier));
        let gate = scheduler.shutdown_gate();
        let notify = Arc::new(Notify::new());
        let notify_run = Arc::clone(&notify);
        let handles = Arc::clone(&scheduler.sync_handles);
        let entries = Arc::clone(&scheduler.repo_cycle_entries);
        let spawns = Arc::clone(&scheduler.sync_task_spawns);
        let release = Arc::new(Notify::new());
        let child_release = Arc::clone(&release);
        handles.lock().await.push(tokio::spawn(async move {
            child_release.notified().await;
        }));
        let mut task = crate::OwnedShutdownTask::new(
            "reconcile scheduler",
            tokio::spawn(async move {
                scheduler.run(notify_run).await;
            }),
        );
        tokio::time::timeout(Duration::from_secs(2), barrier.entered.notified())
            .await
            .unwrap();
        let mut recorded = Vec::new();
        let mut deadline_callbacks = 0;
        let stop_started = tokio::time::Instant::now();
        let outcome = crate::stop_scheduler_and_drain_sync_tasks(
            crate::SchedulerStopContext {
                notify: &notify,
                gate: &gate,
                sync_handles: &handles,
            },
            &mut task,
            Duration::from_millis(50),
            None,
            &mut |_level, reason| recorded.push(reason.to_string()),
            &mut || {
                deadline_callbacks += 1;
                let owned = handles
                    .try_lock()
                    .expect("no child snapshot before scheduler join");
                assert_eq!(owned.len(), 1);
                assert!(!owned[0].is_finished());
                drop(owned);
                barrier.release.notify_one();
                release.notify_one();
            },
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(deadline_callbacks, 1);
        assert_eq!(stop_started.elapsed(), Duration::from_millis(50));
        let (_, expected) = reposync_web::scheduler_failure_from_stop_timeout();
        assert_eq!(recorded, vec![expected.clone()]);
        assert_eq!(outcome.failure.as_deref(), Some(expected.as_str()));
        assert!(outcome.stop_timeout_recorded);
        assert!(outcome.terminated_before_drain);
        assert!(task.join_observed());
        assert_eq!(outcome.drained_sync_tasks, 1);
        assert_eq!(outcome.unresolved_sync_tasks, 0);
        assert_eq!(entries.load(Ordering::SeqCst), 0);
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert!(handles.lock().await.is_empty());
        drop(tx);
    }

    async fn stop_inline_reconcile(webhook: bool) {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        let barrier = Arc::new(ReconcileBarrier {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *scheduler.reconcile_barrier.lock().unwrap() = Some(Arc::clone(&barrier));
        let scheduler = Arc::new(scheduler);
        let run = Arc::clone(&scheduler);
        let mut task = crate::OwnedShutdownTask::new(
            "inline scheduler arm",
            tokio::spawn(async move {
                if webhook {
                    run.handle_webhook_tick().await;
                } else {
                    let mut maintenance = time::Instant::now() - MAINTENANCE_CADENCE;
                    run.handle_interval_tick(&mut maintenance).await;
                }
            }),
        );
        tokio::time::timeout(Duration::from_secs(2), barrier.entered.notified())
            .await
            .unwrap();
        scheduler.shutdown_gate().request_stop();
        barrier.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scheduler.repo_cycle_entries.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.sync_task_spawns.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.stats.maintenance_runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interval_stop_during_inline_reconcile_closes_later_admission() {
        stop_inline_reconcile(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn webhook_stop_during_inline_reconcile_closes_later_admission() {
        stop_inline_reconcile(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_while_waiting_for_registry_lock_refuses_unpolled_child() {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        let polled = Arc::new(AtomicBool::new(false));
        let child_polled = Arc::clone(&polled);
        let prepared = Arc::new(AtomicBool::new(false));
        let factory_prepared = Arc::clone(&prepared);
        let locked = scheduler.sync_handles.lock().await;
        let admission = scheduler.spawn_registered_sync(move || {
            factory_prepared.store(true, Ordering::SeqCst);
            async move {
                child_polled.store(true, Ordering::SeqCst);
            }
        });
        tokio::pin!(admission);
        tokio::select! {
            biased;
            _ = &mut admission => panic!("registry lock must precede spawn"),
            _ = tokio::task::yield_now() => {}
        }
        scheduler.shutdown_gate().request_stop();
        assert!(!prepared.load(Ordering::SeqCst));
        assert!(!polled.load(Ordering::SeqCst));
        drop(locked);
        assert!(!admission.await);
        assert!(!prepared.load(Ordering::SeqCst));
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(scheduler.sync_task_spawns.load(Ordering::SeqCst), 0);
        assert!(scheduler.sync_handles.lock().await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitted_child_is_registered_before_stop_snapshot() {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        let release = Arc::new(Notify::new());
        let child_release = Arc::clone(&release);
        let prepared = Arc::new(AtomicBool::new(false));
        let factory_prepared = Arc::clone(&prepared);
        let child_prepared = Arc::clone(&prepared);
        assert!(
            scheduler
                .spawn_registered_sync(move || {
                    factory_prepared.store(true, Ordering::SeqCst);
                    async move {
                        assert!(child_prepared.load(Ordering::SeqCst));
                        child_release.notified().await;
                    }
                })
                .await
        );
        assert!(prepared.load(Ordering::SeqCst));
        scheduler.shutdown_gate().request_stop();
        assert_eq!(scheduler.sync_handles.lock().await.len(), 1);
        assert_eq!(scheduler.sync_task_spawns.load(Ordering::SeqCst), 1);
        release.notify_one();
        let report = crate::drain_owned_tasks(
            &scheduler.sync_handles,
            "registered child regression",
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(report.owned, 1);
        assert!(!report.timed_out);
        assert_eq!(report.unresolved, 0);
        assert!(report.join_failures.is_empty());
    }

    /// Intentional injected panic; the join failure must remain observable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finished_sync_panic_is_observed_before_handle_removal() {
        let (_tx, rx) = mpsc::channel(1);
        let (_tmp, scheduler) = test_scheduler(Duration::from_secs(3600), rx);
        assert!(
            scheduler
                .spawn_registered_sync(|| async {
                    panic!("RS112 expected child panic");
                })
                .await
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if scheduler.sync_handles.lock().await[0].is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(scheduler.spawn_registered_sync(|| async {}).await);
        let failures = scheduler.shutdown_gate().sync_join_failures();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("panic"));
        scheduler.shutdown_gate().request_stop();
        let report = crate::drain_owned_tasks(
            &scheduler.sync_handles,
            "post-panic child regression",
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(report.owned, 1);
        assert_eq!(report.unresolved, 0);
        assert!(report.join_failures.is_empty());
        assert_eq!(scheduler.shutdown_gate().sync_join_failures(), failures);
    }
}
