//! The server side of the v1 host calls: `call`, `call_status`, `call_wait`,
//! `call_cancel`, `wake_on`, `wake_cancel`.
//!
//! A worker forwards every host call here unchanged ([`super::worker`]), so
//! **every check happens in this file**, against the plugin id the run is
//! bound to — never one the request names. A plugin can see, wait on and
//! cancel only its own calls; another plugin's call id answers `not_found`.
//!
//! Calls are durable rows (`plugin.calls`). The action runs on the host's
//! async runtime, not on the plugin's thread, and outlives the run that
//! submitted it. `call_wait` blocks the run — costing wall-clock time, never
//! fuel — and is capped by the run's own deadline.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use super::delivery_queue::{NewDelivery, PgDeliveryQueue, enqueue_in_tx};
use super::runtime::{HostBridge, host_error};
use crate::application::ports::plugin_ports::{
    ActionContext, ActionFailure, EVENT_PLUGIN_CALL_COMPLETED, KNOWN_PERMISSIONS, PluginAction,
};

/// What a running action's lease adds to its timeout. An expired lease
/// means the server running it is gone. (The timeout itself is the
/// plugin's `action_timeout_ms` limit, stored on the call row.)
const LEASE_SLACK: Duration = Duration::from_secs(60);
/// A pending call older than this was not picked up by the server that
/// accepted it (it died first), so recovery starts it.
const PENDING_GRACE: Duration = Duration::from_secs(30);
/// How often recovery runs.
const RECOVER_EVERY: Duration = Duration::from_secs(30);
/// Largest result an action may return; larger fails the call.
const MAX_RESULT_BYTES: usize = 1024 * 1024;
/// Most ids one `call_wait` may name.
const MAX_WAIT_IDS: usize = 100;
/// Longest idempotency key / wake-up tag, in bytes.
const MAX_KEY_BYTES: usize = 256;
const MAX_TAG_BYTES: usize = 256;
/// `call_wait` re-reads states at least this often, to see completions made
/// by another server instance (which do not reach this one's broadcast).
const WAIT_RECHECK: Duration = Duration::from_secs(1);
/// Kept back from the run's deadline when capping a wait, so the plugin has
/// time to act on the answer.
const WAIT_MARGIN: Duration = Duration::from_millis(50);

/// The registered actions, by name.
#[derive(Default, Clone)]
pub struct ActionRegistry(HashMap<&'static str, Arc<dyn PluginAction>>);

impl ActionRegistry {
    /// Panics on a permission missing from [`KNOWN_PERMISSIONS`]: a manifest
    /// could never declare it, so the action would be unreachable. A startup
    /// bug, not a runtime condition.
    pub fn register(&mut self, action: Arc<dyn PluginAction>) {
        for p in action.permissions() {
            assert!(
                KNOWN_PERMISSIONS.contains(&p),
                "action '{}' needs '{p}', which is not in KNOWN_PERMISSIONS",
                action.name()
            );
        }
        self.0.insert(action.name(), action);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn PluginAction>> {
        self.0.get(name)
    }
}

/// A host-call refusal: a stable code, and a message for the plugin's log.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: String,
    /// Already logged on the audit channel with its own event, so the
    /// generic `plugin.call_refused` line is skipped.
    audited: bool,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            audited: false,
        }
    }
}

impl From<sqlx::Error> for Refusal {
    fn from(e: sqlx::Error) -> Self {
        tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin host call: database error");
        Refusal::new("unavailable", "the host could not complete the request")
    }
}

type OpResult = Result<Value, Refusal>;

/// What one run may do, fixed when it starts: the running version's
/// declarations and settings, and the plugin's limits.
#[derive(Clone)]
pub struct RunScope {
    /// Whether `wake_on` may be used.
    pub subscribes_call_completed: bool,
    /// What the manifest declares; a `call` outside it is refused.
    pub declared: Arc<BTreeSet<String>>,
    /// What the `settings` host call answers.
    pub settings: Arc<serde_json::Map<String, Value>>,
    /// Calls pending or running at once; past it `call` is refused.
    pub max_inflight: u32,
    /// How long each action this run submits may execute.
    pub action_timeout: Duration,
}

