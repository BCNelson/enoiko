# Plan — Durable locks: surviving a restart without losing an edit

**Status:** design captured 2026-10-17, **not started**. Found while reasoning
about whether a WOPI `Version` format change needed an interlock
([`normalize-file-dates.md`](normalize-file-dates.md) §2). It did not — because
a deploy clears the lock table anyway. That answer is correct and the reason it
is correct is a defect.

Neither lock store is persisted, and there is no lock table in the schema:

| store | backing | expiry |
|---|---|---|
| `WopiLockService` | `Arc<RwLock<HashMap<String, LockEntry>>>` | `expires_at: Instant` — **monotonic** |
| `WebDavLockStore` | `moka::sync::Cache<String, LockEntry>` ×2 (`by_path`, `by_token`) | moka `Expiry` policy from `info.timeout` |

```
$ grep -rn -i "CREATE TABLE.*lock" migrations/*.sql
(no matches)
```

So **every deploy, restart or crash silently drops every held lock** — WOPI and
WebDAV alike. Default WOPI TTL is 1800 s (`OXICLOUD_WOPI_LOCK_TTL_SECS`), so a
restart can discard a lock with up to half an hour of validity remaining.

This sits against the project's first design axis — *no data loss, no data
corruption, ever* — and it is reachable by routine operations: deploy during
working hours while two people have the same document open.

| phase | state |
|---|---|
| §1 persist WOPI locks | **NOT STARTED** — schema settled |
| §2 persist WebDAV locks | **DESIGNED**, after `AtalayaLabs/oxicloud#1016` |
| §3 reclaim-on-boot and observability | **NOT STARTED** |

A lock is one row whichever protocol took it, so the two sections share a table
and a key and are best built together — §2 is what settled both.

---

## The two failure modes

### Silent lock loss — annoying

An editing session keeps working locally, unaware. Its next `PutFile` or
`RefreshLock` presents `X-WOPI-Lock: <id>` the server has no record of, and the
handler answers `409 CONFLICT` with the `X-WOPI-Lock` header
(`wopi_handler.rs:481`, `:491`, `:500`). The user sees "could not save" and
whatever recovery flow the editor offers.

This path is already covered by a unit test, which is a good sign the behaviour
is understood: `test_refresh_lock_on_unlocked_file_returns_conflict`
(`wopi_lock_service.rs:205`). What is missing is that the *cause* — a restart —
is invisible to everyone involved.

### Lost update — the serious one

1. Session **A** opens `report.docx` and holds a lock.
2. Deploy. The lock table is empty.
3. Session **B** opens the same file, finds it unlocked, and takes a **fresh**
   lock.
4. Both sessions now believe they hold the lock. Whoever saves second
   **silently overwrites** the other's work.

Nothing in the current design prevents step 3, because step 2 erased the only
record that A exists. WebDAV `LOCK` has the identical shape.

Content-addressing does not save us here: both saves are legitimate writes of
different content, each with a valid-looking lock. The ref-count and blob layers
behave correctly; the *edit* is what is lost.

---

## §1 — Persist WOPI locks **NOT STARTED**

### `Instant` is the blocker, not the storage

The obvious move — serialise `LockEntry` into a table — does not work as
written, because

```rust
// wopi_lock_service.rs:15
expires_at: Instant,
```

is a **monotonic** clock reading. It is meaningful only within one process run;
it has no epoch, cannot be compared across restarts, and has no sensible
serialisation. So durability requires converting expiry to wall-clock
`DateTime<Utc>` first.

That conversion is itself a behaviour change worth noting: monotonic clocks are
immune to NTP steps and wall-clock adjustments, whereas `DateTime<Utc>` is not.
A backwards clock step could extend a lock's apparent life, and a forward step
could expire one early. For a 1800 s TTL guarding an interactive editing session
that is an acceptable trade — the alternative is losing every lock on every
deploy — but it should be a stated trade rather than an accident.

### Schema — keyed by folder id, shared by both protocols

One table for both kinds. The key is **not** a resource id and **not** a path;
it is the folder id, with the file name alongside it, because that is the only
spelling stable across a rename. §2 derives this at length; it is stated here
because WOPI shares the table and must be built against the same key.

```sql
CREATE TABLE storage.resource_locks (
    drive_id     UUID        NOT NULL,
    folder_id    UUID        NOT NULL REFERENCES storage.folders(id) ON DELETE CASCADE,
    name         TEXT,                   -- the file; NULL for a collection lock
    kind         TEXT        NOT NULL,   -- 'wopi' | 'webdav' — DESCRIPTIVE, not identity
    lock_id      TEXT        NOT NULL,   -- WOPI lock string / WebDAV token
    depth        TEXT        NOT NULL,   -- '0' | 'infinity'  (always '0' for WOPI)
    holder_id    UUID        NOT NULL,   -- the USER who holds it — never a drive
    expires_at   TIMESTAMPTZ NOT NULL,
    acquired_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (drive_id, folder_id, name)
);

CREATE INDEX idx_resource_locks_expiry ON storage.resource_locks (expires_at);
CREATE INDEX idx_resource_locks_token  ON storage.resource_locks (lock_id);
```

