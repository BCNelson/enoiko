//! Drains `plugin.deliveries`: claim, run in a worker, record the outcome.
//!
//! A dedicated loop rather than a JobRegistry tenant: it is a queue drainer,
//! not something an operator triggers (docs/architecture/jobs.md § When does a
//! background loop belong here?).
//!
//! - **Fair across plugins.** Each claim takes ONE delivery from the next
//!   enabled plugin in rotation, so a plugin with a deep backlog cannot hold
//!   the runner while another plugin's deliveries wait. Within one plugin,
//!   deliveries run highest priority first, then oldest.
//! - **Bounded.** At most `max_concurrent_invocations` deliveries run at
//!   once; the rest wait as rows, holding nothing.
//! - **Disabled plugins keep their deliveries.** The rotation covers enabled
//!   plugins only, so a disabled plugin's rows stay queued and run when it is
//!   enabled again.
//! - **Crash-safe.** A claimed row carries a lease. A runner that dies leaves
//!   it to [`PgDeliveryQueue::reclaim_expired`], which this loop calls
//!   periodically, so a delivery is never lost — at worst delivered twice.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use super::delivery_queue::{AttemptResult, ClaimedDelivery, PgDeliveryQueue};
use super::manager::ExtismPluginManager;
use super::runtime::InvokeOutcome;
use crate::application::ports::plugin_ports::DeliveryState;

/// How long a claim is leased. A run is bounded well below this by the
/// supervisor's own deadlines (worker start, compile, invocation timeout), so
/// an expired lease means the runner itself is gone.
pub const LEASE: Duration = Duration::from_secs(300);
/// Fallback poll when no notification arrives: picks up retries whose backoff
/// has elapsed and rows enqueued by another server instance.
const POLL: Duration = Duration::from_secs(2);
/// How often expired leases are recovered.
const RECLAIM_EVERY: Duration = Duration::from_secs(30);

pub struct DeliveryRunner {
    queue: Arc<PgDeliveryQueue>,
    manager: Arc<ExtismPluginManager>,
    concurrency: Arc<Semaphore>,
}

impl DeliveryRunner {
    pub fn new(
        queue: Arc<PgDeliveryQueue>,
        manager: Arc<ExtismPluginManager>,
        max_concurrent: usize,
    ) -> Self {
        Self {
            queue,
            manager,
            concurrency: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Spawn the drain loop.
    pub fn start(self) {
        tokio::spawn(async move { self.run().await });
    }

    async fn run(self) {
        let mut cursor = 0usize;
        let mut last_reclaim: Option<Instant> = None;
        loop {
            if last_reclaim.is_none_or(|t| t.elapsed() >= RECLAIM_EVERY) {
                last_reclaim = Some(Instant::now());
                match self.queue.reclaim_expired().await {
                    Ok(0) => {}
                    Ok(n) => tracing::warn!(
                        target: "oxicloud::plugins",
                        recovered = n,
                        "recovered plugin deliveries whose runner stopped mid-run"
                    ),
                    Err(e) => tracing::warn!(
                        target: "oxicloud::plugins",
                        error = %e,
                        "plugin delivery lease recovery failed"
                    ),
                }
            }

            let Ok(permit) = self.concurrency.clone().acquire_owned().await else {
                return; // semaphore closed: shutting down
            };

            let ids = self.manager.enabled_plugin_ids();
            let mut claimed = None;
            for i in 0..ids.len() {
                let id = &ids[(cursor + i) % ids.len()];
                match self.queue.claim(id, LEASE).await {
                    Ok(Some(d)) => {
                        cursor = (cursor + i + 1) % ids.len();
                        claimed = Some(d);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(
                            target: "oxicloud::plugins",
                            plugin_id = %id,
                            error = %e,
                            "plugin delivery claim failed"
                        );
                    }
                }
            }

            match claimed {
                Some(delivery) => {
                    let queue = self.queue.clone();
                    let manager = self.manager.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        run_one(&queue, &manager, delivery).await;
                    });
                }
                None => {
                    drop(permit);
                    tokio::select! {
                        _ = self.queue.notified() => {}
                        _ = tokio::time::sleep(POLL) => {}
                    }
                }
            }
        }
    }
}

