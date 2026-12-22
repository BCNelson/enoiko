//! `plugin.deliveries` against a real Postgres (`just test-integration`).
//!
//! Every test works on its own plugin id, and asserts only on its own rows:
//! `reclaim_expired` and `prune` sweep the whole table, which other tests
//! share (AGENTS.md § DB integration tests share one database).

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::delivery_queue::{
    AttemptResult, NewDelivery, PgDeliveryQueue, RetryPolicy, enqueue_in_tx,
};
use crate::application::ports::plugin_ports::DeliveryState;
use crate::integration_test_support::test_db_url;

async fn queue(max_attempts: i32) -> (PgDeliveryQueue, Arc<PgPool>) {
    // The schema is applied by tests/common/init-test-schema.sh.
    let pool = Arc::new(PgPool::connect(&test_db_url()).await.expect("test db"));
    let q = PgDeliveryQueue::new(
        pool.clone(),
        RetryPolicy {
            max_attempts,
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
        },
    );
    (q, pool)
}

fn plugin() -> String {
    format!("test.deliveries.{}", Uuid::new_v4().simple())
}

fn row(plugin_id: &str, priority: i16, n: u32) -> NewDelivery {
    NewDelivery {
        plugin_id: plugin_id.to_string(),
        event: "file.uploaded".to_string(),
        user_id: None,
        invocation_id: format!("inv-{n}"),
        payload: serde_json::json!({ "n": n }),
        priority,
    }
}