The primary key enforces one-lock-per-resource **in the database** rather than
in a `HashMap` guarded by an `RwLock`, which also removes the read-modify-write
race the current `lock()` has between its conflict check and its insert.
`lock_id` is indexed because both protocols look a lock up by token (`by_token`
today).

A WOPI lock is always `depth = '0'` on a file, so `name` is never NULL for one
and no ancestry query applies — that machinery is WebDAV's. What WOPI takes from
§2 is the key itself: a lock recorded against a path stops matching after a
rename while still appearing held.

### `kind` is not part of the identity — a lock excludes both protocols

**`kind` deliberately stays OUT of the primary key.** A file has one lock, not
one per protocol. Putting `kind` in the key would permit a WOPI lock and a
WebDAV lock on the same file simultaneously, which is the lost-update sequence
above with the two sessions arriving through different doors: someone editing in
the browser holds a WOPI lock while a desktop client PUTs over WebDAV, each
protocol checking only its own rows and each concluding the file is free. One
table does not help if each protocol reads a disjoint slice of it.

So the conflict check **never filters on `kind`**. Every acquire asks "is this
resource locked", not "is it locked by my protocol":

| acquiring | finds a conflicting lock of either kind | answers |
|---|---|---|
| WOPI `Lock` / `PutFile` | yes | `409 CONFLICT` with the `X-WOPI-Lock` header |
| WebDAV `LOCK` or a write verb | yes | `423 LOCKED` |

`kind` remains on the row for two jobs it is still needed for: deciding which
protocol's **semantics** apply (timeout handling, refresh rules), and matching a
release — an UNLOCK presents a token in its own protocol's format, so release
matches `(lock_id, kind)` even though acquisition ignores `kind`. A WebDAV
UNLOCK must not release a WOPI lock, even if a client contrives a matching
token string.

The depth-infinity ancestor query in §2 then covers the cross-protocol case for
free, because it is keyed on the folder hierarchy rather than on the protocol: a
WebDAV `Depth: infinity` lock on a collection blocks a WOPI lock on any file
inside it, and a WOPI lock on a file blocks a WebDAV collection lock above it —
the descendant direction. Making `kind` descriptive is what lets one query
answer both.

This is a behaviour change from today in the direction of correctness: the two
stores currently cannot see each other at all, so cross-protocol double-locking
is not a regression introduced by persisting them, it is an existing hole that
persisting them makes fixable.

Keep the in-memory map as a read cache if the hot path needs it, but the table
is the authority.

### Expiry — a property of the data, not of a job

Both protocols share this, so it is stated once.

**Every read filters `AND expires_at > NOW()`.** A lock stops being enforced the
moment it expires whether or not anything deleted it, so a forgotten lock
self-clears with no janitor involved. That is the difference between a dead lock
and a row awaiting collection, and it matters because a sweep that stops running
must not resurrect expired locks — the same reasoning the consistency jobs use.

| mechanism | purpose | load-bearing |
|---|---|---|
| `expires_at` filtered on read | the lock stops being enforced | **yes** |
| the 24 h cap (`MAX_LOCK_TIMEOUT_SECS`, default 30 min) | bounds `Timeout: Infinite` | **yes** |
| a janitor deleting expired rows | stops the table growing | **no** |
| force-unlock | human escape hatch before expiry | no |

**Expiry is absolute, not sliding.** RFC 4918 refreshes a lock by an explicit
`LOCK` with `If:`; extending it on activity would let a busy client hold a lock
indefinitely without ever refreshing.

#### The janitor

The existing `start_cleanup_task`/`cleanup_expired` pair becomes housekeeping.
Shape it after `grant_cleanup_service` — a config struct with `interval_hours`,
surfaced in `FeaturesConfig` and registered in `OXICLOUD_SCHEDULED_JOBS`. One
schedule per job name: duplicates silently overwrite, which is how a job stops
running without anyone noticing.

Its cadence can be generous, and that is a property of the design rather than a
convenience. Because the janitor is **not** load-bearing, a missed run costs rows
and never correctness — which sidesteps the starvation problem recorded for
long-interval jobs on hosts that restart or sleep, where the scheduler's timer
resets at boot. For `expires_at` that would not be acceptable, which is exactly
why expiry is enforced in the query and not here.

It must not become load-bearing: a correctness mechanism that depends on a
background job having run is not a correctness mechanism. The app-password
janitor is the precedent — expiry there is enforced by `AND expires_at > NOW()`
in the auth queries, and cleanup only stops rows accumulating.

