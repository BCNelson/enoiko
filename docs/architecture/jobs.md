# Background Jobs

Enoiko runs periodic maintenance work through a central **JobRegistry**
scheduler. This document is for implementors adding a new tenant or
debugging an existing one.

The design rationale (why a registry vs. per-service `tokio::spawn`
loops, the two-engine split, plugin future) lives in the plan doc:
[`docs/plan/job-registry.md`](../plan/job-registry.md). This page
is the "how to plug in" reference.

> ## ⚠️ Scheduled jobs run ONE AT A TIME
>
> There is a single supervisor task, and it `await`s each run to
> completion before picking the next. **Two scheduled jobs never
> overlap.** A long run therefore monopolises the scheduled slot — a
> multi-hour job stalls every other scheduled job for its duration.
>
> Only **triggered** runs are concurrent: `JobRegistry::trigger` dispatches
> from the caller's task (the admin HTTP handler), so an operator-triggered
> run executes alongside supervisor ticks.
>
> Read this before reasoning about races, locks or starvation between
> jobs. It is stated here, at the top, because a comment in the loop reads
> "fire and forget from the supervisor's perspective" — meaning it discards
> the *outcome* — and two people have already concluded the opposite from
> it. Details and consequences: [§ Execution and
> locking](#execution-and-locking).

---

## When does a background loop belong here?

Single decision question:

> **"Would an operator plausibly `POST /api/admin/jobs/{name}/trigger`
> to make it run right now?"**

If yes, register it with JobRegistry. You get:

- Uniform admin surface (list, trigger, last-outcome).
- Uniform `oxicloud::scheduler` log line per run with `elapsed_ms`.
- Panic containment (a handler that panics doesn't kill the scheduler).
- Exclusivity: only one in-flight run per job name (a tick that fires
  while the previous run is still going is skipped, with a warning).
- Optional wall-clock timeout.
- Optional acceleration parameter (`?force=true` → `JobRunArgs.force`).

If no — the loop is a queue drainer (`tree_etag_flush_job`), a
continuous event reactor (`content_index_worker`), or a stats printer
(`db_pool_monitor`) — keep it as its own dedicated `tokio::spawn`
loop. Wedging it into JobRegistry adds framework overhead for no
operator benefit.

---

## Current tenants

| Job name           | Cadence                                    | Force semantic                                     | Service |
|---|---|---|---|
| `trash_cleanup`    | 24 h (hardcoded in DI, no env var yet)     | ignored                                            | [`trash_cleanup_service.rs`](../../src/infrastructure/services/trash_cleanup_service.rs) |
| `sync_log_retention` | `OXICLOUD_SYNC_LOG_RETENTION_SWEEP_INTERVAL_HOURS` (default 1 h) | ignored | [`sync_log_retention_service.rs`](../../src/infrastructure/services/sync_log_retention_service.rs) |
| `usage_reconcile`  | `OXICLOUD_STORAGE_USAGE_RECONCILE_SECS` (default 600s, min 30s) | ignored                            | [`storage_usage_service.rs`](../../src/application/services/storage_usage_service.rs) |
| `dedup_gc`         | on-demand only (trash cleanup runs it inline as its tail step) | `force=true` → `garbage_collect_force()` (skip orphan grace) | [`blob_handler.rs`](../../src/infrastructure/services/blob_handler.rs) |
| `grant_cleanup`    | `OXICLOUD_GRANT_CLEANUP_INTERVAL_HOURS` (default 24h) — feature-gated by `OXICLOUD_GRANT_CLEANUP_ENABLED` | `force=true` → `purge(Some(0))` (grace_days=0) | [`grant_cleanup_service.rs`](../../src/infrastructure/services/grant_cleanup_service.rs) |
| `collab_idle_gc`   | `OXICLOUD_COLLAB_IDLE_SCAN_INTERVAL_SECS` (default 300s = 5 min) — registered only when `OXICLOUD_ENABLE_MARKDOWN_COLLAB=true` | ignored — the sweep is unconditional; per-tick work is bounded by `batch_limit`, not by a force flag | [`collab_idle_gc_service.rs`](../../src/infrastructure/services/collab_idle_gc_service.rs) |

> ⚠ **This table lists only the plain `JobHandler` tenants, and that is
> now the minority.** Every long-running job — `backend_migration`,
> `backend_rechunk`, `backend_reclaim`, the `*_consistency` family,
> `content_rescan` — implements [`RecoverableJobHandler`] instead, which
> is a different trait with cursors, checkpoints, cancel/resume, typed
> [`JobParam`]s in place of a single `force` bool, and findings. None of
> them appear above.
>
> The recipe below has the same gap: it documents the plain path only, so
> following it for anything that walks a corpus produces a job that
> cannot be cancelled or resumed. Start from
> `infrastructure/scheduler/recoverable.rs` and a worked example —
> `drive_policies_consistency_service.rs` is the complete small one,
> `content_rescan_service.rs` the complete large one.
>
> [`RecoverableJobHandler`]: ../../src/infrastructure/scheduler/recoverable.rs
> [`JobParam`]: ../../src/infrastructure/scheduler/types.rs

---

## Adding a new job — recipe

### 1. Implement `JobHandler` on your service

```rust
use std::sync::Arc;
use async_trait::async_trait;

use crate::infrastructure::scheduler::{
    JobHandler, JobLock, JobOutcome, JobRegistry, JobRunArgs, NO_LOCK,
};

pub const MY_JOB_NAME: &str = "my_job";  // stable snake_case

#[async_trait]
impl JobHandler for MyService {
    fn name(&self) -> &str {
        MY_JOB_NAME
    }

    /// Nothing. Touches database rows only, never a stored object.
    fn locks(&self, _args: &JobRunArgs) -> &'static [JobLock] {
        NO_LOCK
    }

    async fn run(&self, args: &JobRunArgs) -> JobOutcome {
        // …do work…
        match self.do_the_work().await {
            Ok(count) => JobOutcome::ok_with(
                count,
                serde_json::json!({
                    // Anything useful for `GET /api/admin/jobs` or logs.
                    "bytes_processed": total_bytes,
                    "forced": args.force,
                }),
            ),
            Err(e) => JobOutcome::err(format!("my_job failed: {e}")),
        }
    }
}
```

Rules:
- **`locks()` has no default — you must answer it.** See
  [§ Execution and locking](#execution-and-locking). `NO_LOCK` is a fine
  answer; an answer with no reason on the line above it is not.
- **`name()` must be stable** — it appears in log lines, admin URLs,
  and `admin.background_runs.job_name` (once Part 2 lands). Renaming
  is a breaking change to operator scripts and log dashboards.
- **`args.force` semantics are per-job.** If your job has no
  acceleration mode (e.g. reconciliation, which is always idempotent),
  ignore it. If it does (e.g. skip a grace window), document the
  behaviour on the handler docstring.
- **Return `JobOutcome::ok_with(count, extra)`.** `count` is the
  primary scalar operators read (rows swept, blobs reclaimed).
  `extra` is a free-form JSON blob surfaced in the log line and the
  admin listing.
- **Return `JobOutcome::err(msg)` on failure.** The supervisor logs
  `outcome=err, cause=handler` and continues to the next tick. Don't
  catch panics inside `run()` — the supervisor does it, and hiding
  one loses the `cause=panicked` diagnostic.

### 2. Add a `register()` method to your service

Every service uses the chainable self-registration shape:

```rust
impl MyService {
    /// Register self with the periodic-job scheduler and return the
    /// same `Arc<Self>` for DI-style chaining.
    pub async fn register(self: Arc<Self>, registry: &JobRegistry) -> Arc<Self> {
        let interval = /* Some(Duration::from_secs(...)) or None for on-demand */;
        registry.register(self.clone(), interval, None /* no timeout */).await;
        self
    }
}
```

- **Interval `Some(dur)`** → **scheduled**. The supervisor fires the
  handler every `dur`.
- **Interval `None`** → **on-demand only**. Never fires periodically;
  only reachable via `POST /api/admin/jobs/{name}/trigger` or a
  programmatic call to `registry.trigger(name, args)`. Use for jobs
  whose periodic work happens elsewhere (dedup GC piggybacks on
  trash cleanup) but which still benefit from a uniform admin trigger.
- **Timeout `Some(dur)`** → the supervisor wraps the handler in
  `tokio::time::timeout`. Timeout trip is logged as
  `outcome=err, cause=timeout`. Use sparingly — most native jobs don't
  need it. Note: aborting a task mid-run is best-effort; a handler
  that ignores await points may still finish in the background.

### 3. Wire in `common/di.rs`

One statement per service:

```rust
let my_service = Arc::new(MyService::new(deps...))
    .register(&core.job_registry)
    .await;
```

`register()` panics on error (duplicate job name = DI wiring bug;
boot must fail loud) and emits a `job.registered` log line on
success. No `if let Err(e)` scaffolding needed at the call site.

`core.job_registry` is populated inside `create_core_services` and
lives on `CoreServices`. `SchedulerEngine` spawns the supervisor
task at the end of `build_app_state` after every service has
registered.

### 4. That's it

- `GET /api/admin/jobs` immediately lists the new job.
- `POST /api/admin/jobs/my_job/trigger` runs one dispatch off-schedule.
- `POST /api/admin/jobs/my_job/trigger?force=true` runs one dispatch
  with `JobRunArgs { force: true }`.
- If the job is scheduled, the supervisor fires it at the configured
  cadence.

No handler registration in the router, no admin trigger endpoint to
add — the framework already covers those uniformly.

---

## Execution and locking

### How a run actually reaches a handler

Read this before reasoning about concurrency — two comments in the code
invite the wrong conclusion.

**Scheduled jobs are serial.** `SchedulerEngine::start` spawns ONE supervisor
task, and its loop is `pick_next()` → `sleep(next_at − now)` →
`dispatch(…).await` → repeat. `dispatch` spawns the handler and then awaits
its `JoinHandle`, so the loop is blocked for the entire run: two scheduled
jobs never overlap. The loop's own comment says "fire and forget from the
supervisor's perspective", which means it discards the *outcome* — not that
it continues without waiting.

**Triggered runs are not.** `JobRegistry::trigger` calls the same `dispatch`
from the CALLER's task — the admin HTTP handler — so an operator-triggered
run executes alongside supervisor ticks. That overlap is the concurrency the
backend write lock exists for; a long migration is the canonical case.

Consequences worth holding onto:

- A long run monopolises the scheduled slot. A multi-hour backup stalls every
  other scheduled job for its duration, locks or no locks — which is also a
  form of exclusion, and is accepted rather than engineered around.
- Scheduled-vs-scheduled starvation through locks is therefore impossible:
  while A runs B cannot start anyway, and when A ends B is next.
- **A timeout releases the permit while the handler may still run.** The code
  says so: dropping the `JoinHandle` aborts cooperatively, and "a handler
  that ignores yield points may run to completion in the background". Today
  no job that declares an exclusive lock has a timeout —
  `register_recoverable_job` passes `None` unconditionally and every
  exclusive declarer is recoverable — so the hazard is unreachable. It
  reopens if a recoverable job gains a timeout or a plain handler with one
  declares `Exclusive`, which is why registration should refuse that pairing
  once the framework acquires.

### Two gates, two questions

Two different things stop a job from running, and conflating them is how
both get reasoned about badly.

| gate | question | scope | outcome when it refuses |
|---|---|---|---|
| in-flight permit | is the PREVIOUS run of THIS job still going? | one job | `job.tick_skipped`, `extra.skipped = "already_running"` |
| backend write lock | may this job touch backend objects right now? | across jobs | `job.deferred`, `extra.deferred_reason = "backend_write_locked"` |

The first is a semaphore of one per job name and needs no declaration. The
rest of this section is the second.

### Every job declares what it holds

```rust
fn locks(&self, args: &JobRunArgs) -> &'static [JobLock];
```

**No default implementation**, unlike `description()` and
`is_recoverable()` beside it, which are defaulted so adoption could be
incremental. A default here would let a job added two years from now
silently take no lock and corrupt a backup manifest — which is the class of
omission this exists to prevent, and which has already happened once in
this codebase: `BackendWriteLockReason::Rotation` is a declared variant
that nothing ever acquires, because taking the gate used to be a call an
implementer had to remember.

`NO_LOCK` is a real answer, and most jobs give it. What makes it a
*considered* answer is the reason on the line above it, so a reviewer
treats a bare `NO_LOCK` the way they treat a fix with no test.

The rule for choosing, which needs no knowledge of backups or migrations:

> **Does the job touch backend objects? Write → `Exclusive`. Read →
> `Shared`. Neither → `NO_LOCK`.**

`Shared` is not "read-only and therefore harmless": a full-corpus read
competes for the bandwidth a migration is saturating, and a paged walk can
straddle its cutover. What `Shared` buys is coexistence with ANOTHER
reader — a discovery sweep runs alongside a backup, where a boolean would
have deferred it and lost the run.

### Why the declaration takes `args`

Because the answer can depend on the run's mode. `satellites_consistency`
reads the corpus in discovery and releases blob references under
`?repair=true`, which routes objects into `pending_actions` for
`backend_reclaim`. One arg-independent answer cannot be right for both, and
the previous boolean's own comment recorded the cost of that: it returned a
flat `true` and accepted deferring discovery runs as a false positive.

The slices stay `&'static` — there are finitely many modes, so a job picks
a constant rather than building a `Vec`.

### What the dispatch prologue does

On every dispatch, before the handler is spawned:

1. Take the in-flight permit, or emit `job.tick_skipped`.
2. Read `locks(args)`, and the gate's current holder.
3. **Skip itself.** `backend_migration` declares an exclusive hold *and* is
   the thing holding the gate; without `holder_job()` exclusion it defers
   against its own lock. That deadlock appears the first time somebody
   triggers a migration and in no test of the conflict matrix, so there is
   a test for exactly it.
4. Compare. A conflict defers the tick: `advance_next_run`, a
   `JobOutcome::Ok` carrying `deferred_reason`, `deferred_holder`, `wanted`
   and `held`, and an `audit` line. The handler never runs.

`wanted` and `held` are on the line deliberately: without them an operator
reading "deferred" cannot tell a job that would always conflict from one
that picked a bad moment — and with mode-dependent locks the same job is
either, depending on `?repair=true`.

### The conflict matrix

| wants ↓ / holder → | Shared (`Backup`) | Exclusive (migration, rotation, External) |
|---|---|---|
| `NO_LOCK` | runs | runs |
| `Shared` | **runs** | defers |
| `Exclusive` | defers | defers |

Different resources never conflict; today there is exactly one
(`BackendBytes`), deliberately coarse. A per-storage-entry lock would be
more precise — a rotation on `s3_prod` does not really conflict with a
backup of `local_main` — but it needs a runtime key, which costs the two
properties that make the declaration worth having: a `&'static` set the
registry can validate at boot, and an admin surface that can say "blocked
by" before any run exists.

### A lock is held through a pause

It records "this work is incomplete", not "this work is executing". A
half-rotated backend is exactly the state a reader must not copy from, and
it is no safer for the rotation having stopped — so a lock releases only
when its run ENDS or is CANCELLED.

That is safe only because the one holder that could wedge the system
indefinitely is forbidden from pausing: pausing a backup cancels it and
discards the partial bundle. See
[`backup-and-restore.md`](../plan/backup-and-restore.md) § Job locks.

### Known gaps

Honest list, because each is a decision someone will otherwise rediscover:

- **The acquire side is not wired yet.** The prologue reads the
  declaration to DEFER; nothing yet acquires on a job's behalf, so
  `backend_migration` still calls `try_acquire` by hand and `Rotation`
  remains an unacquired variant. Until that lands, an exclusive declarer
  does not actually exclude anything — it only waits.
- **`backend_rotate` never takes the lock it is supposed to.**
  `BackendWriteLockReason::Rotation` exists, its doc says "Same hold/release
  call as backup", and NOTHING calls it — `backend_migration` is the only
  acquirer in the codebase. So a rotation does not exclude anything today,
  and a migration triggered during one proceeds. This is the concrete
  evidence that an imperative `try_acquire` gets forgotten, and the reason
  the declaration is mandatory while taking the gate is not.
- **The one-slot queue is half-connected.** A deferred TRIGGERED run takes
  the promise, and `release_backend_write_lock` hands it over, but
  `backend_migration`'s own release paths call `gate.release()` directly
  and do not notify the queue. Nothing consults the promise when acquiring
  either, so it cannot hold the door — its only effect is the
  `next_run_at` nudge when a handover does fire. Completing it belongs with
  the acquire side, not before it.
- **Starvation.** Deferral is a skip, not a wait: the loser earns no
  precedence, so two jobs on the same interval can phase-lock and collide
  on every tick — though with ONE supervisor this only bites a triggered
  run against a scheduled one. The intended fix is the reservation above,
  completed: new acquirers refused even when the resource is free, so the
  release genuinely hands over. Depth one is enough; a deeper FIFO only
  orders waiters among themselves, at the cost of persistence and
  unpredictability.
- **A paused holder nobody resumes.** `notify_run_error` fires once when a
  run pauses; nothing fires on day three. Planned: `job_run_stalled` after
  4h (`OXICLOUD_JOBS_PAUSED_ALERT_AFTER`), severity escalating with the
  lock held, naming the only two exits — resume or cancel — since a lock
  has no timeout by design. The watchdog itself declares `NO_LOCK`, or it
  can be blocked by the condition it reports.
- **A stale hold after a crash.** The gate persists its holder, so a
  process killed mid-run restarts with the gate held and nothing running.
  `backend_migration` self-heals by re-acquiring its own hold on resume
  and `External` expires after `EXTERNAL_LOCK_MAX_HOLD`; a
  framework-acquired lock will need the same answer.
- **Multi-resource deadlock.** Impossible with one resource. With two, a
  job holding A and waiting for B against one doing the reverse wedges
  both, so the framework must acquire a job's whole declared set
  atomically or in a fixed order.
- **The write-lock's non-refusing case has no wire test.**
  `tests/api/backend_write_lock.hurl` exercises only `External`, which DOES
  refuse user writes, so nothing at the HTTP layer pins that a holder can
  exist with `readonly: false`. A wire pin is not reachable today — the admin
  endpoint hardcodes `External` — so the contract is held by
  `the_shared_flag_follows_the_per_variant_rule` in the gate's unit tests,
  which asserts it through the `Arc<AtomicBool>` that AuthZ and the
  `X-Server-Status` middleware both read.
- **`backend_consistency` declares `NO_LOCK` against the rule.** It
  enumerates and, in deep mode, reads every object, so the rule says
  `Shared`. It is left as-is because changing it alters when that job
  runs, which deserves its own change answering one question: can a paged
  enumeration straddle a cutover?

---

## Admin surface

Production admin endpoints, always on, audit-logged. Admin-only via
the standard `/api/admin/*` middleware (no dedicated feature flag).

```
GET  /api/admin/jobs
     → [{ name, interval_ms?, next_run_at?, last_run_at?, last_outcome?, running }]

POST /api/admin/jobs/{name}/trigger[?force=<bool>]
     → 200 { ok: true, outcome: { outcome: "ok" | "err", count, extra?, message? } }
     → 404 { error: "job not registered", name }
```

- `interval_ms` / `next_run_at` are absent for on-demand jobs
  (`skip_serializing_if=None`).
- `last_run_at` / `last_outcome` are absent until the first run
  completes.
- `running` is `true` iff the in-flight permit is currently held.
- Every trigger call emits a `target: "audit"` log line
  (`event = "job.trigger"`) before dispatch.

---

## Log lines

Uniform target: `oxicloud::scheduler`.

| Event               | Fields                                                                  | When |
|---|---|---|
| `scheduler.started` | —                                                                       | Supervisor loop starts |
| `scheduler.ready`   | `registered = N`                                                        | All services have registered |
| `job.registered`    | `job`, `cadence` ("every 24 h" / "on-demand")                           | Each `register()` call |
| `job.run`           | `job`, `outcome` (ok\|err), `cause?` (handler\|timeout\|panicked), `count`, `elapsed_ms`, `extra?`, `error?` | Every dispatch |
| `job.tick_skipped`  | `job`, `interval_ms`, `running_for_ms`                                  | Tick fires while the previous run is still going |
| `job.trigger`       | `job`, `force` (audit channel)                                          | Admin `POST /trigger` |

`elapsed_ms` is the raw scalar in the structured field; the human
message renders it as `12ms` / `1.4s` / `4m30s` so `tail -f` operators
see the duration inline.

---

## Testing

The scheduler's own tests live in `src/infrastructure/scheduler/`
(`registry.rs::tests`, `engine.rs::tests`) and use dummy handlers.
No integration test infrastructure is needed to add a new service —
your service's normal unit tests cover the `run()` logic, and the
Hurl suite `tests/api/admin_jobs.hurl` covers the admin surface
generically.

If your service has a test that needs to construct the type WITHOUT
registering with a scheduler (e.g. isolated unit tests), skip the
`.register(&reg).await` chain and use the bare `Arc::new(Service::new(...))`.

---

## Non-goals

- **Cross-job dependencies.** No `depends_on` — each job runs
  independently. If you find yourself needing "job B runs after job A
  completes", route the completion signal through a lifecycle hook
  (`FileLifecycleHook`, `BlobLifecycleHook`), not through the scheduler.
- **Distributed scheduling.** Single-process only. If Enoiko ever
  runs multi-node, the pattern is `SELECT … FOR UPDATE SKIP LOCKED`
  on a lease table — not this design.
- **Cron expressions.** Fixed intervals only. Real cron
  (day-of-week/month, arbitrary times) can layer on top later via a
  `next_run: Box<dyn NextRun>` trait; nothing needs it today.
- **Backfill on startup.** If the process was down when a scheduled
  tick was due, the missed tick is NOT caught up — the next tick fires
  at its normal interval.

---

## Related

- Plan doc: [`docs/plan/job-registry.md`](../plan/job-registry.md)
- Long-running / resumable jobs (Part 2, not yet built):
  [`docs/plan/job-registry.md#part-2--recoverable-run-engine`](../plan/job-registry.md#part-2--recoverable-run-engine)
- Consistency checks (a future Part 2 consumer):
  [`docs/plan/consistency-check.md`](../plan/consistency-check.md)
- Where the locking came from, and the decisions behind holding through a
  pause: [`docs/plan/backup-and-restore.md`](../plan/backup-and-restore.md)
  § Job locks are declared, not arranged
- Retry-then-pause, which is what makes a paused holder possible at all:
  [`docs/plan/jobs-handling-recoverable-error.md`](../plan/jobs-handling-recoverable-error.md)
