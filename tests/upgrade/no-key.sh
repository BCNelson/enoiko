#!/usr/bin/env bash
# =============================================================
# tests/upgrade/no-key.sh — boot an encrypted instance with the key removed
# =============================================================
# The most dangerous upgrade misconfiguration there is, and nothing else tests
# it: an operator restores a backup, or redeploys, and loses
# `OXICLOUD_STORAGE_<entry>_ENCRYPTION_KEY` from the environment.
#
# A missing key is **not a configuration error**. `parse_storage_entries`
# treats a declared entry with no `_ENCRYPTION_KEY` as unencrypted, so:
#
#   * the instance BOOTS, cleanly, with no complaint;
#   * `/ready` answers, so a health check and a load balancer are satisfied;
#   * new writes go out as plaintext-v1;
#   * and every existing object fails per-blob at `read_v1`, because its
#     `key_fp` matches no configured pair.
#
# The data is intact and unreadable at the same time. What this scenario
# asserts is therefore NOT that the instance refuses to start — today it does
# start — but that the failure is **loud** at the point of reading, rather
# than a 200 with wrong or empty bytes.
#
# TWO PHASES, because the boot probe and the read assertions cannot coexist in
# one boot:
#
#   1. DEFAULT — the boot must be REFUSED. `storage_key_probe` samples the
#      oldest objects, finds them encrypted under a key this server does not
#      hold, and panics with a diagnostic. Starting anyway would accept new
#      uploads it CAN read while failing every existing download, deepening a
#      split no restart undoes.
#
#   2. OXICLOUD_STORAGE_KEY_PROBE=off — the documented escape hatch, for an
#      operator who knows the content is unreadable and needs the instance up
#      regardless. The instance then boots, looks healthy, and fails every
#      read. That is where the error SHAPE is pinned: `StorageKeyUnavailable`
#      rather than a generic internal fault, and `blob_unreadable` from a deep
#      sweep.
#
# Phase 2 therefore also proves the escape hatch works, rather than leaving it
# documented and untested.
#
#   tests/upgrade/no-key.sh fixture2-encrypted
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=tests/upgrade/lib.sh
source "$HERE/lib.sh"
cd "$REPO"

FIXTURE="${1:-}"
[ -n "$FIXTURE" ] || { echo "usage: no-key.sh <fixture>" >&2; exit 2; }

DIR="$(upgrade_fixture_dir "$FIXTURE")"
[ -d "$DIR" ] || { echo "[upgrade] no such fixture: $FIXTURE" >&2; exit 2; }

# Only meaningful for an encrypted fixture — on a plaintext one "withhold the
# key" is not a thing, and a pass would mean nothing.
upgrade_is_encrypted "$DIR" || {
  echo "[upgrade] $FIXTURE has no key.b64 — nothing to withhold" >&2
  exit 2
}

srv_guard_db || exit 2

SCRATCH_DB=""
SCRATCH_STORAGE=""
LOG="$(mktemp /tmp/enoiko-upgrade-nokey.XXXXXX)"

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

echo "══ $FIXTURE, with the encryption key WITHHELD ══"

upgrade_check_fixture_shape "$DIR" || exit 2
upgrade_build_server || exit 2
upgrade_build_checker || exit 2
bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || { echo "[upgrade] spawn-db failed" >&2; exit 2; }

SCRATCH_DB="enoiko_nokey_$(date +%s)_$$"
upgrade_load_fixture_db "$DIR" "$SCRATCH_DB" >/dev/null || exit 2
TARGET_URL="$UPGRADE_TARGET_URL"

SCRATCH_STORAGE="$(upgrade_mktemp_dir nokey)"
upgrade_stage_storage "$DIR" "$SCRATCH_STORAGE" || exit 2

# The point of the whole file: boot WITHOUT calling `upgrade_encryption_env`.
# `UPGRADE_WITHHOLD_KEY` makes `replay.sh` do the same, and is set here for
# symmetry even though this script boots directly.
export UPGRADE_WITHHOLD_KEY=1

fail=0
ok()  { printf '  \033[1;32m✅\033[0m %s\n' "$1"; }
bad() { printf '  \033[1;31m❌\033[0m %s\n' "$1"; fail=1; }

