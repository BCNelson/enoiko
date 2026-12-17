#!/usr/bin/env bash
# tests/backup/guard-test.sh — does the deletion guard refuse what it must?
#
# Run by `tests/backup/run.sh` as the `guard` scenario, and worth running on
# its own after touching `guard.sh`:
#
#   tests/backup/guard-test.sh
#
# It exists because this suite once ran `rm -rf /tmp` — cleanup computed
# `$(dirname "$BUNDLE")` and the `--archive` path had pointed BUNDLE at an
# unpacked archive directly in /tmp. macOS refused the removal, and that
# refusal was the only thing between a log line and real damage.
#
# `rm` is replaced by a function that only records what it was asked to do, so
# this script cannot delete anything whatever the guard decides. That is the
# point: verifying a deletion guard should not require the ability to delete.
set -uo pipefail
cd "$(cd "$(dirname "$0")/../.." && pwd)"

ASKED=""
rm() { ASKED="$ASKED|$*"; }

source tests/backup/guard.sh

fail=0
# Buffered, not printed: `run.sh` already says `✅ guard`, and a passing test
# that narrates every case is noise in a four-scenario run. The detail is kept
# so a FAILING run can show all of it — including the cases that passed, which
# is what tells you whether the guard got stricter or looser.
LOG=""
note() { LOG="$LOG  $1"$'\n'; }

check_refused() {
  ASKED=""
  if backup_rm_scratch "$1" 2>/dev/null; then
    note "ACCEPTED (BAD): '$1'"
    fail=1
  elif [ -n "$ASKED" ]; then
    note "REFUSED BUT STILL CALLED rm (BAD): '$1' -> $ASKED"
    fail=1
  else
    note "refused: '$1'"
  fi
}

# Succeeds, but must NOT reach `rm`: an optional variable that is unset means
# "nothing to clean up", and the hazard was always `rm -rf ""` reaching rm.
check_noop() {
  ASKED=""
  if ! backup_rm_scratch "$1" 2>/dev/null; then
    note "FAILED (BAD, cleanup would fail a passing scenario): '$1'"
    fail=1
  elif [ -n "$ASKED" ]; then
    note "CALLED rm (BAD): '$1' -> $ASKED"
    fail=1
  else
    note "no-op: '$1'"
  fi
}

check_accepted() {
  ASKED=""
  if backup_rm_scratch "$1" 2>/dev/null; then
    note "accepted: '$1' -> rm$ASKED"
  else
    note "REFUSED (BAD): '$1'"
    fail=1
  fi
}

note "— must refuse (the first is the one that actually bit) —"
check_refused "/tmp"
check_refused "/"
check_refused "$HOME"
check_refused "/var/folders"
check_refused "relative/path"
check_refused "/tmp/enoiko-x/../../etc"
check_refused "/tmp/something-else"

note "— must be a no-op, without reaching rm —"
check_noop ""

note "— must accept —"
# A real existing scratch dir, so the `-e` branch is exercised; `rm` is the
# stub, so it is not actually removed.
scratch="$(mktemp -d /tmp/enoiko-guardtest.XXXXXX)"
check_accepted "$scratch"
check_accepted "$BACKUP_SUITE_DIR/.some-pointer"
rmdir "$scratch" 2>/dev/null

if [ "$fail" -ne 0 ]; then
  echo "GUARD HAS HOLES — every case, so the direction of the drift is visible:"
  printf '%s' "$LOG"
  exit 1
fi
# Silence is the pass. `VERBOSE=1` prints the cases anyway, for when the guard
# itself is what changed.
[ "${VERBOSE:-0}" = "1" ] && printf '%s' "$LOG"
exit 0
