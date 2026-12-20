#!/usr/bin/env bash
# =============================================================
# tests/upgrade/replay.sh — boot THIS binary against a committed fixture
# =============================================================
# The question: does the binary being built still serve the data an earlier one
# wrote? Nothing else in the suite asks it — every other test seeds its own
# data with the binary under test, seconds earlier, which cannot catch a
# migration that rewrites a column or a formula change that moves every ETag.
#
#   tests/upgrade/replay.sh fixture1-plain
#
# Neither half of the committed fixture is touched: the dump is loaded into a
# fresh database and the storage tree is COPIED, because the server writes to
# its storage root and a run against the committed tree would edit its own
# fixture.
#
# Exit codes, and the distinction is load-bearing:
#
#   0  ran, nothing changed
#   1  ran, and the checker found a difference
#   2  COULD NOT RUN — no database, no binary, a damaged fixture, a Postgres
#      version refusal
#
# `tamper.sh` reads 1 as "the damage was caught" and anything else as "proves
# nothing". While every setup failure also exited 1, a `spawn-db failed` would
# have marked all six damage cases as caught having tested nothing — a false
# green in the script written to rule those out. That is not hypothetical: a
# real spawn-db failure is what exposed it.
#
# Env:
#   UPGRADE_KEEP=1                  keep the scratch database and storage
#   UPGRADE_ALLOW_PG_MISMATCH=1     replay onto a different Postgres major
#   UPGRADE_DAMAGE_CMD="cmd …"      run against the STAGED copy before booting,
#                                   with the storage dir and database URL
#                                   appended. `tamper.sh` uses this to prove
#                                   the checker fails when it should, without
#                                   either script duplicating the other's body.
#   UPGRADE_RERECORD=1              rewrite expected.json from the COMMITTED
#                                   fixture data instead of verifying against
#                                   it. The cheap half of a re-record: db.sql
#                                   and storage/ are generated once and stay
#                                   put. Deliberate only — it accepts whatever
#                                   this binary reports as correct.
#   UPGRADE_REPORT_OUT=path         also write the checker's JSON report here,
#                                   outside the scratch dir that cleanup removes
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=tests/upgrade/lib.sh
source "$HERE/lib.sh"
cd "$REPO"

FIXTURE="${1:-}"
[ -n "$FIXTURE" ] || { echo "usage: replay.sh <fixture>" >&2; exit 2; }

DIR="$(upgrade_fixture_dir "$FIXTURE")"
[ -d "$DIR" ] || { echo "[upgrade] no such fixture: $FIXTURE" >&2; exit 2; }

srv_guard_db || exit 2

SCRATCH_DB=""
SCRATCH_STORAGE=""
LOG="$(upgrade_mktemp_log log)"

cleanup() {
  srv_stop
  if [ -n "${UPGRADE_KEEP:-}" ]; then
    echo "[upgrade] kept: db=$SCRATCH_DB storage=$SCRATCH_STORAGE log=$LOG"
    return
  fi
  [ -n "$SCRATCH_DB" ] && psql "$SRV_ADMIN_URL" -q \
    -c "DROP DATABASE IF EXISTS \"$SCRATCH_DB\" WITH (FORCE)" >/dev/null 2>&1
  srv_rm_scratch "$SCRATCH_STORAGE"
  rm -f "$LOG"
}
trap cleanup EXIT

echo "══ $FIXTURE ══"

# ── 1. the fixture itself, before anything is booted from it ──
upgrade_check_fixture_shape "$DIR" || exit 2
upgrade_build_server || exit 2
upgrade_build_checker || exit 2
bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || { echo "[upgrade] spawn-db failed" >&2; exit 2; }

