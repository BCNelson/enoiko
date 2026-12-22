//! Shared PostgreSQL `LISTEN/NOTIFY` dispatcher for dirty-queue workers.
//!
//! Holds a single dedicated [`PgListener`] connection outside the pool budget
//! (so it never steals a slot from `maintenance_max_connections`) and fans out
//! PostgreSQL notifications for `tree_etag_dirty` and `search_index_dirty` to
//! lightweight in-process [`QueueWakeup`] handles.
//!
//! Design properties:
//! * **No missed wakeups during work**: [`tokio::sync::Notify::notify_one`]
//!   stores a single permit when no waiter is parked yet, so a notification
//!   arriving while a worker is draining immediately triggers one follow-up
//!   drain when the worker loops back to `wait_next`.
//! * **Automatic fallback when degraded**: while the listener connection is
//!   down, `listener_healthy` is `false` and [`QueueWakeup::wait_next`] polls
//!   at `degraded_poll` (the configured flush interval). On reconnect it flips
//!   `listener_healthy` back to `true` and wakes every channel once to drain
//!   anything enqueued during the outage.
//! * **Self-healing backoff**: reconnects with `1s -> 2s -> 5s -> 15s -> 30s`
//!   backoff, never exiting unless the Tokio runtime shuts down.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

/// PostgreSQL channel notified by `trg_notify_tree_etag_dirty`.
pub const CHANNEL_TREE_ETAG_DIRTY: &str = "tree_etag_dirty";

/// PostgreSQL channel notified by `trg_notify_search_index_dirty`.
pub const CHANNEL_SEARCH_INDEX_DIRTY: &str = "search_index_dirty";

/// Backoff steps between listener reconnect attempts.
const RECONNECT_BACKOFF_SECS: &[u64] = &[1, 2, 5, 15, 30];

/// Per-channel wakeup handle handed to a background queue worker.
#[derive(Clone, Debug)]
pub struct QueueWakeup {
    notify: Arc<Notify>,
    listener_healthy: Arc<AtomicBool>,
}

impl QueueWakeup {
    /// Construct a handle paired with an explicit health flag. Primarily used
    /// by unit tests; production code obtains handles from
    /// [`PgQueueNotifier::spawn`].
    pub fn new(notify: Arc<Notify>, listener_healthy: Arc<AtomicBool>) -> Self {
        Self {
            notify,
            listener_healthy,
        }
    }

    /// Trigger a wakeup directly (used by the listener on NOTIFY / reconnect
    /// and by tests).
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    /// Wait until the worker should perform its next drain pass.
    ///
    /// * If a notification arrives (or a stored permit is waiting): sleeps
    ///   for `coalesce` so bursts merge into a single batch, then returns.
    ///   When `coalesce` is zero, returns immediately.
    /// * If the listener is **healthy** and quiet: returns after
    ///   `fallback_idle` as a low-frequency safety net.
    /// * If the listener is **degraded** (disconnected / reconnecting): polls
    ///   every `degraded_poll` so queue latency stays bounded.
    pub async fn wait_next(
        &self,
        coalesce: Duration,
        fallback_idle: Duration,
        degraded_poll: Duration,
    ) {
        let timeout = if self.listener_healthy.load(Ordering::Acquire) {
            fallback_idle
        } else {
            degraded_poll
        };

        if tokio::time::timeout(timeout, self.notify.notified())
            .await
            .is_ok()
            && !coalesce.is_zero()
        {
            tokio::time::sleep(coalesce).await;
        }
    }
}

/// Shared `PgListener` supervisor fanning out notifications to queue workers.
pub struct PgQueueNotifier {
    tree_etag: QueueWakeup,
    search_index: QueueWakeup,
}

impl PgQueueNotifier {
    /// Create the wakeup handles and spawn the background listener task.
    ///
    /// Starts with `listener_healthy = false` so workers immediately operate
    /// in degraded polling mode until the first `LISTEN` succeeds.
    pub fn spawn(pool: Arc<PgPool>) -> Self {
        let listener_healthy = Arc::new(AtomicBool::new(false));
        let tree_etag = QueueWakeup::new(Arc::new(Notify::new()), listener_healthy.clone());
        let search_index = QueueWakeup::new(Arc::new(Notify::new()), listener_healthy.clone());

        let tree_etag_tx = tree_etag.clone();
        let search_index_tx = search_index.clone();
        let healthy = listener_healthy;

        tokio::spawn(async move {
            Self::run_listener(pool, healthy, tree_etag_tx, search_index_tx).await;
        });

        Self {
            tree_etag,
            search_index,
        }
    }

