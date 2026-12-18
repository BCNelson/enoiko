# Backup and restore

This page is for whoever runs the server. It covers four things, in the order
you will need them:

1. **[Take a backup](#take-a-backup)** — and where it goes.
2. **[Test a backup](#test-a-backup)** — without restoring anything.
3. **[Rehearse a restore](#rehearse-a-restore)** — restore for real, change nothing.
4. **[Restore](#restore)** — the day it matters.

A backup nobody has tested is a hypothesis. Steps 2 and 3 exist so you are not
testing yours for the first time during an incident.

## What a backup contains

One directory, called a **bundle**:

```
backup-0.10.2-20261218T030000Z/
  manifest.json    what this bundle is: version, schema, counts, checksums
  dump.sql         the database
  blobs/aa/<hash>.blob   every file's content, named by its hash
```

Both halves travel together, and that is the point: the database alone
describes files whose bytes are elsewhere.

**What is NOT in it — read this twice.** The bundle does **not** contain your
encryption key or your configuration. If your storage is encrypted at rest and
you lose `OXICLOUD_STORAGE_*`'s key material, a bundle restores into a database
full of files nobody can read. Back up your configuration separately, and keep
it somewhere a lost server does not take with it.

## Take a backup

Set where bundles go, once:

```bash
OXICLOUD_BACKUP_DESTINATION=/srv/enoiko-backup
```

Then take one:

```bash
enoiko backup create
```

Or schedule it — daily, say — by adding `backup=24h` to
`OXICLOUD_JOBS_SCHEDULED`. Without a destination configured, no backup job is
registered at all; the server will not invent one.

A few things worth knowing:

- **Generations share their bytes.** Twenty daily backups of an unchanged
  instance do not cost twenty copies: unchanged files are hard-linked from the
  previous backup, so each new generation costs its database dump and whatever
  actually changed. Deleting a generation frees space once nothing else uses
  those files.
- **It does not stop your users.** The backup holds a lock that keeps
  *maintenance* jobs out of the way (reclaim, migration, rotation) and lets
  uploads and downloads carry on.
- **`--archive zip`** also packs the finished bundle into a single file beside
  it, for copying off the machine. The directory stays the bundle; the zip is
  the copy you move.

### Put the backup somewhere else as well

Several generations in one directory protect you from mistakes, not from
hardware. They are on one filesystem: the disk that loses one loses all of
them. If the data matters, copy bundles to a second destination — another
machine, another site — and treat that copy as the real backup.

## Test a backup

This reads a bundle where it sits. No database, no server, nothing changed:

```bash
enoiko backup check --bundle /srv/enoiko-backup/backup-0.10.2-20261218T030000Z
```

It answers: is this bundle complete, does its dump still match its checksum,
and are exactly the right files present?

Add `--deep` to also read every file back and re-check its hash. That catches
**bit-rot** — a disk quietly changing bytes that nobody has read in months:

```bash
enoiko backup check --bundle /srv/enoiko-backup/backup-… --deep
```

**Run this from cron.** Enoiko does not schedule it for you, the same way it
never downloads a GeoIP database on its own. How often: more often than you
keep backups for. With the default retention (the last 7, plus anything from
the last 30 days), **weekly** gives you four chances to notice rot before the
last good copy ages out.

```bash
#!/bin/sh
# /usr/local/bin/enoiko-verify-backup — run weekly from cron
set -e
newest=$(ls -1d /srv/enoiko-backup/backup-* | tail -1)
exec enoiko backup check --bundle "$newest" --deep
```

```cron
0 4 * * 0  /usr/local/bin/enoiko-verify-backup
```

A failure names the file and prints both hashes — the one it is filed under and
the one its bytes now produce. Exit status is non-zero, so cron will mail you.

If you would rather be alerted through the admin dashboard than by cron mail,
trigger the `backup_scrub` job instead: same checks, with findings and alerts
attached.

## Rehearse a restore

Checking a bundle proves its bytes are intact. It does **not** prove the
database will load — a missing extension, a Postgres version difference or a
schema migration can all fail on a bundle whose files are perfect.

So restore one for real, and change nothing:

```
POST /api/admin/jobs/backup_exercise/trigger
POST /api/admin/jobs/backup_exercise/trigger?generation=oldest
```

or the same job from the admin dashboard. It restores a bundle into a throwaway
database, verifies it, and deletes it again. Nothing about your live server is
touched.

`generation=oldest` rehearses your *oldest* kept backup instead of the newest.
Do both: the newest tells you last night worked, the oldest is the one you
actually reach for after corruption nobody noticed — and its format has had the
longest to drift from the running version.

Schedule it nightly if the machine can afford it. A failure means your backups
do not restore, which is worth hearing on a Tuesday rather than during an
outage.

## Restore

Restoring never overwrites anything. It builds a **new** database beside the
live one, and you decide whether to switch.

**1. Restore into a new database.**

```bash
enoiko backup restore \
  --bundle /srv/enoiko-backup/backup-0.10.2-20261218T030000Z \
  --database enoiko_restored_20261219
```

This loads the dump, applies any newer schema migrations, and copies the files
back into your storage. It refuses outright if that database already exists.

**2. Check the result.**

```bash
enoiko backup verify \
  --bundle /srv/enoiko-backup/backup-0.10.2-20261218T030000Z \
  --database enoiko_restored_20261219
```

It tells you whether the pair is coherent — every file the database mentions is
present, and the schema is fully up to date. If it says the restore is **not**
promotable, stop and read why; do not switch to it.

**3. Switch to it.**

Point `DATABASE_URL` at the restored database and restart Enoiko. That is the
whole switch, and it is deliberately a manual step — nothing happens to your
live instance until you make it happen.

**4. Keep the old database until you are sure.**

It is still there, untouched. If the restore turns out to be wrong, point
`DATABASE_URL` back and restart again.

### What restoring costs you

A restore takes the whole instance back to the moment the backup was taken.
**Everything after that moment is gone** — files uploaded since, shares created
since, accounts created since.

That is correct for a disaster: you chose the bundle, you accepted its age. It
is the wrong tool for "one user deleted one folder and emptied their trash" —
you would recover their folder and lose a day of everyone else's work.
Recovering a single document without rewinding the whole instance is not
something Enoiko does today.

Files from before the backup are not deleted immediately either. They stay on
disk until maintenance reclaims whatever the restored database no longer
references, so the window between switching and that cleanup is your last
chance to change your mind.

## Keeping several backups

The `backup_retention` job removes old generations. It keeps **the newest 7**
and **anything from the last 30 days** — whichever is more generous, so a quiet
month cannot empty your backup directory.

It reports and changes nothing until you ask:

```
POST /api/admin/jobs/backup_retention/trigger                  # show me
POST /api/admin/jobs/backup_retention/trigger?repair=true      # do it
```

Three things it refuses regardless of the policy:

- it never deletes your **only** backup;
- it never deletes a backup a check has reported corrupt — that one is your
  evidence;
- it deletes **nothing** if the newest backup it would keep fails verification.
  Removing older copies while the newest is broken is the one mistake there is
  no recovering from.

## When something is wrong

| What you see | What it means | What to do |
|---|---|---|
| `check` reports an object that does not hash to its name | Bit-rot, or a damaged copy | Use another generation. If several are affected, suspect the disk. |
| `check` reports "the backup did not finish" | The backup was interrupted; the bundle has no manifest | Delete it and take another. Nothing is wrong with your data. |
| `restore` refuses: database already exists | A safety check, not a failure | Choose another name, or drop the old one deliberately. |
| `verify` says "not promotable" | Files are missing, or migrations did not apply | Do not switch to it. Read the count it reports and try another generation. |
| `exercise` fails | Your backups do not restore | Treat as urgent: this is the thing you were relying on. |
| A backup you cannot find a key for | Encrypted storage, lost key | The bundle cannot help. This is why configuration is backed up separately. |

## Where things are

| | |
|---|---|
| `OXICLOUD_BACKUP_DESTINATION` | where bundles are written |
| `OXICLOUD_BACKUP_RESTORE_STORAGE` | which storage backend a restore loads files into, if not the one the restored database names |
| `OXICLOUD_JOBS_SCHEDULED` | cadences, e.g. `backup=24h` |
| `enoiko backup --help` | every command and flag |
