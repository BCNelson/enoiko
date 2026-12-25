# Upstream pick ledger

**Every OxiCloud PR or issue we have looked at, and what we decided.** Check
this before triaging an upstream change; append to it the moment a decision is
made, including a decision to decline.

## Why this file exists

Upstream keeps moving — 132 open issues and a PR queue that merges in bursts.
Without a record, the same change gets re-triaged every few weeks by whoever
notices it, and a change deliberately declined gets picked up later by someone
who was not in that conversation. The cost is not the triage; it is
**re-litigating a decision nobody wrote down**, and the risk is cherry-picking
a fix for a bug this repo already fixed differently — which on an AuthZ change
means silently reverting our own work with an older patch.

Provenance in git answers "where did this commit come from". It cannot answer
"why did we NOT take that one", and the second question is the expensive one.

## How to use it

1. Before picking anything, search this file for the upstream ref.
2. After deciding, add a row — **including `declined` and `superseded`**. A
   decision missing from here will be made again.
3. Then run `scripts/pick_upstream.py <pr>`, which is described below and
   refuses to start if step 2 was skipped.

## Modus operandi

`scripts/pick_upstream.py <pr>` does the mechanical half and stops at the first
thing needing judgement:

```bash
# reuse a worktree you already built in — the usual form
scripts/pick_upstream.py 903 --worktree .claude/worktrees/picks
```

1. **Ledger gate.** It refuses to run unless the PR already has a row here.
   Not bureaucracy — this file is the only record of why something was *not*
   taken, and a tool that lets you skip it is a tool that lets it go stale.
   `--allow-missing-ledger` exists for the case where you are adding the row
   in the same change, not as a way around the record.
2. **Resolves the fork.** A contributor's PR lives on THEIR repository under a
   branch name you have to look up; it is not a ref here. It fetches into
   `refs/remotes/upstream-pick/<pr>` — a named ref, because `FETCH_HEAD` is
   per-worktree and fetching in one checkout while picking in another finds
   nothing.
3. **A worktree**, on a branch off `origin/main` — never your HEAD, because
   this repository is someone's live checkout.

   **Point `--worktree` at one you already have.** A fresh worktree gets a
   fresh `target/`, so each pick would rebuild ~700 dependencies; reusing one
   keeps the cache (currently ~700 MB) and turns an hour into a minute. The
   script checks the branch out there, refusing if the tree is dirty. Without
   `--worktree` it creates `.claude/worktrees/pick-<pr>`, which is correct but
   slow the first time.

   It also links your `static-dist/` into the worktree, because `just check`
   runs `--all-features`, which enables `bundled-assets`, whose `build.rs`
   panics without `static-dist/index.html` — a fresh worktree never has one.
   The link is written to the worktree's `info/exclude`, since `.gitignore`'s
   `/static-dist/` is a DIRECTORY pattern and a symlink is a file.
4. **`cherry-pick -x` every commit**, oldest first, preserving the upstream
   contributor as AUTHOR — we are only the committer.
5. **Delegates provenance** to `scripts/upstream_provenance.py --fix`, never
   reimplementing the rewrite rule, so `#556` → `AtalayaLabs/OxiCloud#556` has
   exactly one definition. It then re-runs `--check` and refuses to finish if
   the result is still unclean.
6. **Prints the ledger row filled in** — real author, real SHA. A `<sha>`
   placeholder in this file is worse than no row: it looks recorded and names
   nothing.

**On conflict it stops**, naming the commit and the files, and leaves the tree.
A conflict in AuthZ code is not a merge problem to solve — it is the signal to
go back to the triage question, because it usually means we already fixed that
bug differently.

**What it deliberately does not do:** rebase, or open the pull request.
Rebasing an unverified pick only moves conflicts around, and `gh pr create`
would skip the moment where someone should read the diff against *our* code
rather than against upstream's intent.

**What it cannot do:** answer the triage question, or resolve a conflict.
Both need someone who knows what this repository changed since the fork.

After it finishes: build (`just check` in the worktree), read the diff, open the
PR by hand, and update the row to `merged` once it lands.

## Decisions

The normal path is **`triage` → `pending` → `merged`**. The other three are
terminal: they end the row.

