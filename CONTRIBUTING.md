# Contributing to Enoiko

Thank you for your interest in contributing to Enoiko! This document provides guidelines and instructions for contributing to the project.

## Code of Conduct

By participating in this project, you agree to maintain a respectful and inclusive environment for everyone. Please be considerate of other contributors and users.

## How to Contribute

There are many ways to contribute to Enoiko:

1. Reporting bugs
2. Suggesting enhancements
3. Writing documentation
4. Improving code
5. Adding translations

### Reporting Bugs

If you find a bug, please create an issue with the following information:

- A clear, descriptive title
- Steps to reproduce the issue
- Expected behavior
- Actual behavior
- Screenshots if applicable
- System information (OS, browser, etc.)

### Suggesting Enhancements

Enhancement suggestions are welcome! Please include:

- A clear and detailed explanation of the feature
- Why this feature would be useful to most Enoiko users
- Possible implementation approaches if you have ideas

### Pull Request Process

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/something-useful`)
3. Make your changes
4. Run the tests and linters to ensure your code meets our quality standards:
   ```bash
   cargo test
   cargo clippy
   cargo fmt --check
   ```
5. Commit your changes with a descriptive message
6. Push to your branch
7. Create a Pull Request to the `main` branch

### Settled questions

These come up often enough to answer once. They are not preferences — changing
any of them is a governance decision under [GOVERNANCE.md](GOVERNANCE.md), not
something a pull request decides.

**The frontend is SvelteKit with Svelte 5 — changing it is possible, but not
as a rewrite.** The objection is not loyalty to Svelte, and it is not
divergence from upstream either (upstream has touched `frontend/src` once since
the fork, so that cost is close to nil here). It is blast radius. A framework
change touches every screen at once, and the regressions it introduces are
exactly the kind nobody notices until a user does — a dialog that no longer
traps focus, a drop target that stops accepting files, a theme that breaks on
one browser.

So a proposal needs three things, and the first is the one usually missing:

1. **the problem.** What does SvelteKit fail to do that the alternative does?
   "I know React better" is a real cost worth discussing, but it is a cost to
   contributors, not a defect in the product.
2. **an incremental path.** Screen by screen, with both frameworks running
   side by side, and a way to stop halfway without leaving the app broken. A
   big-bang branch that rewrites everything cannot be reviewed, cannot be
   bisected when something regresses, and blocks every other frontend change
   until it lands.
3. **the regression net.** `tests/e2e/` is what makes this tractable at all;
   a migration should extend that coverage first, so the suite can tell you
   what the move broke rather than a user telling you weeks later.

Four couplings have to survive the move, and each one fails quietly rather
than loudly:

- **the hash-based CSP.** `svelte.config.js` computes `themeInitHash` from the
  inline `<script id="theme-init">` in the shell and puts it in `script-src`.
  That policy is the fix for the stored-XSS advisory in `SECURITY.md`; a shell
  emitted by another framework must reproduce it, or the mitigation silently
  stops applying and nothing fails.
- **the service worker.** `serviceWorker.register: false` is deliberate — DPoP
  request signing lives in a worker registered by hand. Hand that back to a
  framework's own registration and you get two registrations or none, and the
  symptom is intermittent auth rather than an error.
- **the generated API client.** `src/lib/api/generated/openapi/` is produced by
  `just gen-openapi` from the committed spec. A new framework has to keep
  consuming it, or the spec stops being the contract and starts being
  decoration.
- **the static-bundle contract.** `adapter-static` emits into `../static-dist`,
  which `Cargo.toml` embeds with `rust-embed` behind the `bundled-assets`
  feature. Whatever replaces it must produce an equivalent tree at the same
  path, or the single-binary story breaks.

Meet all of that and it is a conversation. Skip it and the answer is no — not
because the idea is bad, but because the risk is unmeasured.

**Styling is BEM plus CSS custom properties, not Tailwind.** Every colour comes
from a `var(--*)` token — Stylelint enforces this and will fail your build
otherwise. This answers most component-library proposals before they are made:
a *styled* library (shadcn-svelte and friends) brings a second styling system
into a codebase that already has one. A *headless* library — behaviour and
accessibility, no styling opinion — is a reasonable thing to propose, because
it composes with the tokens instead of competing with them.

**`main` is always releasable.** Merge unfinished work behind one of the
`OXICLOUD_ENABLE_*` flags, defaulting to off, rather than holding a branch open
or merging something that cannot ship. This is what lets an urgent fix be
released at any moment without dragging half-built features along with it, and
it is why there are no long-lived release branches: one is cut from a tag if a
shipped version ever needs patching, and deleted afterwards.

**Propose by naming the problem, not the solution.** "We should use X" is hard
to evaluate; "listing a folder of 5,000 files janks because Y, and X fixes it"
is a discussion. For anything structural, open an issue or a note under
`docs/plan/` before writing code — [GOVERNANCE.md](GOVERNANCE.md) asks
reviewers to answer scope *first*, and hearing "this is out of scope" after a
thousand lines is a waste of your evening and ours.

**Prioritisation: votes inform, they do not decide.** A 👍 reaction on an issue
is the vote — `+1` comments are noise and make the thread harder to read. The
ranked list is
[open enhancements by reaction](https://github.com/Enoiko/enoiko/issues?q=is%3Aopen+label%3Aenhancement+sort%3Areactions-%2B1-desc).

Votes decide the ORDER of things that belong, not WHETHER they belong —
[VISION.md](VISION.md) decides that, and
[GOVERNANCE.md](GOVERNANCE.md) asks reviewers to settle scope first. Two
consequences, stated here so they are not a surprise later: a popular request
can still be declined as out of scope, and an unpopular one can still be built
because it serves the ~10k-user target that today's voters do not yet
represent.

**Tests and benchmarks never touch port 5432.** That port is where your own
development Postgres lives (`docker compose up -d postgres`, per the README).
A suite that connects there can drop schemas, wipe tables and leave a fixture
behind in the database you were working in — and the damage is indistinguishable
from a bug in whatever you were debugging.

The test Postgres runs on **5433** — `tests/common/spawn-db.sh` brings it up
from `tests/common/docker-compose.test.yml` as the `postgres-test` service, with
user, password and database all `oxicloud_test`. Every suite that needs a
database already calls that script; use it rather than starting your own, and
the port is right by construction. CI connects on 5432 because its Postgres is
a disposable service container with nothing to lose — locally, 5432 is yours.

A second guard backs the convention up, because a convention alone is not
enough: `TEST_DB_DISCRIMINATOR` requires the connection URL to contain
`oxicloud_test`, and the integration helpers refuse to run against anything
else. If you point a suite at a database called `enoiko_dev`, it stops rather
than doing as it is told. New test fixtures and benchmarks must keep that
property — take the URL from `test_db_url()` instead of building one, and
neither the port nor the guard can be got wrong by accident.

**The working language is English** — issues, pull requests, commit messages
and chat. Several of us share other languages; using one in a thread quietly
excludes everybody else from a decision they cannot read.

### Development Guidelines

Please follow the development guidelines in [AGENTS.md](AGENTS.md), which
include:

- Code style guidelines
- Architecture principles
- Testing requirements — in particular, **a fix ships with the test that would
  have caught the bug, in the same pull request**
- Documentation standards

## Development Environment Setup

Follow the setup instructions in the [README.md](README.md) to set up your development environment.

## Getting Help

If you need help with the contribution process or have questions, feel free to:

- Open an issue with your question
- Reach out to the maintainers

Thank you for contributing to Enoiko!