/// Owns call execution and answers host calls.
pub struct PluginCallService {
    pool: Arc<PgPool>,
    /// Installed once the services the actions run on exist, which DI
    /// builds after the plugin host (see [`Self::new_pending`]).
    actions: Arc<arc_swap::ArcSwap<ActionRegistry>>,
    /// Whether `actions` is installed. Nothing executes before it is: a
    /// call recovered at startup would otherwise fail as `unknown_action`,
    /// for good, because its action had not been registered YET.
    ready: watch::Receiver<bool>,
    set_ready: Arc<watch::Sender<bool>>,
    queue: Arc<PgDeliveryQueue>,
    /// Fires the id of every call this instance finishes, for `call_wait`.
    completed: broadcast::Sender<Uuid>,
    runtime: tokio::runtime::Handle,
}

impl PluginCallService {
    /// Must be called on the Tokio runtime that will run actions.
    pub fn new(pool: Arc<PgPool>, actions: ActionRegistry, queue: Arc<PgDeliveryQueue>) -> Self {
        let svc = Self::new_pending(pool, queue);
        svc.actions.store(Arc::new(actions));
        svc.set_ready.send_replace(true);
        svc
    }

    /// A service whose actions are installed later ([`Self::install_actions`]).
    /// Until then nothing executes, and `call` answers `unavailable`.
    pub fn new_pending(pool: Arc<PgPool>, queue: Arc<PgDeliveryQueue>) -> Self {
        let (completed, _) = broadcast::channel(1024);
        let (set_ready, ready) = watch::channel(false);
        Self {
            pool,
            actions: Arc::new(arc_swap::ArcSwap::from_pointee(ActionRegistry::default())),
            ready,
            set_ready: Arc::new(set_ready),
            queue,
            completed,
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// Add `extra` to the registered actions and start executing.
    pub fn install_actions(&self, extra: ActionRegistry) {
        let mut all = (**self.actions.load()).clone();
        for (_, a) in extra.0 {
            all.register(a);
        }
        self.actions.store(Arc::new(all));
        self.set_ready.send_replace(true);
    }

    /// Wait until the actions are installed.
    pub async fn wait_ready(&self) {
        let mut rx = self.ready.clone();
        // Err only if the sender is gone, which `self` holds.
        let _ = rx.wait_for(|r| *r).await;
    }

    /// Spawn the recovery loop: start pending calls nobody picked up, and
    /// fail running ones whose server is gone.
    pub fn start_recovery(self: &Arc<Self>) {
        let svc = self.clone();
        self.runtime.spawn(async move {
            let mut tick = tokio::time::interval(RECOVER_EVERY);
            loop {
                tick.tick().await;
                if let Err(e) = svc.recover().await {
                    tracing::warn!(target: "oxicloud::plugins", error = %e, "plugin call recovery failed");
                }
            }
        });
    }

    /// The bridge for one run of `plugin_id`, bound to it for the run's life.
    pub fn bridge_for(
        self: &Arc<Self>,
        plugin_id: &str,
        delivery_id: Option<Uuid>,
        scope: RunScope,
        run_deadline: Instant,
    ) -> Arc<dyn HostBridge> {
        Arc::new(RunHost {
            svc: self.clone(),
            plugin_id: plugin_id.to_string(),
            delivery_id,
            scope,
            run_deadline,
        })
    }

    /// Refuse a `call` the plugin may not make: one needing a permission its
    /// manifest does not declare, or one the admin has not granted. Read
    /// from the database on every call, so a revocation stops the very next
    /// one, even mid-run.
    async fn check_permissions(&self, run: &RunHost, needed: &[&str]) -> Result<(), Refusal> {
        for permission in needed {
            self.check_permission(run, permission).await?;
        }
        Ok(())
    }

    async fn check_permission(&self, run: &RunHost, action: &str) -> Result<(), Refusal> {
        let reason = if !run.scope.declared.contains(action) {
            "not_declared"
        } else {
            let granted: Option<bool> = sqlx::query_scalar(
                "SELECT granted FROM plugin.grants WHERE plugin_id = $1 AND permission = $2",
            )
            .bind(&run.plugin_id)
            .bind(action)
            .fetch_optional(self.pool.as_ref())
            .await?;
            if granted == Some(true) {
                return Ok(());
            }
            "denied_by_admin"
        };
        tracing::info!(
            target: "audit",
            event = "plugin.permission_denied",
            reason,
            plugin_id = %run.plugin_id,
            permission = action,
            delivery_id = ?run.delivery_id,
            "👮🏻‍♂️ plugin call refused: no permission for '{action}'"
        );
        Err(Refusal {
            code: "permission_denied",
            message: if reason == "not_declared" {
                format!("'{action}' is not declared in the manifest")
            } else {
                format!("the admin has not granted '{action}'")
            },
            audited: true,
        })
    }

    // ---- ops ---------------------------------------------------------------

    async fn op_call(&self, run: &RunHost, req: Value) -> OpResult {
        #[derive(Deserialize)]
        struct Req {
            action: String,
            #[serde(default)]
            args: Value,
            key: Option<String>,
        }
        let req: Req = parse(req)?;
        if !*self.ready.borrow() {
            return Err(Refusal::new(
                "unavailable",
                "the server is still starting; retry the run",
            ));
        }
        let actions = self.actions.load();
        // A plugin cannot tell "no such action" from "not mine to call": an
        // unknown name is refused as undeclared (no manifest can declare
        // it), and so is a known action none of whose permissions the
        // manifest declares, before its arguments are looked at.
        let Some(action) = actions.get(&req.action) else {
            self.check_permission(run, &req.action).await?;
            return Err(Refusal::new(
                "unknown_action",
                format!("no action named '{}'", req.action),
            ));
        };
        let possible = action.permissions();
        if !possible.iter().any(|p| run.scope.declared.contains(*p))
            && let Some(first) = possible.first()
        {
            self.check_permission(run, first).await?;
        }
        let args = if req.args.is_null() {
            json!({})
        } else {
            req.args
        };
        action
            .validate(&args)
            .map_err(|m| Refusal::new("invalid_args", m))?;
        // What a call needs depends on its arguments (`grants.set` on a file
        // or a calendar), so it is known only now. Still before the insert,
        // so a revoked permission refuses even a call whose idempotency key
        // would return an existing id.
        self.check_permissions(run, &action.required(&args)).await?;
        if let Some(key) = &req.key
            && (key.is_empty() || key.len() > MAX_KEY_BYTES)
        {
            return Err(Refusal::new(
                "invalid_args",
                format!("a key is 1 to {MAX_KEY_BYTES} bytes"),
            ));
        }
        if action.mutating() && req.key.is_none() {
            return Err(Refusal::new(
                "key_required",
                format!(
                    "'{}' changes state, so it needs an idempotency key",
                    req.action
                ),
            ));
        }

        // Inserted only while the plugin is under its in-flight cap. A call
        // whose key already exists is not new, so it never counts against
        // the cap: retrying a run must not be refused for its own calls.
        let id = Uuid::new_v4();
        let inserted: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO plugin.calls
                    (id, plugin_id, action, args, idempotency_key, delivery_id, timeout_ms)
             SELECT $1, $2, $3, $4, $5, $6, $7
              WHERE (SELECT count(*) FROM plugin.calls
                      WHERE plugin_id = $2 AND state IN ('pending', 'running')) < $8
             ON CONFLICT (plugin_id, idempotency_key) WHERE idempotency_key IS NOT NULL
             DO NOTHING
             RETURNING id",
        )
        .bind(id)
        .bind(&run.plugin_id)
        .bind(&req.action)
        .bind(&args)
        .bind(&req.key)
        .bind(run.delivery_id)
        .bind(
            run.scope
                .action_timeout
                .as_millis()
                .clamp(1, i64::MAX as u128) as i64,
        )
        .bind(i64::from(run.scope.max_inflight))
        .fetch_optional(self.pool.as_ref())
        .await?;

        if inserted.is_some() {
            let svc = self.clone_handle();
            self.runtime.spawn(async move { svc.execute(id).await });
            return Ok(json!({ "call_id": id }));
        }

        // The key exists: the same request is the same call; a different one
        // is a conflict. jsonb equality is semantic (key order ignored).
        let existing = match &req.key {
            Some(key) => {
                sqlx::query(
                    "SELECT id, (action = $3 AND args = $4) AS same
                       FROM plugin.calls WHERE plugin_id = $1 AND idempotency_key = $2",
                )
                .bind(&run.plugin_id)
                .bind(key)
                .bind(&req.action)
                .bind(&args)
                .fetch_optional(self.pool.as_ref())
                .await?
            }
            None => None,
        };
        // Nothing inserted and no existing call: the cap refused it.
        let Some(existing) = existing else {
            return Err(Refusal::new(
                "too_many_inflight",
                format!(
                    "{} calls are already pending or running (the plugin's max_inflight)",
                    run.scope.max_inflight
                ),
            ));
        };
        if existing.get::<bool, _>("same") {
            Ok(json!({ "call_id": existing.get::<Uuid, _>("id") }))
        } else {
            Err(Refusal::new(
                "idempotency_conflict",
                "this key was already used for a different request",
            ))
        }
    }

    async fn op_call_status(&self, run: &RunHost, req: Value) -> OpResult {
        let id = call_id_of(&req)?;
        let mut states = self.states(&run.plugin_id, &[id]).await?;
        Ok(states.remove(0))
    }

    async fn op_call_wait(&self, run: &RunHost, req: Value) -> OpResult {
        #[derive(Deserialize)]
        struct Req {
            ids: Vec<Uuid>,
            mode: WaitMode,
            timeout_ms: u64,
        }
        #[derive(Deserialize, Clone, Copy)]
        #[serde(rename_all = "snake_case")]
        enum WaitMode {
            Any,
            All,
        }
        let req: Req = parse(req)?;
        if req.ids.is_empty() || req.ids.len() > MAX_WAIT_IDS {
            return Err(Refusal::new(
                "invalid_args",
                format!("wait for 1 to {MAX_WAIT_IDS} calls"),
            ));
        }
        // Capped by the run's own deadline: waiting is the run's time.
        let budget = run
            .run_deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(WAIT_MARGIN);
        let deadline = Instant::now() + Duration::from_millis(req.timeout_ms).min(budget);
        // Subscribe BEFORE the first read, so a completion between the read
        // and the wait is not missed.
        let mut done_rx = self.completed.subscribe();
        loop {
            let states = self.states(&run.plugin_id, &req.ids).await?;
            let finished = states.iter().filter(|s| is_finished(s)).count();
            let satisfied = match req.mode {
                WaitMode::Any => finished > 0,
                WaitMode::All => finished == states.len(),
            };
            let now = Instant::now();
            if satisfied || now >= deadline {
                return Ok(json!({ "states": states }));
            }
            let wait = (deadline - now).min(WAIT_RECHECK);
            // Any completion, ours or not, is a reason to re-read; a lagged
            // receiver re-reads too. Both are cheap.
            let _ = tokio::time::timeout(wait, done_rx.recv()).await;
        }
    }

    async fn op_call_cancel(&self, run: &RunHost, req: Value) -> OpResult {
        let id = call_id_of(&req)?;
        self.ensure_own(&run.plugin_id, id).await?;
        let cancelled = self
            .finish(id, "pending", Finish::Cancelled)
            .await
            .map_err(Refusal::from)?;
        Ok(json!({ "cancelled": cancelled }))
    }

    async fn op_wake_on(&self, run: &RunHost, req: Value) -> OpResult {
        #[derive(Deserialize)]
        struct Req {
            call_id: Uuid,
            priority: i64,
            tag: Option<String>,
        }
        if !run.scope.subscribes_call_completed {
            return Err(Refusal::new(
                "not_subscribed",
                format!("subscribe to '{EVENT_PLUGIN_CALL_COMPLETED}' to be woken"),
            ));
        }
        let req: Req = parse(req)?;
        if !(0..=100).contains(&req.priority) {
            return Err(Refusal::new("invalid_args", "priority is 0 to 100"));
        }
        if req.tag.as_ref().is_some_and(|t| t.len() > MAX_TAG_BYTES) {
            return Err(Refusal::new(
                "invalid_args",
                format!("a tag is at most {MAX_TAG_BYTES} bytes"),
            ));
        }

        let mut tx = self.pool.begin().await?;
        // Lock the call: its completion locks it too, so either it finishes
        // before this registration (and we see it finished) or after (and it
        // sees the registration).
        let call = sqlx::query(
            "SELECT state, action, idempotency_key, result, error_code, error_message
               FROM plugin.calls WHERE id = $1 AND plugin_id = $2 FOR UPDATE",
        )
        .bind(req.call_id)
        .bind(&run.plugin_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Refusal::new("not_found", "no such call"))?;
        sqlx::query(
            "INSERT INTO plugin.wakeups (call_id, plugin_id, priority, tag)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (call_id) DO UPDATE
                SET priority = EXCLUDED.priority, tag = EXCLUDED.tag,
                    created_at = now(), fired_at = NULL",
        )
        .bind(req.call_id)
        .bind(&run.plugin_id)
        .bind(req.priority as i16)
        .bind(&req.tag)
        .execute(&mut *tx)
        .await?;
        let state: String = call.get("state");
        let fired = if matches!(state.as_str(), "done" | "failed" | "cancelled") {
            let snapshot = CallSnapshot::from_row(req.call_id, &call);
            fire_wakeup(
                &mut tx,
                &run.plugin_id,
                &snapshot,
                self.queue.policy().max_attempts,
            )
            .await?
        } else {
            false
        };
        tx.commit().await?;
        if fired {
            self.queue.notify();
        }
        Ok(json!({}))
    }

    async fn op_wake_cancel(&self, run: &RunHost, req: Value) -> OpResult {
        let id = call_id_of(&req)?;
        let n = sqlx::query(
            "DELETE FROM plugin.wakeups WHERE call_id = $1 AND plugin_id = $2 AND fired_at IS NULL",
        )
        .bind(id)
        .bind(&run.plugin_id)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok(json!({ "cancelled": n == 1 }))
    }

    // ---- execution ---------------------------------------------------------

    /// Claim a pending call and run its action. A call that was cancelled,
    /// or claimed by another instance, is left alone.
    async fn execute(&self, id: Uuid) {
        self.wait_ready().await;
        let claimed = sqlx::query(
            "UPDATE plugin.calls
                SET state = 'running', started_at = now(),
                    lease_until = now() + make_interval(secs => timeout_ms / 1000.0 + $2)
              WHERE id = $1 AND state = 'pending'
          RETURNING plugin_id, action, args, timeout_ms",
        )
        .bind(id)
        .bind(LEASE_SLACK.as_secs_f64())
        .fetch_optional(self.pool.as_ref())
        .await;
        let row = match claimed {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(target: "oxicloud::plugins", call_id = %id, error = %e, "claiming a plugin call failed");
                return;
            }
        };
        let ctx = ActionContext {
            plugin_id: row.get("plugin_id"),
            call_id: id,
        };
        let action_name: String = row.get("action");
        let args: Value = row.get("args");
        let timeout = Duration::from_millis(row.get::<i64, _>("timeout_ms").max(1) as u64);

        let actions = self.actions.load_full();
        let outcome = match actions.get(&action_name) {
            // Unregistered since submission (a downgrade).
            None => Finish::Failed(ActionFailure::new(
                "unknown_action",
                format!("'{action_name}' is no longer available"),
            )),
            Some(action) => match tokio::time::timeout(timeout, action.execute(&ctx, args)).await {
                Err(_) => Finish::Failed(ActionFailure::new(
                    "action_timeout",
                    format!(
                        "the action ran past the plugin's action_timeout_ms ({} ms)",
                        timeout.as_millis()
                    ),
                )),
                Ok(Err(f)) => Finish::Failed(f),
                Ok(Ok(result)) if result.to_string().len() > MAX_RESULT_BYTES => {
                    Finish::Failed(ActionFailure::new(
                        "result_too_large",
                        format!("the result is over {MAX_RESULT_BYTES} bytes"),
                    ))
                }
                Ok(Ok(result)) => Finish::Done(result),
            },
        };
        if let Finish::Failed(f) = &outcome {
            tracing::info!(
                target: "oxicloud::plugins",
                plugin_id = %ctx.plugin_id,
                call_id = %id,
                action = %action_name,
                code = %f.code,
                "plugin call failed"
            );
        }
        if let Err(e) = self.finish(id, "running", outcome).await {
            tracing::warn!(
                target: "oxicloud::plugins",
                call_id = %id,
                error = %e,
                "recording a plugin call's outcome failed; recovery will fail it as interrupted"
            );
        }
    }

