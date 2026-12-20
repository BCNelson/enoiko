#!/usr/bin/env bash
# =============================================================
# tests/upgrade/lib.sh — what the upgrade-safety scripts share
# =============================================================
# This suite boots the CURRENT binary against a committed fixture — a database
# dump plus a verbatim storage tree written by an earlier one — and asks
# whether anything observable changed.
#
# Uses the `srv_*` names from `tests/common/server_harness.sh` directly. The
# `backup_*` wrapper layer next door exists only to spare a shipped suite's
# call sites a rename; a new suite has no such debt.
#
# Sourced, never executed. See `docs/plan/upgrade-safety.md`.
# =============================================================

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO/tests/common"

# Required by scratch_guard, which refuses to guess: an unset SRV_SUITE_DIR
# would collapse its deletion allowlist to "anything".
SRV_SUITE_DIR="$HERE"
SRV_LOG_TAG="upgrade"
# `cargo_build.sh` reads REPO_ROOT inside `cargo_build_logged`, i.e. when the
# function is CALLED, not when the file is sourced — so it has to be a plain
# variable here rather than a `REPO_ROOT=… source …` prefix, which lasts only
# for the source itself and leaves the function reading an unset name under
# `set -u`.
REPO_ROOT="$REPO"
# 8091 — 8086 is the dev sandbox, 8087 the API suite, 8089 backup, 8090
# bundled-binary.
SRV_PORT="${UPGRADE_SERVER_PORT:-8091}"

# shellcheck source=tests/common/server_harness.sh
source "$COMMON/server_harness.sh"

CHECKER_CRATE="$HERE/../tools/upgrade-check"
CHECKER_BIN="$CHECKER_CRATE/target/debug/upgrade-check"

# ── building ────────────────────────────────────────────────

# The checker is its own crate on purpose: it speaks HTTP and needs nothing
# from the Enoiko lib, so it compiles in seconds instead of linking ~250k lines
# the way the `src/bin/*-hurl-helper` binaries do. That matters because this
# runs in CI on every PR.
upgrade_build_checker() {
  echo "[upgrade] building upgrade-check"
  ( cd "$CHECKER_CRATE" && cargo build --quiet ) || {
    echo "[upgrade] upgrade-check failed to build" >&2
    return 1
  }
  [ -x "$CHECKER_BIN" ] || {
    echo "[upgrade] upgrade-check binary missing at $CHECKER_BIN" >&2
    return 1
  }
}

# In CI the `build` job has already produced `enoiko-release` and the job
# downloads it, so building again would rebuild the whole server for nothing —
# which is the entire reason that artifact exists.
upgrade_build_server() {
  if [ "${BUILD_TARGET:-debug}" = "release" ]; then
    [ -x "$REPO/target/release/enoiko" ] || {
      echo "[upgrade] BUILD_TARGET=release but target/release/enoiko is missing" >&2
      return 1
    }
    echo "[upgrade] using the prebuilt release binary"
    return 0
  fi
  # shellcheck source=tests/common/cargo_build.sh
  source "$COMMON/cargo_build.sh"
  cargo_build_logged "Enoiko (debug)" --bin enoiko
}

# ── booting ─────────────────────────────────────────────────

# Startup jobs ENABLED, which is the opposite of what the backup suite does and
# the reason `srv_boot` makes the mode an explicit, named argument: here those
# jobs ARE the upgrade path. Disabling them would skip the step this suite
# exists to exercise.
upgrade_boot() {
  SRV_STARTUP_JOBS=default srv_boot "$1" "$2" "$3"
}

# Wait for the startup jobs to finish before asserting anything.
#
# A detector sweeping storage while `thumb_derived_import` is still writing
# reports a `manifest_refcount_mismatch` that is an artifact of the race — the
# exact spurious finding that made the backup suite disable startup jobs
# outright.
#
# Polls for "nothing is running", three times in a row rather than once,
# because `/ready` can answer before the job registry has started anything and
# a single zero would then mean "not yet", not "done".
upgrade_wait_for_jobs() {
  local token="$1" quiet=0
  for _ in $(seq 1 120); do
    local running
    running=$(curl -fsS -H "Authorization: Bearer $token" \
      "$SRV_BASE_URL/api/admin/jobs" 2>/dev/null \
      | jq '[.[] | select(.running)] | length' 2>/dev/null)
    if [ "${running:-x}" = "0" ]; then
      quiet=$((quiet + 1))
      [ "$quiet" -ge 3 ] && return 0
    else
      quiet=0
    fi
    command sleep 1
  done
  echo "[upgrade] startup jobs still running after 120s:" >&2
  curl -fsS -H "Authorization: Bearer $token" "$SRV_BASE_URL/api/admin/jobs" 2>/dev/null \
    | jq -r '.[] | select(.running) | "  running: \(.name)"' >&2
  return 1
}

