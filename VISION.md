# Vision

What Enoiko is for, what it will not become, and how to tell the difference.
This is the document a maintainer reaches for when deciding whether a change
belongs — so it is written to be *decidable*, not inspiring.

This is the source of truth. `AGENTS.md` points here rather than restating it,
and [`GOVERNANCE.md`](GOVERNANCE.md) § "Deciding whether to accept a pull
request" uses it as gate 1 — so a change to this document changes what gets
merged.

## The one-line version

**A self-hosted workspace — files, calendar, contacts, collaboration, mail —
that an individual or a company can run themselves, at a scale up to roughly ten
thousand users, without an SRE team and without trusting anyone else's cloud.**

## What that commits us to

**Open source, permanently.** MIT, and that is a constraint on what may be
added rather than a footnote. A GPL or AGPL dependency would force the whole
project to relicense, so it cannot be merged. No feature may sit behind a
licence key or an "enterprise edition", and nothing core may hard-depend on a
proprietary service or SDK.

**The operator is not an SRE team.** Defaults must be safe, failures must be
loud, and nothing may silently depend on a cloud service. A feature that works
only when someone is watching the logs is not finished.

**~10k users per deployment, designed against in both directions.** Do not
build million-user machinery — sharding, eventual consistency, service
decomposition — for load that will never arrive. Equally, never ship anything
O(users) per request, or a table scan that is fine at fifty users and fatal at
ten thousand.

**Collaboration is the main axis, not a feature.** Enoiko is not a personal
backup drive with sharing bolted on. Sharing, shared drives, grants,
co-editing and live updates are the product. The multi-user case is the
primary one — **a feature that works only for a single owner is unfinished**,
and that is a merge criterion, not an aspiration.

**Breadth is a goal.** The feature ambition is Google Workspace or Office 365.
Scope creep is adding things that do not serve the workspace; building out the
workspace is the plan.

**NextCloud compatibility is a feature.** `/remote.php`, `/ocs`, `/status.php`
exist so people can migrate without changing clients. Breaking that surface
costs adopters, so it is not broken casually.

**Decentralised by intent.** Many instances federating beats one large
instance (Open Cloud Mesh). Prefer designs that survive "this is one of many"
over ones assuming a single authoritative deployment.

## What decides a close call

Four axes. **Resilience and security are absolute** — they are not traded
against anything. Performance is measured against the 10k target. Privacy is a
direction with a stated endpoint.

**Resilience.** This is a storage product: **no data loss, no data corruption,
ever.** That is two obligations, not one.

*Internally*, anything that can silently drop or alter bytes is a top-severity
defect rather than a trade-off. In practice: a job that skips work must never
report success (pause at a cursor instead —
`docs/plan/jobs-handling-recoverable-error.md`); a read failure is never proof
that data is absent; content-addressing and ref-counting are load-bearing, not
decoration; and consistency checks are discovery-only unless repair is
explicitly requested.

*Externally*, **the operator must be able to get their data back** from events
we do not control — a dead disk, a ransomware encryption, a deleted volume, a
mistaken `DROP`. Correct code does not help against any of those, so
**backup, restore and a documented disaster-recovery path are product
capabilities**, not operational advice we leave to the reader. An operator who
self-hosts to own their data has not been given much if they cannot also
recover it.

Two consequences follow, and they are merge criteria rather than aspirations:

- **A backup is not proven until it restores.** A dump that exits zero is not
  a backup; a restored instance that passes its consistency checks is. The
  database and the blob store must come back as a coherent *pair* — either
  alone is worthless, since the database referencing a blob the backend does
  not have is exactly the failure that matters.
- **Restoring an older backup into a newer binary is a supported direction**,
  not a degraded one. It is how an operator recovers after an upgrade, and how
  we prove a migration did not quietly destroy old data.

Design captured in [`docs/plan/backup-and-restore.md`](docs/plan/backup-and-restore.md)
— one bundle format with a disaster-recovery profile and a CI-fixture profile,
the second existing precisely to keep the first honest.

**Security.** Prefer deny-by-default over assert-later; a guarantee enforced by
the type system or the router beats one a reviewer must remember. AuthZ lives
in the service layer, never in handlers. See `src/AGENTS.md` § AuthZ
enforcement points.

**Performance.** Measure against 10k users, not a dev instance. The hot paths
are listing, thumbnails and auth — a per-row query or an extra round trip there
is a real regression even when it looks harmless.

**Privacy.** When the backend belongs to a third party (S3, Azure), encryption
at rest is a *should-have*; **end-to-end encryption is the target.** Designs
that assume the server can always read plaintext will have to be undone — the
`Vault` drive kind is reserved for the E2E case, and
[`docs/architecture/cryptographic-posture.md`](docs/architecture/cryptographic-posture.md)
records why that is also where post-quantum key exchange belongs.

Where two conflict, resilience and security win, and the cost is documented.

## What Enoiko is not

- **Not a mass hoster.** We do not claim millions of users on one deployment,
  and trade-offs should not pretend otherwise.
- **Not a personal backup tool.** Backup matters, but single-user is not the
  design centre.
- **Not a platform for closed add-ons.** Plugins are welcome; a plugin API
  whose purpose is to enable proprietary paid extensions is not.
- **Not a product with a paid tier.** There is no feature we are holding back.

## Divergence from OxiCloud

Enoiko is a fork of [OxiCloud](https://github.com/AtalayaLabs/OxiCloud), which
remains active. We track it and cherry-pick from it, recording provenance in
every commit.

**Divergence is expected, and it is a cost.** Every change that differs
gratuitously from upstream raises the price of each future cherry-pick — and
those cherry-picks are how security fixes and features reach us for free. So:

- **Diverge where the vision requires it.** Governance, continuity and the
  commitments above are the reason this fork exists; they are not negotiable
  for the sake of easier merges.
- **Do not diverge for taste.** A rename, a reformat, a restructuring that
  serves no stated goal is a permanent tax on every sync. "I would have done
  it differently" is not a reason to do it differently here.
- **Say which it is.** A pull request that increases divergence should say so
  and say why. A reviewer cannot weigh a cost nobody named.

If upstream adopts what we needed and divergence stops being worth its price,
converging back is a legitimate outcome rather than a defeat.

## Changing this document

A vision that cannot change is a liability, and one that changes per pull
request is not a vision. Changes go through the governance process in
`GOVERNANCE.md` with a seven-day window, and the pull request has to say what
the change makes possible that was impossible before.
