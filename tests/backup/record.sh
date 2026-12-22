#!/usr/bin/env bash
# =============================================================
# tests/backup/record.sh <book> — record a committed fixture bundle
# =============================================================
# Produces `tests/backup/<book>/`, the bundle a LATER release has to be able to
# restore. Run once per release that changes the schema, not per test run:
#
#   tests/backup/record.sh playbook1
#
# The scenario is the same one the chain validates (`tempbook1.hurl`), seeded
# into a fresh database through the API, then captured with the `--fixture`
# profile — which excludes the credential tables' DATA (sessions, app
# passwords, device codes, magic links) while keeping their structure, so a
# committed bundle carries no token anyone could replay.
#
# Why this is a script and not a note in a plan: a fixture nobody can
# regenerate is a fixture that rots. Everything here has to be reproducible by
# someone who was not in the room — including which seed produced it.
#
# WIPES the test database on 5433. Nothing else may be using it.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO/tests/common"
cd "$REPO"

BOOK="${1:-}"
case "$BOOK" in
  playbook*) ;;
  "")  echo "usage: tests/backup/record.sh <book>   (e.g. playbook1)" >&2; exit 2 ;;
  *)   echo "[record] only playbook* is recorded; tempbook* is throwaway" >&2; exit 2 ;;
esac

# shellcheck source=tests/backup/lib.sh
source "$HERE/lib.sh"
backup_guard_db || exit 1

# "Already recorded" means the BUNDLE is there, not that the directory has
# anything in it. `README.md` is documentation that deliberately outlives a
# re-record — the bundle's own files are what must not be silently replaced —
# and treating it as a recording made the refusal fire on a directory holding
# nothing but a readme.
if [ -f "$HERE/$BOOK/manifest.json" ] || [ -f "$HERE/$BOOK/dump.sql" ] \
  || [ -d "$HERE/$BOOK/blobs" ]; then
  echo "[record] $HERE/$BOOK already holds a bundle." >&2
  echo "[record] Re-recording is deliberate: remove it first, and say in the" >&2
  echo "[record] commit why the old generation no longer serves." >&2
  exit 1
fi

SEED_STORAGE="$(mktemp -d /tmp/enoiko-record.XXXXXX)"
cleanup() {
  backup_stop
  backup_rm_scratch "$SEED_STORAGE"
}
trap cleanup EXIT

echo "=== a fresh database holding the scenario ======================"
# The same starting point `chain.sh` builds, from the same place: a fixture has
# to be the scenario the chain validates, or the two drift and the fixture
# stops meaning anything.
backup_seed_scenario "$SEED_STORAGE" /tmp/enoiko-record-server.log || exit 1

# Quiesce before snapshotting. A folder ETag is `id[..16]-tree_modified_at`,
# and the flush service bumps `tree_modified_at` to
# `GREATEST(NOW(), tree_modified_at + 1s)` when it drains — so dumping with
# rows still queued commits a fixture whose folder ETags move on the next boot
# of a restored instance, for no reason at all.
#
# Worse for a RESTORE than for an upgrade: a restored dump cannot notify,
# because `COPY` runs before the triggers are created, so those rows wait for
# the idle fallback rather than being drained promptly.
#
# `tests/upgrade/` has waited since it was written; this recorder did not, and
# `playbook1/dump.sql` carries undrained rows because of it — latent only
# while nothing here asserts a folder ETag.
srv_wait_for_tree_etag_drain "$DATABASE_URL" || exit 1

echo "=== capture it ================================================="
OXICLOUD_CONFIG="$COMMON/server.env" OXICLOUD_STORAGE_PATH="$SEED_STORAGE" \
  bash "$HERE/backup.sh" "$BOOK" || exit 1

# `backup create --destination D` writes `D/backup-<version>-<timestamp>/`,
# which is right for an operator taking many bundles into one directory and
# wrong for a fixture committed at a fixed path: the version is in the
# manifest, git holds the history, and a name that changes on every re-record
# breaks every reference to it and makes the diff read as a full rewrite.
#
# So the bundle becomes `tests/backup/<book>/` itself.
NESTED="$(find "$HERE/$BOOK" -maxdepth 1 -type d -name 'backup-*' | head -1)"
if [ -n "$NESTED" ]; then
  # `.` glob too — `manifest.json` and `dump.sql` are not hidden, but being
  # explicit costs nothing and a missed file here is a broken fixture.
  mv "$NESTED"/* "$HERE/$BOOK/" || { echo "[record] could not flatten the bundle" >&2; exit 1; }
  rmdir "$NESTED" || { echo "[record] $NESTED not empty after the move" >&2; exit 1; }
fi
BUNDLE="$HERE/$BOOK"

echo
echo "=== what was recorded =========================================="
du -sh "$BUNDLE"
echo "objects: $(find "$BUNDLE/blobs" -type f | wc -l | tr -d ' ')"

# A committed fixture must carry no credential it would be embarrassing to
# publish. The profile excludes those tables' data; this checks the RESULT
# rather than trusting the flag, because the check costs a grep and the
# failure costs a secret in git history for ever.
echo
echo "=== credential sweep ==========================================="
LEAKS=0
for pattern in 'refresh_token' 'app_password' 'device_code' 'magic_link'; do
  hits="$(grep -c "COPY auth.*$pattern\|INSERT INTO auth.*$pattern" "$BUNDLE/dump.sql" 2>/dev/null || true)"
  echo "  $pattern rows: ${hits:-0}"
  [ "${hits:-0}" != "0" ] && LEAKS=1
done
if [ "$LEAKS" != "0" ]; then
  echo "[record] a credential table carries DATA — not committing this" >&2
  exit 1
fi

echo
echo "[record] ✅ recorded $HERE/$BOOK"
echo "[record]    verify it restores under this build:"
echo "[record]      tests/backup/restore.sh $BOOK"
echo "[record]    then commit it — it is the bundle a LATER release must restore."