# Wait for `storage.tree_etag_dirty` to drain.
#
# `tree_etag_flush_service` drains it every 500 ms and bumps each affected
# folder's `tree_modified_at` to `GREATEST(NOW(), tree_modified_at + 1s)`. A
# folder ETag is `id[..16]-tree_modified_at`, so capturing with rows still in
# that queue records an ETag the next boot will move for no reason at all.
upgrade_wait_for_tree_etag_drain() {
  local url="$1"
  for _ in $(seq 1 60); do
    local n
    n=$(psql "$url" -tAq -c "SELECT count(*) FROM storage.tree_etag_dirty" 2>/dev/null)
    [ "${n:-x}" = "0" ] && return 0
    command sleep 1
  done
  echo "[upgrade] tree_etag_dirty did not drain; folder ETags would be unstable" >&2
  return 1
}

# ── fixtures ────────────────────────────────────────────────

upgrade_fixture_dir() {
  echo "$HERE/$1"
}

# Everything a fixture must have before anything is booted from it. A missing
# half is said out loud rather than skipped: the likeliest cause is a
# half-finished capture, and silence would let it reach CI as "nothing to do".
upgrade_check_fixture_shape() {
  local dir="$1" name missing=0
  name="$(basename "$dir")"
  for part in db.sql storage expected.json fixture.vars; do
    if [ ! -e "$dir/$part" ]; then
      echo "[upgrade] $name is missing $part" >&2
      missing=1
    fi
  done
  return "$missing"
}

# Load a fixture's dump into a FRESH database, setting UPGRADE_TARGET_URL.
#
# Never into an existing one: a restore on top of live rows is how a test
# silently validates a mixture of two instances.
#
# Sets a variable rather than echoing the URL, because this function also
# prints progress and `$(...)  | tail -1` to separate the two is exactly the
# sort of fragile plumbing that reads a log line as a connection string.
upgrade_load_fixture_db() {
  local dir="$1" target="$2"
  UPGRADE_TARGET_URL=""

  # `psql ""` is not an error — libpq fills in every default, and the default
  # port is 5432. So an unset admin URL does not fail loudly here; it quietly
  # issues CREATE DATABASE against a developer's own cluster. Checked at the
  # point of USE because `srv_guard_db` setting it is a precondition this
  # function cannot see.
  if [ -z "${SRV_ADMIN_URL:-}" ]; then
    echo "[upgrade] SRV_ADMIN_URL is empty — srv_guard_db did not run." >&2
    echo "[upgrade] Refusing: psql with no connection string defaults to" >&2
    echo "[upgrade] localhost:5432, which is the dev pool." >&2
    return 1
  fi

  psql "$SRV_ADMIN_URL" -q -c "CREATE DATABASE \"$target\"" || {
    echo "[upgrade] could not create $target" >&2; return 1
  }
  local target_url="${DATABASE_URL%/*}/$target"
  run_cli psql "$target_url" -q --single-transaction \
    --set ON_ERROR_STOP=1 -f "$dir/db.sql" >/dev/null || {
    echo "[upgrade] loading $dir/db.sql into $target failed" >&2; return 1
  }
  UPGRADE_TARGET_URL="$target_url"
}

# Stage a COPY of the committed storage tree.
#
# The fixture is never mounted directly. The server writes to its storage root
# — thumbnails, rechunks, dedup staging — so a run against the committed tree
# would edit its own fixture, and the second run would be testing the first
# run's output.
upgrade_stage_storage() {
  local dir="$1" dest="$2"
  mkdir -p "$dest"
  # `.dedup_temp` is transient staging and `*.lock` are Tantivy's per-process
  # locks; both are excluded at capture, and excluded again here so a fixture
  # that predates that exclusion cannot carry a stale lock into a live
  # instance.
  ( cd "$dir/storage" && tar -cf - --exclude='.dedup_temp' --exclude='*.lock' . ) \
    | ( cd "$dest" && tar -xf - ) || {
    echo "[upgrade] staging storage from $dir failed" >&2; return 1
  }
}

# ── encryption at rest ──────────────────────────────────────

