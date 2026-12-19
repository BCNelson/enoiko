#!/usr/bin/env bash
# =============================================================
# tests/upgrade/check-fixtures.sh — audit the committed fixtures where they lie
# =============================================================
# No database, no server, no boot. A storage object's NAME is its content
# address, so this needs nothing but the directory — which makes it the one
# scenario that can run before Postgres is up, and the fastest way to learn
# that a fixture was damaged in the REPO rather than by the code: a bad merge,
# a truncated checkout, a well-meaning reformat of `db.sql`.
#
# It is not a substitute for replaying them. A fixture can be perfectly intact
# and still fail under a newer binary, which is the whole reason it exists.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
cd "$REPO"

fail=0
ok()  { printf '  \033[1;32m✅\033[0m %s\n' "$1"; }
bad() { printf '  \033[1;31m❌\033[0m %s\n' "$1" >&2; fail=1; }

shopt -s nullglob
FIXTURES=("$HERE"/fixture*/)
if [ ${#FIXTURES[@]} -eq 0 ]; then
  echo "[upgrade] no committed fixtures to check"
  exit 0
fi

# An object is stored either raw, or inside the OXCPT frame the storage layer
# writes. Both shapes are handled by DETECTING which one is there, rather than
# assuming: an unencrypted local entry is still wrapped (with an all-zero key
# fingerprint), so "hash the file and compare to its name" is right for a
# bundle and wrong for a storage tree.
#
#   OXCPT | version(2) | key_fp(8) | body    → 15-byte header
#   key_fp all zeros ⇒ plaintext-v1, body IS the content, so it is verifiable
#   key_fp non-zero  ⇒ encrypted-v1, and without the key the content cannot be
#                      checked at all — reported, never failed
verify_object() {
  local f="$1" want
  want="$(basename "$f" .blob)"

  local magic
  magic="$(head -c 5 "$f" 2>/dev/null)"

  local got kind
  if [ "$magic" = "OXCPT" ]; then
    local fp
    fp="$(tail -c +8 "$f" 2>/dev/null | head -c 8 | xxd -p)"
    if [ "$fp" = "0000000000000000" ]; then
      kind="plaintext-v1"
      got="$(tail -c +16 "$f" | b3sum --no-names 2>/dev/null)"
    else
      echo "encrypted"
      return 0
    fi
  else
    kind="raw"
    got="$(b3sum --no-names "$f" 2>/dev/null)"
  fi

  if [ "$got" = "$want" ]; then
    echo "ok"
  else
    echo "MISMATCH($kind) got=$got"
  fi
}

for dir in "${FIXTURES[@]}"; do
  name="$(basename "$dir")"
  echo "[upgrade] $name"

  # A missing half is said out loud, not skipped: the likeliest cause is a
  # half-finished capture, and silence would let it reach CI as "nothing here".
  for part in db.sql storage expected.json fixture.vars; do
    if [ -e "$dir/$part" ]; then ok "has $part"; else bad "$name is missing $part"; fi
  done

  if [ -f "$dir/expected.json" ]; then
    if jq -e . "$dir/expected.json" >/dev/null 2>&1; then
      n_files=$(jq '.files | length' "$dir/expected.json")
      n_folders=$(jq '.folders | length' "$dir/expected.json")
      n_drives=$(jq '.drives | length' "$dir/expected.json")
      ok "expected.json parses — $n_drives drive(s), $n_folders folder(s), $n_files file(s)"
      # A fixture recording nothing would satisfy every assertion about its
      # contents. That is the vacuous-green shape, and it is a failure here.
      [ "$n_files" -gt 0 ] || bad "$name records ZERO files — it would pass vacuously"
    else
      bad "$name/expected.json is not valid JSON"
    fi
  fi

  if [ -d "$dir/storage" ]; then
    objects=0 verified=0 encrypted=0
    while IFS= read -r f; do
      objects=$((objects + 1))
      case "$(verify_object "$f")" in
        ok)        verified=$((verified + 1)) ;;
        encrypted) encrypted=$((encrypted + 1)) ;;
        MISMATCH*) bad "$name: $(basename "$f") does not hash to its name" ;;
      esac
    done < <(find "$dir/storage" -name '*.blob')

    if [ "$objects" -eq 0 ]; then
      bad "$name has a storage tree with no objects at all"
    else
      ok "$objects object(s): $verified verified, $encrypted not verifiable (encrypted)"
    fi
  fi
  echo
done

if [ "$fail" -ne 0 ]; then
  echo "[upgrade] a committed fixture does not verify. Before suspecting the" >&2
  echo "[upgrade] code: check git for damage to the fixture itself —" >&2
  echo "[upgrade]   git log --oneline -- tests/upgrade/<fixture>" >&2
  echo "[upgrade]   git diff HEAD -- tests/upgrade/<fixture>" >&2
  exit 1
fi
echo "[upgrade] every committed fixture verifies"
