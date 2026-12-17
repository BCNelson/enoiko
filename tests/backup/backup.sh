#!/usr/bin/env bash
# tests/backup/backup.sh <book>
#
# Produce a bundle from the current test database.
#
#   tests/backup/backup.sh tempbook1    → a throwaway bundle under /tmp
#   tests/backup/backup.sh playbook1    → into tests/backup/playbook1/, the
#                                         committed fixture CI replays
#
# `tempbook*` is ephemeral: the backup→restore→validate chain creates it, uses
# it and discards it. `playbook*` is committed and lives forever, which is what
# makes it an upgrade-compatibility fixture — see
# `docs/plan/backup-and-restore.md` § The dataset is permanent.
#
# Seeding is NOT this script's job. If `<book>.hurl` exists it is the seed, and
# `tests/api/run.sh` drives it against a running server; this script only takes
# the picture.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
# shellcheck source=guard.sh
source "$HERE/guard.sh"

BOOK="${1:-}"
[ -n "$BOOK" ] || { echo "usage: tests/backup/backup.sh <book>   (e.g. playbook1)" >&2; exit 2; }
backup_guard_db || exit 1

cd "$REPO"

# A committed fixture takes the CI profile: plain-format dump (reviewable in a
# diff) with credential data excluded, because it is published permanently. A
# tempbook takes the DR profile, so the chain test exercises what an operator
# actually runs.
case "$BOOK" in
  playbook*)
    DEST="$HERE/$BOOK"
    PROFILE_FLAG="--fixture"
    ;;
  tempbook*)
    DEST="$(mktemp -d "/tmp/enoiko-$BOOK.XXXXXX")"
    PROFILE_FLAG=""
    ;;
  *)
    echo "[backup] unknown book kind: $BOOK (expected playbook* or tempbook*)" >&2
    exit 2
    ;;
esac

# "Already used" means a BUNDLE is there, not that the directory has anything
# in it. A committed fixture's directory also holds a `README.md` that
# deliberately outlives a re-record, and refusing on that made it impossible to
# re-record without deleting the documentation too — which is exactly what
# happened, twice.
if [ -f "$DEST/manifest.json" ] || [ -f "$DEST/dump.sql" ] || [ -d "$DEST/blobs" ] \
  || [ -n "$(find "$DEST" -maxdepth 1 -type d -name 'backup-*' 2>/dev/null | head -1)" ]; then
  echo "[backup] REFUSING: $DEST already holds a bundle." >&2
  echo "  A fixture generation is written once. Remove it deliberately if you" >&2
  echo "  mean to re-record: rm -rf $DEST" >&2
  exit 1
fi
mkdir -p "$DEST"

# Build through the shared wrapper rather than telling the operator to do it
# by hand: it streams to a fixed, tailable log and keeps the feature set
# (`--features dev`) identical to every other harness, so switching between
# them does not invalidate `target/` and force a full recompile.
REPO_ROOT="$REPO"
# shellcheck source=../common/cargo_build.sh
source "$REPO/tests/common/cargo_build.sh"
cargo_build_logged "Enoiko (debug)" --bin enoiko || { echo "[backup] build failed" >&2; exit 1; }
BIN="$REPO/target/debug/enoiko"
COMMON="$REPO/tests/common"

echo "[backup] database:    $DATABASE_URL"
echo "[backup] destination: $DEST"
# shellcheck disable=SC2086
# `BACKUP_ARCHIVE=zip` also packs the bundle into a single file beside it.
# The directory stays the bundle — the archive is what would leave the box.
ARCHIVE_FLAG=""
[ -n "${BACKUP_ARCHIVE:-}" ] && ARCHIVE_FLAG="--archive ${BACKUP_ARCHIVE}"

# shellcheck disable=SC2086  # both flags are deliberately word-split or empty
run_cli "$BIN" backup create --destination "$DEST" $PROFILE_FLAG $ARCHIVE_FLAG

BUNDLE="$(find "$DEST" -maxdepth 1 -type d -name 'backup-*' | head -1)"
[ -n "$BUNDLE" ] || { echo "[backup] no bundle was produced" >&2; exit 1; }

# Audit what was just written, re-hashing every object.
#
# On this side it is a WRITE check: the bundle's objects were copied out of a
# live backend seconds ago, so a mismatch here means the copy went wrong — a
# short read, a truncated write, a backend handing back the wrong bytes. Cheap
# to catch now, expensive to discover during a restore.
run_cli_env "OXICLOUD_CONFIG=$COMMON/server.env" \
  "$BIN" backup check --bundle "$BUNDLE" --deep \
  || { echo "[backup] the bundle it just wrote does not verify" >&2; exit 1; }

echo "[backup] bundle: $BUNDLE"

# Hand the path to `restore.sh` rather than making it search.
#
# A tempbook lives under a `mktemp -d` name nobody can reconstruct, and the
# obvious `find /tmp -maxdepth 1` does NOT find it: /tmp is a symlink to
# /private/tmp on macOS and `find` will not cross it without `-L`. A pointer
# file is deterministic on every platform.
echo "$BUNDLE" > "$HERE/.$BOOK-bundle"