# Point the server at an ENCRYPTED storage entry, when the fixture has a key.
#
# A no-op for a fixture with no `key.b64`, so every caller can invoke it
# unconditionally and a plaintext fixture behaves exactly as before.
#
# Why this is wired by environment rather than by editing
# `tests/common/server.env`: `load_config_file` uses `dotenvy::from_filename`,
# which does NOT override variables already exported, so exporting here wins
# and the shared file stays untouched for every other suite.
#
# Only ONE entry is declared, which is what makes it the active one — entry 0
# of `OXICLOUD_STORAGE_ENTRIES` is the boot fallback, and `resolve_active_entry`
# otherwise reads `auth.admin_settings`. Declaring the encrypted entry alone
# avoids depending on a database row that the fixture's own dump would have to
# carry.
#
# The key is `aes-256-gcm:<base64 of 32 bytes>`. The LAST pair in the list is
# the write head and every pair is a read candidate, so a rotation window
# would be expressed by listing two — not needed yet.
#
# $1 = fixture directory, $2 = the storage root the entry should use.
upgrade_encryption_env() {
  local dir="$1" storage="$2"
  local key_file="$dir/key.b64"

  [ -f "$key_file" ] || return 0

  local key
  key="$(tr -d '\n\r' < "$key_file")"
  [ -n "$key" ] || {
    echo "[upgrade] $dir/key.b64 is empty" >&2
    return 1
  }

  export OXICLOUD_STORAGE_ENTRIES="local_enc"
  export OXICLOUD_STORAGE_local_enc_BACKEND="local"
  export OXICLOUD_STORAGE_local_enc_ROOT_DIR="$storage"
  export OXICLOUD_STORAGE_local_enc_ENCRYPTION_KEY="aes-256-gcm:$key"
  echo "[upgrade] storage entry 'local_enc' is ENCRYPTED (aes-256-gcm)"
}

# Whether a fixture is an encrypted one, for the scripts that must say so.
upgrade_is_encrypted() {
  [ -f "$1/key.b64" ]
}

# ── provenance ──────────────────────────────────────────────

# The Postgres a dump came from, so a run can say what it proved anything
# against. `server_version_num` is 160004 for 16.4; the major is the first
# component.
upgrade_pg_version_num() {
  LC_ALL=C psql "${1:-$DATABASE_URL}" -tAq \
    -c "SELECT current_setting('server_version_num')" 2>/dev/null
}

upgrade_pg_major() {
  local num
  num="$(upgrade_pg_version_num "${1:-$DATABASE_URL}")"
  [ -n "$num" ] && echo $((num / 10000))
}

# The schema version applied, for the fixture's provenance header.
upgrade_migration_head() {
  psql "${1:-$DATABASE_URL}" -tAq \
    -c "SELECT max(version)::text FROM public._sqlx_migrations" 2>/dev/null
}

# ── hurl ────────────────────────────────────────────────────

# This suite's own scenario, deliberately not shared with
# `tests/backup/tempbook1.hurl`: that one is pinned to what the backup chain
# validates, so growing it here would force a re-record of a committed bundle
# every time this suite gained a case.
# $1 = the .hurl file, $2 = the fixture directory whose vars to load.
upgrade_hurl() {
  local file="$1" dir="$2"
  hurl --variables-file "$REPO/tests/api/test.env" \
       --variables-file "$dir/fixture.vars" \
       --variable "base_url=$SRV_BASE_URL" \
       --file-root "$REPO/tests" --test --jobs 1 "$file"
}

# Scratch directories, under a path `srv_rm_scratch` will actually remove.
#
# NOT `mktemp -d -t name`: on macOS that lands in `$TMPDIR`
# (`/var/folders/…/T/`), which the deletion allowlist refuses — correctly, since
# it only permits what a suite creates. The result was a scratch tree the suite
# made and then could not clean up. An explicit `/tmp/enoiko-*` template is
# portable across macOS and GNU mktemp and matches the allowlist by
# construction.
upgrade_mktemp_dir() {
  mktemp -d "/tmp/enoiko-upgrade-$1.XXXXXX"
}

# The same, for a FILE — and for the same reason, which CI had to teach twice.
#
# `mktemp -t NAME` is portable only by accident. BSD/macOS treats NAME as a
# prefix and appends its own suffix; GNU REQUIRES the template to contain
# `XXXXXX` and fails outright without it. So `mktemp -t enoiko-upgrade-log`
# worked here and produced an EMPTY string on Linux, after which the server's
# output was redirected to nothing and `srv_boot` reported "server did not
# come up; last lines of :" — the empty path being the only clue, in a message
# that reads like the binary failed.
#
# Every scenario in the suite died that way on the first CI run: both replays
# and all seven damage cases, all at "could not run (exit 2)".
#
# `upgrade_mktemp_dir` already existed for the directory half of this trap.
# One helper for each, so the next caller cannot reintroduce it.
upgrade_mktemp_log() {
  mktemp "/tmp/enoiko-upgrade-$1.XXXXXX"
}

# A token for the fixture's admin, for the endpoints the shell drives itself.
upgrade_login() {
  local user="$1" pass="$2"
  curl -fsS -X POST "$SRV_BASE_URL/api/auth/login" \
    -H 'Content-Type: application/json' \
    -d "{\"username\":\"$user\",\"password\":\"$pass\"}" 2>/dev/null \
    | jq -r '.access_token // empty'
}

# Read a value out of a fixture's vars file, so the shell and hurl cannot
# disagree about who the admin is.
upgrade_var() {
  local dir="$1" key="$2"
  grep -m1 "^$key=" "$dir/fixture.vars" | cut -d= -f2-
}
