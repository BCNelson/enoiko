#!/usr/bin/env bash
# =============================================================
# tests/upgrade/capture.sh — record a committed fixture
# =============================================================
#   tests/upgrade/capture.sh fixture1-plain
#
# Seeds a fresh instance through the API, lets it settle, records what the API
# says about it, then captures BOTH halves: a plain `pg_dump` and a verbatim
# copy of the storage tree. The pair is the fixture — see
# `docs/plan/upgrade-safety.md` § "What a fixture is".
#
# `fixture.vars` must already exist: it is an INPUT, naming the users the seed
# creates and the admin this records as. Everything else is written here, and
# an existing one is refused rather than overwritten.
#
# Record from a CLEAN tree: the fixture stamps `git describe` as the provenance
# of the binary that wrote it, and `-dirty` in that field defeats the purpose.
# =============================================================
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=tests/upgrade/lib.sh
source "$HERE/lib.sh"
cd "$REPO"

FIXTURE="${1:-}"
[ -n "$FIXTURE" ] || { echo "usage: capture.sh <fixture>" >&2; exit 2; }

DIR="$(upgrade_fixture_dir "$FIXTURE")"
[ -f "$DIR/fixture.vars" ] || {
  echo "[upgrade] $FIXTURE needs a fixture.vars naming its users — it is an input, not output" >&2
  exit 2
}

# Refuse rather than overwrite. A fixture is a committed artifact; silently
# replacing one turns a re-record into an unreviewable full-file diff with no
# record of why. `README.md` and `fixture.vars` deliberately survive.
for part in db.sql storage expected.json; do
  [ -e "$DIR/$part" ] && {
    echo "[upgrade] $FIXTURE/$part already exists." >&2
    echo "[upgrade] Re-record deliberately:  rm -rf $DIR/{db.sql,storage,expected.json}" >&2
    exit 2
  }
done

srv_guard_db || exit 1

SEED_STORAGE=""
LOG="$(mktemp -t enoiko-upgrade-capture-log)"

cleanup() {
  srv_stop
  if [ -n "${UPGRADE_KEEP:-}" ]; then
    echo "[upgrade] kept: storage=$SEED_STORAGE log=$LOG"
    return
  fi
  srv_rm_scratch "$SEED_STORAGE"
  rm -f "$LOG"
}
trap cleanup EXIT

echo "══ capturing $FIXTURE ══"

upgrade_build_server || exit 1
upgrade_build_checker || exit 1
bash "$COMMON/spawn-db.sh" >/dev/null 2>&1 || { echo "[upgrade] spawn-db failed" >&2; exit 1; }

SEED_STORAGE="$(upgrade_mktemp_dir seed)"
# Encrypted BEFORE the first write, if this fixture is one: the whole point is
# that the captured tree holds OXCPT-encrypted objects, which only happens if
# the entry is encrypted while the seed is uploading.
upgrade_encryption_env "$DIR" "$SEED_STORAGE" || exit 1
upgrade_boot "$SEED_STORAGE" "$DATABASE_URL" "$LOG" || exit 1

echo "[upgrade] seeding"
upgrade_hurl "$HERE/seed.hurl" "$DIR" || { echo "[upgrade] seeding failed" >&2; exit 1; }

ADMIN_USER="$(upgrade_var "$DIR" up_admin_user)"
ADMIN_PASS="$(upgrade_var "$DIR" up_admin_pass)"
TOKEN="$(upgrade_login "$ADMIN_USER" "$ADMIN_PASS")"
[ -n "$TOKEN" ] || { echo "[upgrade] could not log in as $ADMIN_USER" >&2; exit 1; }

# Quiesce before recording. Both waits matter for different reasons: a running
# startup job makes a consistency detector report a race as a finding, and an
# undrained tree-etag queue makes the next boot move folder ETags that nothing
# touched.
echo "[upgrade] waiting for startup jobs"
upgrade_wait_for_jobs "$TOKEN" || exit 1
echo "[upgrade] waiting for tree_etag_dirty to drain"
upgrade_wait_for_tree_etag_drain "$DATABASE_URL" || exit 1

# A fixture with no multi-chunk file cannot exercise reassembly at all, and
# every assertion about it would still pass — the vacuous shape again. Refuse
# rather than record one, since the failure is invisible afterwards.
MULTI="$(psql "$DATABASE_URL" -tAq -c \
  "SELECT count(*) FROM storage.chunk_manifests WHERE array_length(chunk_hashes, 1) > 1" 2>/dev/null)"
if [ "${MULTI:-0}" -lt 1 ]; then
  echo "[upgrade] REFUSING: no file in this fixture spans more than one chunk." >&2
  echo "[upgrade] Chunk reassembly would be untested — see up_home_video_name." >&2
  exit 1
