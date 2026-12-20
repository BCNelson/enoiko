#!/usr/bin/env bash
# =============================================================
# tests/backup/lib.sh — what the backup suite's scripts share
# =============================================================
# `chain.sh` and `record.sh` both begin the same way: a fresh database, a
# server booted on this suite's own port, the scenario seeded through the API,
# the server stopped. That half was written twice before Ed pointed at it;
# this is the one copy.
#
# The boot and guard primitives themselves now live in
# `tests/common/server_harness.sh`, shared with `tests/upgrade/`. What stays
# here is what is genuinely this suite's: the hurl invocation with
# `playbook.vars`, and the seed-a-scenario composition.
#
# Sourced, never executed. Sources `guard.sh` in turn, so a caller gets the
# database guard and `run_cli` from here too.
# =============================================================

# shellcheck source=tests/backup/guard.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/guard.sh"

# `HERE` is this suite's directory; `REPO` and `COMMON` are derived by the
# shared harness. Defined only if absent, so a caller with its own keeps them.
: "${HERE:=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"

# Boot a server: $1 = storage root, $2 = DATABASE_URL, $3 = log file.
#
# Startup jobs DISABLED: the default set mutates storage for as long as it
# runs, and this suite's validation asserts that every consistency detector
# finds nothing. Those two cannot both be true of a moving instance — the
# reasoning is on `srv_boot`, which is also where `tests/upgrade/` makes the
# opposite choice for the opposite reason.
backup_boot() {
  SRV_STARTUP_JOBS=disabled srv_boot "$1" "$2" "$3" || return 1
  export BACKUP_BASE_URL="$SRV_BASE_URL"
}

backup_stop() {
  srv_stop
}

# Run a hurl file against the booted server, with the suite's variables.
backup_hurl() {
  hurl --variables-file "$REPO/tests/api/test.env" \
       --variables-file "$HERE/playbook.vars" \
       --variable "base_url=$BACKUP_BASE_URL" \
       --file-root "$REPO/tests" --test --jobs 1 "$1"
}

# A fresh database holding the scenario: $1 = storage root, $2 = log file.
#
# Leaves the database seeded and NO server running, which is what both callers
# want next — one takes a throwaway bundle of it, the other records a committed
# fixture from it.
backup_seed_scenario() {
  local storage="$1" log="$2"
  bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || {
    echo "[backup] spawn-db failed" >&2; return 1
  }
  # Before anything is seeded: every caller of this function goes on to run
  # `backup create`, which shells out to pg_dump, and a client older than the
  # server aborts rather than dumping. Checked here so the message names the
  # mismatch instead of arriving as "pg_dump exited with exit status: 1" after
  # a seed and a boot.
  srv_guard_pg_dump || return 1
  backup_boot "$storage" "$DATABASE_URL" "$log" || return 1
  backup_hurl "$HERE/tempbook1.hurl" || {
    echo "[backup] seeding failed" >&2; return 1
  }
  backup_stop
}
