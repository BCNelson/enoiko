#!/usr/bin/env bash
# =============================================================
# tests/backup/lib.sh — what the backup suite's scripts share
# =============================================================
# `chain.sh` and `record.sh` both begin the same way: a fresh database, a
# server booted on this suite's own port, the scenario seeded through the API,
# the server stopped. That half was written twice before Ed pointed at it;
# this is the one copy.
#
# Sourced, never executed. Sources `guard.sh` in turn, so a caller gets the
# database guard and `run_cli` from here too.
# =============================================================

# shellcheck source=tests/backup/guard.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/guard.sh"

# Derive what the helpers need, rather than requiring the caller to have set
# it. `backup_boot` reads `$REPO`, `$COMMON` and `$HERE`, and a caller that
# forgot one got `REPO: unbound variable` from inside a function it did not
# write — which is a trap for the next script, not a mistake by this one.
# Defined only if absent, so a caller with its own values keeps them.
: "${HERE:=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
: "${REPO:=$(cd "$HERE/../.." && pwd)}"
: "${COMMON:=$REPO/tests/common}"

# Boot a server: $1 = storage root, $2 = DATABASE_URL, $3 = log file.
#
# Sets SRV to its pid. The port comes from `backup_guard_server_env`, which
# refuses 8086 — `server.env` deliberately omits the port, and the binary's
# fallback is the dev sandbox's.
backup_boot() {
  export BACKUP_STORAGE_PATH="$1"
  backup_guard_server_env || return 1
  # No startup jobs. The default set — `thumb_derived_import`,
  # `thumb_attached_import`, `transcode_import`, `backend_rechunk`, all with
  # `repair=true` — MUTATES storage for as long as it runs, and the validation
  # asserts that every consistency detector finds nothing. Those two cannot
  # both be true of a moving instance: one run reported
  # `manifest_refcount_mismatch` (stored 1, actual 0, reap_risk false) on a
  # 132-byte DERIVED object, which is a thumbnail being rewritten underneath
  # the check rather than anything the restore did wrong.
  #
  # Disabled here rather than worked around in the assertion, because a
  # consistency check wants a quiescent subject; whether a restored instance's
  # startup jobs behave is a different test from whether the restore was
  # faithful.
  DATABASE_URL="$2" OXICLOUD_DB_CONNECTION_STRING="$2" OXICLOUD_JOBS_STARTUP="" \
    "$REPO/target/debug/enoiko" --config "$COMMON/server.env" > "$3" 2>&1 &
  SRV=$!
  for _ in $(seq 1 90); do
    curl -fsS "$BACKUP_BASE_URL/ready" >/dev/null 2>&1 && return 0
    command sleep 1
  done
  echo "[backup] server did not come up; last lines of $3:" >&2
  tail -20 "$3" >&2
  return 1
}

backup_stop() {
  [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null
  wait "${SRV:-}" 2>/dev/null
  SRV=""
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
  backup_boot "$storage" "$DATABASE_URL" "$log" || return 1
  backup_hurl "$HERE/tempbook1.hurl" || {
    echo "[backup] seeding failed" >&2; return 1
  }
  backup_stop
}