fi
echo "[upgrade] chunk manifests spanning >1 chunk: $MULTI"
psql "$DATABASE_URL" -tAq -c \
  "SELECT '  ' || array_length(chunk_hashes, 1) || ' chunks' FROM storage.chunk_manifests ORDER BY array_length(chunk_hashes, 1) DESC LIMIT 3" 2>/dev/null

# ── record what the API says, before stopping the server ──
mkdir -p "$DIR"
PG_NUM="$(upgrade_pg_version_num)"
PG_MAJOR="$(upgrade_pg_major)"
HEAD="$(upgrade_migration_head)"
# Provenance, with dirtiness judged EXCLUDING this fixture's own outputs.
#
# `git describe --dirty` cannot be used directly: re-recording begins by
# removing `db.sql`, `storage/` and `expected.json`, so the tree is dirty by
# construction at this moment and every fixture would be stamped `-dirty`
# however clean the code is. What the warning is actually for is uncommitted
# CODE, which is what this asks about.
# Excludes EVERY fixture directory, not just this one. Re-recording both in
# sequence means the other's outputs are missing while this one is captured,
# and a sibling fixture's state cannot affect what is recorded here — the
# suite's SCRIPTS can, so they stay in scope.
VERSION="$(git describe --tags --always 2>/dev/null || echo unknown)"
if [ -n "$(git status --porcelain -- . ":(exclude)tests/upgrade/fixture*" 2>/dev/null)" ]; then
  VERSION="$VERSION-dirty"
  echo "[upgrade] ⚠ recording with UNCOMMITTED CHANGES outside $FIXTURE —" >&2
  echo "[upgrade]   provenance will say '-dirty', which defeats a fixture whose" >&2
  echo "[upgrade]   whole point is naming what wrote it. Commit first." >&2
fi

run_cli "$CHECKER_BIN" record \
  --base-url "$SRV_BASE_URL" \
  --user "$ADMIN_USER" --password "$ADMIN_PASS" \
  --subject "$(upgrade_var "$DIR" up_bob_user):$(upgrade_var "$DIR" up_bob_pass)" \
  --subject "$(upgrade_var "$DIR" up_carol_user):$(upgrade_var "$DIR" up_carol_pass)" \
  --share-password "$(upgrade_var "$DIR" up_share_password)" \
  --fixture "$FIXTURE" \
  --recorded-at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --product-version "$VERSION" \
  --migration-head "${HEAD:-unknown}" \
  --postgres-version-num "${PG_NUM:-0}" \
  --postgres-major "${PG_MAJOR:-0}" \
  --out "$DIR/expected.json" || exit 1

srv_stop

# ── capture both halves ──
#
# Plain SQL (`-F p`), matching the backup suite's CI-fixture profile: a
# re-record then shows up as a reviewable diff, and a credential sweep could
# grep it if this fixture ever needed one. (It does not — credentials here are
# deliberate.)
echo "[upgrade] dumping the database"
run_cli pg_dump -F p --no-owner --no-privileges -f "$DIR/db.sql" "$DATABASE_URL" || {
  echo "[upgrade] pg_dump failed" >&2; exit 1
}

echo "[upgrade] copying the storage tree"
mkdir -p "$DIR/storage"
# `.dedup_temp` is transient staging. `*.lock` are Tantivy's per-process locks
# in `.search-index/` — the index itself IS kept, because an existing search
# index is real upgrade surface (a Tantivy format change would break exactly
# this), but a committed stale lock would travel to every replay and could
# block the instance that mounts it.
( cd "$SEED_STORAGE" && tar -cf - --exclude='.dedup_temp' --exclude='*.lock' . ) \
  | ( cd "$DIR/storage" && tar -xf - ) || {
  echo "[upgrade] copying storage failed" >&2; exit 1
}

# ── a digest over the two halves that are not self-describing ──
#
# A storage object's NAME is its content address, so a damaged one is caught
# by re-hashing it. `db.sql` and `expected.json` have no such property:
#
#   * a truncated `db.sql` surfaces only when `psql` fails much later, as a
#     restore error rather than as "the fixture is damaged";
#   * a corrupted `expected.json` that still parses is caught by NOTHING. It
#     would quietly become the new expectation, and every run would pass
#     against it.
#
# Same reasoning as the backup bundle's `dump_sha256`. `shasum -c` format so
# the check needs no bespoke parser.
echo "[upgrade] writing digests"
( cd "$DIR" && shasum -a 256 db.sql expected.json fixture.vars > digests.txt ) || {
  echo "[upgrade] could not write digests" >&2; exit 1
}

echo
echo "[upgrade] ✅ captured $FIXTURE"
du -sh "$DIR"
echo "  objects: $(find "$DIR/storage" -name '*.blob' | wc -l | tr -d ' ')"
echo "  files recorded: $(jq '.files | length' "$DIR/expected.json")"
echo
echo "Prove it before committing it:"
echo "  tests/upgrade/replay.sh $FIXTURE"
