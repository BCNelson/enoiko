# Durable WebDAV locks

WebDAV locks live in an in-process `moka` cache. They are correct while the
process lives and vanish when it does not, and they do not exist for a second
instance at all — the same single-instance constraint recorded in
[`auth-state-storage.md`](../architecture/auth-state-storage.md) for the
NextCloud login flows, the OPAQUE exchange and WS tickets.

This plan moves them into PostgreSQL. It is written after
`AtalayaLabs/oxicloud#1016` (drive-scoped keys and depth-infinity enforcement),
which this builds on rather than replaces.

## What AtalayaLabs/oxicloud#1016 already settled

Two bugs, both real here before it:

* **Isolation rested on a renameable label.** Locks were keyed by path alone,
  and the only thing separating drives was `db_path` carrying the drive's root
  folder NAME — `f.name` from `storage.folders`, user-controlled, with no
  uniqueness constraint. The service's own comment states every personal drive
  shares the same relative prefix, so the collision was universal rather than
  conditional. `by_token` maps token → path, so a cross-drive UNLOCK was
  reachable.
* **`depth` was recorded and never compared.** Locking a folder did not protect
  its children — most of why clients lock folders.

It fixed both, and in doing so defined the semantics this plan implements
differently: `LockKey`, `LockEntry::covers`, `find_ancestor_infinity_lock`,
`get_effective_lock`. Its `tests/api/webdav_lock_isolation.hurl` asserts
behaviour at the wire, so it validates either implementation unchanged — which
is what makes it the differential baseline rather than work to be redone.

## Why durable, and why not for speed

Stating this plainly because "move it to the database" reads as an optimisation
and is not one.

| | moka + #1016 | PostgreSQL |
|---|---|---|
| ancestor check | N cache hits, N = path depth (2–5) | one indexed query — but **I/O** |
| survives restart | **no** | yes |
| works across instances | **no** | yes |
| ancestry correctness | string split on `/` | the folder hierarchy itself |

For N that small, N in-process cache hits beat one round-trip by orders of
magnitude. **The prize is durability and exactness, not latency** — so the
in-memory cache stays, as a read-through in front of the table, and the hot
write path keeps its sub-microsecond check.

## Key by folder id, not by path

A lock row references the **folder id**, and ancestry is answered by joining
`storage.folders` for that folder's *current* `lpath`.

Verified from `storage.compute_folder_path()` in the initial schema:
`my_label := replace(NEW.id::text, '-', '_')` and
`NEW.lpath := parent_lpath || my_label`. So:

* **rename** (`name` changes) → `path` changes, **`lpath` does not** — nothing
  in it derives from the name;
* **move** (`parent_id` changes) → `lpath` changes, correctly, and the cascade
  trigger rewrites descendants.

A lock stored against the text `path` therefore stops covering its subtree
after a rename **while still appearing held** — the silent-wrong-answer class.
A lock stored against a *captured* `lpath` goes stale when an ancestor moves.
Only the folder id never changes, so that is what the row stores; the `lpath`
is read at check time.

Files are not rows in `storage.folders`, so a file lock is
`(drive_id, parent folder id, name)` and a collection lock is
`(drive_id, folder id, NULL)`.

## Recursion runs both ways

#1016 answers one direction: **is an ancestor locked?** —
`find_ancestor_infinity_lock`, walking up from the target. `descendant` appears
in that service only in comments explaining that ancestors cover descendants;
nothing checks the other way.

The other way matters. RFC 4918 §6.1 makes a `Depth: infinity` lock exclusive
over the whole subtree, so taking one on `/Docs` must fail if someone else
already holds a lock on `/Docs/report.odt`. Today it succeeds, leaving two
conflicting locks on the same resource — the ancestor check then reports the
collection lock while the file's own lock is still live and owned by someone
else.

ltree answers both with the same GiST index and no walking:

| question | asked when | operator |
|---|---|---|
| is any ANCESTOR locked with depth infinity? | every write verb | `lock_folder.lpath @> target.lpath` |
| is any DESCENDANT locked by anyone else? | `LOCK` with `Depth: infinity` | `lock_folder.lpath <@ target.lpath` |

`lpath <@` is already used in 17 files here, so the operator, the index and the
query shape are all established.

This is the clearest argument for the move that is not durability: the
descendant direction is impractical over a path-keyed cache — it means scanning
every entry and prefix-testing each one — while over `lpath` it is the mirror
of a query the ancestor check already performs. A gap that is awkward to close
in one design and trivial in the other is a reason to prefer the second.

Scope note: the descendant check belongs on `LOCK` only. Putting it on write
verbs would make every PUT scan for descendant locks, which is both wrong (a
write to a file is unaffected by a lock *below* it — there is nothing below a
file) and expensive.

