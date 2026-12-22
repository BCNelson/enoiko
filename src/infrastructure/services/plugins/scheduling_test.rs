//! Scheduling, rollups and alerts against a real Postgres
//! (`just test-integration`).
//!
//! `flush` and `evaluate` sweep every plugin, as they do in production, so
//! every assertion here is on this test's own plugin ids (AGENTS.md § DB
//! integration tests share one database).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DurationRound, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::delivery_queue::{PgDeliveryQueue, RetryPolicy};
use super::queue_monitor::{ALERT_WINDOW, PluginMonitor};
use super::scheduler::MinuteStats;
use crate::application::ports::plugin_ports::{
    DeliveryState, PluginDispatchPort, PluginEvent, PluginManagementPort,
};
use crate::common::config::PluginConfig;
use crate::integration_test_support::test_db_url;

async fn pool() -> Arc<PgPool> {
    Arc::new(PgPool::connect(&test_db_url()).await.expect("test db"))
}

fn queue(pool: &Arc<PgPool>) -> Arc<PgDeliveryQueue> {
    Arc::new(PgDeliveryQueue::new(
        pool.clone(),
        RetryPolicy {
            max_attempts: 1,
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
        },
    ))
}

fn plugin() -> String {
    format!("test.sched.{}", Uuid::new_v4().simple())
}

async fn cleanup(pool: &PgPool, plugin_id: &str) {
    for table in ["plugin.deliveries", "plugin.queue_rollups", "plugin.alerts"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE plugin_id = $1"))
            .bind(plugin_id)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// A manager holding the hello fixture under `id`, subscribed with
/// `subscribe` (TOML), with a runner and a monitor on `config`.
fn running_plugin(
    id: &str,
    subscribe: &str,
    abi: u32,
    pool: &Arc<PgPool>,
    q: &Arc<PgDeliveryQueue>,
    config: PluginConfig,
) -> (
    tempfile::TempDir,
    Arc<super::ExtismPluginManager>,
    Arc<PluginMonitor>,
) {
    use super::delivery_runner::DeliveryRunner;
    use super::executor::InProcessExecutor;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        format!(
            "{}/tests/fixtures/plugins/hello.wasm",
            env!("CARGO_MANIFEST_DIR")
        ),
        dir.join("plugin.wasm"),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "[plugin]\nid = \"{id}\"\nname = \"T\"\nversion = \"0.1.0\"\nabi = {abi}\n\
             entrypoint = \"plugin.wasm\"\n\n[events]\nsubscribe = {subscribe}\n"
        ),
    )
    .unwrap();
    let config = PluginConfig {
        log_dir: Some(tmp.path().join("logs")),
        ..config
    };
    let monitor = Arc::new(PluginMonitor::new(pool.clone(), q.clone(), config.clone()));
    let mut manager =
        super::ExtismPluginManager::load_from_dir(config, tmp.path(), InProcessExecutor::factory());
    assert_eq!(manager.loaded_count(), 1, "fixture loads");
    manager.set_delivery_queue(q.clone());
    manager.set_monitor(monitor.clone());
    let manager = Arc::new(manager);
    DeliveryRunner::new(q.clone(), manager.clone(), monitor.clone(), 4).start();
    (tmp, manager, monitor)
}

fn upload() -> PluginEvent {
    PluginEvent {
        name: "file.uploaded",
        user_id: Some("u".into()),
        invocation_id: Uuid::new_v4().to_string(),
        payload: serde_json::json!({ "path": "/a.jpg", "size": 1, "mime": "image/jpeg" }),
    }
}

