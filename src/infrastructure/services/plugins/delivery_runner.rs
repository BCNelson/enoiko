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
//! - **Fuel-budgeted.** A plugin's head starts only when its bucket holds
//!   `run_fuel` ([`super::scheduler`]); the reservation is refunded down to
//!   what the run used. A plugin waiting for fuel is skipped, not waited on,
//!   so it never holds up another plugin's runs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use super::delivery_queue::{AttemptResult, ClaimedDelivery, PgDeliveryQueue};
use super::manager::ExtismPluginManager;
use super::queue_monitor::PluginMonitor;
use super::runtime::InvokeOutcome;
use super::scheduler::Blocked;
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
    monitor: Arc<PluginMonitor>,
    concurrency: Arc<Semaphore>,
}

impl DeliveryRunner {
    pub fn new(
        queue: Arc<PgDeliveryQueue>,
        manager: Arc<ExtismPluginManager>,
        monitor: Arc<PluginMonitor>,
        max_concurrent: usize,
    ) -> Self {
        Self {
            queue,
            manager,
            monitor,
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

            let permit = match self.concurrency.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    // Every slot is taken: plugins with a backlog are held
                    // back by concurrency, which more fuel would not fix.
                    let waiting = self.mark_concurrency_blocked();
                    let Ok(p) = self.concurrency.clone().acquire_owned().await else {
                        return; // semaphore closed: shutting down
                    };
                    let now = Instant::now();
                    let mut st = self.monitor.lock();
                    for id in &waiting {
                        st.set_blocked(id, None, now);
                    }
                    p
                }
            };

            let ids = self.manager.enabled_plugin_ids();
            let mut claimed = None;
            // The soonest a fuel-blocked plugin can run, to sleep no longer.
            let mut fuel_wake: Option<Duration> = None;
            let cfg = self.monitor.config().clone();
            for i in 0..ids.len() {
                let id = &ids[(cursor + i) % ids.len()];
                let now = Instant::now();
                let (short, at_cap) = {
                    let mut st = self.monitor.lock();
                    let l = st.limits_of(id, &cfg);
                    let at_cap = st.running(id) >= l.max_concurrent.max(1);
                    let wait = st.bucket_for(id, &cfg, now).time_until(l.run_fuel, now);
                    ((!wait.is_zero()).then_some(wait), at_cap)
                };
                if at_cap {
                    // Its own `max_concurrent` is reached: held back by
                    // concurrency, which more fuel would not fix.
                    let ready = self.queue.has_ready(id).await.unwrap_or(false);
                    let mut st = self.monitor.lock();
                    let why = ready.then_some(Blocked::Concurrency);
                    st.set_blocked(id, why, now);
                    continue;
                }
                if let Some(wait) = short {
                    // Held back by fuel only if it has something ready.
                    let ready = self.queue.has_ready(id).await.unwrap_or(false);
                    let mut st = self.monitor.lock();
                    if ready {
                        st.set_blocked(id, Some(Blocked::Fuel), now);
                        fuel_wake = Some(fuel_wake.map_or(wait, |w| w.min(wait)));
                    } else {
                        st.set_blocked(id, None, now);
                    }
                    continue;
                }
                match self.queue.claim(id, LEASE).await {
                    Ok(Some(d)) => {
                        let now = Instant::now();
                        let mut st = self.monitor.lock();
                        st.set_blocked(id, None, now);
                        let reserved = st.limits_of(id, &cfg).run_fuel;
                        st.bucket_for(id, &cfg, now).try_reserve(reserved, now);
                        st.begin_run(id);
                        let wait = (chrono::Utc::now() - d.ready_at)
                            .to_std()
                            .unwrap_or_default();
                        st.stats(id).record_wait(wait);
                        metrics::histogram!("oxicloud_plugin_queue_wait_seconds", "plugin" => id.clone())
                            .record(wait.as_secs_f64());
                        cursor = (cursor + i + 1) % ids.len();
                        claimed = Some((d, reserved));
                        break;
                    }
                    Ok(None) => {
                        self.monitor.lock().set_blocked(id, None, Instant::now());
                    }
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
                Some((delivery, reserved)) => {
                    let queue = self.queue.clone();
                    let manager = self.manager.clone();
                    let monitor = self.monitor.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        run_one(&queue, &manager, &monitor, delivery, reserved).await;
                    });
                }
                None => {
                    drop(permit);
                    let sleep = fuel_wake.map_or(POLL, |w| w.min(POLL));
                    tokio::select! {
                        _ = self.queue.notified() => {}
                        _ = tokio::time::sleep(sleep) => {}
                    }
                }
            }
        }
    }
}

