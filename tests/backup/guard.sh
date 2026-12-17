#!/usr/bin/env bash
# Shared safety guard for the backup/restore scripts.
#
# These scripts dump, create and DROP databases. Run against the wrong one they
# would take a bundle of — or drop — a developer's sandbox. So every entry point
# sources this first, and it refuses anything that is not plainly a test
# database.
#
# The same discriminator `integration_test_support::test_db_url` uses, for the
# same reason: one rule, enforced in both languages, rather than two rules that
# drift.

BACKUP_TEST_DISCRIMINATOR="oxicloud_test"

# The default comes from `tests/common/server.env`, which the API harness
# already treats as the single source of truth for connection details. A second
# copy here would be one more place to update when the test port moves — and the
# copy nobody remembers is the one a guard reads.
_backup_guard_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BACKUP_DEFAULT_DB="$(
  grep -m1 '^DATABASE_URL=' "$_backup_guard_here/../common/server.env" | cut -d= -f2-
)"

# Resolve and validate the database this run may touch.
#
# Deliberately does NOT fall back to the ambient `DATABASE_URL` silently: if an
# operator has one exported for their sandbox, inheriting it is precisely the
# accident this exists to prevent. An explicitly-passed test URL is honoured;
# anything else is refused with the reason.
backup_guard_db() {
  local url="${DATABASE_URL:-$BACKUP_DEFAULT_DB}"

  if [[ "$url" != *"$BACKUP_TEST_DISCRIMINATOR"* ]]; then
    cat >&2 <<EOF
[backup] REFUSING to run against: $url

  These scripts dump, create and DROP databases. That URL does not contain
  '$BACKUP_TEST_DISCRIMINATOR', so it is not recognisably a test database —
  and running here could back up, or destroy, a live or sandbox instance.

  Either unset DATABASE_URL to use the test pool on 5433:
      $BACKUP_DEFAULT_DB
  or point it at a database whose name says it is for tests.
EOF
    return 1
  fi

  if [[ "$url" == *":5432/"* ]]; then
    cat >&2 <<EOF
[backup] REFUSING: $url is on port 5432, the DEV pool.

  The test pool is 5433. 5432 is where a developer's own instance lives, and
  these scripts are not safe to point at it.
EOF
    return 1
  fi

  export DATABASE_URL="$url"
  # Same server, maintenance database — CREATE/DROP DATABASE cannot be issued
  # from inside the database it targets.
  export BACKUP_ADMIN_URL="${url%/*}/postgres"
  return 0
}

# Port and storage root for a server this suite boots.
#
# `tests/common/server.env` deliberately omits `OXICLOUD_SERVER_PORT` and
# `OXICLOUD_STORAGE_PATH` — its line 3 says each suite sets them to avoid
# conflicts. Omitting them is not harmless: the binary then falls back to
# **8086, which is where a developer's own instance runs**. A harness that
# boots there either fights the sandbox for the port or, worse, wins.
#
# 8089 because 8086 is the sandbox and 8087 is the API suite's.
backup_guard_server_env() {
  export OXICLOUD_SERVER_PORT="${BACKUP_SERVER_PORT:-8089}"
  export OXICLOUD_STORAGE_PATH="${BACKUP_STORAGE_PATH:?backup_guard_server_env needs BACKUP_STORAGE_PATH}"

  if [ "$OXICLOUD_SERVER_PORT" = "8086" ]; then
    echo "[backup] REFUSING to boot on 8086 — that is the dev sandbox's port." >&2
    return 1
  fi
  export BACKUP_BASE_URL="http://localhost:$OXICLOUD_SERVER_PORT"
  return 0
}

# Print a command, then run it.
#
# These scripts exist to exercise `enoiko backup`, and a developer reading
# their output should come away knowing how to drive it by hand — which they
# cannot if the real invocation is buried in a shell variable. So the line that
# runs is the line that prints, including the environment that matters.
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

BACKUP_SUITE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Remove a scratch directory this suite created — and refuse everything else.
#
# `rm -rf` with a computed path is how a test script deletes someone's home
# directory. This suite already came close: cleanup removed
# `$(dirname "$BUNDLE")`, the `--archive` path pointed BUNDLE at an unpacked
# archive directly in /tmp, and cleanup therefore ran `rm -rf /tmp`. macOS
# refused it, and that refusal was the only thing between a log line and a
# catastrophe.
#
# So deletion goes through here, and the rules are structural rather than
# remembered:
#
#   * the path must be non-empty and ABSOLUTE — an empty variable must never
#     expand into `rm -rf ""`, and a relative one must never resolve against
#     whatever directory the caller happens to be in;
#   * it must match a name this suite creates, which is the whole allowlist:
#     `/tmp/enoiko-*` or something under `tests/backup/`;
#   * it must not BE one of those prefixes — `/tmp` matches nothing here, and
#     a path that normalises to a parent is refused;
#   * no `..` anywhere, so a crafted or mistaken path cannot climb out.
#
# A refusal is loud and non-fatal: the caller is cleaning up, and leaving a
# directory behind is always better than removing the wrong one.
backup_rm_scratch() {
  local target="${1:-}"

  # An EMPTY path is nothing to do, not a danger: several callers pass an
  # optional variable (`${UNPACKED:-}` is unset on the non-archive path), and
  # the hazard was never the empty string itself — it was `rm -rf ""` reaching
  # `rm` at all. Returning 0 keeps cleanup from failing a scenario that
  # succeeded, which is what refusing here did.
  [ -n "$target" ] || return 0
  case "$target" in
    /*) ;;
    *)
      echo "[backup] refusing to remove a relative path: $target" >&2
      return 1
      ;;
  esac
  case "$target" in
    *..*)
      echo "[backup] refusing to remove a path containing '..': $target" >&2
      return 1
      ;;
  esac

  # Exactly the shapes this suite creates, and never their parents.
  case "$target" in
    /tmp/enoiko-?*) ;;
    "$BACKUP_SUITE_DIR"/?*) ;;
    *)
      echo "[backup] refusing to remove '$target' — not a path this suite creates" >&2
      echo "[backup] (allowed: /tmp/enoiko-* or something under $BACKUP_SUITE_DIR)" >&2
      return 1
      ;;
  esac

  [ -e "$target" ] || return 0
  rm -rf -- "$target"
}
