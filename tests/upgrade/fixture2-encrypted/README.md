# fixture2-encrypted — an instance whose storage is genuinely encrypted

Same as `../fixture1-plain` in every respect but one: the 14 objects in
`storage/.blobs/` are **OXCPT-encrypted under a real key**, and `key.b64` is
the key that opens them.

It answers the question nothing else in this project asks: **can this binary
read blobs an earlier one encrypted?** Before this fixture existed, encryption
at rest had no server-level coverage at all — the only tests constructed
`EncryptedBlobBackend` directly, in-process, and never booted a server against
an encrypted backend.

```bash
tests/upgrade/replay.sh  fixture2-encrypted   # can the engine read it?
tests/upgrade/no-key.sh  fixture2-encrypted   # what happens when the key is gone
just test-upgrade                             # both, plus everything else
```

## Why it is the same scenario as fixture 1

Deliberately identical — same `seed.hurl`, same `fixture.vars`, same users,
drives, folders, grants and groups. Encryption is then the **only** variable
between the two fixtures, so anything that replays differently is attributable
to it and to nothing else.

Keep them in step. If the scenario changes, re-record both; a divergence
quietly turns the comparison into a comparison of two different instances.

## What the bytes look like

```
fixture1-plain      OXCPT 00 01  00 00 00 00 00 00 00 00  52…   ← all-zero key_fp
fixture2-encrypted  OXCPT 00 01  0c 43 8e c6 29 96 48 c2  …     ← real fingerprint
```

Both carry the OXCPT frame: the storage layer always wraps, and an entry with
no key gets an all-zero fingerprint with the payload following at byte 15. The
fingerprint is `sha256(key)[..8]`, and it is what the reader dispatches on.

**The object FILENAMES are identical in both fixtures** — all 14 of them. The
content address is the hash of the *plaintext*, so dedup survives encryption:
the byte-identical `hello.txt` / `hello-copy.txt` pair still shares one blob
here, exactly as it does unencrypted. That is visible in the fixture rather
than asserted in a comment.

## The key is committed, and must be

`key.b64` is a throwaway from `openssl rand -base64 32`. Without it the
objects are unreadable and this directory is a 3 MB paperweight — there is no
version of this fixture that works without its key in the repository.

An operator who reused it would be encrypting their data with a published key.
`.github/secret_scanning.yml` declares `tests/**` as credential-bearing for
this reason.

## `check-fixtures.sh` reports these as "not verifiable"

```
14 object(s): 0 verified, 14 not verifiable (encrypted)
```

That is correct, not a failure. For a plaintext object the filename IS the
content address, so re-hashing it proves the bytes; for an encrypted one the
name is the hash of the plaintext inside, which cannot be checked without the
key — and `check-fixtures.sh` deliberately does not decrypt. It detects the
frame and says what it can and cannot vouch for, rather than failing a fixture
it is not equipped to audit. The exhaustive check is `replay.sh`, where the
server itself re-hashes every object through the decryption path in the deep
consistency sweep.

## `no-key.sh` — two phases, and why

Withholding the key is the most dangerous upgrade misconfiguration there is,
and the realistic cause is not a lost key: it is a rotation still in flight
when the old pair left `.env`.

1. **The boot must be REFUSED.** `storage_key_probe` samples the oldest
   objects and panics, naming the variable, the rotation cause, the fact that
   the data is intact, and the way out.
2. **`OXICLOUD_STORAGE_KEY_PROBE=off` must let it start.** Only then can the
   read path be asserted: `error_type: StorageKeyUnavailable` rather than a
   generic fault, and `blob_unreadable` from a deep sweep over all 14 objects.

The second phase exists because adding the boot probe removed the only way to
observe the read path — and it means the escape hatch is exercised rather than
merely documented.

## Re-recording

Two different operations, and the cheap one is almost always the one you want.

**The expectations only** — when the recorded SHAPE grows (a new fact, a new
check, a new detector), but the instance itself is unchanged:

```bash
UPGRADE_RERECORD=1 tests/upgrade/replay.sh fixture2-encrypted
```

It boots from the COMMITTED `db.sql` and `storage/` and rewrites
`expected.json` and `digests.txt` from that — two files, a handful of lines,
the same ids. Deliberately manual: it accepts whatever the current binary
reports as correct, so a genuine regression would be written down as the new
expectation. Run it when the SHAPE changed, never when a VALUE did.

**The whole fixture** — only when the SCENARIO must change (the seed gained a
step, a new resource kind, a different file):

```bash
rm -rf tests/upgrade/fixture2-encrypted/{db.sql,storage,expected.json}
tests/upgrade/capture.sh fixture2-encrypted
tests/upgrade/replay.sh  fixture2-encrypted   # prove it before committing it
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
