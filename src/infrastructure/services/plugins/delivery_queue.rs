//! The durable plugin delivery queue (`plugin.deliveries`).
//!
//! One row per (event, subscribed plugin). See the migration
//! `20261225100000_plugin_deliveries.sql` for the state machine and
//! docs/plan/plugin-actions-and-permissions.md § Execution model for why.
//!
//! Delivery is **at least once**. A runner that dies mid-run leaves a row in
//! `running` whose lease expires; [`PgDeliveryQueue::reclaim_expired`] makes
//! it claimable again, so the plugin may see the same delivery twice. Plugins
//! make that safe with idempotency keys on their calls (plan § Retries).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::application::ports::plugin_ports::{DeliveryInfo, DeliveryState};

/// Most rows one prune statement deletes, so retention never holds a long
/// lock on a large backlog; the sweep repeats until nothing is left.
const PRUNE_BATCH: i64 = 5000;

/// One delivery to write.
#[derive(Debug, Clone)]
pub struct NewDelivery {
    pub plugin_id: String,
    pub event: String,
    pub user_id: Option<String>,
    pub invocation_id: String,
    pub payload: serde_json::Value,
    pub priority: i16,
}

/// A delivery a runner has claimed: it holds the lease until it completes it.
#[derive(Debug, Clone)]
pub struct ClaimedDelivery {
    pub id: Uuid,
    pub plugin_id: String,
    pub event: String,
    pub user_id: Option<String>,
    pub invocation_id: String,
    pub payload: serde_json::Value,
    /// This attempt's number, from 1.
    pub attempt: i32,
    pub max_attempts: i32,
    /// When it became ready to run: its enqueue, or the end of its retry
    /// backoff. Claim time minus this is the queue wait.
    pub ready_at: chrono::DateTime<chrono::Utc>,
}

/// One plugin's backlog, for gauges and rollups.
#[derive(Debug, Clone, Default)]
pub struct Backlog {
    pub plugin_id: String,
    /// Queued or retrying.
    pub depth: i64,
    pub bytes: i64,
    pub running: i64,
    pub stuck: i64,
    /// Seconds the oldest READY row has waited; 0 when none is ready.
    pub oldest_ready_wait_s: f64,
}

/// How an attempt ended, from the queue's point of view.
#[derive(Debug, Clone)]
pub enum AttemptResult {
    Done,
    /// Try again later, unless the attempt budget is spent.
    Retry {
        reason: String,
        error: String,
    },
    /// Never try again: the input can never be accepted.
    Permanent {
        reason: String,
        error: String,
    },
}

/// Retry timing: `base · 2^(attempt-1)`, capped.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: i32,
    pub base: Duration,
    pub cap: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base: Duration::from_secs(10),
            cap: Duration::from_secs(3600),
        }
    }
}

impl RetryPolicy {
    /// Delay before the attempt after `attempt` (1-based) failed.
    pub fn backoff(&self, attempt: i32) -> Duration {
        let exp = (attempt.max(1) - 1).min(30) as u32;
        self.base
            .checked_mul(1u32 << exp)
            .unwrap_or(self.cap)
            .min(self.cap)
    }
}

