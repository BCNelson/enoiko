#!/usr/bin/env python3
"""Prepare a cherry-pick of an upstream OxiCloud pull request.

Enoiko tracks upstream by cherry-picking, and the mechanical half of that is
easy to get wrong in ways that are invisible afterwards:

* a contributor's PR lives on THEIR fork under a branch name you have to look
  up — it is not a ref in this repository;
* ``FETCH_HEAD`` is per-worktree, so fetching in one checkout and picking in
  another silently finds nothing;
* ``cherry-pick -x`` records the upstream SHA but leaves the message's issue
  references pointing at OUR tracker, so ``(#556)`` resolves to the wrong
  issue;
* and the decision itself goes unrecorded unless someone remembers the ledger.

This script does that mechanical half and stops at the first thing needing
judgement. It deliberately does NOT rebase and does NOT open a pull request:
a rebase of an unverified pick just moves conflicts around, and creating the
PR would skip the moment where someone should read the diff.

Two things it cannot do, by construction:

* decide whether the bug still exists HERE. Enoiko has diverged from the fork
  point by hundreds of commits, concentrated in AuthZ, so a fix that is
  correct upstream may already be fixed differently here — and cherry-picking
  that one REVERTS our work with an older patch. That is the triage question,
  and it is answered by reading code, not by this tool.
* resolve a conflict. It reports which files and which commit, and leaves the
  tree for you.

Usage::

    scripts/pick_upstream.py 903
    scripts/pick_upstream.py 903 --worktree /tmp/pick-903

It refuses to run unless the PR already has a row in the ledger
(``docs/plan/upstream-pick-ledger.md``). That is not bureaucracy: the ledger is
the only place recording why a change was NOT taken, and a tool that lets you
skip it is a tool that lets the ledger go stale.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

UPSTREAM_REPO = os.environ.get("UPSTREAM_REPO", "AtalayaLabs/OxiCloud")
LEDGER = Path("docs/plan/upstream-pick-ledger.md")
PROVENANCE = Path("scripts/upstream_provenance.py")

# The bare-issue rule has ONE definition, in upstream_provenance. The PR body we
# carry over is full of `#123` references that would otherwise resolve to OUR
# tracker — the same defect that tool fixes in commit messages — so it is
# imported, not restated.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from upstream_provenance import BARE_ISSUE_RE  # noqa: E402


def run(*args: str, check: bool = True, capture: bool = True,
        cwd: str | Path | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        args, check=check, text=True, cwd=cwd,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
    )


def git(*args: str, check: bool = True) -> str:
    return run("git", *args, check=check).stdout.strip()


def die(msg: str, code: int = 1) -> None:
    print(f"error: {msg}", file=sys.stderr)
    raise SystemExit(code)


def slug(title: str) -> str:
    """A short, filesystem-safe branch suffix from the PR title."""
    s = re.sub(r"\([^)]*\)", "", title)            # drop "(#556)" and scopes
    s = re.sub(r"[^a-zA-Z0-9]+", "-", s).strip("-").lower()
    return "-".join(s.split("-")[:5])[:48] or "pick"


def open_pr(pr: int, wt: Path, skip_check: bool) -> int:
    """Phase two: verify the picked branch, then open the pull request.

    Separate from the pick ON PURPOSE. Folding PR creation into the pick would
    skip the one step a tool cannot do — reading the diff against OUR code
    rather than against upstream's intent.

    The body claims `just check` passed only when this function ran it. A
    script that writes "verified" without verifying is manufacturing evidence,
    which is worse than saying nothing.
    """
    branch = git("-C", str(wt), "branch", "--show-current")
    if not branch.startswith("pick/"):
        die(f"{wt} is on {branch!r}, not a pick/ branch")
    body_src = git("-C", str(wt), "log", "-1", "--format=%B")
    m = re.search(r"Upstream: (\S+)@([0-9a-f]{40})", body_src)
    if not m:
        die("HEAD has no `Upstream:` trailer — run the pick phase first")
    upstream_repo, upstream_sha = m.group(1), m.group(2)
    author = git("-C", str(wt), "log", "-1", "--format=%an")
    subject = re.sub(r"\s*\([^)]*#\d+\)\s*$", "", git("-C", str(wt), "log", "-1", "--format=%s"))

    verified = ""
    if skip_check:
        print("  --skip-check: the PR body will make no verification claim")
    else:
        print("  running `just check` (this is what licenses the claim in the body)")
        r = run("just", "check", check=False, capture=False, cwd=wt)
        if r.returncode != 0:
            die("`just check` failed — fix it before opening the PR", code=4)
        verified = ("- `just check` passes (fmt + `clippy --all-features "
                    "--all-targets -D warnings`)\n")

    tests = git("-C", str(wt), "show", "HEAD", "--", "src/")
    n_tests = len(re.findall(r"^\+\s*#\[(?:tokio::)?test\]", tests, re.M))
    tests_line = (f"- {n_tests} test(s) come with the change\n" if n_tests else
                  "- NO tests accompany this change — AGENTS.md asks for coverage "
                  "in the same PR\n")

    # The upstream author's own description is the best account of the change.
    # Carrying it over, with provenance prepended, beats anything we would write
    # from the diff — and its `#123` references are rewritten so they point at
    # upstream's tracker instead of resolving to unrelated issues here.
    try:
        original = json.loads(run(
            "gh", "pr", "view", str(pr), "--repo", upstream_repo, "--json", "body",
        ).stdout)["body"].strip()
    except subprocess.CalledProcessError:
        original = ""
    original = BARE_ISSUE_RE.sub(rf"{upstream_repo}#\1", original)
    carried = (f"## Original description\n\n> Carried over verbatim from "
               f"{upstream_repo}#{pr}; issue references rewritten to point "
               f"upstream.\n\n{original}\n\n" if original else
               "_The upstream pull request carries no description._\n\n")

    body = f"""Cherry-picked from upstream OxiCloud. **All of the work here is
