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
#   CHAIN_KEEP_GREEN=1 tests/backup/chain.sh      # keep the green DB to poke at
#
# The green database is NOT promoted. Promotion is an operator's decision, and
# a test has no business making it.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO/tests/common"
cd "$REPO"

# shellcheck source=tests/backup/guard.sh
source "$HERE/guard.sh"
backup_guard_db || exit 1

# A storage root of its own, so the seeded instance's blobs cannot be confused
# with the restored instance's — the whole point of step 3.
# Declared before the trap is armed: `cleanup` reads `rc` to decide whether to
# keep the evidence, and an early exit would otherwise hit `set -u`.
rc=1
SEED_STORAGE="$(mktemp -d /tmp/enoiko-chain-seed.XXXXXX)"
GREEN_STORAGE="$(mktemp -d /tmp/enoiko-chain-green.XXXXXX)"

cleanup() {
  [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null
  wait "${SRV:-}" 2>/dev/null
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
    # The pointer goes with it: `restore.sh` reports a stale pointer clearly,
    # but a pointer to a directory that is gone is still worse than no pointer.
    if [ -n "${BUNDLE:-}" ]; then
      rm -rf "$(dirname "$BUNDLE")"
      rm -f "$HERE/.tempbook1-bundle"
    fi
  fi
  rm -rf "$SEED_STORAGE" "$GREEN_STORAGE"
}
trap cleanup EXIT

boot() {
  # $1 = storage root, $2 = DATABASE_URL, $3 = log file
  export BACKUP_STORAGE_PATH="$1"
  backup_guard_server_env || exit 1
  DATABASE_URL="$2" OXICLOUD_DB_CONNECTION_STRING="$2" \
    "$REPO/target/debug/enoiko" --config "$COMMON/server.env" > "$3" 2>&1 &
  SRV=$!
  for _ in $(seq 1 90); do
    curl -fsS "$BACKUP_BASE_URL/ready" >/dev/null 2>&1 && return 0
    command sleep 1
  done
  echo "[chain] server did not come up; last lines of $3:" >&2
  tail -20 "$3" >&2
  return 1
}

stop() {
  kill "$SRV" 2>/dev/null
  wait "$SRV" 2>/dev/null
  SRV=""
}

hurl_run() {
  hurl --variables-file "$REPO/tests/api/test.env" \
       --variables-file "$HERE/playbook.vars" \
       --variable "base_url=$BACKUP_BASE_URL" \
       --file-root "$REPO/tests" --test --jobs 1 "$1"
}

echo "=== 0. a fresh database ======================================="
bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || { echo "[chain] spawn-db failed" >&2; exit 1; }

echo "=== 1. seed the scenario ======================================"
boot "$SEED_STORAGE" "$DATABASE_URL" /tmp/enoiko-chain-seed.log || exit 1
hurl_run "$HERE/tempbook1.hurl" || { echo "[chain] seeding failed" >&2; exit 1; }
stop

echo "=== 2. back it up ============================================="
# The same two things the restore needs, for the same reasons: the storage
# entries come from `server.env` via OXICLOUD_CONFIG (an empty entry list means
# no backend to read objects FROM, just as it means none to write them to), and
# the storage root must be the SEED's — the objects are in the directory the
# seeded server filled.
OXICLOUD_CONFIG="$COMMON/server.env" OXICLOUD_STORAGE_PATH="$SEED_STORAGE" \
  bash "$HERE/backup.sh" tempbook1 || exit 1
BUNDLE="$(cat "$HERE/.tempbook1-bundle")"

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

echo "=== 3. restore into a green database AND a green backend ======"
# A different storage root on purpose: the restored instance must get its bytes
# from the BUNDLE, not from the directory the seed happened to fill. Sharing
# one root would let every content assertion pass without the import working at
# all — the exact vacuity this chain exists to rule out.
BACKUP_KEEP_GREEN=1 OXICLOUD_STORAGE_PATH="$GREEN_STORAGE" \
  bash "$HERE/restore.sh" tempbook1 || exit 1
# `restore.sh` leaves this beside the BUNDLE, not in `$HERE`.
GREEN_DB="$(cat "$(dirname "$BUNDLE")/.last-restore" 2>/dev/null || true)"
# Never let a missing name degrade into "some other database": an empty one
# makes the URL end in `/`, which resolves elsewhere without complaining.
[ -n "$GREEN_DB" ] || { echo "[chain] restore left no database name" >&2; exit 1; }

echo "=== 4. boot against the RESTORED pair ========================="
GREEN_URL="${DATABASE_URL%/*}/$GREEN_DB"
boot "$GREEN_STORAGE" "$GREEN_URL" /tmp/enoiko-chain-green.log || exit 1

echo "=== 5. validate =============================================="
hurl_run "$HERE/validate-tempbook1.hurl"
rc=$?
stop

# What a developer can run next.
#
# Printed on success as well as failure: the commands are how you work ON this
# suite, not only how you debug it. Someone who has just watched the chain pass
# is exactly the person about to want the pieces separately.
hints() {
  printf '\n\033[1mThe pieces, runnable on their own:\033[0m\n'
  cat <<HINTS
  just test-backup                        this whole chain
  just backup-check <bundle>              audit a bundle: structure + every object re-hashed
  tests/backup/backup.sh  tempbook1       take a bundle (throwaway, DR profile)
  tests/backup/backup.sh  playbook1       record the committed CI fixture (fixture profile)
  tests/backup/restore.sh tempbook1       restore the last bundle + verify it
  CHAIN_KEEP_GREEN=1 just test-backup     keep the restored database to poke at
  BACKUP_KEEP_GREEN=1 tests/backup/restore.sh tempbook1
                                          same, for a restore run on its own

  Driving the CLI by hand (what the lines above printed as they ran):
  enoiko backup create  --destination <dir> [--fixture]
  enoiko backup check   --bundle <dir> [--deep]
  enoiko backup restore --bundle <dir> --database <new-name> [--skip-blobs]
  enoiko backup verify  --bundle <dir> --database <name>

  A subcommand reads its config from OXICLOUD_CONFIG, NOT --config: that flag
  is parsed after the subcommand dispatch, so \`enoiko --config X backup …\`
  fails with "Unknown argument: backup".
HINTS
}

if [ "$rc" -eq 0 ]; then
  echo "[chain] ✅ the scenario survived a full backup → restore round trip"
  hints
else
  echo "[chain] ❌ validation failed against the restored instance" >&2
  echo "[chain]    green database: $GREEN_DB (re-run with CHAIN_KEEP_GREEN=1 to inspect)" >&2
  echo "[chain]    server log:     /tmp/enoiko-chain-green.log" >&2
  hints
fi
exit $rc
