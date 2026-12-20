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


# ─────────────────────────────────────────────────────────────
# The DATABASE guard — which server a suite may create and drop on
# ─────────────────────────────────────────────────────────────
# Untested until a real hole reached CI. `.github/workflows/ci.yml` sets a
# workflow-wide `DATABASE_URL: postgres://postgres:postgres@localhost/oxicloud_test`
# — it contains the test discriminator and names NO PORT, and a URL with no
# port is port 5432. The guard checked for the literal `:5432/`, so it admitted
# the one spelling that matters, and the upgrade suite issued CREATE DATABASE
# against 5432 in CI. On a developer's machine that is their own cluster.
#
# Every spelling of the dev pool is pinned here, including the two that were
# found by this test rather than by reading the code.

db_refuses() {
  local label="$1" url="$2"
  if ( DATABASE_URL="$url" backup_guard_db >/dev/null 2>&1 ); then
    LOG+="  ACCEPTED (must refuse): $label — $url"$'\n'
    fail=1
  else
    LOG+="  refuses: $label"$'\n'
  fi
}

db_accepts() {
  local label="$1" url="$2"
  if ( DATABASE_URL="$url" backup_guard_db >/dev/null 2>&1 ); then
    LOG+="  accepts: $label"$'\n'
  else
    LOG+="  REFUSED (must accept): $label — $url"$'\n'
    fail=1
  fi
}

LOG+="  — port 5432, in every spelling —"$'\n'
# THE regression, verbatim from the CI workflow.
db_refuses "the CI shape: no port at all" "postgres://postgres:postgres@localhost/oxicloud_test"
db_refuses "an explicit :5432" "postgres://u:p@localhost:5432/oxicloud_test"
db_refuses "no port, numeric host" "postgres://u:p@127.0.0.1/oxicloud_test"
# No `@` at all: `${url#*@}` returned the whole string, so the port came out
# empty and matched nothing. Found by this test.
db_refuses "no port and no credentials" "postgres://localhost/oxicloud_test"

LOG+="  — and what must keep working —"$'\n'
db_accepts "the test pool on 5433" "postgres://oxicloud_test:oxicloud_test@localhost:5433/oxicloud_test"
db_accepts "an explicit non-default port" "postgres://u:p@localhost:6543/oxicloud_test"
# Empty must FALL BACK to the test pool rather than be refused: the CI jobs set
# `DATABASE_URL: ""` precisely so the harness ignores the workflow-wide value.
db_accepts "an empty URL, falling back to the test pool" ""

LOG+="  — the discriminator —"$'\n'
db_refuses "a database that is not a test one" "postgres://u:p@localhost:5433/production"
# KNOWN AND ACCEPTED: a substring test, so a name merely containing the
# discriminator passes. Deliberate parity with
# `integration_test_support::test_db_url` — one rule in two languages beats two
# that drift, and the risk traded away is a production database named this way.
db_accepts "a name that merely contains the discriminator" \
  "postgres://u:p@localhost:5433/notoxicloud_testish_prod"


# ─────────────────────────────────────────────────────────────
# The pg_dump VERSION guard
# ─────────────────────────────────────────────────────────────
# pg_dump refuses to dump a server newer than itself. CI hit this exactly:
# `docker-compose.test.yml` runs postgres:18.2-alpine while ubuntu-22.04 ships
# the 14 client, so the chain died with "server version: 18.2; pg_dump
# version: 14.25" AFTER seeding a database and booting a server.
#
# BOTH tools are stubbed, so these cases need no database and this scenario
# keeps its "no DB required" contract. The real versions on the machine are
# irrelevant to the comparison being tested — and on a developer box they are
# usually matched, which is why the mismatch only ever showed up in CI.