# ── phase 1: the boot must be refused ──
echo
echo "── phase 1: the boot must be REFUSED ──"
if upgrade_boot "$SCRATCH_STORAGE" "$TARGET_URL" "$LOG" >/dev/null 2>&1; then
  bad "the instance BOOTED without its encryption key"
  echo "      `storage_key_probe` should have sampled the oldest objects," >&2
  echo "      found them unreadable, and panicked. Starting anyway serves" >&2
  echo "      500s for existing files while accepting new uploads." >&2
  srv_stop
  exit 1
fi
ok "the boot was refused"

# The refusal has to be DIAGNOSTIC, not merely a failure. What an operator
# reads here is the whole value of failing fast: a panic that said only
# "decrypt error" would leave them suspecting the disk or the database.
for needed in "ENCRYPTION_KEY" "rotation" "data is intact" "KEY_PROBE=off"; do
  if grep -q "$needed" "$LOG"; then
    ok "the message mentions '$needed'"
  else
    bad "the message does NOT mention '$needed' — see fatal_message()"
  fi
done

# ── phase 2: the escape hatch, and the error shape behind it ──
echo
echo "── phase 2: OXICLOUD_STORAGE_KEY_PROBE=off must let it start ──"
export OXICLOUD_STORAGE_KEY_PROBE=off
if upgrade_boot "$SCRATCH_STORAGE" "$TARGET_URL" "$LOG"; then
  ok "the escape hatch works — the instance started"
else
  bad "OXICLOUD_STORAGE_KEY_PROBE=off did not let the instance start"
  tail -20 "$LOG" >&2
  exit 1
fi

ADMIN_USER="$(upgrade_var "$DIR" up_admin_user)"
ADMIN_PASS="$(upgrade_var "$DIR" up_admin_pass)"
TOKEN="$(upgrade_login "$ADMIN_USER" "$ADMIN_PASS")"

if [ -z "$TOKEN" ]; then
  # The database is untouched by the key, so authentication must still work.
  # If it does not, the instance is broken for a reason unrelated to
  # encryption and this scenario cannot say anything about reads.
  bad "could not log in — unrelated to the key, so the read test is void"
  tail -20 "$LOG" >&2
  exit 2
fi
ok "the database is unaffected: login still works"

# Metadata comes from Postgres, so a listing must still succeed. This is what
# makes the failure mode so dangerous: the instance looks healthy.
if curl -fsS -H "Authorization: Bearer $TOKEN" "$SRV_BASE_URL/api/drives" >/dev/null 2>&1; then
  ok "listings still work — the instance LOOKS healthy"
else
  bad "listings fail, which is not the shape this scenario is about"
fi

# ── the assertion ──
#
# Every file's CONTENT is unreadable, and must fail loudly. A 200 with empty
# or wrong bytes would be the catastrophic outcome: a backup taken from this
# instance would contain garbage, and nothing would have complained.
# The ids come from `expected.json`, not from a folder listing.
#
# Querying `?folder_id=` with `folders[0].id` asked a DRIVE ROOT, which holds
# no files, so zero reads were attempted and the scenario reported that it had
# proved nothing — which is exactly what the guard below is for. The recorded
# inventory names every file directly and cannot pick an empty folder.
checked=0
loud=0
quiet=0
while IFS= read -r id; do
  [ -n "$id" ] || continue
  checked=$((checked + 1))
  code="$(curl -sS -o /tmp/enoiko-nokey-body -w '%{http_code}' \
    -H "Authorization: Bearer $TOKEN" "$SRV_BASE_URL/api/files/$id" 2>/dev/null)"
  size=$(wc -c < /tmp/enoiko-nokey-body | tr -d ' ')
  if [ "$code" = "200" ]; then
    # The worst case: served without the key. Either it decrypted (impossible)
    # or it handed back ciphertext or nothing as if it were content.
    bad "file $id returned 200 with $size byte(s) — SILENT corruption"
    quiet=$((quiet + 1))
  else
    loud=$((loud + 1))
    # Keep the FIRST refusal body. What the operator actually sees matters as
    # much as what the log says: a precise log behind a generic response means
    # every download fails with nothing on screen explaining why, and the
    # cause — a missing key — is only findable by reading logs.
    if [ -z "${FIRST_REFUSAL:-}" ]; then
      FIRST_REFUSAL="$code $(head -c 400 /tmp/enoiko-nokey-body)"
      FIRST_TYPE="$(jq -r '.error_type // "none"' /tmp/enoiko-nokey-body 2>/dev/null)"
    fi
  fi
