//! The v1 host calls against a real Postgres (`just test-integration`).
//!
//! Every test uses its own plugin id and asserts only on its own rows
//! (AGENTS.md § DB integration tests share one database). Host calls block
//! on the runtime, as they do on the delivery runner's blocking thread, so
//! each goes through `spawn_blocking`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::decisions::{DecisionStore, PgDecisionStore};
use super::delivery_queue::{PgDeliveryQueue, RetryPolicy};
use super::host_calls::{PluginCallService, RunScope, test_actions};
use super::runtime::HostBridge;
use super::settings::SettingKind;
use crate::application::ports::plugin_ports::DeliveryState;
use crate::integration_test_support::test_db_url;

struct Fixture {
    pool: Arc<PgPool>,
    queue: Arc<PgDeliveryQueue>,
    calls: Arc<PluginCallService>,
}

async fn fixture() -> Fixture {
    let pool = Arc::new(PgPool::connect(&test_db_url()).await.expect("test db"));
    let queue = Arc::new(PgDeliveryQueue::new(
        pool.clone(),
        RetryPolicy {
            max_attempts: 2,
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
        },
    ));
    let calls = Arc::new(PluginCallService::new(
        pool.clone(),
        test_actions::registry(),
        queue.clone(),
    ));
    Fixture { pool, queue, calls }
}

/// A run scope declaring `declared`, with roomy limits and no settings.
fn scope_declaring(declared: &[&str]) -> RunScope {
    RunScope {
        subscribes_call_completed: false,
        declared: Arc::new(declared.iter().map(|s| s.to_string()).collect()),
        settings: Arc::new(serde_json::Map::new()),
        max_inflight: 16,
        action_timeout: Duration::from_secs(300),
    }
}

const ALL_TEST: [&str; 3] = ["test.echo", "test.sleep", "test.fail"];

fn plugin() -> String {
    format!("test.calls.{}", Uuid::new_v4().simple())
}

impl Fixture {
    /// A bridge for one run of `plugin_id`, lasting `run`, whose manifest
    /// declares every `test.*` action and whose admin has granted them all.
    async fn bridge(&self, plugin_id: &str, woken: bool, run: Duration) -> Arc<dyn HostBridge> {
        let all = ["test.echo", "test.sleep", "test.fail"];
        self.grants()
            .decide(plugin_id, &all.map(|p| (p.to_string(), true)), None)
            .await
            .unwrap();
        self.bridge_declaring(plugin_id, woken, &all, run)
    }

    /// A bridge whose manifest declares `declared`, granting nothing.
    fn bridge_declaring(
        &self,
        plugin_id: &str,
        woken: bool,
        declared: &[&str],
        run: Duration,
    ) -> Arc<dyn HostBridge> {
        let mut scope = scope_declaring(declared);
        scope.subscribes_call_completed = woken;
        self.bridge_scoped(plugin_id, scope, run)
    }

    /// A bridge with an explicit scope.
    fn bridge_scoped(
        &self,
        plugin_id: &str,
        scope: RunScope,
        run: Duration,
    ) -> Arc<dyn HostBridge> {
        self.calls
            .bridge_for(plugin_id, None, scope, Instant::now() + run)
    }

    fn grants(&self) -> PgDecisionStore {
        PgDecisionStore::new(self.pool.clone())
    }

    /// The plugin's `plugin.call_completed` deliveries: (priority, payload),
    /// lowest priority first.
    async fn wakes(&self, plugin_id: &str) -> Vec<(i16, Value)> {
        sqlx::query_as(
            "SELECT priority, payload FROM plugin.deliveries
              WHERE plugin_id = $1 AND event = 'plugin.call_completed'
              ORDER BY priority",
        )
        .bind(plugin_id)
        .fetch_all(self.pool.as_ref())
        .await
        .unwrap()
    }

