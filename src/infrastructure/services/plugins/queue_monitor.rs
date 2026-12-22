//! Watches the plugin queues: Prometheus gauges, per-minute rollups in
//! Postgres for the admin UI, and the fuel-starvation and stuck-delivery
//! alerts.
//!
//! docs/plan/plugin-actions-and-permissions.md § Queue metrics and fuel
//! alerts. The scheduling state it reports on ([`SchedulerState`]) is shared
//! with the delivery runner, which charges it as runs start and end.
//!
//! **The fuel alert's cause stays honest.** A plugin is fuel-starved only
//! when its head was ready AND a concurrency slot was free AND it waited for
//! fuel. Waiting for a slot is charged to `concurrency`, which more fuel
//! would not fix, so it never raises the alert.
//!
//! **The alert never applies anything.** It carries the ideal refill rate
//! and, when that is above the instance ceiling, says so with both numbers
//! and the share of the load the ceiling covers.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, DurationRound, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::delivery_queue::PgDeliveryQueue;
use super::scheduler::{FuelSuggestion, MinuteStats, SchedulerState};
use crate::application::ports::plugin_ports::{PluginAlert, QueueRollup, QueueStatus};
use crate::application::services::notification_application_service::NotificationApplicationService;
use crate::common::config::PluginConfig;
use crate::domain::entities::notification::{NewNotification, PluginAlertPayload, kind};

/// Gauges are refreshed this often.
const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// The alert's sliding window.
pub const ALERT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Fuel-blocked share of the window that opens the alert.
const FUEL_STARVED_RATIO: f64 = 0.5;
/// A p95 queue wait this long opens it too, while fuel is the cause.
const QUEUE_WAIT_ALERT: Duration = Duration::from_secs(300);
/// Rollups and resolved alerts are kept this long.
const RETENTION_DAYS: i32 = 30;

pub struct PluginMonitor {
    pool: Arc<PgPool>,
    queue: Arc<PgDeliveryQueue>,
    config: PluginConfig,
    state: Arc<Mutex<SchedulerState>>,
    notifier: OnceLock<Arc<NotificationApplicationService>>,
}

impl PluginMonitor {
    pub fn new(pool: Arc<PgPool>, queue: Arc<PgDeliveryQueue>, config: PluginConfig) -> Self {
        Self {
            pool,
            queue,
            config,
            state: Arc::new(Mutex::new(SchedulerState::default())),
            notifier: OnceLock::new(),
        }
    }

    /// The scheduling state, shared with the delivery runner.
    pub fn state(&self) -> Arc<Mutex<SchedulerState>> {
        self.state.clone()
    }

    pub fn config(&self) -> &PluginConfig {
        &self.config
    }

    /// Admins are notified through this once it is set (DI builds the
    /// notification service after the plugin subsystem).
    pub fn set_notifier(&self, notifier: Arc<NotificationApplicationService>) {
        let _ = self.notifier.set(notifier);
    }

