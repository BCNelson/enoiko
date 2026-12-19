#!/usr/bin/env bash
# =============================================================
# tests/upgrade/tamper.sh — prove the checker fails when it should
# =============================================================
# A checker that has never failed is indistinguishable from no checker, and
# the failure is silent in the direction that matters: everyone believes the
# upgrade was verified.
#
# So each case damages a STAGED COPY — never the committed fixture — replays
# it, and asserts two things: that the run failed, and that it failed for the
# RIGHT reason. A case that trips the wrong finding is a bug, because the
# diagnosis someone reads at 3am would point at the wrong half.
#
#   tests/upgrade/tamper.sh fixture1-plain        # every case
#   tests/upgrade/tamper.sh fixture1-plain flip-byte
#
# Damage runs through `replay.sh`'s own hook rather than a private copy of its
# body: a red half with its own replay path would be proving something about
# itself.
#
# Each case costs a full boot, so this is the slowest scenario in the suite.
# That is the price of knowing the suite works.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"

# ── damage commands ─────────────────────────────────────────
#
# Invoked by replay.sh as `tamper.sh apply <case> <storage> <db_url>`.
if [ "${1:-}" = "apply" ]; then
  CASE="${2:-}"
  STORAGE="${3:-}"
  DB_URL="${4:-}"
  [ -n "$CASE" ] && [ -n "$STORAGE" ] && [ -n "$DB_URL" ] || {
    echo "apply needs <case> <storage> <db_url>" >&2; exit 2
  }

  # The object that actually backs a given file, found through the database
  # rather than by picking one off the filesystem.
  #
  # `find | sort | head -1` is wrong twice over: the storage tree holds DERIVED
  # objects (thumbnails) that no file download ever reads, so damaging the
  # lexicographically-first one changes nothing observable — the case reported
  # "not caught" while the checker was working perfectly.
  object_backing() {
    local name="$1" hash
    hash="$(psql "$DB_URL" -tAq -c \
      "SELECT blob_hash FROM storage.files WHERE name = '$name' AND is_trashed = false LIMIT 1")"
    [ -n "$hash" ] || return 1
    local f="$STORAGE/.blobs/${hash:0:2}/$hash.blob"
    [ -f "$f" ] || return 1
    echo "$f"
  }

  case "$CASE" in
    flip-byte)
      # One byte inside the PAYLOAD of the object backing a known file. The
      # file still exists, still has the right name and the right length —
      # only its CONTENT is wrong, which is what a download's sha256 is for.
      #
      # Offset 20, not 1: an unencrypted local entry still writes the OXCPT
      # frame (magic 5 + version 2 + all-zero key fingerprint 8 = 15 bytes), so
      # a byte flipped near the start corrupts the FRAME and the read fails
      # outright instead of returning wrong bytes — a different test than the
      # one intended.
      f="$(object_backing hello.txt)" || { echo "cannot locate hello.txt's object" >&2; exit 2; }
      printf 'X' | dd of="$f" bs=1 seek=20 conv=notrunc status=none
      echo "flipped a payload byte in $(basename "$f")"
      ;;

    swap-names)
      # Two objects exchange filenames. Every file still downloads, with
      # plausible bytes and a 200 — so sha256 of a download catches it only
      # because the CONTENT no longer matches what was recorded, and
      # `backend_consistency --deep` catches it by re-hashing. This case
      # exists to prove the deep sweep is really re-hashing rather than
      # trusting the name.
      # Two objects that genuinely back files, for the same reason as
      # `flip-byte`: swapping derived objects changes nothing a download reads.
      a="$(object_backing hello.txt)"       || { echo "cannot locate hello.txt's object" >&2; exit 2; }
      b="$(object_backing doc-date.pdf)"    || { echo "cannot locate doc-date.pdf's object" >&2; exit 2; }
      tmp="$a.swapping"
      mv "$a" "$tmp" && mv "$b" "$a" && mv "$tmp" "$b"
      echo "swapped $(basename "$a") with $(basename "$b")"
      ;;

    delete-file-row)
      # A file vanishes from the database while its object stays on disk —
      # the shape a migration with a bad WHERE clause produces. Only a set
      # comparison sees it; a per-file assertion over the files the checker
      # knows about cannot.
      psql "$DB_URL" -q -c \
        "DELETE FROM storage.files WHERE id = (SELECT id FROM storage.files WHERE is_trashed = false ORDER BY id LIMIT 1)" \
        || exit 2
      echo "deleted one file row"
      ;;

    rename-file-row)
      # The id stays, the name moves. Must read as a changed path, not as one
      # file disappearing and another appearing.
      psql "$DB_URL" -q -c \
        "UPDATE storage.files SET name = 'tampered-' || name WHERE id = (SELECT id FROM storage.files WHERE is_trashed = false ORDER BY id LIMIT 1)" \
        || exit 2
      echo "renamed one file row"
      ;;

    bump-mtime)
      # `content_modified_at` is half of a file's ETag
      # (`blob_hash[..16]-content_modified_at`), so moving it changes the
      # validator every client caches against while the bytes stay identical.
      # This is the regression migration 20261103000006 was written to avoid.
      psql "$DB_URL" -q -c \
        "UPDATE storage.files SET content_modified_at = content_modified_at + interval '1 hour' WHERE id = (SELECT id FROM storage.files WHERE is_trashed = false ORDER BY id LIMIT 1)" \
        || exit 2
      echo "bumped one file's content_modified_at"
      ;;

    drop-grant)
      # An authorization answer changes with nothing else moving: the files are
      # all still there, still hash correctly, and the wrong people can reach
      # them. Nothing in the file inventory can see this.
      #
      # Now caught twice over, which is the point of recording both: the grant
      # ROWS report it as `disappeared` and name carol and the share token,
      # while the probe matrix reports her read of the shared folder flipping
      # from allow to deny. Data and engine, each catching what the other
      # cannot.
      psql "$DB_URL" -q -c \
        "DELETE FROM storage.role_grants WHERE role = 'viewer'" || exit 2
      echo "dropped the viewer grant(s)"
      ;;

    break-group-nesting)
      # Cut the group→group link, leaving both groups and every direct
      # membership intact. Bob stays a member of the inner group; the outer
      # group simply stops expanding to him, and the grant is on the outer
      # one.
      #
      # Through the engine this is indistinguishable from a correct refusal —
      # bob loses access exactly as a user who was never granted anything is
      # denied. Only the recorded expansion names which group lost whom, which
      # is why `effective_members` is recorded as data and not merely probed.
      psql "$DB_URL" -q -c \
        "DELETE FROM auth.subject_group_members WHERE member_group_id IS NOT NULL" \
        || exit 2
      echo "cut the group→group nesting link"
      ;;

    *)
      echo "unknown damage case: $CASE" >&2
      exit 2
      ;;
  esac
  exit 0
