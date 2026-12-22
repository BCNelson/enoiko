# Governance

Enoiko exists because a project can be active and still have no answer to
"what happens if the person doing the work stops?" This document is that
answer. It is deliberately short: process nobody reads protects nobody.

Decisions about *what belongs in the product* are governed by
[`VISION.md`](VISION.md). This document covers *who decides, and how*.

## Maintainers

| | role | since |
|---|---|---|
| Edouard Vanbelle ([@EdouardVanbelle](https://github.com/EdouardVanbelle)) | lead maintainer | 2026-12 |

**We are actively seeking two or more co-maintainers.** A single maintainer is
the condition this project was created to fix, and it is not fixed yet. Saying
so here is more useful than implying a structure that does not exist.

Two reasons, and the second is the urgent one:

- **Continuity.** One person stopping should not end the project.
- **Security response.** `SECURITY.md` commits to acknowledging a report
  within five business days. One maintainer cannot honour that through a
  holiday, an illness or a busy fortnight at work — and an unacknowledged
  report is the failure most likely to end in uncoordinated public disclosure,
  which is the outcome the whole policy exists to avoid. A second pair of eyes
  on the advisory queue is not redundancy, it is the promise being keepable.

## What a maintainer is expected to do

Not "write code". Writing code is necessary and it is also the part that
already happens. These are the obligations that are actually scarce:

- **Review other people's work.** This is the job. A maintainer who only
  merges their own branches is a committer, not a maintainer.
- **Answer, or say you cannot.** A contributor can live with "not this month".
  Nobody can work with silence — and silence is what this project was forked
  away from. If you are out for a while, say so in an issue.
- **Do not merge your own non-trivial change unaided.** Get a second pair of
  eyes on anything touching storage, authorization, migrations or the wire
  format. Typos, docs and CI tweaks are fine to self-merge.
- **Say no, with a reason from a document.** Rejecting a well-made pull request
  is the hardest part of the role and the most important. Point at
  [`VISION.md`](VISION.md), `AGENTS.md`, or a specific defect — never at taste.
- **Handle security privately and quickly.** Advisories, not public issues; see
  `SECURITY.md`.
- **Leave the project better documented than you found it.** A decision that
  lives only in your head is a bus-factor problem being recreated.

## Important axes when reviewing

The first four are [`VISION.md`](VISION.md)'s axes, in the form a reviewer
needs them. The next two are how we keep those true over time. The last is
about the people doing the work, and it is here on purpose: a project nobody
enjoys contributing to has no reviewers to apply the rest.

- **Resilience** — Enoiko stores people's data: no change may risk losing or
  corrupting it. **Absolute**, not traded against anything.
- **Security** — never introduce a weakness. Prefer deny-by-default over
  assert-later; AuthZ belongs in the service layer, never a handler.
  **Absolute.**
- **Performance** — measured at 10k users, not on a dev instance. Watch the
  complexity of the hot paths: listing, thumbnails and auth. A per-row query
  there is a real regression even when it looks harmless.
- **Privacy** — end-to-end encryption is the target, so a design that assumes
  the server can always read plaintext is building something we will have to
  undo.
- **Covered by tests** — a *regression* ships with a test that would have
  caught it, in the **same** pull request; a *feature* ships with coverage of
  the behaviour it adds. The strict form, and which layer the test belongs in,
  is in [`AGENTS.md`](AGENTS.md) § "Every regression gets its own coverage".
- **Maintainability** — the code must stay simple and cheap to change. Never
  duplicate logic: extract it before writing the second call site
  ([`AGENTS.md`](AGENTS.md) names the home for each layer).
- **Enjoyment** — take pleasure in working on this. Nobody here is paid to
  contribute, so a review that is slow, curt or dismissive costs more than the
  bug it catches: it costs the next contribution, and then the one after. Say
  what is good before what is wrong, explain the *why* rather than issuing a
  verdict, and leave people glad they sent it. This is not a licence to wave
  things through — the axes above still hold — but a correct review delivered
  badly has only done half its job.

**Where two of the technical axes conflict, resilience and security win, and
the cost is documented.** That sentence is the point of the list — without it a reviewer
weighing "faster but slightly riskier" has nothing to decide with.

## Deciding whether to accept a pull request

In order. The first failing gate is the answer, and the reviewer says which
gate it was.

**1. Does it fit the vision?** Scope, not quality. A beautifully built feature
that makes Enoiko a mass hoster, or that only serves a single owner, is a no.
This is the only gate where "no" is not an insult — it means the work was
aimed elsewhere, so check this *first* and say so *early*, before anyone
reviews a thousand lines.

**2. Is it correct and safe?** Resilience and security are absolute. A change
that can silently lose or alter bytes, that reports success after skipping
work, or that moves an authorization check out of the service layer, is
rejected on those grounds alone — however much it is wanted.

**3. Does it carry the test that would have caught the bug?** A regression fix
ships its pin in the same pull request, at the lowest layer that would have
failed. Not a follow-up. `AGENTS.md` § "Every regression gets its own
coverage" says where each kind of test belongs.

**4. Does it fit the architecture?** Dependencies point inward. No duplicated
logic — if the same behaviour is needed twice, it is extracted before the
second call site. A change fighting the layering usually means the design is
wrong, not the layering.

**5. What does it cost at 10k users?** Nothing O(users) per request. Nothing
that adds a query per row to listing, thumbnails or auth.

**6. Who maintains it in two years?** A feature with one user and one person
who understands it is a liability we accept knowingly or not at all. New
dependencies get the same question — see `AGENTS.md` on heavy npm
dependencies, and on crates whose licence would force a relicense.

**7. How much divergence from upstream does it add, and is that worth it?**
See [`VISION.md`](VISION.md) § "Divergence from OxiCloud". Required divergence
is fine and should be stated. Gratuitous divergence is a permanent tax on
every future cherry-pick.

### Grounds for refusing outright

No amount of rework fixes these, so they are named rather than discovered late:

- a GPL/AGPL dependency, or anything else forcing a relicense
- a hard dependency on a proprietary service or SDK for core behaviour
- a feature gated behind a licence key or an enterprise tier
- silent failure: anything that can skip work and report success
- a user-reported regression fixed without a test

### When a pull request is good but not now

Say that, and say what would change it. "Not until the drive work lands" and
"this needs the scope picker that does not exist yet" are respectful answers.
An unanswered pull request is not.

## How decisions are made

**Lazy consensus.** An approving review and no outstanding objection means it
may merge after a reasonable interval — one working day for small changes,
longer for storage, authorization or wire-format changes. Silence is
agreement.

**Objections must be substantive.** "I would have done it differently" is not
a block. "This loses data", "this weakens a security boundary", "this breaks a
documented contract" is.

**Disagreement escalates to discussion, not to authority.** Where maintainers
cannot agree, the change waits and the argument happens in public on the pull
request. The lead maintainer decides only when a decision cannot wait, and
says explicitly that that is what is happening.

**Some things are settled.** The licence, the scale target, and the absolute
status of resilience and security are not re-litigated per pull request.
Changing one is a governance decision under this document, not a code review.

## Becoming a maintainer

No application form, no quota.

1. **Do the work maintainers do** — review pull requests, triage issues,
   answer questions. Code contributions are necessary but not sufficient.
2. **Nomination** by an existing maintainer, in a public issue.
3. **Lazy consensus** among existing maintainers over seven days.

Sustained, good-faith review over a couple of months is the realistic path. We
would rather have maintainers who disagree with us than maintainers who agree.

## Inactive maintainers

**This is the clause the project exists for, so it is specific.**

A maintainer who does not respond to direct contact for **90 days** moves to
**emeritus**: commit and merge rights are parked, their name moves to the
section below, and the project continues. No fault is implied — people have
jobs, families and illnesses, and a project that cannot survive that is not
maintained, merely lucky.

**Rights are restored on request.** Coming back means asking, not reapplying.

Any maintainer may start this, including against themselves. If *every*
maintainer is inactive, any contributor with a sustained review record may
claim the role by opening an issue that stays open and unanswered for 30 days;
the burden then sits with the absent maintainers to object.

## Security

Reports go through GitHub Security Advisories, never a public issue
(`SECURITY.md`). A security fix may be merged by one maintainer without waiting
for consensus and reviewed afterwards — the asymmetry is deliberate, because a
fix waiting on quorum is a vulnerability waiting on quorum.

**Every maintainer has access to the advisory queue, and that is part of the
role rather than a privilege.** The published commitment is acknowledgement
within five business days; meeting it is a shared obligation, not the lead
maintainer's. In practice:

- **Acknowledge before you triage.** A reporter needs to know a human read it.
  "Received, looking at it this week" costs nothing and prevents the worst
  outcome, which is a reporter concluding nobody is home and going public.
- **If you cannot cover a period, say so** in the maintainers' channel so
  somebody else is watching. This is the one duty where silence has a deadline
  attached.
- **A report that goes unacknowledged past five business days is a governance
  failure**, not bad luck, and should be discussed as one.

Until there is a second maintainer, this promise rests on one person, which is
stated plainly above rather than hidden.

## Relationship to OxiCloud

Enoiko is a fork of [OxiCloud](https://github.com/AtalayaLabs/OxiCloud), which
remains active. We track it, cherry-pick with provenance recorded in each
commit, and offer fixes back where they apply to both. Nothing in this document
is a claim about how OxiCloud should be governed.

## Emeritus maintainers

None yet.

## Changing this document

The same lazy consensus as any other change, with a seven-day window.
