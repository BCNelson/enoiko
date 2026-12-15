#!/usr/bin/env python3
"""Which local branches are merged, when the merge queue rewrites history.

`git branch --merged` tests whether a branch TIP is an ancestor of the target.
Rebase-merge gives every commit a new SHA, so that test reports a fully merged
branch as unmerged — and `git branch -d` refuses to delete it.

Worse, it is INTERMITTENT. A branch sitting directly on top of `main` with
nothing merged in between rebases to a no-op fast-forward, keeping its SHAs, so
`--merged` lists it correctly. The same branch, had `main` moved first, gets
rewritten and vanishes from the list. Both branches merged the same way; only
one is reported. That is why neither answer can be trusted on its own:

    chore/dependabot            --merged: NO   (merged as PR #41)
    docs/cryptographic-posture  --merged: YES  (merged as PR #46)

`git cherry` compares by PATCH-ID instead, which survives a clean rebase. Better,
but it folds in context lines: a file that drifted around your change between
branching and merging produces a `+` for a commit that IS merged. It never
under-reports, so `-` is trustworthy and `+` means "look closer".

So the authoritative source is GITHUB. A pull request records what was merged
regardless of how the commits were rewritten, and `delete_branch_on_merge`
removing the remote branch is itself corroboration. This script asks GitHub
first and falls back to `git cherry` only for branches with no PR.

Read-only: it prints, it never deletes. The deletion it suggests is `-D`, not
`-d`, because `-d` uses the ancestor test this whole script exists to work
around.

Usage:
    scripts/branch-status.sh              # local branches vs the default branch
    scripts/branch-status.sh --remote     # origin/* too (stale-branch cleanup)
    scripts/branch-status.sh --base dev
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys


def sh(*args: str) -> str:
    r = subprocess.run(args, capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else ""


def branches(remote: bool) -> list[str]:
    ref = "refs/remotes/origin/" if remote else "refs/heads/"
    out = sh("git", "for-each-ref", "--format=%(refname:short)", ref)
    # `refs/remotes/origin/HEAD` shortens to bare `origin`, NOT `origin/HEAD`,
    # so skipping the latter alone let the symbolic ref through and the script
    # printed `git branch -D origin` — a delete command for something that is
    # not a branch. A tool that emits destructive commands must not emit wrong
    # ones, so both spellings are skipped.
    skip = {"origin", "origin/HEAD", "origin/main", "main", "master", "origin/master"}
    return [b for b in out.split("\n") if b and b not in skip]


def pr_for(branch: str, repo: str) -> dict | None:
    """The PR whose head is this branch, newest first. None when there is none."""
    head = branch.removeprefix("origin/")
    out = sh("gh", "pr", "list", "--repo", repo, "--head", head,
             "--state", "all", "--limit", "5",
             "--json", "number,state,mergedAt,headRefName")
    if not out:
        return None
    try:
        rows = [r for r in json.loads(out) if r.get("headRefName") == head]
    except json.JSONDecodeError:
        return None
    if not rows:
        return None
    # Prefer a merged PR over an open or closed one for the same head.
    rows.sort(key=lambda r: (r["state"] != "MERGED", -r["number"]))
    return rows[0]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--remote", action="store_true", help="also check origin/*")
    ap.add_argument("--base", default="origin/main", help="merge target (default origin/main)")
    a = ap.parse_args()

    # Resolve the repo from `origin` EXPLICITLY, never `gh repo view`. This is a
    # fork with several remotes (origin=Enoiko, oxicloud=upstream, ed=a personal
    # fork), and `gh repo view` resolved to the UPSTREAM one — so every query
    # went to a repository where our branch names have no PRs, every branch came
    # back "no PR", and the patch-id fallback silently supplied the verdict.
    url = sh("git", "remote", "get-url", "origin")
    repo = ""
    if url:
        tail = url.removesuffix(".git").replace(":", "/")
        parts = [p for p in tail.split("/") if p]
        if len(parts) >= 2:
            repo = "/".join(parts[-2:])
    if not repo:
        print("cannot resolve origin; falling back to patch-id only", file=sys.stderr)

    sh("git", "fetch", "origin", "--quiet")
    rows, deletable = [], []

    for b in branches(a.remote):
        ahead = sh("git", "rev-list", "--count", f"{a.base}..{b}") or "?"
        unique = len([l for l in sh("git", "cherry", a.base, b).split("\n")
                      if l.startswith("+")])
        pr = pr_for(b, repo) if repo else None

        if pr and pr["state"] == "MERGED":
            verdict, note = "MERGED", f"PR #{pr['number']}"
            deletable.append(b)
        elif pr and pr["state"] == "OPEN":
            verdict, note = "open", f"PR #{pr['number']}"
        elif pr:
            verdict, note = "closed", f"PR #{pr['number']} (not merged)"
        elif unique == 0:
            # No PR, but every patch is upstream. Trustworthy: cherry's `-`
            # never under-reports.
            verdict, note = "MERGED", "no PR; all patches upstream"
            deletable.append(b)
        else:
            verdict, note = "ahead", f"{unique} unique patch(es)"

        rows.append((verdict, b, ahead, note))

    w = max((len(r[1]) for r in rows), default=10)
    print(f"  {'branch'.ljust(w)}  {'verdict':8}  ahead  note")
    for verdict, b, ahead, note in sorted(rows, key=lambda r: (r[0] != "MERGED", r[1])):
        print(f"  {b.ljust(w)}  {verdict:8}  {ahead:>5}  {note}")

    if deletable:
        print(f"\n  safe to delete ({len(deletable)}):")
        local = [b for b in deletable if not b.startswith("origin/")]
        rem = [b.removeprefix("origin/") for b in deletable if b.startswith("origin/")]
        # -D, not -d: `-d` uses the ancestor test this script works around.
        if local:
            print(f"    git branch -D {' '.join(local)}")
        if rem:
            print(f"    git push origin --delete {' '.join(rem)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
