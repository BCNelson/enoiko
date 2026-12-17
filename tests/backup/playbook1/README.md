# playbook1 — the committed upgrade fixture

This directory **is** a backup bundle: `manifest.json`, `dump.sql` and
`blobs/<aa>/<hash>.blob`. It is not a description of one.

It exists to answer one question that no other test can: **does a bundle
written by an earlier release still restore under the binary being built?**
Everything else in `tests/backup/` takes a bundle and restores it with the same
binary, seconds apart, which cannot catch a migration or a format change that
breaks older bundles.

```bash
tests/backup/restore.sh playbook1    # restore it + verify it, with THIS build
```

## What is in it

The scenario `tempbook1.hurl` seeds, captured with the `--fixture` profile:
three users with three different rights (`pb-bob` editor, `pb-alice`
read-only, `pb-john` nothing), a shared drive, a folder, real fixture bytes
(PNG, PDF, DOCX), the byte-identical `hello.txt`/`hello-copy.txt` pair for
dedup, a public link and a favourite. Passwords are in `../playbook.vars`.

The same scenario on purpose: a fixture that drifts from what the chain
validates stops meaning anything.

## What is NOT in it

No credentials. The fixture profile excludes the DATA of `auth.sessions`,
`auth.app_passwords`, `auth.device_codes` and `auth.magic_link_tokens` while
keeping their structure, and `record.sh` greps the result to prove it rather
than trusting the flag — a secret committed here would be in the history for
ever.

User rows and their password hashes ARE here, because a restore has to be
enterable and excluding them would cascade through every FK. Those passwords
are published, which is exactly why they are documented constants rather than
anything an operator might also use.

## Why the directory is the bundle

`enoiko backup create --destination D` writes `D/backup-<version>-<timestamp>/`,
which is right when an operator collects many bundles in one place. A committed
fixture wants the opposite: the version is already in the manifest, git holds
the history, and a path that changes on every re-record breaks every reference
to it and makes the diff read as a full rewrite. `record.sh` flattens it.

## The older-bundle path moved to a unit test

Re-recorded 2026-12-18 so it carries `blob_hash_sum` — the additive checksum
over the referenced blob hashes, which proves the object SET rather than only
its size.

The generation it replaced had no such field, and while it existed it was the
only thing exercising the "manifest predates `blob_hash_sum`" path: absent must
mean **not verifiable**, never **broken**, or an older bundle stops restoring.
That path is now covered by
`backup_scrub_service::tests::an_older_bundle_without_the_sum_is_not_a_finding`
alone. A unit test is the weaker guarantee — it builds its manifest in Rust,
so it cannot catch a reader that only breaks on one `pg_dump` and `serde`
produced together — so if a further generation is ever recorded, keep one
WITHOUT the sum rather than replacing this one.

## Re-recording

```bash
rm -rf tests/backup/playbook1
tests/backup/record.sh playbook1
tests/backup/restore.sh playbook1    # prove it before committing it
```

`record.sh` writes the bundle only. This README is not part of the bundle and
is not regenerated — `git rm -r` on this directory takes it with everything
else, which is worth knowing before re-recording.

Record from a **clean tree**: the manifest stamps `product_version` from
`git describe`, so uncommitted changes leave `-dirty` in the provenance of a
fixture whose whole purpose is to say which release wrote it.

Re-record only when the scenario itself must change. A NEW release does not
replace this one — it adds `playbook2`, and the point is that the old ones keep
being restored. Say in the commit why a replaced generation no longer serves.

**The dump is plain SQL** (`pg_dump -F p`), so a re-record shows up as a
reviewable diff and the credential sweep can grep it. That is also why
restoring it goes through `psql` rather than `pg_restore` — see
`DumpFormat` in `src/application/dtos/backup_dto.rs`, which both sides read so
they cannot disagree. They did once: the first fixture ever recorded could not
be restored at all.