# ── 2. the Postgres version the dump came from ──
#
# A dump taken from 13 and loaded into 16 may succeed, may fail on a changed
# default, or may succeed while behaving differently. A green run that cannot
# say which of those happened is not evidence, so a mismatch is REFUSED rather
# than reported — a cross-version load is a legitimate thing to test, but it
# must be chosen.
WANT_PG="$(jq -r '.postgres.major // empty' "$DIR/expected.json")"
HAVE_PG="$(upgrade_pg_major)"
if [ -n "$WANT_PG" ] && [ -n "$HAVE_PG" ] && [ "$WANT_PG" != "$HAVE_PG" ]; then
  if [ -n "${UPGRADE_ALLOW_PG_MISMATCH:-}" ]; then
    echo "[upgrade] ⚠ fixture is from Postgres $WANT_PG, this is $HAVE_PG — allowed by request"
  else
    cat >&2 <<EOF
[upgrade] REFUSING: $FIXTURE was captured on Postgres $WANT_PG, this server is $HAVE_PG.

  Loading a dump across major versions may work, may fail, or may work while
  behaving differently — and a pass that cannot name the version proved
  nothing in particular.

  To test that deliberately:
      UPGRADE_ALLOW_PG_MISMATCH=1 tests/upgrade/replay.sh $FIXTURE
EOF
    exit 2
  fi
fi
# Absent means NOT VERIFIABLE, never broken: a fixture captured before this
# field existed still has to replay.
[ -n "$WANT_PG" ] || echo "[upgrade] (fixture records no Postgres version — not verifiable)"

# ── 3. load the dump into a fresh database ──
SCRATCH_DB="enoiko_upgrade_${FIXTURE//-/_}_$(date +%s)_$$"
echo "[upgrade] loading $FIXTURE/db.sql → $SCRATCH_DB"
upgrade_load_fixture_db "$DIR" "$SCRATCH_DB" || exit 2
TARGET_URL="$UPGRADE_TARGET_URL"

# ── 4. stage a copy of the storage tree ──
SCRATCH_STORAGE="$(upgrade_mktemp_dir storage)"
echo "[upgrade] staging storage → $SCRATCH_STORAGE"
upgrade_stage_storage "$DIR" "$SCRATCH_STORAGE" || exit 2

# ── 4b. optional damage, for the red half ──
#
# Applied to the STAGED copy only; the committed fixture is never touched. The
# hook lives here rather than in a second script so that `tamper.sh` exercises
# this exact path — a red half that ran through its own private replay would be
# proving something about itself.
if [ -n "${UPGRADE_DAMAGE_CMD:-}" ]; then
  echo "[upgrade] applying damage: $UPGRADE_DAMAGE_CMD"
  # shellcheck disable=SC2086
  $UPGRADE_DAMAGE_CMD "$SCRATCH_STORAGE" "$TARGET_URL" || {
    echo "[upgrade] the damage command itself failed — the case proves nothing" >&2
    exit 2
  }
fi

# ── 5. boot the CURRENT binary against that pair ──
#
# Migrations run here, and so do the startup jobs: for this suite those jobs
# are the upgrade path, not noise to be silenced.
echo "[upgrade] booting $(git describe --tags --always 2>/dev/null || echo 'this build')"
# The key the fixture was recorded with — unless this run is deliberately
# withholding it, which is the `no-key` scenario: the instance then boots
# successfully, writes new objects as plaintext-v1, and fails per-blob on
# every old read. That silent downgrade is the most dangerous upgrade
# misconfiguration there is, and nothing else tests it.
if [ -n "${UPGRADE_WITHHOLD_KEY:-}" ]; then
  echo "[upgrade] ⚠ withholding the encryption key deliberately (no-key scenario)"
else
  upgrade_encryption_env "$DIR" "$SCRATCH_STORAGE" || exit 2
fi
upgrade_boot "$SCRATCH_STORAGE" "$TARGET_URL" "$LOG" || exit 2

ADMIN_USER="$(upgrade_var "$DIR" up_admin_user)"
ADMIN_PASS="$(upgrade_var "$DIR" up_admin_pass)"
TOKEN="$(upgrade_login "$ADMIN_USER" "$ADMIN_PASS")"
if [ -z "$TOKEN" ]; then
  echo "[upgrade] could not log in as $ADMIN_USER — the fixture's credentials" >&2
  echo "[upgrade] did not survive the upgrade, which is itself the finding." >&2
  tail -20 "$LOG" >&2
  exit 1