## Expiry: a property of the data, not of a job

```sql
expires_at TIMESTAMPTZ NOT NULL
```

**Every read filters `AND expires_at > NOW()`.** A lock stops working the
moment it expires whether or not anything deleted it, so a forgotten lock
self-clears with no janitor involved. That is the difference between a dead
lock and a row awaiting collection.

| mechanism | purpose | load-bearing |
|---|---|---|
| `expires_at` filtered on read | the lock stops being enforced | **yes** |
| the existing 24 h cap (`MAX_LOCK_TIMEOUT_SECS`, default 30 min) | bounds `Timeout: Infinite` | yes |
| janitor deleting expired rows | stops the table growing | **no** |
| force-unlock | human escape hatch before expiry | no |

### The janitor

Follows `grant_cleanup_service`'s shape — a `GrantCleanupConfig`-style struct
with `interval_hours`, surfaced in `FeaturesConfig` and registered in
`OXICLOUD_SCHEDULED_JOBS`. One schedule per job name: duplicates silently
overwrite, so registering it twice under different names is how a job stops
running without anyone noticing.

Its cadence can be generous — hourly or daily — and that is a property of the
design rather than a convenience. Because the janitor is **not** load-bearing, a
missed run costs rows and never correctness, which sidesteps the starvation
problem recorded for long-interval jobs on hosts that restart or sleep: the
scheduler's timer resets at boot, so a job with a long interval can starve
indefinitely. For a cleanup whose absence only grows a table, that is
acceptable. For `expires_at`, it would not be — which is exactly why expiry is
enforced in the query and not here.

It must not become load-bearing: a correctness mechanism that depends on a
background job having run is not a correctness mechanism. The app-password
janitor is the cautionary precedent — expiry there is enforced by
`AND expires_at > NOW()` in the auth queries, and the cleanup exists only to
stop revoked and expired rows accumulating.

**Expiry is absolute, not sliding.** RFC 4918 refreshes a lock by an explicit
`LOCK` with `If:`; extending it on activity would let a busy client hold a lock
indefinitely without ever refreshing.

### The hazard durability introduces

A read-through cache can hold an entry past its `expires_at`, so the lock
appears held after it should have lapsed — the mirror image of a stale ctag.
The cached entry must therefore carry `expires_at` and be checked on read
rather than relying on the cache's own TTL. Pin it:
*a lock past its expiry is not enforced, even on a warm cache.*

## Ownership: holder and breaker are different

A lock is **held by a user**, never by a drive. If the drive held it, every
drive member would hold it and it would exclude nobody — excluding other
writers on the same drive is the entire purpose.

But the authority to **break** it follows the drive's permission model:

| | what it is | source |
|---|---|---|
| holder | who the lock excludes others on behalf of | `caller_user_id` — a user |
| breaker | who may remove it without the token | the drive's roles |

`LockInfo.owner` is the WebDAV `<owner>` XML element: **client-supplied free
text**, a display name or URL. It must never be used for authorisation,
despite the name inviting exactly that.

Open, and a policy decision rather than a mechanism:

1. Which drive role may break — the holder plus Owner/Admin, with
   writer-may-break as configurable, keeps the lock meaningful between peers
   while giving a shared drive an escape hatch when a holder is unreachable.
2. A forced unlock **must** emit an audit line —
   `event = "webdav_lock.force_released"`, `reason`, holder id, breaker id.
   `AGENTS.md` requires one for any permission override, and removing
   someone's exclusive claim is one.

## Rejected

* **Keying by text path** — breaks on rename, silently.
* **Dropping the in-memory cache** — trades a sub-microsecond check for a
  round-trip on every write verb, to buy nothing the table does not already
  buy.
* **A janitor as the expiry mechanism** — see above; expiry has to hold when
  no job has run.
* **Updating a parent row from the writing transaction** — unrelated to locks,
  but the reason this plan exists in this shape: that approach deadlocks two
  concurrent writers, which is recorded in Enoiko/enoiko#129.

## Acceptance

* `tests/api/webdav_lock_isolation.hurl` passes unchanged — it is the
  implementation-agnostic baseline.
* `tests/caldav/run-pycaldav.sh`'s two concurrent-writer tests pass. They are
  the only tests in the repo that run two writers against one collection, and
  they are what caught the ctag deadlock that five other gates missed.
* A lock survives a server restart.
* A lock past `expires_at` is not enforced, with a warm cache.
* A lock still covers its subtree after the locked folder is renamed.
* A `Depth: infinity` LOCK on a collection is **refused** while another
  principal holds a lock on any descendant — the direction #1016 does not
  check.