/// Insert `rows` on `conn`, which may be inside the producer's transaction:
/// **the outbox**. The rows become visible, and runnable, only if that
/// transaction commits. Call [`PgDeliveryQueue::notify`] after the commit so
/// a runner picks them up without waiting for its poll.
pub async fn enqueue_in_tx(
    conn: &mut PgConnection,
    rows: &[NewDelivery],
    max_attempts: i32,
) -> Result<(), sqlx::Error> {
    for row in rows {
        sqlx::query(
            "INSERT INTO plugin.deliveries
                 (id, plugin_id, event, user_id, invocation_id, payload, priority, max_attempts)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(Uuid::new_v4())
        .bind(&row.plugin_id)
        .bind(&row.event)
        .bind(&row.user_id)
        .bind(&row.invocation_id)
        .bind(&row.payload)
        .bind(row.priority.clamp(0, 100))
        .bind(max_attempts.max(1))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The queue over one pool, plus the wake-up the runner waits on.
pub struct PgDeliveryQueue {
    pool: Arc<PgPool>,
    notify: Arc<Notify>,
    policy: RetryPolicy,
}

impl PgDeliveryQueue {
    pub fn new(pool: Arc<PgPool>, policy: RetryPolicy) -> Self {
        Self {
            pool,
            notify: Arc::new(Notify::new()),
            policy,
        }
    }

    /// The pool it writes to.
    pub fn pool(&self) -> Arc<PgPool> {
        self.pool.clone()
    }

    pub fn policy(&self) -> RetryPolicy {
        self.policy
    }

    /// Wake the runner: new rows were committed.
    pub fn notify(&self) {
        self.notify.notify_one();
    }

    /// Resolves when [`Self::notify`] is called.
    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Insert `rows` in a transaction of their own, then wake the runner.
    pub async fn enqueue(&self, rows: &[NewDelivery]) -> Result<(), sqlx::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        enqueue_in_tx(&mut tx, rows, self.policy.max_attempts).await?;
        tx.commit().await?;
        self.notify();
        Ok(())
    }

    /// Claim the next runnable delivery of `plugin_id` (highest priority, then
    /// oldest) and lease it for `lease`. `None` when nothing is due.
    pub async fn claim(
        &self,
        plugin_id: &str,
        lease: Duration,
    ) -> Result<Option<ClaimedDelivery>, sqlx::Error> {
        let row = sqlx::query(
            "UPDATE plugin.deliveries d
                SET state = 'running',
                    attempts = d.attempts + 1,
                    lease_until = now() + make_interval(secs => $2),
                    updated_at = now()
              WHERE d.id = (
                    SELECT id FROM plugin.deliveries
                     WHERE plugin_id = $1
                       AND state IN ('queued', 'retrying')
                       AND next_attempt_at <= now()
                     ORDER BY priority DESC, created_at
                     LIMIT 1
                     FOR UPDATE SKIP LOCKED)
          RETURNING d.id, d.plugin_id, d.event, d.user_id, d.invocation_id,
                    d.payload, d.attempts, d.max_attempts, d.next_attempt_at",
        )
        .bind(plugin_id)
        .bind(lease.as_secs_f64())
        .fetch_optional(self.pool.as_ref())
        .await?;
        Ok(row.map(|r| ClaimedDelivery {
            id: r.get("id"),
            plugin_id: r.get("plugin_id"),
            event: r.get("event"),
            user_id: r.get("user_id"),
            invocation_id: r.get("invocation_id"),
            payload: r.get("payload"),
            attempt: r.get("attempts"),
            max_attempts: r.get("max_attempts"),
            ready_at: r.get("next_attempt_at"),
        }))
    }

    /// Whether the plugin has a delivery ready to run now.
    pub async fn has_ready(&self, plugin_id: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM plugin.deliveries
                             WHERE plugin_id = $1 AND state IN ('queued', 'retrying')
                               AND next_attempt_at <= now())",
        )
        .bind(plugin_id)
        .fetch_one(self.pool.as_ref())
        .await
    }

    /// Every plugin's backlog. One grouped scan of the unfinished rows,
    /// which the partial indexes keep small.
    pub async fn backlogs(&self) -> Result<Vec<Backlog>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT plugin_id,
                    count(*) FILTER (WHERE state IN ('queued', 'retrying')) AS depth,
                    coalesce(sum(octet_length(payload::text))
                             FILTER (WHERE state IN ('queued', 'retrying')), 0)::bigint AS bytes,
                    count(*) FILTER (WHERE state = 'running') AS running,
                    count(*) FILTER (WHERE state = 'stuck') AS stuck,
                    coalesce(extract(epoch FROM now() - min(next_attempt_at)
                             FILTER (WHERE state IN ('queued', 'retrying')
                                       AND next_attempt_at <= now())), 0)::float8 AS oldest
               FROM plugin.deliveries
              WHERE state IN ('queued', 'retrying', 'running', 'stuck')
              GROUP BY plugin_id",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows
            .iter()
            .map(|r| Backlog {
                plugin_id: r.get("plugin_id"),
                depth: r.get("depth"),
                bytes: r.get("bytes"),
                running: r.get("running"),
                stuck: r.get("stuck"),
                oldest_ready_wait_s: r.get("oldest"),
            })
            .collect())
    }

    /// Record how `claimed`'s attempt ended. Returns the state it moved to,
    /// or `None` if the row was no longer this attempt's (its lease expired
    /// and another runner took it), in which case nothing is written.
    pub async fn complete(
        &self,
        claimed: &ClaimedDelivery,
        result: &AttemptResult,
    ) -> Result<Option<DeliveryState>, sqlx::Error> {
        let (state, reason, error, delay) = match result {
            AttemptResult::Done => (DeliveryState::Done, None, None, Duration::ZERO),
            AttemptResult::Permanent { reason, error } => (
                DeliveryState::Stuck,
                Some(reason.as_str()),
                Some(error.as_str()),
                Duration::ZERO,
            ),
            AttemptResult::Retry { reason, error } if claimed.attempt >= claimed.max_attempts => (
                DeliveryState::Stuck,
                Some(reason.as_str()),
                Some(error.as_str()),
                Duration::ZERO,
            ),
            AttemptResult::Retry { reason, error } => (
                DeliveryState::Retrying,
                Some(reason.as_str()),
                Some(error.as_str()),
                self.policy.backoff(claimed.attempt),
            ),
        };
        let terminal = matches!(state, DeliveryState::Done | DeliveryState::Stuck);
        let updated = sqlx::query(
            "UPDATE plugin.deliveries
                SET state = $3,
                    lease_until = NULL,
                    last_reason = COALESCE($4, last_reason),
                    last_error = COALESCE($5, last_error),
                    next_attempt_at = now() + make_interval(secs => $6),
                    finished_at = CASE WHEN $7 THEN now() ELSE NULL END,
                    updated_at = now()
              WHERE id = $1 AND state = 'running' AND attempts = $2",
        )
        .bind(claimed.id)
        .bind(claimed.attempt)
        .bind(state.as_str())
        .bind(reason)
        .bind(error)
        .bind(delay.as_secs_f64())
        .bind(terminal)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok((updated == 1).then_some(state))
    }

    /// Give a claimed delivery back without counting the attempt (the plugin
    /// was disabled or removed between claim and run).
    pub async fn release(&self, claimed: &ClaimedDelivery) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE plugin.deliveries
                SET state = CASE WHEN attempts > 1 THEN 'retrying' ELSE 'queued' END,
                    attempts = attempts - 1,
                    lease_until = NULL,
                    updated_at = now()
              WHERE id = $1 AND state = 'running' AND attempts = $2",
        )
        .bind(claimed.id)
        .bind(claimed.attempt)
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    /// Make every `running` row whose lease has expired claimable again (or
    /// `stuck`, if that was its last attempt). The attempt it was on counts:
    /// the plugin may have run. Returns how many rows were recovered.
    pub async fn reclaim_expired(&self) -> Result<u64, sqlx::Error> {
        let n = sqlx::query(
            "UPDATE plugin.deliveries
                SET state = CASE WHEN attempts >= max_attempts THEN 'stuck' ELSE 'retrying' END,
                    finished_at = CASE WHEN attempts >= max_attempts THEN now() ELSE NULL END,
                    lease_until = NULL,
                    last_reason = 'lease_expired',
                    last_error = 'the runner holding this delivery stopped before finishing it',
                    next_attempt_at = now(),
                    updated_at = now()
              WHERE state = 'running' AND lease_until < now()",
        )
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok(n)
    }

    /// A plugin's deliveries, newest first.
    pub async fn list(
        &self,
        plugin_id: &str,
        state: Option<DeliveryState>,
        limit: usize,
    ) -> Result<Vec<DeliveryInfo>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, event, invocation_id, user_id, state, priority, attempts,
                    max_attempts, next_attempt_at, last_reason, last_error,
                    created_at, finished_at
               FROM plugin.deliveries
              WHERE plugin_id = $1 AND ($2::text IS NULL OR state = $2)
              ORDER BY created_at DESC
              LIMIT $3",
        )
        .bind(plugin_id)
        .bind(state.map(DeliveryState::as_str))
        .bind(limit.clamp(1, 500) as i64)
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let state: String = r.get("state");
                DeliveryInfo {
                    id: r.get("id"),
                    event: r.get("event"),
                    invocation_id: r.get("invocation_id"),
                    user_id: r.get("user_id"),
                    // The CHECK constraint admits only known states.
                    state: DeliveryState::parse(&state).unwrap_or(DeliveryState::Stuck),
                    priority: r.get("priority"),
                    attempts: r.get("attempts"),
                    max_attempts: r.get("max_attempts"),
                    next_attempt_at: r.get::<DateTime<Utc>, _>("next_attempt_at"),
                    last_reason: r.get("last_reason"),
                    last_error: r.get("last_error"),
                    created_at: r.get::<DateTime<Utc>, _>("created_at"),
                    finished_at: r.get::<Option<DateTime<Utc>>, _>("finished_at"),
                }
            })
            .collect())
    }

    /// Admin retry: a `stuck` or `retrying` delivery runs again now with a
    /// fresh attempt budget. Returns whether a row matched.
    pub async fn retry(&self, plugin_id: &str, id: Uuid) -> Result<bool, sqlx::Error> {
        let n = sqlx::query(
            "UPDATE plugin.deliveries
                SET state = 'queued', attempts = 0, next_attempt_at = now(),
                    finished_at = NULL, updated_at = now()
              WHERE id = $1 AND plugin_id = $2 AND state IN ('stuck', 'retrying')",
        )
        .bind(id)
        .bind(plugin_id)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        if n == 1 {
            self.notify();
        }
        Ok(n == 1)
    }

    /// Admin cancel of an unfinished, not-running delivery.
    pub async fn cancel(&self, plugin_id: &str, id: Uuid) -> Result<bool, sqlx::Error> {
        let n = sqlx::query(
            "UPDATE plugin.deliveries
                SET state = 'cancelled', finished_at = now(), updated_at = now()
              WHERE id = $1 AND plugin_id = $2 AND state IN ('queued', 'retrying', 'stuck')",
        )
        .bind(id)
        .bind(plugin_id)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok(n == 1)
    }

    /// Cancel everything a removed plugin still had pending. Running rows are
    /// left to finish (or to expire into `retrying`, then be cancelled by the
    /// next call).
    pub async fn cancel_all(&self, plugin_id: &str, reason: &str) -> Result<u64, sqlx::Error> {
        let n = sqlx::query(
            "UPDATE plugin.deliveries
                SET state = 'cancelled', finished_at = now(), updated_at = now(),
                    last_reason = $2
              WHERE plugin_id = $1 AND state IN ('queued', 'retrying', 'stuck')",
        )
        .bind(plugin_id)
        .bind(reason)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok(n)
    }

    /// Delete finished deliveries older than `days`. Batched; returns the
    /// total deleted.
    pub async fn prune(&self, days: u32) -> Result<u64, sqlx::Error> {
        let mut total = 0;
        loop {
            let n = sqlx::query(
                "DELETE FROM plugin.deliveries
                  WHERE id IN (
                        SELECT id FROM plugin.deliveries
                         WHERE finished_at < now() - make_interval(days => $1)
                         LIMIT $2)",
            )
            .bind(days as i32)
            .bind(PRUNE_BATCH)
            .execute(self.pool.as_ref())
            .await?
            .rows_affected();
            total += n;
            if n < PRUNE_BATCH as u64 {
                return Ok(total);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let p = RetryPolicy {
            max_attempts: 5,
            base: Duration::from_secs(10),
            cap: Duration::from_secs(60),
        };
        assert_eq!(p.backoff(1), Duration::from_secs(10));
        assert_eq!(p.backoff(2), Duration::from_secs(20));
        assert_eq!(p.backoff(3), Duration::from_secs(40));
        assert_eq!(p.backoff(4), Duration::from_secs(60));
        // Huge attempt counts neither overflow nor exceed the cap.
        assert_eq!(p.backoff(i32::MAX), Duration::from_secs(60));
        assert_eq!(p.backoff(0), Duration::from_secs(10));
    }
}
