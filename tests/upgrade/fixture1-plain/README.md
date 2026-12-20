# fixture1-plain — an instance, as it was on disk

This directory **is** an Enoiko instance: `db.sql` is its database, `storage/`
is its `OXICLOUD_STORAGE_PATH` byte for byte. It is not a description of one,
and it is **not a backup bundle**.

It answers the question an operator asks before every upgrade and nothing else
in the suite asks: **does the binary being built still serve data an earlier one
wrote?** Every other test seeds its own data with the binary under test, seconds
earlier, which cannot catch a migration that rewrites a column or a formula
change that moves every ETag.

```bash
tests/upgrade/replay.sh fixture1-plain   # load it, boot THIS build, verify
just test-upgrade                        # that, plus the fixture audit and the red half
```

## Why not a backup bundle

`tests/backup/playbook1/` is a bundle, and it cannot do this job:

| | bundle | this |
|---|---|---|
| objects | plaintext, `blobs/<aa>/<hash>.blob` | the real tree, `storage/.blobs/<aa>/<hash>.blob`, OXCPT-framed |
| used by | **re-importing** through today's code | mounting as-is; the new binary reads the old bytes |
| encryption | always plaintext — `copy_one` falls through to the decrypting `get_blob_stream` | representable (that is `fixture2-encrypted`, phase 3) |

Re-importing normalises precisely what an upgrade test has to confront.

## What is in it

Seeded by `../seed.hurl`: three users, two drives, four folders, six files,
grants, a public link and a favourite. Names and passwords are in
`fixture.vars`, which `seed.hurl`, `capture.sh` and `replay.sh` all read so
they cannot disagree.

Each piece earns its place:

- **Files in the admin's personal drive** — the only ones addressable over DAV,
  so the only ones that can prove REST, WebDAV and NextCloud still serve the
  *same* ETag. All five record one identical value across all three surfaces.
- **One file in the shared drive** — REST-only by construction, so the
  absent-surface case is recorded as absent rather than read as a broken
  surface.
- **`free_video_over_1MB.mp4`, 8 chunks** — FastCDC splits at 64 KB–1 MB, so
  this is the only file exercising manifest reassembly, where every byte can be
  present and the file still wrong. `capture.sh` refuses to record a fixture in
  which nothing spans more than one chunk.
- **`hello.txt` / `hello-copy.txt`** — byte-identical, so one blob with a
  ref-count of two.
- **An image** — derived artifacts are part of what an upgrade must not break.
- **20 authorization probes** — every subject against every resource. Without
  them the grants here would be rows nothing checks: a migration dropping every
  grant leaves the files present, hashing correctly, and readable by the wrong
  people. The denials answer **404**, not 403, which is the anti-enumeration
  shape and is pinned as tightly as the verdict.

## What is in it that `playbook1` strips out

**Credentials, deliberately** — the one place this suite and the backup suite
disagree. `playbook1`'s recorder greps credential rows out and refuses to finish
if it finds any; here they are the point, because an upgrade that invalidates
app passwords locks out every DAV client and nothing else would notice.

The passwords are documented constants, published on purpose, which is exactly
why no operator should reuse one. `.github/secret_scanning.yml` declares
`tests/**` as credential-bearing.

## Nothing time-dependent is in it

No grant carries `expires_at`; no share carries an expiry. A dated row in a
committed fixture is a time bomb: once the fixture ages past the date an
`allow` becomes a `deny` and the suite fails for a reason that is not a
regression. Expiry stays the API suite's job, where a test can create a row
relative to now.

The same trap reaches app-password idle expiry, so a credential check may only
assert that a credential *authenticates* — never that an aged one still does.

## Objects are OXCPT-framed even though nothing is encrypted

```
OXCPT | 00 01 | 00×8 (key fingerprint) | payload
```

The storage layer always wraps; an entry with no key gets an all-zero
fingerprint and the payload follows at byte 15. So "hash the file and compare
it to its name" is right for a *bundle* and wrong for a *storage tree* —
`check-fixtures.sh` detects the frame rather than assuming either shape, which
is also what lets it report an encrypted fixture as "not verifiable" instead of
failing it.

## Re-recording

Two different operations, and the cheap one is almost always the one you want.

**The expectations only** — when the recorded SHAPE grows (a new fact, a new
check, a new detector), but the instance itself is unchanged:

```bash
UPGRADE_RERECORD=1 tests/upgrade/replay.sh fixture1-plain
```

It boots from the COMMITTED `db.sql` and `storage/` and rewrites
`expected.json` and `digests.txt` from that — two files, a handful of lines,
the same ids. Deliberately manual: it accepts whatever the current binary
reports as correct, so a genuine regression would be written down as the new
expectation. Run it when the SHAPE changed, never when a VALUE did.

**The whole fixture** — only when the SCENARIO must change (the seed gained a
step, a new resource kind, a different file):

```bash
rm -rf tests/upgrade/fixture1-plain/{db.sql,storage,expected.json}
tests/upgrade/capture.sh fixture1-plain
tests/upgrade/replay.sh  fixture1-plain   # prove it before committing it
```

This re-seeds, which means **new UUIDs for every entity** and, for the
encrypted fixture, entirely new ciphertext (a fresh nonce per encryption) that
git cannot dedupe against the old. `db.sql` was rewritten eight times while
this suite was being built, for want of the mode above — that is what the split
exists to prevent. It also makes the fixture data *today's* binary wrote, which
is the weakness `docs/plan/upgrade-safety.md` already admits about recording
with the current binary. So prefer leaving it alone.

`fixture.vars` and this README are **inputs** and survive; `capture.sh` refuses
to overwrite the three outputs rather than replacing a committed artifact
silently.

Record from a **clean tree**: the header stamps `git describe`, so uncommitted
changes leave `-dirty` in the provenance of a fixture whose whole purpose is to
say which release wrote it. `capture.sh` warns when that happens.

A new release does not replace this fixture — it adds another, and the point is
that the old ones keep being replayed. Say in the commit message why a replaced
generation no longer serves.