    /// Move call `id` from `from` to its final state and, in the same
    /// transaction, fire its wake-up if one is registered. Returns whether
    /// the call was in `from`.
    async fn finish(&self, id: Uuid, from: &str, outcome: Finish) -> Result<bool, sqlx::Error> {
        let (state, result, code, message) = match outcome {
            Finish::Done(v) => ("done", Some(v), None, None),
            Finish::Failed(f) => ("failed", None, Some(f.code), Some(f.message)),
            Finish::Cancelled => ("cancelled", None, None, None),
        };
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE plugin.calls
                SET state = $3, result = $4, error_code = $5, error_message = $6,
                    lease_until = NULL, finished_at = now()
              WHERE id = $1 AND state = $2
          RETURNING plugin_id, state, action, idempotency_key, result, error_code, error_message,
                    extract(epoch FROM now() - created_at)::float8 AS latency_s",
        )
        .bind(id)
        .bind(from)
        .bind(state)
        .bind(&result)
        .bind(&code)
        .bind(&message)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let plugin_id: String = row.get("plugin_id");
        let snapshot = CallSnapshot::from_row(id, &row);
        metrics::histogram!(
            "oxicloud_plugin_call_seconds",
            "plugin" => plugin_id.clone(),
            "action" => snapshot.action.clone()
        )
        .record(row.get::<f64, _>("latency_s"));
        let fired = fire_wakeup(
            &mut tx,
            &plugin_id,
            &snapshot,
            self.queue.policy().max_attempts,
        )
        .await?;
        tx.commit().await?;
        let _ = self.completed.send(id);
        if fired {
            self.queue.notify();
        }
        Ok(true)
    }

    /// Start pending calls nobody picked up; fail running calls whose lease
    /// expired.
    pub async fn recover(&self) -> Result<(), sqlx::Error> {
        let stale: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM plugin.calls
              WHERE state = 'running' AND lease_until < now()
              LIMIT 1000",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        for id in stale {
            self.finish(
                id,
                "running",
                Finish::Failed(ActionFailure::new(
                    "interrupted",
                    "the server running this action stopped; it may or may not have taken effect",
                )),
            )
            .await?;
        }
        let orphans: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM plugin.calls
              WHERE state = 'pending' AND created_at < now() - make_interval(secs => $1)
              LIMIT 1000",
        )
        .bind(PENDING_GRACE.as_secs_f64())
        .fetch_all(self.pool.as_ref())
        .await?;
        for id in orphans {
            let svc = self.clone_handle();
            self.runtime.spawn(async move { svc.execute(id).await });
        }
        Ok(())
    }

    /// Delete finished calls older than `days`, with their wake-ups.
    pub async fn prune(&self, days: u32) -> Result<u64, sqlx::Error> {
        let n = sqlx::query(
            "DELETE FROM plugin.calls
              WHERE id IN (SELECT id FROM plugin.calls
                            WHERE finished_at < now() - make_interval(days => $1)
                            LIMIT 5000)",
        )
        .bind(days as i32)
        .execute(self.pool.as_ref())
        .await?
        .rows_affected();
        Ok(n)
    }

    // ---- helpers -----------------------------------------------------------

    /// The state of each id, in order; `not_found` if any is not this
    /// plugin's.
    async fn states(&self, plugin_id: &str, ids: &[Uuid]) -> Result<Vec<Value>, Refusal> {
        let rows = sqlx::query(
            "SELECT id, state, result, error_code, error_message
               FROM plugin.calls WHERE plugin_id = $1 AND id = ANY($2)",
        )
        .bind(plugin_id)
        .bind(ids)
        .fetch_all(self.pool.as_ref())
        .await?;
        let by_id: HashMap<Uuid, Value> = rows
            .iter()
            .map(|r| (r.get::<Uuid, _>("id"), state_json(r)))
            .collect();
        ids.iter()
            .map(|id| {
                by_id
                    .get(id)
                    .cloned()
                    .ok_or_else(|| Refusal::new("not_found", format!("no call {id}")))
            })
            .collect()
    }

    async fn ensure_own(&self, plugin_id: &str, id: Uuid) -> Result<(), Refusal> {
        let found: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM plugin.calls WHERE id = $1 AND plugin_id = $2")
                .bind(id)
                .bind(plugin_id)
                .fetch_optional(self.pool.as_ref())
                .await?;
        found
            .map(|_| ())
            .ok_or_else(|| Refusal::new("not_found", format!("no call {id}")))
    }

    /// A cheap handle for spawned tasks.
    fn clone_handle(&self) -> Arc<PluginCallService> {
        Arc::new(PluginCallService {
            pool: self.pool.clone(),
            actions: self.actions.clone(),
            ready: self.ready.clone(),
            set_ready: self.set_ready.clone(),
            queue: self.queue.clone(),
            completed: self.completed.clone(),
            runtime: self.runtime.clone(),
        })
    }
}