done < <(jq -r '.files[].id' "$DIR/expected.json" 2>/dev/null)

rm -f /tmp/enoiko-nokey-body

echo
if [ "$checked" -eq 0 ]; then
  bad "no file reads were attempted — this scenario proved nothing"
elif [ "$quiet" -eq 0 ]; then
  ok "all $loud read(s) failed loudly; none returned content without the key"
else
  bad "$quiet of $checked read(s) returned 200 without the key"
fi

# ── does the product DETECT it, or only fail on demand? ──
#
# The reads above prove the failure is loud when someone asks for a file. This
# asks whether anything notices without being asked, which is the difference
# between "an operator finds out from 500s" and "an operator gets a finding".
#
# `backend_consistency` records `blob_unreadable` (severity `data_loss`, with
# `affected_files` and the full `error_chain`) for exactly this — its comment
# names "decrypt failure (missing key)". But it is `?deep=true` ONLY, and the
# default schedule (`consistency_batch=168h`) passes no arguments, so the
# periodic sweep is shallow and sees nothing. That gap matters most during a
# key rotation: drop an old pair before `backend_rotate` has finished and the
# chunks still carrying its fingerprint go unreadable, with no scheduled
# warning.
# The error's TYPE, not just its loudness.
#
# This is the end-to-end half of the `StorageKeyUnavailable` guarantee, and
# the only thing that pins it. The unit tests in `file_retrieval_service`
# prove the kind can be RECOVERED from a boxed `io::Error`; they construct
# that box themselves, so they say nothing about whether chunk assembly still
# produces one. Reverting `blob_handler` to `io::Error::other(e.to_string())`
# leaves every unit test green and silently returns `InternalError` here —
# which is exactly what happened while this assertion was missing.
#
# A 500 is correct and its body is deliberately generic (sanitised to avoid
# leaking internals); `error_type` is the contract a consumer switches on, so
# it is the thing worth asserting.
case "${FIRST_TYPE:-none}" in
  StorageKeyUnavailable)
    ok "error_type is StorageKeyUnavailable — the kind survived every boundary" ;;
  InternalError)
    bad "error_type collapsed to InternalError — the kind was lost on the way out"
    echo "      Usually: chunk assembly stringified the error instead of boxing it." >&2
    echo "      See blob_handler.rs and stream_read_error() in file_retrieval_service." >&2 ;;
  *)
    bad "error_type is '${FIRST_TYPE:-none}', expected StorageKeyUnavailable" ;;
esac

echo
echo "[upgrade] does a DEEP sweep notice, unprompted?"
SWEEP="$(curl -fsS -X POST -H "Authorization: Bearer $TOKEN" \
  "$SRV_BASE_URL/api/admin/jobs/consistency_batch/trigger?deep=true" 2>/dev/null)"
UNREADABLE="$(echo "$SWEEP" | jq -r \
  '.outcome.extra.per_check.backend_consistency.extra.finding_count // 0' 2>/dev/null)"

if [ "${UNREADABLE:-0}" -gt 0 ]; then
  ok "a deep sweep reports $UNREADABLE finding(s) — the product detects this"
else
  # Not a failure of this scenario: it would mean the detector's coverage
  # changed, which is worth knowing loudly but is a separate claim from
  # "reads fail safely".
  printf '  \033[1;33m⚠\033[0m  a deep sweep reported NO findings — `blob_unreadable`\n'
  printf '      coverage may have changed; see backend_consistency_service.rs\n'
fi

echo
echo "[upgrade] what the CLIENT sees (the first refusal, verbatim):"
echo "      ${FIRST_REFUSAL:-<none captured>}" | sed 's/^/      /'

echo
echo "[upgrade] what the server said while refusing:"
grep -iE "key_fp|decrypt|OXCPT|encryption" "$LOG" | tail -4 | sed 's/^/      /' \
  || echo "      (nothing matched — worth checking the log by hand)"

echo
if [ "$fail" -eq 0 ]; then
  echo "  The data is intact and unreadable at the same time, and the server"
  echo "  says so rather than pretending otherwise. That is the most this can"
  echo "  assert while a missing key remains a non-error at boot."
fi
exit "$fail"