#### The hazard durability introduces

A read-through cache can hold an entry past its `expires_at`, so the lock
appears held after it should have lapsed. The cached entry must therefore carry
`expires_at` and be checked on read rather than relying on the cache's own TTL.
Pin it: *a lock past its expiry is not enforced, even on a warm cache.*

---

## §2 — Persist WebDAV locks **DESIGNED**

Same table, same wall-clock conversion. `WebDavLockStore` keeps two moka caches
(`by_path`, `by_token`) with expiry derived from `info.timeout`; both become
queries against `storage.resource_locks`. The two questions this section used to
pose are answered below, and answering them is what set the schema in §1.

Written after `AtalayaLabs/oxicloud#1016` (drive-scoped keys, depth-infinity
enforcement), which this builds on rather than replaces.

### What #1016 already settled

Two bugs, both real here before it:

- **Isolation rested on a renameable label.** Locks were keyed by path alone,
  and the only thing separating drives was `db_path` carrying the drive root
  folder's NAME — `f.name` from `storage.folders`, user-controlled, with no
  uniqueness constraint. The service's own comment states every personal drive
  shares the same relative prefix, so the collision was universal rather than
  conditional; and because `by_token` maps token → path, a cross-drive UNLOCK
  was reachable.
- **`depth` was recorded and never compared.** Locking a folder did not protect
  its children — most of why clients lock folders.

Its `tests/api/webdav_lock_isolation.hurl` asserts behaviour at the wire, so it
validates either implementation unchanged. That is what makes it the
differential baseline rather than work to be redone.

### Why durable, and why not for speed

"Move it to the database" reads as an optimisation and is not one:

| | moka + #1016 | PostgreSQL |
|---|---|---|
| ancestor check | N cache hits, N = path depth (2–5) | one indexed query — but **I/O** |
| survives restart | **no** | yes |
| works across instances | **no** | yes |
| ancestry correctness | string split on `/` | the folder hierarchy itself |

For N that small, N in-process cache hits beat one round-trip by orders of
magnitude. **The prize is durability and exactness, not latency** — so the
in-memory cache stays as a read-through in front of the table, and the hot write
path keeps its sub-microsecond check.

### Why the key is a folder id

Ancestry is answered by joining `storage.folders` for the locked folder's
*current* `lpath`. Verified from `storage.compute_folder_path()` in the initial
schema: `my_label := replace(NEW.id::text, '-', '_')` and
`NEW.lpath := parent_lpath || my_label`. So a **rename** changes `path` and
leaves `lpath` untouched — nothing in it derives from the name — while a **move**
changes `lpath` correctly and the cascade trigger rewrites descendants.

A lock stored against the text `path` therefore stops covering its subtree after
a rename **while still appearing held** — the silent-wrong-answer class. A lock
stored against a *captured* `lpath` goes stale when an ancestor moves. Only the
folder id never changes, so that is what the row stores, and the `lpath` is read
at check time.

That answers this section's first question — **resource id, not path** — and
widens §1's key, because files are not rows in `storage.folders`: a file lock is
`(drive_id, folder id, name)` and a collection lock is `(drive_id, folder id,
NULL)`. Build the table that way from the start rather than migrating it.

### Recursion runs both ways

#1016 answers one direction: **is an ancestor locked?** —
`find_ancestor_infinity_lock`, walking up from the target. `descendant` appears
in that service only in comments explaining that ancestors cover descendants;
nothing checks the other way.

The other way matters. RFC 4918 §6.1 makes a `Depth: infinity` lock exclusive
over the whole subtree, so taking one on `/Docs` must fail if someone else
already holds a lock on `/Docs/report.odt`. Today it succeeds, leaving two
conflicting locks on one resource — the ancestor check then reports the
collection lock while the file's own lock is still live and owned by someone
else.

ltree answers both with the same GiST index and no walking:

| question | asked when | operator |
|---|---|---|
| is any ANCESTOR locked with depth infinity? | every write verb | `lock_folder.lpath @> target.lpath` |
| is any DESCENDANT locked by anyone else? | `LOCK` with `Depth: infinity` | `lock_folder.lpath <@ target.lpath` |

`lpath <@` is already used in 17 files here, so the operator, the index and the
query shape are all established.

**This is the clearest argument for the move that is not durability.** The
descendant direction is impractical over a path-keyed cache — scan every entry
and prefix-test each one — while over `lpath` it is the mirror of a query the
ancestor check already performs. A gap that is awkward to close in one design
and trivial in the other is a reason to prefer the second.

The descendant check belongs on `LOCK` only. On write verbs it would make every
PUT scan for descendant locks, which is both wrong — a write to a file is
unaffected by a lock *below* it, and there is nothing below a file — and
expensive.

