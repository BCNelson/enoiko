#!/usr/bin/env bash
# =============================================================
# tests/backup/chain.sh — seed → backup → WIPE → restore → validate
# =============================================================
# The end-to-end proof that a bundle is a restore and not just a file:
#
#   1. seed a scenario through the API            (tempbook1.hurl)
#   2. take a bundle of it                        (backup.sh tempbook1)
#   3. restore it into a GREEN database + backend (restore.sh tempbook1)
#   4. boot a server against the restored pair
#   5. assert the scenario is all still there     (validate-tempbook1.hurl)
#
# Step 3 is what makes this a test rather than a demonstration: the validation
# runs against a database and a backend that were rebuilt from the bundle, not
# against the instance that was seeded. Nothing is carried across — the two
# hurl files share only the names in `playbook.vars`.
#
# Usage:
#   tests/backup/chain.sh                 # full chain
#   tests/backup/chain.sh --archive zip   # …and through a single-file archive
#   CHAIN_KEEP_GREEN=1 tests/backup/chain.sh      # keep the green DB to poke at
#
# `--archive zip` makes step 3 restore from a bundle UNPACKED FROM THE ARCHIVE
# rather than from the directory the backup wrote. That is the only way to
# prove the archive is sufficient on its own: packing a directory and then
# restoring from that same directory would pass with an empty archive.
#
# The green database is NOT promoted. Promotion is an operator's decision, and
# a test has no business making it.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO/tests/common"
cd "$REPO"

ARCHIVE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --archive) ARCHIVE="${2:-}"; shift 2 ;;
    *) echo "[chain] unknown argument: $1" >&2; exit 2 ;;
  esac
done
case "$ARCHIVE" in
  ""|zip) ;;
  *) echo "[chain] --archive takes 'zip' (see the plan's § Packaging)" >&2; exit 2 ;;
esac

# shellcheck source=tests/backup/lib.sh
source "$HERE/lib.sh"
backup_guard_db || exit 1

# A storage root of its own, so the seeded instance's blobs cannot be confused
# with the restored instance's — the whole point of step 3.
# Declared before the trap is armed: `cleanup` reads `rc` to decide whether to
# keep the evidence, and an early exit would otherwise hit `set -u`.
rc=1
SEED_STORAGE="$(mktemp -d /tmp/enoiko-chain-seed.XXXXXX)"
GREEN_STORAGE="$(mktemp -d /tmp/enoiko-chain-green.XXXXXX)"

cleanup() {
  backup_stop
  # The chain tells `restore.sh` to KEEP the green database — it has to, since
  # step 4 boots against it and `restore.sh` would otherwise drop it on its own
  # exit. Which makes dropping it this script's job.
  #
  # Same for the BUNDLE: `backup.sh` puts a tempbook under `mktemp -d` and
  # deliberately leaves it, because a bundle has to outlive the script that
  # wrote it for `restore.sh` to be runnable on its own. Nobody then owned it,
  # so every chain run leaked one — 12 directories and 4.4 MB had piled up in
  # /tmp before this was noticed. The chain drives the whole lifecycle, so the
  # chain cleans up after it.
  #
  # Kept on FAILURE, and on CHAIN_KEEP_GREEN=1, for the same reason the green
  # database is: a failed round trip is worth examining, and the bundle is half
  # the evidence. `backup check --bundle <dir> --deep` is what to run on it.
  if [ "${CHAIN_KEEP_GREEN:-0}" = "1" ] || [ "${rc:-1}" -ne 0 ]; then
    [ -n "${GREEN_DB:-}" ] && echo "[chain] keeping database $GREEN_DB"
    [ -n "${BUNDLE:-}" ] && echo "[chain] keeping bundle   $BUNDLE"
  else
    [ -n "${GREEN_DB:-}" ] && psql "$BACKUP_ADMIN_URL" -q \
      -c "DROP DATABASE IF EXISTS \"$GREEN_DB\" WITH (FORCE)" >/dev/null 2>&1
    # Remove the directories this script KNOWS it created, by the names it
    # recorded when it created them.
    #
    # It used to remove `$(dirname "$BUNDLE")` instead, on the assumption that
    # a bundle always sits inside a per-run `mktemp -d`. The `--archive` path
    # broke that assumption by pointing BUNDLE at the unpacked archive in
    # /tmp — so cleanup computed `/tmp` and ran `rm -rf /tmp`. macOS refused it
    # ("Operation not permitted") and that refusal is the only reason this was
    # a log line rather than a catastrophe.
    #
    # The lesson is not "check the dirname": it is that a deletion target must
    # be a path this script created and remembered, never one derived from
    # another variable at cleanup time.
    backup_rm_scratch "${BUNDLE_DEST:-}"
    backup_rm_scratch "${UNPACKED:-}"
    # The pointer goes with them: `restore.sh` reports a stale pointer clearly,
    # but a pointer to a directory that is gone is still worse than no pointer.
    rm -f "$HERE/.tempbook1-bundle" "$HERE/.last-restore"
  fi
  backup_rm_scratch "$SEED_STORAGE"
  backup_rm_scratch "$GREEN_STORAGE"
}
trap cleanup EXIT