/// Run one claimed delivery and record its outcome.
async fn run_one(queue: &PgDeliveryQueue, manager: &Arc<ExtismPluginManager>, d: ClaimedDelivery) {
    let mgr = manager.clone();
    let job = d.clone();
    let result = tokio::task::spawn_blocking(move || {
        mgr.execute(
            &job.plugin_id,
            &job.event,
            job.user_id.clone(),
            &job.invocation_id,
            job.payload.clone(),
            Some(job.id),
        )
    })
    .await;

    let result = match result {
        Ok(Some(r)) => r,
        Ok(None) => {
            // Disabled or removed since the claim: give it back uncounted.
            if let Err(e) = queue.release(&d).await {
                tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin delivery release failed");
            }
            return;
        }
        Err(join_err) => {
            // The executor panicked. Contained here; counted as a failure.
            super::runtime::InvokeResult {
                outcome: InvokeOutcome::WorkerFailed(format!("executor panicked: {join_err}")),
                logs: Vec::new(),
            }
        }
    };

    manager.log_store().append(
        &d.plugin_id,
        &d.invocation_id,
        &result.logs,
        &result.outcome,
    );

    let attempt = attempt_result(&result.outcome);
    if !result.outcome.is_ok() {
        tracing::warn!(
            target: "audit",
            event = "plugin.invocation_failed",
            reason = result.outcome.reason(),
            plugin_id = %d.plugin_id,
            invocation_id = %d.invocation_id,
            delivery_id = %d.id,
            attempt = d.attempt,
            max_attempts = d.max_attempts,
            detail = ?result.outcome,
            "👮🏻‍♂️ plugin invocation failed"
        );
    }
    match queue.complete(&d, &attempt).await {
        Ok(Some(DeliveryState::Stuck)) => tracing::warn!(
            target: "audit",
            event = "plugin.delivery_stuck",
            reason = result.outcome.reason(),
            plugin_id = %d.plugin_id,
            delivery_id = %d.id,
            plugin_event = %d.event,
            attempts = d.attempt,
            "👮🏻‍♂️ plugin delivery gave up; an admin can retry or cancel it"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: "oxicloud::plugins",
            delivery_id = %d.id,
            error = %e,
            "recording a plugin delivery outcome failed; its lease will expire and it will be retried"
        ),
    }
}

/// Map a run's outcome to what the queue does next.
pub fn attempt_result(outcome: &InvokeOutcome) -> AttemptResult {
    let (_, detail) = outcome.log_detail();
    match outcome {
        InvokeOutcome::Ok => AttemptResult::Done,
        // The same input will be too large every time.
        InvokeOutcome::MalformedInput { .. } => AttemptResult::Permanent {
            reason: outcome.reason().to_string(),
            error: detail,
        },
        _ => AttemptResult::Retry {
            reason: outcome.reason().to_string(),
            error: detail,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_oversized_input_is_permanent() {
        assert!(matches!(
            attempt_result(&InvokeOutcome::Ok),
            AttemptResult::Done
        ));
        assert!(matches!(
            attempt_result(&InvokeOutcome::MalformedInput { size: 2, max: 1 }),
            AttemptResult::Permanent { .. }
        ));
        for retried in [
            InvokeOutcome::Timeout,
            InvokeOutcome::Trap("t".into()),
            InvokeOutcome::PluginError("e".into()),
            InvokeOutcome::WorkerFailed("w".into()),
            InvokeOutcome::SandboxUnavailable("s".into()),
        ] {
            assert!(
                matches!(attempt_result(&retried), AttemptResult::Retry { .. }),
                "{retried:?}"
            );
        }
    }
}