    async fn cleanup(&self, plugin_id: &str) {
        for table in [
            "plugin.calls",
            "plugin.deliveries",
            "plugin.grants",
            "plugin.upgrade_modes",
            "plugin.limit_overrides",
            "plugin.settings",
        ] {
            sqlx::query(&format!("DELETE FROM {table} WHERE plugin_id = $1"))
                .bind(plugin_id)
                .execute(self.pool.as_ref())
                .await
                .unwrap();
        }
    }
}

/// One host call, from a blocking thread, decoded.
async fn host(bridge: &Arc<dyn HostBridge>, op: &str, req: Value) -> Value {
    let bridge = bridge.clone();
    let op = op.to_string();
    let reply = tokio::task::spawn_blocking(move || bridge.host_call(&op, &req.to_string()))
        .await
        .unwrap();
    serde_json::from_str(&reply).unwrap()
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or("<no error>")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_runs_on_the_host_and_wait_returns_its_result() {
    let f = fixture().await;
    let p = plugin();
    let b = f.bridge(&p, false, Duration::from_secs(10)).await;

    let r = host(
        &b,
        "call",
        json!({ "action": "test.echo", "args": { "n": 42 } }),
    )
    .await;
    let id = r["call_id"].clone();
    assert!(id.is_string(), "{r}");
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [id], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(
        w["states"][0],
        json!({ "state": "done", "result": { "n": 42 } })
    );

    // A failing action is a failed CALL, not a refused request.
    let r = host(&b, "call", json!({ "action": "test.fail" })).await;
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [r["call_id"]], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(w["states"][0]["state"], "failed");
    assert_eq!(w["states"][0]["error"]["code"], "test_failure");
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_requests_are_refused_before_anything_runs() {
    let f = fixture().await;
    let p = plugin();
    let b = f.bridge(&p, false, Duration::from_secs(10)).await;
    // An unknown action can never be declared (the manifest refuses it), so
    // it is refused as undeclared: the plugin cannot tell "does not exist"
    // from "not mine to call".
    let r = host(&b, "call", json!({ "action": "no.such" })).await;
    assert_eq!(code(&r), "permission_denied");
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": "x" }, "key": "k" }),
    )
    .await;
    assert_eq!(code(&r), "invalid_args");
    // A mutating action without a key could act twice on a retried run.
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 1 } }),
    )
    .await;
    assert_eq!(code(&r), "key_required");
    let r = host(&b, "nope", json!({})).await;
    assert_eq!(code(&r), "unknown_op");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin.calls WHERE plugin_id = $1")
        .bind(&p)
        .fetch_one(f.pool.as_ref())
        .await
        .unwrap();
    assert_eq!(n, 0, "no refused request leaves a row");
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idempotency_key_makes_a_retried_call_the_same_call() {
    let f = fixture().await;
    let p = plugin();
    let req = json!({ "action": "test.sleep", "args": { "ms": 1, "x": [1, 2] }, "key": "deprov:u1:step" });

    // Two RUNS, as a retried delivery would be.
    let first = host(
        &f.bridge(&p, false, Duration::from_secs(10)).await,
        "call",
        req.clone(),
    )
    .await;
    // Same request, keys reordered: still the same call (jsonb equality).
    let reordered = json!({ "action": "test.sleep", "args": { "x": [1, 2], "ms": 1 }, "key": "deprov:u1:step" });
    let second = host(
        &f.bridge(&p, false, Duration::from_secs(10)).await,
        "call",
        reordered,
    )
    .await;
    assert_eq!(first["call_id"], second["call_id"], "{first} {second}");

    // The same key for a different request is refused, never silently
    // answered with the old call.
    let other = json!({ "action": "test.sleep", "args": { "ms": 2 }, "key": "deprov:u1:step" });
    let r = host(
        &f.bridge(&p, false, Duration::from_secs(10)).await,
        "call",
        other,
    )
    .await;
    assert_eq!(code(&r), "idempotency_conflict");

    // Keys are per plugin: another plugin's identical key is its own call.
    let q = plugin();
    let theirs = host(
        &f.bridge(&q, false, Duration::from_secs(10)).await,
        "call",
        req,
    )
    .await;
    assert_ne!(theirs["call_id"], first["call_id"]);
    f.cleanup(&p).await;
    f.cleanup(&q).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_cannot_see_or_touch_another_plugins_calls() {
    let f = fixture().await;
    let (mine, theirs) = (plugin(), plugin());
    let r = host(
        &f.bridge(&theirs, false, Duration::from_secs(10)).await,
        "call",
        json!({ "action": "test.echo" }),
    )
    .await;
    let id = r["call_id"].clone();

    let b = f.bridge(&mine, true, Duration::from_secs(10)).await;
    for (op, req) in [
        ("call_status", json!({ "call_id": id })),
        (
            "call_wait",
            json!({ "ids": [id], "mode": "any", "timeout_ms": 10 }),
        ),
        ("call_cancel", json!({ "call_id": id })),
        ("wake_on", json!({ "call_id": id, "priority": 50 })),
    ] {
        let r = host(&b, op, req).await;
        assert_eq!(code(&r), "not_found", "{op}: {r}");
    }
    f.cleanup(&mine).await;
    f.cleanup(&theirs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_a_pending_call_but_not_a_running_one() {
    let f = fixture().await;
    let p = plugin();
    let b = f.bridge(&p, false, Duration::from_secs(10)).await;

    // A pending call, inserted directly: one submitted through `call` starts
    // at once, faster than a test can cancel it.
    let pending = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO plugin.calls (id, plugin_id, action, args) VALUES ($1, $2, 'test.echo', '{}')",
    )
    .bind(pending)
    .bind(&p)
    .execute(f.pool.as_ref())
    .await
    .unwrap();
    let r = host(&b, "call_cancel", json!({ "call_id": pending })).await;
    assert_eq!(r["cancelled"], true, "{r}");
    let s = host(&b, "call_status", json!({ "call_id": pending })).await;
    assert_eq!(s["state"], "cancelled");

    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 500 }, "key": "k" }),
    )
    .await;
    let running = r["call_id"].clone();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let r = host(&b, "call_cancel", json!({ "call_id": running })).await;
    assert_eq!(
        r["cancelled"], false,
        "a started action is not cancelled: {r}"
    );
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [running], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(w["states"][0]["state"], "done");
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_never_outlasts_the_run() {
    // The run has 300 ms left; the plugin asks for 10 s. The wait is the
    // run's time, so it returns at the run's deadline with the call still
    // running, instead of holding the worker past its timeout.
    let f = fixture().await;
    let p = plugin();
    let b = f.bridge(&p, false, Duration::from_millis(300)).await;
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 3000 }, "key": "k" }),
    )
    .await;
    let started = Instant::now();
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [r["call_id"]], "mode": "all", "timeout_ms": 10_000 }),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(w["states"][0]["state"], "running", "{w}");
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wake_on_queues_exactly_one_completion_delivery() {
    let f = fixture().await;
    let p = plugin();

    // Not subscribed to plugin.call_completed: refused.
    let b = f.bridge(&p, false, Duration::from_secs(10)).await;
    let r = host(
        &b,
        "call",
        json!({ "action": "test.echo", "args": { "n": 1 } }),
    )
    .await;
    let r = host(
        &b,
        "wake_on",
        json!({ "call_id": r["call_id"], "priority": 50 }),
    )
    .await;
    assert_eq!(code(&r), "not_subscribed");

    let b = f.bridge(&p, true, Duration::from_secs(10)).await;
    let r = host(
        &b,
        "wake_on",
        json!({ "call_id": Uuid::new_v4(), "priority": 101 }),
    )
    .await;
    assert_eq!(code(&r), "invalid_args", "priority over 100");

    // Registered BEFORE the call finishes: its completion fires it.
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 200 }, "key": "slow" }),
    )
    .await;
    let slow = r["call_id"].clone();
    let r = host(
        &b,
        "wake_on",
        json!({ "call_id": slow, "priority": 80, "tag": "slow" }),
    )
    .await;
    assert!(r.get("error").is_none(), "{r}");
    // Registered AFTER: it fires at once.
    let r = host(
        &b,
        "call",
        json!({ "action": "test.echo", "args": { "n": 7 } }),
    )
    .await;
    let fast = r["call_id"].clone();
    host(
        &b,
        "call_wait",
        json!({ "ids": [fast], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    let r = host(
        &b,
        "wake_on",
        json!({ "call_id": fast, "priority": 20, "tag": "fast" }),
    )
    .await;
    assert!(r.get("error").is_none(), "{r}");
    host(
        &b,
        "call_wait",
        json!({ "ids": [slow], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;

    let wakes = f.wakes(&p).await;
    assert_eq!(wakes.len(), 2, "one per registration: {wakes:?}");
    assert_eq!(wakes[0].0, 20);
    assert_eq!(wakes[0].1["tag"], "fast");
    assert_eq!(wakes[0].1["result"]["n"], 7);
    assert_eq!(wakes[0].1["call_id"], fast);
    assert_eq!(wakes[1].0, 80);
    assert_eq!(wakes[1].1["state"], "done");
    assert_eq!(wakes[1].1["key"], "slow");

    // A cancelled registration never fires.
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 200 }, "key": "c" }),
    )
    .await;
    let id = r["call_id"].clone();
    host(&b, "wake_on", json!({ "call_id": id, "priority": 50 })).await;
    let r = host(&b, "wake_cancel", json!({ "call_id": id })).await;
    assert_eq!(r["cancelled"], true);
    host(
        &b,
        "call_wait",
        json!({ "ids": [id], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(f.wakes(&p).await.len(), 2);
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_fails_an_interrupted_call_and_starts_an_orphan() {
    let f = fixture().await;
    let p = plugin();
    let (interrupted, orphan) = (Uuid::new_v4(), Uuid::new_v4());
    // A server died mid-action (lease expired), and another accepted a call
    // but died before starting it.
    sqlx::query(
        "INSERT INTO plugin.calls (id, plugin_id, action, args, state, started_at, lease_until)
         VALUES ($1, $2, 'test.echo', '{}', 'running', now() - interval '1 hour', now() - interval '1 minute')",
    )
    .bind(interrupted)
    .bind(&p)
    .execute(f.pool.as_ref())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plugin.calls (id, plugin_id, action, args, created_at)
         VALUES ($1, $2, 'test.echo', '{\"n\": 3}', now() - interval '1 hour')",
    )
    .bind(orphan)
    .bind(&p)
    .execute(f.pool.as_ref())
    .await
    .unwrap();

    f.calls.recover().await.unwrap();

    let b = f.bridge(&p, false, Duration::from_secs(10)).await;
    let s = host(&b, "call_status", json!({ "call_id": interrupted })).await;
    assert_eq!(s["state"], "failed");
    assert_eq!(s["error"]["code"], "interrupted");
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [orphan], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(
        w["states"][0],
        json!({ "state": "done", "result": { "n": 3 } })
    );
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_calls_fixture_runs_end_to_end_and_is_woken() {
    // The whole path: a delivery runs calls.wasm (ABI v1) in the runner;
    // its host calls go to the real service; its wake_on queues a
    // plugin.call_completed delivery, which runs it again.
    use super::delivery_runner::DeliveryRunner;
    use super::executor::InProcessExecutor;
    use crate::application::ports::plugin_ports::PluginDispatchPort;

    let f = fixture().await;
    let p = plugin();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        format!(
            "{}/tests/fixtures/plugins/calls.wasm",
            env!("CARGO_MANIFEST_DIR")
        ),
        dir.join("plugin.wasm"),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "[plugin]\nid = \"{p}\"\nname = \"T\"\nversion = \"0.1.0\"\nabi = 1\n\
             entrypoint = \"plugin.wasm\"\n\n[events]\n\
             subscribe = [\"file.uploaded\", \"plugin.call_completed\"]\n\n\
             [permissions]\n\
             \"test.echo\" = {{ reason = \"echo\", required = true }}\n\
             \"test.sleep\" = {{ reason = \"sleep\", required = true }}\n"
        ),
    )
    .unwrap();
    let config = crate::common::config::PluginConfig {
        log_dir: Some(tmp.path().join("logs")),
        ..Default::default()
    };
    let monitor = Arc::new(super::queue_monitor::PluginMonitor::new(
        f.pool.clone(),
        f.queue.clone(),
        config.clone(),
    ));
    let mut manager =
        super::ExtismPluginManager::load_from_dir(config, tmp.path(), InProcessExecutor::factory());
    assert_eq!(manager.loaded_count(), 1, "the v1 fixture loads");
    manager.set_delivery_queue(f.queue.clone());
    manager.set_call_service(f.calls.clone());
    manager.set_monitor(monitor.clone());
    // The fixture calls both; required, so it is inactive until granted.
    manager.set_decision_store(Arc::new(f.grants()));
    f.grants()
        .decide(
            &p,
            &[("test.echo".into(), true), ("test.sleep".into(), true)],
            None,
        )
        .await
        .unwrap();
    manager.load_grants().await.unwrap();
    let manager = Arc::new(manager);
    DeliveryRunner::new(f.queue.clone(), manager.clone(), monitor, 4).start();

    manager.dispatch(crate::application::ports::plugin_ports::PluginEvent {
        name: "file.uploaded",
        user_id: Some("u".into()),
        invocation_id: Uuid::new_v4().to_string(),
        payload: json!({ "path": "/a.jpg", "size": 1, "mime": "image/jpeg" }),
    });

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = f.queue.list(&p, None, 10).await.unwrap();
        let done = rows
            .iter()
            .filter(|d| d.state == DeliveryState::Done)
            .count();
        if rows.len() == 2 && done == 2 {
            assert!(rows.iter().any(|d| d.event == "plugin.call_completed"));
            break;
        }
        assert!(
            !rows
                .iter()
                .any(|d| matches!(d.state, DeliveryState::Stuck | DeliveryState::Retrying)),
            "a run failed: {rows:?}"
        );
        assert!(Instant::now() < deadline, "never finished: {rows:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Three calls: echo 42, the keyed sleep (submitted twice, one row), echo 7.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin.calls WHERE plugin_id = $1")
        .bind(&p)
        .fetch_one(f.pool.as_ref())
        .await
        .unwrap();
    assert_eq!(n, 3);
    f.cleanup(&p).await;
}

// ---- Permissions -------------------------------------------------------------
// docs/plan/plugin-actions-and-permissions.md § Permissions: undeclared and
// denied both answer `permission_denied`, and the grant is read on every call.

#[tokio::test(flavor = "multi_thread")]
async fn a_call_needs_a_declaration_and_a_grant() {
    let f = fixture().await;
    let p = plugin();
    let echo = json!({ "action": "test.echo", "args": { "n": 1 } });

    // Not declared: refused, however the admin decided.
    f.grants()
        .decide(&p, &[("test.echo".to_string(), true)], None)
        .await
        .unwrap();
    let undeclared = f.bridge_declaring(&p, false, &["test.sleep"], Duration::from_secs(10));
    assert_eq!(
        code(&host(&undeclared, "call", echo.clone()).await),
        "permission_denied"
    );

    // Declared and granted: it runs.
    let b = f.bridge_declaring(&p, false, &["test.echo"], Duration::from_secs(10));
    let ok = host(&b, "call", echo.clone()).await;
    assert!(ok["call_id"].is_string(), "{ok}");

    // Declared, not decided: denied.
    let q = plugin();
    let undecided = f.bridge_declaring(&q, false, &["test.echo"], Duration::from_secs(10));
    assert_eq!(
        code(&host(&undecided, "call", echo.clone()).await),
        "permission_denied"
    );

    f.cleanup(&p).await;
    f.cleanup(&q).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_permission_refuses_the_next_call_of_a_run_in_progress() {
    // The grant is read per call, not cached per run: revoking mid-run must
    // stop the run's next call. Also when that call reuses an idempotency key
    // whose call already exists, which would otherwise return the old id.
    let f = fixture().await;
    let p = plugin();
    let b = f.bridge(&p, false, Duration::from_secs(10)).await;
    let sleep = json!({ "action": "test.sleep", "args": { "ms": 1 }, "key": "k1" });
    let first = host(&b, "call", sleep.clone()).await;
    assert!(first["call_id"].is_string(), "{first}");

    f.grants()
        .decide(&p, &[("test.sleep".to_string(), false)], None)
        .await
        .unwrap();
    assert_eq!(code(&host(&b, "call", sleep).await), "permission_denied");
    // Other granted actions still work.
    let echo = host(&b, "call", json!({ "action": "test.echo", "args": {} })).await;
    assert!(echo["call_id"].is_string(), "{echo}");
    f.cleanup(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_decision_store_round_trips_and_forgets() {
    use crate::application::ports::plugin_ports::UpgradeMode::ApplyDenied;
    let f = fixture().await;
    let p = plugin();
    let store = f.grants();
    store
        .decide(
            &p,
            &[("test.echo".into(), true), ("test.fail".into(), false)],
            None,
        )
        .await
        .unwrap();
    store.set_mode(&p, Some(ApplyDenied), None).await.unwrap();
    store
        .decide(&p, &[("test.echo".into(), false)], None)
        .await
        .unwrap();
    let mine = store.load_all().await.unwrap().remove(&p).unwrap();
    assert_eq!(
        mine.decisions.get("test.echo"),
        Some(&false),
        "a decision is replaced"
    );
    assert_eq!(mine.decisions.get("test.fail"), Some(&false));
    assert_eq!(mine.mode, Some(ApplyDenied));
    store.set_mode(&p, None, None).await.unwrap();
    let mine = store.load_all().await.unwrap().remove(&p).unwrap();
    assert_eq!(mine.mode, None, "clearing returns to the instance default");

    store.forget(&p).await.unwrap();
    assert!(!store.load_all().await.unwrap().contains_key(&p));
    f.cleanup(&p).await;
}

// Step 5 (limits): `max_inflight` caps a plugin's pending + running calls,
// counted in the database so it holds across instances. A retried call
// (same key) is not new, so a run retried while its own calls are running
// is never refused for them: the cap must not break idempotent retries.
#[tokio::test(flavor = "multi_thread")]
async fn the_inflight_cap_refuses_new_calls_but_not_retried_ones() {
    let f = fixture().await;
    let p = plugin();
    f.grants()
        .decide(&p, &ALL_TEST.map(|x| (x.to_string(), true)), None)
        .await
        .unwrap();
    let mut scope = scope_declaring(&ALL_TEST);
    scope.max_inflight = 1;
    let b = f.bridge_scoped(&p, scope, Duration::from_secs(10));

    let first = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 2000 }, "key": "a" }),
    )
    .await;
    assert!(first["call_id"].is_string(), "{first}");
    let second = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 1 }, "key": "b" }),
    )
    .await;
    assert_eq!(code(&second), "too_many_inflight");
    let unkeyed = host(&b, "call", json!({ "action": "test.echo" })).await;
    assert_eq!(code(&unkeyed), "too_many_inflight");
    let retried = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 2000 }, "key": "a" }),
    )
    .await;
    assert_eq!(retried["call_id"], first["call_id"], "{retried}");
    f.cleanup(&p).await;
}

