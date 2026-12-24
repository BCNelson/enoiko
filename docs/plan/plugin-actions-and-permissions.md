# Plugins — host calls, permissions, settings, limits

Status: **design**, not started. First consumer: user deprovisioning
(the SCIM plan, `docs/plan/scim.md`, which lands on top of this work in
Enoiko/enoiko#99 and emits the user lifecycle events this plan acts on).

The plugin runtime today (ABI v0, `src/application/ports/plugin_ports.rs`)
is observe-only. It has two events, `file.uploaded` and `user.login`,
delivered fire-and-forget, with one host function (`log`), no permissions,
and a 250 ms wall-clock limit. This plan adds what a plugin needs to *act*,
and keeps the runtime model as it is: a fresh instance per run, no WASI, no
network, and no state in the instance.

## Goals and non-goals

- **Not specific to deprovisioning.** Deprovisioning is only the first set of
  events and actions. Everything below is general.
- **One kind of run.** There is no "notification" versus "workflow"
  distinction. Every event delivery is one run of `on_<event>`.
- **Every host call is asynchronous.** `call` submits an action and returns
  a call id at once. The plugin then polls it, waits on it, or registers a
  wake-up for when it completes (`wake_on`, a separate call). The SDK builds synchronous-looking wrappers
  (submit, then wait) on top, so plugin code can still read sequentially.
- **The host does not replay.** There is no host-managed journal, no
  re-running from the top, and no host-side `sleep`. See § Later: durable
  execution in the SDK.
- **Core keeps the guarantees.** Every action goes through the same service
  method the admin UI uses, with the same AuthZ, invariants and audit. A
  plugin never touches the database or storage directly.
- Out of scope: network access, plugin-supplied UI code, and host queries
  beyond what the first events need.

## Execution model

```rust
// raw host API: everything is async
let a = host::call("links.disable", json!({ "user_id": uid }), Key("deprov:{uid}:links"))?;    // → CallId
let b = host::call("grants.revoke", json!({ "filter": { "granted_by": uid, "types": ["file", "folder"] } }),
                   Key("deprov:{uid}:shares"))?;
let done = host::call_wait(&[a, b], Duration::from_secs(20))?;   // the two run in parallel
match host::call_status(a)? { CallState::Done(r) => …, CallState::Failed(e) => …, _ => … }

// SDK wrapper: looks synchronous
let r = sdk::call("items.move", json!({ "contents_of": { "type": "drive", "id": home },
                                        "to": heir_root, "folder_name": "From Alice" }),
                  Key("deprov:{uid}:transfer"))?;          // = call + call_wait
if r["moved"] == 0 { /* … */ }

// or finish the run and be woken later, at a chosen priority
let t = host::call("items.move", args, Key(…))?;
host::wake_on(t, Priority(50), Tag("transfer-done"))?;
// → a later `plugin.call_completed` run carries the call's result and the tag
```

1. An event is written to a **durable queue** (Postgres). Where the event
   comes from a transaction (an upload commit, a deactivation), the row is
   written **in that transaction**. This outbox means an event is never lost,
   and is never delivered for work that rolled back.
2. A worker runs the handler: one instance, one invocation.
3. `call` checks the **permission and the argument shape at once**. A
   refusal is returned to the plugin immediately (`PermissionDenied`,
   `InvalidArgs`). If accepted, it writes a **durable call row** and returns
   its id. The action then executes on the host's async runtime, **not on the
   plugin's thread**, so several calls can run in parallel.
4. The plugin learns the outcome in one of three ways:
   - **`call_status(id)`**: non-blocking. Returns `Pending | Running |
     Done(result) | Failed(error) | Cancelled`.
   - **`call_wait(ids, timeout)`**: blocks until any or all of the ids
     finish, or the timeout passes. Waiting uses wall-clock time but **no
     fuel**, so the SDK waits instead of busy-polling.
   - **`wake_on(id, priority, tag?)`**: a separate registration, so it can
     be made for any of the plugin's own calls, including one submitted by
     an earlier run. The plugin may then finish its run. When the call
     completes, a **`plugin.call_completed`** run (call id, key, action,
     result or error, tag) is queued at that priority; see § Scheduling. The
     plugin must subscribe to that event. If the call has **already**
     finished when `wake_on` is made, the wake-up is queued at once, so there
     is no window in which a completion is missed. Registering the same call
     id twice replaces the earlier registration.
5. The run ends with the handler's return value. `ok: true` → done.
   A trap, a limit hit, or `ok: false` → the event is **retried** with
   backoff. After N attempts the delivery is **stuck**, and the admin can
   retry or cancel it.
6. **Calls outlive their run.** A submitted call keeps going even if the run
   that submitted it ends, fails or times out. A run that wants a call
   stopped calls `call_cancel(id)`; this is best effort, and only effective
   before the action starts.

Delivery states: `queued → running → done | retrying → stuck | cancelled`.
Call states: `pending → running → done | failed | cancelled`.

### Retries and idempotency keys (plugin-controlled)

A retry runs the handler **again from the beginning**, and calls submitted by
the earlier attempt have already happened or are still running. The host
does not replay anything. Instead, **every mutating `call` takes an
idempotency key chosen by the plugin**:

- The key is unique per plugin. Submitting a key that already exists **does
  not create a second call**: it returns the **existing call's id**, and the
  plugin waits on or checks that call as usual.
- The same key with **different arguments** is refused (`IdempotencyConflict`).
- The call row is written in the same transaction as the action's effect
  where possible, so "done" and "the effect happened" cannot disagree.

The plugin decides what a key means. Deriving it from the event
(`deprov:{uid}:transfer`) makes a retry safe, and leaving it unique per
attempt deliberately makes the action repeatable. Read-only calls take no
key. Keys are the first of the primitives the SDK builds on later.

### Scheduling: priority queue and fuel budget

Every run (event deliveries, `plugin.call_completed` wake-ups and retries)
goes through **one queue per plugin**, ordered by priority and then by age.

- **Priority** is an integer `0..=100`; higher runs first.
  - Wake-ups take the priority given to `wake_on`.
  - Core events are delivered at the **subscription's priority**, declared
    per event in the manifest (`subscribe = [{ event = "user.deactivated",
    priority = 80 }]`, default `50`), so an author can rank them against
    their own wake-ups.
  - A retry keeps the priority of the run it retries.
- **Fuel budget.** Each plugin has a fuel bucket that refills at
  `fuel_refill_per_s`, up to `fuel_capacity`. The head of the queue is
  started **only when the bucket holds at least `run_fuel`**, a full run's
  worth. The host **reserves** `run_fuel` at the start and refunds what the
  run did not use at the end, so a run can never be cut short by the budget,
  only by its own `run_fuel` limit.
- **Strict priority, no aging.** A run's priority never changes while it
  waits. Under steady high-priority load, a low-priority run can wait
  indefinitely, and that is the plugin author's choice to make: priorities
  are the author's own ranking of the author's own work, within one
  plugin's queue, so one plugin can never starve another. The queue view
  (§ Admin UI) shows how long each run has waited.
- **Waiting runs hold nothing:** a queued run is a row, not an instance or a
  thread. `max_concurrent` still caps how many of a plugin's runs execute at
  once, and the fuel budget decides when the next one may start.
- **State lives in memory, per server.** Queue rows are durable, but the
  bucket level is not. A restart starts every bucket full, which is
  harmless: the budget is a rate limit, not a safety property. With several
  server instances, each one enforces its own bucket, so the effective rate
  is per instance. Revisit if multi-instance deployments become common.

### Queue metrics and fuel alerts

**Prometheus** (on the existing `/metrics`, following the `oxicloud_*`
naming). Labels are only `plugin` and, where noted, `outcome` / `action`, so
cardinality is bounded by installed plugins:

| metric | type | what it answers |
|---|---|---|
| `oxicloud_plugin_queue_depth{plugin}` | gauge | runs waiting |
| `oxicloud_plugin_queue_bytes{plugin}` | gauge | payload bytes waiting |
| `oxicloud_plugin_queue_wait_seconds{plugin}` | histogram | enqueue → start latency |
| `oxicloud_plugin_blocked_milliseconds_total{plugin,reason}` | counter | time the head of the queue was ready but held back, by `reason = fuel / concurrency` (milliseconds: the `metrics` crate's counters are integers, and whole seconds would lose every short wait) |
| `oxicloud_plugin_fuel_level{plugin}` | gauge | current bucket level |
| `oxicloud_plugin_run_fuel{plugin}` | histogram | fuel actually used per run |
| `oxicloud_plugin_run_seconds{plugin}` | histogram | run duration |
| `oxicloud_plugin_runs_total{plugin,outcome}` | counter | `ok / failed / timeout / fuel_exhausted / …` |
| `oxicloud_plugin_call_seconds{plugin,action}` | histogram | call latency, submit → done |
| `oxicloud_plugin_calls_inflight{plugin}` | gauge | calls pending or running |
| `oxicloud_plugin_deliveries_stuck{plugin}` | gauge | deliveries needing an admin |

**In the admin UI.** The server cannot read back from Prometheus, so it also
keeps a **per-minute rollup** per plugin in Postgres: max depth, max bytes,
wait p50/p95, seconds blocked by fuel and by concurrency, runs, and fuel
used. Rollups are kept 30 days and swept by a job. The plugin's page charts
them, next to the live queue view.

**Fuel-starvation alert.** A plugin is **fuel-starved** when the head of its
queue was ready to run (a concurrency slot was free) but waited for the
bucket to refill. The alert opens when either threshold is crossed over a
sliding window; both have instance defaults and per-plugin overrides:

- fuel-blocked time ≥ `fuel_starved_ratio` of the window (default 50 % of
  15 minutes), or
- queue wait p95 ≥ `queue_wait_alert_s` (default 300 s) **while** fuel is
  the blocking reason.

When it opens:

- **The admins are notified once per incident**, through an in-app
  notification to every admin, and the jobs notification channels (email,
  webhook) when configured. A dashboard advisory flag shows while it stays
  open. It closes after the condition has been clear for a full window, and
  that sends a "resolved" note.
- **The alert carries a suggestion.** Observed fuel per run × observed
  arrival rate, plus 20 % headroom, gives the **ideal** `fuel_refill_per_s`.
  The alert links to the plugin's limits page with the value pre-filled:
  **one click to apply, never automatic**.
- **When the ideal is above the instance ceiling, the admin is told that the
  capped value is not enough.** The alert, the notification and the limits
  page all show both numbers, and never just the capped one:
  *"Ideal: 8 M fuel/s. Instance maximum: 5 M fuel/s. Applying the maximum
  covers about 62 % of the observed load, so this plugin's queue will keep
  growing."*
  - Applying the capped value is still offered, labelled as a partial fix.
  - The alert **does not resolve** on applying it. It changes to
    **capped**, since the plugin is still short of fuel, and stays visible
    until the load drops or the ceiling is raised.
  - The message names the instance setting that sets the ceiling, because
    raising it is the only complete fix.
  - The limits page keeps a warning beside the fuel setting for as long as
    an override sits at the ceiling below the ideal. The page is where an
    admin returns to, and the notification is long gone by then.
- **The cause stays honest.** If the head was waiting for a concurrency slot
  rather than fuel, more fuel would not help, so no fuel alert is raised.
  The charts show the concurrency-blocked time, so an admin can raise
  `max_concurrent` instead.
- Logged as `plugin.fuel_starved` / `plugin.fuel_starved_resolved` on the
  operational channel (`target: "oxicloud::plugins"`). This is not a
  security outcome, so not `audit`.

The same alert mechanism also covers **stuck deliveries**
(`plugin.delivery_stuck`), with the same notification paths, once per
delivery.

### Performance (10k-user target)

Every event becomes a row. Three things bound the cost:

- **No subscriber, no row.** `has_subscribers` already skips building the
  payload; it now skips the enqueue as well.
- **No extra round trip on the request path**, thanks to the outbox insert.
  `user.login` is the one enqueue on a hot path. Measure it with a
  `bench_*` example before rollout.
- Call rows are written only for calls that are actually made. Finished
  calls are swept after a retention period longer than the retry window
  (keys must outlive every possible retry of the event that used them).
- Calls run on the async runtime, not the blocking pool, so a plugin waiting
  on a slow action holds no extra thread beyond its own run.

## Host functions (namespace `oxicloud:host:v1`)

| function | blocks? | notes |
|---|---|---|
| `log(level, msg)` | no | unchanged |
| `call(action, args, key?) → CallId` | no | checks permissions and argument shape at once; the key is required for mutating actions |
| `call_status(id) → CallState` | no | `pending / running / done(result) / failed(error) / cancelled` |
| `call_wait(ids, mode, timeout) → [CallState]` | until `any`/`all` finish or the timeout passes | counts against `run_timeout_ms`, not fuel |
| `call_cancel(id)` | no | best effort, before the action starts |
| `wake_on(id, priority, tag?)` | no | queue a `plugin.call_completed` run when the call finishes; the tag (≤ 256 bytes) comes back in the payload |
| `wake_cancel(id)` | no | drop a registration that has not been queued yet |
| `settings() → json` | no | the plugin's current settings |

A plugin can only see and wait on **its own** calls. Ids from another plugin
answer as not found.

The SDK provides sync-looking `sdk::call(…)` (call + wait-all + unwrap) and
helpers such as `sdk::all([...])` for parallel calls.

v0 plugins keep working: they import only `oxicloud:host:v0` `log`, and a v0
handler is a v1 run that makes no calls.

## Events and actions

The lists below are what deprovisioning needs. Adding to either is additive:
a new name, a payload builder, and a service-side executor.

- **Events:** `plugin.call_completed` is added here. The user lifecycle
  events (`user.created`, `user.suspended`, `user.resumed`,
  `user.deactivated`, `user.reactivated`) are added by the SCIM work that
  builds on this plan; the durable queue here carries them like any other
  event.
- **Actions:** generic, not deprovisioning-shaped (decided 2026-12-22):
  `grants.list` / `grants.set` / `grants.revoke` on any resource kind,
  `items.move` (files and folders, across drives), and the reversible
  `links.disable` / `links.enable`. "Remove a member", "hand a drive's
  ownership over" and "revoke what they shared" are SDK compositions
  (`wasm/enoiko-plugin-sdk/src/actions.rs`), not host actions. Handing a
  personal drive over is moving its contents, not reclassifying the drive:
  one path for every move, at the cost of time proportional to the number
  of items. `user.delete` is still to come. Each write goes through the
  same gated core a user's write does, executed with the plugin as caller
  (see below), and the invariants are never relaxed: never leave a drive
  without an owner, never touch the instance Owner or what it owns, and a
  recipient is an active internal user.

**Caller identity.** A plugin acts as a **service principal** distinct from
any user (`Subject::Plugin(id)`). AuthZ treats it as holding exactly the
actions it was granted, and audit lines name it. That keeps "the plugin did
it" separate from "an admin did it".

## Permissions

The manifest declares everything the plugin may use. **The admin can deny
any single entry.**

```toml
[permissions]
"items.move"         = { reason = "Hand a departed user's files to their manager", required = true }
"grants.write:files" = { reason = "Remove a departed user from shared drives" }
"links.disable"      = { reason = "Stop public links of departed users" }
"user.profile:read"  = { reason = "Look up the user's manager" }
```

- **Undeclared means unavailable:** calling it is refused, the same as a
  denial.
- **Denied action:** `call` returns `PermissionDenied`, and the plugin can
  branch on it.
- **Denied data permission:** those fields are absent from payloads and
  lookups. Without `user.profile:read`, payloads carry only opaque ids, as
  in v0.
- **`required = true`:** if the admin denies it, the plugin stays
  **disabled**, and the UI says which permission is missing.
- **Revoked while a run is in progress:** the next call is refused.
- **Upgrades never grant anything automatically.** What happens to an
  upgrade that declares a NEW permission is a setting, with an instance
  default and a per-plugin override:
  - **`hold` (default):** the new version is stored but **not activated**.
    The current version keeps running, and handles new events, on its
    existing grants. The admin sees "upgrade waiting for approval" with the
    new permissions and their reasons. Approving grants the ones chosen and
    activates the new version; rejecting discards it.
  - **`apply_denied`:** the new version activates at once, with the new
    permissions denied. A newly declared `required` one leaves the plugin
    disabled, as for any denied required permission.

  An upgrade that declares no new permission activates immediately in
  either mode. That includes one that drops a permission or only rewords a
  reason (the new reason is shown, but nothing is held). An upgrade that
  newly marks an EXISTING granted permission `required` changes nothing,
  since it is already granted. A run already in progress finishes on the
  version it started with. Audit: `plugin.upgrade_held`,
  `plugin.upgrade_approved`, `plugin.upgrade_rejected`.
- **Audit:** `plugin.permission_changed` (grant/deny edits) and
  `plugin.permission_denied` (reason `not_declared` / `denied_by_admin`,
  with `plugin_id`, `permission`, `delivery_id`).

Manifest validation changes from "`[permissions]` must be empty" to "every
key is a known permission name, and has a `reason`".

## Limits

One set of limits for every run.

```toml
[limits]                       # author recommendations; every key optional
memory_pages      = 256        # × 64 KiB
run_fuel          = 50_000_000 # plugin compute per run; time spent in host calls does not count
run_timeout_ms    = 60_000     # wall clock for the whole run, host calls included
action_timeout_ms = 30_000     # per call, from start of execution
fuel_refill_per_s = 5_000_000  # fuel budget refill rate (§ Scheduling)
fuel_capacity     = 100_000_000 # fuel budget size; must be ≥ run_fuel
max_concurrent    = 4          # simultaneous runs of this plugin
max_inflight      = 16         # this plugin's calls pending or running at once
```

Effective value = per-plugin admin override, else the author's
recommendation, else the instance default, **capped at the instance
ceiling** (`PluginConfig`, extended with `max_*`).

- If a recommendation is above the ceiling, the plugin installs capped, and
  the consent screen says so.
- A run that hits a limit fails, and the event is retried like any other
  failure. A delivery that keeps hitting a limit becomes stuck with the
  reason (`fuel_exhausted`, `run_timeout`, `memory_exhausted`). The admin
  can raise the limit and retry it.
- A call that exceeds `action_timeout_ms` ends `failed(action_timeout)`; the
  plugin sees that through status, wait or a wake-up like any other failure.
  `call` past `max_inflight` is refused at once (`TooManyInflight`).
- `fuel_capacity` below `run_fuel` would mean no run can ever start, so the
  effective `fuel_capacity` is raised to at least the effective `run_fuel`.
- If an upgrade raises a recommendation, an existing override stays in
  force; the UI flags the change.
- Overrides are stored in `plugin.limit_overrides`, one row per key with
  who set it, beside the grants (`decisions.rs`).

## Settings

```toml
[settings]
fallback   = { type = "user",   label = "Recipient when the user has no manager" }
links      = { type = "choice", options = ["disable", "keep"], default = "disable" }
```

The admin UI **renders a form from this schema**. Plugins never ship HTML or
JS, because plugin code running inside the admin pages would be an XSS
hole. Values are stored in Postgres, validated against the schema, and read
through `settings()`. Field types: string, integer, boolean, choice, user,
group.

## Admin UI

- Per plugin: the permissions (each one with its reason, a grant/deny
  switch, and a required marker), limits (recommended / ceiling /
  current), and settings.
- Deliveries: a list filterable by state. Each shows its attempts and the
  calls each attempt submitted. Stuck deliveries can be retried or
  cancelled.
- Calls: a list filterable by plugin, action and state, with arguments,
  result or error, the delivery that submitted it, and any wake-up
  registered on it. Pending calls can be cancelled.
- Metrics: per plugin, charts of the per-minute rollups (§ Queue metrics
  and fuel alerts), any open alert with its suggested fuel value and an
  apply button, and the alert thresholds.
- Queue: per plugin, the queued runs in priority order with their priority
  and wait time, and the current fuel bucket level, so "why hasn't
  this run started?" has a visible answer.
- Install / upgrade: a consent screen listing permissions and any limits
  that were capped. A **held upgrade** appears as a pending item on the
  plugin, with approve (choosing which new permissions to grant) and
  reject, and shows which version is running meanwhile.
- A per-plugin "on upgrade with new permissions" setting (`hold` /
  `apply_denied`), defaulting to the instance setting, which defaults to
  `hold`.

## Plugins in the default build, and process isolation

**Decided 2026-12-22: the plugin runtime is compiled into the default build.**
That covers the Docker image and the release binaries. Plugins still stay off
unless `OXICLOUD_ENABLE_PLUGINS=true`. Consequences:

- **Minimum Rust becomes ≥ 1.97**, since wasmtime 50 needs it. Today the
  Dockerfile builds with `rust:1.96-alpine`, and `Cargo.toml` declares
  `rust-version = "1.96"`. Both move together with the feature change.
- Every shipped binary links wasmtime, so a wasmtime vulnerability is
  present in every deployment, even where plugins are off. Being off at
  runtime means the code is never reached, but `cargo audit` will flag
  every advisory against every build. That is why the isolation below
  comes **first**.

### Threat

A bug in wasmtime (a JIT miscompile, a bounds-check escape, a host-call
memory bug) can let a malicious `.wasm` run native code **inside the server
process**. There it can reach the database pool, the JWT signing key, every
user's files and every secret in the environment. The WASM sandbox is the
only wall today, and it is a single wall.

### Design: plugins run in a separate, locked-down worker process

```
enoiko (server)                                   enoiko plugin-worker (one per plugin)
  durable queue, permissions, actions  ◄── RPC ──►  wasmtime + extism, the plugin
  holds DB, keys, files                 socketpair    holds: its .wasm, nothing else
```

- **One worker process per enabled plugin**, spawned by the server from the
  same binary (`enoiko plugin-worker`). Plugins are therefore isolated from
  each other too. A worker lives as long as its plugin is enabled, caches
  the compiled module, and runs one run at a time (`max_concurrent`
  workers per plugin if that limit is above 1).
- **The worker holds nothing worth stealing.** It is spawned with:
  - an **empty environment** (no `DATABASE_URL`, no secrets) and only
    stdin, stdout, stderr and the RPC socket open;
  - a working directory it cannot write to;
  - the plugin's `.wasm` passed over the socket, not opened from disk.
- **Every host call is an RPC to the server, and the server decides.**
  `call`, `call_status`, `call_wait`, `wake_on`, `settings` and `log` all
  cross the socket. **Permission checks, idempotency and limits live in the
  server, never in the worker**, because a compromised worker must be
  assumed to send anything. The connection is bound to one plugin id when
  the worker is spawned, so a compromised worker can act only with that
  plugin's grants, which the admin already consented to. Each message is
  size-capped and validated like any untrusted input.
- **The OS sandbox** (Linux), applied by the worker to itself before it
  reads any plugin bytes:
  - `prctl(PR_SET_NO_NEW_PRIVS)`, and all capabilities dropped;
  - **Landlock:** no filesystem access at all (kernel ≥ 5.13, unprivileged);
  - **seccomp-bpf:** an allowlist of the syscalls wasmtime and the RPC loop
    need (memory mapping, futex, read/write on the open fds, clocks, exit).
    In particular **no `socket`, `connect`, `open*`, `execve` or `ptrace`**,
    so even native code in the worker cannot open the network or a file;
  - **rlimits** on core dumps, file size and open files, and the process
    marked non-dumpable (no address-space or CPU-time limit: see step 4 of
    the launch sequence);
  - a network namespace too, where the platform allows unprivileged user
    namespaces. Many container runtimes do not, which is why seccomp and
    Landlock carry the guarantee and the namespace is extra.

  Crates: `landlock`, `seccompiler` (from Firecracker), and `rustix` for
  rlimits and `prctl`.
  No external tool such as `bwrap` or `nsjail`, so the Alpine image needs
  nothing new.
- **macOS** gets the separate process, the empty environment, rlimits and
  per-plugin workers, but not Landlock or seccomp. The admin UI and the boot
  log say the sandbox there is partial.
- **Fail closed.** If the sandbox cannot be fully applied (an old kernel, no
  Landlock, seccomp refused), the worker refuses to load plugins and reports
  why. The admin can opt into running with a partial sandbox
  (`OXICLOUD_PLUGINS_ALLOW_PARTIAL_SANDBOX=true`), which shows a permanent
  warning. The default is security over availability, per VISION.
- **Supervision.** The server watches each worker. A crash, a hang past the
  run's wall-clock limit (killed with SIGKILL), or a malformed message ends
  the run as failed, and the durable queue retries it as usual. Repeated
  crashes back off exponentially, then disable the plugin with a reason and
  an admin alert.

### Launch sequence

**In the server** (a supervisor in `infrastructure/services/plugins/`,
replacing the in-process runtime behind the same `PluginDispatchPort`):

1. `UnixStream::pair()` creates the RPC channel. One end stays in the
   server; the other becomes the child's stdin and stdout. Passing it as
   stdio avoids `pre_exec` (unsafe, async-signal-safe code only) and any
   fd-inheritance tricks, since Rust marks every other fd close-on-exec.
2. `std::process::Command` (the supervisor runs on the blocking pool) on
   **`/proc/self/exe`** on Linux, so the
   worker is the exact binary that is running even if an upgrade replaced
   the file on disk; `current_exe()` elsewhere. The command is
   `plugin-worker`, with:
   - `env_clear()`: no `DATABASE_URL`, no `OXICLOUD_*`, no secrets;
   - `current_dir("/")`;
   - stderr as a pipe, read by the server and forwarded into the plugin's
     log (worker panics and sandbox reports land there);
   - `process_group(0)`, so a kill reaches anything the worker spawned;
   - `--parent-pid <server pid>`, for the orphan check in step 3;
   - and dropping the handle SIGKILLs the group and reaps the child.
3. The server waits for `Ready` (below) with a deadline. A worker that
   reports a partial sandbox is killed unless partial sandboxing is
   allowed.

**In the worker**, in this order, before it reads any plugin bytes:

1. **Dispatched first in `main`**, ahead of the existing subcommand path,
   because that path loads `.env` into the environment. The worker loads no
   config, opens no database and initialises no file logging.
2. Close every fd above stderr (listed from `/proc/self/fd`), in case
   anything leaked through.
3. `prctl(PR_SET_PDEATHSIG, SIGKILL)`, then a check that the parent is
   still the server, so a worker never outlives it. The check compares
   `getppid()` with the `--parent-pid` the server passed, **not** with 1:
   in the Docker image the server itself is PID 1.
4. rlimits: `RLIMIT_NOFILE` to the few fds it holds, `RLIMIT_FSIZE = 0`,
   `RLIMIT_CORE = 0`, and `PR_SET_DUMPABLE = 0`. The last is needed because
   a piped `core_pattern` (systemd-coredump) ignores `RLIMIT_CORE`; it also
   blocks ptrace from other processes of the same user. **No address-space
   or CPU-time limit:** wasmtime reserves gigabytes of address space as
   guard regions, and CPU time accumulates over a long-lived worker's whole
   life. Memory is bounded by the plugin's page limit, time by the
   watchdog.
5. `prctl(PR_SET_NO_NEW_PRIVS)`.
6. Try `unshare(CLONE_NEWUSER | CLONE_NEWNET)`. Failure is recorded and
   tolerated, since the namespace is the extra layer.
6b. Drop all capabilities: AFTER the unshare, because a new user namespace
   grants a full capability set inside it. (Before it, too, this is a no-op
   as uid 1001 in the container, but not when someone runs the server as
   root.)
7. **Landlock:** a ruleset handling every filesystem right, with no rules,
   then `restrict_self`. It must report fully enforced, or the sandbox is
   partial. This also blocks `/proc/<server-pid>/mem`, which matters
   because the worker runs as the same uid as the server.
8. **seccomp** last, because the steps above need syscalls it removes.
   Three stacked filters; the kernel applies the strictest answer:
   - `clone3` and `memfd_create` → `ENOSYS`, so the caller falls back:
     glibc to plain `clone` (whose flags seccomp CAN read), wasmtime to
     eager memory initialisation instead of a memfd-backed image;
   - every syscall that names a path (`open*`, `access`, `faccessat*`) →
     `EACCES`. wasmtime's parallel compiler asks std for the CPU count, and
     std reads cgroup files to answer; it copes with a refusal. Landlock
     refuses every open anyway, and the `access` family is here because
     Landlock does not cover it;
   - the allowlist for what wasmtime, Extism and the RPC loop need: memory
     (`mmap`, `mprotect` including `PROT_EXEC` for the JIT, `munmap`,
     `madvise`, `membarrier`), signals (wasmtime traps out-of-bounds access
     through `SIGSEGV` handlers: `rt_sigaction`, `sigaltstack`,
     `rt_sigreturn`), threads (`clone` only with `CLONE_THREAD`, `futex`,
     `prctl` only for `PR_SET_NAME`), `read` / `write` / `poll` on the held
     fds, clocks, `getrandom`, and exit. Everything else — `socket`,
     `execve`, `fork`, `ptrace`, `kill` — is `KILL_PROCESS`.

   seccompiler calls `prctl(PR_SET_NO_NEW_PRIVS)` before each install, so
   the allowlist goes on last. The list was **established by tracing**
   (`strace -f` over the fixtures under the real filter) and is pinned by
   `tests/plugin_worker.rs`, which runs every fixture in a real worker: a
   wasmtime upgrade that needs a new syscall fails CI rather than
   production. That test also kills workers that try to open a socket,
   start a program or fork (`--self-test`, compiled into test builds only).
   **Not yet traced: the musl build** the Docker image and release binaries
   use. musl may reach for different syscalls than glibc; if it does, the
   worker is killed and plugins fail closed with `seccomp_violation` in the
   audit log, never run unsandboxed. CI should run `tests/plugin_worker.rs`
   on the musl target.
9. Send `Ready { protocol, sandbox: { landlock, seccomp, netns, … } }`.

**Then the conversation** (length-prefixed JSON frames, a protocol version
in `Ready`, every frame size-capped before allocation —
`worker/protocol.rs`):

- `Load { plugin_id, wasm, required_exports, limits }` → the worker
  compiles **in memory**: wasmtime's on-disk cache is disabled, since it
  would be a file access → `Loaded { outcome }`. A worker compiles once per
  start; the stdio socket needs no hash check.

  **Step 0 as built** speaks only the v0 subset: `Load` / `Loaded`,
  `Invoke` / `Invoked { outcome, logs }` (one event handler, no host
  calls), `Shutdown`. `Run` and `HostCall` below arrive with step 2.
- `Run { delivery_id, event, payload, settings, limits }` → the plugin
  executes. Each host call becomes a `HostCall { … }` frame, and the worker
  blocks until the server's `HostResult`. The run ends with
  `RunResult { ok, error, fuel_used, logs }`. One run at a time per worker.
- `Shutdown`, or the socket closing, makes the worker exit. SIGKILL to the
  process group follows after a short grace period.

**Watchdog:** the server, not the worker, enforces the run's wall-clock
limit. When it passes, the server SIGKILLs the process group, records the
run as `run_timeout`, and starts a fresh worker for the next run. In step 0
the server's deadline is the plugin timeout plus 2 s: Extism's own timeout
normally fires first inside the worker and comes back as an ordinary
`Timeout`, and the server's deadline catches a worker wedged too hard for
that.

**Pool (step 0):** up to `OXICLOUD_PLUGIN_WORKERS_PER_PLUGIN` (default 2)
idle workers per plugin stay warm; a burst beyond that starts extra workers
that exit when done, and idle ones stop after
`OXICLOUD_PLUGIN_CACHE_IDLE_TTL_SECS`. The startup log reports the sandbox
once (`plugin worker sandbox complete`, or why it is not).

### Defence in depth inside the worker

- **Keep wasmtime current.** `cargo audit` already runs in CI. Once plugins
  are in the default build, a wasmtime advisory blocks release just like
  any other.
- **Turn off what plugins do not use.** Plugins need core WASM only, so
  threads, shared memory, the component model, GC, exceptions and
  relaxed SIMD should be disabled. Extism does not expose wasmtime's
  `Config`, so this is an **open question**: upstream a config hook to
  Extism, or call wasmtime directly. The ABI is small enough (a handful of
  host functions) that dropping Extism is realistic.
- **Shrink the host-call surface.** Every host function is one more place
  where guest-controlled bytes reach native code. Each one decodes into a
  fixed, size-limited type and does nothing else; all the work happens in
  the server, after the RPC.

### Cost

One IPC round trip per run start and per host call: tens of microseconds on
a Unix socket, against runs measured in milliseconds. Each worker costs one
process with its compiled module in memory. Both are measured with a
`bench_*` example before rollout, at the 10k-user target.

## First-party plugins

Plugins maintained by the Enoiko project, such as deprovisioning. Decided
2026-12-22:

- **Their own repository**, separate from the server: the plugin sources and
  their CI. The server repo keeps only its test fixtures
  (`wasm/enoiko-plugin-hello`), so its runtime tests never depend on another
  repo.
- **Delivered as a separate release download.** Each plugin is published as
  a bundle (`plugin.toml` + `.wasm`, the zip `install_bundle` already
  accepts), built in that repo's CI from source and never committed as a
  binary. Admins install it through the existing upload.
- **Not installed by default.** A new instance has no plugins. Without the
  deprovisioning plugin, a deactivated user's data is simply retained.

What follows from those choices:

- **No special trust.** A first-party plugin runs in the same sandbox, with
  the same declared permissions, consent screen and upgrade hold as anyone
  else's. That keeps plugins deny-by-default, and makes first-party plugins
  a real test of the third-party experience.
- **Signed bundles and reserved ids.** Ids under `org.enoiko.*` are
  reserved. A bundle claiming one installs only if it carries a valid
  signature from the project's release key, whose public half is pinned in
  the server. The consent screen marks such bundles as first-party. Any
  other id needs no signature.
- **Compatibility is declared, not assumed.** Plugin and server now release
  separately, so the manifest declares the ABI it needs (already required)
  and a minimum server version (`[plugin] min_server = "0.12"`, new). The
  server refuses an incompatible bundle at install, with a reason, instead
  of loading it to fail later.
- **Where the SDK lives** is open (below). Wherever it is, first-party
  plugins build against the same SDK release that third parties use.
- **End-to-end tests live with the plugins:** that repo's CI installs each
  bundle into a real server build and runs scenarios against it. This needs
  a server artefact with the plugin runtime compiled in (see open
  questions).

## Later: durable execution in the SDK

Durable execution is deferred. When it comes, **the plugin controls it, not
the host**. The host supplies primitives and the SDK composes them; the host
never re-runs plugin code to rebuild state. Likely primitives:

- **Idempotency keys, call ids and `wake_on`** (above), already part of v1.
  `wake_on` is already a continuation: "carry on when this finishes".
- **A per-plugin key-value store**, whose writes commit together with the
  run's outcome, so a plugin can checkpoint its own progress.
- **Timers**, which fit the call model directly: a `timer.after { duration }`
  action is a call that completes when the time is up. Waiting, `wake_on`
  and cancelling then work exactly as for any other call.

With these, an SDK can offer a step-by-step workflow helper ("run step,
checkpoint, continue on completion"), and the plugin owns every decision
about what is repeated, skipped or resumed.

## Rollout

0. Process isolation: the worker, RPC, Linux sandbox, supervision and the
   fail-closed check, with v0 plugins moved onto it unchanged. **Then**
   enable the `plugins` feature in the default build (Rust ≥ 1.97 in the
   Dockerfile and `rust-version`). **Done**: `worker/` and `tests/plugin_worker.rs`; the Docker
   image builds on `rust:1.100-alpine3.24`. Not yet built: crash back-off
   and auto-disable (they need the durable queue, step 1).
1. Durable queue, outbox enqueue, retries and delivery states, with v0
   handlers moved onto it (behaviour unchanged apart from retries).
   **Done**: `plugin.deliveries`, `delivery_queue.rs` (claim with lease and
   `SKIP LOCKED`, `enqueue_in_tx` for the outbox), `delivery_runner.rs`
   (round-robin across plugins, `max_concurrent_invocations` cap, lease
   recovery), admin `GET …/deliveries` and `POST …/{id}/retry|cancel`.
   v0 producers dispatch after their own commit, so they enqueue in a
   transaction of their own; a crash in that gap loses the event, as before.
   Producers added from here on (the SCIM lifecycle events) use
   `enqueue_in_tx`. A disabled plugin's deliveries wait until it is
   re-enabled; a removed plugin's are cancelled. The admin queue view (UI)
   comes with step 3.
2. Async calls: call rows, `call` / `call_status` / `call_wait` /
   `call_cancel`, idempotency keys, `wake_on` / `wake_cancel`,
   `plugin.call_completed`. Then the SDK's sync-looking wrappers.
   **Done**: ABI v1 (`oxicloud:host:v1`; v0 plugins load unchanged, and
   `plugin.call_completed` needs v1). Each host call is one JSON string in
   and one out; the worker forwards it to the server mid-invocation
   (`HostCall` / `HostResult` frames) and decides nothing. The server side,
   `host_calls.rs`, binds every request to the run's plugin id, so another
   plugin's call id answers `not_found`. `plugin.calls` holds the rows: the
   idempotency key is unique per plugin, the same key with a different
   request is refused, and a key lives as long as its row
   (`OXICLOUD_PLUGIN_CALL_RETENTION_DAYS`, 30). A call's completion and a
   `wake_on` both lock the call row, so the `plugin.call_completed`
   delivery is queued in the completing transaction exactly once.
   `call_wait` is capped by the run's deadline, and the worker deadline
   covers the whole run, host calls included. Recovery fails a call whose
   lease expired as `interrupted` (it may or may not have taken effect) and
   starts a pending call nobody picked up. The SDK is
   `wasm/enoiko-plugin-sdk` (`call_sync`, `all`); the `calls` fixture runs
   the whole script, and the only actions so far are `test.echo`,
   `test.sleep` and `test.fail` (builds with `test_utils`).
   **Moved to step 6: `Subject::Plugin`.** `Subject` variants are
   UUID-keyed and backed by a `CHECK` constraint, while plugin ids are
   reverse-DNS strings, so the principal needs a schema decision of its
   own. Nothing before step 6 authorizes a plugin action against a
   resource, so nothing needs it sooner.
3. Scheduling: per-plugin priority queue, fuel budget, metrics, rollups,
   and the fuel-starvation and stuck-delivery alerts.
   **Done**: a subscription may carry a priority
   (`{ event, priority }`, 0–100, default 50; ABI ≥ 1), which its
   deliveries take. Every run is metered (`run_fuel`, default 1e9) and
   ends as `fuel_exhausted` when it runs out. `scheduler.rs` holds one
   in-memory bucket per plugin: a run reserves `run_fuel` and the unused
   part is refunded, so the bucket gates on the worst case and charges
   the real cost. The bucket is per process, which is fine while one
   process runs the deliveries. The runner records why the head of each
   queue waited (fuel vs a concurrency slot), and `queue_monitor.rs`
   samples the gauges, writes `plugin.queue_rollups` once a minute and
   opens or resolves `plugin.alerts`. A fuel-starved alert carries the
   ideal, suggested and ceiling rates and the covered share. It is
   **capped** when the ideal is above the ceiling and the plugin already
   has the ceiling, and it resolves only after a full clear window. Admins
   get an in-app `plugin_alert` notification on open and on resolve. The
   admin plugin dialog shows the queue, both charts, the alerts and the
   deliveries with retry and cancel. Wording that shows the capped number
   alone is pinned against in `pluginAlerts.test.ts` and
   `useNotifications.test.ts`.

   Enabling fuel exposed a sandbox bug: mimalloc names a new arena with
   `prctl(PR_SET_VMA, …)`, which the allowlist killed. The worker now
   answers it with `EINVAL`, pinned by
   `the_sandbox_refuses_mimalloc_naming_an_arena_without_killing`.

   **Not built yet:**
   - The thresholds (50 % of 15 min, p95 300 s) are constants.
   - (One-click apply landed in step 5.)
   - The email and webhook channels, and the dashboard advisory flag.
   - Rollups and alerts are pruned after 30 days by the monitor's own
     loop, not by a registered job.
4. Permissions: manifest, grants, upgrade hold, consent UI.
   **Done**: `[permissions]` entries are `{ reason, required }`, ABI ≥ 1
   only (v0 still answers `permissions_not_empty`), and a name must be in
   `KNOWN_PERMISSIONS` (`plugin_ports.rs`), which `ActionRegistry`
   checks at registration, so the list cannot drift from the actions.
   Only the `test.*` actions exist so far. `user.profile:read` waits for
   the first lookup that honours it, because a grant that changes nothing
   would mislead the admin.
   - **Grants** live in `plugin.grants`, one row per decision with who made
     it. No row means *undecided*, which counts as denied. `host_calls`
     reads the row on every `call`, after checking the manifest
     declaration, so a revocation refuses the very next call, even one
     reusing an idempotency key. Both refusals are `permission_denied`,
     with audit `plugin.permission_denied` (`not_declared` /
     `denied_by_admin`). An unknown action can never be declared, so it is
     refused the same way.
   - The manager keeps a copy of the grants (`decisions.rs`, loaded before
     the delivery runner starts) to decide **active** = enabled and every
     `required` permission granted. Dispatch and the runner use active, not
     enabled.
   - **Upgrade** = installing an installed id at another version; the same
     version is still `IdExists`. A held version waits in
     `.held/{id}/` and survives a restart. Approving re-reads and
     re-probes what is on disk. An upgrade activated while one is held
     discards the held one, because it was judged against the replaced
     version. Removing a plugin forgets its grants, and a fresh install
     clears any left by a directory deleted by hand.
   - **Instance default:** `OXICLOUD_PLUGIN_UPGRADE_MODE`. The per-plugin
     override is in `plugin.upgrade_modes`.
   - **UI:** the plugin dialog's permissions panel, with grant switches,
     the held upgrade's approve-with-choices and reject, and the mode. It
     opens on its own after an install that needs a decision, which makes
     it the consent screen. The table shows "Needs permissions" for an
     enabled plugin that is not active.

   **Not built yet:**
   - (Capped limits on the consent screen landed in step 5.)
   - A Hurl pin: the plugin admin routes have none yet, and these tests
     live in `manager_test.rs` and `host_calls_test.rs`.
   - Copying a new version over a plugin's directory by hand bypasses the
     hold. It loads at the next start with its new permissions undecided.
5. Limits and settings.
   **Done**: `[limits]` and `[settings]` are ABI ≥ 1 only (a v0 manifest
   with either answers `section_needs_newer_abi`, because an old host would
   ignore them silently).
   - **Limits** (`limits.rs`): `resolve` gives each key's default,
     recommendation, override, ceiling and effective value, and whether it
     is `capped` or `below_recommendation`. Ceilings are
     `OXICLOUD_PLUGIN_LIMIT_MAX_*`, except refill
     (`OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S`, from step 3) and
     `max_concurrent` (the instance's `OXICLOUD_PLUGIN_MAX_CONCURRENT_INVOCATIONS`).
     A probe at install uses the recommendations, so a plugin that needs
     more memory than the default is not refused for want of it.
   - **Where each limit bites.** Memory, run fuel and run timeout go into
     the run's `PluginConfig`, and a warm worker loaded with other limits is
     dropped rather than reused, so a change applies from the next run.
     Refill, capacity and `max_concurrent` are published to the scheduler,
     which reconfigures the existing bucket. A run refunds exactly what it
     reserved, even if the limits changed while it ran. `max_inflight` is
     counted in the INSERT of the call, so it holds across instances. A
     retried call (same key) is not new and is never refused by it.
     `action_timeout_ms` is stored on the call (`plugin.calls.timeout_ms`),
     because a call outlives its run and recovery may execute it elsewhere.
     It replaced the fixed 300 s. The failure code is `action_timeout`.
   - **Settings** (`settings.rs`): the schema is checked at install, and a
     value at every write. User and group ids are checked to exist, and a
     user or group field cannot have a default, because an id means nothing
     on another instance. A stored value that an upgrade's schema refuses
     is kept but not used (`stored_invalid`), and the default applies. The
     run reads its settings through the `settings` host op, fixed when the
     run starts (SDK `settings()` / `settings_as::<T>()`).
   - **UI:** the plugin dialog has a settings form rendered from the schema
     and a limits panel. A capped limit shows the value asked for, the
     ceiling and the setting that raises it. Because the dialog opens after
     an install that needs consent, this also covers capped limits on the
     consent screen. The fuel alert has "Set refill to …", which is
     labelled a partial fix when capped.
   - Audit: `plugin.limits_changed`, `plugin.settings_changed` (keys only,
     never values).

   **Not built yet:**
   - A user or group field takes an id typed into a text box. A picker
     needs a principal search the admin pages do not have yet.
   - The alert thresholds are still constants, not per-plugin.
   - No Hurl pin for the two routes; the cover is `manager_test.rs`,
     `host_calls_test.rs` and `plugin_worker.rs`.
6. Deprovisioning actions. Their events (`user.deactivated`, …) arrive with
   the SCIM work that builds on this (Enoiko/enoiko#99).
   **Done:** `links.disable` / `links.enable`, `grants.list` /
   `grants.set` / `grants.revoke`, `items.move`
   (`application/services/plugin_actions.rs`). A first cut had
   deprovisioning-specific actions (`shares.revoke_outgoing`,
   `drive.remove_member`, `drive.reassign_owner`, a planned
   `drive.transfer_personal`); they were replaced by these before release,
   and live on as SDK compositions with the same names.
   - **Permissions are per kind of data, not per action.** `grants.read:*`
     and `grants.write:*` come as `:files` (files, folders, drives) and
     `:pim` (calendars, address books, playlists), and `items.move`. What a
     call needs is computed from its arguments (`PluginAction::required`):
     a revoke filter over folders and playlists needs both write
     permissions. Garbage arguments need every permission the action can
     use, so a bad call is never cheaper to make than a good one. The
     admin page flags `grants.write:*` and `items.move` as broad
     (`BROAD_PERMISSIONS`): they reach data no single user consented to.
   - **The principal.** A plugin is not a user and is not a `Subject`. The
     plan's `Subject::Plugin` became a capability check instead: the
     engine's grants say who may read a resource, but a plugin's authority
     is the permissions it was granted, which no resource row can express.
     The service re-checks them at EXECUTION (`PluginGrantPort`), because
     the host's check at submission is from before the call ran, and a
     revocation in between must win (`plugin.action_denied`,
     `not_granted_at_execution`). Where a service records a caller it gets
     the plugin's actor id: a v8 UUID from BLAKE3 of `plugin:<id>`, stable,
     never a user's. It goes into `granted_by` and audit `by`, and into the
     author columns (`created_by`, `updated_by`, `content_modified_by`),
     which reference `auth.principals` rather than `auth.users`
     (`migrations/20261224120000_principals.sql`). A principal is a user
     (a row kept by triggers on `auth.users`) or a plugin (registered by
     the manager as it loads, and by the action service before its first
     write; retired, never deleted, on uninstall, so history keeps the
     name). A plugin is never put in `auth.users`: every query that lists,
     counts, searches or authenticates users would then have to remember
     to exclude it. The UI resolves authors through
     `GET /api/principals/{id}`, which applies the user-profile rule to a
     user and shows a plugin to internal callers only. A first cut recorded
     NULL for a plugin, which showed its work as by nobody.
     `plugin.action_executed` (with `plugin_id` and `actor_id`) is the line
     that ties the services' lines back.
   - **One write path.** A plugin's grant write goes through
     `GrantWriteService`, the same core as `POST /api/grants` (drive
     policies, then the drive service's guards for drive grants, then
     live-session eviction on revoke). Its moves and folder creates go
     through the gated cores the user paths now call after their own
     permission check (`move_file_gated`, `move_folder_gated`,
     `create_folder_gated`): cross-drive policy, quota, bus, audit.
   - **Invariants, whatever was granted:** the instance Owner is never a
     target, as a subject or a `granted_by`; what it owns (directly or
     through its drive) is never granted out, listed or moved
     (`owner_protected`). Revoking someone else's access to it is allowed,
     since that only narrows who reads it. A recipient is an active internal
     user or an existing group. The drive service's last-owner and
     personal-drive guards still apply (the admin bypass skips only the
     per-drive `Manage` check, and `forbid_owner_role_change`, which is
     about non-admin callers). A calendar's, address book's or playlist's
     Owner grant is fixed (`pim_owner_fixed`): those carry an `owner_id`
     too, and a grant change alone would leave the two disagreeing. Tokens
     are not grants to `grants.*`; links are `links.*`.
   - **Bulk calls are bounded and keep going.** A revoke filter or a move
     covers at most one page (500 grants, 200 items). A per-item refusal
     (the last owner, a name taken, the quota) is reported and the rest go
     on; an outage fails the call. A revoke filter pages with `after` /
     `next`, so a grant the host kept is not matched again: without the
     cursor, enough kept grants would stall a plugin on the same page.
   - **Re-execution is safe.** `items.move` with `folder_name` reuses the
     folder if it is already there, and skips an item already in place, so
     a call recovered at startup does the rest instead of a second copy.
   - **A pre-existing hole, closed here.** `DELETE /api/grants/{id}` on a
     drive grant deleted the row first and only then asked the drive
     service, whose refusal (no `Manage`, the last owner, a personal drive)
     came too late. A drive Viewer can list member grant ids, so a Viewer
     could remove an Owner. The shared revoke asks first; pinned in
     `tests/api/drives_membership.hurl` (Step 25b). This also exists on
     `main`.
   - **Another closed here:** `PUT /api/grants/role` wrote without the
     drive policies (`forbid_sharing`, `forbid_public_links`,
     `forbid_external_sharing`), so in a drive that forbids sharing a
     "role change" to someone with no grant minted the grant `POST` refuses.
     It now goes through `GrantWriteService::set_role` like every other
     writer; pinned in `tests/api/drive_policies.hurl` (Step 10b). A role
     change on a grant made before the policy was switched on is refused
     too: changing a role is granting it, and revoking still works.
   - **A disabled link is reversible.** Its token grants MOVE to
     `storage.disabled_link_grants` (same id, role and expiry), and the
     link is stamped `disabled_at`, in one transaction. The access check is
     untouched (the hottest query in the system, so no filter there); the
     token landing and visit counter skip disabled links. The reverse
     cascade that deletes a link when its last token grant goes
     (20260801000001) now skips disabled links. Without that guard,
     disabling deleted the link, and the FK took the stash with it. The
     round-trip test caught it.
   - **Startup.** Actions run on services DI builds after the plugin host,
     so they are installed through `PluginActionsSlot`. Until then nothing
     executes and the runner does not start. Otherwise a call recovered at
     startup would fail permanently as `unknown_action`.

   **Not built yet:**
   - `user.delete`: irreversible, so it comes in a separate change with its
     own review.
   - Handing over calendars, address books and playlists (their
     `owner_id`), and a way to list drives and folders: a plugin learns a
     personal drive's id from `grants.list` (`types = ["drive"]`), and moves
     its contents without listing them.
   - `user.profile:read` and the `deprovision` test fixture.
   - A disabled link is absent from its owner's "shared by me" list, which
     reads the grants. That is fine for a departed user, but an admin view
     of disabled links does not exist yet. The runtime tests
   use a `deprovision` feature of `wasm/enoiko-plugin-hello` (the seventh
   fixture, on the pinned toolchain). The real deprovisioning plugin is a
   first-party plugin in its own repository (§ First-party plugins).

## Tests

- Isolation: a test plugin that tries, through a deliberately unsafe test
  host function compiled only into tests, to open a file, open a socket
  and `execve` is refused by seccomp in every case. The worker's
  environment is empty. A worker killed mid-run fails the run, which is
  retried. A forged RPC naming another plugin id is refused. On a host
  without Landlock, plugins refuse to load unless partial sandboxing is
  allowed.

- Runtime: `call` returns at once and the action runs in the background.
  Two calls waited on together finish in parallel. `call_wait` with a
  timeout returns pending states when nothing has finished. `wake_on` then
  returning gets a `plugin.call_completed` run with the result and tag;
  `wake_on` on an already-finished call queues the wake-up at once;
  `wake_cancel` prevents it. A call survives its run trapping.
- Scheduling: with two queued runs, the higher priority starts first, and
  equal priorities start oldest first. A run does not start while the bucket
  holds less than `run_fuel`, and starts once it refills. Unused fuel is
  refunded. A queued run's priority does not change however long it waits.
- Alerts: a plugin whose bucket is drained by steady load opens exactly one
  fuel-starved alert, carrying the ideal refill rate, and resolves after a
  clear window. When the ideal exceeds the ceiling, the alert shows the
  ideal and the ceiling with the share of load covered. Applying the capped
  value moves the alert to `capped`, not resolved, and the limits page
  warns while the override sits at the ceiling below the ideal. A plugin blocked by
  `max_concurrent` raises no fuel alert. Applying the suggestion requires an
  admin and changes only that plugin's override. Hurl: the metrics/rollup
  endpoint is admin-only.
  A plugin cannot see another plugin's call ids.
- Retries: a trap mid-run is retried. On retry, an already-used key returns
  the existing call id without acting again, and the same key with
  different arguments returns `IdempotencyConflict`. A denied permission is
  refused at submission (`PermissionDenied`). A run that exceeds a limit
  ends stuck with the matching reason, and `max_inflight` refuses with
  `TooManyInflight`.
- Integration: deactivate a user, and the plugin disables links and
  transfers the drive; the recipient can read every file and blob refcounts
  are unchanged. A crash between the two calls, followed by a retry, still
  disables the links once. Assertions are scoped to the test's own ids
  (AGENTS.md § shared DB).
- Hurl: permission grant and deny endpoints, including that a non-admin
  cannot change them.
- Upgrades: with `hold`, an upgrade adding a permission leaves the old
  version handling events until it is approved; approve activates it, and
  reject keeps the old version. An upgrade adding no permission activates
  immediately. With `apply_denied`, the new version runs and its call to the
  new permission returns `PermissionDenied`.

## Open questions

- **Extism or wasmtime directly?** Hardening the engine (§ Defence in depth)
  needs wasmtime's `Config`, which Extism does not expose.
- **Where does the plugin SDK live?** In the server repo, versioned with the
  ABI it implements, or in the plugins repo, next to its main consumer.
  Either way, an ABI change then spans two repositories and needs
  coordinated releases. *For now* it is `wasm/enoiko-plugin-sdk` in the
  server repo, so the ABI and its SDK change in one commit while v1 is
  still moving; it moves (or is published) when the plugins repo exists.
- **Extism, for now.** It meters fuel, which step 3 needs, and the ABI is
  plain JSON strings, so leaving it later does not change what a plugin
  sees.

- **The deprovisioning grace period needs a delay.** Suggestion: bring the
  `timer.after` action forward into v1. It is just a call that completes
  late, so with `wake_on` the plugin gets a `plugin.call_completed` after
  `grace_days` and transfers the files then, with no new host mechanism.
  The alternative is a core timer that emits a `user.deprovision_due` event
  after a configured delay.
- Alert window and thresholds: are 15 minutes, 50 % and 300 s the right
  defaults at 10k users? Revisit with load-test numbers.