fi

echo "[upgrade] waiting for startup jobs"
upgrade_wait_for_jobs "$TOKEN" || exit 2

# ── 6. the checker ──
#
# `--postgres-major` only when it is actually known: passing a placeholder
# would make the checker compare 16 against 0 and invent a mismatch the step
# above already cleared.
PG_ARGS=()
[ -n "$HAVE_PG" ] && PG_ARGS=(--postgres-major "$HAVE_PG")

REPORT="${UPGRADE_REPORT_OUT:-$SCRATCH_STORAGE/report.json}"

SUBJECTS=(
  --subject "$(upgrade_var "$DIR" up_bob_user):$(upgrade_var "$DIR" up_bob_pass)"
  --subject "$(upgrade_var "$DIR" up_carol_user):$(upgrade_var "$DIR" up_carol_pass)"
)

# The protected link's password, so a replay can test VERIFICATION and not
# only refusal. An older fixture does not declare one; the checker then records
# the refusal half alone rather than a green verification it did not perform.
SHARE_PW=()
_share_pw="$(upgrade_var "$DIR" up_share_password)"
[ -n "$_share_pw" ] && SHARE_PW=(--share-password "$_share_pw")

# ── re-record, instead of verifying ──
#
# The fixture's `db.sql` and `storage/` are generated ONCE — their value is
# being data an earlier binary wrote, and re-seeding would make them data
# TODAY's binary wrote. Only `expected.json` needs rewriting when the recorded
# shape grows, and this does it against the committed data: same objects, same
# ids, one JSON file changed instead of 3 MB of blobs.
#
# Deliberate, never automatic. Re-recording accepts whatever the current
# binary reports as correct, so a genuine regression would be written down as
# the new expectation. Run it when the SHAPE changed, not when a value did.
if [ -n "${UPGRADE_RERECORD:-}" ]; then
  echo "[upgrade] RE-RECORDING expectations from the committed fixture data"
  run_cli "$CHECKER_BIN" record \
    --base-url "$SRV_BASE_URL" \
    --user "$ADMIN_USER" --password "$ADMIN_PASS" \
    "${SUBJECTS[@]}" \
  "${SHARE_PW[@]}" \
    "${SHARE_PW[@]}" \
    --fixture "$FIXTURE" \
    --recorded-at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --product-version "$(git describe --tags --always 2>/dev/null || echo unknown)" \
    --migration-head "$(upgrade_migration_head "$TARGET_URL")" \
    "${PG_ARGS[@]}" \
    --out "$DIR/expected.json"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "[upgrade] re-record failed; expected.json left as it was" >&2
    exit 2
  fi
  # The digests cover db.sql and fixture.vars too, which did NOT change — but
  # expected.json's hash did, so the file is rewritten whole.
  ( cd "$DIR" && shasum -a 256 db.sql expected.json fixture.vars > digests.txt ) || exit 2
  echo "[upgrade] ✅ expectations re-recorded; db.sql and storage/ untouched"
  echo "    git diff --stat -- tests/upgrade/$FIXTURE"
  exit 0
fi

# The same subjects the fixture was recorded with. Omitting one here would
# make its probes DISAPPEAR rather than change, which reads as "this account
# lost access" — so the two call sites must agree, and both read this file.
run_cli "$CHECKER_BIN" verify \
  --base-url "$SRV_BASE_URL" \
  --user "$ADMIN_USER" --password "$ADMIN_PASS" \
  "${SUBJECTS[@]}" \
  "${SHARE_PW[@]}" \
  --expect "$DIR/expected.json" \
  --fixture "$FIXTURE" \
  --product-version "$(git describe --tags --always --dirty 2>/dev/null || echo unknown)" \
  --migration-head "$(upgrade_migration_head "$TARGET_URL")" \
  "${PG_ARGS[@]}" \
  --report "$REPORT"
rc=$?

if [ "$rc" -ne 0 ]; then
  echo "[upgrade] server log tail:" >&2
  tail -30 "$LOG" >&2
fi
exit "$rc"