// Step 5 (limits): the action timeout is the plugin's `action_timeout_ms`,
// stored on the call when it is made (a call outlives its run and may be
// executed by recovery on another instance). It replaced a fixed 300 s;
// a regression back to a constant would let this sleep finish as `done`.
#[tokio::test(flavor = "multi_thread")]
async fn an_action_past_the_plugins_timeout_fails_as_action_timeout() {
    let f = fixture().await;
    let p = plugin();
    f.grants()
        .decide(&p, &ALL_TEST.map(|x| (x.to_string(), true)), None)
        .await
        .unwrap();
    let mut scope = scope_declaring(&ALL_TEST);
    scope.action_timeout = Duration::from_millis(100);
    let b = f.bridge_scoped(&p, scope, Duration::from_secs(10));
    let r = host(
        &b,
        "call",
        json!({ "action": "test.sleep", "args": { "ms": 3000 }, "key": "t" }),
    )
    .await;
    let stored: i64 =
        sqlx::query_scalar("SELECT timeout_ms FROM plugin.calls WHERE plugin_id = $1")
            .bind(&p)
            .fetch_one(f.pool.as_ref())
            .await
            .unwrap();
    assert_eq!(stored, 100);
    let w = host(
        &b,
        "call_wait",
        json!({ "ids": [r["call_id"]], "mode": "all", "timeout_ms": 5000 }),
    )
    .await;
    assert_eq!(w["states"][0]["state"], "failed", "{w}");
    assert_eq!(w["states"][0]["error"]["code"], "action_timeout");
    f.cleanup(&p).await;
}

