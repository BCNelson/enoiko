#!/usr/bin/env bash
# =============================================================
# tests/backup/run.sh — the backup suite
# =============================================================
# One entry point for every backup scenario, the way `tests/api/run.sh` is for
# the API ones. `just test-backup` runs the lot; a selector runs one:
#
#   tests/backup/run.sh                  # all of them, in order
#   tests/backup/run.sh guard            # the deletion guard refuses what it must
#   tests/backup/run.sh fixtures         # audit the committed bundles — NO database
#   tests/backup/run.sh chain            # the round trip, bundle as a directory
#   tests/backup/run.sh chain-zip        # the same, through a single-file archive
#   tests/backup/run.sh playbook1        # the committed fixture, restored by THIS build
#
# `guard` and `fixtures` need NO database — they are pure checks over the repo,
# which is why they run first: a broken guard or a damaged committed bundle
# should be named as such, not discovered later as a restore regression.
#
# The rest each provision their own, so they are independent and the order
# among them is for reading rather than correctness. Two different ways,
# because they want different things:
#
#   chain, chain-zip  seed their own data, so `spawn-db.sh` unconditionally —
#                     `down -v` first. These WIPE the test database on 5433,
#                     and nothing else may be using it while they run.
#   playbook1         restores a committed bundle into a fresh database and
#                     seeds nothing, so `srv_ensure_db` provisions only when
#                     nothing is listening — it must not wipe a green database
#                     someone kept with BACKUP_KEEP_GREEN=1.
#
# The independence claim was false for `playbook1` until `srv_ensure_db`
# existed: it guarded its URL and assumed a server was already up, which held
# only because this list puts `chain` first. `run.sh playbook1` alone — the
# invocation the usage below advertises — died with a pool timeout on a clean
# machine.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$(cd "$HERE/../.." && pwd)"

ALL=(guard fixtures chain chain-zip playbook1)
SELECTED=("$@")
[ ${#SELECTED[@]} -eq 0 ] && SELECTED=("${ALL[@]}")

for s in "${SELECTED[@]}"; do
  case " ${ALL[*]} " in
    *" $s "*) ;;
    *)
      echo "unknown scenario: $s" >&2
      echo "known: ${ALL[*]}" >&2
      exit 2
      ;;
  esac
done

# ── Dependency preflight ───────────────────────────────────────────────
#
# Named here, before anything runs, in the style `tests/webdav/run-litmus.sh`
# uses for litmus and jq: a missing TOOL is the environment's problem and the
# suite should say so in one line, not discover it in the middle of a chain.
#
# `backup create` shells out to pg_dump, so without a client this suite cannot
# work at all — and the way it used to fail was "backup failed: Internal
# Error: pg_dump exited with exit status: 1", fourteen minutes in, after
# seeding a database and booting a server.
#
# Only PRESENCE is checked here. Whether the client is new enough is a
# question about the SERVER, which is not running yet — `srv_guard_pg_dump`
# answers that one once there is something to compare against.
#
# Scenarios that need no database need no client either, so this is skipped
# when only those were asked for: `run.sh guard` must keep working on a
# machine with nothing installed, which is most of the point of having it.
needs_pg_dump=no
for s in "${SELECTED[@]}"; do
  case "$s" in
    guard | fixtures) ;;
    *) needs_pg_dump=yes ;;
  esac
done

if [ "$needs_pg_dump" = yes ] && ! command -v pg_dump >/dev/null 2>&1; then
  cat >&2 <<'EOF'
[backup] pg_dump not found — this suite cannot run without it.

  `enoiko backup create` invokes pg_dump directly, so the client is a hard
  requirement rather than a convenience.

  Install one at least as new as the test container's server
  (tests/common/docker-compose.test.yml pins postgres:18.2):

      Debian/Ubuntu   sudo apt install postgresql-client-18
                      (on 22.04 that needs the PGDG repo — 22.04's own
                       newest is 14, which cannot dump an 18 server)
      macOS           brew install postgresql@18

  Then make sure it is FIRST on PATH: the backup CLI calls a bare `pg_dump`,
  and Debian's pg_wrapper resolves that through the default cluster's
  version, not the newest installed.

  Scenarios that need no database still work: tests/backup/run.sh guard fixtures
