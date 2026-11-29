//! A pair waits out its own poll interval on the timer. Webhooks and manual
//! requests still inspect it at once.
//! Fixtures are local temp dirs and `file://` URLs only.
use super::allowed_paths_tests::{capture, due_scheduler, logged, spawned, stored, DueRepo};
use super::*;

const STARTED: &str = "starting per-repo sync cycle";
const WAITING: &str = "repo is waiting out its own poll interval";

/// A pair whose own interval is far longer than the service interval and
/// whose stored `last_sync_at` never holds it back, as in production.
fn slow_pair(id: &'static str) -> (tempfile::TempDir, Scheduler) {
    let (tmp, scheduler) = due_scheduler(&[DueRepo {
        id,
        name: id,
        allowed_paths: None,
        blocked_patterns: None,
    }]);
    let mut repo = stored(&scheduler, id);
    repo.poll_interval_secs = 3600;
    scheduler.db.update_repository(&repo).unwrap();
    (tmp, scheduler)
}

async fn inspect(scheduler: &Scheduler, inspection: Inspection) -> String {
    let (buf, _guard) = capture();
    scheduler.run_repo_cycles(inspection).await;
    let _ = spawned(scheduler).await;
    let log = buf.lock().expect("log buffer").clone();
    log
}

#[test]
fn a_pair_waits_only_for_an_interval_longer_than_the_service_interval() {
    let service = Duration::from_secs(60);
    let now = time::Instant::now() + Duration::from_secs(10_000);
    let ago = |secs: u64| Some(now - Duration::from_secs(secs));

    // No cycle started since the daemon came up: due.
    assert_eq!(own_interval_wait(300, service, None, now), None);
    // An interval no longer than the service interval is due every time.
    assert_eq!(own_interval_wait(60, service, ago(1), now), None);
    assert_eq!(own_interval_wait(15, service, ago(1), now), None);
    assert_eq!(own_interval_wait(0, service, ago(1), now), None);
    assert_eq!(own_interval_wait(-5, service, ago(1), now), None);
    // A longer interval waits until it has passed.
    assert_eq!(
        own_interval_wait(300, service, ago(120), now),
        Some(Duration::from_secs(150))
    );
    assert_eq!(own_interval_wait(300, service, ago(300), now), None);
    assert_eq!(own_interval_wait(300, service, ago(900), now), None);
    // The inspection that lands a moment early still counts, so the pair
    // does not slip a whole extra service interval.
    assert_eq!(own_interval_wait(300, service, ago(295), now), None);
    assert_eq!(own_interval_wait(300, service, ago(271), now), None);
    assert!(own_interval_wait(300, service, ago(240), now).is_some());
    // The interval is rounded to the nearest inspection, never to none.
    assert!(own_interval_wait(80, service, ago(1), now).is_some());
    assert_eq!(own_interval_wait(80, service, ago(60), now), None);
    assert_eq!(own_interval_wait(89, service, ago(60), now), None);
    assert_eq!(
        own_interval_wait(91, service, ago(60), now),
        Some(Duration::from_secs(1))
    );
    // A last start in the future (clock oddity) never locks the pair out.
    let later = Some(now + Duration::from_secs(50));
    assert_eq!(own_interval_wait(300, service, later, now), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_timer_starts_a_slow_pair_once_per_own_interval() {
    let id = "own-interval-timer";
    let (_tmp, scheduler) = slow_pair(id);

    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, STARTED, id), "{log}");

    // The next timer inspections come long before the pair's interval.
    for _ in 0..2 {
        let log = inspect(&scheduler, Inspection::Timer).await;
        assert!(logged(&log, WAITING, id), "{log}");
        assert!(!logged(&log, STARTED, id), "{log}");
    }

    // Once the interval has passed since that start, the timer starts it.
    // (A short interval here, so the test never subtracts more than the
    // machine's uptime from a monotonic clock.)
    let mut repo = stored(&scheduler, id);
    repo.poll_interval_secs = 10;
    scheduler.db.update_repository(&repo).unwrap();
    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, WAITING, id), "{log}");
    let earlier = time::Instant::now() - Duration::from_secs(11);
    scheduler
        .last_cycle_started
        .lock()
        .unwrap()
        .insert(id.into(), earlier);
    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, STARTED, id), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_wake_does_not_wait_for_the_pair_interval() {
    let id = "own-interval-webhook";
    let (_tmp, scheduler) = slow_pair(id);

    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, STARTED, id), "{log}");
    let log = inspect(&scheduler, Inspection::Immediate).await;
    assert!(logged(&log, STARTED, id), "{log}");
    assert!(!logged(&log, WAITING, id), "{log}");

    // The webhook cycle counts as the pair's last start for the timer.
    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, WAITING, id), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_request_skips_the_pair_interval_once_on_the_timer() {
    let id = "own-interval-manual";
    let (_tmp, scheduler) = slow_pair(id);

    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, STARTED, id), "{log}");
    scheduler.db.request_manual_sync(id).unwrap();
    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, STARTED, id), "{log}");
    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, WAITING, id), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_on_the_service_interval_runs_on_every_timer_inspection() {
    let id = "own-interval-default";
    let (_tmp, scheduler) = due_scheduler(&[DueRepo {
        id,
        name: id,
        allowed_paths: None,
        blocked_patterns: None,
    }]);
    for _ in 0..2 {
        let log = inspect(&scheduler, Inspection::Timer).await;
        assert!(logged(&log, STARTED, id), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_pair_is_forgotten() {
    let id = "own-interval-gone";
    let (_tmp, scheduler) = slow_pair(id);
    scheduler
        .last_cycle_started
        .lock()
        .unwrap()
        .insert("no-such-pair".into(), time::Instant::now());
    let _ = inspect(&scheduler, Inspection::Timer).await;
    let started = scheduler.last_cycle_started.lock().unwrap();
    assert!(started.contains_key(id));
    assert!(!started.contains_key("no-such-pair"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_wake_does_not_wait_for_a_readable_last_sync_time() {
    let id = "own-interval-last-sync";
    let (_tmp, scheduler) = slow_pair(id);
    let mut repo = stored(&scheduler, id);
    repo.last_sync_at = Some(Utc::now().to_rfc3339());
    scheduler.db.update_repository(&repo).unwrap();

    let log = inspect(&scheduler, Inspection::Timer).await;
    assert!(logged(&log, "repo not due for sync yet", id), "{log}");
    assert!(!logged(&log, STARTED, id), "{log}");
    let log = inspect(&scheduler, Inspection::Immediate).await;
    assert!(logged(&log, STARTED, id), "{log}");
}
