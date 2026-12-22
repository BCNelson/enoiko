# Upgrade safety: prove an existing instance survives a new binary

**Status: IMPLEMENTED** — all four phases shipped, green in CI on 2026-12-20
(PR #61). Successor to `docs/plan/backup-and-restore.md`, whose §4 left the
expectations manifest (`expected.json`) open; this plan builds it for a
different subject.

This document stays as the reference for how the suite is designed and why each
assertion is the shape it is. Work that touches the fixtures, the checker or
either harness should cross-check against it before diverging — in particular
§ Which ETags may be pinned, § Nothing time-dependent goes in the fixture, and
§ Re-recording.

Ciphered backup bundles are **out of scope here** and deliberately deferred:
`BackupService::encryption()` returns `None` unconditionally, so a bundle taken
from an encrypted instance holds plaintext. That contradicts
`backup-and-restore.md` §88 and is a backup feature, not an upgrade-test gap —
see [§ What this plan does not cover](#what-this-plan-does-not-cover).

**What exists now**, across two fixtures and five scenarios:

| | |
|---|---|
| `fixture1-plain` | 2 drives, 5 folders, 6 files, 14 objects, 3.0 MB |
| `fixture2-encrypted` | the same scenario, OXCPT-encrypted under a committed throwaway key |
| recorded per fixture | 15 grants, 3 groups, 6 collections, 2 public links, 66 authz probes, 9 behavioural checks, a 10-detector deep sweep |
| coverage | all five `grant_role` values, all three subject types (`user`, `group`, `token`), six resource kinds, both denial shapes (403 and 404) |
| the red half | 7 damage cases, each of which must be caught **and named correctly** |
| scenarios | `fixtures`, `plain`, `encrypted`, `no-key`, `red` |

The same file ETag is proven identical across REST, WebDAV and NextCloud for
every DAV-addressable file; a multi-chunk file (8 chunks) exercises manifest
reassembly; and `fixture2-encrypted` is the first time anything in this project
has booted a server against an encrypted backend.

## Why

An operator asks one question before every upgrade: *will the new binary still
serve the data the old one wrote?* Nothing in the suite answers it.

Every existing test seeds its own data with the binary under test, seconds
earlier. That cannot catch a migration that rewrites a column, a formula change
that moves every ETag, a grant expansion that quietly widens access, or a
storage-format change that makes old objects unreadable.

The near-miss is already in the tree.
`migrations/20261103000006_files_content_modified_at.sql` adds its column
*without* `DEFAULT NOW()`, then backfills, and its header says why: the obvious
spelling would have made every pre-existing file read "modified at upgrade
time" and **changed every file's ETag at once**, invalidating every client's
cache on contact. That migration got it right. Nothing in CI would have noticed
if it had not.

## What a fixture is — and is not

A fixture is a **server pair**: a dump of the instance database plus a verbatim
copy of its `OXICLOUD_STORAGE_PATH`.

It is **not** a backup bundle, and that distinction is the whole design:

| | bundle (`tests/backup/playbook1/`) | upgrade fixture |
|---|---|---|
| objects | plaintext, `blobs/<aa>/<hash>.blob` | the real tree: `.blobs/<aa>/<hash>.blob`, OXCPT-framed when encrypted |
| how it is used | **re-imported** through `import_blobs` | **mounted as-is**; the new binary reads the old bytes |
| an encrypted instance | cannot represent one — `copy_one` finds no `local_blob_path` and falls through to the decrypting `get_blob_stream`, so a bundle is always plaintext | is the point of fixture 2 |
| question answered | does an old bundle restore? | does an existing deployment survive an upgrade? |

Re-importing normalises exactly what an upgrade test must confront, so the
backup fixture cannot stand in for this one.

```
tests/upgrade/
  run.sh                       scenario runner (mirrors tests/backup/run.sh)
  capture.sh                   record a fixture
  seed.hurl                    the scenario (its own, NOT shared with tempbook1.hurl)
  tamper.sh                    the red half — damage a SCRATCH copy, expect failure
  fixture1-plain/
    db.sql                     pg_dump -F p  (plain: reviewable diffs)
    storage/                   verbatim OXICLOUD_STORAGE_PATH
    expected.json              recorded expectations
    fixture.vars               users, passwords, lookup names
    README.md
  fixture2-encrypted/
    …same… + key.b64           test-only AES-256-GCM key, documented throwaway
```

## Decisions

1. **A JSON manifest plus a Rust checker, not Hurl.** Hurl has no loops — only
   `--repeat`, with no per-iteration binding — so *"for each of N files, assert
   its hash"* and *"nothing appeared or disappeared"* cannot be expressed in it
   at all. Confirmed across all 164 `.hurl` files in the repo: none iterates.
   Hurl stays for *seeding*, which is sequential and per-case.
2. **Fixtures are recorded with the current binary.** Value accrues at the next
   upgrade. Recording one from an old release tag is additive and deferred
   (§ Open).
3. **Two fixtures: plaintext and encrypted.** Encryption at rest has *zero*
   server-level coverage today — no suite boots a server with an encrypted
   backend — so this is where the gap is widest.
4. **Credentials are included**, unlike `playbook1`, whose `record.sh` greps
   them out. An upgrade that invalidates app passwords locks out every DAV
   client and nothing else would notice. It is also what makes the WebDAV and
   NextCloud surfaces reachable, since they authenticate with Basic auth.

## The checker: `tests/tools/upgrade-check/`

It follows `src/bin/rt-hurl-helper.rs` in *role* — a Rust program does what
Hurl cannot, and emits JSON the shell asserts over — but **not** in packaging.
The existing helper bins live in `src/bin/` behind
`required-features = ["test_utils"]`, which links the whole ~250k-line lib; the
standing recommendation is to extract them to workspace members.

`upgrade-check` should be that from the start, because it needs **nothing** from
the lib: it speaks HTTP (`reqwest`), parses its own manifest (`serde`), and
hashes downloads (`sha2`). A separate workspace member compiles in seconds
instead of adding a full server link to every CI run.

It must not reuse `File::compute_etag` or any other production formula. The
whole point is to compare a *recorded string* against a *served string*;
recomputing it from the same code the server uses would make the assertion
tautological and silently pass the exact regression it exists to catch.

```
upgrade-check record --base-url U --users fixture.vars --out expected.json
upgrade-check verify --base-url U --users fixture.vars --expect expected.json [--report r.json]
```

**The anti-drift property is the design.** Both modes call one `collect()`
returning one `Observation`. `record` serialises it; `verify` collects a fresh
one and **diffs** it against the loaded one. `verify` never re-implements the
walk, so expectations and reality cannot drift apart — which is the failure
mode that produced several bugs while building the backup suite, every one of
them a hand-written expectation that no longer described the code.

```
collect(&Clients) -> Observation
record:  write(collect())
verify:  diff(collect(), load()) -> Report{strict, authz, behavioural, informational}
```

Exit non-zero on any `strict` or `authz` difference. `informational`
differences are printed and never fail. Human output by default; `--report`
writes JSON.

### `expected.json`

The schema is already designed in `docs/plan/backup-and-restore.md` § "the
expectations manifest", including the three details that decide whether it
catches anything — hash the *downloaded* bytes rather than the stored
`blob_hash`, hit every surface, and treat the denials as the important half.
**That design is reused, not restated.** Four deltas:

- **Keyed by `id`, asserting `path`.** Ids survive a dump and restore, so an id
  change and a rename are different findings. The diff is a set comparison over
  ids: an extra id is **appeared**, a missing id is **disappeared**, both strict
  failures. `tests/load/compare.mjs` already does this for metrics (reporting a
  baseline entry absent from a run as `MISSING`) and is the only precedent in
  the repo for iterating a committed expectations file.
- **`surfaces` is checked as cross-surface ETag equality.** REST
  `GET /api/files/{id}`, native `PROPFIND /webdav/<path>` (`d:getetag`), and
  `PROPFIND /remote.php/dav/files/<user>/<path>` (`d:getetag` **and**
  `oc-etag`) must all equal each other *and* the recorded value. All three read
  `FileDto::etag` (`webdav_adapter.rs:940`,
  `nextcloud/webdav_handler.rs:569`), so a divergence is a real regression.
  `tests/api/webdav_etag_cross_check.hurl` pins REST↔WebDAV *within a single
  run*; this pins it across the upgrade boundary and adds the NextCloud surface.
- **`authz` names capabilities, not roles** — `read`/`write`/`share`/`delete`/
  `manage`. A `GrantRole`/`DriveRole` rename is legitimate and must not break a
  fixture; this is already the stated rule in the backup plan.
- **Tiering follows ETag provenance** (below), recorded per entry.

### Which ETags may be pinned

| ETag | formula | tier |
|---|---|---|
| **file** | `blob_hash[..16]-content_modified_at_epoch` (`domain/entities/file.rs:388`) | **strict** — pure stored data |
| **folder** (DAV, `GET /api/folders/{id}`) | `id[..16]-tree_modified_at_epoch` (`domain/entities/folder.rs:404`) | **strict, but only with the dirty queue drained** |
| folder row in `/api/folders/{id}/resources` | bare UUID (`folder_handler.rs:725`) | informational — trivially stable, and inconsistent with the row above |
| listing envelope header | `DefaultHasher` over a tuple (`dtos/cursor.rs:222`) | **never pinned** — std does not guarantee `SipHash-1-3` stability across Rust versions, so a toolchain bump moves every one of them with no data change |
| thumbnail / preview | attached blob hash, else `thumb-{hash}-{size}-{fmt}` | behavioural — flips when derived blobs are re-attached |
| theme CSS, avatar | `blake3` of the asset | never pinned |

The folder caveat is load-bearing. `tree_etag_flush_service.rs` drains
`storage.tree_etag_dirty` every 500 ms and its own doc notes that the first
flush after startup drains any leftovers, bumping `tree_modified_at` to
`GREATEST(NOW(), tree_modified_at + 1s)`. **Capture must therefore wait for
`SELECT count(*) FROM storage.tree_etag_dirty` to reach 0 before snapshotting**,
or folder ETags move on the next boot for no reason at all.

### Where this plan contradicts backup-and-restore.md, deliberately

That page says *"assert behaviour, not values"* for ETags, because
`docs/plan/normalize-file-dates.md` intends to change the formula and a pinned
value would fail by design.

That is right for a **restore** test, where the fixture is old and the formula
may legitimately have moved since it was written. It is wrong here: for an
**upgrade** test a formula change *is* the finding, because it means every
client revalidates its entire cache on contact with the new release. So this
suite pins the value, and an intentional change is handled by re-recording with
the reason in the commit message.

Both pages must say so. Adding the cross-reference to
`backup-and-restore.md` § "Assert behaviour, not values" is part of the work,
not a follow-up — a plan that quietly disagrees with its neighbour leaves the
next reader to discover the disagreement by being bitten by it.

## Let the product audit itself

Before the checker asserts anything from outside, the instance audits itself:

```
POST /api/admin/jobs/consistency_batch/trigger?deep=true
```

This is worth more than every per-file assertion above it, and it is already
the shape `tests/backup/validate-tempbook1.hurl` ends with, so it is a
transplant rather than new work. It fans out to nine detectors (blobs,
manifests, files, folders, drives, drive_policies, list, backend, satellites),
and `deep=true` makes `backend_consistency` **re-stream every object and
recompute BLAKE3** against the hash its row is keyed by.

What it catches that nothing else here can:

- **Right bytes under the wrong name.** A per-file `sha256` of a download
  proves the served bytes match what was recorded; it cannot prove the row
  points at the right object. Deep mode can.
- **Refcount divergence.** `storage.blobs` refcounts and the chunk-manifest
  registry are two registries an upgrade can desynchronise while every file
  still serves correctly — until a GC run deletes a referenced object.
- **A real end-to-end proof for the encrypted fixture.** Deep mode decrypts
  every object through the production path, which is a stronger statement about
  encryption at rest than anything in the tree today.

Three rules, each learned the hard way:

- **Assert `per_check.<name>.extra.finding_count == 0`, never
  `outcome == "ok"`** — a detector that records findings still reports ok.
- **Assert `per_check.* count == 9`** as a forcing function: adding a detector
  must fail this suite until someone decides what it should say about an
  upgraded instance.
- **Whole-database counters are legitimate here, and only here.** The standing
  rule for the shared integration database is never to assert on a value
  derived from every row, because every sibling test's fixtures are in it. An
  upgrade run owns a scratch database holding exactly one fixture, so
  `failures == 0` over everything is a true statement about the subject.

Order matters: this runs **after** the startup jobs have finished and before
`verify`. A detector sweeping storage while `thumb_derived_import` is still
writing reports a `manifest_refcount_mismatch` that is an artifact of the race
— that exact spurious finding is why `tests/backup/lib.sh` pins
`OXICLOUD_JOBS_STARTUP=""`. Here we wait for the jobs instead of disabling them.

## AuthZ coverage — what makes the claim meaningful

Two properties of the engine set the shape:

- **Nothing authorization-relevant is materialised.** There are zero
  materialised views in `migrations/`; every answer is computed per request from
  `storage.role_grants` by `PgAclEngine::check_inner`. That is the entire risk
  surface — a change to `Role::expand()`, to the ltree cascade query, or to
  group expansion silently changes answers with every row untouched.
- **The engine's Moka caches have a 30 s TTL.** An assertion made too soon
  after a write measures the cache, not the data. An upgrade run boots a cold
  process, so this is satisfied by construction — but `capture.sh` must not
  assert immediately after seeding grants.

Prioritised for the fixture:

- **Roles:** one grant of each of the five — `viewer`, `commenter`,
  `contributor`, `editor`, `owner`. Commenter and Contributor are
  server-side-only today, which makes them exactly what moves unnoticed.
- **Resource types:** all six — `folder`, `file`, `drive`, `calendar`,
  `address_book`, `playlist`. The last three have no drive and no cascade;
  their Owner is an explicitly seeded grant.
- **Subject types:** `user`, `group`, `token`; plus a nested group (≥2 hops),
  and a grant on the virtual `Internal` group that an internal user sees and an
  external user must not — the Rust path adds `INTERNAL_GROUP_ID` and the SQL
  path `storage.caller_group_ids` does not, an asymmetry an upgrade could move.
- **Inheritance:** a grant on an ancestor folder asserted on a grandchild
  folder *and* a grandchild file (the ltree `@>` cascade), plus a file whose
  only path is that cascade, under a drive where the caller has no drive role.
- **Drive floor:** a drive Owner deleting a deep file with no per-resource
  grant; a drive Viewer with folder Editor writing successfully (the floor is a
  floor, not a ceiling); a `read_only: true` drive where even the Owner's
  `Manage` is denied.
- **Denial shapes — the important half:** 403 when Read is granted, **404 when
  it is not** (anti-enumeration), and a non-existent id indistinguishable from
  the latter. A positive-only suite passes if a regression makes everything
  world-readable, which is precisely the regression worth catching.
- **Shares:** no-password, password, `max_downloads` partially consumed and
  exhausted (403 "Download limit reached"). Not expiry — see below.
- **Scopes:** an admin whose app password lacks `Scope::Admin` must still be
  refused the admin surface.

### Nothing time-dependent goes in the fixture

Every grant in the fixture is permanent (`expires_at IS NULL`), and no share
carries an expiry. A dated row in a committed fixture is a time bomb: once the
fixture ages past the date, an `allow` becomes a `deny` and the suite fails for
a reason that is not a regression. Grant and share expiry are therefore **not
covered here** and remain the API suite's responsibility, where a test can
create a row relative to now.

The same reasoning reaches further than grants, and this is the part that will
bite later: **device codes and app-password idle expiry are time bombs too.**
An app password in a committed fixture is idle by definition, so a credential
check asserting "this app password still authenticates" goes red months from
now for a correct reason. The credential checks must therefore prove only that
a credential *authenticates*, with idle expiry disabled for the fixture run —
likely a test-config knob rather than a date in the fixture. That knob does not
exist yet; it becomes real in phase 2, and may be a small product change.

## Fixture capture — `tests/upgrade/capture.sh`

1. `spawn-db.sh`; boot the binary on a scratch storage root.
2. Seed via `tests/upgrade/seed.hurl` — **its own scenario**, not a shared one.
   `playbook1` deliberately uses the same scenario its chain validates, so
   growing `tests/backup/tempbook1.hurl` to cover upgrade cases would force a
   re-record of a committed bundle every time this suite gained a case. Two
   seeds that overlap a little is the cheaper trade than coupling two fixtures
   that answer different questions.
3. Create credentials: app passwords (one per scope shape) and a device code.
4. **Quiesce:** wait for `storage.tree_etag_dirty` to drain and for the startup
   jobs to report complete.
5. `upgrade-check record` → `expected.json`, whose header also records
   `server_version_num` and the Postgres major version the dump came from
   (§ The Postgres version is part of the fixture).
6. Stop the server. `pg_dump -F p` → `db.sql`; copy the storage tree, excluding
   `.dedup_temp/` (transient staging).
7. Flatten into `tests/upgrade/<fixture>/`, as `tests/backup/record.sh` does — a
   path carrying a version churns every reference on re-record and makes the
   diff read as a full rewrite.

No credential sweep, unlike `record.sh`: here the credentials are *wanted*. The
README must say so loudly, and the passwords must be documented constants no
operator would reuse — the `tests/backup/playbook.vars` precedent.

## The Postgres version is part of the fixture

`expected.json`'s header records `server_version_num` and the major version of
the Postgres the dump was taken from. A run compares it to the server it is
loading into and **refuses on a major-version mismatch**, naming both, with an
explicit environment variable to override for whoever is deliberately testing a
cross-version load.

Without it the suite cannot say what it proved anything against. A dump taken
from 13 and loaded into 16 may succeed, may fail on a changed default, or may
succeed while behaving differently — and a green run that does not record which
of those happened is not evidence. The refusal is the point: a cross-version
load is a legitimate thing to test, but it must be *chosen*, not discovered
afterwards from a confusing failure.

This answers `docs/plan/backup-and-restore.md`'s open question 2 for **this
suite only**. The bundle manifest has no such field, so the question stays open
there, and a bundle restored onto a different major version is still unpinned —
a follow-up on that page, not something closed by this one.

## Credentials in `tests/` are declared, not hidden

The fixture commits working credentials on purpose (§ Decisions 4), so the
repository should say so rather than leave a future scanner to discover it.
`.github/secret_scanning.yml`:

```yaml
paths-ignore:
  - "tests/**"
```

Four things this does **not** do, each easy to get wrong:

- **No scanner is configured in this repo today** — no `secret_scanning.yml`,
  no gitleaks, no trufflehog in any workflow. Nothing is objecting; this is
  pre-emptive.
- GitHub secret scanning matches **known provider patterns**. An Enoiko app
  password is not one, so it would most likely never fire at all —
  `tests/backup/playbook1/dump.sql` already commits Argon2 hashes and user rows
  without complaint.
- `paths-ignore` suppresses **alerts**, not **push protection**. A push blocked
  by protection still needs a bypass reason at push time. This file is a
  declaration of intent, not a guarantee.
- A third-party scanner reads its own config, not this one. Adding gitleaks
  later means adding its allowlist too.

Fixture credentials should also be *shaped* to read as fixtures — a documented
constant prefix rather than a string indistinguishable from a live secret.

## Fixture replay — what a run does

1. `srv_guard_db` — refuse any database URL lacking `oxicloud_test`, refuse
   port 5432.
2. **Check the Postgres major version** against the one recorded at capture,
   and refuse a mismatch (§ below). Then create a scratch database and load
   `db.sql` with `psql --single-transaction --set ON_ERROR_STOP=1`.
3. **Copy** `storage/` to a scratch root. The committed fixture is never
   mounted directly: the server would mutate it, and a test that edits its own
   fixture proves nothing twice.
4. Boot the current binary against the pair. Migrations run here.
5. **Let the startup jobs run.** `tests/backup/lib.sh` pins
   `OXICLOUD_JOBS_STARTUP=""` for quiescence, but here those jobs *are* the
   upgrade path — `thumb_derived_import`, `thumb_attached_import`,
   `transcode_import`, `backend_rechunk`, all with `repair=true`, which exist
   precisely to migrate the legacy `.thumbnails/` and `.transcoded/` layouts.
   Boot with the defaults and poll the jobs API until each reports a finished
   run.

   **Those legacy paths are out of scope, and that is a real gap.** A fixture
   recorded by the current binary contains no legacy `.thumbnails/`,
   no `.transcoded/` and no pre-CDC whole-file blobs, so these jobs run as
   no-ops and the migration code they exist for is never exercised. Written
   down because an unwritten gap gets mistaken for coverage: the suite proves
   the startup jobs *run clean*, not that they *migrate correctly*.
6. Run the deep consistency sweep; require zero findings.
7. `upgrade-check verify`.

## The encrypted fixture

Written encrypted in the first place, since a bundle cannot be:

- a second entry in `OXICLOUD_STORAGE_ENTRIES` with
  `OXICLOUD_STORAGE_enc_BACKEND=local`, its own `_ROOT_DIR` (**must differ** —
  `entry_identity()` refuses two entries resolving to one physical location),
  and `_ENCRYPTION_KEY=aes-256-gcm:<base64 of 32 bytes>` from the committed
  `key.b64`;
- made active before seeding via `enoiko storage select enc`, passing
  `OXICLOUD_CONFIG` — the `--config` flag is parsed after subcommand dispatch,
  so `enoiko --config X storage …` dies with "Unknown argument";
- capture asserts the tree really is encrypted: objects begin with `OXCPT` and
  bytes 7..15 carry the expected `key_fp` (`sha256(key)[..8]`), the assertion
  `restore_service.rs`'s `an_import_into_an_encrypted_backend_round_trips`
  already makes;
- the runner exports the entry's variables before launch. `dotenvy` does not
  override already-exported environment, so `tests/common/server.env` stays
  untouched.

**Plus one negative scenario, `no-key`.** Boot fixture 2 with the key removed.
Today that **succeeds**: a missing key is not a configuration error, so the
instance comes up, writes new objects as plaintext-v1, and fails old reads
per-blob at `read_v1`. That is the most dangerous upgrade misconfiguration
available and nothing tests it. The scenario asserts the failure is *loud* —
reads fail and say why.

It pins **today's** behaviour, deliberately. Making a missing key refuse to
boot is what the fail-fast-on-broken-config rule argues for, but that is a
product change belonging with the rest of config validation, filed separately —
not smuggled in through a test suite that would then be asserting a behaviour
nobody reviewed as a change.

## Suite wiring

- `tests/upgrade/run.sh`, scenarios `ALL=(fixtures plain encrypted no-key red)`,
  mirroring `tests/backup/run.sh`: the database-free checks run first so a
  fixture damaged in git never reads as a code regression. `fixtures` validates
  structure, parses `expected.json`, and re-hashes committed objects against
  the names they are filed under.
- `just test-upgrade [scenario]`, appended to `pre-pull-request` after
  `test-backup`.
- **Port 8091** — 8086 is the dev sandbox, 8087 the API suite, 8089 backup,
  8090 bundled-binary.

### CI

`.github/workflows/ci.yml` has no job for this — **and none for `test-backup`
either**. Both suites currently run only in `pre-pull-request`, which means
they run when a maintainer remembers to run them. A fixture whose whole purpose
is to be exercised on every change is worth little if nothing exercises it, so
both jobs land together:

```yaml
  upgrade-test:
    name: Upgrade safety
    needs: build
    if: github.event_name == 'pull_request'
    timeout-minutes: 30
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: actions/download-artifact@v8
        with: { name: enoiko-release, path: target/release/ }
      - name: Set execute bit on pre-built binary
        run: chmod +x target/release/enoiko
      - name: Run upgrade-safety suite
        run: bash tests/upgrade/run.sh
        env:
          BUILD_TARGET: release
```

Five details that matter:

- **`needs: build`, reusing the `enoiko-release` artifact**, exactly as
  `api-test` and `bundled-binary-test` do. The suite must never rebuild the
  server — that is the whole reason the artifact exists.
- **`runs-on: ubuntu-latest`**, not the `ubuntu-22.04` pin `api-test` carries.
  That pin exists solely for Orange-OpenSource's prebuilt hurl `.deb` and its
  `libxml2` ABI; this suite needs no hurl at run time (only `capture.sh` does,
  and capture is not a CI step), so it must not inherit a pin whose reason does
  not apply.
- **Add both jobs to `all-tests`'s `needs:`** — the aggregator is the gate, and
  a job absent from it is a job whose failure nobody is required to look at.
- **Gate on `needs.changes.outputs.backend`**, which already covers `src/**`,
  `Cargo.toml` and `tests/**`, so a fixture edit triggers it. A skipped
  path-filtered job passes the aggregator deliberately.
- **`fixtures` runs first and needs no database**, so a fixture damaged in git
  fails in seconds and is never misdiagnosed as a restore or migration
  regression. Postgres comes from `tests/common/spawn-db.sh` as it does for the
  other suites.

The backup job is the same shape, running `bash tests/backup/run.sh`. Adding it
is in scope here because the two suites share the extracted harness: wiring one
and not the other would leave the shared code half-covered.

### Shared harness, extracted rather than copied

`backup_boot`, `backup_stop`, `backup_guard_db`, `backup_guard_server_env`,
`backup_rm_scratch` and `run_cli` now serve two suites, and the no-duplication
rule applies to the second callsite. Move them to
`tests/common/server_harness.sh` and `tests/common/scratch_guard.sh` as `srv_*`,
leaving `tests/backup/{lib,guard}.sh` sourcing those and defining the `backup_*`
names as one-line wrappers. That removes the duplication while keeping a
just-shipped suite's text stable. `guard-test.sh` moves with the guard it tests.

## The red half — proving the checker fails

A checker that has never failed is indistinguishable from no checker.
`tamper.sh` damages a **scratch** copy, one case per failure mode, each
asserting *which* finding fires — modelled on the backup suite's negative
fixtures ("ship the generator, not thirteen damaged copies") and on
`guard-test.sh`:

| damage | must be reported as |
|---|---|
| flip a byte in one object | strict content mismatch, naming that file |
| swap two objects' filenames | `backend_consistency` deep: hash mismatch. This case exists *only* to prove the sweep really re-hashes, since both files still serve 200 with plausible bytes |
| decrement a blob refcount | `blobs_consistency`: `refcount_mismatch` |
| delete one `role_grants` row | an `authz` allow that became a deny |
| rename a file (same id) | path mismatch under an unchanged id |
| insert a new file | **appeared** |
| delete a file row | **disappeared** |
| bump `content_modified_at` | file ETag mismatch |
| remove the encryption key | encrypted reads fail loudly |

All deletion goes through `srv_rm_scratch` — the allowlisted path that exists
because a cleanup step once computed `rm -rf /tmp`.

## Phases

1. **Harness, checker, plaintext fixture.** Extract the shared harness; write
   `upgrade-check` with the strict inventory (files including the three-surface
   ETag cross-check, folders, drives) **and the deep consistency sweep**, which
   is a transplant and the highest value per line here; `capture.sh`;
   `fixture1-plain`; `run.sh` with `fixtures`/`plain`/`red`; the red half.
   **CI lands here, not at the end** — including the missing `test-backup` job
   — because a fixture nothing exercises guards nothing.
   **SHIPPED.**
2. **AuthZ, shares, credentials.** The matrix above, app passwords and a device
   code, the 403-versus-404 denial shapes. **SHIPPED**, including the two cases
   that were outstanding — an app password lacking `Scope::Admin` and a
   password-protected link — both of which turned out to be about the SCOPE
   axis rather than the grant axis, and so invisible to the matrix:

   - a grant answers "may this caller act on THIS resource", a scope answers
     "may this KIND of caller reach this surface at all". An upgrade can
     preserve every `role_grants` row and still widen every credential ever
     minted. Probed with an app password because scopes are fixed at MINT, so
     the admin who mints `oxicloud:files:ro` is refused the admin surface
     *through that credential* while remaining an admin by session — the one
     thing in this fixture that can express "allowed to the account, denied to
     the credential". The endpoint pair is read off the published policy
     (`admin:ro` on `GET /api/admin/users`, `files:ro` on
     `GET /api/files/{id}`), not guessed.
   - public links were recorded **nowhere**: the seed made one "so
     `storage.shares` is populated" and nothing read it back, so a migration
     could have dropped every share row with the suite green. A link is also
     the one grant-like thing no `AuthzCase` reaches, being a token rather
     than a subject.

   `max_downloads` was dropped by decision (2026-12-19) as not worth the
   fixture weight.
3. **The encrypted fixture** and the `no-key` negative. **SHIPPED**, and it
   grew two product changes: `ErrorKind::StorageKeyUnavailable` and a
   boot-time key probe (both below).
4. **Behavioural and informational tiers.** **SHIPPED**, and smaller than
   planned because two of the five candidates were already covered elsewhere.

   Both CI jobs have now run and passed — `Upgrade safety` and
   `Backup & restore chain`, `ci.yml:1483` and `:1408`, green on PRs #91, #92
   and #93. § Open carried "neither CI job has ever run" until 2026-12-22,
   along with two items this section had already recorded as shipped, dropped
   or renamed; a plan that states a result in one section and a draft's
   to-do list in another teaches the next reader to trust neither.

   Nine checks are recorded. What they are, and why each exists rather than
   being implied by the strict inventory:

   | check | catches what the bytes cannot say |
   |---|---|
   | `search_hit` | the index stopped resolving a known file |
   | `scope_ceiling_refuses_admin` / `..._allows_files` | a credential's ceiling widened, or became a wall |
   | `share_token_resolves` | an open link stopped resolving |
   | `share_password_required` / `..._verifies` | a protected link fails open, or its verifier rejects everything |
   | `conditional_304` / `conditional_200_on_stale_etag` | the ETag is identical but the COMPARISON changed — or the server 304s everything and serves stale bodies forever |
   | `range_across_chunk_boundary` | offset arithmetic in manifest reassembly, which a full download cannot exercise |

   Each pair is deliberate: a refusal check alone passes for something that
   refuses everything, which is the trap `tests/api/external_users.hurl`
   already pins against.

   **Dropped as redundant**, having checked rather than assumed:
   `etag_stable` (the strict tier already compares every surface's ETag value)
   and a download-integrity check (`FileFact.sha256` is taken from the
   DOWNLOADED bytes, not the stored `blob_hash`, so reassembly of the
   8-chunk file is already verified on every run).

   **Dropped as unsuitable:** `trash_restorable`, which mutates during a
   verify walk and would disturb the inventory the walk just recorded.

   **`thumbnail_present` became `FileFact.thumbnails`** (Ed's suggestion,
   2026-12-20), which is better than what was planned: it needs no
   pre-existing derived blob, because the question is whether the same source
   still yields the same thumbnail. Status, ETag and the body's sha256 are
   recorded as three separately named fields, so a diff says whether the
   identity moved, the bytes moved, or the endpoint stopped answering. The
   ETag is `ThumbnailService::thumbnail_content_id`, so a change in it means
   the derivation or the pipeline's output moved; the body hash catches what
   it cannot — same identity, different bytes. Determinism was demonstrated,
   not hoped: `UPGRADE_RERECORD` works on a scratch copy, so the committed
   fixture holds no thumbnail and the replay regenerates it in a separate
   process, byte-identical. Only `blue-image.png` yields one; the PDF and the
   video both answer 204, and recording that is the point — "this file type
   stopped being thumbnailable" is a regression worth seeing.

   The **informational tier existed and had never been used**: no difference
   anywhere was constructed with `Tier::Informational`. It now carries the
   three provenance fields that were recorded and read by nothing —
   see [§ Provenance](#provenance-recorded-and-now-read).

A `Vault` drive, when it exists, can carry **behavioural assertions only**: the
server never holds the plaintext, so a `sha256` of the served bytes is
unproducible and unassertable. That is already decided in the backup plan and is
not a gap to close — a fixture claiming otherwise would be asserting the server
had broken its own end-to-end encryption.

## Verification

Red before green at every step; the suite's own failure is the thing under test.

```bash
just test-upgrade fixtures          # DB-free: structure, expected.json parses, objects hash
just test-upgrade plain             # restore → boot → startup jobs → consistency → verify
just test-upgrade encrypted         # same, decrypting every object in deep mode
just test-upgrade red               # each case must FAIL, naming the right finding
just test-upgrade no-key            # boot succeeds today; assert reads fail loudly
just test-upgrade                   # whole suite, as CI will run it
```

That the fixture is what it claims:

```bash
# the encrypted tree really is encrypted
head -c 5 tests/upgrade/fixture2-encrypted/storage/.blobs/*/*.blob | xxd | head
# → OXCPT

# damage to a committed fixture is caught in the repo, not blamed on the code
printf 'x' | dd of=tests/upgrade/fixture1-plain/storage/.blobs/<aa>/<hash>.blob \
              bs=1 seek=10 conv=notrunc
just test-upgrade fixtures          # must fail
git checkout -- tests/upgrade/fixture1-plain
```

Every regression this suite is built to catch gets its pin in the same commit
as the fix, in the lowest layer that would have failed — which for these is
usually the checker's own diff logic (a Rust unit test) rather than the fixture.

## Encryption at rest has no passive health check

Established by building `fixture2-encrypted`, and the most load-bearing finding
here.

**A missing key is not a configuration error.** An entry declared without
`OXICLOUD_STORAGE_<entry>_ENCRYPTION_KEY` is treated as unencrypted, so the
instance boots cleanly, `/ready` answers, health checks pass, listings work and
the admin UI looks normal — while every download of existing content fails. The
data is intact and unreadable at the same time.

**The realistic cause is not a lost key.** It is a rotation still in flight when
the old pair left `.env`. Every pair in the list is a read candidate and the
LAST is the write head, so `example.env`'s own sequence ends "then drop the OLD
pair" — doing that before `backend_rotate` has finished leaves every unreached
chunk unreadable. The symptom is then *partial*: most requests succeed, a subset
fails, and it reads as random corruption rather than a configuration mistake.

**What detects it today:**

| | detects a key-less object? |
|---|---|
| `backend_consistency` **deep** | yes — `blob_unreadable`, severity `data_loss`, with `affected_files` and the full `error_chain` |
| `backend_consistency` shallow | no — existence by key only, and the bytes ARE present |
| the default schedule (`consistency_batch=168h`) | **no** — a scheduled run passes no arguments, so `deep` is false |
| the boot probe (below) | the common case, not the tail |

So the capability exists and is off the passive path. An operator who drops a
pair one rotation too early gets no scheduled warning; the first signal is a
user's 500.

### `StorageKeyUnavailable`, and the kinds that were being flattened

The client used to receive `500 {"error":"An internal error occurred. Please try
again later.","error_type":"InternalError"}` — advice that is actively wrong for
a condition which never resolves by itself, and a type indistinguishable from
any other fault.

`ErrorKind::StorageKeyUnavailable` now carries it. The status stays 500 (it IS
a server-side fault) and the body stays sanitised, because `error_type` is what
consumers switch on. The fingerprint moved out of the message, which reaches
clients, into a `storage.key_unavailable` audit line, which reaches operators.

Delivering it required fixing something larger: **chunk assembly stringified
every error**, `io::Error::other(e.to_string())`, and `file_retrieval_service`
then rebuilt a fresh `internal_error` from that text. No kind could survive the
stream boundary. This is the exact failure `ErrorKind`'s own doc warns about —
it records that flattening once forced `RetryBlobBackend` to classify by
string-matching `Display` output.

Consequence worth knowing: recovering the kind recovers EVERY kind, so a
transient backend failure on a chunked read now surfaces as `TransientBackend`
→ 503 where it previously collapsed to 500. More accurate, and the status map
already said so.

### The boot probe, and what a sample can promise

At boot the server reads a byte of each of its **oldest** objects and refuses to
start if any is encrypted under a key it does not hold
(`storage_key_probe.rs`).

**Oldest, not random.** Anything written after the key changed is readable by
construction, so sampling recent objects proves nothing; the chunks rotation has
not reached are the old ones. `storage.blobs.created_at` gives that ordering.

**Age is a property of chunks, not files** — which is also why the probe reads
the blob backend directly rather than going through `BlobHandler`. A new file
can dedup onto a years-old chunk, so ordering *files* by age would sample the
wrong things, and reassembling manifests at boot would cost far more to learn
the same thing. The limitation is that it proves chunks are decryptable, not
that files reassemble; that is `manifests_consistency`'s question.

**Sampling maths, stated rather than implied.** With a fraction `p` unreadable,
`k` samples miss with probability `(1 - p)^k`:

| | three samples |
|---|---|
| key removed outright (`p` ≈ 1) | caught essentially always |
| rotation 50% done | ~12% miss |
| rotation 95% done | ~86% miss |

The tail is deliberately not the probe's job. Pretending otherwise would be
worse than not probing.

**An unreachable backend is never fatal.** Only a definite
`StorageKeyUnavailable` stops the boot; a timeout, an absent object or a
permissions error is `Inconclusive` and warns. Refusing to start because S3
blipped would turn a transient outage into a total one — and that distinction
is only expressible because the typed kind exists.

`OXICLOUD_STORAGE_KEY_PROBE=off` is the escape hatch, named in the panic text
along with the variable, the rotation cause, the fact that the data is intact
(the instinct on seeing this is to reach for a backup restore), and the deep
sweep.

### Still open: a key-coverage consistency job

The exhaustive answer the probe's sample cannot give, and **a consistency job
rather than a boot probe** (decided 2026-12-19): boot cannot sample its way to
certainty, and should not do O(n) ranged reads before answering `/ready`.

`storage.blobs` records **no `key_fp`** — no migration mentions one — so the
fingerprint lives only in each object's 15-byte OXCPT header and every object
must be parsed. The mitigating fact is that `head_check()` reads *only* those
15 bytes (`get_blob_range_stream(hash, 0, Some(HEADER_SIZE))`), so a
header-only sweep is far cheaper than a deep one while answering the question
exactly. `backend_rotate` already classifies every blob this way to decide what
to convert, so the machinery exists.

That would give three tiers rather than two: shallow (existence), **headers
(key coverage)**, deep (re-hash everything).

A larger alternative, noted and not chosen: persist `key_fp` per blob at write
time, turning an O(n) scan into a `GROUP BY`. It needs a schema change and a
backfill — and the backfill is itself the header-only sweep.

## What building it taught us

Each of these cost a debugging cycle and is written down so the next one does
not. All were discovered by the suite failing, which is the argument for the
red half in miniature.

**Three of them share one shape, and it is the shape to watch for: a check that
silently stops checking.** Not a check that fails wrongly — one that keeps
reporting success while no longer testing anything. Each fix therefore ships a
guard rather than only a correction, because the symptom of this class is
indistinguishable from health:

| what stopped checking | why it looked fine | the guard now |
|---|---|---|
| the red half ran zero cases (bash 3.2 has no `declare -A`, so `[flip-byte]` parsed as arithmetic and `set -u` aborted the loop) | it printed a summary and exited 0 | outcomes must account for every case asked for |
| a setup failure read as "damage caught" (`replay.sh` returned 1 for everything; `tamper.sh` reads 1 as success) | a real `spawn-db` failure marked all seven cases caught | exit 2 means could-not-run, asserted before damaging anything |
| a probe asked a question the endpoint cannot answer (405 from a path with no DELETE) recorded as a refusal | it was stable, so it stayed green for ever | `record` refuses any status that is neither access nor refusal |

A fourth was mine in a unit test: three pins proved a `DomainError`'s kind could
be RECOVERED from a boxed `io::Error`, but they constructed the box themselves,
so they stayed green when the producer stopped boxing. Reverting the boxing left
every unit test passing and silently returned `InternalError` to the client. The
end-to-end assertion in `no-key.sh` is what catches it — and that assertion was
*displaying* the type without asserting it until this was found.

- **The two DAV surfaces authenticate differently, and getting it wrong is
  SILENT.** Native `/webdav` takes the ordinary session token
  (`Authorization: Bearer`). NextCloud takes Basic — and only with an **app
  password** (the account password is a 401) under a **composite username**,
  `<user>~<drive-root-folder-id>`. A wrong credential yields a refusal that
  reads as "this surface cannot address the path", which is indistinguishable
  from the legitimate shared-drive case. The cross-surface check therefore
  passed while verifying nothing — twice, with two different wrong guesses.
  `DavAuth` is a named enum for exactly this reason.
- **A DAV path is relative to the drive root.** REST reports
  `/Personal/docs/a.txt`; DAV serves it at `docs/a.txt`. Passing the REST path
  through asks for a path that does not exist, with the same silent result.
- **Objects are OXCPT-framed even when nothing is encrypted.** An entry with no
  key still gets `OXCPT | version | 8 zero bytes | payload`, so "hash the file
  and compare to its name" is right for a bundle and wrong for a storage tree.
  `check-fixtures.sh` detects the frame instead of assuming, which is also what
  lets it report an encrypted fixture as *not verifiable* rather than failing
  it.
- **Damage must target an object a file actually reads.** The storage tree
  holds derived objects (thumbnails) that no download touches, so damaging the
  lexicographically-first one changes nothing observable and the case reports
  "not caught" while the checker is working perfectly. `tamper.sh` resolves the
  object through `storage.files.blob_hash`.
- **macOS ships bash 3.2**, so no `declare -A` and no `mapfile`. Worse than
  unsupported: `[flip-byte]` is then parsed as arithmetic and `set -u` aborts
  the loop, and the driver still **exited 0 having run nothing** — a red half
  that proved nothing and said so cheerfully. It now asserts that outcomes
  account for every case asked for.
- **`POST /api/drives` is missing from `resources/gen/openapi.json`**, which
  lists only `get` for that path. The endpoint exists and requires
  `owner: {type, id}`. A top-level create absent from the spec also gets no
  policy projection — worth an issue of its own.
- **jq's `|` binds tighter than `or`**, so `[…] | length > 0 or […] | length >
  0` silently never matched. Four damage cases reported "caught, but not as X"
  while being caught exactly as X.

- **A grant listing reaches every resource kind; only the ENUMERATION was
  missing.** An earlier version of this page claimed grants on calendars,
  address books and playlists "are not listable", repeated from an exploration
  report without checking. `GET /api/grants?resource_type=&resource_id=`
  accepts all six kinds and `GET /api/grants/incoming` takes no filter at all.
  Widening the walk was enough; no API change was needed. What `ResourceKind`
  (File/Folder/Drive) actually constrains is
  `GET /api/grants/incoming/resources` — the "Shared with me" view that
  hydrates resource CONTENT — so a shared calendar cannot appear there. That is
  a UI gap, and a separate decision.
- **`/api/address-books` lists a SYNTHETIC book** with `id: "system"`
  alongside UUID-keyed ones. `resource_id` is a UUID, so asking for its grants
  is a 400 that aborted the whole walk. A synthetic resource has no grant row
  by construction: it is recorded in `collections` (its disappearance would
  still be a finding) and not asked about, and `DELETE` on it answers 405
  because it is not deletable at all.
- **Probe URLs depend on the capability as well as the kind.** Reusing the
  read URL for DELETE asked `DELETE /api/calendars/{id}/events` — an endpoint
  with no DELETE — and the 405 came back and was recorded as a refusal.
- **A group that stops expanding is invisible to the engine.** Through
  `check_inner` it is indistinguishable from a correct refusal: the user simply
  loses access, exactly as one who was never granted anything is denied. Only
  the recorded `effective_members` names which group lost whom. That is why
  groups are recorded as DATA as well as probed, and why the grant ROWS are
  recorded alongside the probes — the two catch different things.
- **The group grant must land where the subject has no other access.** Granting
  on the shared drive would have passed with the expansion entirely broken,
  because the probing user's drive-editor role already covers everything there.
  The isolation IS the test.
- **`POST /api/drives` was absent from the spec entirely** — annotated with a
  complete `#[utoipa::path]` and wired into the router, but never registered in
  `mod.rs`'s `paths(...)`. No SDK entry, no policy projection, nothing for
  `just check-openapi-gen` to police. Registering it then revealed `role: null`
  on an operation whose service refuses every non-admin — which turned out to
  be CORRECT, because the requirement depends on the request body (`shared` is
  admin-only, `personal` is reserved for ordinary users), and a route policy
  cannot see the body. An operation absent from the spec cannot be argued with.
- **`DELETE /api/playlists/{id}` returned an undocumented 403.** The spec said
  204/401/404, so the hurl pin omitted the assertion on the strength of the
  documentation — three siblings appearing to answer a denial three ways looked
  like a contract question. It was not: the endpoints agree and only the
  annotation disagreed. The fixture's probes observed the truth.
- **The fixture is the thing that contradicted the spec, twice, and was right
  both times.** Worth remembering when one disagrees with the other.
- **macOS ships bash 3.2**, so no `declare -A` and no `mapfile`; and
  `mktemp -d -t name` lands in `$TMPDIR` (`/var/folders/…`), which the deletion
  allowlist refuses — correctly, since it only permits what a suite creates.
  Use an explicit `/tmp/enoiko-*` template.
- **jq's `|` binds tighter than `or`**, so `[…] | length > 0 or […] | length >
  0` silently never matched; and hurl's JSONPath collapses a single-match
  filter to a scalar while a zero-match filter returns "no value", so `count`
  and `nth` over either are errors rather than guards. Both are documented in
  the suite's own notes and both were hit anyway.

## Open

- **A key-coverage consistency job** — the header-only sweep described above.
  The single largest remaining gap, because it is the only thing that makes a
  partial rotation visible without waiting for a user to hit a 500.
- **`consistency_batch` runs shallow on its default schedule**, so encryption
  at rest has no passive health check at all. Either the scheduled sweep should
  go deep occasionally, or the documentation should say plainly that
  `?deep=true` is what covers encryption.

- **Non-file kinds in "My Shares"** — adding `Calendar`, `AddressBook`,
  `Playlist` (and `Album`) to `ResourceKind` so a shared calendar can appear in
  the list views, without the UI requesting them by default. Parked by Ed
  2026-12-19. Note `ResourceKind` is shared with trash, recent, favourites and
  folder DTOs, so widening it touches their matches too.
- **`BackupService::encryption()` returns a constant**
  (`backup_service.rs:551`). Investigated properly on 2026-12-20, and the
  earlier wording here ("mislabels itself", "the field is wrong") was not
  right: the value is CORRECT for what `BundleEncryption` documents, since
  every bundle genuinely does hold plaintext. What is actually wrong is the
  method's comment, which claims to mirror the backend chain; an unreachable
  `Kek` variant; and an operator having no way to tell from a manifest whether
  the SOURCE was encrypted. Scope and the restore trap are in
  [§ What this plan does not cover](#what-this-plan-does-not-cover).
- **Old-tag fixtures: declined**, 2026-12-19 — *don't look at the past*. 43
  release tags exist and building `v0.9.3` would give value immediately rather
  than at the next upgrade, but the cost is a build against an old toolchain
  and a fixture nobody can re-record reliably. Recorded as a decision, not an
  oversight, so it is not reopened as one. The consequence is in § Fixture
  replay: the legacy-import paths are out of scope.
- **How many generations to keep.** `playbook1`'s rule — a new release *adds*
  `playbook2` rather than replacing it, because the point is that old ones keep
  being exercised — applies here for the same reason. But a storage tree is
  larger than a bundle, so the answer to "how many" may differ.

## Provenance: recorded, and now read

Sixteen keys are written into every `expected.json`. Three of them were
compared by **nothing** until 2026-12-20 — `fixture`, `migration_head` and
`product_version` — which is data shaped like coverage, the failure mode this
whole plan kept turning up elsewhere. `Tier::Informational` was the other half
of the same gap: it had a `fails() == false` rule and a label and had never
once been constructed.

The three unread fields are what that tier is for:

| field | tier | why not equality |
|---|---|---|
| `fixture` | **Strict** | pairing is by directory, so a mismatch takes a hand-written command — but when it happens, every other difference is noise about the wrong subject |
| `migration_head` | **backward → Strict**, forward → Informational | an upgrade APPLIES migrations, so an equality check would reject every genuine upgrade. Backward means the binary predates the fixture: a downgrade the suite cannot validate, and it should say so rather than emit a hundred differences with one cause |
| `product_version` | **Informational** | changing is the entire point; reported because a verify report that does not say which binary produced it is hard to use six months later |

The keys that remain uncompared are correct as they are: `recorded_at` differs
by design, and `postgres.server_version_num` is deliberately not compared where
the major is, so a patch bump (18.2 → 18.4) does not fail an upgrade test.

## Re-recording: generated once, re-read cheaply

A fixture's `db.sql` and `storage/` are generated **once**. Their whole value is
being data an earlier binary wrote, and re-seeding makes them data *today's*
binary wrote — which is precisely the weakness this plan already admits about
recording with the current binary.

That was not how it started. `db.sql` was rewritten eight times while the suite
was being built, because `expected.json`'s SHAPE kept growing — grants, groups,
collections, behavioural, digests, the detector set — and each addition sent the
work back to `capture.sh`, which re-seeds. Every re-seed means new UUIDs for
every entity, and for `fixture2-encrypted` entirely new ciphertext (a fresh
nonce per encryption), so git can dedupe none of it: 11.4 MB across the branch
against a 5.9 MB floor.

So the two operations are separate:

| | generated |
|---|---|
| `db.sql`, `storage/` | once, ever — `capture.sh` |
| `expected.json`, `digests.txt` | whenever the recorded shape grows — `UPGRADE_RERECORD=1 replay.sh <fixture>`, which boots from the COMMITTED data |

A re-record now touches two files and a handful of lines instead of rewriting
3 MB and every id. It is deliberately manual: re-recording accepts whatever the
current binary reports as correct, so a genuine regression would be written down
as the new expectation. Run it when the SHAPE changed, never when a VALUE did.

## What CI caught that a Mac cannot

Both suites passed locally and failed in CI twice, for reasons no amount of
local running would have found. Worth stating, because `just pre-pull-request`
green on macOS is weaker evidence than it looks:

- **`mktemp -t NAME` yields nothing on GNU.** BSD/macOS treats NAME as a prefix
  and appends a suffix; GNU requires `XXXXXX` and fails with "too few X's in
  template", printing nothing. `replay.sh` and `capture.sh` each held an empty
  `$LOG`, the redirect died, and the server never started — reported as
  "server did not come up; last lines of :" with the empty path as the only
  clue. Every scenario failed that way. Fixed three ways: a
  `upgrade_mktemp_log` helper beside the directory one, `srv_boot` refusing an
  empty log path up front, and a grep in `guard-test.sh` — because on a Mac the
  broken call works, so no runtime test can catch it.
- **The dev-pool guard admitted the one spelling that matters.** The
  workflow-wide `DATABASE_URL` names no port, and a URL with no port IS port
  5432, so a guard testing for the literal `:5432/` let the suite issue
  `CREATE DATABASE` against the dev pool. The port is now resolved rather than
  pattern-matched. No damage: local runs fall back to 5433 and CI had nothing
  on 5432 — luck, not design.
- **`pg_dump` cannot dump a newer server.** The test container is
  postgres:18.2 and ubuntu-22.04 ships the 14 client, so the backup chain died
  after seeding a database and booting a server. The job now installs
  `postgresql-client-18` from PGDG (verified published for jammy before relying
  on it), and `srv_guard_pg_dump` compares client to SERVER rather than to a
  pinned number, so bumping the compose image cannot leave a stale expectation.

Fourteen cases in `tests/backup/guard-test.sh` now cover these, and both suites
preflight their client dependency at the entry point in the style
`tests/webdav/run-litmus.sh` uses — a missing tool named in one line rather
than discovered fourteen minutes in.

## What this plan does not cover

- **Ciphered backup bundles.** `BackupService::encryption()` returns
  `BundleEncryption::None` unconditionally, and that value is *correct* for
  what the field documents ("whether the copied blob bytes are ciphertext"):
  `EncryptedBlobBackend::local_blob_path` returns `None`, so `copy_one` falls
  through to the decrypting stream and every bundle holds plaintext.
  `BundleEncryption::Kek { key_fp }` is therefore unreachable, and
  `backup-and-restore.md` §1250's "encrypted bundle, key absent or wrong" row
  describes a state that cannot occur.

  This contradicts §88 ("a bundle copies the **stored** form … verification
  requires the encryption key"). The code went the other way, and the property
  has since become load-bearing: `backup check --deep` re-hashes every object
  against its name with no key, no server and no database, which is what makes
  a detached bundle auditable.

  Deferred by decision (Ed, 2026-12-20): **close upgrade safety first, then
  cover encrypted backup.** The trap to design for, noted here so it is not
  discovered during implementation: a ciphertext bundle restored through the
  normal import path is encrypted AGAIN, because the importer writes
  plaintext-shaped bytes into an encrypting backend. Restore needs a
  stored-form write that bypasses the wrapper, and on that path the
  content-address cannot be verified on write — the hash is of plaintext and
  the bytes are not. Getting it wrong yields a bundle that restores
  "successfully" into unreadable double-wrapped objects, which is a data-loss
  shape.