| value | meaning |
|---|---|
| `triage` | seen, not yet assessed. Says nothing except "we know it exists" |
| `pending` | assessed and accepted: a branch exists, usually an Enoiko PR too, not yet merged. **Claim the row when you start** — a pick can sit in review for weeks, and without this state two people take the same change |
| `merged` | in Enoiko, by cherry-pick or direct merge; the Enoiko PR is recorded |
| `superseded` | already fixed here, differently — do **not** pick, it would revert our version |
| `reimplemented` | the bug is real here but the code diverged; written fresh, with the upstream PR as a specification |
| `declined` | deliberately not taken; the reason is the point of the row |

A `triage` row is a promise to look. If it has sat for a release cycle it is
really a `declined` that nobody wanted to write, and saying so is more useful
than leaving it ambiguous.

Telling upstream happens by itself: the Enoiko PR body references the upstream
PR, which posts a cross-reference onto that thread — so anyone reading it there
sees the change was taken here, with the author credited by name.

## The ledger

**One table.** Everything we have looked at, whatever its state — a change
already in Enoiko and a change still being weighed sit in the same place, so
checking an upstream ref means looking once. Two tables meant checking both and
forgetting the second.

Covers all 32 open upstream PRs as of 2026-12-22 plus what has already landed
here. Twelve authors; the two largest rows (#791 at +14k, #966 at +15k) are each
bigger than everything Pldnwlf has open combined.

**@Pldnwlf is contributing here directly.** They have been in touch and will
fix issues on Enoiko rather than only upstream — which matters to this table,
because they author **eight** of the open `triage` rows, more than anyone else.

So ask before picking one of theirs. A pick resolves the bug but spends their
design twice and credits it once, and the same reasoning already applies to
#791: the author bringing a change here against our current code beats us
reinterpreting their patch against code they have never seen. Where they would
rather we took the upstream patch, the pick is still the right move — the point
is that the question now has someone to ask.

**These are our bugs too.** This repo inherited 441 commits of that code, so a
real bug there is a real bug here until triage proves otherwise. Triage asks one
question per row: *is this bug still present in Enoiko's current code?*

Why the `pending` ones are stuck rather than rejected: upstream's
`Security Audit` fails on 8 advisories its 55-entry `.cargo/audit.toml` does not
cover, and merges appear to run newest-first and stop at the first red PR — so
#903 has been green, mergeable and untouched since 8 December. Nothing has
merged upstream since 13 December.

`area` is a FIRST-PASS READ OF THE TITLE, not a judgement — correct it when you
triage the row.

**The `enoiko` column holds the Enoiko PR. A commit only once it is final.**

The PR identifies the whole change whatever shape it landed in — #966 was five
commits, and naming one of them would have been arbitrary — and, decisively, a
PR number survives a rebase while a SHA does not. The merge queue rebases, so
the SHA that was reviewed is never the SHA that exists on main.

That used to read "a COMMIT where the pick was one commit", with the rebase as
a caveat to remember. The caveat lost, twice in one day: #931 was recorded as
`46b2b770` from the pick branch and the queue rewrote it to `a2b21509`, and
#939's reimplementation was recorded as `4fa06806`, then `f47c6780` after a
local rebase, dangling both times. A rule that depends on remembering a caveat
at exactly the wrong moment is not a rule.

So: write the PR. A SHA is admissible only when read back from `origin/main`
after the merge — which is how `fd7dcae0` and `4bf949ac` came to be correct —
and never copied from a branch. A `merged` row keeps its upstream ref even when the PR is still
open there: without it, the next person reading that PR cannot tell it has
already landed.

**`issue` is the one to read when `decision` is `reimplemented`.** The PR is a
patch against upstream's code; the ISSUE is the bug report, and when our code
has diverged far enough that the patch cannot apply, the issue is the
specification we write against. #939 is the worked case: its patch targets a
table we deleted, and AtalayaLabs/OxiCloud#922 is what Enoiko/enoiko#116 was built
from.

Links are fully qualified. A bare `#914` is how six of these rows used to carry
the number — inside the `what` column, where it reads as OUR tracker. The same
hazard `scripts/upstream_provenance.py --fix` rewrites in commit messages.

**Write the number only once the PR exists.** A predicted number is taken by
whatever is created next — another pull request, or an issue filed in between —
and a row can end up citing a number that was never allocated at all. Until
there is something to link, the cell holds the BRANCH name.

Twelve of the thirty-four rows have one. The rest reference no issue upstream —
not an omission here, and `—` says so rather than leaving the cell ambiguous.

| upstream | issue | author | area | +lines | decision | enoiko | what |
|---|---|---|---|---|---|---|---|
| [#1024](https://github.com/AtalayaLabs/oxicloud/pull/1024) | — | dburman | security | +88 | `pending` | `upstream-pick/1024` | fix(tls): install `aws-lc-rs` as the process-wide rustls provider so outbound HTTPS and SMTP offer `X25519MLKEM768`. Real gap here — nothing installed a provider, so reqwest (OIDC, WOPI, webhooks, GeoIP), lettre and ureq fell back to `ring` and offered classical groups only. **S3 was never affected**: `aws-smithy-http-client` enables `prefer-post-quantum` itself, so the SDK has offered the hybrid group all along; `sqlx` keeps `ring` and stays classical. Two amendments on pick: the `install_default()` result is logged to `audit` instead of discarded (a posture control that fails open must say so), and the call sits before `main`'s PDF-child dispatch so "no TLS client precedes the provider" holds by construction. Also corrected `docs/architecture/cryptographic-posture.md`, which called outbound TLS posture "not in this repository" — true of inbound, false of outbound. |
| [#1022](https://github.com/AtalayaLabs/oxicloud/pull/1022) | — | Pldnwlf | security | +6284 | `pending` | [Enoiko#137](https://github.com/Enoiko/enoiko/pull/137) | fix: hardening pass (authz, OIDC, WOPI, uploads, parsing) — see 7 |
| [#1013](https://github.com/AtalayaLabs/oxicloud/pull/1013) | [#910](https://github.com/AtalayaLabs/oxicloud/issues/910) | Pldnwlf | authz | +231 | `triage` | — | fix(folders): refuse cyclic moves, require Delete for cross-drive moves (#910) |
| [#1002](https://github.com/AtalayaLabs/oxicloud/pull/1002) | — | Pldnwlf | authz | +156 | `triage` | — | fix(groups): include Internal group in caller_group_ids |
| [#948](https://github.com/AtalayaLabs/oxicloud/pull/948) | — | p-w | authz | +11 | `superseded` | `36c8c6a3` | Enforce read authorization on collaboration awareness frames |
| [#939](https://github.com/AtalayaLabs/oxicloud/pull/939) | [#922](https://github.com/AtalayaLabs/oxicloud/issues/922) | wesleyhawes | authz | +177 | `reimplemented` | [Enoiko#116](https://github.com/Enoiko/enoiko/pull/116) | fix: honor base path in public share allowlist |
| [#937](https://github.com/AtalayaLabs/oxicloud/pull/937) | [#913](https://github.com/AtalayaLabs/oxicloud/issues/913) | EdouardVanbelle | authz | — | `merged` | `fd7dcae0` | fix(favorites, recent): cleanup rows on grant loss |
| [#931](https://github.com/AtalayaLabs/oxicloud/pull/931) | [#914](https://github.com/AtalayaLabs/oxicloud/issues/914) | Pldnwlf | authz | +82 | `merged` | [Enoiko#114](https://github.com/Enoiko/enoiko/pull/114) | fix(ocs): honour expose_system_users in sharee search (#914) |
| [#1022](https://github.com/AtalayaLabs/oxicloud/pull/1022) | — | Pldnwlf | authz | +6284 | `pending` | — | fix: hardening pass (authz, OIDC, WOPI, uploads, parsing) |
| [#1012](https://github.com/AtalayaLabs/oxicloud/pull/1012) | [#918](https://github.com/AtalayaLabs/oxicloud/issues/918) | Pldnwlf | integrity | +106 | `triage` | — | fix(storage): never treat a blob read error as absent (#918) |
| [#989](https://github.com/AtalayaLabs/oxicloud/pull/989) | — | swissiety | integrity | +2931 | `triage` | — | fix(webdav): honour If-Match / If-None-Match on DELETE in the webdav/nextcloud surface |
| [#963](https://github.com/AtalayaLabs/oxicloud/pull/963) | — | colorcube | integrity | +819 | `merged` | [Enoiko#123](https://github.com/Enoiko/enoiko/pull/123) | fix(dav): honor If-Match / If-None-Match preconditions on PUT and DELETE (412) |
| [#940](https://github.com/AtalayaLabs/oxicloud/pull/940) | [#920](https://github.com/AtalayaLabs/oxicloud/issues/920) | wesleyhawes | integrity | +146 | `merged` | [Enoiko#121](https://github.com/Enoiko/enoiko/pull/121) | fix(webdav): enforce If-Match atomically on PUT |
| [#1016](https://github.com/AtalayaLabs/oxicloud/pull/1016) | [#915](https://github.com/AtalayaLabs/oxicloud/issues/915) | edengilbertus | dav | +831 | `merged` | [Enoiko#131](https://github.com/Enoiko/enoiko/pull/131) | fix(webdav): scope locks by drive_id and create empty resource on unmapped LOCK (#915) |
| [#1011](https://github.com/AtalayaLabs/oxicloud/pull/1011) | — | Manoj7ar | dav | +206 | `merged` | [Enoiko#130](https://github.com/Enoiko/enoiko/pull/130) | fix(nextcloud): scope trashbin empty to the session's drive |
| [#987](https://github.com/AtalayaLabs/oxicloud/pull/987) | — | swissiety | dav | +792 | `triage` | — | fix(dav): create MKCALENDAR/MKCOL collections at their Request-URI |
| [#983](https://github.com/AtalayaLabs/oxicloud/pull/983) | — | swissiety | dav | +432 | `triage` | — | fix(webdav): keep delivering early responses to clients still sending the body |
| [#962](https://github.com/AtalayaLabs/oxicloud/pull/962) | — | colorcube | dav | +351 | `merged` | [Enoiko#128](https://github.com/Enoiko/enoiko/pull/128) | feat(dav): serve a content-derived getctag on calendars and address books |
| [#961](https://github.com/AtalayaLabs/oxicloud/pull/961) | — | colorcube | dav | +116 | `merged` | [Enoiko#124](https://github.com/Enoiko/enoiko/pull/124) | fix(caldav): serve calendar-color in the Apple iCal namespace |
| [#960](https://github.com/AtalayaLabs/oxicloud/pull/960) | — | colorcube | dav | +204 | `merged` | [Enoiko#126](https://github.com/Enoiko/enoiko/pull/126) | fix(carddav): serve stored vCard verbatim so client data survives a round-trip |
| [#992](https://github.com/AtalayaLabs/oxicloud/pull/992) | — | mvanhorn | ux | +188 | `triage` | — | fix(frontend): stop GroupVignette showing "0 members" and calling admin-only endpoint for non-admins |
| [#986](https://github.com/AtalayaLabs/oxicloud/pull/986) | — | swissiety | ux | +150 | `triage` | — | ux(auth): prefill login identifier |
| [#985](https://github.com/AtalayaLabs/oxicloud/pull/985) | — | swissiety | ux | +277 | `triage` | — | ux(auth): mail the verification link directly at registration, if verified_email is required |
| [#1017](https://github.com/AtalayaLabs/oxicloud/pull/1017) | [#420](https://github.com/AtalayaLabs/oxicloud/issues/420) | DearMoon50 | other | +25 | `declined` | as a pick — see 6 | nix: read the module secrets when the service starts, not at evaluation |
| [#1014](https://github.com/AtalayaLabs/oxicloud/pull/1014) | [#921](https://github.com/AtalayaLabs/oxicloud/issues/921) | Pldnwlf | other | +102 | `triage` | — | perf(listing): one attached-preview lookup per thumbnail, sort indexes (#921) |
| [#1010](https://github.com/AtalayaLabs/oxicloud/pull/1010) | — | Manoj Kumar | other | — | `merged` | `06f57244` | fix(nextcloud): assemble chunked uploads in numeric chunk order |
| [#1003](https://github.com/AtalayaLabs/oxicloud/pull/1003) | — | Pldnwlf | other | — | `merged` | `300a4353` | fix(docker): healthcheck via 127.0.0.1 |
| [#996](https://github.com/AtalayaLabs/oxicloud/pull/996) | — | vitstradal | other | +20 | `merged` | [Enoiko#122](https://github.com/Enoiko/enoiko/pull/122) | fix(share): an office document on a public link no longer opens the editor |
| [#994](https://github.com/AtalayaLabs/oxicloud/pull/994) | [#970](https://github.com/AtalayaLabs/oxicloud/issues/970) | Pldnwlf | other | +110 | `triage` | — | fix(quota): charge upload delta to the drive owner (#970) |
| [#932](https://github.com/AtalayaLabs/oxicloud/pull/932) | — | Pldnwlf | other | +253 | `triage` | — | fix(i18n): add missing en.json keys and pin code keys against en.json |
| [#926](https://github.com/AtalayaLabs/oxicloud/pull/926) | — | Pldnwlf | other | +248 | `triage` | — | fix(theme-loader): build and load themes on Windows |
| — | duydl | other | — | `merged` | `763431c4` | Pre-provision approved SSO accounts without replacing canonical identity |
| — | duydl | other | — | `merged` | `ca0ac03f` | Document admin-group role mapping on returning SSO sign-in |
| — | duydl | other | — | `merged` | `e863299e` | Synchronize returning OIDC administrator groups |
| [#1004](https://github.com/AtalayaLabs/oxicloud/pull/1004) | [#1001](https://github.com/AtalayaLabs/oxicloud/issues/1001) | Pldnwlf | feature | +718 | `triage` | — | feat(oidc): restrict login to allowed groups, configurable groups claim |
| [#975](https://github.com/AtalayaLabs/oxicloud/pull/975) | — | alan7000 | feature | +2318 | `merged` | [Enoiko#93](https://github.com/Enoiko/enoiko/pull/93) | feat(wopi): support view-only fallback and convert-and-edit workflow via PutRelativeFile |
| [#966](https://github.com/AtalayaLabs/oxicloud/pull/966) | — | alan7000 | feature | +15381 | `merged` | [Enoiko#92](https://github.com/Enoiko/enoiko/pull/92) | feat(files): add move/copy conflict resolution, recursive folder merge, and same-parent duplicate — landed as 5 commits, so the PR is named rather than one of them |
| [#903](https://github.com/AtalayaLabs/oxicloud/pull/903) | [#556](https://github.com/AtalayaLabs/oxicloud/issues/556) | Pldnwlf | feature | +390 | `merged` | `4bf949ac` | feat(config): support Docker-secrets *_FILE env vars — landed via [Enoiko#87](https://github.com/Enoiko/enoiko/pull/87); `docs/config/env.md` documents it |
| [#884](https://github.com/AtalayaLabs/oxicloud/pull/884) | — | wesleyhawes | feature | +477 | `triage` | — | feat(metrics): expose bounded HTTP request latency histograms |
| [#791](https://github.com/AtalayaLabs/oxicloud/pull/791) | — | vitstradal | feature | +14006 | `declined` | as a pick — see 5 | feat: links — shares in the recipient's tree |

The three `—` refs are commits carried over before this ledger existed; their
upstream PR numbers were not recorded at the time and the trailer in each commit
is the authority.

### Reading order

1. **`authz`** — permission holes in code we ship. #948 is eleven lines
   ("enforce read authorization on collaboration awareness"). #939 is
   `reimplemented` and is the worked example of why this column exists: it
   patches `ANONYMOUS_ALLOWLIST`, which scope-gates PR 1 DELETED here in
   favour of `Condition::visitor_allowed()` declared at each route. The patch
   could not apply — but the BUG was ours too, in the replacement: the gate
   resolves an operation by `MatchedPath`, which carries the `.nest(base_path,
   app)` prefix, so under `OXICLOUD_BASE_PATH` every operation looked
   undeclared, compiled to `Policy::default()`'s `MinPrincipal::User`, and
   refused share visitors. Same symptom, different mechanism, our own fix in
   Enoiko/enoiko#116 with the upstream issue (AtalayaLabs/OxiCloud#922) as the
   specification.

   **The TEST was taken, even though the patch was not.** wesleyhawes also
   wrote `tests/api/public_share_base_path.hurl`, which asserts behaviour at
   the wire rather than the mechanism behind it — so it transferred unchanged
   and is committed with them as AUTHOR, in Enoiko/enoiko#116. That split is worth
   repeating on any `reimplemented` row: a patch against code we rewrote is
   unusable, but a test written against the SYMPTOM usually still holds, and it
   is the half that proves our own fix.

   The lesson for the rows below it: a divergence LOUD enough to break the
   cherry-pick is the lucky case. The dangerous one is a patch that applies
   cleanly to code we rewrote.
2. **`integrity`** — #1012 implements VISION.md's "a read failure is never proof
   that data is absent" verbatim; the `If-Match` rows are lost-update defences.
3. **`dav`** — correctness against real clients, which our NextCloud-compat
   claim rests on and for which we have no differential test.
4. **`ux` / `other`** — judge on merit, no urgency.
5. **`feature`** — neither #791 nor #966 is a cherry-pick under any reading.
   #966 was taken anyway, as five commits via Enoiko/enoiko#92, because its conflicts
   were tractable.

   **#791 is `declined` as a pick, and that is not a judgement on the
   feature.** At +14006 across a tree that has moved 210 commits since the
   fork, the conflicts would be resolved by whoever picks it — which means the
   person least able to tell a mechanical conflict from a semantic one, on
   someone else's design. "Shares in the recipient's tree" touches the grant
   model, so a resolution that merely compiles is the bad outcome, not the good
   one.

   The route we want is the author bringing it to Enoiko directly, against our
   current code, where they can make those calls themselves. The row is
   terminal because the pick is; a PR opened here is a new row, not this one
   resumed. Do not reimplement it from the upstream diff as a specification
   without talking to vitstradal first — that spends their design twice and
   credits it once.

6. **`#1017` is `declined` as a pick, and the bug is real.** The NixOS module
   reads four secrets with `builtins.readFile` at EVALUATION, which copies their
   contents into `/nix/store` — world-readable by design, because reproducible
   builds depend on it. The operator's `0600` on the secret file stays intact
   while a copy of its contents sits beside it readable by anyone.

   Declined because the patch fixes four of eleven credentials by adding a
   systemd pre-start that appends them to `.env`, and this server already has
   the mechanism: every credential accepts `<NAME>_FILE` holding a path, read at
   boot. Six more credentials — SMTP password, storage encryption key, S3 access
   and secret keys, Azure account key and SAS token — have no module option at
   all, and there is no `extraConfig` escape hatch, so storage encryption cannot
   be configured through the module in any form.

   Taking the patch would leave those six out and add a second mechanism beside
   the one that should have been used. `docs/plan/config-variables.md` makes
   the form universal, after which the module passes paths and needs no new
   options. Credit for finding it stays with @DearMoon50 — the diagnosis is
   theirs and it is correct.

7. **`#1022` has no issue because it was reported privately**, by mail to
   @EdouardVanbelle under `SECURITY.md`. The `issue` column is `—` for that
   reason rather than because nobody filed one, and the upstream PR body says so
   explicitly. Do not "fix" the dash by inventing a public issue — the absence is
   the correct record of how it arrived.

   It is also by far the largest pick on this table at **+6284/-1583**, against
   `#791`'s +14006 which was declined for size alone. The difference is that this
   one is security work, so size is a review problem rather than a reason to
   decline: it bundles authorization, OIDC and session binding, WOPI quotas,
   NextCloud and DAV upload limits, and parser bounds, each of which would be a
   reviewable change on its own. Whoever reviews it should expect to ask for it
   split, and `AGENTS.md` § "Every regression gets its own coverage" applies per
   fix inside it, not once for the whole.

   Four behaviour changes land with it and belong in release notes, not in a
   reviewer's surprise: devices paired by device code must pair again; accounts
   with an unverified email are no longer auto-linked to SSO; the frontend and
   the OIDC callback must share a host; and every proxy in the chain must appear
   in `OXICLOUD_TRUST_PROXY_CIDR`. It also carries two migrations.

The stale branch `fix/recent-or-favorite-removal-on-grant-loss` carries an
earlier attempt at #937 and is superseded by `fd7dcae0`. Delete it rather than
rebasing it.

## What is deliberately not tracked here

Routine dependency bumps, and anything that only exists upstream because
upstream has features we decline (the NextCloud plugin ecosystem, for
instance). Tracking those would bury the rows that matter.