### Ownership: holder and breaker are different

A lock is **held by a user**, never by a drive. If the drive held it, every drive
member would hold it and it would exclude nobody — excluding other writers on the
same drive is the entire purpose. But the authority to **break** it follows the
drive's permission model:

| | what it is | source |
|---|---|---|
| holder | who the lock excludes others on behalf of | `holder_id` — a user |
| breaker | who may remove it without the token | the drive's roles |

`LockInfo.owner` is the WebDAV `<owner>` XML element: **client-supplied free
text**, a display name or URL. It must never be used for authorisation, despite
the name inviting exactly that.

Two points remain open, both policy rather than mechanism:

1. Which drive role may break — the holder plus Owner/Admin, with
   writer-may-break configurable, keeps the lock meaningful between peers while
   giving a shared drive an escape hatch when a holder is unreachable.
2. A forced unlock **must** emit an audit line —
   `event = "webdav_lock.force_released"`, `reason`, holder id, breaker id.
   `AGENTS.md` requires one for any permission override, and removing someone's
   exclusive claim is one.

---

## §3 — Reclaim on boot and observability **NOT STARTED**

Persisting locks means a restart now *inherits* them, which introduces the
opposite problem: a lock held by a session that will never come back (the user
closed the laptop) blocks the file until its TTL expires. With a 1800 s default
that is a visible annoyance where today it is invisible.

So boot should log what it inherited, and the admin surface should be able to
list and force-release a lock. An operator being able to see "this file is
locked, by this protocol, since this time, expiring then" is the missing half of
making locks durable.

Audit lines on forced release, per the convention in `AGENTS.md`:
`event = "lock.force_released"`, with a stable `reason`.

---

## Interaction with the dates plan

`normalize-file-dates.md` proposes moving WOPI `Version` from a timestamp to
`blob_hash`, and argues no interlock is needed because a restart disrupts
cross-restart sessions regardless. **That argument depends on this defect.**

So the ordering matters:

- do the `Version` change **while locks are ephemeral** — it is free, as argued
  there; or
- do it **after** this plan lands, and accept that it then needs the interlock
  that was dismissed.

Cheapest path is to do the `Version` change first. Worth noting explicitly in
both documents so neither is read in isolation.

---

## Rejected alternatives

- **Longer TTLs.** Does not help: the lock is gone, not expired.
- **Refuse to restart while locks are held.** Makes deploys hostage to an idle
  editor, and the lock table is unreadable from the new process anyway.
- **Rely on the editor to re-lock.** WOPI has no re-lock-after-host-restart
  handshake; the editor believes it already holds the lock. And it would not fix
  step 3 of the lost-update sequence, where a *second* session legitimately
  acquires the lock the first one lost.
- **Keep locks in memory but replicate between instances.** Solves multi-instance
  but not restart, which is the common case. A table solves both.
- **Keying by text path.** Breaks on rename, silently — §2.
- **Dropping the in-memory cache.** Trades a sub-microsecond check for a
  round-trip on every write verb, to buy nothing the table does not already buy.
- **A janitor as the expiry mechanism.** Expiry has to hold when no job has run.
- **`kind` in the primary key.** Reads as "one lock per resource per protocol",
  which is precisely the cross-protocol hole.
- **Updating a parent row from the writing transaction.** Unrelated to locks, but
  the reason this plan took this shape: that approach deadlocks two concurrent
  writers, recorded in `Enoiko/enoiko#129`.

---

## Acceptance

- `tests/api/webdav_lock_isolation.hurl` passes unchanged — it is the
  implementation-agnostic baseline from #1016.
- `tests/caldav/run-pycaldav.sh`'s two concurrent-writer tests pass. They are the
  only tests here that run two writers against one collection, and they caught
  the ctag deadlock that five other gates missed.
- A lock survives a server restart.
- A lock past `expires_at` is not enforced, with a warm cache.
- A lock still covers its subtree after the locked folder is renamed.
- A `Depth: infinity` LOCK on a collection is **refused** while another principal
  holds a lock on any descendant — the direction #1016 does not check.
- **A WOPI lock blocks a WebDAV write, and a WebDAV lock blocks a WOPI lock** —
  both directions, including a WebDAV collection lock blocking a WOPI lock on a
  file inside it.

---

## Open questions

1. **Is multi-instance a goal?** In-memory locks are also broken across replicas
   today. A table fixes that for free, which may matter more than restart
   durability if horizontal scaling is on the roadmap.
2. **Which drive role may break a lock?** (§2) Policy, not mechanism.
3. **Does anything else hold ephemeral state that should survive a restart?**
   Worth one sweep for `HashMap`-behind-`RwLock` and moka caches that are
   authoritative rather than caches — the same question this plan answers for
   locks. `auth-state-storage.md` is where that answer belongs.
