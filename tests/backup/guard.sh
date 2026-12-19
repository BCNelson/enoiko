#!/usr/bin/env bash
# =============================================================
# tests/backup/guard.sh — this suite's names for the shared harness
# =============================================================
# The guards themselves moved to `tests/common/server_harness.sh` and
# `tests/common/scratch_guard.sh` when `tests/upgrade/` became a second caller.
# Everything here is this suite's naming and its one constant — the port.
#
# Kept as a layer rather than renaming every call site: the names below appear
# across six scripts in this directory, and churning them to prove a point
# about naming would make the extraction's diff unreviewable. `run_cli`,
# `run_cli_env` and `_shorten` keep their names and come straight from the
# shared file.
# =============================================================

_backup_guard_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

BACKUP_SUITE_DIR="$_backup_guard_here"

# Set before sourcing: `scratch_guard.sh` requires SRV_SUITE_DIR and refuses to
# guess, since an unset one would collapse its allowlist to "anything".
SRV_SUITE_DIR="$BACKUP_SUITE_DIR"
SRV_LOG_TAG="backup"

# 8089 because 8086 is the sandbox and 8087 is the API suite's.
SRV_PORT="${BACKUP_SERVER_PORT:-8089}"

# shellcheck source=tests/common/server_harness.sh
source "$_backup_guard_here/../common/server_harness.sh"

BACKUP_TEST_DISCRIMINATOR="$SRV_TEST_DISCRIMINATOR"
BACKUP_DEFAULT_DB="$SRV_DEFAULT_DB"

backup_guard_db() {
  srv_guard_db || return 1
  export BACKUP_ADMIN_URL="$SRV_ADMIN_URL"
}

backup_guard_server_env() {
  SRV_STORAGE_PATH="${BACKUP_STORAGE_PATH:?backup_guard_server_env needs BACKUP_STORAGE_PATH}" \
    srv_guard_server_env || return 1
  export BACKUP_BASE_URL="$SRV_BASE_URL"
}

backup_rm_scratch() {
  srv_rm_scratch "$@"
}