[@{author}](https://github.com/{author})'s** — I am the committer, not the author.

- upstream PR: {upstream_repo}#{pr}
- upstream commit: `{upstream_repo}@{upstream_sha}`

Enoiko inherited this code at the fork, so the gap is ours too.

{carried}## Verification

{verified}{tests_line}- provenance normalised by `scripts/upstream_provenance.py`, so the trailer is
  clickable and issue references resolve to upstream's tracker rather than ours

Recorded in `docs/plan/upstream-pick-ledger.md`.
"""
    run("git", "-C", str(wt), "push", "-u", "origin", branch, capture=False)
    run("gh", "pr", "create", "--repo", "Enoiko/enoiko",
        "--title", subject, "--body", body, capture=False)
    print(f"\n  Opened. Ledger row for #{pr}: set it to `pending` NOW — the state "
          f"means 'taken, in flight', and it is what stops someone else picking "
          f"the same change while this sits in review. `merged` when it lands.")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("pr", type=int, help="upstream pull request number")
    ap.add_argument("--worktree", help="worktree to use. An EXISTING one is "
                    "reused — the branch is checked out there, keeping its "
                    "`target/` build cache, which is the difference between a "
                    "minute and an hour. Created if absent. "
                    "(default: .claude/worktrees/pick-<pr>)")
    ap.add_argument("--open-pr", action="store_true",
                    help="second phase: verify the already-picked branch and open "
                         "the pull request. Run it AFTER reading the diff — that "
                         "is why it is a separate invocation.")
    ap.add_argument("--skip-check", action="store_true",
                    help="with --open-pr: do not run `just check`. The PR body "
                         "then makes NO claim about verification, because the "
                         "tool did not earn one.")
    ap.add_argument("--allow-missing-ledger", action="store_true",
                    help="proceed without a ledger row — for a change you are "
                         "about to add a row for, not a way to skip the record")
    args = ap.parse_args()

    if not LEDGER.exists() or not PROVENANCE.exists():
        die("run me from the repository root")

    if args.open_pr:
        wt = Path(args.worktree or f".claude/worktrees/pick-{args.pr}")
        if not wt.exists():
            die(f"{wt} does not exist — pass --worktree, or run the pick phase first")
        return open_pr(args.pr, wt, args.skip_check)

    # 1. the ledger gate, before anything is fetched or created.
    if not args.allow_missing_ledger:
        text = LEDGER.read_text(encoding="utf-8")
        if f"#{args.pr}" not in text:
            die(f"#{args.pr} has no row in {LEDGER}.\n"
                f"       Triage it first and record the decision — that record is\n"
                f"       the point of the ledger. Then re-run, or pass\n"
                f"       --allow-missing-ledger if you are adding the row now.")

    # 2. resolve the PR's fork and head ref. A PR from a fork is not a ref here.
    try:
        meta = json.loads(run(
            "gh", "pr", "view", str(args.pr), "--repo", UPSTREAM_REPO,
            "--json", "headRefName,headRepositoryOwner,headRepository,title,state,commits",
        ).stdout)
    except subprocess.CalledProcessError as e:
        die(f"could not read {UPSTREAM_REPO}#{args.pr}: {e.stderr.strip()}")

    head_ref = meta["headRefName"]
    owner = meta["headRepositoryOwner"]["login"]
    repo = meta["headRepository"]["name"]
    commits = meta["commits"]
    print(f"  {UPSTREAM_REPO}#{args.pr} [{meta['state']}] {len(commits)} commit(s)")
    print(f"  head: {owner}/{repo}@{head_ref}")

    # 3. fetch into a NAMED ref. FETCH_HEAD is per-worktree and would not be
    #    visible from the worktree we are about to create.
    remote_url = f"https://github.com/{owner}/{repo}.git"
    tracking = f"refs/remotes/upstream-pick/{args.pr}"
    run("git", "fetch", remote_url, f"refs/heads/{head_ref}:{tracking}", capture=False)
    tip = git("rev-parse", tracking)

    # 4. branch off origin/main, in its OWN worktree. Never switch the caller's
    #    HEAD: this repository is someone's live checkout.
    branch = f"pick/{args.pr}-{slug(meta['title'])}"
    wt = Path(args.worktree or f".claude/worktrees/pick-{args.pr}")
    git("fetch", "origin", "main")

    if wt.exists():
        # REUSING a worktree is the normal case, not a fallback. A fresh one
        # gets a fresh `target/`, so every pick would pay a full rebuild of
        # ~700 dependencies; checking the branch out where the cache already
        # exists is the difference between a minute and an hour.
        known = git("worktree", "list", "--porcelain")
        if f"worktree {wt.resolve()}" not in known:
            die(f"{wt} exists but is not a worktree of this repository")
        dirty = git("-C", str(wt), "status", "--porcelain", "--untracked-files=no")
        if dirty:
            die(f"{wt} has uncommitted changes — commit or stash them first:\n{dirty}")
        run("git", "-C", str(wt), "switch", "-c", branch, "origin/main", capture=False)
        print(f"  reused worktree: {wt} (build cache kept)  branch: {branch}")
    else:
        run("git", "worktree", "add", "-b", branch, str(wt), "origin/main", capture=False)
        print(f"  worktree: {wt}  branch: {branch}")

    # `just check` runs `cargo clippy --all-features`, which enables
    # `bundled-assets`, whose build.rs PANICS without `static-dist/index.html`.
    # A fresh worktree never has one — it is a build artefact, gitignored — so
    # the obvious verification command fails for a reason that has nothing to do
    # with the pick. Link the caller's build output when there is one.
    #
    # The link must ALSO be excluded explicitly. `.gitignore` says
    # `/static-dist/` with a trailing slash, which matches a DIRECTORY — and a
    # symlink is a FILE, so the pattern misses it: the worktree reports
    # `?? static-dist` while the main checkout, holding a real directory, is
    # clean. The worktree's own `info/exclude` is local, uncommittable, and
    # does match a symlink.
    src_dist = Path("static-dist").resolve()
    if (src_dist / "index.html").exists() and not (wt / "static-dist").exists():
        (wt / "static-dist").symlink_to(src_dist, target_is_directory=True)
        excl = Path(git("-C", str(wt), "rev-parse", "--path-format=absolute",
                        "--git-path", "info/exclude"))
        excl.parent.mkdir(parents=True, exist_ok=True)
        with excl.open("a", encoding="utf-8") as fh:
            fh.write("\n# scripts/pick_upstream.py: the symlink is a FILE, so\n"
                     "# .gitignore's `/static-dist/` directory pattern misses it.\n"
                     "static-dist\n")
        print(f"  linked static-dist -> {src_dist} (so --all-features can build)")
    elif not (src_dist / "index.html").exists():
        print("  note: no static-dist/ here either — `just check` will fail on "
              "`bundled-assets`; use `cargo check --features dev`, or run "
              "`just fe-build` first")

    # 5. pick every commit of the PR, oldest first.
    shas = git("rev-list", "--reverse", f"origin/main..{tip}").split()
    if not shas:
        die("nothing to pick — is the PR already merged into origin/main?")
    for sha in shas:
        subject = git("log", "-1", "--format=%s", sha)
        print(f"  picking {sha[:9]}  {subject[:60]}")
        r = run("git", "-C", str(wt), "cherry-pick", "-x", sha, check=False)
        if r.returncode != 0:
            conflicted = git("-C", str(wt), "diff", "--name-only", "--diff-filter=U")
            print("\n  CONFLICT — stopping here, as designed.", file=sys.stderr)
            print(f"  commit : {sha}", file=sys.stderr)
            print(f"  files  :\n{conflicted}", file=sys.stderr)
            print(f"\n  Resolve in {wt}, then:", file=sys.stderr)
            print("    git -C %s cherry-pick --continue" % wt, file=sys.stderr)
            print("    %s --fix origin/main..HEAD" % PROVENANCE, file=sys.stderr)
            print("\n  Conflicts in AuthZ code are the signal to STOP and ask whether\n"
                  "  this bug still exists here at all.", file=sys.stderr)
            return 2

    # 6. normalise provenance — delegated, never reimplemented, so the rewrite
    #    rule has exactly one definition.
    # It rewrites HEAD's history, so it must run with the WORKTREE as cwd —
    # running it here would rewrite the caller's branch instead.
    prov = str(PROVENANCE.resolve())
    run(sys.executable, "-I", prov, "--fix", "origin/main..HEAD",
        capture=False, cwd=wt)
    check = run(sys.executable, "-I", prov, "--check", "origin/main..HEAD",
                check=False, capture=False, cwd=wt)
    if check.returncode != 0:
        die("provenance still not clean after --fix — do not open a PR from this "
            "branch until that is understood", code=3)

    print("\n  Done. NOT rebased and NO pull request opened — both are deliberate.")
    print("  Next:")
    linked = (wt / "static-dist").exists()
    print(f"    1. build it:  cd {wt} && "
          + ("just check" if linked
             else "cargo check --features dev   # --all-features needs static-dist/"))
    print("    2. read the diff against our own code, not just upstream's intent")
    # The row is printed FILLED IN, not as a template. A placeholder is an
    # invitation to paste it unedited, and `<sha>` in the ledger is worse than
    # no row at all — it looks recorded and names nothing.
    head = git("-C", str(wt), "rev-parse", "--short", "HEAD")
    authors = sorted({git("log", "-1", "--format=%an", s) for s in shas})
    print(f"    3. claim the ledger row for #{args.pr} as `pending`; once merged:")
    print(f"       | [#{args.pr}](https://github.com/{UPSTREAM_REPO}/pull/{args.pr}) "
          f"| {', '.join(authors)} | <area> | — | `merged` | `{head}` | {meta['title']} |")
    print("       (`area` stays yours — the ledger says it is a judgement, not a "
          "title read)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