fi

# ── the driver ──────────────────────────────────────────────

FIXTURE="${1:-}"
[ -n "$FIXTURE" ] || { echo "usage: tamper.sh <fixture> [case …]" >&2; exit 2; }
shift

ALL_CASES="flip-byte swap-names delete-file-row rename-file-row bump-mtime drop-grant break-group-nesting"

# What the report must NAME for each case — not merely "something failed",
# because a case that trips the wrong finding sends the next reader to the
# wrong half of the system.
#
# A `case` rather than `declare -A`: macOS ships bash 3.2, which has no
# associative arrays. Worse than unsupported, the subscript `[flip-byte]` is
# then parsed as arithmetic, so `set -u` aborted the loop with
# "flip: unbound variable" — and the driver still exited 0, having run nothing.
expectation_for() {
  case "$1" in
    flip-byte)       echo 'sha256' ;;
    swap-names)      echo 'sha256' ;;
    delete-file-row) echo 'disappeared' ;;
    rename-file-row) echo 'path' ;;
    bump-mtime)      echo 'etag:' ;;
    # Was 'any' while nothing recorded the grant rows; now the finding is
    # precise, so the pin asserts the precise thing.
    drop-grant)      echo 'disappeared' ;;
    # The group survives; its EXPANSION does not. Named as the field rather
    # than as a vanished row, because nothing vanished.
    break-group-nesting) echo 'effective_members' ;;
    *)               echo '' ;;
  esac
}

