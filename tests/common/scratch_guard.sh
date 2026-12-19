#!/usr/bin/env bash
# =============================================================
# tests/common/scratch_guard.sh — the only place a suite deletes anything
# =============================================================
# `rm -rf` with a computed path is how a test script deletes someone's home
# directory. The backup suite already came close: cleanup removed
# `$(dirname "$BUNDLE")`, the `--archive` path pointed BUNDLE at an unpacked
# archive directly in /tmp, and cleanup therefore ran `rm -rf /tmp`. macOS
# refused it, and that refusal was the only thing between a log line and a
# catastrophe.
#
# So deletion goes through here, and the rules are structural rather than
# remembered. Sourced, never executed.
#
# A suite sets two things before sourcing (or immediately after):
#   SRV_SUITE_DIR  absolute path to the suite's own directory — the second
#                  allowlisted prefix, alongside /tmp/enoiko-*
#   SRV_LOG_TAG    short name for messages, e.g. `backup`, `upgrade`
# =============================================================

: "${SRV_LOG_TAG:=harness}"

# Remove a scratch directory this suite created — and refuse everything else.
#
#   * the path must be non-empty and ABSOLUTE — an empty variable must never
#     expand into `rm -rf ""`, and a relative one must never resolve against
#     whatever directory the caller happens to be in;
#   * it must match a name a suite creates, which is the whole allowlist:
#     `/tmp/enoiko-*` or something under `$SRV_SUITE_DIR`;
#   * it must not BE one of those prefixes — `/tmp` matches nothing here, and
#     a path that normalises to a parent is refused;
#   * no `..` anywhere, so a crafted or mistaken path cannot climb out.
#
# A refusal is loud and non-fatal: the caller is cleaning up, and leaving a
# directory behind is always better than removing the wrong one.
srv_rm_scratch() {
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
      echo "[$SRV_LOG_TAG] refusing to remove a relative path: $target" >&2
      return 1
      ;;
  esac
  case "$target" in
    *..*)
      echo "[$SRV_LOG_TAG] refusing to remove a path containing '..': $target" >&2
      return 1
      ;;
  esac

  # Exactly the shapes a suite creates, and never their parents. An unset
  # SRV_SUITE_DIR must not collapse this to `/?*` and allow everything, so it
  # is required here rather than defaulted.
  local suite="${SRV_SUITE_DIR:?srv_rm_scratch needs SRV_SUITE_DIR}"
  case "$target" in
    /tmp/enoiko-?*) ;;
    "$suite"/?*) ;;
    *)
      echo "[$SRV_LOG_TAG] refusing to remove '$target' — not a path this suite creates" >&2
      echo "[$SRV_LOG_TAG] (allowed: /tmp/enoiko-* or something under $suite)" >&2
      return 1
      ;;
  esac

  [ -e "$target" ] || return 0
  rm -rf -- "$target"
}