async fn state_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM plugin.deliveries WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn cleanup(pool: &PgPool, plugin_id: &str) {
    sqlx::query("DELETE FROM plugin.deliveries WHERE plugin_id = $1")
        .bind(plugin_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn claims_highest_priority_then_oldest_and_never_twice() {
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 10, 1), row(&p, 90, 2), row(&p, 90, 3)])
        .await
        .unwrap();

    let first = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    let second = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    let third = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(first.invocation_id, "inv-2", "priority 90, oldest");
    assert_eq!(second.invocation_id, "inv-3");
    assert_eq!(third.invocation_id, "inv-1", "priority 10 last");
    assert_eq!(first.attempt, 1);
    assert!(
        q.claim(&p, Duration::from_secs(60))
            .await
            .unwrap()
            .is_none(),
        "a running delivery is never claimed again"
    );
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn a_failure_retries_with_backoff_then_gets_stuck() {
    let (q, pool) = queue(2).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1)]).await.unwrap();
    let fail = AttemptResult::Retry {
        reason: "trap".into(),
        error: "boom".into(),
    };

    let a1 = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(
        q.complete(&a1, &fail).await.unwrap(),
        Some(DeliveryState::Retrying)
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let a2 = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(a2.attempt, 2);
    assert_eq!(
        q.complete(&a2, &fail).await.unwrap(),
        Some(DeliveryState::Stuck),
        "the last attempt failing makes it stuck"
    );
    assert!(
        q.claim(&p, Duration::from_secs(60))
            .await
            .unwrap()
            .is_none()
    );

    let listed = q.list(&p, Some(DeliveryState::Stuck), 10).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].last_reason.as_deref(), Some("trap"));
    assert!(listed[0].finished_at.is_some());

    // Admin retry: claimable again, fresh budget.
    assert!(q.retry(&p, a2.id).await.unwrap());
    let a3 = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(a3.attempt, 1);
    assert_eq!(
        q.complete(&a3, &AttemptResult::Done).await.unwrap(),
        Some(DeliveryState::Done)
    );
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn a_permanent_failure_is_stuck_at_once() {
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1)]).await.unwrap();
    let a = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    let r = AttemptResult::Permanent {
        reason: "malformed_input".into(),
        error: "too big".into(),
    };
    assert_eq!(
        q.complete(&a, &r).await.unwrap(),
        Some(DeliveryState::Stuck)
    );
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn an_expired_lease_is_reclaimed_and_the_late_runner_cannot_overwrite() {
    // Regression guard for at-least-once: a runner that dies mid-run must not
    // lose its delivery, and if it was only slow, its late completion must not
    // clobber the attempt that took over.
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1)]).await.unwrap();
    let stale = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    sqlx::query(
        "UPDATE plugin.deliveries SET lease_until = now() - interval '1 second' WHERE id = $1",
    )
    .bind(stale.id)
    .execute(pool.as_ref())
    .await
    .unwrap();

    q.reclaim_expired().await.unwrap();
    assert_eq!(state_of(&pool, stale.id).await, "retrying");

    let fresh = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(fresh.id, stale.id);
    assert_eq!(fresh.attempt, 2, "the lost attempt counts");
    assert_eq!(
        q.complete(&stale, &AttemptResult::Done).await.unwrap(),
        None,
        "the stale runner's completion is ignored"
    );
    assert_eq!(state_of(&pool, fresh.id).await, "running");
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn the_outbox_row_exists_only_if_the_producer_commits() {
    let (q, pool) = queue(5).await;
    let p = plugin();

    let mut tx = pool.begin().await.unwrap();
    enqueue_in_tx(&mut tx, &[row(&p, 50, 1)], 5).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(
        q.claim(&p, Duration::from_secs(60))
            .await
            .unwrap()
            .is_none(),
        "rolled back: never delivered"
    );

    let mut tx = pool.begin().await.unwrap();
    enqueue_in_tx(&mut tx, &[row(&p, 50, 2)], 5).await.unwrap();
    tx.commit().await.unwrap();
    let d = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(d.invocation_id, "inv-2");
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn release_gives_a_claim_back_uncounted() {
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1)]).await.unwrap();
    let a = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    q.release(&a).await.unwrap();
    assert_eq!(state_of(&pool, a.id).await, "queued");
    let again = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert_eq!(again.attempt, 1);
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn cancel_and_cancel_all_leave_running_rows_alone() {
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1), row(&p, 50, 2), row(&p, 50, 3)])
        .await
        .unwrap();
    let running = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    assert!(!q.cancel(&p, running.id).await.unwrap(), "running: refused");
    assert!(
        !q.cancel("some.other.plugin", running.id).await.unwrap(),
        "another plugin's id never matches"
    );
    assert_eq!(q.cancel_all(&p, "plugin_removed").await.unwrap(), 2);
    assert_eq!(state_of(&pool, running.id).await, "running");
    cleanup(&pool, &p).await;
}

#[tokio::test]
async fn prune_deletes_only_old_finished_rows() {
    let (q, pool) = queue(5).await;
    let p = plugin();
    q.enqueue(&[row(&p, 50, 1), row(&p, 50, 2)]).await.unwrap();
    let a = q.claim(&p, Duration::from_secs(60)).await.unwrap().unwrap();
    q.complete(&a, &AttemptResult::Done).await.unwrap();
    sqlx::query(
        "UPDATE plugin.deliveries SET finished_at = now() - interval '10 days' WHERE id = $1",
    )
    .bind(a.id)
    .execute(pool.as_ref())
    .await
    .unwrap();

    q.prune(7).await.unwrap();
    let left = q.list(&p, None, 10).await.unwrap();
    assert_eq!(
        left.len(),
        1,
        "the old done row is gone, the queued one stays"
    );
    assert_eq!(left[0].state, DeliveryState::Queued);
    cleanup(&pool, &p).await;
}

// ---- End to end: dispatch → queue → runner → plugin → recorded outcome ----