impl DeliveryRunner {
    /// Charge waiting-for-a-slot to every enabled plugin with a backlog.
    /// Returns those plugins, to clear once a slot frees.
    fn mark_concurrency_blocked(&self) -> Vec<String> {
        let now = Instant::now();
        let ids = self.manager.enabled_plugin_ids();
        let mut st = self.monitor.lock();
        let waiting: Vec<String> = ids
            .into_iter()
            .filter(|id| st.depths.get(id).is_some_and(|d| *d > 0))
            .collect();
        for id in &waiting {
            st.set_blocked(id, Some(Blocked::Concurrency), now);
        }
        waiting
    }
}

/// Run one claimed delivery and record its outcome. `reserved` is the fuel
/// taken from the bucket at the claim: exactly that is settled at the end,
/// even if the plugin's limits changed meanwhile.
async fn run_one(
    queue: &PgDeliveryQueue,
    manager: &Arc<ExtismPluginManager>,
    monitor: &Arc<PluginMonitor>,
    d: ClaimedDelivery,
    reserved: u64,
) {
    let started = Instant::now();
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
            // Disabled or removed since the claim: give it back uncounted,
            // and its fuel with it.
            {
                let cfg = monitor.config();
                let now = Instant::now();
                let mut st = monitor.lock();
                st.bucket_for(&d.plugin_id, cfg, now).refund(reserved, now);
                st.end_run(&d.plugin_id);
            }
            if let Err(e) = queue.release(&d).await {
                tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin delivery release failed");
            }
            return;
        }
        Err(join_err) => {
            // The executor panicked. Contained here; counted as a failure.
            super::runtime::InvokeResult::not_run(
                InvokeOutcome::WorkerFailed(format!("executor panicked: {join_err}")),
                Vec::new(),
            )
        }
    };

    manager.log_store().append(
        &d.plugin_id,
        &d.invocation_id,
        &result.logs,
        &result.outcome,
    );

    // Refund what the run did not use, and count it.
    {
        let cfg = monitor.config();
        let used = result.fuel_used.min(reserved);
        let now = Instant::now();
        let mut st = monitor.lock();
        st.bucket_for(&d.plugin_id, cfg, now)
            .refund(reserved - used, now);
        st.end_run(&d.plugin_id);
        let stats = st.stats(&d.plugin_id);
        stats.runs += 1;
        stats.fuel_used += used;
    }
    let labels = [("plugin", d.plugin_id.clone())];
    metrics::histogram!("oxicloud_plugin_run_fuel", &labels).record(result.fuel_used as f64);
    metrics::histogram!("oxicloud_plugin_run_seconds", &labels)
        .record(started.elapsed().as_secs_f64());
    metrics::counter!(
        "oxicloud_plugin_runs_total",
        "plugin" => d.plugin_id.clone(),
        "outcome" => result.outcome.reason()
    )
    .increment(1);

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
        Ok(Some(DeliveryState::Stuck)) => {
            tracing::warn!(
                target: "audit",
                event = "plugin.delivery_stuck",
                reason = result.outcome.reason(),
                plugin_id = %d.plugin_id,
                delivery_id = %d.id,
                plugin_event = %d.event,
                attempts = d.attempt,
                "👮🏻‍♂️ plugin delivery gave up; an admin can retry or cancel it"
            );
            monitor
                .delivery_stuck(&d.plugin_id, d.id, result.outcome.reason())
                .await;
        }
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
