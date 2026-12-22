#!/usr/bin/env bash
# =============================================================
# tests/common/server_harness.sh — boot the built binary, safely, for a suite
# =============================================================
# Two suites now need the same four things: refuse to touch a database that is
# not plainly a test one, refuse to boot on the dev sandbox's port, start the
# binary against a chosen database and storage root, and print the commands it
# runs so the output doubles as documentation.
#
# It began in `tests/backup/`, where `chain.sh` and `record.sh` had written the
# boot half twice. `tests/upgrade/` is the second caller, so it lives here
# rather than being copied a third time.
#
# Sourced, never executed. Sources `scratch_guard.sh` in turn, so a caller gets
# `srv_rm_scratch` from here too.
#
# A suite sets, before calling anything:
#   SRV_SUITE_DIR  its own directory (for scratch_guard's allowlist)
#   SRV_LOG_TAG    short name for messages, e.g. `backup`, `upgrade`
#   SRV_PORT       the port it boots on — never 8086
# =============================================================

_srv_harness_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck source=tests/common/scratch_guard.sh
source "$_srv_harness_here/scratch_guard.sh"

: "${SRV_LOG_TAG:=harness}"

# Derive what the helpers need rather than requiring the caller to have set it.
# `srv_boot` reads `$REPO` and `$COMMON`, and a caller that forgot one got
# `REPO: unbound variable` from inside a function it did not write — a trap for
# the next script, not a mistake by this one. Defined only if absent, so a
# caller with its own values keeps them.
: "${COMMON:=$_srv_harness_here}"
: "${REPO:=$(cd "$_srv_harness_here/../.." && pwd)}"

# The same discriminator `integration_test_support::test_db_url` uses, for the
# same reason: one rule, enforced in both languages, rather than two rules that
# drift.
SRV_TEST_DISCRIMINATOR="oxicloud_test"

# The default comes from `tests/common/server.env`, which the API harness
# already treats as the single source of truth for connection details. A second
# copy here would be one more place to update when the test port moves — and
# the copy nobody remembers is the one a guard reads.
SRV_DEFAULT_DB="$(
  grep -m1 '^OXICLOUD_DB_CONNECTION_STRING=' "$_srv_harness_here/server.env" |
    cut -d= -f2-
)"

# Resolve and validate the database this run may touch.
#
# Deliberately does NOT fall back to the ambient `DATABASE_URL` silently: if an
# operator has one exported for their sandbox, inheriting it is precisely the
# accident this exists to prevent. An explicitly-passed test URL is honoured;
# anything else is refused with the reason.
srv_guard_db() {
  local url="${DATABASE_URL:-$SRV_DEFAULT_DB}"

  if [[ "$url" != *"$SRV_TEST_DISCRIMINATOR"* ]]; then
    cat >&2 <<EOF
[$SRV_LOG_TAG] REFUSING to run against: $url

  These scripts dump, create and DROP databases. That URL does not contain
  '$SRV_TEST_DISCRIMINATOR', so it is not recognisably a test database —
  and running here could back up, or destroy, a live or sandbox instance.

  Either unset DATABASE_URL to use the test pool on 5433:
      $SRV_DEFAULT_DB
  or point it at a database whose name says it is for tests.
EOF
    return 1
  fi

  # The PORT, resolved rather than pattern-matched.
  #
  # This used to test for the literal `:5432/`, which misses the far more
  # dangerous spelling: a URL with NO port at all. `postgres://u@localhost/db`
  # IS port 5432 — libpq fills in the default — and it sailed through a check
  # that reads as "refuses the dev pool".
  #
  # Not hypothetical. `.github/workflows/ci.yml` sets a workflow-wide
  # `DATABASE_URL: postgres://postgres:postgres@localhost/oxicloud_test`, which
  # contains the test discriminator and names no port, so this guard admitted
  # it and the suite tried to CREATE DATABASE on 5432 in CI. On a developer's
  # machine that is their own cluster, possibly with real data.
  # Scheme first, THEN credentials. `${url#*@}` alone is wrong for a URL with
  # no credentials at all — `postgres://localhost/oxicloud_test` has no `@`, so
  # it came back unchanged and the extraction yielded an empty port, which
  # matched nothing and was admitted. Found by the guard's own test.
  #
  # `##*@` rather than `#*@` so a password containing `@` splits at the last
  # one, which is where the host actually begins.
  local hostport="${url#*://}"
  hostport="${hostport##*@}"
  hostport="${hostport%%/*}"
  local port
  case "$hostport" in
    *:*) port="${hostport##*:}" ;;
    # No colon: libpq's default applies, and the default is the dev pool.
    *) port="5432 (implicit — the URL names none)" ;;
  esac

  case "$port" in
    5432*)
      cat >&2 <<EOF