// Step 5 (settings): the `settings` host call answers what the run started
// with, so a plugin reads its configuration without a permission and an
// admin's edit applies from the next run, never halfway through one.
#[tokio::test(flavor = "multi_thread")]
async fn the_settings_op_returns_the_runs_settings() {
    let f = fixture().await;
    let p = plugin();
    let mut scope = scope_declaring(&[]);
    scope.settings = Arc::new(
        [
            ("links".to_string(), json!("disable")),
            ("who".to_string(), Value::Null),
        ]
        .into_iter()
        .collect(),
    );
    let b = f.bridge_scoped(&p, scope, Duration::from_secs(10));
    let r = host(&b, "settings", json!({})).await;
    assert_eq!(r, json!({ "links": "disable", "who": null }));
    f.cleanup(&p).await;
}

// Step 5: limit overrides and settings values are admin decisions kept with
// the grants, and removing the plugin forgets them too (a reinstall starts
// clean rather than inheriting an old override).
#[tokio::test(flavor = "multi_thread")]
async fn limits_and_settings_round_trip_and_are_forgotten() {
    let f = fixture().await;
    let p = plugin();
    let store = f.grants();
    store
        .set_limits(
            &p,
            &[
                ("run_fuel".into(), Some(7)),
                ("max_inflight".into(), Some(3)),
            ],
            None,
        )
        .await
        .unwrap();
    store
        .set_limits(&p, &[("max_inflight".into(), None)], None)
        .await
        .unwrap();
    store
        .set_settings(&p, &[("links".into(), Some(json!("keep")))], None)
        .await
        .unwrap();
    let all = store.load_all().await.unwrap();
    let mine = &all[&p];
    assert_eq!(mine.limits.get("run_fuel"), Some(&7));
    assert_eq!(mine.limits.get("max_inflight"), None);
    assert_eq!(mine.settings.get("links"), Some(&json!("keep")));

    // A group setting is checked against auth.subject_groups.
    assert!(
        !store
            .subject_exists(SettingKind::Group, Uuid::new_v4())
            .await
            .unwrap()
    );

    store.forget(&p).await.unwrap();
    assert!(!store.load_all().await.unwrap().contains_key(&p));
    f.cleanup(&p).await;
}