enum Finish {
    Done(Value),
    Failed(ActionFailure),
    Cancelled,
}

/// What a `plugin.call_completed` payload reports.
struct CallSnapshot {
    id: Uuid,
    state: String,
    action: String,
    key: Option<String>,
    result: Option<Value>,
    error: Option<Value>,
}

impl CallSnapshot {
    fn from_row(id: Uuid, r: &sqlx::postgres::PgRow) -> Self {
        let code: Option<String> = r.get("error_code");
        let message: Option<String> = r.get("error_message");
        Self {
            id,
            state: r.get("state"),
            action: r.get("action"),
            key: r.get("idempotency_key"),
            result: r.get("result"),
            error: code.map(|c| json!({ "code": c, "message": message.unwrap_or_default() })),
        }
    }
}

/// If `call` has an unfired wake-up, queue its `plugin.call_completed`
/// delivery and mark it fired, inside `tx`. Returns whether one fired.
async fn fire_wakeup(
    tx: &mut sqlx::PgConnection,
    plugin_id: &str,
    call: &CallSnapshot,
    max_attempts: i32,
) -> Result<bool, sqlx::Error> {
    let wakeup = sqlx::query(
        "UPDATE plugin.wakeups SET fired_at = now()
          WHERE call_id = $1 AND fired_at IS NULL
      RETURNING priority, tag",
    )
    .bind(call.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(w) = wakeup else {
        return Ok(false);
    };
    let tag: Option<String> = w.get("tag");
    let payload = json!({
        "call_id": call.id,
        "key": call.key,
        "action": call.action,
        "state": call.state,
        "result": call.result,
        "error": call.error,
        "tag": tag,
    });
    enqueue_in_tx(
        tx,
        &[NewDelivery {
            plugin_id: plugin_id.to_string(),
            event: EVENT_PLUGIN_CALL_COMPLETED.to_string(),
            user_id: None,
            invocation_id: Uuid::new_v4().to_string(),
            payload,
            priority: w.get("priority"),
        }],
        max_attempts,
    )
    .await?;
    Ok(true)
}

/// A call's state in the reply shape the SDK decodes (`CallState`).
fn state_json(r: &sqlx::postgres::PgRow) -> Value {
    let state: String = r.get("state");
    match state.as_str() {
        "done" => json!({ "state": "done", "result": r.get::<Option<Value>, _>("result") }),
        "failed" => json!({
            "state": "failed",
            "error": {
                "code": r.get::<Option<String>, _>("error_code"),
                "message": r.get::<Option<String>, _>("error_message").unwrap_or_default(),
            },
        }),
        other => json!({ "state": other }),
    }
}

fn is_finished(state: &Value) -> bool {
    matches!(
        state["state"].as_str(),
        Some("done" | "failed" | "cancelled")
    )
}

fn parse<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, Refusal> {
    serde_json::from_value(v).map_err(|e| Refusal::new("invalid_args", e.to_string()))
}

fn call_id_of(req: &Value) -> Result<Uuid, Refusal> {
    req["call_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Refusal::new("invalid_args", "call_id must be a call id"))
}

/// The host-call bridge of one run: the plugin id is fixed here, from the
/// run, so nothing the plugin sends can name another.
struct RunHost {
    svc: Arc<PluginCallService>,
    plugin_id: String,
    delivery_id: Option<Uuid>,
    scope: RunScope,
    run_deadline: Instant,
}

impl HostBridge for RunHost {
    fn host_call(&self, op: &str, request: &str) -> String {
        let req: Value = match serde_json::from_str(request) {
            Ok(v) => v,
            Err(e) => return host_error("invalid_args", &format!("request is not JSON: {e}")),
        };
        let svc = &self.svc;
        // Runs on a blocking-pool thread (the delivery runner's), so blocking
        // on the runtime here is allowed.
        let result = svc.runtime.block_on(async {
            match op {
                "call" => svc.op_call(self, req).await,
                "call_status" => svc.op_call_status(self, req).await,
                "call_wait" => svc.op_call_wait(self, req).await,
                "call_cancel" => svc.op_call_cancel(self, req).await,
                "wake_on" => svc.op_wake_on(self, req).await,
                "wake_cancel" => svc.op_wake_cancel(self, req).await,
                // The settings the run started with; no database read.
                "settings" => Ok(Value::Object((*self.scope.settings).clone())),
                other => Err(Refusal::new(
                    "unknown_op",
                    format!("no host call '{other}'"),
                )),
            }
        });
        match result {
            Ok(v) => v.to_string(),
            Err(r) if r.audited => host_error(r.code, &r.message),
            Err(r) => {
                tracing::info!(
                    target: "audit",
                    event = "plugin.call_refused",
                    reason = r.code,
                    plugin_id = %self.plugin_id,
                    op,
                    "👮🏻‍♂️ plugin host call refused: {}",
                    r.message
                );
                host_error(r.code, &r.message)
            }
        }
    }
}

// ---- Test actions ------------------------------------------------------------

/// Actions the test suites call: `test.echo` (read-only, returns its args),
/// `test.sleep` (mutating, `{ "ms": n }` ≤ 10 000), `test.fail` (always
/// fails). Registered only in builds with `test_utils`.
#[cfg(feature = "test_utils")]
pub mod test_actions {
    use super::*;
    use async_trait::async_trait;

    pub struct Echo;
    pub struct Sleep;
    pub struct Fail;

    #[async_trait]
    impl PluginAction for Echo {
        fn name(&self) -> &'static str {
            "test.echo"
        }
        fn mutating(&self) -> bool {
            false
        }
        fn validate(&self, args: &Value) -> Result<(), String> {
            args.is_object()
                .then_some(())
                .ok_or_else(|| "args must be an object".to_string())
        }
        async fn execute(&self, _: &ActionContext, args: Value) -> Result<Value, ActionFailure> {
            Ok(args)
        }
    }

    #[async_trait]
    impl PluginAction for Sleep {
        fn name(&self) -> &'static str {
            "test.sleep"
        }
        fn mutating(&self) -> bool {
            true
        }
        fn validate(&self, args: &Value) -> Result<(), String> {
            match args["ms"].as_u64() {
                Some(ms) if ms <= 10_000 => Ok(()),
                _ => Err("ms must be 0 to 10000".to_string()),
            }
        }
        async fn execute(&self, _: &ActionContext, args: Value) -> Result<Value, ActionFailure> {
            tokio::time::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0))).await;
            Ok(json!({ "slept_ms": args["ms"] }))
        }
    }

    #[async_trait]
    impl PluginAction for Fail {
        fn name(&self) -> &'static str {
            "test.fail"
        }
        fn mutating(&self) -> bool {
            false
        }
        fn validate(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        async fn execute(&self, _: &ActionContext, _: Value) -> Result<Value, ActionFailure> {
            Err(ActionFailure::new("test_failure", "test.fail always fails"))
        }
    }

    /// A registry holding all three.
    pub fn registry() -> ActionRegistry {
        let mut r = ActionRegistry::default();
        r.register(Arc::new(Echo));
        r.register(Arc::new(Sleep));
        r.register(Arc::new(Fail));
        r
    }
}