EOF
  exit 2
fi

run_scenario() {
  case "$1" in
    # First, because everything after it deletes scratch directories and this
    # suite has already demonstrated what a computed `rm -rf` does.
    guard)     bash "$HERE/guard-test.sh" ;;
    # Second, and before anything that needs a database: it audits the
    # COMMITTED bundles where they lie, so a fixture damaged in the repo is
    # named as such instead of surfacing later as a restore regression.
    fixtures)  bash "$HERE/check-fixtures.sh" ;;
    chain)     bash "$HERE/chain.sh" ;;
    chain-zip) bash "$HERE/chain.sh" --archive zip ;;
    # The upgrade check: a bundle recorded by an earlier release, restored and
    # verified by the binary being built. The one scenario here that is not a
    # round trip — nothing is seeded, the data comes from git.
    playbook1) bash "$HERE/restore.sh" playbook1 ;;
  esac
}

declare -a FAILED=()
for s in "${SELECTED[@]}"; do
  printf '\n\033[1m══ %s ═══════════════════════════════════════════════\033[0m\n' "$s"
  if run_scenario "$s"; then
    printf '\033[1;32m✅ %s\033[0m\n' "$s"
  else
    printf '\033[1;31m❌ %s\033[0m\n' "$s"
    FAILED+=("$s")
  fi
done

# What a developer can run next.
#
# Printed on success as well as failure: someone who has just watched the
# suite pass is exactly the person about to want the pieces separately. Kept
# HERE rather than in `chain.sh` so it appears once per suite run, not once per
# scenario — and it has to match what actually exists, since a hint that lies
# costs more than no hint.
hints() {
  printf '\n\033[1mThe pieces, runnable on their own:\033[0m\n'
  cat <<'HINTS'
  just test-backup                         every scenario
  just test-backup chain-zip               one of them
  tests/backup/run.sh chain playbook1      or several, by name

  tests/backup/chain.sh [--archive zip]    seed → back up → WIPE → restore → validate
  tests/backup/record.sh playbook1         re-record the committed fixture (rm it first)
  tests/backup/backup.sh  tempbook1        take a throwaway bundle (DR profile)
  tests/backup/restore.sh playbook1        restore a bundle + verify it
  just backup-check <bundle>               audit a bundle where it lies

  CHAIN_KEEP_GREEN=1 just test-backup      keep the restored database AND the bundle
  BACKUP_KEEP_GREEN=1 tests/backup/restore.sh tempbook1

  Driving the CLI by hand (the scripts print each call as they make it):
  enoiko backup create  --destination <dir|file:///dir> [--fixture] [--archive zip]
  enoiko backup check   --bundle <dir> [--deep]
  enoiko backup restore --bundle <dir> --database <new-name> [--storage <entry>] [--skip-blobs]
  enoiko backup verify  --bundle <dir> --database <name>

  `--destination` is a local path: `s3://` and `azure://` are designed but
  refused for now, and `--archive zip` packs the finished bundle BESIDE the
  directory, which stays the thing `check` and `restore` read.

  `--storage` picks which declared backend a restore imports into; without it,
  OXICLOUD_BACKUP_RESTORE_STORAGE, else the entry the restored database names.

  A subcommand reads its config from OXICLOUD_CONFIG, NOT --config: that flag
  is parsed after the subcommand dispatch, so `enoiko --config X backup …`
  fails with "Unknown argument: backup".
HINTS
}

printf '\n\033[1m══ summary ═══════════════════════════════════════════\033[0m\n'
printf '  ran:    %s\n' "${SELECTED[*]}"
if [ ${#FAILED[@]} -eq 0 ]; then
  printf '  \033[1;32mall passed\033[0m\n'
  hints
  exit 0
fi
printf '  \033[1;31mfailed: %s\033[0m\n' "${FAILED[*]}"
printf '  re-run just that one: tests/backup/run.sh %s\n' "${FAILED[0]}"
hints
exit 1