/// A manager holding one plugin (`wasm` fixture, subscribed to
/// `file.uploaded`) under a unique id, wired to `queue`, with a runner.
fn manager_with_runner(
    wasm: &str,
    queue: Arc<PgDeliveryQueue>,
) -> (tempfile::TempDir, String, Arc<super::ExtismPluginManager>) {
    use super::delivery_runner::DeliveryRunner;
    use super::executor::InProcessExecutor;

    let id = plugin();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = format!(
        "{}/tests/fixtures/plugins/{wasm}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::copy(fixture, dir.join("plugin.wasm")).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "[plugin]\nid = \"{id}\"\nname = \"T\"\nversion = \"0.1.0\"\nabi = 0\n\
             entrypoint = \"plugin.wasm\"\n\n[events]\nsubscribe = [\"file.uploaded\"]\n"
        ),
    )
    .unwrap();
    let config = crate::common::config::PluginConfig {
        log_dir: Some(tmp.path().join("logs")),
        ..Default::default()
    };
    let monitor = Arc::new(super::queue_monitor::PluginMonitor::new(
        queue.pool(),
        queue.clone(),
        config.clone(),
    ));
    let mut manager =
        super::ExtismPluginManager::load_from_dir(config, tmp.path(), InProcessExecutor::factory());
    assert_eq!(manager.loaded_count(), 1, "fixture loads");
    manager.set_delivery_queue(queue.clone());
    manager.set_monitor(monitor.clone());
    let manager = Arc::new(manager);
    DeliveryRunner::new(queue, manager.clone(), monitor, 4).start();
    (tmp, id, manager)
}

fn upload_event() -> crate::application::ports::plugin_ports::PluginEvent {
    crate::application::ports::plugin_ports::PluginEvent {
        name: "file.uploaded",
        user_id: Some("u".into()),
        invocation_id: Uuid::new_v4().to_string(),
        payload: serde_json::json!({ "path": "/a.jpg", "size": 1, "mime": "image/jpeg" }),
    }
}

/// Poll until the plugin's only delivery reaches `want`, or fail after 15 s.
async fn wait_for(q: &PgDeliveryQueue, plugin_id: &str, want: DeliveryState) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let rows = q.list(plugin_id, None, 10).await.unwrap();
        if rows.len() == 1 && rows[0].state == want {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never reached {want:?}: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dispatched_event_is_delivered_and_recorded_done() {
    use crate::application::ports::plugin_ports::PluginDispatchPort;
    let (q, pool) = queue(3).await;
    let q = Arc::new(q);
    let (_tmp, id, manager) = manager_with_runner("hello.wasm", q.clone());
    manager.dispatch(upload_event());
    wait_for(&q, &id, DeliveryState::Done).await;
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_plugin_is_retried_then_stuck() {
    // Before the queue, a trapping plugin's event was simply gone. Now it is
    // retried and, once the budget is spent, kept as `stuck` for an admin.
    use crate::application::ports::plugin_ports::PluginDispatchPort;
    let (q, pool) = queue(2).await;
    let q = Arc::new(q);
    let (_tmp, id, manager) = manager_with_runner("panic.wasm", q.clone());
    manager.dispatch(upload_event());
    wait_for(&q, &id, DeliveryState::Stuck).await;
    let rows = q.list(&id, None, 10).await.unwrap();
    assert_eq!(rows[0].attempts, 2);
    assert_eq!(rows[0].last_reason.as_deref(), Some("trap"));
    cleanup(&pool, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_plugin_keeps_its_deliveries_until_enabled() {
    use crate::application::ports::plugin_ports::PluginManagementPort;
    let (q, pool) = queue(3).await;
    let q = Arc::new(q);
    let (_tmp, id, manager) = manager_with_runner("hello.wasm", q.clone());
    // Enqueue directly: dispatch skips disabled plugins by design.
    manager.set_enabled(&id, false).unwrap();
    q.enqueue(&[row(&id, 50, 1)]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        q.list(&id, None, 10).await.unwrap()[0].state,
        DeliveryState::Queued,
        "not run while disabled"
    );
    manager.set_enabled(&id, true).unwrap();
    q.notify();
    wait_for(&q, &id, DeliveryState::Done).await;
    cleanup(&pool, &id).await;
}
