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

**The frontend is SvelteKit with Svelte 5.** Proposals to move to React, Vue,
Solid or anything else are declined. Not because the alternatives are bad, but
because [VISION.md](VISION.md) treats divergence from upstream OxiCloud as a
cost paid on every future cherry-pick, and a framework swap is the largest
version of that cost for no stated gain.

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