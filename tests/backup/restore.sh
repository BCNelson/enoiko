#!/usr/bin/env bash
# tests/backup/restore.sh <book> [--into <database>]
#
# Restore a book's bundle with the CURRENT binary and verify it.
#
#   tests/backup/restore.sh playbook1   → the upgrade-compatibility test: does
#                                         a bundle written by an older release
#                                         still restore under this build?
#   tests/backup/restore.sh tempbook1   → the chain test's restore step
#
# Restores into a NEW database and stops. It never promotes and never touches
# the database the bundle came from — the whole point of the green side.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
# shellcheck source=guard.sh
source "$HERE/guard.sh"

BOOK="${1:-}"
[ -n "$BOOK" ] || { echo "usage: tests/backup/restore.sh <book> [--into <db>]" >&2; exit 2; }
shift || true
TARGET=""
while [ $# -gt 0 ]; do
  case "$1" in
    --into) TARGET="${2:-}"; shift 2 ;;
    *) echo "[restore] unknown argument: $1" >&2; exit 2 ;;
  esac
done
backup_guard_db || exit 1
# Restoring needs a server to restore INTO, and this scenario seeds nothing —
# so it provisions only if nothing is listening, rather than `down -v`-ing a
# green database someone kept with BACKUP_KEEP_GREEN=1.
srv_ensure_db || exit 1

cd "$REPO"

# A playbook is committed here; a tempbook left its path behind when it was
# created, because its destination is a mktemp directory nobody can guess.
# A playbook is committed at a known path; a tempbook left a pointer behind
# when it was created, because its destination is a `mktemp -d` name.
case "$BOOK" in
  playbook*)
    # The committed fixture IS the book directory — `manifest.json` sitting in
    # it is what says so. The nested `backup-<version>-<timestamp>/` form is
    # still accepted, because that is what `backup create` produces for an
    # operator and a bundle copied in by hand will have that shape.
    if [ -f "$HERE/$BOOK/manifest.json" ]; then
      BUNDLE="$HERE/$BOOK"
    else
      BUNDLE="$(find "$HERE/$BOOK" -maxdepth 1 -type d -name 'backup-*' 2>/dev/null | head -1)"
      [ -n "$BUNDLE" ] || { echo "[restore] no committed bundle under $HERE/$BOOK" >&2; exit 1; }
    fi
    ;;
  tempbook*)
    POINTER="$HERE/.$BOOK-bundle"
    [ -f "$POINTER" ] || { echo "[restore] no $BOOK bundle recorded — run tests/backup/backup.sh $BOOK first" >&2; exit 1; }
    BUNDLE="$(cat "$POINTER")"
    [ -d "$BUNDLE" ] || { echo "[restore] $BOOK pointer is stale: $BUNDLE no longer exists" >&2; exit 1; }
    ;;
  *) echo "[restore] unknown book kind: $BOOK" >&2; exit 2 ;;
esac
SEARCH="$(dirname "$BUNDLE")"

# A fresh name per run: these scripts share one server with everything else,
# and a restore never writes into a database that already exists.
[ -n "$TARGET" ] || TARGET="enoiko_${BOOK}_$(date +%s)_$$"

# Build through the shared wrapper rather than telling the operator to do it
# by hand: it streams to a fixed, tailable log and keeps the feature set
# (`--features dev`) identical to every other harness, so switching between
# them does not invalidate `target/` and force a full recompile.
COMMON="$REPO/tests/common"
REPO_ROOT="$REPO"
# shellcheck source=../common/cargo_build.sh
source "$REPO/tests/common/cargo_build.sh"
cargo_build_logged "Enoiko (debug)" --bin enoiko || { echo "[restore] build failed" >&2; exit 1; }
BIN="$REPO/target/debug/enoiko"

# A storage root for the imported objects.
#
# Without one the CLI falls back to the configured `storage.root_dir`, which in
# a bare checkout is the repo's own `./storage` — so `tests/backup/restore.sh
# playbook1` would quietly import a fixture's blobs into the working tree. The
# caller may name one (the chain does, to keep the restored instance's bytes
# apart from the seeded instance's); otherwise it is a temp directory that goes
# away with the run.
if [ -z "${OXICLOUD_STORAGE_PATH:-}" ]; then
  OWN_STORAGE="$(mktemp -d "/tmp/enoiko-restore-$BOOK.XXXXXX")"
  export OXICLOUD_STORAGE_PATH="$OWN_STORAGE"
fi

cleanup() {
  # A storage root this script created is this script's to remove.
  backup_rm_scratch "${OWN_STORAGE:-}"
  # The green database is a test artifact. Dropped unless the caller asked to
  # keep it for inspection, which is what a failing CI run wants.
  if [ "${BACKUP_KEEP_GREEN:-0}" = "1" ]; then
    echo "[restore] keeping $TARGET (BACKUP_KEEP_GREEN=1)"
  else
    psql "$BACKUP_ADMIN_URL" -q -c "DROP DATABASE IF EXISTS \"$TARGET\" WITH (FORCE)" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

echo "[restore] bundle:   $BUNDLE"
echo "[restore] database: $TARGET"
echo "[restore] binary:   $("$BIN" --version 2>/dev/null | head -1)"

# `OXICLOUD_CONFIG`, not `--config`: the flag is parsed AFTER the subcommand
# dispatch (`main.rs:244-247` says so outright), so `enoiko --config X backup
# restore` dies with "Unknown argument: backup". A subcommand takes its pinned
# config from the environment variable.
#
# It is needed at all because without it `OXICLOUD_STORAGE_ENTRIES` is unset,
# the entry list is empty, and the blob import has no backend to import into.
#
# It does not fight the caller over where those bytes land: `server.env`
# deliberately omits `OXICLOUD_STORAGE_PATH` (its line 3), and `local_main`'s
# root falls back to it — so the chain's green storage root still decides.
# Validate the BUNDLE before trusting it — Ed's point, and the ordering that
# makes it useful: a restore that fails halfway has already created a database
# and written objects, while a refusal here costs nothing and names the
# problem. `--deep` because a committed playbook has sat at rest for releases,
# which is exactly where bit-rot lives.
run_cli_env "OXICLOUD_CONFIG=$COMMON/server.env" \
  "$BIN" backup check --bundle "$BUNDLE" --deep \
  || { echo "[restore] the bundle does not verify — not restoring it" >&2; exit 1; }

run_cli_env "OXICLOUD_CONFIG=$COMMON/server.env" \
  "$BIN" backup restore --bundle "$BUNDLE" --database "$TARGET"
run_cli_env "OXICLOUD_CONFIG=$COMMON/server.env" \
  "$BIN" backup verify --bundle "$BUNDLE" --database "$TARGET"

echo "[restore] ✅ $BOOK restores and verifies under this build"
# Hand the name onward so a validate step can point a server at it.
#
# In the suite directory, not beside the bundle: a bundle can be anywhere —
# the unpacked copy of an archive lives directly in /tmp — and writing a
# dotfile next to it means writing into /tmp, or worse into a committed
# fixture. `.last-restore` is gitignored here.
echo "$TARGET" > "$HERE/.last-restore"