pgdump_case() {
  local label="$1" server="$2" client="$3" want="$4"
  local stubs
  stubs="$(mktemp -d /tmp/enoiko-guardtest-pg.XXXXXX)"
  printf '#!/usr/bin/env bash\necho %s\n' "$server" > "$stubs/psql"
  printf '#!/usr/bin/env bash\necho "pg_dump (PostgreSQL) %s"\n' "$client" > "$stubs/pg_dump"
  chmod +x "$stubs/psql" "$stubs/pg_dump"

  local got=accept
  ( PATH="$stubs:$PATH" DATABASE_URL="postgres://u:p@localhost:5433/oxicloud_test" \
      srv_guard_pg_dump >/dev/null 2>&1 ) || got=refuse

  if [ "$got" = "$want" ]; then
    LOG+="  $want: $label"$'\n'
  else
    LOG+="  WRONG ($got, wanted $want): $label"$'\n'
    fail=1
  fi
  rm -rf "$stubs"
}

LOG+="  — pg_dump versus the server it must dump —"$'\n'
# THE regression, with CI's exact numbers.
pgdump_case "client 14 against an 18 server" 180002 "14.25 (Ubuntu 14.25-1.pgdg22.04+1)" refuse
pgdump_case "client 18 against an 18 server" 180002 "18.4 (Homebrew)" accept
# Newer is explicitly fine: only OLDER is refused by Postgres, so only older
# may be refused here. Getting this backwards would block every developer who
# keeps a current client against the pinned test container.
pgdump_case "client 19 against an 18 server" 180002 "19.0" accept
# A version string this cannot parse must DEGRADE, not block: refusing on an
# unreadable version turns an unfamiliar build of pg_dump into a hard stop.
pgdump_case "an unparseable client version" 180002 "not-a-version" accept


# ─────────────────────────────────────────────────────────────
# Portability traps the local platform cannot show you
# ─────────────────────────────────────────────────────────────
# `mktemp -t NAME` is portable only by accident: BSD/macOS treats NAME as a
# prefix and appends a suffix, while GNU REQUIRES `XXXXXX` and fails with
# "too few X's in template", printing NOTHING. A caller then holds an empty
# path.
#
# Every scenario of the upgrade suite failed that way on its first CI run —
# both replays and all seven damage cases — reporting "server did not come up"
# while the real fault was one missing suffix in the harness. A grep is the
# only check that can catch this on a Mac, because on a Mac the call works.
LOG+="  — mktemp templates —"$'\n'
# Only a template with NO `XXXXXX` is broken: GNU accepts `-t foo.XXXXXX`
# (deprecated, but it resolves against $TMPDIR and returns a path), and macOS
# treats the whole thing as a prefix. It is the missing suffix that yields
# nothing. This file is excluded because it necessarily contains the string it
# is looking for.
if bad=$(grep -rn "mktemp -t [^ ]*" "$REPO/tests" --include="*.sh" 2>/dev/null |
           grep -v "XXX" | grep -v "guard-test.sh:" |
           # Comments and error messages NAME the trap on purpose — the
           # helper's docstring and `srv_boot`'s own diagnostic both quote it.
           grep -vE ':[[:space:]]*#' | grep -v 'echo '); then
  LOG+="  FOUND \`mktemp -t\`, which yields an EMPTY path on GNU:"$'\n'
  while IFS= read -r line; do LOG+="    $line"$'\n'; done <<< "$bad"
  fail=1
else
  LOG+="  none: every template carries its own XXXXXX"$'\n'
fi

# And the guard that names it when it happens anyway. Without this, an empty
# log path surfaces as `line NNN: : No such file or directory` followed by
# `tail: cannot open ''` — which reads like the binary failed to start.
if ( SRV_STARTUP_JOBS=disabled SRV_PORT=8099 SRV_STORAGE_PATH=/tmp \
       srv_boot /tmp "postgres://u:p@localhost:5433/oxicloud_test" "" \
       >/dev/null 2>&1 ); then
  LOG+="  ACCEPTED an empty log path"$'\n'
  fail=1
else
  LOG+="  refuses an empty log path"$'\n'
fi

if [ "$fail" -ne 0 ]; then
  echo "GUARD HAS HOLES — every case, so the direction of the drift is visible:"
  printf '%s' "$LOG"
  exit 1
fi
# Silence is the pass. `VERBOSE=1` prints the cases anyway, for when the guard
# itself is what changed.
[ "${VERBOSE:-0}" = "1" ] && printf '%s' "$LOG"
exit 0
