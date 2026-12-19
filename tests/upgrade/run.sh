#!/usr/bin/env bash
# =============================================================
# tests/upgrade/run.sh — the upgrade-safety suite
# =============================================================
#   just test-upgrade                every scenario
#   just test-upgrade plain          one of them
#   tests/upgrade/run.sh fixtures plain
#
# Order is deliberate: the database-free repo check runs FIRST, so a fixture
# damaged in git is never misdiagnosed as a migration regression.
#
# `encrypted` replays a fixture whose storage tree is genuinely OXCPT-encrypted,
# which answers the question no other test asks: can this binary READ blobs an
# earlier one encrypted? `no-key` then withholds the key and asserts the
# failure is loud rather than silent.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
cd "$REPO"

ALL=(fixtures plain encrypted no-key red)

SELECTED=("$@")
if [ ${#SELECTED[@]} -eq 0 ]; then
  SELECTED=("${ALL[@]}")
fi

for s in "${SELECTED[@]}"; do
  found=0
  for known in "${ALL[@]}"; do
    [ "$s" = "$known" ] && found=1
  done
  if [ "$found" -eq 0 ]; then
    echo "unknown scenario '$s' — known: ${ALL[*]}" >&2
    exit 2
  fi
done

FAILED=()

run_scenario() {
  local name="$1" rc=0
  printf '\033[1m══ %s ═══════════════════════════════════════════\033[0m\n' "$name"
  case "$name" in
    fixtures)  bash "$HERE/check-fixtures.sh"; rc=$? ;;
    plain)     bash "$HERE/replay.sh" fixture1-plain; rc=$? ;;
    encrypted) bash "$HERE/replay.sh" fixture2-encrypted; rc=$? ;;
    no-key)    bash "$HERE/no-key.sh" fixture2-encrypted; rc=$? ;;
    red)       bash "$HERE/tamper.sh" fixture1-plain; rc=$? ;;
  esac
  if [ "$rc" -eq 0 ]; then
    printf '\033[1;32m✅ %s\033[0m\n\n' "$name"
  else
    printf '\033[1;31m❌ %s\033[0m\n\n' "$name"
    FAILED+=("$name")
  fi
}

for s in "${SELECTED[@]}"; do
  run_scenario "$s"
done

hints() {
  cat <<'EOF'

The pieces, runnable on their own:
  just test-upgrade                        every scenario
  just test-upgrade plain                  one of them
  tests/upgrade/run.sh fixtures red        or several, by name

  tests/upgrade/check-fixtures.sh          audit the fixtures where they lie (no DB)
  tests/upgrade/replay.sh  fixture1-plain  load it, boot THIS binary, verify
  tests/upgrade/replay.sh  fixture2-encrypted   the same, with encrypted storage
  tests/upgrade/no-key.sh  fixture2-encrypted   withhold the key; failure must be loud
  tests/upgrade/tamper.sh  fixture1-plain  damage a COPY; every case must be caught
  tests/upgrade/capture.sh fixture1-plain  re-record it (rm its parts first)

  UPGRADE_KEEP=1 tests/upgrade/replay.sh fixture1-plain
      keep the scratch database and storage tree for inspection

  UPGRADE_ALLOW_PG_MISMATCH=1 tests/upgrade/replay.sh fixture1-plain
      replay onto a different Postgres major, deliberately

  Driving the checker by hand:
  tests/tools/upgrade-check/target/debug/upgrade-check verify \
      --base-url http://localhost:8091 --user <u> --password <p> \
      --expect tests/upgrade/fixture1-plain/expected.json

  A fixture is a DATABASE DUMP plus a VERBATIM STORAGE TREE — not a backup
  bundle. A bundle holds plaintext objects and restores by re-importing them
  through today's code, which normalises exactly what this suite exists to
  confront.
EOF
}

printf '\033[1m══ summary ═══════════════════════════════════════\033[0m\n'
echo "  ran:    ${SELECTED[*]}"
if [ ${#FAILED[@]} -eq 0 ]; then
  printf '  \033[1;32mall passed\033[0m\n'
  hints
  exit 0
fi
printf '  \033[1;31mfailed: %s\033[0m\n' "${FAILED[*]}"
hints
exit 1