    pub fn tree_etag_wakeup(&self) -> QueueWakeup {
        self.tree_etag.clone()
    }

    pub fn search_index_wakeup(&self) -> QueueWakeup {
        self.search_index.clone()
    }

    async fn run_listener(
        pool: Arc<PgPool>,
        listener_healthy: Arc<AtomicBool>,
        tree_etag: QueueWakeup,
        search_index: QueueWakeup,
    ) {
        let mut backoff_idx = 0usize;

        loop {
            match Self::connect_and_listen(&pool).await {
                Ok(mut listener) => {
                    backoff_idx = 0;
                    listener_healthy.store(true, Ordering::Release);
                    // Drain anything that landed while the listener was down.
                    tree_etag.wake();
                    search_index.wake();
                    info!(
                        "PostgreSQL queue listener active on channels: {}, {}",
                        CHANNEL_TREE_ETAG_DIRTY, CHANNEL_SEARCH_INDEX_DIRTY
                    );

                    loop {
                        match listener.recv().await {
                            Ok(notification) => match notification.channel() {
                                CHANNEL_TREE_ETAG_DIRTY => {
                                    debug!("NOTIFY received on {CHANNEL_TREE_ETAG_DIRTY}");
                                    tree_etag.wake();
                                }
                                CHANNEL_SEARCH_INDEX_DIRTY => {
                                    debug!("NOTIFY received on {CHANNEL_SEARCH_INDEX_DIRTY}");
                                    search_index.wake();
                                }
                                other => {
                                    debug!("Ignoring unexpected PG NOTIFY channel: {other}");
                                }
                            },
                            Err(e) => {
                                listener_healthy.store(false, Ordering::Release);
                                warn!(
                                    "PostgreSQL queue listener disconnected (falling back to polling): {e}"
                                );
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    listener_healthy.store(false, Ordering::Release);
                    let wait_secs = RECONNECT_BACKOFF_SECS[backoff_idx];
                    warn!(
                        "PostgreSQL queue listener connect failed (retrying in {wait_secs}s, polling fallback active): {e}"
                    );
                    backoff_idx = (backoff_idx + 1).min(RECONNECT_BACKOFF_SECS.len() - 1);
                    tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                }
            }
        }
    }

    async fn connect_and_listen(pool: &PgPool) -> Result<PgListener, sqlx::Error> {
        let mut listener = PgListener::connect_with(pool).await?;
        listener
            .listen_all([CHANNEL_TREE_ETAG_DIRTY, CHANNEL_SEARCH_INDEX_DIRTY])
            .await?;
        Ok(listener)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test]
    async fn wait_next_wakes_on_notify_and_coalesces_when_healthy() {
        let notify = Arc::new(Notify::new());
        let healthy = Arc::new(AtomicBool::new(true));
        let wakeup = QueueWakeup::new(notify, healthy);

        let w = wakeup.clone();
        let handle = tokio::spawn(async move {
            let start = Instant::now();
            w.wait_next(
                Duration::from_millis(40),
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .await;
            start.elapsed()
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        wakeup.wake();
        // Second wake inside the coalesce window must merge without losing semantics.
        wakeup.wake();

        let elapsed = handle.await.unwrap();
        assert!(
            elapsed >= Duration::from_millis(45),
            "expected coalescing wait, got {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "expected prompt wakeup instead of fallback timeout, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn wait_next_consumes_stored_permit_without_waiting() {
        let wakeup = QueueWakeup::new(Arc::new(Notify::new()), Arc::new(AtomicBool::new(true)));
        wakeup.wake();

        let start = Instant::now();
        wakeup
            .wait_next(
                Duration::ZERO,
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .await;
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "stored permit should return immediately"
        );
    }

    #[tokio::test]
    async fn wait_next_polls_at_degraded_interval_when_unhealthy() {
        let wakeup = QueueWakeup::new(Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));

        let start = Instant::now();
        wakeup
            .wait_next(
                Duration::ZERO,
                Duration::from_secs(10),
                Duration::from_millis(40),
            )
            .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(30) && elapsed < Duration::from_millis(500),
            "expected degraded poll interval (~40ms), got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn wait_next_returns_on_fallback_idle_when_healthy_and_quiet() {
        let wakeup = QueueWakeup::new(Arc::new(Notify::new()), Arc::new(AtomicBool::new(true)));

        let start = Instant::now();
        wakeup
            .wait_next(
                Duration::ZERO,
                Duration::from_millis(40),
                Duration::from_secs(10),
            )
            .await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(30) && elapsed < Duration::from_millis(500),
            "expected fallback idle timeout (~40ms), got {elapsed:?}"
        );
    }
}