CASES=("$@")
if [ ${#CASES[@]} -eq 0 ]; then
  # shellcheck disable=SC2206
  CASES=($ALL_CASES)
fi

# Before damaging anything: prove `replay.sh` still reports a setup failure as
# "could not run" rather than as a finding.
#
# This whole script reads exit 1 as "the damage was caught". While every setup
# failure in `replay.sh` also exited 1, a `spawn-db failed` marked all six
# cases caught having tested nothing — and that is exactly how it was found,
# by a real spawn-db failure. If the contract ever slips back, every case here
# goes green for the wrong reason, so it is checked rather than trusted.
printf '\033[1m── contract: a setup failure is 2, not 1 ──\033[0m\n'
DATABASE_URL="postgres://u@localhost:5433/not-a-test-db" \
  bash "$HERE/replay.sh" "$FIXTURE" >/dev/null 2>&1
contract_rc=$?
if [ "$contract_rc" -eq 2 ]; then
  printf '  \033[1;32m✅ a refused setup exits 2\033[0m\n'
else
  printf '  \033[1;31m❌ a refused setup exited %s — every case below would lie\033[0m\n' "$contract_rc"
  exit 1
fi

PASS=0
FAIL=0
# Through the guard, not a raw `rm -rf` on a computed path — that is the exact
# shape the guard exists to refuse, and a red-half script is no more exempt
# from it than anything else here.
# shellcheck source=tests/upgrade/lib.sh
source "$HERE/lib.sh"
REPORT_DIR="$(upgrade_mktemp_dir tamper)"
trap 'srv_rm_scratch "$REPORT_DIR"' EXIT

for c in "${CASES[@]}"; do
  want="$(expectation_for "$c")"
  [ -n "$want" ] || { echo "no expectation declared for '$c'" >&2; exit 2; }

  printf '\n\033[1m── red: %s (expects %s) ──\033[0m\n' "$c" "$want"
  report="$REPORT_DIR/$c.json"

  UPGRADE_DAMAGE_CMD="bash $HERE/tamper.sh apply $c" \
  UPGRADE_REPORT_OUT="$report" \
    bash "$HERE/replay.sh" "$FIXTURE" >"$REPORT_DIR/$c.log" 2>&1
  rc=$?

  # Exit 1 is "ran and found a difference"; 2 is "could not run". Only the
  # first proves anything, so they are not collapsed.
  if [ "$rc" -eq 0 ]; then
    printf '  \033[1;31m❌ %s was NOT caught\033[0m — the checker passed damaged data\n' "$c"
    tail -20 "$REPORT_DIR/$c.log"
    FAIL=$((FAIL + 1))
    continue
  fi
  if [ "$rc" -ne 1 ]; then
    printf '  \033[1;31m❌ %s could not run (exit %s)\033[0m — proves nothing\n' "$c" "$rc"
    tail -25 "$REPORT_DIR/$c.log"
    FAIL=$((FAIL + 1))
    continue
  fi

  if [ ! -f "$report" ]; then
    printf '  \033[1;31m❌ %s failed but wrote no report\033[0m\n' "$c"
    FAIL=$((FAIL + 1))
    continue
  fi

  if [ "$want" = "any" ]; then
    n=$(jq '.fatal_count' "$report")
    if [ "${n:-0}" -gt 0 ]; then
      printf '  \033[1;32m✅ caught\033[0m (%s fatal difference(s))\n' "$n"
      PASS=$((PASS + 1))
    else
      printf '  \033[1;31m❌ %s failed with no fatal difference\033[0m\n' "$c"
      FAIL=$((FAIL + 1))
    fi
    continue
  fi

  # Parenthesised deliberately. `[…] | length > 0 or […] | length > 0` parses
  # as `[…] | (length > 0 or […]) | (length > 0)` — jq's `|` binds tighter than
  # `or` — so the match silently never evaluated and four cases reported
  # "caught, but not as X" while being caught exactly as X.
  if jq -e --arg w "$want" \
       '(([.differences[] | select((.field // "") | contains($w))] | length) > 0)
        or (([.differences[] | select(.kind == $w)] | length) > 0)' \
       "$report" >/dev/null 2>&1; then
    printf '  \033[1;32m✅ caught, and named %s\033[0m\n' "$want"
    PASS=$((PASS + 1))
  else
    printf '  \033[1;31m❌ %s was caught, but not as %s\033[0m\n' "$c" "$want"
    jq -r '.differences[] | "      \(.kind) \(.field // "") — \(.subject)"' "$report" | head -8
    FAIL=$((FAIL + 1))
  fi
done

printf '\n\033[1m── red half ──\033[0m\n'
echo "  caught: $PASS   missed: $FAIL   of ${#CASES[@]} case(s)"

# The guard this script needed about itself.
#
# A bash-3.2 incompatibility made the loop abort before its first iteration,
# and the driver still printed a summary and exited 0 — a red half that ran
# NOTHING and reported success. That is the precise failure mode the whole
# script exists to rule out elsewhere, so it is now ruled out here: the
# outcomes must account for every case asked for.
if [ "$((PASS + FAIL))" -ne "${#CASES[@]}" ]; then
  printf '  \033[1;31m❌ only %s of %s case(s) actually ran\033[0m — the red half proved nothing\n' \
    "$((PASS + FAIL))" "${#CASES[@]}"
  exit 1
fi

[ "$FAIL" -eq 0 ] || exit 1
echo "  every damage case was caught, and named correctly"
