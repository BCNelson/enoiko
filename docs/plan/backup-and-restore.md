# Plan — Backup and restore: one bundle format, two profiles

**Status:** design captured 2026-10-15, **§0 through §7 shipped** as of
2026-12-18 (`feat/backup-and-restore`). What remains is listed in the table
below and in each phase: selective recovery (§3 mode B) is an open case, §7's
sample reads and deep mode are not built, and `pg_restore --list` for
dump-parse validation is unwired.

Triggered by the state of the tooling this replaced: `scripts/backup.sh` (deleted) was five
lines of hardcoded sandbox `pg_dump` with no error handling, and
[`scripts/restore.sh`](../../scripts/restore.sh) — which is careful and
well-reasoned — covers the database only, and says so:

> this restores the DB ONLY. Blob storage on disk (`${OXICLOUD_STORAGE_PATH}`)
> is NOT touched — snapshot + restore that separately with rsync if you need
> lockstep DB/disk state.

So today there is no way to back up the blob store, and no documented way to
obtain a consistent database/blob pair. For a product whose stated first design
axis is **no data loss, no data corruption, ever**, and whose ref-counting and
content-addressing are load-bearing rather than decorative, that is the gap.

Two use cases drove this design and both are first-class:

1. **Operator disaster recovery** — take a backup, keep several, restore one.
2. **CI regression fixtures** — upload a small set of documents, back it up,
   commit the bundle, and use it to prove that an Enoiko upgrade does not
   alter or break previously stored data. *Are old documents still readable?*

The second is the more valuable of the two, for a reason that is easy to miss:
it keeps the first honest. Most deployments discover their restore path is
broken during an incident. Here, every PR restores a real backup and reads it
back through the product.

Progress, kept current as work lands:

| phase | state |
|---|---|
| §0 delete `backup.sh` | **SHIPPED** — `enoiko backup create` + `BackupService`; the script is gone, its defects were the acceptance criteria |
| §0b `storage.blobs.stored_bytes` | **SHIPPED** — `20261215120000_blobs_stored_bytes.sql`; new writes populate it from `put_blob*`'s return, pre-existing rows stay NULL |
| §1 bundle format + manifest | **SHIPPED** — `manifest.json` + `dump.sql` + `blobs/<aa>/<hash>.blob`, the backend's own layout; `blob_hash_sum` proves the object SET, not just its size |
| §2 backup as a registry job | **SHIPPED** — plain `JobHandler` (no pause state by construction), registered only when a destination is configured — DB dump + blob copy, ordering, reclaim interlock |
| §3 restore + verification gate | **SHIPPED (mode A)** — `prepare`/`verify`/`promote`, blob import re-hashing every object, `psql` or `pg_restore` chosen from the profile. Mode B (selective) is an OPEN CASE |
| §4 CI fixture profile | **SHIPPED bar `expected.json`** — `tests/backup/playbook1/` is committed and restored by `just test-backup`; the generated expectations manifest is still open HERE, but was built for a different subject in [`upgrade-safety.md`](upgrade-safety.md) (IMPLEMENTED 2026-12-20) — a server PAIR rather than a bundle. Read that before writing one for bundles: the shape, the tiers and the time-dependency rules carry over, the subject does not |
| §5 retention | **SHIPPED** — hard links share bytes between generations, so retention is whole generations by count AND age with no ref-counting; read-only until `repair=true` |
| §6 scrub at rest | **SHIPPED** — `backup check --deep` is the path (operator's cron, no server-side cadence); `backup_scrub` is the same checks with findings and alert sinks |
| §7 restore exercise | **SHIPPED without sample reads** — `backup_exercise` restores a real bundle, verifies it, tears it down; reading files back through the API needs a booted server and is not built |

---

## The machinery already exists

This feature is mostly composition. The jobs registry already carries every
moving part:

| job | role here |
|---|---|
| `backend_migration` | copies blobs between backends — **the blob half of a backup** |
| `backend_reclaim` + `storage.pending_actions` | blob deletion is **deferred**, not inline |
| `blobs_consistency` | DB-side blob reference integrity |
| `backend_consistency` | DB ↔ backend reconciliation |

Deferred deletion (`migrations/20261031000000_pending_actions.sql`) is the
load-bearing detail — see §2.

## Three properties that fall out for free

Because blobs are content-addressed and immutable:

**Incremental with no diff logic.** Blob names *are* their hashes, so a second
backup copies only what the target lacks. "Skip if exists" is the entire
algorithm. Only the SQL dump is full each time — see § Incremental for why that
split lands well, and why it applies to the DR profile only.

**Self-verifying without the original — but only with the key.** Recompute
BLAKE3 over a backed-up blob and compare against its own filename. A backup can
be proven intact years later with no checksum sidecar — the names *are* the
checksums.

Corrected 2026-11-15, because the earlier phrasing ("offline, no sidecar") was
wrong in a way that would have shipped: the content-address is BLAKE3 of
**plaintext**, while what a bundle copies is the **stored** form — OXCPT header
+ nonce + ciphertext + tag on an encrypted drive today, and a compressed body
under the v3 header once [`chunk-compression.md`](chunk-compression.md) lands.
Hashing the copied object does not reproduce its name on either. The property
holds after `decrypt → decompress`, not over the bytes on disk.

**Decision (Ed, 2026-11-15): verification requires the encryption key, and the
verifier reads it from the same place the server does** — `OXICLOUD_*` env or
the TOML config. So `oxicloud backup verify` is a key-holding operation, not an
offline one, and a backup host that holds only ciphertext cannot prove content
integrity. It can still detect bit-rot if the manifest carries a digest of the
stored form; whether to spend those bytes is [open question 5](#open-questions).

**N dumps share one blob store.** Thirty daily dumps against a single blob set,
because immutable blobs are shareable. This is what makes §5 cheap.

---

## §0 — Delete `backup.sh`; one implementation **SHIPPED**

Decided 2026-11-15: the script goes, rather than being hardened. Its
replacement is the registry job plus the `oxicloud backup` subcommand
(§ Operational surface) — one implementation, reachable three ways. Hardening
the shell copy would be investing in precisely what the standing rule against
bash that duplicates production flows exists to prevent, and a second
implementation of the backup path is the kind that drifts silently and is
discovered during an incident.

What the current script is:

```bash
NOW="$(date '+%Y-%m-%d %H:%M:%S')"
pg_dump postgres://postgres:postgres@localhost:5432/oxicloud -F c --disable-triggers > "backup.${NOW}.dump"
```

Its defects are the acceptance criteria for the replacement — each one is a
thing the job must not reproduce:

- **No `set -euo pipefail`.** A failed `pg_dump` still leaves a file behind via
  the redirect: a truncated dump that looks like a successful backup, which is
  the worst failure this tooling can have. The job gets this structurally — a
  failed child process is an `Err`, and the bundle is only named once complete.
- **A timestamp containing a space and colons**, so filenames are illegal on
  SMB/Windows. `%Y%m%dT%H%M%SZ`, as §1's bundle name already specifies.
- **Hardcoded sandbox credentials.** The job uses the configured `DATABASE_URL`
  like everything else.
- **`--disable-triggers` on `pg_dump` is probably a no-op.** The option is
  documented as relevant only to `--data-only` dumps; this is a full
  custom-format dump. It belongs on `pg_restore`, where `restore.sh` already
  correctly passes it. Verify against `pg_dump --help` before carrying it over,
  and if confirmed, correct the command recorded in memory
  `bug_pg_dump_folders_circular_fk`, which is where the flag was copied from.
- **No verification.** `pg_restore --list` the archive before reporting
  success — now part of pre-flight *and* creation (§ When integrity is checked).

### What survives from `scripts/`

Two things, and they are not the code:

- **`restore.sh`'s hard-won knowledge must move into the Rust restore path**:
  drop-and-recreate the whole database rather than `pg_restore --clean`, because
  migrations added *after* the dump was taken survive the dump's DROPs and then
  block them (`files_pkey` blocked by `file_attached_blobs_file_id_fkey`, hit
  2026-08-30). That comment is the most valuable artefact in the directory and
  it belongs beside the code that depends on it.
- **A documented manual procedure**, in the operator docs rather than as a
  script: `pg_dump` plus a copy of `.blobs`, for the case where the binary will
  not start. A documented procedure cannot rot into a false promise the way a
  five-line script can — which is exactly what the truncation defect above is.

`restore.sh` stays until §3's restore path exists, since it is the only working
restore today; it goes at the same time, by the same argument.

---

## §0b — `storage.blobs.stored_bytes`, pulled forward **SHIPPED**

Decided 2026-11-15: land the column with the backup work rather than with
compression, because the manifest needs it immediately and because having two
different meanings of "blob bytes" in flight at once is how the ambiguity gets
baked in.

`storage.blobs.size` keeps meaning **logical** (plaintext bytes, what the file
layer sees). `stored_bytes` is the on-backend size — header + nonce + tag +
body. Today those differ only by the OXCPT header and the AES-GCM overhead;
after [`chunk-compression.md`](chunk-compression.md) they differ by the
compression ratio, which is the number operators will actually ask about.

Two notes on filling it, since the compression plan's "`NULL` means not yet
measured, filled by the next read or by `backend_consistency` under
`?repair=true`" was written for a retrofit:

- **New writes populate it exactly**, at no cost: `put_blob*` already *returns*
  the count it handed the backend — the encrypted wrapper frames the plaintext
  and passes the inner backend's number straight back — and every caller was
  discarding it. Threaded through all three registration paths (streaming
  ingest's `settle_batch`, `store_loose_chunks`, and the rollback that surfaces
  unregistered chunks to GC). No heuristic, no sweep, no extra I/O.
- **Set on INSERT only, never on conflict.** The write path is idempotent-skip:
  when the object exists the backend writes nothing and returns what it WOULD
  have written, which is right under the same format pair and wrong for a row
  written under an older one. `ON CONFLICT … SET stored_bytes =
  EXCLUDED.stored_bytes` would therefore trade a measured value for a plausible
  guess; `reupload_never_overwrites_a_measured_value` pins against it.
- **Existing rows stay `NULL`** until a read or a repair sweep touches them, so
  the manifest must treat `blob_bytes` as a lower bound while any `NULL`
  remains — and say so, rather than reporting a confidently wrong total. A
  bundle whose `stored_bytes` coverage is partial is still restorable; it just
  cannot pre-detect a short copy as precisely.

This is the one piece of compression groundwork worth doing before compression:
it is additive, it has no on-disk format implications, and it removes an
ambiguity from the manifest format that would otherwise need a format bump to
fix later.

## §1 — Bundle format + manifest **SHIPPED**

A backup is three things that must travel together, plus a fourth for the CI
profile:

```
backup-<version>-<timestampZ>/
  manifest.json      self-description — see below
  dump.sql           plain format for CI (reviewable in a diff),
                     -F c for DR (size)
  blobs/             content-addressed; inherently incremental
  expected.json      CI profile only — golden assertions (§4)
```

### The manifest is what makes it a bundle

Without it you have two artifacts and a hope. It records:

| field | why |
|---|---|
| `format` | the manifest's own version — without it, the first format change makes old fixtures unreadable |
| `migration_head` | `_sqlx_migrations` head at dump time. Drives the version rule in §3 |
| `product` | which product wrote it — `"enoiko"`. A VALUE, not part of a key; see § Naming below for why that distinction is the whole decision. Also the fork gate: `migration_head` assumes one history, and sibling forks diverge after their split, so a head alone cannot tell a foreign bundle from a newer one |
| `product_version` | the version of the process that took it |
| `backend_kind` + locator | Local / S3 / Azure, and where |
| `blob_count`, `blob_bytes` | lets restore detect a partial bundle before starting. **`blob_bytes` is the STORED total** — header + nonce + tag + compressed body — because that is what the copy actually transferred and what a partial bundle is short of. Record `blob_logical_bytes` alongside it so a restore can report "3.1 GB logical, 900 MB on disk" instead of one ambiguous number |
| `blob_format_max` | the highest OXCPT body format in the bundle (`1`, or `3` once compression ships). Needed because the §3 version rule otherwise infers blob readability from `migration_head`, which only works by accident: compression happens to add a migration (`stored_bytes`), so the heads differ — but a future format change with no schema change would slip through and fail at first read instead of at the gate |
| `dump_sha256` | the dump is *not* content-addressed, so it needs its own checksum |
| `window_start`, `window_end` | the consistency window from §2 |
| `source` | `live` or `snapshot` — see § Future. Costs nothing now, avoids a format bump later. **Only `live` is produced**: the snapshot path needs chunk-manifest versioning finished first and is its own piece of work, so nothing in this plan may lean on it as the answer for a long window |
| `encryption` | which KEK the blobs are under, or `none` — see [§ Not in the bundle](#not-in-the-bundle) |

### Naming: the brand goes in values, never in keys

Decided 2026-12-15, after the fork renamed the product from OxiCloud to Enoiko
and old bundles still have to be readable — which for the fixture profile is
not a nicety but the definition of the feature.

**A renamed key is undetectable.** A reader looking for `oxicloud_version`
finds nothing, and "absent" is indistinguishable from a corrupt manifest. A
renamed *value* reads back plainly — `product: "oxicloud"` — and changes
without a format bump. Hence `product` + `product_version` rather than
`<brand>_version`.

The exception this project already paid for: scope strings put the brand in a
value and it STILL cost a migration plus permanent dual-parsing
(`ScopeSet::parse` accepting both `enoiko:` and `oxicloud:` forever,
`20261212200000_scope_namespace_to_enoiko.sql`). The difference is what kind of
value it is — a scope is an **identifier third parties match against**, stored
on client devices and inside already-issued JWTs, where `product` is
descriptive and only ever read by us. So: brand is fine in descriptive values,
never in keys, and never in a token somebody else compares.

Two consequences beyond the manifest:

- **`pg_restore --create` is forbidden on the restore path.** The custom-format
  dump does not pin a target database name *unless* restored with `--create`,
  at which point an old bundle resurrects the old database name. Schema names
  (`auth`, `storage`) are in the dump and are not brand-derived, so they are
  safe. `restore.sh` already has this right — it drops and recreates a database
  named from config, not from the dump — and that property has to survive the
  port into Rust.
- **The env prefix is still `OXICLOUD_*`** (`config.rs`), so this plan's
  `OXICLOUD_BACKUP_DESTINATION` is correct as written. If the prefix ever
  migrates, the mechanism is already in this codebase and proven:
  `OXICLOUD_STARTUP_JOBS` → `OXICLOUD_JOBS_STARTUP` reads both, **refuses to
  boot when both are set**, and warns on the deprecated spelling
  (`config.rs:3820-3840`). Ambiguity as an error rather than a precedence rule
  is the part worth copying.

### Packaging: a directory by default, **zip** to ship — decided 2026-12-17

Asked: should an archived bundle be `tgz:///backup/x.tgz` or
`file+tgz://backup/x.tgz`? Neither, and the container is **zip**, not tar.gz.

**The spelling first.** A URI scheme names WHERE something is; packaging is a
separate axis. `tgz://` drops the transport (is `tgz:///x` local? then what is
`tgz://bucket/x`?) and `file+tgz://` multiplies — you immediately need
`s3+tgz://` and `azure+tgz://` and a rule for which half parses first.
Compound schemes in the wild (`git+https://`, `jar:file:…`) compose
PROTOCOLS, not containers. So the destination stays a location and packaging
is a flag:

```
enoiko backup create --destination file:///backup --archive zip
enoiko backup create --destination file:///backup/my-backup.zip   # inferred, and SAID
```

Suffix inference is worth having because an operator reads `.zip` without
thinking, but it must print what it inferred — a packaging choice made
silently is one nobody can audit later.

**Why zip and not tar.gz.** Everything this format is built on is per-object,
and a `.tar.gz` is a single compressed stream with no index:

| operation | zip | tgz |
|---|---|---|
| `check --deep` one object | read that entry | decompress the whole archive |
| `import_blobs` skipping objects already present | per entry | all or nothing |
| count the objects | central directory | full pass |
| future `s3://`: audit without downloading | **ranged GET per entry** | impossible |

The last row decides it. §6's scrub exists to read bundles AT REST, and a zip
on S3 can be audited with ranged reads while a tgz has to be pulled in full
first. A container that forbids addressing one object by name is the wrong
container for a content-addressed bundle.

**Entry compression, per member:**

- `blobs/**` → **STORED**. They are content-addressed chunks, frequently
  already compressed or encrypted, so deflating them spends CPU for roughly
  nothing — and STORED keeps each one byte-addressable, which is what makes
  the ranged read above work at all.
- `dump.sql` → **DEFLATE** for the CI fixture (plain SQL, compresses hard),
  **STORED** for DR (`pg_dump -F c` is already compressed; double-compressing
  costs time and gains nothing).
- `manifest.json` → DEFLATE, irrelevant either way.

**zip64**, because a real instance's bundle passes 4 GB and the 32-bit header
limit is silent until it is not.

**The archive is a packaging step AFTER a normal bundle**, not a different
write path. `check`, `import_blobs` and §5's retention keep operating on the
directory form; the archive is what leaves the box. This is also what keeps
the interrupted-backup signal intact: the manifest is still written last
inside the directory, and a truncated zip is separately detectable from its
own central directory.

**Honest cost:** on a Linux server `tar xzf` is the reflex and `.zip` is not.
That is a real ergonomic tax, paid for a structural property — and the
property is the reason bundles can be trusted months later.

**SHIPPED** as `--archive zip`, inferred from a `.zip` destination and said out
loud when inferred. The bundle is still the DIRECTORY — `check`, `restore` and
retention all read that — and the archive is the copy that leaves the box.
`tests/backup/run.sh chain-zip` proves it round-trips: the written directory is
DELETED and the restore reads a bundle unpacked from the archive, so an empty
or incomplete archive fails there instead of passing quietly.

Reading a `.zip` directly is NOT implemented: `check` and `restore` want an
unpacked directory, which is the asymmetry someone will trip on.

### Two profiles, one format

| | DR profile | CI-fixture profile |
|---|---|---|
| size | whole instance, incremental | a few KB, deliberately minimal |
| blob target | remote backend | local dir, committed to a repo |
| lifetime | retention window | kept forever, one per released version |
| restore direction | same or newer binary | **deliberately older → newer** |
| dump format | `-F c` | plain, so a regenerated fixture is reviewable |
| `expected.json` | absent | present |

---

## §2 — Backup as a registry job **SHIPPED**

Not a cron shell script. As a job it inherits cursor paging, retry-then-pause
(per [`jobs-handling-recoverable-error.md`](jobs-handling-recoverable-error.md)),
progress reporting and the shipped alert sinks — so a stalled or failed backup
pages somebody instead of silently not existing.

### The consistency problem

The database and the blob store are separate systems, and **neither ordering is
safe on its own**:

| order | what goes wrong |
|---|---|
| blobs first, then dump | uploads during the window land in the dump but not in the copy → **the dump references a missing blob**. Guaranteed on a live instance. |
| dump first, then blobs | uploads during the window become harmless orphans in the copy; the danger is GC deleting a blob the dump still references |

So: **dump first, then copy the blob set that dump references.** The residual
race is reclamation — and blob deletion already goes through
`storage.pending_actions` drained by `backend_reclaim`, rather than happening
inline at delete time.

That gives two ways to close it, and the plan should pick one:

1. **Interlock** — hold `backend_reclaim` paused for the backup window (the
   registry already supports operator pause).
2. **Grace period** — require `pending_actions` to retain entries longer than
   the longest expected backup. No coordination needed, but it is a global
   setting serving a local need.

Either way: no table locks, no read-only mode, no snapshot isolation. The
manifest records the window so a reviewer can see what it covered.

### Blob copy

Driven from the blob set the dump references, not from a backend enumeration —
that way the copy is exactly what the restore needs, and anything missing is
detected here rather than at restore time. `backend_migration` already walks
blobs between backends; this is that walk with a different target and a
different completion criterion.

### How the bytes move is per-backend — the pairing is not

Asked 2026-11-15: can the blob half just be `cp -r storage/.blobs backup/`?
Yes, and for the local backend it is the fastest correct answer. But it is a
**strategy inside the job**, not an alternative to it. A bare `cp -r` with no
dump bound to it, no window and no manifest is the "`pg_dump` + `rsync`,
documented as a runbook" option under § Rejected alternatives — the copy is not
what makes a bundle, the pairing with the dump it was taken against is.

Three properties of the local backend make the bulk copy sound:

- `.blobs/<first-2-hex>/<hash>.blob` — flat, 256-way sharded, interpretable
  without the database.
- Writes are `write_all + sync_all` then `rename(2)` into place
  (`local_blob_backend.rs`), so a file at its final path is always complete.
  A copy cannot catch a half-written blob.
- Blobs are immutable and deletion is deferred, so the tree only grows during
  the window unless `backend_reclaim` runs — which §2's interlock already
  governs.

| backend pair | strategy | cost |
|---|---|---|
| local → same filesystem | `cp --reflink=auto`, or hardlinks | O(metadata); space-free until divergence. Hardlinks are safe *because* blobs are immutable and reclaim `unlink`s rather than truncates |
| local → other filesystem | `cp -r` / `rsync` | bytes, once |
| S3 → S3, Azure → Azure | server-side `CopyObject` / AzCopy | no egress, no bytes through the host — this is NOT a network copy |
| cross-provider | the existing `backend_migration` walk | bytes over the wire; the job already does this |

The manifest records which strategy produced the bundle.

**A bulk copy takes a superset**, including orphans and blobs queued for
reclaim. That is the safe direction — a superset cannot produce the "dump
references a missing blob" failure §2 exists to prevent — but it means
`blob_count` will exceed the number of blobs the dump actually references. So
§1's partial-bundle detection needs BOTH numbers: `blob_referenced_count` from
the dump and `blob_copied_count` from the copy. Comparing the wrong pair would
report a healthy superset bundle as corrupt.

**Copy `.blobs`, not the storage root.** `.thumbnails` and `.transcoded` are
derived and regenerable; `.dedup_temp` is scratch. Including them inflates the
bundle with content that must not be restored authoritatively. Exclude
`*.replace.*.tmp` too — a crash between `sync_all` and `rename` leaves one
behind, and it is reaped at boot rather than being a blob.

#### Does the copy need a read-only window?

Asked 2026-11-15. For correctness: **no**, and it is worth writing down why,
once, because the answer depends on three separate properties and compression
will add more in-place rewriting to the mix.

There are only three things that can happen to `.blobs` while a copy runs:

| mutation | effect on the copy |
|---|---|
| **a new blob is written** | harmless either way. The dump was taken first, so every blob it references already existed before the copy started; anything newer is unreferenced by this bundle whether it lands in the copy or not |
| **a blob is rewritten in place** — `backend_rotate`, `backend_rechunk`, and compression's recompress rows | safe *only* because the writer does `write_all + sync_all` then `rename(2)`. The reader sees the old bytes or the new bytes, never a mix — and both decode to the same plaintext, since the content-address is BLAKE3 of plaintext and a rewrite never changes it |
| **a blob is deleted** | the only real hazard, and the one §2's reclaim interlock exists for |

So the ordering rule plus the interlock already cover it, which is why
§ Rejected alternatives turns down a read-only window: deferred deletion
removes the hazard at no availability cost.

Two caveats rather than a flat "never":

- **If open question 5 lands as a stored-form digest**, an in-place rewrite
  during the copy makes that digest unstable even though the plaintext is
  unchanged — the bytes genuinely differ before and after. Either pause
  `backend_rotate` alongside `backend_reclaim` for the window, or compute the
  digest from what was copied rather than from the source.
- **A provably quiescent window is already available** if an operator wants
  one: the ACL engine's `migration_readonly` short-circuit refuses every
  mutating permission globally, with its own audit reason. Heavier than the
  interlock and strictly unnecessary for the reasons above, but it exists, it
  is audited, and it is the natural companion to the snapshot-source path in
  § Future — snapshot while quiescent, then copy from the snapshot at leisure.

**The bulk path trades detection for speed, and the job buys it back.** The
DB-driven walk notices a blob the database expects but the backend lost, at
backup time. `cp -r` notices nothing. So verification below is unconditional,
whichever strategy moved the bytes — it is the step that makes a fast copy
trustworthy rather than merely quick.

**Verification is nearly free, and needs the key.** For each copied blob,
`decrypt → decompress → BLAKE3` and compare to its key. A mismatch means the
source is already corrupt, which is worth knowing immediately and separately
from the backup succeeding.

The decode step is what the earlier draft missed (see § Three properties): on an
encrypted or compressed drive the bytes on the wire are not the bytes the hash
names. The backup job runs inside the server process, so it already holds the
key — this costs a decrypt and a decompress per blob, not a key-management
problem. It is the RESTORE-side and third-party-host cases where the key may be
absent, and those are the ones § Three properties now qualifies.

---

## Operational surface — triggering, destination, resumability

### Triggering a backup: three doors, one job

Registering `backup` in the jobs registry is what makes the surface free. The
generic admin routes already exist — `POST /api/admin/jobs/{name}/trigger`,
`/cancel`, `/pause`, `/runs` (`admin_handler.rs:3710` onward) — so the job
inherits all four without a bespoke endpoint.

| door | for | notes |
|---|---|---|
| `OXICLOUD_JOBS_SCHEDULED=backup=24h` | the normal case | **not scheduled by default.** An unconfigured destination would otherwise manufacture a daily failing job and train operators to ignore the alert |
| `POST /api/admin/jobs/backup/trigger` | "before I upgrade" | the operator's button; already paged, cancellable, with run history |
| `oxicloud backup` | CI fixtures, and cron that prefers not to speak HTTP | new subcommand in the existing dispatch slot beside `migrate` / `storage` / `user` (`main.rs:230`), which already loads `.env` and `OXICLOUD_CONFIG` first |

The CLI must invoke the same job, not a parallel implementation — the standing
rule against shell that duplicates production logic applies to Rust
subcommands just as much.

### Requesting a restore: CLI only, and deliberately not the other doors

**Not an admin HTTP route**, for Mode A. The process cannot drop the database
it is connected to — `restore.sh` has to terminate every connection first —
and a destructive whole-instance restore invoked over HTTP on a serving
instance is a footgun no confirmation dialog redeems. Mode B (selective) over
HTTP is defensible later, scoped to a path and with a dry-run, because it is
additive.

**Not a startup job**, which is the tempting answer since `OXICLOUD_JOBS_STARTUP`
already exists and container shapes want exactly that hook. A stale entry
re-restores on every boot: under Kubernetes that is a crash-loop which destroys
data repeatedly and converges on the backup's contents. If a container shape
needs it, the only safe form is **self-disarming** — the restore consumes a
one-shot marker (a file in the storage root, or a row) and a restart without
re-arming is a no-op — and it must fail loudly, not silently skip, when the
marker is present but the bundle is absent.

So: `oxicloud restore <bundle>`, with `--into-schema` for Mode B and a flag for
the blue/green target in Mode A. An operator action, at a shell, with the
server stopped or pointed elsewhere.

### Where the destination lives

A **backend locator**, not a path: `file:///srv/backup`, `s3://bucket/prefix`,
`azure://container/prefix` — the same abstraction drives already use.

> **Shipped:** the local half. `file:///path` and a plain `/path` both work;
> `local:/path` is still accepted as the alias this section first used, since a
> config written against it should not break. `s3://` and `azure://` are
> REFUSED by name as not yet implemented — a bundle is written with `std::fs`
> today, so accepting one would have written `./s3:/bucket/prefix` and reported
> success. `--storage <entry>` picks which declared backend a RESTORE imports
> into, defaulting to the one the restored database itself names. That is
what makes same-provider server-side copy and the existing
`backend_migration` walk available instead of a bespoke uploader. Config file
with an `OXICLOUD_BACKUP_DESTINATION` override, like every other storage knob.

**Use separate credentials from the live store.** A destination reachable with
the production key is one compromised key away from losing both copies at once,
and the deletion case is the one backups exist for. Where the provider supports
it, the backup credential should be write-and-list but **not delete** — then
§5's retention runs from a separate, narrower credential, and ransomware-shaped
deletion cannot reach the bundles.

**Pre-flight space check, because a backup that dies at 80% wasted the window:**

- **Local destination:** `statvfs` free bytes against an estimate — the dump's
  expected size plus the sum of `stored_bytes` for blobs the destination does
  not already have. §0b is what makes that estimate possible at all, and the
  incremental property is what makes it small.
- **Object stores:** there is no free-space concept. Check credentials and do a
  probe write instead; the failure modes there are permissions and quota, not
  capacity.
- **Refuse to start**, rather than warning and proceeding. Fail-fast on broken
  configuration is the house rule, and a half-written bundle is worse than no
  bundle because it looks like one.

### The backup job is recoverable — in two stages with different resumability

Yes, and it must follow
[`jobs-handling-recoverable-error.md`](jobs-handling-recoverable-error.md):
retry-then-pause at a cursor, never reporting success while having skipped work.
It is long-running and talks to remote storage, so transient failure is the
expected case, not the exceptional one.

The two halves do not resume alike:

| stage | resumable? | on pause |
|---|---|---|
| SQL dump | **no** — `pg_dump` is all-or-nothing | restart the dump |
| blob copy | **yes** — idempotent, content-addressed, "skip if present" | resume from the cursor |

So the cursor records which stage it stopped in **and the identity of the dump**,
because the manifest binds one specific dump to one specific blob set. Resuming
a copy against a newer dump would produce a bundle whose halves never coexisted.

**The hazard that falls out of combining retry-then-pause with §2's reclaim
interlock: an unbounded hold.** A backup paused at 03:00 and noticed at 09:00
has held `backend_reclaim` for six hours, and `storage.pending_actions` grows
the whole time — a paused backup becomes a slow-motion disk-space outage, on
the live instance, caused by the safety mechanism.

**Decided 2026-12-15: a backup cannot pause. Pausing one cancels it**, and its
partial bundle is discarded. That removes the hazard at its root rather than
bounding it, and it costs almost nothing: the dump is not resumable anyway, and
the blob copy is content-addressed, so restarting re-takes the dump and
re-walks an already-copied set at "skip if present" speed. A paused backup's
window is blown in any case — it could no longer satisfy the grace condition
below — so resuming one would produce a bundle the gates should refuse.

### Deleters get the grace period; rewriters get a lock

[Open question 1](#open-questions) is **closed on the grace period** — for the
deleters. The two options are not symmetric, and pausing loses on the very axis
it would be chosen for:

| | protects from deletion |
|---|---|
| grace window | only blobs orphaned *inside* the window |
| pausing `backend_reclaim` | **everything**, a month-old orphan included |

Both retain garbage for the backup's duration; the pause retains strictly more
of it, and adds a hold. So reclaim, `dedup_gc` and `trash_cleanup` are left
running and the window does the work.

**The condition is exact.** The dump freezes the reference graph at T0 and the
copy runs T0→T1. A blob referenced at T0 can only vanish if it was orphaned at
some Tx > T0 and swept at ≥ Tx + grace, before the copy reached it. Safety
therefore holds iff `Tx + grace > T1` for every Tx > T0 — worst case Tx just
after T0:

> **grace > (T1 − T0): the grace period must exceed the backup's duration.**

The mechanism already ships: `BlobHandler::GC_ORPHAN_GRACE_SECS` (1 hour) and
the `orphaned_at < now() - grace` predicate in the GC's DELETE. Any backup
finishing inside an hour is already safe with no new machinery. Two things come
with widening it, and both are the implementer's problem rather than the
operator's:

- Promote the constant to `OXICLOUD_BLOB_GC_GRACE_SECS`, since it stops being a
  local upload-race detail and becomes load-bearing for backup.
- **Decouple the stall multiplier.** `blobs_consistency`'s
  `blob_orphan_stalled` flags rows sitting past `GC_ORPHAN_GRACE_SECS × 24`, so
  a 12-hour grace pushes a real diagnostic out to 12 days. Tuning for backup
  must not blunt a consistency check.

And a window longer than the grace makes a bundle **unverified, not invalid**:
pre-flight compares `blob_referenced_count` against `blob_count`, so an actual
short copy fails the run loudly instead of passing as a success over skipped
work.

### What the backup actually has to do about other jobs

Shipped state, decided 2026-12-16 after building more than this and reverting
it. **The backup takes the hold itself:**

```rust
gate.try_acquire(BackendWriteLockReason::Backup { destination, started_at })?;
// … dump, copy blobs, write the manifest …
gate.release();
```

One pair, at one site, exactly as `backend_migration` already does. The
alternative — a dispatch prologue that acquires on every job's behalf from its
declaration — was built and reverted: it touches the dispatch path of every
job and interacts with pause, resume, decline, timeout and cancel, a state
space far larger than its tests, for a consumer that did not exist yet. It
belongs with a concrete need, not ahead of one.

What the declarations already shipped then buy, with the backup holding
`Backup` (which is `Access::Shared` — it reads the corpus):

| job | declares | during a backup |
|---|---|---|
| `backend_reclaim` | Exclusive | **deferred** — the only thing that unlinks bytes |
| `backend_rotate`, `backend_rechunk`, `backend_migration` | Exclusive | **deferred** — each would otherwise falsify the manifest |
| `thumb_attached_import`, `thumb_derived_import`, `transcode_import` | Exclusive | **deferred** — a PUT after the copy swept past is lost |
| `satellites_consistency` under `?repair=true` | Exclusive | **deferred** |
| `satellites_consistency` discovery, `content_rescan` | Shared | run alongside — two readers |
| `dedup_gc`, the DB-only detectors and janitors | `NO_LOCK` | run |

**`dedup_gc` needs no handling, and that is verified rather than assumed.** It
never unlinks: it deletes the `storage.blobs` row and enqueues the hash into
`storage.pending_actions` in the same transaction, and `backend_reclaim` —
which IS deferred — does the unlinking (`blob_handler.rs`, "NO backend unlink
here any more"). So an operator triggering it mid-backup, even with
`?force=true` which drops the grace window to zero, removes no bytes. The
backup's copy still finds every object its dump references.

Its effect on a bundle is benign and self-correcting in both directions:

- rows gone from the dump but the object still copied → an unreferenced blob
  in the bundle, which is a tolerated orphan, not a refusal;
- the queued deletions travel IN the dump, so a restore brings back
  `pending_actions` and `backend_reclaim` finishes the job;
- anything neither referenced nor queued surfaces as `blob_orphaned` from
  `backend_consistency` — a finding, never `data_loss`, so it does not block a
  promote.

**And the grace window is the backstop** for whatever slips: a blob referenced
at dump time can only vanish if it was orphaned afterwards and swept at least
`grace` later, so `grace > backup duration` keeps the bundle whole, and a
window that was exceeded fails the run loudly at pre-flight on
`blob_referenced_count` vs `blob_copied_count` rather than producing a short
bundle quietly.

**The gap this leaves**, recorded rather than hidden: nothing forces a job to
make that `try_acquire` call. `backend_rotate` already demonstrates the
failure — `BackendWriteLockReason::Rotation` exists, its doc says "Same
hold/release call as backup", and nothing calls it, so a rotation excludes
nothing today. The backup's pair must therefore be pinned by a test, and
finishing the framework-acquire side is tracked as its own piece of work. See
`docs/architecture/jobs.md` § Known gaps.

### Job locks are declared, not arranged

The jobs that genuinely conflict with a backup are not the deleters — they are
the **rewriters**, and the damage they do is worse in kind:

| job | what it does to a backup in flight | lock |
|---|---|---|
| `backend_rotate` | rewrites the bytes at a hash under a new format or key, so a bundle can hold v3 objects while its manifest says `blob_format_max: 1` | `BackendBytes` exclusive |
| `backend_migration` | changes the active backend, so `backend_kind` and `backend_locator` are false and the copy's source moves mid-walk | `BackendBytes` exclusive |
| `backend_rechunk` | rewrites a legacy whole-file blob into chunks, so the dump's references and the copied set diverge | `BackendBytes` exclusive |
| `backup` | reads every object and records what it read | `BackendBytes` **shared** |
| `backend_reclaim`, `dedup_gc`, `trash_cleanup` | delete — covered by the grace window above | none |
| consistency detectors, cache cleanup, thumbnails | read-only or additive; a blob created after T0 is an orphan in the bundle, which is tolerated by design | none |

Retained garbage is a nuisance; **a wrong manifest defeats the gates**, which
is the whole point of having them. So this one is worth excluding for.

Shared/exclusive rather than a plain mutex, because that is exactly the matrix
required and it needs no special cases: two backups may overlap, two rewriters
may not, and a backup and a rewriter may not. Give waiting writers preference,
or back-to-back backups starve a rotate indefinitely.

**The declaration belongs on the job, not in the backup.** `JobHandler` gains

```rust
/// Every run of this job holds these. NOT defaulted, deliberately.
fn locks(&self) -> &'static [JobLock];
```

with no default implementation — unlike `is_recoverable()` and `description()`
beside it, which are defaulted so adoption could be incremental. The contrast
is the point: a default here means a job added in two years silently takes no
lock and quietly corrupts a manifest, which is precisely the failure being
prevented. Declaring `&[]` is a fine answer; *not answering* is not, so the
compiler asks. Taking no lock is spelled out at every registration site.

**A lock is held for the lifetime of a run, pause included, and released only
when the run ends or is cancelled.** It records "this work is incomplete", not
"this work is executing" — a half-rotated backend is exactly the state a backup
must not copy from, and it is no safer for the rotate having stopped. The
unbounded hold that argument would otherwise reintroduce is closed from the
other side: the only long-lived holder that could wedge the system is a paused
backup, and a backup cannot pause.

**A run blocked on a lock is a reported outcome, never a silent skip.** The
scheduled backup that quietly did not run is the failure nobody notices until
an incident, so "blocked by `backend_rotate` (paused since 03:00)" is a state
the admin surface shows and the alert sinks carry — the same rule as §7's
exercise, where a run that did not happen pages as loudly as one that failed.

#### A paused holder nobody resumes

Holding through pause buys correctness and hands over a new way to lose: a
rotate that paused at 03:00 and was never looked at holds `BackendBytes`
exclusively for as long as it sits there, and every backup in between does not
happen.

What already ships is the *event*: `notify_run_error` fires once, when the run
pauses, with the reason and error chain. What is missing is anything that fires
on day three — a single alert that scrolled past is not a standing signal.
Three pieces close it, named to match the vocabulary already in the codebase:

- **`job_run_stalled` after 4 hours paused** (Ed, 2026-12-15), as
  `OXICLOUD_JOBS_PAUSED_ALERT_AFTER` with that default. An age-based finding
  in the shape of `blob_orphan_stalled` (which already means "this sat past a
  threshold"), so it needs no new operator vocabulary. Re-alerted with decay,
  never every tick — an alert that repeats hourly forever trains people to
  ignore it.

  Four hours is the right order of magnitude for a reason worth recording: it
  is longer than any transient a retry-then-pause run should be waiting out (a
  backend outage resolves or it does not), and shorter than a night. A rotate
  that pauses at 03:00 is therefore reported before the backup window it is
  blocking has been missed twice.
- **Severity from the declaration.** A paused run holding `&[]` is only behind
  on its own work and the existing one-shot alert covers it. One holding
  `Shared` blocks the rewriters. One holding `Exclusive` blocks every backup
  and every other rewriter, and escalates with age — that is the case that
  silently costs an operator their disaster recovery.
- **The blocked run names its blocker.** `LockConflict` already carries
  `held_by`, so the skip itself reports "backup did not run: blocked by
  `backend_rotate`, paused 14h". This is the more valuable of the two signals,
  because it fires on the job the operator cares about rather than on the one
  they have forgotten.

The alert states the only two exits — **resume or cancel** — because a lock
releases on end or cancel and nothing else. An alert that omits that sends
somebody hunting for a timeout which, by design, does not exist.

**And the stall check declares `&[]`**, or the watchdog can be blocked by
exactly the condition it exists to report.

This is a job-registry feature rather than a backup one; implementing it edits
every registration site and belongs beside
[`job-registry.md`](../architecture/job-registry.md).

## §3 — Restore + verification gate **SHIPPED (mode A)**

`prepare` / `verify` / `promote`, the CLI, and `import_blobs` are built; the
chain in `tests/backup/chain.sh` exercises all of them against a database that
is WIPED between backup and restore. **Mode B — selective recovery — is not
started**, and the table below is still the design for it.

Two things the implementation taught, both recorded where they bite:

- `verify` originally blessed a restore whose migrations had NOT applied. It
  answered the blob question only, so a `pg_restore` that succeeded while the
  migrate step failed came back "0 referenced, 0 missing, may be promoted", and
  an operator following the printed instruction would have promoted a database
  whose schema was never brought forward. `pending_migrations` closes it, and
  it was found by running the binary rather than by reading it.
- `put_blob` CONSUMES the file it is given — `rename(2)` into place, or
  copy-and-delete across filesystems, or an outright delete when the target
  exists. Importing straight from a bundle therefore ATE THE BACKUP as it
  went, leaving neither a whole bundle nor a whole backend had it failed
  halfway. The import stages a copy; `put_blob`'s doc comment now says so,
  which it did not.

### Two restore modes, and only one of them is destructive

Raised 2026-11-15 with the scenario that matters most in practice: a user
deletes a folder, purges the trash, and wants yesterday back — on an instance
that is **healthy and must keep running**. The plan as written only had the
other mode, and `restore.sh` drops and recreates the whole database, which is
precisely what you cannot do here.

| | **A — full restore (DR)** | **B — selective recovery** |
|---|---|---|
| live instance | gone, corrupt, or being replaced | healthy, serving traffic |
| database | whole dump | a few rows, chosen by query |
| blobs | whole set | the few the recovered rows reference |
| destructive? | yes, by definition | **must not be** |
| pivot | blue/green, see below | none — additive only |

### The blob half needs no pivot, because content-addressing makes it additive

Importing a blob is idempotent: the name IS the hash, so "skip if present,
copy if absent" is the whole algorithm, and a half-finished import leaves
orphans that no row references — harmless, and `backend_reclaim` already knows
how to collect them. There is nothing to roll back, so there is nothing to
pivot.

**One rule carries the safety, and it is not partiality — it is poisoning.**
Never let unverified bytes occupy a content-addressed name. If a corrupt blob
lands at `<hash>.blob`, dedup will *skip* a future legitimate upload of that
same content (the hash is already present) and serve the corruption forever,
to every file that dedupes against it. A content-addressed store has no way to
notice; that is the cost of the property that makes everything else cheap.

Which is why restore must not `cp` into `.blobs` — and why it does not need a
new `.incoming-blobs` either. **The staging already exists**: the local
backend writes every upload into `{storage_root}/.dedup_temp/` and `rename(2)`s
it into `.blobs` only after the bytes are down
(`local_blob_backend.rs:286-298`). Restore should import **through the backend
API**, not the filesystem, and inherit that for free — plus dedup, plus S3 and
Azure working without a second implementation, plus `stored_bytes` (§0b)
getting populated on the way in.

So the answer to "`.incoming-blobs` then move?" is: that is exactly the right
shape, and it is already built, one layer down, for the normal write path.

### A full restore is a PIVOT, and everything newer becomes reclaimable

Stated because it reads as data loss to anyone who was not told. Confirmed as
intended 2026-12-17.

A mode A restore takes the instance back to the bundle's moment. Rows written
after it are not in the restored database, so the blobs they referenced are
referenced by nothing — ordinary orphans, which `dedup_gc` queues and
`backend_reclaim` unlinks on its own cadence. Nothing is lost AT restore time:
the import only adds, so between promote and the next reclaim the backend holds
the union of both generations and a mistaken promote is still recoverable. The
reclaim is the point of no return.

That is correct for disaster recovery — the RPO was accepted when the bundle
was chosen — and it is the wrong tool for "a user purged their trash, give me
yesterday's folder back": that recovers one folder and discards every upload
since. Which is the case mode B exists for, and the reason open question 6
(tool or runbook) matters: a runbook whose critical step is "and do not run
`backend_reclaim`" is a step someone will skip.

The one-hour orphan grace does NOT soften this. It protects objects created
recently, not objects orphaned by moving the database backwards in time.

### The pivot belongs to the database half

Because rows cannot be half-merged. Two shapes, one per mode:

**Mode B — selective recovery. OPEN CASE, deferred 2026-12-18.** The purpose
of this work is recoverable data, and the pivot delivers it; getting one
document back from the window between a backup and now waits for someone who
needs it.

Two facts for whoever picks it up:

- **The original design does not work as written.** It proposed `pg_restore`
  into a schema inside the LIVE database, but `pg_dump` qualifies every table
  as `storage.*` and `pg_restore` cannot remap a schema. Start from a separate
  database and a `COPY` pipe.
- **Make it a tool, not a runbook.** Two steps fail silently — a missed
  `chunk_manifests.ref_count` (which `dedup_gc` later turns into data loss) and
  a wrong `ltree` parent path. Selective blob import does not exist either:
  `import_blobs` is all-or-nothing.

**Mode A — blue/green, which is where your prefix/bucket instinct is exactly
right.** Restore into a *second* database and a *second* blob location, verify
the pair with the consistency gate below while the live instance keeps serving
from the old one, then flip:

| backend | green location | the flip |
|---|---|---|
| local | `{storage_root}/.blobs-restore-<ts>`, or a whole second storage root | config change, or an atomic symlink swap |
| S3 / Azure | a second prefix, or a second bucket | config change |

Nothing is mutated until the flip, rollback is flipping back, and the old
store is still there to compare against. This is the one place a separate blob
root earns its keep — not as staging, but as the green store.

### Ordering is the mirror image of backup

Backup is **dump first, then blobs**, so the copy is a superset of what the
dump references. Restore is **blobs first, then rows**, for the same reason
read from the other side: a row must never be visible while the blob it points
at is missing. Both orderings follow from the same rule — the database is the
thing that makes a blob *meaningful*, so it moves last on the way in and first
on the way out.

### What makes Mode B harder than it looks

Worth naming now rather than discovering during an incident:

- **Ref-counts.** Re-inserting file rows must go through the same accounting
  the upload path uses, or `storage.file_blobs` ref-counts drift — and a wrong
  ref-count is how a blob that is still referenced gets reclaimed. See
  [[bug_dual_refcount_divergence]] for the shape of that failure.
- **Path collisions.** The purged file's id is a UUID and will not collide,
  but its *path* may now hold something else. Restoring into a
  `Restored-<timestamp>/` folder sidesteps the question and lets the user
  decide, which is better than a merge policy nobody asked for.
- **Grants and drive membership.** A row restored without its ACL context is
  either invisible or over-shared. The recovery query has to pull the grant
  rows with the resources, and re-point them if the drive changed.
- **What "yesterday" means for a chunked file.** Recovering a file means its
  `chunk_manifests` row and every chunk blob, not just the file row.

None of these block the design; they decide whether Mode B ships as a
general-purpose tool or as a documented runbook for an operator with psql.
That choice is [open question 6](#open-questions).

### The version rule is asymmetric

This is the rule that makes the CI profile possible, and getting it backwards
would block the entire second use case:

| manifest `migration_head` vs the binary's | behaviour |
|---|---|
| **newer** than the binary | **refuse.** The dump contains schema the code does not know. Unrestorable; say so rather than attempting it. |
| equal | restore |
| **older** | **restore and let migrations run.** This is not a degraded case — it *is* the regression test. |

The same rule applies independently to `blob_format_max`: a bundle whose blobs
are v3 cannot be restored into a binary that only reads v1, and that is a
different question from the schema head. Two gates, same asymmetry — refuse
newer, accept older, because accepting older is the whole point of §4.

**And `product` gates before either of them**, because the head comparison
assumes a single migration history. Sibling forks share history up to their
split and diverge after it, so two bundles can carry heads that are not
comparable at all — a timestamp present in one lineage and absent from the
other, or worse, the same timestamp naming different migrations. Comparing
those as "newer" or "older" is a category error with a confident-looking
answer.

So: a foreign `product` is refused by name, with the name in the message. That
is not a closed door forever — restoring an upstream OxiCloud bundle into
Enoiko is a legitimate thing to want, and shared history up to the fork point
makes it tractable — but it is a deliberate, tested path rather than something
the version gate falls into by accident.

### A restore is not done when `pg_restore` exits

It is done when the restored pair is proven coherent. `blobs_consistency` and
`backend_consistency` already detect exactly the failure that matters — the
database referencing a blob the backend does not have — so the gate is wiring
rather than new logic:

1. restore the dump into the green side (reusing `restore.sh`'s
   drop-and-recreate, which already handles post-dump migrations blocking
   `--clean`; never `--create`, see § Naming)
2. **run migrations — in green, before verifying**
3. point the instance at the bundle's blob set, read-only
4. run `blobs_consistency` + `backend_consistency` and **fail on any finding
   that is not backfillable** (below)
5. stop. Promotion is a separate command.

Compare with today's final line: `echo "[restore] Done."`

Each of those refusals needs a bundle that triggers it, or the gate is
unproven — § Negative fixtures carries the matrix, including the orphan case
that must *not* refuse.

### Restoring an older bundle: migrate in green, before verifying

The ordering is **restore → migrate → verify → promote**, and the placement of
step 2 is the load-bearing part. Verifying before migrating proves the wrong
thing: it would promote a database whose migrations have not been shown to
apply. Migrating inside green means a migration that fails on an old bundle
costs nothing — no promotion, live instance untouched, bundle intact for
another attempt.

**The bundle is never mutated**, which is what makes the retry safe: a run that
migrates cleanly and then fails verification is discarded and re-attempted. You
cannot be left holding a half-upgraded bundle.

Three things "reapply the migrations" does not cover:

- **Catch-up work that is not DDL.** Some of it lives in
  `OXICLOUD_JOBS_STARTUP` rather than `migrations/` — both thumbnail imports,
  repair mode, and §0b's `stored_bytes` backfill-on-read. Schema migrations are
  mandatory and run in green before verification; backfill jobs may run after
  promotion.
- **So the gate must not fail on backfillable state.** `stored_bytes` still
  `NULL`, a thumbnail not yet imported, a derived blob absent — these are
  regenerable, and treating them as findings would make every older-bundle
  restore fail for reasons that are not failures. The natural implementation is
  "fail on any finding", so the carve-out has to be explicit at wiring time:
  **`data_loss` findings block a promote; regenerable ones are reported and do
  not.**
- **Blobs are not migrated by `sqlx`.** An old bundle's blobs may be legacy
  whole-file or v1 where the current binary writes v3. They are readable —
  `blob_format_max` is the gate that guarantees it — and normalization is
  `backend_rotate` / `backend_rechunk` work, long after promotion. An old
  on-disk format must never block a promote.

### Promotion is a separate command

`restore` restores, migrates and verifies, then stops and prints how to
promote. `promote` performs the pivot — the config flip in § The pivot belongs
to the database half — and nothing before it mutates the live instance.

That split is what makes §7's exercise possible at all, and the reason it is a
split rather than a flag: a drill that took a different code path would prove
nothing about the path taken during an incident. The rehearsed sequence and the
incident sequence are the same sequence; an incident is the exercise plus one
more command, run by somebody who has watched it succeed every night.

It also puts the decision after the evidence. The green side can simply be
*kept* — verified, idle, costing disk — while an operator decides whether to
promote something they have already seen pass the gate.

---

## When integrity is checked — before AND after, for different reasons

Asked 2026-11-15. "Before or after the restore?" is the right question and the
answer is both, because the two check different things and only one of them can
prevent a disaster:

| | **pre-flight (before)** | **the gate (after)** |
|---|---|---|
| question | *can this bundle be restored at all?* | *is what I now have correct?* |
| subject | the bundle | the restored instance |
| cost | seconds — metadata only | a consistency sweep |
| side effects | none | n/a, it is already done |
| on failure | refuse to start | fail the restore, keep the old state |

**Pre-flight, in order, cheapest first:**

1. `manifest.json` parses and its `format` is understood.
2. `dump_sha256` matches the dump on disk — the dump is the one the manifest
   describes, and it is not truncated.
3. `pg_restore --list` parses the archive. §0 already requires this at creation;
   doing it again here costs milliseconds and catches rot in between.
4. `blob_copied_count` / `blob_bytes` match what is actually in `blobs/` — the
   bundle is not short. (Compare against the COPIED counts, not the referenced
   ones; see §2 on supersets.)
5. Version gates: `migration_head` not newer than the binary, `blob_format_max`
   readable by it.

**Why pre-flight is not optional for Mode A:** a destructive restore that
starts with a truncated dump destroys the live state and then cannot finish.
That is the worst outcome this tooling can produce, and it is exactly what
today's `restore.sh` risks — it drops and recreates the database before
`pg_restore` has proven it can read the archive. Blue/green (§3) removes the
sting, which is one more argument for it: nothing is destroyed, so a failure
mid-restore is survivable rather than terminal.

**The gate, after:** `blobs_consistency` + `backend_consistency`, failing the
restore on any finding — a restored database referencing a blob the backend
does not have is precisely what they already detect. Then, for the CI profile,
`expected.json` read back **through the product's own API** (§4).

**What deliberately does NOT happen at pre-flight: full plaintext
verification.** Decrypting, decompressing and hashing every blob in a
multi-terabyte bundle is hours, and it would make every restore wait for a
check whose failure mode (bit-rot in the backup store) does not depend on the
restore. That work belongs at rest, amortised — §6 — with the post-flight gate
covering the structural half and the plaintext half sampled if an operator
wants belt-and-braces.

**What each moment cannot catch**, stated because a checklist invites the
assumption that it is complete:

- creation-time verification cannot catch rot that happens *later*;
- the scrub cannot catch data that was already logically wrong when backed up —
  garbage in, garbage verified;
- the post-flight gate proves the pair is *coherent*, not that the content is
  *correct*: every row points at a blob that exists and hashes right, which is
  silent about whether a migration mangled the metadata. That is what
  `expected.json` is for, and it is the strongest argument for
  [open question 4](#open-questions) — generating it for DR bundles too, so an
  operator's restore is verified the way CI's is.

## §4 — CI fixture profile **PARTLY SHIPPED**

The profile, the scripts and the scenario exist — `tests/backup/backup.sh`,
`restore.sh`, `chain.sh`, `tempbook1.hurl` and `validate-tempbook1.hurl`, with
`playbook.vars` as the one source of truth for the names and passwords both
hurl files depend on. What is NOT done is the part that makes it a FIXTURE:
generating `tests/backup/playbook1/` and committing it, so a later binary
restores a bundle an earlier one wrote.

The expectations manifest sketched below is a later pass, deliberately. Writing
the assertions by hand first says which checks are worth generating — and what
each has to carry. `status` is the worked example: 404 and 403 are different
answers (no Read grant must not admit the resource exists), and a generated
check that only recorded "denied" would collapse them.

The fixture is created once per released version, committed, and restored by
every later version. CI iterates over **every** retained generation, so
upgrade-from-two-versions-back is covered and not just N−1.

### The playbook: seed, export, dry-run, import, verify

A fixture is not hand-assembled. One script drives the whole round trip, and
its output is the dataset — generate and verify in the same run, so a
generation created next release is comparable to the last.

1. **Seed through the public API**, never by SQL. Users (internal and
   external), groups, a personal drive and a shared one, a folder tree, files
   of every shape that matters — small, multi-chunk, two with identical content
   so dedup is exercised, one with a thumbnail, one on an encrypted drive — a
   link share and a role grant with an expiry, calendars with a VEVENT and a
   VTODO, an address book with contacts and a group, favourites, recent items,
   a trashed file, an app password.
2. **Export** — `enoiko backup --with-expectations`.
3. **Dry-run import** — and this needs no new flag, because `restore` already
   stops before promotion: restore into green, migrate, verify against
   `expected.json`, and assert it passes *without* promoting. Teardown.
4. **Real import** — the same restore, then `promote`, then re-assert through
   the live API against the same `expected.json`. Steps 3 and 4 differing by
   one command is the property §7 depends on; the playbook is what proves it
   holds.
5. **Retain** — the bundle becomes fixture generation N.

**The seed must leave no schema carrying user data empty.** A fixture that
never created a contact cannot catch a `carddav` migration breaking, and the
pass is indistinguishable from real coverage. So the playbook asserts, at seed
time, that every user-data table it is responsible for is non-empty — `auth`,
`storage`, `caldav`, `carddav`, `audio`, `faces`, `collab`, `notif` — and fails
loudly when a new schema arrives without being added here. That assertion is
the difference between a dataset and a reassuring one.

### The dataset is permanent, and that is the point

Each generation is committed once and **replayed by every later version of
Enoiko, forever**. The corpus only grows: `0.10`'s bundle is still restored by
`0.14`'s binary, so the suite answers "is Enoiko still able to read what it
wrote N releases ago" rather than only "does it round-trip today".

That makes it the standing guarantee against upgrade breakage, and it is why
every later decision in this plan has to keep old bundles readable — the
asymmetric version rule, the brand-free manifest keys, `blob_format_max` as a
gate, migrations running in green. Each exists so that this corpus never has to
be retired. A change that cannot restore a retained generation is a breaking
change, and the suite is where it is discovered rather than in an operator's
incident.

[Open question 3](#open-questions) — in-repo, LFS, or release assets — is
therefore about hosting, not about retention. Retention is decided: forever.

### `expected.json` is generated, never hand-written

The backup tool emits it at creation time by reading the instance **through the
same API the test will later use**. The expectations are therefore
true-by-construction when the fixture is made, and CI's only job is to assert
they are *still* true under a new binary. Creating a fixture generation becomes
`enoiko backup --with-expectations`, not maintaining JSON by hand.

### A committed fixture carries no live secrets

> **NOT YET IMPLEMENTED, and blocking the first fixture.** `--fixture` today
> changes only the dump FORMAT (plain instead of `-F c`). It excludes nothing.
> A bundle produced by it and committed to `tests/backup/playbook1` would
> publish `auth.sessions.refresh_token` — live bearer secrets — and every
> user's Argon2 hash into a public repository, permanently. The exclusion list
> below has to ship BEFORE the first generation is committed, not alongside
> it.

The DR profile keeps credential material on purpose (§ What IS in the bundle).
A fixture is the opposite case — it is committed to the repository and kept
forever — so it excludes `auth.sessions`, whose `refresh_token` values are live
bearer secrets, and its users exist with a documented test password rather than
a copied production hash. Everything `expected.json` asserts survives that: the
`authz` entries name subjects and resources, not credentials, and the harness
authenticates as a fixture user with the known password.

No encryption is involved or needed. The fixture profile's answer to secrets is
not to have any.

### Assert behaviour, not values, for anything we may intend to change

The live example is the ETag. `docs/plan/normalize-file-dates.md` deliberately
changes its formula, so pinning the exact string would fail *by design* and
teach everyone to ignore the suite. Assert instead that the ETag is stable
across two reads and that `If-None-Match` yields 304 — the mechanism, not the
value.

### Negative fixtures: every refusal has a bundle that triggers it

Everything above tests that a *good* bundle restores. None of it tests that a
*bad* one is refused, and a verifier that has never refused anything is
indistinguishable from no verifier at all. Worse, the failure is silent in the
direction that matters: an operator believes they hold a recoverable backup
because the checks said so.

So the suite carries deliberately damaged bundles, one per refusal path, and
each asserts **which** refusal fires — not merely that something failed. A
corruption that trips the wrong check is a bug: it means the diagnosis an
operator reads at 3am points at the wrong half of the bundle.

**Derived, not committed.** One good fixture plus a corruption function per
case — truncate the dump, flip a byte in a blob, unlink a blob, rewrite a
manifest field — so the corpus stays small and each case is self-describing.
Same rule as every other binary fixture here: ship the generator, not thirteen
damaged copies.

| what is damaged | must be caught by | verdict |
|---|---|---|
| dump truncated / a byte flipped | `dump_sha256` at pre-flight | refuse before touching anything |
| manifest absent, or not parseable | pre-flight | refuse, with a message, never a panic |
| `blob_copied_count` disagrees with the directory | pre-flight | refuse |
| a blob's bytes no longer hash to its name | §6 scrub, or the post-flight gate in deep mode | `blob_corrupted` → **blocks promote** |
| a blob the dump references is absent | post-flight gate | `blob_missing_from_backend`, `data_loss` → **blocks promote** |
| a blob nobody references is present | post-flight gate | `blob_orphaned` → reported, **must NOT block** |
| `migration_head` newer than the binary | version gate | refuse, naming the head |
| `product` is another fork's | product gate | refuse, naming the product |
| `blob_format_max` above what the binary reads | format gate | refuse, naming the format |
| encrypted bundle, key absent or wrong | verify | "key unavailable", never "corrupt" |
| `expected.json` disagrees with the manifest | pre-flight | refuse — a hand-edited fixture |
| backup interrupted mid-write | the manifest's own absence | refuse; see below |

Three of those rows are load-bearing beyond their own case:

- **The orphan row is the control.** A gate that refuses every damaged bundle
  passes a test suite of damaged bundles while being useless, exactly as a
  permission test where everyone is denied passes its refusal pin. An extra,
  unreferenced blob must restore *successfully* with a finding, or the
  `data_loss`-only carve-out from § Restoring an older bundle is not actually
  implemented.
- **"Key unavailable" is not "corrupt".** Those two diagnoses send an operator
  to opposite ends of the runbook — one is a config fix, the other means reach
  for an older generation. Conflating them is how a recoverable instance gets
  declared lost.
- **An interrupted backup must be refused, and that comes free if the manifest
  is written LAST.** A bundle whose manifest exists is by construction a
  bundle whose dump and blobs finished, so the manifest doubles as the
  completion marker and no separate sentinel file is needed. §1 therefore has
  to specify the write order, not just the fields.

**And the refusal must leave the live instance untouched.** Each case asserts
that too: the green side is discarded, nothing was promoted, production still
answers. That is the property that makes a failed restore a non-event rather
than a second incident, and it is only ever proven by trying.

### Tier the strictness

The real failure mode of golden tests is becoming a wall of false failures
somebody switches off:

| tier | meaning | examples |
|---|---|---|
| `strict` | byte-identical or fail | downloaded content hash, size, path, id, folder children |
| `behavioural` | the mechanism must work; the value may differ | ETag stability, conditional 304, thumbnail *present*, share token resolves, trash item restorable |
| `informational` | record drift, do not fail | search ranking, `storage_used_bytes` totals |

### Shape

```json
{
  "format": 1,
  "product": "enoiko",
  "product_version": "0.9.2",
  "migration_head": "20261103000004",

  "files": [{
    "id": "3f2a7c…", "path": "/Documents/report.pdf",
    "size": 184320, "sha256": "9c1e…",
    "mime": "application/pdf",
    "surfaces": ["rest", "webdav", "nextcloud"],
    "tier": "strict"
  }],

  "folders": [{
    "id": "b41d…", "path": "/Documents",
    "children": ["report.pdf", "notes.md", "photos"],
    "tier": "strict"
  }],

  "authz": [
    { "subject": "user:bob",   "op": "read",  "resource": "folder:b41d…", "expect": "allow" },
    { "subject": "user:carol", "op": "read",  "resource": "folder:b41d…", "expect": "deny", "status": 404 },
    { "subject": "user:bob",   "op": "write", "resource": "folder:b41d…", "expect": "deny", "status": 403 }
  ],

  "behavioural": [
    { "check": "etag_stable",          "file": "3f2a7c…" },
    { "check": "conditional_304",      "file": "3f2a7c…" },
    { "check": "thumbnail_present",    "file": "…", "size": "medium" },
    { "check": "share_token_resolves", "token": "…" },
    { "check": "trash_restorable",     "item": "…" }
  ],

  "informational": [
    { "check": "search_hit",  "query": "quarterly", "expect_file": "…" },
    { "check": "usage_bytes", "drive": "…", "value": 2847561 }
  ]
}
```

### Three details that decide whether this catches anything

**`sha256` is of the downloaded bytes, not the stored `blob_hash`.** They should
agree, but the point is to exercise the *serving* path. A blob can be
byte-perfect on disk while a migration broke the row pointing at it — verifying
the blob store directly would pass while the product is broken. This is the
same principle as the standing rule against bash that duplicates production
logic: exercise the real API.

**Hit every surface.** `/api/files/{id}/download`, native WebDAV GET by path,
and NC WebDAV by path are separate code paths; a migration can break one while
the other two pass. The `surfaces` array says which to check.

**The denials are the important half of `authz`.** A positive-only suite passes
if a regression makes everything world-readable — which is precisely the
regression worth catching. Assert the *status shape* too: 404 versus 403 is
load-bearing under the anti-enumeration rule, so a denial that starts returning
403 where it returned 404 is an information leak even though access is still
correctly refused.

Express the ops as capabilities (`read`, `write`, `share`) rather than role
names — `GrantRole` versus `DriveRole` naming could legitimately change and the
fixture should not break on a rename.

### A Vault drive can only be verified by its user

Decided 2026-11-15, ahead of any E2E work, because it constrains the schema
rather than the implementation. On a `Vault` drive the server never holds the
plaintext — v2 bodies are opaque by design — so `sha256` of "the downloaded
bytes" is unproducible by the backup tool and unassertable by CI. The only party
that can verify such content is the client that holds the key, i.e. the user.

So a fixture covering a Vault drive carries **behavioural** assertions only:
the bytes are stable across two reads, the size and id are unchanged, the
conditional request still 304s. Nothing in `strict` can apply to it. That is
not a gap to close later — it is what end-to-end encryption means, and a
fixture that claimed otherwise would be asserting the server had broken it.

### What this catches that nothing currently does

Several pending migrations carry exactly the risk "does old data survive", and
today that rests on reasoning:

- the **legacy whole-file blob paths** slated for removal next major — a fixture
  written by a version that used them is how you prove the removal is safe
- `backend_rechunk` and the thumbnail import migrations
- the **ETag change** in `normalize-file-dates.md` — a v0.9.2 fixture shows
  exactly which files a client would re-download
- dedup / ref-count migrations miscounting
- key rotation breaking old ciphertext

### Harness

Restore into a throwaway Postgres (`testcontainers` is already a dependency and
`tests/common/spawn-db.sh` exists), point a freshly built binary at the bundle's
blob directory, walk `expected.json`, assert. One harness, N fixtures — adding a
generation is data, not code.

---

## §5 — Retention **SHIPPED**

`backup_retention`, a recoverable job over the generations at the destination.
Registered only when `OXICLOUD_BACKUP_DESTINATION` is set, admin-triggered, and
READ-ONLY until asked: `Mutates::OnRepairOnly`, with the opt-in spelled
`repair` like every other job here rather than a bespoke `apply`.

| parameter | default | |
|---|---|---|
| `keep_count` | 7 | newest N, whatever their age |
| `keep_days` | 30 | everything newer than D, whatever the count |
| `repair` | false | actually delete |

`keep_count` and `keep_days` are a **union**, which is the whole policy in one
word. With age alone a quiet period empties the destination — three months
without a backup and nothing is left, when the last good generation is exactly
what three months of inattention calls for. With count alone, a burst of hourly
backups throws away last week. Each covers the other's failure mode.

### Three refusals, each of which outranks the policy

- **never the only generation.** A policy that empties the destination is a
  policy misconfigured, and the cost of obeying it is total.
- **never one a scrub flagged `data_loss`.** The broken generation is evidence:
  deleting the proof is how "we think it was corrupt" ends an incident review.
  Reported as `kept_as_evidence` so an operator sees the policy WOULD have
  taken it.
- **nothing at all, if the newest RETAINED generation does not verify.**
  Removing older copies while the newest is broken is the worst available order
  of operations, and the entire reason to keep N is that one of them is good.
  Verification is cheap — structure, set, dump checksum, no bytes — and a
  failure stops the deletion rather than following it.

A generation whose name will not parse as a date is also kept. Conservative on
purpose: deleting something nobody can date is worse than keeping clutter.

### No default cadence, for a sharper reason than the scrub's

This one DELETES. A cadence shipped by default would mean an operator who
merely configured a destination finds generations disappearing on a policy they
never chose. `repair=false` already makes a plain run read-only — but scheduled
AND read-only would train them to ignore its output, which is worse than asking
them to schedule it deliberately.

### Verified through the API, on three real generations

| run | stats | on disk |
|---|---|---|
| `keep_count=1` | `retained=1 removable=2 deleted=0 repair=false` | 3 — untouched |
| `keep_count=1&repair=true` | `deleted=2 logical_bytes=650202` | 1 (976K → 344K) |
| `keep_count=0&repair=true` on the last | `retained=1 removable=0` | 1 |

`logical_bytes` is named so because linked objects are counted whole while the
filesystem frees them only when the last generation holding them goes — an
upper bound on what `df` will show, said in the field name rather than left for
someone to discover from a number that did not move.

### What this means for the scrub — decided 2026-12-18: nothing scheduled

§6 shipped without a cadence because the interval must be shorter than the
retention window and that window did not exist. It exists now — but the answer
is **still no server-side cadence**: operators run `enoiko backup check --deep`
themselves, from cron, like `geoip update`.

The window is what tells them how often. With the defaults — 7 by count, 30
days by age — the oldest generation they can rely on is 30 days old, so a
**weekly** check leaves four chances to notice rot before the last clean copy
ages out. That number is now derivable, which is what §5 actually unblocked.

The cost of this choice is honest: a scrub nobody schedules is a scrub that
does not run, and the `backup_scrub` job's alert sinks only fire when something
triggers it. The operator guide therefore has to say "put this in cron" in the
same breath as "configure a destination" — a backup nobody verifies is a
hypothesis, and that is now explicitly the operator's hypothesis to test.

### Superseded design notes (kept for the reasoning)

## §5 — Retention (design, 2026-12-18)

### The premise this phase was written on is not true yet

"Keep N dumps against one shared blob store" assumes the generations share
their blobs. They do not. `copy_blobs` writes into the bundle's OWN
`blobs/<aa>/<hash>.blob`, so **every generation is a full copy** — measured, not
assumed: two bundles of one unchanged 344K instance occupy 688K at the
destination, with separate inodes for every object.

At the 10k-user target that is the whole problem. A 1 TB instance kept for 30
daily generations is 30 TB of destination, for one terabyte of distinct bytes.
So §5 is not "delete the old ones"; the storage question comes first and
retention follows from however it is answered.

### Three shapes, and what each costs

**A — a shared pool at the destination.** `<dest>/blobs/<aa>/<hash>.blob`
beside `<dest>/backup-<v>-<ts>/{manifest.json,dump.sql}`. A generation stops
being self-contained: restoring one needs the pool as well.

Reachability then needs the hash SET per generation, and the manifest has a
count and a sum — neither does set arithmetic. So it also needs a
`blobs.list` per generation (one hash per line: 6.4 MB at 100k blobs, 640 MB at
10M). Retention becomes union-of-retained-lists, then delete what is outside it
— production's ref-count shape, as the phase intended, with production's
failure modes too.

**B — hard links into a destination-level pool.** Each generation keeps its own
`blobs/` tree, but every object is a LINK to one inode. One copy of each
distinct object however many generations reference it; retention is `rm -rf`
on a generation and the filesystem reclaims when the last link goes.

No ref-count bookkeeping at all — the filesystem already does it, atomically,
and has for fifty years. A change inside `copy_one` (try `hard_link`, fall back
to a copy across filesystems), not a format change: no manifest field, no
layout change, no fixture change, and a generation stays restorable on its own.

**C — keep full copies, retain by deleting whole generations.** What exists
today plus a policy. Simplest; defensible for a small instance; indefensible at
the target.

### DECIDED 2026-12-18: B. A is rejected, differential is the future

Ed's call, and the reasoning is the one that matters: **A trades a problem the
filesystem already solves for a garbage collector we would have to write.** A
shared pool means orphan chunks, which means reachability bookkeeping, which is
the exact machinery `dual refcount divergence` and `manifest_refcount_mismatch`
exist in this repo to record going wrong. Energy is better spent on
differential backups than on a second GC.

**Shipped.** `copy_one` hard-links an unchanged object from the newest FINISHED
sibling generation and falls back to a copy when that fails — a different
filesystem, a destination without links, a racing writer, all answered the same
way. Measured: two generations of one unchanged instance went from 688K with
separate inodes to 660K sharing them, the second generation costing its dump
and nothing else.

Three properties worth stating because they are what the decision bought:

- **retention needs no ref-counting.** `rm -rf` on a generation frees space
  once the last link to an object is gone. The filesystem has counted links
  correctly for fifty years, and it does it atomically.
- **a generation stays independently restorable.** Nothing is centralised, so
  `restore` and the scrub are unchanged and a bundle copied elsewhere takes its
  bytes with it (`cp` follows links).
- **the link source is the previous GENERATION, never the live backend.**
  Linking a bundle to the live store would make them one inode, and damage to
  it would take the instance and its backup together — removing the only
  independence a local backup has. Sharing between generations is different:
  they are copies of one backup, and §6's scrub finds rot while an earlier
  generation survives.

**What it gives up:** a linked object inherits the previous generation's bytes.
If those rotted, the new generation rots with them, and the scrub reports both.
Copying afresh each time would catch it, at N times the space — the trade taken
deliberately, because thirty copies on one filesystem were never redundancy.
Real redundancy is a second DESTINATION.

**S3 — and a correction.** The thought that S3 might dedup
`backupX/blobs/aa/HASH` against `backupY/blobs/aa/HASH` does not hold: S3, GCS
and Azure Blob bill per key and none of them content-address, so identical
bytes under two keys are two billed objects. A remote destination therefore
keeps the N-times cost unless generations share ONE key, which is A's shape —
rejected above for its GC. When a remote destination lands, that trade gets
re-opened; it is not solved by the provider.

**Differential, where the energy goes instead.** Worth separating the halves:

- the BLOB half is already differential. Each generation is a full logical
  snapshot and only changed objects cost space, with no replay needed to
  restore one.
- the DATABASE half is a full dump every time, and that is what a real
  differential would address. `pg_dump` has no incremental mode; the Postgres
  answer is `pg_basebackup` plus WAL archiving (PITR), which is a different
  machine — continuous archiving, a replay target, an RPO in seconds rather
  than a day. It would change what a bundle IS, so it is its own phase, not an
  extension of this one.

### Superseded recommendation (kept for the reasoning)

B deletes the hardest part of this phase rather than implementing it. The
reachability question — which objects may go — is exactly what link counts
answer, and delegating it avoids the class of bug that `dual refcount
divergence` and `manifest_refcount_mismatch` are already in the repo to record.

**The honest cost, stated because it reads like a feature.** Full copies look
like redundancy: 30 generations, 30 independent sets of bytes, one rots and 29
remain. Hard links give that up — a corrupted object is corrupted for every
generation that links it.

That trade is right, because the redundancy was never real: **all 30 copies are
on one filesystem.** The disk that loses one loses them all, and the bit-rot
case is what §6's scrub exists to catch while an earlier clean generation
survives. Genuine redundancy is a SECOND DESTINATION — another disk, another
host, offsite — not thirty copies behind one controller. An operator who wants
independent copies should be told to add a destination, not to keep more
generations.

Where B does not reach: S3 and Azure have no hard link. Their analogue is a
shared prefix with server-side copy, which is A's shape — so A is not
discarded, it is deferred until a remote destination exists (§ Where the
destination lives: still local-only).

### Retention policy itself, once storage is answered

Whole generations, by age and count, never by blob. With B the policy is the
entire feature:

- keep the last N (count), and/or everything newer than D (age) — both, with
  the UNION retained, so a long quiet period cannot leave zero generations;
- never delete the only generation, whatever the policy says;
- never delete a generation a scrub has reported `data_loss` against without
  the operator saying so — the broken one is evidence;
- delete oldest-first, and verify the NEWER one before removing the older, so a
  failed verification stops the deletion rather than following it.

**CI fixtures are exempt**: retained indefinitely, deliberately small, and
committed to git rather than living at a destination.

### The coupling to §6, which is why this is next

`backup_scrub` ships with no default cadence, because §6's rule is that the
scrub interval must be shorter than the retention window or rot outlives every
clean generation. That window is this phase's output. Once a policy exists the
scrub can default to something defensible instead of staying admin-triggered.

### Open, pending review

- **Shape A, B or C** — recommendation above, not yet decided.
- **Does `backup create` take the policy, or a separate job?** A separate job
  can run on its own cadence and refuse to delete what a scrub flagged; folding
  it into the backup makes "the backup also deleted something" one operation an
  operator cannot stage.
- **Does retention need the write-but-not-delete credential split?** §2 argues
  the backup credential should not be able to delete, which means retention
  runs as a different principal. With B that principal needs `rm` on the
  destination, which is the same power. Unresolved.

---

## §6 — Scrub at rest **SHIPPED**

`backup_scrub`, a recoverable job over the bundles at the configured
destination. Registered only when `OXICLOUD_BACKUP_DESTINATION` is set, and
with **no default interval** — see § Cadence below, which is the one decision
this phase could not make alone.

Findings, named so a rotted BACKUP reads like a rotted live store:

| kind | severity |
|---|---|
| `bundle_blob_corrupted` | `data_loss` |
| `bundle_dump_corrupted` | `data_loss` |
| `bundle_unreadable` | `data_loss` |
| `bundle_incomplete` | `inconsistent` |
| `bundle_blob_count_mismatch` | `inconsistent` |

Verified against a live instance: a sound bundle reports `findings=0`; three
bytes appended to one object reports `findings=1`,
`severities={"data_loss": 1}`, and the finding names the bundle, the name the
object is filed under and what its bytes hash to NOW — which tells a one-bit
flip from a truncated read.

### What it reuses, and the one thing it does not reuse

The design said "`backend_consistency`, with the bundle's manifest standing in
for `storage.blobs`". What shipped reuses `BundleReader` — `preflight` for the
cheap half and `audit_objects` for the bytes — which is the same hasher
`enoiko backup check --deep` uses, so a bundle that fails the job fails the CLI
identically. It does NOT reuse `backend_consistency`'s walk: that one is built
around a merge-join of two live key sets, and a bundle has no second side to
join against. Sharing the HASHER was the part that mattered; sharing the walk
would have meant a registry adapter whose only job is to pretend a directory
is a backend.

`inspect()` returns findings as DATA, and the job records them. The decision
is the part worth testing — which kind, which severity, what detail — and
`JobStore` is a fifteen-method trait whose only role here is to be written to.
A double for it would be more code than the function and would test the double.

### Cadence — the operator's cron, not the scheduler

**Decided 2026-12-18: no server-side cadence.** `enoiko backup check --deep` is
the path, run from cron by whoever owns the destination — the same shape as
`geoip update`, which this codebase already refuses to do on its own.

`backup_scrub` stays registered and admin-triggerable: it is the same checks
with findings, severities and alert sinks attached, which a CLI run prints to
a terminal nobody is watching. Trigger it when something looks wrong, or
schedule it deliberately through `OXICLOUD_JOBS_SCHEDULED` — but nothing here
decides that for an operator.

Interval guidance, since §5 now makes it derivable: shorter than the retention
window. With the defaults (7 by count, 30 days by age) a weekly check gives
four chances to catch rot before the last clean generation ages out.

### Earlier framing (kept for the reasoning)

§6's rule stands: **the scrub interval must be shorter than the retention
window**, or rot outlives every clean generation. With 30 daily bundles and a
60-day scrub, a blob that rots on day 1 is found after the last good copy has
been deleted.

That number depends on a retention policy §5 has not built. A default here
would look like a decision rather than a guess, so the job is admin-triggered
until §5 lands; an operator can set a cadence through `OXICLOUD_JOBS_SCHEDULED`
meanwhile. **This is the coupling that makes §5 and §6 one decision**, and it
is now the main reason to do §5 next.

### Follow-ups

- **The cursor is a bundle name, not an offset within one.** A paused run
  resumes at the next un-scrubbed bundle. Finer would mean trusting a partial
  audit, and a bundle is the unit an operator acts on — but a single bundle
  larger than one run's patience has no answer yet.
- **`pg_restore --list` is not wired.** The dump's SHA-256 is checked; proving
  a custom-format archive PARSES is a second signal and still open.
  `backup_scrub_service::dump_parse_checkable` records which formats could
  carry it, so the gap is greppable.
- ~~**It needs the key.**~~ **Wrong as written, corrected 2026-12-18.** A
  bundle's objects are PLAINTEXT even when the source backend is encrypted:
  `EncryptedBlobBackend::local_blob_path` returns `None`, so `copy_blobs` reads
  through `get_blob_stream`, which decrypts. The scrub needs no key. Only a
  bundle encrypted by an operator tool (`age`, `restic` — whose own tool
  scrubs it) or a future `BundleEncryption` other than `None` would.
- **It is not a `*_consistency` job on purpose.** `ConsistencyBatch` enrols
  every job whose name ends that way, and the batch is for the live pair on a
  weekly cadence; enrolling a full-corpus read would quietly turn the weekly
  batch into one.

---

## §6 (original design, kept for the reasoning) — Scrub at rest

The check nobody builds, and the one that decides whether a backup is real:
re-verify a bundle *without restoring it*, so rot is found while an earlier
clean generation is still retained.

**It is not a new check.** The bit-rot verification already ships:

| job | subject | what it catches | needs a live DB? |
|---|---|---|---|
| `blobs_consistency` | the database alone | DB-side reference integrity — ref-counts, rows pointing nowhere | **yes** |
| `backend_consistency` | DB ↔ backend key sets, merge-joined | `blob_orphaned` (bytes nobody references), `blob_missing_from_backend` (`data_loss` — a row whose bytes are gone) | **yes** |
| `backend_consistency ?deep=true` | the same pairs, bytes read back | `blob_corrupted` — "the key exists on both sides but the bytes behind it no longer hash to it. Silent bit-rot" — and `blob_unreadable` | **yes** |

Deep mode is opt-in because it costs a full read of every blob, and it already
carries cursor paging, cancel polling and resume. A scrub must not grow a
second hasher.

**What is missing is the subject, not the check.** All three jobs operate on a
live pair: `storage.blobs` on one side, a backend enumeration on the other. A
bundle at rest has no database — it has a dump *file* and a blob directory, and
restoring the dump to obtain a registry side is the post-flight gate, not a
scrub.

The manifest is the missing registry side. `backend_consistency`'s deep walk
notes that "the only DB input is the hash", and a manifest listing the bundle's
blob names supplies exactly that. So §6 is:

> `backend_consistency`, with the bundle's manifest standing in for
> `storage.blobs` and the bundle's blob directory as the backend.

New code is a manifest-backed registry source plus a schedule — not a service.
It inherits the finding kinds (a rotted backup reports `blob_corrupted` with the
same severity and shape as a rotted live store), the paging, the resume and the
alert sinks.

Two boundaries of that shape:

- **`blobs_consistency` stays out.** A bundle's ref-counts live inside the dump;
  verifying them means restoring it, which is the gate's job.
- **The dump needs its own check**, not being content-addressed: `dump_sha256`
  from the manifest plus `pg_restore --list` to prove the archive parses. Both
  are cheap and belong in the same pass.

**The scrub interval must be shorter than the retention window**, or rot can
outlive every good copy: with 30 daily bundles and a 60-day scrub, a blob that
rots on day 1 is discovered after the last clean generation has already been
deleted. That coupling makes §5 and §6 one decision rather than two, and it is
the reason §6 exists as a phase instead of a bullet under "future work".

Needs the key (§ Three properties), so a scrub runs where the key lives. A
backup host holding only ciphertext can participate only if the manifest
carries stored-form digests — [open question 5](#open-questions) again, now
with a second reason to answer yes.

---

## §7 — The restore exercise **SHIPPED (without sample reads)**

`backup_exercise`: restore a real bundle into a throwaway database, verify it,
tear it down. Registered when `OXICLOUD_BACKUP_DESTINATION` is set,
admin-triggered, `Mutates::Never` — it creates and drops a database of its own
and touches neither the live database nor the live backend.

| parameter | default | |
|---|---|---|
| `generation` | `newest` | or `oldest`, per decision 4 |
| `keep` | false | leave the restored database for inspection |

It calls the same `RestoreService` an operator calls, which already stops before
promotion, so an incident is the exercise plus one command — run by someone who
has watched the first four steps succeed. Decision 1 (runs where the bundle and
key already are) is satisfied by being a job on that host rather than CI.

### Verified against real bundles

| run | result |
|---|---|
| `generation=newest` | `ok`, `referenced_blobs=6`, `database_dropped=true` |
| `generation=oldest` | `ok`, same |
| oldest with its `dump.sql` tampered | `err`: "dump checksum mismatch", and a `exercise_restore_failed` / **`data_loss`** finding in `jobs.run_findings` |

That finding is the point. A bundle that will not restore is a backup that does
not exist, whatever the scrub says about its bytes — and because it is a
finding, the alert sinks carry it without new code.

Teardown drops the scratch database on success and KEEPS it on failure: the
green side that would not verify is the evidence, and an operator cannot
examine what the job already deleted. A failure at PRE-FLIGHT creates no
database at all, which the message now says correctly — it claimed one was
"left in place for inspection" at first, which was untrue for exactly the case
the test exercised.

### What it does NOT do: sample reads

Decision 3 — read N files back through the real API and compare against the
manifest — is **not implemented**. The gate proves every row points at a blob
that exists and hashes correctly; it is silent on whether a migration mangled
the metadata, and only reads through the API prove *correct* rather than merely
*coherent*.

It needs a server booted against the restored pair, which a job cannot do.
`tests/backup/chain.sh` is that test for the synthetic scenario — seed, back
up, wipe, restore, then 20 assertions through the API including content hashes
— so the shape exists and the gap is the SUBJECT: it runs against a fixture,
not against the operator's own bundle. Closing it means a harness that boots an
instance, which is an operator-run exercise rather than a scheduled job.

### Cadence: still the operator's

§7 asks for shallow nightly and deep weekly or monthly. Shipped with NO default
interval, like the scrub and retention: decision 1 says it runs where the
bundle and the key are, and whether that host can afford a nightly
`pg_restore` of the whole database is a judgement nobody but the operator can
make. `OXICLOUD_JOBS_SCHEDULED` is how, and the description says what.

### Still open from §7's own list

- **Deep mode.** The table distinguishes shallow (`pg_restore`, migrations, key
  comparison) from deep (`backend_consistency ?deep=true` re-reading every
  blob). What shipped is shallow; deep against a restored pair needs the
  bundle's blobs mounted read-only as a backend, which is the one piece of §7's
  cost model not yet built.
- **Run-stopped alerting** (decision 5: an exercise that did NOT run must page
  as loudly as one that failed). The shape exists — `job_run_stalled` and the
  sinks from `gap_unreachable_backend_sends_no_alert` — but nothing yet asserts
  that a silent exercise is noticed.

---

## §7 — The restore exercise (original design)

*Exercice de restauration*: a scheduled, unpromoted restore of a real bundle,
so the first time anyone runs the recovery path is not during the incident it
exists for.

### The gap it closes

Nothing else ever restores the current bundle. The three checks around it each
prove something narrower:

| check | proves | subject | when |
|---|---|---|---|
| §4 fixtures | an older bundle survives a newer binary | synthetic, tiny, committed | every PR |
| §6 scrub | the stored bytes are intact | the real bundle | scheduled |
| §3 gate | this restore produced a coherent pair | whatever was restored | on demand only |

The scrub reads hashes; it never runs `pg_restore`. So the failure modes it
cannot see are exactly the ones that matter on the worst day:

- **`pg_restore` failing partway on something environmental** — a missing
  extension (`pg_trgm`, `ltree`), an absent role, a collation-version mismatch
  between the dumping and the restoring PostgreSQL.
- **Migrations not applying** on top of the restored schema, which is §3's
  older-bundle path and is otherwise exercised only against the synthetic
  fixtures.
- **A hole the scrub is structurally blind to.** It verifies the blobs that are
  *in* the bundle and says nothing about a blob the dump *references* and the
  copy missed. Every present blob hashes correctly, the scrub is green, the
  restore fails. This is what makes `blob_referenced_count` vs
  `blob_copied_count` (§1) load-bearing, and the exercise is what proves they
  agree.

### It is the restore path, minus the promote

Not a mode, not a flag, and deliberately not a second implementation: the
exercise runs `restore`, which already stops before promotion (§ Promotion is a
separate command), and then tears the green side down instead of promoting it.

```
restore  →  migrate  →  verify  →  ┬─ promote    (recovery)
                                   └─ teardown   (exercise)
```

An incident is therefore the exercise plus one command, run by someone who has
watched the first four steps succeed every night. A drill on its own code path
proves nothing about the path taken for real — the same reason `backup.sh` is
being deleted in §0 rather than kept alongside.

It carries no risk to the live instance because nothing is mutated before a
promote that never comes, and its only extra code is teardown: drop the
throwaway database, release the read-only blob mount. Nothing to roll back.

### Cost: read the blobs, do not copy them

The restored instance points at the bundle's existing blob set **read-only**,
so an exercise costs a `pg_restore` plus a consistency sweep — not a second
copy of the content.

That keeps two cadences affordable:

| | what it runs | cadence |
|---|---|---|
| shallow | `pg_restore`, migrations, key-set comparison | nightly |
| deep | the above plus `backend_consistency ?deep=true` re-reading every blob | weekly or monthly |

### Five decisions

1. **It runs where the bundle and the key already are.** Not in CI: giving CI
   read access to a DR bundle gives it every user's metadata and credential
   hashes, which is the classification established in § What IS in the bundle.
   Same host as §6's scrub, same credentials, same alert sinks.
2. **Shallow nightly, deep on a longer cycle**, per the table above.
3. **Sample reads are what make it an exercise rather than a coherence check.**
   The gate proves every row points at a blob that exists and hashes correctly;
   it is silent on whether a migration mangled the metadata. Reading N files
   back through the real API and comparing against the manifest's digests is
   what proves *correct* rather than merely *coherent*. Bias the sample
   deliberately: one chunked file, one on an encrypted drive, one with a
   thumbnail, the rest random.
4. **Exercise the oldest retained bundle too, not only the newest.** Newest
   nightly catches "today's backup is broken". But the generation an operator
   reaches for after unnoticed corruption is the *oldest*, and it is the one
   whose format has had the longest to drift from the current binary. Oldest
   weekly costs little and proves the most.
5. **An exercise that did not run pages as loudly as one that failed.** Silence
   is how every scheduled verification dies. The run-stopped alerting from
   `gap_unreachable_backend_sends_no_alert` already has the shape.

### Why it is worth building before compression or E2E

§4 proves non-breaking upgrades for synthetic fixtures of a few KB. The
exercise proves them for the operator's own data against the current binary,
nightly — which is the assurance the whole plan exists to provide before the
stored form starts changing underneath it.

---

## The operator guide is a deliverable, not a follow-up

**`docs/guide/backup-and-restore.md`**, linked from `docs/guide/index.md`. The
audience is the operator, not the implementor: the design reasoning stays in
this plan and the mechanism in `docs/architecture/`, while the guide tells
somebody what to type when the instance is down and they have not read either.

A backup feature whose operator documentation is missing is not a shipped
backup feature — nobody recovers from a design document. So each phase lands
its own slice of the guide, in the same PR, the way a regression lands with its
pin.

What it covers, in the order an operator meets it:

1. **Configure a destination** — the backend-locator form, the free-space
   check, and the restricted credential that cannot delete.
2. **Take one** — the three doors (schedule, admin trigger, `enoiko backup`),
   and which to use when.
3. **What is in a bundle and what is NOT.** The loudest section on the page:
   the KEK and the config are *not* in it, and a bundle without them is
   landfill. § Not in the bundle is correct but reads as reference; here it
   needs to read as a warning.
4. **Verify one** — `verify`, what it proves, and that it needs the key.
4b. **Put `enoiko backup check --deep` in cron**, in the same breath as step 1.
   Decided 2026-12-18: Enoiko schedules no scrub of its own, so this step IS
   the scrub — and a destination configured without it is a backup nobody
   verifies, which is a hypothesis rather than a backup. How often: more often
   than the retention window (§5), which with the default policy means weekly.
   Say what a failure looks like — non-zero exit, the object named and both
   hashes printed — and that `backup_scrub` is the same checks with the alert
   sinks attached, for operators who would rather be paged than read cron
   mail.
5. **Restore** — the four steps, where it stops, what `promote` does, and when
   to pass `--revoke-sessions`.
6. **Set up the exercise (§7)** — cadence, what a failed run looks like, and
   that a run which did not happen alerts too.
7. **Recover one deleted thing** — today the honest answer is the PIVOT:
   restore, verify, switch `DATABASE_URL`, restart, and accept losing writes
   since the bundle. Say that cost plainly. Mode B (recovering one document
   without the pivot) is an open case, so the runbook must not imply a path
   that does not exist.

One testable property to keep it honest: **every operator-visible refusal in
the code appears here with what to do about it.** The version refusal, the
foreign-`product` refusal, a `data_loss` finding blocking a promote versus a
regenerable one that does not, a destination with insufficient space. An error
message an operator cannot look up is a support ticket by construction.

---

## Incremental — which half, and for which profile

"Can backups be incremental?" has a different answer for each half, and the
split happens to land well.

**Blobs: incremental for free.** Names are hashes, so "skip if exists" is the
entire algorithm — no diffing, no comparison against the previous manifest. The
second backup of a mostly-unchanged instance copies almost nothing.

**The SQL dump: always full — and that is fine.** Because file content lives in
blobs, the database is *metadata only*. The part that would normally make a full
backup expensive is exactly the part that is already incremental, so the hybrid
is naturally balanced: full metadata, incremental content.

Making the database half incremental is possible but not worth it here:

- **WAL archiving** is the correct mechanism, but it is PITR — a different
  feature, requiring `archive_mode`, and a WAL stream is not a portable bundle.
- **Logical deltas** ("rows where `updated_at` > the last window") look tempting
  because `updated_at` already marks every row touch, but deletes leave no row
  to select, so it needs tombstones, and restore then depends on replaying
  deltas in FK-safe order. Too much correctness risk for a backup path.

### Incremental applies to the DR profile only

A consequence worth stating before somebody optimises the wrong profile: an
incremental bundle is **not self-contained**. Bundle N depends on blobs copied
during bundles 1…N−1 into the same shared store. For disaster recovery that is
exactly right — one blob target, many dumps, which is also what makes §5's
retention cheap.

CI fixtures are the opposite: each one must stand alone, because it is committed
and restored in isolation. So the **fixture profile is deliberately full**, on
both halves. Chaining fixtures would create a dependency graph inside the
repository, where a missing ancestor silently breaks a test years later.

## Future — volume snapshots

Noted as a likely addition rather than an alternative, because the two compose
better than they compete.

**Not available as a way out of anything in this plan.** It needs chunk-manifest
versioning completed first and is a substantial piece of work in its own right,
so the grace condition in §2 has to hold on its own merits — a long window is
answered by a longer grace, or by a run that fails its referenced-versus-copied
check, never by "take a snapshot instead".

**What snapshots do better.** An atomic snapshot of the database volume and the
blob directory together (same ZFS/LVM pool, or a consistent multi-volume EBS
snapshot) is genuinely point-in-time: the §2 ordering dance and the
`backend_reclaim` interlock are simply unnecessary on that path. ZFS/LVM
snapshots are also incremental on *both* halves (`zfs send -i` ships block
deltas), which is strictly better than full-dump-plus-incremental-blobs.

**What snapshots cannot do.** They are tied to the storage layer and the host:
not portable across deployment shapes (local → S3), not committable as a CI
fixture, no manifest, no logical assertions, and restore is all-or-nothing at
the volume level rather than selective.

**The composition.** Where snapshots are available, the best arrangement is to
use a snapshot as the *source* of a bundle — snapshot for atomicity, then mount
it read-only and produce the dump and blob copy from it. That yields a
guaranteed-consistent bundle with no interlock at all, while keeping the bundle
portable. Under that arrangement §2's dump-then-blobs ordering becomes the
fallback for deployments without snapshot capability, not the only strategy.

| | bundle from live | bundle from snapshot | raw snapshot |
|---|---|---|---|
| consistency | ordering + reclaim interlock | atomic, free | atomic, free |
| incremental | blobs only | blobs only | both halves |
| portable | yes | yes | no |
| CI fixture | yes | yes | no |
| selective restore | possible | possible | no |

So the manifest carries a `source` field (`live` or `snapshot`) from §1 onward.
It costs nothing now and avoids a format bump later — which matters more than
usual here, because old fixtures must stay readable by definition.

## What IS in the bundle — and who encrypts it

A DR bundle carries **credential material**, deliberately: `auth.users`
(password hashes), `auth.app_passwords` (hashes + scope sets),
`auth.device_codes`, and `auth.sessions` (refresh tokens). Decided 2026-11-15
after weighing the alternative, because the alternative is worse than it reads:

**Omitting credentials is not "users recover their passwords".** App passwords
are device credentials, so dropping them means every synced desktop and mobile
client in the fleet is reconfigured by hand after a restore — on a file-sync
product, a larger outage than the one being recovered from. Password recovery
also needs working mail, which is exactly what a real incident does not
guarantee. Federated users would be fine; local-password users would be locked
out of the instance just restored.

**So the bundle is sensitive, and it already was.** It contains every file name,
path, share, group and email address regardless of credentials; the hashes
worsen a leak by a modest margin rather than changing the artifact's
classification. The proportionate control is therefore the destination, not a
new crypto layer in this codebase: encryption at rest (SSE-KMS, LUKS, ZFS) plus
the restricted, delete-less credential from § Operational surface.

**Provided the server setup stays out of it, which is the inverse of the same
rule.** A stolen bundle is then in exactly the position of a stolen database:
`opaque_envelope` without the OPRF key cannot be evaluated, so not one password
guess can be tested — see § Not in the bundle and
[Cryptographic Posture](/architecture/cryptographic-posture) § "If the database
is stolen". That is what keeps "a modest margin" true. Put
`OXICLOUD_AUTH_OPAQUE_SERVER_SETUP` in the bundle and the margin is no longer
modest: the same artifact becomes an offline dictionary attack against every
user, bounded only by Argon2id.

### Encryption is the operator's to add

OxiCloud does not encrypt bundles. A bundle is a directory with a manifest, so
`age`, `gpg`, `restic`, `borg` and provider-side SSE all wrap one without this
project knowing. Building envelope encryption in would add a **second** artifact
whose loss makes the backup worthless — on top of the blob KEK that § Not in the
bundle already says must be backed up separately — for a feature whose whole
purpose is recoverability.

What "not preventing it" requires of the design, and the one seam it breaks:

| | server-managed | operator-managed |
|---|---|---|
| who writes the bundle | scheduled `backup` job | `enoiko backup` from their cron / pipeline |
| who protects it | destination encryption at rest | their archiver (`age`, `restic`, …) |
| who scrubs it (§6) | **we do** — plaintext bundle at a destination we can read | **their tool does** — `restic check`, `borg check` |

Those are the two supported arrangements, and the failure mode is the hybrid:
a scheduled job writing bundles that an operator then encrypts **in place**
leaves §6 unable to read them, so the scrub silently verifies nothing. Operator
encryption and the built-in scrub are alternatives, not layers — and the
manifest's digests are what let their archiver's verify mean something.

**The asymmetric design stays recorded, with a trigger rather than a date.**
Where the destination is not yours to trust — someone else's S3, a partner's
NAS — application-level encryption is the right answer, and public-key is the
right shape: the server encrypts unattended with the public half and never
holds a decryption key, while restore supplies the private half at the CLI.
That is the case to build it for; destination-side encryption covers everything
before it.

### Restoring sessions resurrects them

A consequence worth an explicit flag rather than a surprise. Refresh tokens are
DPoP-bound through `cnf.jkt` to keys the clients still hold, so restoring
`auth.sessions` keeps every client working across a restore — which is the
point. It also brings back a session that was **revoked** between the backup
and the incident, and an app password whose scopes were **narrowed** afterwards
returns with the wider set.

So `restore --revoke-sessions`: off by default, for seamless DR; on when the
incident being recovered from is a compromise rather than a disk. The operator's
call, not ours, because only they know which of the two it is.

## Not in the bundle

State this loudly, in the operator docs as well as here. A bundle that silently
omits something required for recovery is false comfort of the most expensive
kind.

- **Encryption keys.** If `EncryptedBlobBackend` is in use — and `backend_rotate`
  implies key rotation exists — the copied blobs are ciphertext and worthless
  without the KEK. The manifest records *which* key; the key itself must be
  backed up separately, by a different mechanism, with different access control.
- **Configuration and environment**, which hold the key reference — and, for a
  second and independent reason, `OXICLOUD_AUTH_OPAQUE_SERVER_SETUP`. That
  value is OPAQUE's OPRF key, and its absence from the database is what makes a
  stolen dump *unusable* for password cracking: without it an attacker cannot
  evaluate the OPRF, so they cannot test a single password guess. A bundle
  carrying both the dump and the server setup re-enables an offline dictionary
  attack against every user, bounded only by Argon2id. Keeping them apart is
  the guarantee; see
  [Cryptographic Posture](/architecture/cryptographic-posture) § "If the
  database is stolen".
- **Point-in-time recovery.** This produces a crash-consistent snapshot pair, not
  PITR. PITR needs WAL archiving and is a different feature — named here so
  nobody assumes otherwise.

---

## Rejected alternatives

- **`pg_dump` + `rsync`, documented as a runbook.** This is effectively today's
  state. It has no manifest, so nothing detects a mismatched pair; no ordering
  guarantee, so the dump can reference missing blobs; and no verification, so a
  bad backup is indistinguishable from a good one until needed.
- **Taking the instance read-only for the window.** Removes the ordering problem
  outright, but deferred deletion already removes it at no availability cost.
  Rejected as the DEFAULT, not as a capability: `migration_readonly` exists and
  is audited, and §2 names the two cases where reaching for it is reasonable —
  a stored-form digest that must be stable across an in-place rewrite, and the
  snapshot-source path, where the quiescent moment is a snapshot rather than a
  whole copy window.
- **Logical export (a JSON/tar of files via the API).** Portable and
  version-independent, but loses ids, grants, ref-counts, trash state and
  sharing — so it cannot test whether *this* data survives an upgrade, only
  whether bytes can be re-imported.

---

## Open questions

1. ~~**Reclaim interlock or grace period?**~~ **CLOSED 2026-12-15 — grace
   period**, and the question turned out to be two. Deleters get the grace
   window (pausing them retains strictly more garbage for the same duration);
   rewriters get a declared `BackendBytes` lock, because a wrong manifest
   defeats the gates while retained garbage is only a nuisance. See § Deleters
   get the grace period and § Job locks are declared.
2. **Does the CI fixture carry its own Postgres version expectation?** A dump
   taken under PG 16 restoring into PG 13 is its own failure mode, separate from
   the migration head.
3. ~~**Where do fixture bundles live?**~~ **CLOSED 2026-12-16 — in-repo, at
   `tests/backup/playbook1`** (Ed), with a directory per generation beside it.
   In-repo is viable precisely because the fixture profile is "a few KB,
   deliberately minimal": the clone grows by kilobytes per release, and no LFS
   or fetched release asset adds a moving part to CI.

   Numbered rather than versioned, with `product_version` inside each
   manifest, so "which release wrote this" is read from the bundle rather than
   inferred from a directory name that can drift.
4. **Should `expected.json` be generated for the DR profile too?** It costs
   little and would make every operator backup self-verifying on restore, not
   just the CI ones.
5. ~~**Does the manifest carry a digest of each blob's STORED form?**~~
   **CLOSED 2026-12-18 — no per-blob digest; one ADDITIVE checksum over the
   referenced hashes.** `blob_hash_sum`: the 256-bit sum of every referenced
   blob hash, modulo 2^256.

   The question's original motivation was keyless bit-rot detection on a
   ciphertext-only backup host. That motivation turned out to be **weak**: a
   bundle's objects are PLAINTEXT even when the source backend is encrypted at
   rest, because `EncryptedBlobBackend::local_blob_path` returns `None` and
   `copy_blobs` therefore reads through `get_blob_stream`, which decrypts. The
   scrub needs no key today; only a future `BundleEncryption` other than `None`
   would change that.

   What answered it instead was a different gap, found while writing §6: the
   scrub verifies the **count** of referenced blobs (`blob_count >=
   blob_referenced_count`), not the **set**. A bundle where one chunk is
   referenced twice while another is absent has matching totals and a broken
   reference graph, and nothing at rest notices.

   **It has a name.** This is *MSet-Add-Hash* (Clarke et al., 2003) with the
   identity as the inner hash — the elements are already BLAKE3 digests, so
   hashing them again buys nothing. Worth knowing so nobody re-derives the
   analysis, and so the one real weakness below is read as "known trade-off"
   rather than "oversight".

   | | order-invariant | keeps duplicates | streaming | size | adversary-resistant |
   |---|---|---|---|---|---|
   | **sum mod 2^256** | yes | yes | yes, O(1) | 32 B | **no** |
   | XOR | yes | **no — cancels** | yes | 32 B | no |
   | Merkle root over the sorted list | yes, after sorting | yes | **no** | 32 B | yes |
   | keyed `sum BLAKE3(key \|\| h)` | yes | yes | yes | 32 B | yes, with a secret |

   Order-invariance is the property that decides it, and it is not a
   convenience: `copy_blobs` pages by hash and a verifier walks 256 shard
   directories, so NEITHER side produces a sorted sequence. A Merkle root would
   mean buffering every hash or holding a tree, to buy resistance against an
   attacker who can rewrite the manifest beside the objects anyway.

   An UNKEYED inner hash would not add resistance either — an attacker able to
   choose content can compute that hash too. Only a secret or a signature
   would, and signing the archive is the operator's job, deliberately not ours.

   **Addition, not XOR, and not a Merkle root.**

   - XOR is the obvious order-independent aggregate and is wrong here: it
     CANCELS duplicates, so the same hash twice vanishes — blinding exactly the
     double-reference case this is for.
   - Modular addition keeps multiplicity (`2 x h`), needs no ordering, and is
     **incremental**: `copy_blobs` accumulates as it streams. A Merkle root
     would need the hashes sorted — millions of them — or a tree held in
     memory.
   - 32 bytes in the manifest, against ~320 MB for per-blob digests at 10M
     blobs.

   **It is a checksum, not a commitment.** An additive aggregate is not
   collision-resistant against a deliberate attacker: a different multiset with
   the same sum can be constructed. That is acceptable because the threat model
   here is bit-rot and an interrupted copy, and anyone able to rewrite the
   objects can rewrite the manifest beside them. Stated so nobody later mistakes
   it for tamper-evidence — that is what signing the manifest would be for, and
   it is not this.

   **It names nothing.** A mismatch says the set differs, not which element —
   which costs little, because the scrub reads the directory and can diff it
   against the dump's references once it knows they disagree.

   The field is **optional**: a bundle written before this lands has no sum, and
   absent means "set not verifiable" rather than "set broken". That keeps older
   bundles restorable, which is the property `playbook1` exists to test.

   **The rejected alternative: parse the dump.** A plain dump contains
   `COPY storage.chunk_manifests (file_hash, chunk_hashes, …)`, so the
   referenced hashes could be read straight out of it with no new field at all.
   Rejected 2026-12-18, for three reasons in increasing order of weight:

   - it is pg_dump's text format, not ours — array quoting, `\N`, escaping —
     and the column ORDER comes from the table definition, so any migration
     that adds a column shifts every field index;
   - it works only for the CI fixture. A DR dump is `pg_dump -F c`, binary with
     no `COPY` text to read, so the check would exist exactly where it matters
     least;
   - it couples the scrub to the database schema at parse level, which is the
     coupling the manifest exists to remove. § The manifest is what makes it a
     bundle: without it you have two artifacts and a hope — and a reader that
     has to understand `storage.chunk_manifests` to check a bundle has the hope
     back.
6. ~~**Does selective recovery (Mode B) ship as a tool, or as a runbook?**~~
   **A tool, if built — DEFERRED 2026-12-18.** Mode B is an open case; the
   pivot delivers recoverable data. Original wording follows.

   The
   blob half is trivial and the temp-schema pivot is mechanical, but ref-count
   accounting, grant context, path collisions and chunk manifests all have to
   be right or the recovery quietly corrupts something. A documented runbook
   plus `restore --into-schema` (which does the `pg_restore` and stops) is
   honest and shippable early; a `oxicloud restore --path /Documents/x --at
   <bundle>` is the product answer and needs every bullet in § What makes Mode
   B harder answered first.

## Decisions taken 2026-11-15

Recorded here so the reasoning survives the diff, and because three of them
constrain the §1 format — which must be right first time, since old fixtures
have to stay readable by definition.

| # | decision |
|---|---|
| Verification needs the key | And the verifier reads it from the same `OXICLOUD_*` env / TOML config the server uses. `oxicloud backup verify` is therefore a key-holding operation; § Three properties no longer claims otherwise. |
| `blob_bytes` is the stored total | With `blob_logical_bytes` beside it. Ambiguity resolved before the format exists rather than after. |
| `blob_format_max` in the manifest | A second, independent gate next to `migration_head`. Blob readability is not a schema question. |
| `product` + `product_version`, not `<brand>_version` (2026-12-15) | A renamed KEY is undetectable — absent reads as corrupt. A renamed value reads back plainly and needs no format bump. `product` also gates foreign bundles, since fork lineages make `migration_head` incomparable. No `pg_restore --create`, or an old bundle resurrects the old database name. |
| `stored_bytes` lands now (§0b) | Pulled forward from the compression plan; additive, no format implications. |
| Vault drives are behavioural-only in `expected.json` | The server cannot verify what it cannot read; only the user can. |
| DR bundles keep credentials; fixtures keep none | Omitting them turns a restore into a fleet-wide device reconfiguration. A fixture is committed forever, so it excludes `auth.sessions` and uses a documented test password. |
| Enoiko does not encrypt bundles — operators may | A bundle is a directory; `age` / `restic` / SSE wrap one without us. Building it in would add a second artifact whose loss makes the backup worthless. Operator encryption and §6's scrub are alternatives, not layers. |
| `restore --revoke-sessions`, default off | Restoring sessions keeps clients working (DPoP-bound to keys they still hold) but resurrects revoked ones. Only the operator knows whether the incident was a disk or a compromise. |
| Promotion is its own command (2026-12-15) | `restore` restores, migrates, verifies and stops. The irreversible step is never implicit in "I ran restore", and the decision lands after the evidence rather than before it. |
| Migrations run in green, before verification (2026-12-15) | Verifying first would promote a database whose migrations were never shown to apply. A failure in green costs nothing: no promote, bundle unmutated, retry available. |
| The gate blocks on `data_loss` findings only (2026-12-15) | Regenerable state — `stored_bytes` NULL, a thumbnail not yet imported — would otherwise fail every older-bundle restore for reasons that are not failures. |
| §7 is `restore` minus the promote (2026-12-15) | A drill on its own code path proves nothing about the real one. Same four steps, teardown instead of promotion, blobs read-only so it costs no second copy. |
| `docs/guide/backup-and-restore.md`, per phase (2026-12-15) | Operator-facing, not implementor-facing, so it belongs in `guide/` rather than `architecture/`. Nobody recovers from a design document, and every operator-visible refusal must be lookup-able. |
| One playbook seeds, exports, dry-runs, imports and verifies (2026-12-15) | Generate and verify in one run, so each generation is comparable to the last. The dry run needs no flag — `restore` already stops before `promote`, and steps 3 and 4 differing by one command is the property §7 rests on. |
| The dataset is retained FOREVER (2026-12-15) | Every generation is replayed by every later version, so the suite answers "can Enoiko still read what it wrote N releases ago". Question 3 is about hosting, not retention. A change that cannot restore a retained generation is a breaking change. |
| Negative fixtures, one per refusal path (2026-12-15) | A verifier that has never refused anything is indistinguishable from no verifier, and the failure is silent in the worst direction. Derived from one good bundle by a corruption function, each asserting WHICH refusal fires — plus the orphan case that must not refuse, which is the control. |
| The manifest is written LAST (2026-12-15) | It then doubles as the completion marker: a bundle with a manifest is one whose dump and blobs finished, so an interrupted backup is refused with no separate sentinel. §1 specifies write order, not only fields. |
| Grace period for deleters, declared lock for rewriters (2026-12-15) | Closes question 1. Pausing reclaim retains strictly MORE garbage than the window for the same duration, so it loses on its own axis. Rewriters are excluded instead, because a wrong manifest defeats the gates while retained garbage is a nuisance. |
| `JobHandler::locks()` has NO default (2026-12-15) | Unlike `is_recoverable()` and `description()` beside it. A default means a job added in two years silently takes no lock and corrupts a manifest — exactly the failure being prevented. `&[]` is a fine answer; not answering is not. |
| A lock is held through pause, released on end or cancel (2026-12-15) | It records "this work is incomplete", not "this work is executing": a half-rotated backend is no safer for the rotate having stopped. Safe because the one holder that could wedge the system cannot pause — see below. |
| A backup cannot pause; pausing cancels it (2026-12-15) | Removes the unbounded-hold hazard at the root. Costs little: the dump is not resumable anyway and the copy is content-addressed, so a restart re-walks at skip-if-present speed. A paused backup's window is blown regardless. |
| Blocked-on-lock is a reported outcome (2026-12-15) | A scheduled backup that quietly did not run is the failure nobody notices until an incident. Same rule as §7: a run that did not happen alerts as loudly as one that failed. |
| The backup takes its own hold (2026-12-16) | `try_acquire(Backup)` / `release`, one pair at one site, as `backend_migration` already does. The framework-acquire layer was built and reverted: it touches every job's dispatch and interacts with pause/resume/decline/timeout/cancel for a consumer that did not exist yet. |
| `dedup_gc` needs no handling (2026-12-16) | Verified: it never unlinks — it deletes the row and queues the hash, and `backend_reclaim` (deferred) does the unlinking. Even `?force=true` removes no bytes. Its effect on a bundle self-corrects: restored `pending_actions` lets reclaim finish, and anything else is a `blob_orphaned` finding, never `data_loss`. |
| `job_run_stalled` after 4h paused (2026-12-15) | `notify_run_error` already fires once when a run pauses; nothing fires on day three. Longer than any transient worth waiting out, shorter than a night — so a rotate paused at 03:00 is reported before it has blocked two backup windows. Severity escalates with the lock held; the watchdog itself declares `&[]`. |
