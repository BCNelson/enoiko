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
3. When picking, use `scripts/upstream_provenance.py --fix`, which normalises
   the `cherry picked from commit` trailer and rewrites bare `#123` references
   to `AtalayaLabs/oxicloud#123` so they resolve from this repo.
4. Author stays the upstream contributor; we appear as committer only.

## Decisions

| value | meaning |
|---|---|
| `picked` | cherry-picked; the Enoiko commit is recorded |
| `superseded` | the bug is already fixed here, differently — do **not** pick |
| `reimplemented` | the bug is real here but the code diverged; written fresh, upstream PR used as a specification |
| `declined` | deliberately not taken; the reason is the point of the row |
| `pending` | seen, not yet triaged |

A `pending` row is a promise to come back. If it has sat for a release cycle,
it is really a `declined` that nobody wanted to write.

## Picked

Carried over since the fork. All five are credited in the v0.11.0 release
notes; they are upstream work, not Enoiko work.

| upstream | author | enoiko | what |
|---|---|---|---|
| — | duydl | `763431c4` | Pre-provision approved SSO accounts without replacing canonical identity |
| — | duydl | `ca0ac03f` | Document admin-group role mapping on returning SSO sign-in |
| — | duydl | `e863299e` | Synchronize returning OIDC administrator groups |
| AtalayaLabs/oxicloud#1010 | Manoj Kumar | `06f57244` | fix(nextcloud): assemble chunked uploads in numeric chunk order |
| AtalayaLabs/oxicloud#1003 | Pldnwlf | `300a4353` | fix(docker): healthcheck via 127.0.0.1 |

## Pending triage

Pldnwlf's open upstream PRs as of 2026-12-22. They are stuck upstream rather
than rejected: the `Security Audit` check fails on upstream's lockfile (8
advisories its 55-entry `.cargo/audit.toml` does not cover), and merges appear
to proceed newest-first and stop at the first red PR — so #903 has been green,
mergeable and untouched since 8 December.

**These are our bugs too.** This repo inherited 441 commits of that code, so a
real bug there is a real bug here until triage proves otherwise. Triage asks one
question per row: *is this bug still present in Enoiko's current code?*

Ordered by value against risk, not by number.

| upstream | decision | what | note |
|---|---|---|---|
| AtalayaLabs/oxicloud#1012 | `pending` | never treat a blob read error as absent | Implements VISION.md's "a read failure is never proof that data is absent" — the resilience axis, verbatim |
| AtalayaLabs/oxicloud#1002 | `pending` | include Internal group in `caller_group_ids` | AuthZ; check against the `role_grants` migration before picking |
| AtalayaLabs/oxicloud#931 | `pending` | honour `expose_system_users` in sharee search | Information disclosure |
| AtalayaLabs/oxicloud#994 | `pending` | charge upload delta to the drive owner | Touches the envelope quota model, which diverged here |
| AtalayaLabs/oxicloud#1013 | `pending` | refuse cyclic moves, require Delete for cross-drive | AuthZ; read against § Grant vs scope first |
| AtalayaLabs/oxicloud#903 | `pending` | Docker-secrets `*_FILE` env vars | Self-contained; green upstream since 8 December |
| AtalayaLabs/oxicloud#1014 | `pending` | one attached-preview lookup per thumbnail | Needs a measurement, not just a review |
| AtalayaLabs/oxicloud#1004 | `pending` | restrict OIDC login to allowed groups | 718 lines, the largest review |
| AtalayaLabs/oxicloud#926 | `pending` | build and load themes on Windows | Low risk, low urgency |
| AtalayaLabs/oxicloud#932 | `pending` | missing `en.json` keys, pin code keys | Check against our own locale tooling first |

## What is deliberately not tracked here

Routine dependency bumps, and anything that only exists upstream because
upstream has features we decline (the NextCloud plugin ecosystem, for
instance). Tracking those would bury the rows that matter.