[$SRV_LOG_TAG] REFUSING: $url resolves to port $port — the DEV pool.

  The test pool is 5433. 5432 is where a developer's own instance lives, and
  these scripts CREATE and DROP databases: they are not safe to point there.

  A URL with no explicit port is port 5432, which is why this refuses one.
  Either unset DATABASE_URL to use:
      $SRV_DEFAULT_DB
  or name the port explicitly.
EOF
      return 1
      ;;
  esac

  export DATABASE_URL="$url"
  # Same server, maintenance database — CREATE/DROP DATABASE cannot be issued
  # from inside the database it targets.
  export SRV_ADMIN_URL="${url%/*}/postgres"
  return 0
}

# `pg_dump` must be at least as new as the server it dumps.
#
# Postgres enforces this absolutely: pg_dump refuses a server newer than
# itself and says so, rather than producing a partial dump. The failure is
# therefore safe — but it arrives in the MIDDLE of a chain, as
# "backup failed: Internal Error: pg_dump exited with exit status: 1", by which
# point a database has been seeded and a server booted for nothing.
#
# Not hypothetical: `docker-compose.test.yml` runs postgres:18.2-alpine while
# ubuntu-22.04 ships the 14 client, so CI failed exactly this way. The same
# mismatch is waiting for anyone whose distro client is older than the test
# container, which is most of them.
#
# Checked against the SERVER rather than against a pinned number, so bumping
# the compose image cannot leave a stale expectation behind.
srv_guard_pg_dump() {
  local url="${DATABASE_URL:?srv_guard_pg_dump needs a guarded DATABASE_URL}"

  command -v pg_dump >/dev/null 2>&1 || {
    echo "[$SRV_LOG_TAG] pg_dump is not on PATH." >&2
    return 1
  }

  local server_num
  # LC_ALL=C for the same reason as below: the value is a number, but a
  # NOTICE or a warning on the same stream is translated, and this reads what
  # comes back rather than showing it.
  server_num="$(LC_ALL=C psql "$url" -tAc 'SHOW server_version_num' 2>/dev/null |
    tr -d '[:space:]')"
  if [ -z "$server_num" ]; then
    # Not fatal: the caller may be about to create the database this URL
    # names. A version that cannot be read is not a version that disagrees.
    echo "[$SRV_LOG_TAG] could not read server_version_num — skipping the pg_dump check" >&2
    return 0
  fi
  local server_major=$(( server_num / 10000 ))

  # `pg_dump (PostgreSQL) 18.2 (Ubuntu …)` → 18
  #
  # `LC_ALL=C` because this PARSES the output: the version banner and every
  # diagnostic around it are translated, so a developer with a French or
  # German locale would feed this regex a sentence it was not written for.
  # Any command whose output is read rather than shown gets the same
  # treatment.
  local dump_major
  dump_major="$(LC_ALL=C pg_dump --version 2>/dev/null |
    sed -E 's/.*PostgreSQL\) ([0-9]+).*/\1/')"
  case "$dump_major" in
    '' | *[!0-9]*)
      echo "[$SRV_LOG_TAG] could not parse pg_dump --version — skipping the check" >&2
      return 0
      ;;
  esac

  if [ "$dump_major" -lt "$server_major" ]; then
    cat >&2 <<EOF
