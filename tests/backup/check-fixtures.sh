#!/usr/bin/env bash
# =============================================================
# tests/backup/check-fixtures.sh — audit the committed bundles where they lie
# =============================================================
# Every `tests/backup/playbook*/` through `enoiko backup check --deep`:
# structure, compatibility, the dump's checksum, the object SET against
# `blob_hash_sum`, and every object re-hashed against the name it is filed
# under.
#
# **No database, no server, no restore.** A bundle is self-describing and every
# object's name IS its content address, so this needs nothing but the directory
# and the binary — which makes it the one scenario that can run in CI before
# Postgres is even up, and the fastest way to learn that a fixture was damaged
# in the REPO rather than by the code: a bad merge, a truncated checkout, a
# well-meaning reformat of `dump.sql`.
#
# It is not a substitute for restoring them. A bundle can be perfectly intact
# and still fail to restore under a newer binary, which is the whole reason
# `playbook*` exists — `tests/backup/run.sh playbook1` is that test. This one
# answers the cheaper question first, so a damaged fixture does not look like a
# restore regression.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
cd "$REPO"

# shellcheck source=../common/cargo_build.sh
REPO_ROOT="$REPO"
source "$REPO/tests/common/cargo_build.sh"
cargo_build_logged "Enoiko (debug)" --bin enoiko || {
  echo "[fixtures] build failed" >&2
  exit 1
}
BIN="$REPO/target/debug/enoiko"

shopt -s nullglob
BOOKS=("$HERE"/playbook*/)
if [ ${#BOOKS[@]} -eq 0 ]; then
  echo "[fixtures] no committed fixtures to check" >&2
  exit 0
fi

fail=0
for book in "${BOOKS[@]}"; do
  name="$(basename "$book")"
  if [ ! -f "$book/manifest.json" ]; then
    # A directory under `playbook*` with no manifest is not a bundle. Said
    # rather than skipped: the likeliest cause is a half-finished re-record,
    # and silence would let it reach CI as "nothing to check".
    echo "[fixtures] ❌ $name has no manifest.json — not a bundle" >&2
    fail=1
    continue
  fi

  echo "[fixtures] $name"
  if "$BIN" backup check --bundle "$book" --deep; then
    echo "[fixtures] ✅ $name"
  else
    echo "[fixtures] ❌ $name failed its audit" >&2
    fail=1
  fi
  echo
done

if [ "$fail" -ne 0 ]; then
  echo "[fixtures] a committed fixture does not verify. Before suspecting the" >&2
  echo "[fixtures] code: check git for damage to the bundle itself —" >&2
  echo "[fixtures]   git log --oneline -- tests/backup/<book>" >&2
  echo "[fixtures]   git diff HEAD -- tests/backup/<book>" >&2
  exit 1
fi
echo "[fixtures] every committed bundle verifies"