async fn until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f().await {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deliveries_take_the_subscriptions_priority() {
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let (_tmp, manager, _m) = running_plugin(
        &id,
        "[{ event = \"file.uploaded\", priority = 85 }]",
        1,
        &pool,
        &q,
        PluginConfig::default(),
    );
    manager.dispatch(upload());
    until("the delivery is queued", || async {
        !q.list(&id, None, 10).await.unwrap().is_empty()
    })
    .await;
    assert_eq!(q.list(&id, None, 10).await.unwrap()[0].priority, 85);
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_waits_for_fuel_and_starts_once_the_bucket_refills() {
    // A bucket of exactly one run that refills at 1 fuel/s: after the first
    // run, the second waits — charged to fuel, not concurrency — until the
    // bucket holds a full run again.
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let config = PluginConfig {
        run_fuel: 1_000_000_000,
        fuel_capacity: 1_000_000_000,
        fuel_refill_per_s: 1,
        ..PluginConfig::default()
    };
    let (_tmp, manager, monitor) =
        running_plugin(&id, "[\"file.uploaded\"]", 0, &pool, &q, config.clone());

    manager.dispatch(upload());
    until("the first run is done", || async {
        q.list(&id, Some(DeliveryState::Done), 10)
            .await
            .unwrap()
            .len()
            == 1
    })
    .await;
    // Unused fuel came back: the bucket is short by what the run used.
    let status = manager.queue_status(&id).await.unwrap();
    assert!(status.fuel_level < config.run_fuel, "{status:?}");
    assert!(
        status.fuel_level > config.run_fuel / 2,
        "refunded: {status:?}"
    );

    manager.dispatch(upload());
    until("the second waits for fuel", || async {
        manager.queue_status(&id).await.unwrap().blocked.as_deref() == Some("fuel")
    })
    .await;
    assert_eq!(
        q.list(&id, Some(DeliveryState::Queued), 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // Top the bucket up: the waiting run starts.
    monitor
        .lock()
        .bucket(
            &id,
            config.fuel_capacity,
            config.fuel_refill_per_s,
            Instant::now(),
        )
        .refund(config.run_fuel, Instant::now());
    q.notify();
    until("the second run is done", || async {
        q.list(&id, Some(DeliveryState::Done), 10)
            .await
            .unwrap()
            .len()
            == 2
    })
    .await;
    let stats = monitor.lock().take_minute(Instant::now());
    let s = &stats[&id];
    assert_eq!(s.runs, 2);
    assert!(s.fuel_used > 0);
    assert!(s.fuel_blocked > Duration::ZERO, "{s:?}");
    assert_eq!(
        s.concurrency_blocked,
        Duration::ZERO,
        "more fuel was the fix, not slots"
    );
    cleanup(&pool, &id).await;
}

fn minute() -> chrono::DateTime<Utc> {
    (Utc::now() - chrono::Duration::minutes(1))
        .duration_trunc(chrono::Duration::minutes(1))
        .unwrap()
}

fn starved_minute() -> MinuteStats {
    // A whole minute held back by fuel; 100 runs of 1e8 fuel each.
    let mut s = MinuteStats::default();
    s.runs = 100;
    s.fuel_used = 10_000_000_000;
    s.fuel_blocked = Duration::from_secs(60);
    s
}

async fn alert(pool: &PgPool, plugin_id: &str) -> Option<(String, serde_json::Value)> {
    sqlx::query_as(
        "SELECT state, detail FROM plugin.alerts
          WHERE plugin_id = $1 AND kind = 'fuel_starved' ORDER BY opened_at DESC LIMIT 1",
    )
    .bind(plugin_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Write `n` fuel-starved minutes ending a minute ago, with `enqueued`
/// arrivals each.
async fn seed_starved(pool: &PgPool, monitor: &PluginMonitor, id: &str, n: i64, enqueued: i64) {
    for k in 0..n {
        let m = minute() - chrono::Duration::minutes(k);
        monitor
            .flush(m, [(id.to_string(), starved_minute())].into())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE plugin.queue_rollups SET enqueued = $3 WHERE plugin_id = $1 AND minute = $2",
        )
        .bind(id)
        .bind(m)
        .bind(enqueued)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fuel_starved_plugin_opens_one_alert_with_the_ideal_rate_and_resolves() {
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let config = PluginConfig {
        fuel_refill_per_s: 1_000_000,
        fuel_refill_max_per_s: 100_000_000_000,
        ..PluginConfig::default()
    };
    let monitor = PluginMonitor::new(pool.clone(), q.clone(), config);

    // Ten minutes held back by fuel: over half the 15-minute window.
    seed_starved(&pool, &monitor, &id, 10, 6000).await;
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    let (state, detail) = alert(&pool, &id).await.expect("an alert opened");
    assert_eq!(state, "open");
    // 1e8 per run × (60 000 arrivals / 900 s) × 1.2 = 8e9/s.
    assert_eq!(detail["ideal_refill_per_s"], 8_000_000_000u64);
    assert_eq!(detail["coverage_pct"], 100);
    assert_eq!(detail["current_refill_per_s"], 1_000_000);

    // Evaluating again does not open a second one.
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin.alerts WHERE plugin_id = $1")
        .bind(&id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(n, 1, "one alert per incident");

    // The load stops: first marked clear, then resolved after a full window.
    sqlx::query("DELETE FROM plugin.queue_rollups WHERE plugin_id = $1")
        .bind(&id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    assert_eq!(
        alert(&pool, &id).await.unwrap().0,
        "open",
        "clear, not yet for a window"
    );
    sqlx::query(
        "UPDATE plugin.alerts SET clear_since = now() - make_interval(secs => $2)
          WHERE plugin_id = $1",
    )
    .bind(&id)
    .bind(ALERT_WINDOW.as_secs_f64() + 1.0)
    .execute(pool.as_ref())
    .await
    .unwrap();
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    assert_eq!(alert(&pool, &id).await.unwrap().0, "resolved");
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn at_the_ceiling_the_alert_says_the_ceiling_is_not_enough() {
    // The plugin already refills at the instance ceiling, and the load
    // needs more: the alert is `capped`, and carries both numbers and the
    // share of the load the ceiling covers.
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let config = PluginConfig {
        fuel_refill_per_s: 2_000_000_000,
        fuel_refill_max_per_s: 2_000_000_000,
        ..PluginConfig::default()
    };
    let monitor = PluginMonitor::new(pool.clone(), q.clone(), config);
    seed_starved(&pool, &monitor, &id, 10, 6000).await;
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    let (state, detail) = alert(&pool, &id).await.unwrap();
    assert_eq!(state, "capped");
    assert_eq!(detail["ideal_refill_per_s"], 8_000_000_000u64);
    assert_eq!(detail["suggested_refill_per_s"], 2_000_000_000u64);
    assert_eq!(detail["ceiling_refill_per_s"], 2_000_000_000u64);
    assert_eq!(detail["coverage_pct"], 25);
    assert_eq!(
        detail["ceiling_setting"],
        "OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S"
    );
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_a_slot_never_raises_the_fuel_alert() {
    // The head waited the whole window — for concurrency. More fuel would
    // not help, so no fuel alert.
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let monitor = PluginMonitor::new(pool.clone(), q.clone(), PluginConfig::default());
    for k in 0..15 {
        let mut s = MinuteStats::default();
        s.runs = 10;
        s.fuel_used = 1000;
        s.concurrency_blocked = Duration::from_secs(60);
        monitor
            .flush(
                minute() - chrono::Duration::minutes(k),
                [(id.clone(), s)].into(),
            )
            .await
            .unwrap();
    }
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    assert!(alert(&pool, &id).await.is_none());
    let r = monitor.rollups(&id, 60).await.unwrap();
    assert_eq!(r.len(), 15);
    assert!(
        r.iter()
            .all(|m| m.concurrency_blocked_ms == 60_000 && m.fuel_blocked_ms == 0)
    );
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_delivery_opens_one_alert_that_resolves_when_handled() {
    let pool = pool().await;
    let q = queue(&pool);
    let id = plugin();
    let monitor = PluginMonitor::new(pool.clone(), q.clone(), PluginConfig::default());
    let delivery = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO plugin.deliveries
             (id, plugin_id, event, invocation_id, payload, state, attempts, max_attempts,
              finished_at, last_reason)
         VALUES ($1, $2, 'file.uploaded', 'inv', '{}', 'stuck', 1, 1, now(), 'trap')",
    )
    .bind(delivery)
    .bind(&id)
    .execute(pool.as_ref())
    .await
    .unwrap();

    monitor.delivery_stuck(&id, delivery, "trap").await;
    monitor.delivery_stuck(&id, delivery, "trap").await;
    let alerts = monitor.alerts(Some(&id), true).await.unwrap();
    assert_eq!(alerts.len(), 1, "once per delivery: {alerts:?}");
    assert_eq!(alerts[0].kind, "delivery_stuck");
    assert_eq!(alerts[0].delivery_id, Some(delivery));

    // An admin retries it: no longer stuck, so the alert resolves.
    assert!(q.retry(&id, delivery).await.unwrap());
    monitor.evaluate_scoped(Some(&id)).await.unwrap();
    let alerts = monitor.alerts(Some(&id), true).await.unwrap();
    assert_eq!(alerts[0].state, "resolved");
    assert!(monitor.alerts(Some(&id), false).await.unwrap().is_empty());
    cleanup(&pool, &id).await;
}