[$SRV_LOG_TAG] pg_dump $dump_major cannot dump a PostgreSQL $server_major server.

  pg_dump refuses to dump a server newer than itself, so this would fail
  mid-chain after seeding a database and booting a server for nothing.

  The test container is postgres:18.2 (tests/common/docker-compose.test.yml).
  Install a matching client and put it FIRST on PATH — the backup CLI invokes
  a bare \`pg_dump\`, so PATH order is what decides:

      sudo apt-get install -y postgresql-client-$server_major
      export PATH=/usr/lib/postgresql/$server_major/bin:\$PATH

  macOS, with Homebrew:
      brew install postgresql@$server_major
      export PATH="\$(brew --prefix postgresql@$server_major)/bin:\$PATH"
EOF
    return 1
  fi
  return 0
}

# Make sure a database is REACHABLE, provisioning one only if it is not.
#
# `spawn-db.sh` begins with `down -v`, so calling it unconditionally destroys
# whatever is there. That is right for a scenario that seeds its own data and
# wrong for one that only needs a server to restore INTO — notably
# `BACKUP_KEEP_GREEN=1 restore.sh`, whose whole point is a database left behind
# for inspection.
#
# So: probe first, spawn only on absence. Idempotent, and safe to call from a
# scenario that may or may not be the first to run.
#
# Why this exists at all: `restore.sh` guarded its URL and then assumed a
# server was already up, which held only because `run.sh` happens to order
# `chain` before `playbook1`. `run.sh playbook1` on a clean machine — the
# invocation run.sh's own usage advertises for validating the committed
# fixture — died with a pool timeout, and the comment claiming the scenarios
# "each provision their own" was false for exactly this one.
srv_ensure_db() {
  local url="${DATABASE_URL:?srv_ensure_db needs a guarded DATABASE_URL}"
  local hostport="${url#*://}"
  hostport="${hostport##*@}"
  hostport="${hostport%%/*}"
  local host="${hostport%%:*}"
  local port="${hostport##*:}"
  [ "$port" = "$host" ] && port=5432

  if nc -z "$host" "$port" 2>/dev/null; then
    echo "[$SRV_LOG_TAG] database already reachable on $host:$port"
    return 0
  fi

  echo "[$SRV_LOG_TAG] nothing on $host:$port — provisioning"
  bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || {
    echo "[$SRV_LOG_TAG] spawn-db failed" >&2
    return 1
  }
}

# Port and storage root for a server a suite boots.
#
# `tests/common/server.env` deliberately omits `OXICLOUD_SERVER_PORT` and
# `OXICLOUD_STORAGE_PATH` — its line 3 says each suite sets them to avoid
# conflicts. Omitting them is not harmless: the binary then falls back to
# **8086, which is where a developer's own instance runs**. A harness that
# boots there either fights the sandbox for the port or, worse, wins.
#
# Allocated so far: 8086 sandbox, 8087 API suite, 8089 backup, 8090
# bundled-binary, 8091 upgrade.
srv_guard_server_env() {
  export OXICLOUD_SERVER_PORT="${SRV_PORT:?srv_guard_server_env needs SRV_PORT}"
  export OXICLOUD_STORAGE_PATH="${SRV_STORAGE_PATH:?srv_guard_server_env needs SRV_STORAGE_PATH}"

  if [ "$OXICLOUD_SERVER_PORT" = "8086" ]; then
    echo "[$SRV_LOG_TAG] REFUSING to boot on 8086 — that is the dev sandbox's port." >&2
    return 1
  fi
  export SRV_BASE_URL="http://localhost:$OXICLOUD_SERVER_PORT"
  return 0
}

# Boot a server: $1 = storage root, $2 = DATABASE_URL, $3 = log file.
#
# Sets SRV to its pid. The port comes from `srv_guard_server_env`, which
# refuses 8086.
#
# `SRV_STARTUP_JOBS` must be named explicitly — there is no default, because
# the two suites want opposite things and neither should inherit the other's:
#
#   disabled  the default startup set (`thumb_derived_import`,
#             `thumb_attached_import`, `transcode_import`, `backend_rechunk`,
#             all `repair=true`) MUTATES storage for as long as it runs, and a
#             consistency assertion wants a quiescent subject. One backup run
#             reported `manifest_refcount_mismatch` (stored 1, actual 0) on a
#             132-byte DERIVED object — a thumbnail being rewritten underneath
#             the check rather than anything the restore did wrong.
#   default   leave the set alone, because those jobs ARE the upgrade path: an
#             upgrade test that disabled them would skip the migration step it
#             exists to exercise.
srv_boot() {
  local storage="$1" db_url="$2" log="$3"

  # An empty log path is a CALLER bug, and it has to be named as one.
  #
  # `mktemp -t NAME` yields nothing on GNU (it demands `XXXXXX`), so a caller
  # that used it handed an empty path, the redirect below failed with
  # `line 315: : No such file or directory`, and this function then reported
  # "server did not come up; last lines of :" followed by
  # `tail: cannot open ''`. Every scenario in the upgrade suite failed that
  # way on its first CI run, and the message blames the BINARY for what is a
  # one-character fault in the harness.
  #
  # Checked before anything is started, so the diagnosis costs nothing.
  if [ -z "$log" ]; then
    echo "[$SRV_LOG_TAG] srv_boot needs a log path; got an empty one." >&2
    echo "[$SRV_LOG_TAG] (a caller using \`mktemp -t NAME\` gets this on Linux" >&2
    echo "[$SRV_LOG_TAG]  — GNU mktemp requires XXXXXX. Use upgrade_mktemp_log.)" >&2
    return 1
  fi
  if ! : > "$log" 2>/dev/null; then
    echo "[$SRV_LOG_TAG] srv_boot cannot write its log at '$log'." >&2
    return 1
  fi

  # `BUILD_TARGET` so CI can run against the `enoiko-release` artifact the
  # `build` job already produced, the way `tests/api/run.sh` does. Locally it
  # is `debug`, which is what every harness here builds.
  local bin="$REPO/target/${BUILD_TARGET:-debug}/enoiko"
  if [ ! -x "$bin" ]; then
    echo "[$SRV_LOG_TAG] no binary at $bin (BUILD_TARGET=${BUILD_TARGET:-debug})" >&2
    return 1
  fi

  case "${SRV_STARTUP_JOBS:-}" in
    disabled | default) ;;
    "")
      echo "[$SRV_LOG_TAG] srv_boot needs SRV_STARTUP_JOBS=disabled|default" >&2
      return 1
      ;;
    *)
      echo "[$SRV_LOG_TAG] SRV_STARTUP_JOBS='$SRV_STARTUP_JOBS' is not disabled|default" >&2
      return 1
      ;;
  esac

  export SRV_STORAGE_PATH="$storage"
  srv_guard_server_env || return 1

  # `disabled` exports an EMPTY value, which is what turns the set off;
  # `default` must not export the variable at all, since an empty value is
  # itself "no startup jobs". Two named states, not one variable with a
  # sentinel.
  #
  # `env -u DATABASE_URL`: the SHELL side of this harness still uses
  # `DATABASE_URL` as its own convention — `srv_guard_db` validates it and
  # exports it, and every suite reads it — but the SERVER must not see it, or
  # it logs the runtime deprecation warning on every boot. Unset for the child
  # only, so the shell convention stays and the server gets one name.
  if [ "$SRV_STARTUP_JOBS" = "disabled" ]; then
    env -u DATABASE_URL OXICLOUD_DB_CONNECTION_STRING="$db_url" \
      OXICLOUD_JOBS_STARTUP="" \
      "$bin" --config "$COMMON/server.env" > "$log" 2>&1 &
  else
    env -u DATABASE_URL OXICLOUD_DB_CONNECTION_STRING="$db_url" \
      "$bin" --config "$COMMON/server.env" > "$log" 2>&1 &
  fi
  SRV=$!

  for _ in $(seq 1 90); do
    curl -fsS "$SRV_BASE_URL/ready" >/dev/null 2>&1 && return 0
    command sleep 1
  done
  echo "[$SRV_LOG_TAG] server did not come up; last lines of $log:" >&2
  tail -20 "$log" >&2
  return 1
}

srv_stop() {
  [ -n "${SRV:-}" ] && kill "$SRV" 2>/dev/null
  wait "${SRV:-}" 2>/dev/null
  SRV=""
}

# Print a command, then run it.
#
# These scripts exist to exercise the CLI, and a developer reading their output
# should come away knowing how to drive it by hand — which they cannot if the
# real invocation is buried in a shell variable. So the line that runs is the
# line that prints, including the environment that matters.
#
# `$ ` prefix and cyan, matching `cargo_build_logged`'s `[build]`, because a
# copyable command reads differently from a progress message.
run_cli() {
  printf '\033[1;36m  $\033[0m %s\n' "$(_shorten "$@")"
  "$@"
}

# Absolute paths make a printed command unreadable and uncopyable — the binary
# and the config alone are 120 characters of repo root. Printing them relative
# to the repo gives a line a developer can paste from the repo root, which is
# where they already are.
_shorten() {
  local out=""
  for word in "$@"; do
    out+=" ${word#"${REPO:-$PWD}"/}"
  done
  printf '%s' "${out# }"
}

# Same, for a command that needs a variable in its environment. Printed as
# `VAR=value cmd …` so what is copied is what ran.
run_cli_env() {
  local assignment="$1"; shift
  printf '\033[1;36m  $\033[0m %s=%s %s\n' \
    "${assignment%%=*}" "$(_shorten "${assignment#*=}")" "$(_shorten "$@")"
  env "$assignment" "$@"
}

# Wait for `storage.tree_etag_dirty` to drain.
#
# Here rather than in one suite because BOTH fixture recorders need it.
# The backup recorder went without it until 2026-12-22, and its committed
# `playbook1/dump.sql` carries undrained rows as a result — latent only
# because nothing in that suite asserts a folder ETag yet.
#
# `tree_etag_flush_service` drains it every 500 ms and bumps each affected
# folder's `tree_modified_at` to `GREATEST(NOW(), tree_modified_at + 1s)`. A
# folder ETag is `id[..16]-tree_modified_at`, so capturing with rows still in
# that queue records an ETag the next boot will move for no reason at all.
srv_wait_for_tree_etag_drain() {
  local url="$1"
  for _ in $(seq 1 60); do
    local n
    n=$(psql "$url" -tAq -c "SELECT count(*) FROM storage.tree_etag_dirty" 2>/dev/null)
    [ "${n:-x}" = "0" ] && return 0
    command sleep 1
  done
  echo "[srv] tree_etag_dirty did not drain; folder ETags would be unstable" >&2
  return 1
}