echo "=== 1. a fresh database holding the scenario =================="
# Shared with `record.sh`, which needs exactly the same starting point before
# it captures a committed fixture — see `lib.sh`.
backup_seed_scenario "$SEED_STORAGE" /tmp/enoiko-chain-seed.log || exit 1

echo "=== 2. back it up ============================================="
# The same two things the restore needs, for the same reasons: the storage
# entries come from `server.env` via OXICLOUD_CONFIG (an empty entry list means
# no backend to read objects FROM, just as it means none to write them to), and
# the storage root must be the SEED's — the objects are in the directory the
# seeded server filled.
OXICLOUD_CONFIG="$COMMON/server.env" OXICLOUD_STORAGE_PATH="$SEED_STORAGE" \
  BACKUP_ARCHIVE="$ARCHIVE" bash "$HERE/backup.sh" tempbook1 || exit 1
BUNDLE="$(cat "$HERE/.tempbook1-bundle")"
# The disposable directory `backup.sh` made for this run, remembered NOW,
# while it is unambiguous — not recomputed from `$BUNDLE` later, which is what
# made cleanup try to delete /tmp.
BUNDLE_DEST="$(dirname "$BUNDLE")"
case "$BUNDLE_DEST" in
  /tmp/enoiko-tempbook1.*) ;;
  *)
    echo "[chain] refusing to treat '$BUNDLE_DEST' as this run's scratch directory" >&2
    exit 1
    ;;
esac

echo "=== 2b. WIPE the database the bundle came from ================"
# Ed's step, and it is not ceremony: it makes validating the wrong instance
# IMPOSSIBLE rather than unlikely. Everything after this point can only be
# reading what the restore rebuilt, because the original is gone — which is
# also the situation a DR restore is actually for.
#
# It very nearly mattered: the green database's name was being read from the
# wrong path, came back EMPTY, and step 4 would have booted against the seeded
# database and passed every assertion with no restore in the picture at all.
SOURCE_DB="${DATABASE_URL##*/}"
psql "$BACKUP_ADMIN_URL" -q -c "DROP DATABASE IF EXISTS \"$SOURCE_DB\" WITH (FORCE)" \
  || { echo "[chain] could not wipe the source database" >&2; exit 1; }
echo "[chain] dropped $SOURCE_DB"

if [ -n "$ARCHIVE" ]; then
  echo "=== 2c. unpack the ARCHIVE, and restore from THAT =============="
  # Throw the written directory away and rebuild from the archive alone. If
  # the archive were empty, or missing the blobs, or missing the manifest, the
  # restore below would fail — which it cannot do if the test restores from
  # the directory that was packed.
  ZIP="${BUNDLE}.zip"
  [ -f "$ZIP" ] || { echo "[chain] no archive at $ZIP" >&2; exit 1; }
  UNPACKED="$(mktemp -d /tmp/enoiko-chain-unzip.XXXXXX)"
  backup_rm_scratch "$BUNDLE"
  (cd "$UNPACKED" && unzip -q "$ZIP") || { echo "[chain] unzip failed" >&2; exit 1; }
  echo "[chain] unpacked $(du -sh "$ZIP" | cut -f1) archive → $UNPACKED"
  echo "$UNPACKED" > "$HERE/.tempbook1-bundle"
  BUNDLE="$UNPACKED"
fi

echo "=== 3. restore into a green database AND a green backend ======"
# A different storage root on purpose: the restored instance must get its bytes
# from the BUNDLE, not from the directory the seed happened to fill. Sharing
# one root would let every content assertion pass without the import working at
# all — the exact vacuity this chain exists to rule out.
BACKUP_KEEP_GREEN=1 OXICLOUD_STORAGE_PATH="$GREEN_STORAGE" \
  bash "$HERE/restore.sh" tempbook1 || exit 1
GREEN_DB="$(cat "$HERE/.last-restore" 2>/dev/null || true)"
# Never let a missing name degrade into "some other database": an empty one
# makes the URL end in `/`, which resolves elsewhere without complaining.
[ -n "$GREEN_DB" ] || { echo "[chain] restore left no database name" >&2; exit 1; }

echo "=== 4. boot against the RESTORED pair ========================="
GREEN_URL="${DATABASE_URL%/*}/$GREEN_DB"
backup_boot "$GREEN_STORAGE" "$GREEN_URL" /tmp/enoiko-chain-green.log || exit 1

echo "=== 5. validate =============================================="
backup_hurl "$HERE/validate-tempbook1.hurl"
rc=$?
backup_stop

if [ "$rc" -eq 0 ]; then
  echo "[chain] ✅ the scenario survived a full backup → restore round trip"
else
  echo "[chain] ❌ validation failed against the restored instance" >&2
  echo "[chain]    green database: $GREEN_DB (re-run with CHAIN_KEEP_GREEN=1 to inspect)" >&2
  echo "[chain]    server log:     /tmp/enoiko-chain-green.log" >&2
fi
exit $rc