    /// The scheduling state, locked. Hold it briefly: the runner takes it
    /// on every claim.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Spawn the sampling, rollup and alert loop.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SAMPLE_EVERY);
            let mut minute = current_minute();
            let mut last_prune: Option<Instant> = None;
            loop {
                tick.tick().await;
                if let Err(e) = me.sample().await {
                    tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin queue sample failed");
                }
                let now_minute = current_minute();
                if now_minute > minute {
                    let stats = me.lock().take_minute(Instant::now());
                    if let Err(e) = me.flush(minute, stats).await {
                        tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin queue rollup failed");
                    }
                    if let Err(e) = me.evaluate().await {
                        tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin alert evaluation failed");
                    }
                    minute = now_minute;
                }
                if last_prune.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                    last_prune = Some(Instant::now());
                    if let Err(e) = me.prune().await {
                        tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin rollup prune failed");
                    }
                }
            }
        });
    }

    /// Refresh the gauges and the minute's depth maxima.
    pub async fn sample(&self) -> Result<(), sqlx::Error> {
        let backlogs = self.queue.backlogs().await?;
        let inflight: Vec<(String, i64)> = sqlx::query_as(
            "SELECT plugin_id, count(*) FROM plugin.calls
              WHERE state IN ('pending', 'running') GROUP BY plugin_id",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        let now = Instant::now();
        let mut st = self.lock();
        for b in &backlogs {
            let labels = [("plugin", b.plugin_id.clone())];
            metrics::gauge!("oxicloud_plugin_queue_depth", &labels).set(b.depth as f64);
            metrics::gauge!("oxicloud_plugin_queue_bytes", &labels).set(b.bytes as f64);
            metrics::gauge!("oxicloud_plugin_deliveries_stuck", &labels).set(b.stuck as f64);
            st.stats(&b.plugin_id).observe_depth(b.depth, b.bytes);
            st.depths.insert(b.plugin_id.clone(), b.depth);
        }
        // A plugin whose backlog emptied reads 0, not its last value.
        let present: std::collections::HashSet<&str> =
            backlogs.iter().map(|b| b.plugin_id.as_str()).collect();
        let gone: Vec<String> = st
            .depths
            .keys()
            .filter(|k| !present.contains(k.as_str()))
            .cloned()
            .collect();
        for id in gone {
            let labels = [("plugin", id.clone())];
            metrics::gauge!("oxicloud_plugin_queue_depth", &labels).set(0.0);
            metrics::gauge!("oxicloud_plugin_queue_bytes", &labels).set(0.0);
            metrics::gauge!("oxicloud_plugin_deliveries_stuck", &labels).set(0.0);
            st.depths.remove(&id);
        }
        for (id, n) in inflight {
            metrics::gauge!("oxicloud_plugin_calls_inflight", "plugin" => id).set(n as f64);
        }
        let (cap, refill) = (self.config.fuel_capacity, self.config.fuel_refill_per_s);
        let ids: Vec<String> = st.buckets.keys().cloned().collect();
        for id in ids {
            let level = st.bucket(&id, cap, refill, now).level(now);
            metrics::gauge!("oxicloud_plugin_fuel_level", "plugin" => id).set(level as f64);
        }
        Ok(())
    }

    /// Write one minute's rollups: this instance's stats, and the global
    /// arrival count read back from the deliveries table.
    pub async fn flush(
        &self,
        minute: DateTime<Utc>,
        stats: std::collections::HashMap<String, MinuteStats>,
    ) -> Result<(), sqlx::Error> {
        for (plugin_id, s) in &stats {
            metrics::counter!("oxicloud_plugin_blocked_milliseconds_total", "plugin" => plugin_id.clone(), "reason" => "fuel")
                .increment(s.fuel_blocked.as_millis() as u64);
            metrics::counter!("oxicloud_plugin_blocked_milliseconds_total", "plugin" => plugin_id.clone(), "reason" => "concurrency")
                .increment(s.concurrency_blocked.as_millis() as u64);
            if s.is_empty() {
                continue;
            }
            sqlx::query(
                "INSERT INTO plugin.queue_rollups
                     (plugin_id, minute, max_depth, max_bytes, wait_p50_ms, wait_p95_ms,
                      fuel_blocked_ms, concurrency_blocked_ms, runs, fuel_used)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 ON CONFLICT (plugin_id, minute) DO UPDATE SET
                     max_depth = GREATEST(plugin.queue_rollups.max_depth, EXCLUDED.max_depth),
                     max_bytes = GREATEST(plugin.queue_rollups.max_bytes, EXCLUDED.max_bytes),
                     wait_p50_ms = GREATEST(plugin.queue_rollups.wait_p50_ms, EXCLUDED.wait_p50_ms),
                     wait_p95_ms = GREATEST(plugin.queue_rollups.wait_p95_ms, EXCLUDED.wait_p95_ms),
                     fuel_blocked_ms = plugin.queue_rollups.fuel_blocked_ms + EXCLUDED.fuel_blocked_ms,
                     concurrency_blocked_ms = plugin.queue_rollups.concurrency_blocked_ms
                                              + EXCLUDED.concurrency_blocked_ms,
                     runs = plugin.queue_rollups.runs + EXCLUDED.runs,
                     fuel_used = plugin.queue_rollups.fuel_used + EXCLUDED.fuel_used",
            )
            .bind(plugin_id)
            .bind(minute)
            .bind(s.max_depth.min(i32::MAX as i64) as i32)
            .bind(s.max_bytes)
            .bind(s.wait_percentile_ms(50).map(|v| v as i64))
            .bind(s.wait_percentile_ms(95).map(|v| v as i64))
            .bind(s.fuel_blocked.as_millis() as i64)
            .bind(s.concurrency_blocked.as_millis() as i64)
            .bind(s.runs as i64)
            .bind(s.fuel_used.min(i64::MAX as u64) as i64)
            .execute(self.pool.as_ref())
            .await?;
        }
        // Arrivals are global, so every instance writes the same count:
        // GREATEST keeps it idempotent.
        sqlx::query(
            "INSERT INTO plugin.queue_rollups (plugin_id, minute, enqueued)
             SELECT plugin_id, $1, count(*) FROM plugin.deliveries
              WHERE created_at >= $1 AND created_at < $1 + interval '1 minute'
              GROUP BY plugin_id
             ON CONFLICT (plugin_id, minute) DO UPDATE
                SET enqueued = GREATEST(plugin.queue_rollups.enqueued, EXCLUDED.enqueued)",
        )
        .bind(minute)
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    /// Open, update or resolve alerts from the last window of rollups.
    pub async fn evaluate(&self) -> Result<(), sqlx::Error> {
        self.evaluate_scoped(None).await
    }

    /// [`Self::evaluate`] for one plugin only, or all with `None`. Tests
    /// scope it: monitors with different configs sharing one database
    /// would otherwise re-judge each other's plugins.
    pub async fn evaluate_scoped(&self, only: Option<&str>) -> Result<(), sqlx::Error> {
        let window_ms = ALERT_WINDOW.as_millis() as i64;
        let rows = sqlx::query(
            "SELECT plugin_id,
                    sum(fuel_blocked_ms)::bigint AS fuel_blocked_ms,
                    max(wait_p95_ms) FILTER (WHERE fuel_blocked_ms > 0) AS fuel_wait_p95_ms,
                    sum(runs)::bigint AS runs,
                    sum(fuel_used)::bigint AS fuel_used,
                    sum(enqueued)::bigint AS enqueued
               FROM plugin.queue_rollups
              WHERE minute >= date_trunc('minute', now()) - make_interval(secs => $1)
                AND ($2::text IS NULL OR plugin_id = $2)
              GROUP BY plugin_id",
        )
        .bind(ALERT_WINDOW.as_secs_f64())
        .bind(only)
        .fetch_all(self.pool.as_ref())
        .await?;

        let mut evaluated = Vec::new();
        for r in &rows {
            let plugin_id: String = r.get("plugin_id");
            let fuel_blocked_ms: i64 = r.get("fuel_blocked_ms");
            let p95: Option<i64> = r.get("fuel_wait_p95_ms");
            let starved = fuel_blocked_ms as f64 >= FUEL_STARVED_RATIO * window_ms as f64
                || p95.is_some_and(|ms| ms >= QUEUE_WAIT_ALERT.as_millis() as i64);
            let suggestion = FuelSuggestion::compute(
                r.get::<i64, _>("fuel_used").max(0) as u64,
                r.get::<i64, _>("runs").max(0) as u64,
                r.get::<i64, _>("enqueued").max(0) as u64,
                ALERT_WINDOW,
                self.config.fuel_refill_max_per_s,
            );
            let ratio = fuel_blocked_ms as f64 / window_ms as f64;
            self.evaluate_fuel(&plugin_id, starved, suggestion, ratio)
                .await?;
            evaluated.push(plugin_id);
        }
        // A plugin with no rollups in the window is clear.
        let open: Vec<String> = sqlx::query_scalar(
            "SELECT plugin_id FROM plugin.alerts
              WHERE kind = 'fuel_starved' AND state <> 'resolved'
                AND ($1::text IS NULL OR plugin_id = $1)",
        )
        .bind(only)
        .fetch_all(self.pool.as_ref())
        .await?;
        for plugin_id in open.into_iter().filter(|p| !evaluated.contains(p)) {
            self.evaluate_fuel(&plugin_id, false, None, 0.0).await?;
        }
        self.resolve_unstuck().await
    }

    async fn evaluate_fuel(
        &self,
        plugin_id: &str,
        starved: bool,
        suggestion: Option<FuelSuggestion>,
        ratio: f64,
    ) -> Result<(), sqlx::Error> {
        let current = self.config.fuel_refill_per_s;
        let detail = json!({
            "fuel_blocked_ratio": (ratio * 100.0).round() / 100.0,
            "current_refill_per_s": current,
            "ideal_refill_per_s": suggestion.map(|s| s.ideal_per_s),
            "suggested_refill_per_s": suggestion.map(|s| s.suggested_per_s),
            "ceiling_refill_per_s": self.config.fuel_refill_max_per_s,
            "coverage_pct": suggestion.map(|s| s.coverage_pct),
            "ceiling_setting": "OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S",
        });
        // Capped: already at the ceiling, and the ceiling is below the ideal.
        let capped = suggestion.is_some_and(|s| s.is_capped())
            && current >= self.config.fuel_refill_max_per_s;
        let state = if capped { "capped" } else { "open" };

        let existing = sqlx::query(
            "SELECT id, state, clear_since FROM plugin.alerts
              WHERE plugin_id = $1 AND kind = 'fuel_starved' AND state <> 'resolved'",
        )
        .bind(plugin_id)
        .fetch_optional(self.pool.as_ref())
        .await?;

        match (existing, starved) {
            (None, false) => Ok(()),
            (None, true) => {
                let inserted = sqlx::query(
                    "INSERT INTO plugin.alerts (id, plugin_id, kind, state, detail)
                     VALUES ($1, $2, 'fuel_starved', $3, $4)
                     ON CONFLICT (plugin_id) WHERE kind = 'fuel_starved' AND state <> 'resolved'
                     DO NOTHING",
                )
                .bind(Uuid::new_v4())
                .bind(plugin_id)
                .bind(state)
                .bind(&detail)
                .execute(self.pool.as_ref())
                .await?
                .rows_affected();
                // Another instance may have opened it first: notify once.
                if inserted == 1 {
                    tracing::warn!(
                        target: "oxicloud::plugins",
                        event = "plugin.fuel_starved",
                        plugin_id,
                        ideal_refill_per_s = ?suggestion.map(|s| s.ideal_per_s),
                        ceiling_refill_per_s = self.config.fuel_refill_max_per_s,
                        "plugin is short of fuel: its queue waits for the bucket to refill"
                    );
                    self.notify_admins(plugin_id, "fuel_starved", state, &detail, None)
                        .await;
                }
                Ok(())
            }
            (Some(row), true) => {
                sqlx::query(
                    "UPDATE plugin.alerts SET state = $2, detail = $3, clear_since = NULL,
                            updated_at = now()
                      WHERE id = $1",
                )
                .bind(row.get::<Uuid, _>("id"))
                .bind(state)
                .bind(&detail)
                .execute(self.pool.as_ref())
                .await?;
                Ok(())
            }
            (Some(row), false) => {
                let id: Uuid = row.get("id");
                let clear_since: Option<DateTime<Utc>> = row.get("clear_since");
                let Some(since) = clear_since else {
                    sqlx::query(
                        "UPDATE plugin.alerts SET clear_since = now(), updated_at = now() WHERE id = $1",
                    )
                    .bind(id)
                    .execute(self.pool.as_ref())
                    .await?;
                    return Ok(());
                };
                // Clear for a full window: resolved.
                if Utc::now() - since
                    >= chrono::Duration::from_std(ALERT_WINDOW).unwrap_or_default()
                {
                    let n = sqlx::query(
                        "UPDATE plugin.alerts SET state = 'resolved', resolved_at = now(),
                                updated_at = now()
                          WHERE id = $1 AND state <> 'resolved'",
                    )
                    .bind(id)
                    .execute(self.pool.as_ref())
                    .await?
                    .rows_affected();
                    if n == 1 {
                        tracing::info!(
                            target: "oxicloud::plugins",
                            event = "plugin.fuel_starved_resolved",
                            plugin_id,
                            "plugin is no longer short of fuel"
                        );
                        self.notify_admins(plugin_id, "fuel_starved", "resolved", &detail, None)
                            .await;
                    }
                }
                Ok(())
            }
        }
    }

    /// A delivery gave up: open its alert and tell the admins, once.
    pub async fn delivery_stuck(&self, plugin_id: &str, delivery_id: Uuid, reason: &str) {
        let detail = json!({ "reason": reason });
        let inserted = sqlx::query(
            "INSERT INTO plugin.alerts (id, plugin_id, kind, state, delivery_id, detail)
             VALUES ($1, $2, 'delivery_stuck', 'open', $3, $4)
             ON CONFLICT (delivery_id) WHERE kind = 'delivery_stuck' DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(plugin_id)
        .bind(delivery_id)
        .bind(&detail)
        .execute(self.pool.as_ref())
        .await;
        match inserted {
            Ok(r) if r.rows_affected() == 1 => {
                self.notify_admins(
                    plugin_id,
                    "delivery_stuck",
                    "open",
                    &detail,
                    Some(delivery_id),
                )
                .await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target: "oxicloud::plugins", error = %e, "recording a stuck-delivery alert failed")
            }
        }
    }

    /// A stuck delivery an admin retried or cancelled, or that was pruned,
    /// no longer needs anyone.
    async fn resolve_unstuck(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE plugin.alerts a SET state = 'resolved', resolved_at = now(), updated_at = now()
              WHERE a.kind = 'delivery_stuck' AND a.state <> 'resolved'
                AND NOT EXISTS (SELECT 1 FROM plugin.deliveries d
                                 WHERE d.id = a.delivery_id AND d.state = 'stuck')",
        )
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    async fn prune(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "DELETE FROM plugin.queue_rollups WHERE minute < now() - make_interval(days => $1)",
        )
        .bind(RETENTION_DAYS)
        .execute(self.pool.as_ref())
        .await?;
        sqlx::query(
            "DELETE FROM plugin.alerts WHERE state = 'resolved'
                AND resolved_at < now() - make_interval(days => $1)",
        )
        .bind(RETENTION_DAYS)
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    /// In-app notification to every administrator. Best effort: a failure is
    /// logged; the alert row is the truth and the admin UI shows it.
    async fn notify_admins(
        &self,
        plugin_id: &str,
        alert_kind: &str,
        state: &str,
        detail: &Value,
        delivery_id: Option<Uuid>,
    ) {
        let Some(notifier) = self.notifier.get() else {
            return;
        };
        let admins: Vec<Uuid> = match sqlx::query_scalar(
            "SELECT id FROM auth.users WHERE role IN ('owner', 'admin') AND active",
        )
        .fetch_all(self.pool.as_ref())
        .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(target: "oxicloud::plugins", error = %e, "listing admins for a plugin alert failed");
                return;
            }
        };
        let payload = PluginAlertPayload {
            plugin_id: plugin_id.to_string(),
            alert: alert_kind.to_string(),
            state: state.to_string(),
            delivery_id,
            ideal_refill_per_s: detail["ideal_refill_per_s"].as_u64(),
            ceiling_refill_per_s: detail["ceiling_refill_per_s"].as_u64(),
            coverage_pct: detail["coverage_pct"].as_u64().map(|v| v as u8),
        };
        let payload = serde_json::to_value(payload).unwrap_or_default();
        for user_id in admins {
            if let Err(e) = notifier
                .create(NewNotification {
                    user_id,
                    kind: kind::PLUGIN_ALERT.to_string(),
                    payload: payload.clone(),
                })
                .await
            {
                tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin alert notification failed");
            }
        }
    }

    // ---- admin reads ---------------------------------------------------------

    pub async fn status(&self, plugin_id: &str) -> Result<QueueStatus, sqlx::Error> {
        let b = self
            .queue
            .backlogs()
            .await?
            .into_iter()
            .find(|b| b.plugin_id == plugin_id)
            .unwrap_or_default();
        let now = Instant::now();
        let mut st = self.lock();
        let level = st
            .bucket(
                plugin_id,
                self.config.fuel_capacity,
                self.config.fuel_refill_per_s,
                now,
            )
            .level(now);
        Ok(QueueStatus {
            depth: b.depth,
            bytes: b.bytes,
            running: b.running,
            stuck: b.stuck,
            oldest_ready_wait_s: b.oldest_ready_wait_s,
            fuel_level: level,
            run_fuel: self.config.run_fuel,
            fuel_capacity: self.config.fuel_capacity,
            fuel_refill_per_s: self.config.fuel_refill_per_s,
            fuel_refill_max_per_s: self.config.fuel_refill_max_per_s,
            blocked: st.blocked_on(plugin_id).map(|b| b.as_str().to_string()),
        })
    }

    pub async fn rollups(
        &self,
        plugin_id: &str,
        minutes: u32,
    ) -> Result<Vec<QueueRollup>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT minute, max_depth, max_bytes, wait_p50_ms, wait_p95_ms, fuel_blocked_ms,
                    concurrency_blocked_ms, runs, fuel_used, enqueued
               FROM plugin.queue_rollups
              WHERE plugin_id = $1 AND minute >= now() - make_interval(mins => $2)
              ORDER BY minute",
        )
        .bind(plugin_id)
        .bind(minutes as i32)
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows
            .iter()
            .map(|r| QueueRollup {
                minute: r.get("minute"),
                max_depth: r.get("max_depth"),
                max_bytes: r.get("max_bytes"),
                wait_p50_ms: r.get("wait_p50_ms"),
                wait_p95_ms: r.get("wait_p95_ms"),
                fuel_blocked_ms: r.get("fuel_blocked_ms"),
                concurrency_blocked_ms: r.get("concurrency_blocked_ms"),
                runs: r.get("runs"),
                fuel_used: r.get("fuel_used"),
                enqueued: r.get("enqueued"),
            })
            .collect())
    }

    /// Alerts, newest first: every plugin's when `plugin_id` is `None`;
    /// unresolved only unless `include_resolved`.
    pub async fn alerts(
        &self,
        plugin_id: Option<&str>,
        include_resolved: bool,
    ) -> Result<Vec<PluginAlert>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, plugin_id, kind, state, delivery_id, detail, opened_at, updated_at, resolved_at
               FROM plugin.alerts
              WHERE ($1::text IS NULL OR plugin_id = $1)
                AND ($2 OR state <> 'resolved')
              ORDER BY opened_at DESC
              LIMIT 200",
        )
        .bind(plugin_id)
        .bind(include_resolved)
        .fetch_all(self.pool.as_ref())
        .await?;
        Ok(rows
            .iter()
            .map(|r| PluginAlert {
                id: r.get("id"),
                plugin_id: r.get("plugin_id"),
                kind: r.get("kind"),
                state: r.get("state"),
                delivery_id: r.get("delivery_id"),
                detail: r.get("detail"),
                opened_at: r.get("opened_at"),
                updated_at: r.get("updated_at"),
                resolved_at: r.get("resolved_at"),
            })
            .collect())
    }
}

fn current_minute() -> DateTime<Utc> {
    Utc::now()
        .duration_trunc(chrono::Duration::minutes(1))
        .unwrap_or_else(|_| Utc::now())
}
