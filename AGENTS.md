# AGENTS.md

This file provides guidance to coding agents (Claude Code, Codex, Cursor, Aider, …) working with this repository. Claude Code reads it via `@AGENTS.md` in `CLAUDE.md`.

# Purpose — read VISION.md first

**[`VISION.md`](VISION.md) is the source of truth for what Enoiko is, what it
will not become, and the four axes that settle a close call.** Read it before
designing anything — most "should we…" questions are answered by the scale
target rather than by taste, and it is written to be *decidable* rather than
inspiring.

It is not repeated here. A fact in two places drifts, and the copy a reader
finds first is as likely to be the stale one.

[`CONTRIBUTING.md`](CONTRIBUTING.md) § "Settled questions" is the same
discipline aimed at humans: the handful of recurring proposals — framework
swaps, Tailwind, long-lived release branches — answered once, with the reason.
Read it before proposing a structural change, and point a contributor there
rather than re-arguing it in a review.

What is applied most often while writing code, with the full statement in
`VISION.md`:

| axis | status |
|---|---|
| **Resilience** — no data loss, no data corruption, ever | absolute, never traded |
| **Security** — deny-by-default; AuthZ in the service layer | absolute, never traded |
| **Performance** — measured at 10k users, not a dev instance | weighed |
| **Privacy** — E2E is the target, not the server reading plaintext | a direction |

Where two conflict, resilience and security win, and the cost is documented.

**Before proposing a change — yours or anyone's — check it against
[`GOVERNANCE.md`](GOVERNANCE.md) § "Important axes when reviewing."** It is the
same four axes in the form a review needs them, plus three more that apply
directly to an agent's output:

- **covered by tests** — a regression ships with a pin that would have caught
  it, in the SAME change (§ "Every regression gets its own coverage" below says
  which layer);
- **maintainability** — never duplicate logic; extract before the second call
  site (§ "Code duplication" below names the home per layer);
- **enjoyment** — when reviewing someone's work, say what is good before what
  is wrong and explain the *why* rather than issuing a verdict. Contributors
  here are unpaid; a correct review delivered badly has done half its job.

Reviewing a diff against those axes is not the same as reading it. Name the
axis a finding belongs to, and say which you checked and found nothing on —
"no data-loss path, AuthZ in the service layer, tests present" is a review;
"looks good" is not.

# Architecture

This project is split into two parts:
- `/src` — Enoiko Backend server in **Rust**
- `/frontend` — Enoiko Frontend: a **SvelteKit (Svelte 5) + TypeScript** single-page app built with Vite

> Vite builds the SvelteKit app to `static-dist/`, which the Rust web layer
> serves in release. The legacy vanilla-JS `/static` frontend has been removed.

# Backend part

## Backend Build & Dev Commands

```bash
cargo build --features dev --bin enoiko          # Dev build
cargo build --release                              # Optimized release build
cargo run --features dev                           # Run server (port 8086)
cargo test --features dev --lib --bins --tests     # Run all unit tests
cargo test --features dev --lib <test_name>        # Run a single test by name
cargo clippy --all-features --all-targets -- -D warnings  # Lint (zero warnings policy)
cargo fmt --all --check                            # Format check
cargo fmt --all                                    # Auto-format
RUST_LOG=debug cargo run --features dev            # Run with debug logging
just gen-openapi                                   # Regenerate the spec AND the committed TS SDK
```

A `justfile` is available for common tasks (`just --list` to see all). Key recipes: `just check` (fmt + clippy), `just test`, `just gen-openapi`.

**`just gen-openapi`, not `cargo run --bin generate-openapi`.** Two
artefacts are committed and generated from the same source: the spec
(`resources/gen/openapi.json`) and the TypeScript SDK
(`frontend/src/lib/api/generated/openapi/`). The bare cargo command
regenerates only the first, so the SDK is left stale and a reviewer
commits the other half by hand. `just check-openapi-gen` is the gate that
catches it.

**Every JSON payload the API publishes declares its shape.** The SDK is
derived from the spec, so an untyped field there is an untyped field in
every consumer's client. Aim for a `$ref` to a named DTO; `body = Object`
is acceptable when the payload is genuinely ad-hoc JSON; an EMPTY schema
is banned and `generate-openapi` exits non-zero on one. The usual cause
is `serde_json::Value` in a `#[utoipa::path]`, which emits `{}` — use
`Object`, or declare a DTO. Binary and form media types are exempt by
design. Full rule, including why a nullable `$ref` union is allowed but a
direct `$ref` is better: `docs/architecture/api-contract.md`.

**Keep one feature set locally: `--features dev`** (= `plugins` + `dev_tools` +
`test_utils`). Every feature of this package — even an empty marker — is part
of the lib's build fingerprint, so switching feature sets recompiles the whole
~250k-line lib. All `just` recipes and `tests/*/run.sh` debug builds use `dev`.
**Never put `--cfg` or other flags in `RUSTFLAGS`** for a local recipe: RUSTFLAGS
is in every dependency's fingerprint, so changing it rebuilds all ~700 crates.
Use a cargo feature, or `CARGO_BUILD_WARNINGS=deny` in place of `-Dwarnings`.
Skip `examples/` in test runs (`--lib --bins --tests`): a bare `cargo test`
links all ~80 `bench_*` examples without running them.

Requires **Rust 1.97+** (edition 2024) and **PostgreSQL 13+** (with `pg_trgm` and `ltree` extensions).

Database setup: `docker compose up -d postgres` — schema is applied automatically via sqlx migrations on app startup. Migration files live in `migrations/`. For local dev, set `DATABASE_URL` in `.env` (see `example.env`).

## Backend Pre-commit checks

Always run these before committing, in this order:

```bash
cargo fmt --all                                              # Auto-format
cargo clippy --all-features --all-targets -- -D warnings     # Lint (must pass with zero warnings)
```

CI enforces both — commits that fail either check will not merge.

DB integration test modules are gated on the `integration_tests` cargo
feature (`#[cfg(feature = "integration_tests")]`), which `--all-features`
turns on, so the clippy line above compiles and lints them. Do not gate on
a bare `#[cfg(integration_tests)]`: it is no longer set anywhere, the module
would silently drop out of every build, and `unexpected_cfgs` fails clippy
on it for exactly that reason.

Every new `#[cfg(feature = "integration_tests")]` module needs `#[allow(dead_code)]` on
it, and all the existing ones have it: CI's `cargo test --tests` builds the
lib as a plain DEPENDENCY of the `tests/` binaries, where no harness collects
the `#[tokio::test]` functions, so their fixture helpers look unused and
`-Dwarnings` makes that a failed build.

## Backend Pre-push checks

When the change touches server code (anything under `src/`, `migrations/`,
`Cargo.toml`, or `tests/`), run the full suite locally before pushing — CI
is slower and a red CI run after a public push wastes maintainer attention:

```bash
just check               # cargo fmt --check + cargo clippy -D warnings
just test                # cargo test --features dev --lib --bins --tests
just test-integration    # same + --features integration_tests, against PG on 5433
just api-test            # Hurl API + WebDAV scenarios
```

Run them in that order — `just check` is fastest and catches the most
common issues first. Don't push if any step fails; investigate locally.

## Backend Architecture

Hexagonal / Clean Architecture with four layers. Dependencies point inward only.

### Layer structure (`src/`)

- **`domain/`** — Core business entities (`entities/`) and repository trait definitions (`repositories/`). Pure Rust, no framework dependencies. Entity types: `File`, `Folder`, `User`, `Calendar`, `CalendarEvent`, `CalendarTodo`, `Contact`, `Share`, `TrashedItem`, `Session`, `DeviceCode`, `AppPassword`.

- **`application/`** — Use cases and orchestration.
  - `ports/` — Trait definitions (inbound/outbound) for storage, auth, caching, compression, dedup, thumbnails, chunked uploads, CalDAV/CardDAV, etc. This is the hexagonal "ports" layer.
  - `services/` — Use case implementations (`FileManagementService`, `FolderService`, `ShareService`, `TrashService`, `CalendarService`, `ContactService`, `SearchService`, `BatchOperations`, etc.).
  - `adapters/` — CalDAV/CardDAV protocol adapters (iCalendar/vCard parsing).
  - `dtos/` — Data transfer objects for API boundaries.

- **`infrastructure/`** — Concrete implementations of ports.
  - `repositories/pg/` — All PostgreSQL repository implementations (via `sqlx`). Uses `auth` schema for users/sessions, `storage` schema for files/folders/blobs (content-addressable dedup with ltree paths).
  - `services/` — JWT, password hashing (Argon2), OIDC, compression, thumbnails, chunked uploads, WOPI discovery, WebDAV locking, file content caching (moka).
  - `adapters/` — CalDAV/CardDAV storage adapters bridging domain traits to PG.
  - `db.rs` — Dual connection pool setup (user pool + maintenance pool).

- **`interfaces/`** — HTTP layer (Axum).
  - `api/handlers/` — REST API handlers for files, folders, auth, admin, search, shares, WebDAV, CalDAV, CardDAV, WOPI, chunked uploads, batch operations.
  - `api/routes.rs` — Route registration, splits protected vs public routes.
  - `nextcloud/` — NextCloud-compatible API (WebDAV, OCS, login flow v2, trashbin) with Basic Auth middleware.
  - `middleware/` — Auth (JWT validation), CSRF, rate limiting.
  - `web/` — Static file serving.

- **`common/`** — Cross-cutting concerns.
  - `di.rs` — `AppServiceFactory` builds all services and produces `AppState` (the central DI container passed to Axum). This is the composition root.
  - `config.rs` — `AppConfig::from_env()` loads all `OXICLOUD_*` env vars.

### Key patterns

- **DI via `AppState`**: All services are `Arc`-wrapped and assembled in `common/di.rs`. `AppState` is wrapped in `Arc` and passed as Axum state. Many services are `Option<Arc<T>>` because they depend on features being enabled (auth, WOPI, trash, etc.).

- **Content-addressable storage**: Files use BLAKE3 blob dedup. `storage.blobs` stores content (ref-counted, chunked via `storage.chunk_manifests`); `storage.files` references blobs. See `file_blob_write_repository.rs` and `file_blob_read_repository.rs`.

- **ltree paths**: Folder hierarchy uses PostgreSQL `ltree` for efficient subtree queries (recursive copies, moves, searches).

- **Dual DB pools**: `DbPools` in `infrastructure/db.rs` separates user-facing queries from maintenance/background tasks to prevent starvation.

- **Feature flags**: Major features (trash, search, file sharing, WebDAV, CalDAV/CardDAV, NextCloud, photos, music, external mounts, …) are toggled via `OXICLOUD_ENABLE_*` env vars in `FeaturesConfig`.

- **UUID columns**: All ID columns use native PostgreSQL `UUID` type. SQL queries must use `::uuid` casts when passing string parameters to UUID columns.

### Database schemas

- `auth` schema: `users`, `sessions`, `app_passwords`, `device_codes`, `magic_link_tokens`, `admin_settings`, `subject_groups`, `user_favorites`, `user_recent_files`
- `storage` schema: `folders`, `files`, `blobs`, `chunk_manifests`, `drives`, `role_grants`, `shares`, `external_mounts`, `nextcloud_object_ids`, … — trash is an `is_trashed` flag on files/folders, read via the `storage.trash_items` view
- `caldav` schema: `calendars`, `calendar_events` (VEVENT), `calendar_todos` (VTODO — both object kinds share the calendar collection; `ical_data` blob is authoritative, columns are the filter index)
- `carddav` schema: `address_books`, `contacts`, `contact_groups`, `group_memberships`
- also: `audio`, `faces`, `jobs`, `notif`, `collab` schemas

Schema definition: `migrations/` (sqlx migrations, applied on startup)

### Protocol support

The server exposes multiple protocol interfaces simultaneously:
- REST API under `/api/`
- WebDAV at `/webdav/` (RFC 4918)
- CalDAV at `/caldav/`
- CardDAV at `/carddav/`
- NextCloud-compatible API at `/remote.php/`, `/ocs/`, `/status.php`
- WOPI at `/wopi/` (when enabled)
- Well-known discovery at `/.well-known/caldav` and `/.well-known/carddav`

### Test organization

Tests are primarily `#[cfg(test)]` modules within source files (~36 files have inline tests). Dedicated test files exist at `*_test.rs` alongside their source. Port traits get `mockall` mocks via `#[cfg_attr(test, mockall::automock)]` (`mockall` is a dev-dependency, so mocks exist only in test builds). The `test_utils` feature gates the Hurl helper bins used by `just api-test`. `tests/` holds the out-of-process suites (Hurl API, Playwright e2e, CalDAV, nextcloudcmd, WebDAV litmus, load) and shared scripts in `tests/common/`.

### A forged `Host:` poisons hurl's cookie jar

**In a Hurl file, a request carrying a custom `Host:` header makes every cookie
stored BEFORE it stop being sent.** Only that request's own cookie arrives
afterwards. `X-Forwarded-Host` does not do this — the `Host:` header itself is
the trigger.

So a file that spoofs `Host:` must do it AFTER everything that depends on a
cookie set earlier. `tests/oidc/multi_origin.hurl` is the worked case and the
only file in the suite that uses one: the OIDC flow cookie minted by its first
authorize was gone by the code exchange at the end, and the server refused the
code as `browser_mismatch` — a 403 that reads exactly like a browser-binding
defect and is not one. The exchange and logout now run first; the three
forged-Host cases run last, where each asserts only on its own response.

### DB integration tests share one database

`#[cfg(feature = "integration_tests")]` modules all run against the single Postgres on
5433, across several test binaries, concurrently. Three rules follow, and
ignoring them produces failures that look like bugs in the code under test:

- **Never assert on a value derived from the whole database.** A job that
  sweeps every row reports counters for every row, so `failures == 0` or
  `head_reads == 2` is a claim about every other test's fixtures too. Assert
  on your own keys — findings filtered by your content hash, rows filtered by
  your id.
- **Scope history-bearing queries to the run.** `cleanup` removes fixtures,
  not `jobs.run_findings`, and those rows outlive it. Take a cutoff from the
  DB clock (`SELECT now()`, not the app's — see
  `bug_job_run_timestamps_two_clocks`) and filter on it.
- **Seed idempotently, and clear before seeding.** `tests/common/init-test-schema.sh`
  only applies migrations; it never clears data. Cleanup at the end of a test
  does not run when an assertion fails, so a leaked fixture persists — and one
  pointing at a backend object from a dead process's temp dir makes every
  later run fail for an unrelated reason. `spawn-db.sh` does `down -v` first,
  which hides all of this until someone runs a test twice by hand.

### Every regression gets its own coverage

**A regression MUST ship with a test that would have caught it, in the SAME PR as the fix.** No exceptions on the source: it holds for a regression a reviewer flagged, one you hit in your own sandbox, one CI surfaced, and — especially — one a user reported. A user-reported bug is the loudest possible signal that the existing suite missed something; fixing without pinning wastes the signal and the next revert reintroduces it in six months with nobody the wiser. The test is the deliverable, not the diagnosis.

The test goes in the lowest layer that would have failed:

- **Wire shape / status codes / enum tightening** → Hurl under `tests/api/`. Pin the exact field name, status code, error-type key, or enum value a regression would collapse. Examples: `tests/api/dto_shape_regression_guards.hurl` pins three Phase-3 request-side tightenings; `tests/api/app_passwords.hurl` pins eight paths across the three app-password endpoints.
- **FE wrapper behaviour** (fallback branches, cache invariants, interceptor opt-outs) → Vitest alongside the module (`endpoints/*.test.ts`, `utils/*.test.ts`). Pin the branch itself, not just "the function runs". Example: `frontend/src/lib/api/endpoints/profile.test.ts` pins the 409 "already claimed" vs "already taken" i18n split; the pins were added BEFORE the Phase-4 swap that could have collapsed them silently.
- **Rust service / repository invariants** → inline `#[cfg(test)]` module in the same file as the code, or a sibling `*_test.rs`.
- **Full-stack UX regressions** that only surface through a browser → Playwright `tests/e2e/spa/*.spec.ts`. Rarely the right choice — the lower a test lives, the faster it runs and the more precisely it names the invariant.

Comment each regression pin with the one-line story of what it caught. A future reader has to understand why the shape is load-bearing without reading the git log. Mirror the style of the existing pins — one short paragraph above the assertion naming the regression, the branch it would have slipped through, and the layer it belongs to.

Do not defer the pin to a follow-up PR — regardless of where the regression came from. The pin lands on the branch that reproduces the bug, in the same commit as the fix (or an immediately-prior commit so a reviewer can see red-then-green). "I'll add the test later" is how coverage holes outlive the humans who introduced them.

### Code duplication

Never duplicate logic across handlers or services. If the same behaviour is needed in more than one place, extract it into a shared function, method, or service before writing the second callsite. Preferred homes by layer:
- Cross-handler request logic → method on `CoreServices` or `AppState` (`common/di.rs`)
- Reusable infrastructure behaviour → method on the relevant service struct
- Shared port behaviour → default method on the trait

### Authorization (AuthZ)

**AuthZ is enforced exclusively in the application service layer, never in handlers.** All permission checks go through `AuthorizationEngine` (port: `application/ports/authorization_ports.rs`) via service methods named with the `_with_perms` suffix. HTTP handlers (REST, WebDAV, NextCloud, CalDAV, CardDAV) authenticate the caller and pass `caller_id` into the service — they MUST NOT perform their own ownership/permission checks. The authentication middleware extracts the caller; the service decides if the action is allowed.

This rule prevents drift between layers and ensures every code path goes through the same policy. New service methods that touch a user-scoped resource must take `caller_id: Uuid` and call `authz.require(...)` before any read or mutation.

#### Grant vs scope

Two different questions. Only the first is a grant, and the rule above is
about that one alone:

- **Grant** — may this caller act on THIS resource? → service layer,
  `authz.require`, `_with_perms`. Never a handler.
- **Scope** — may this KIND of caller reach this surface at all? → router
  middleware. There is no resource to name, so `authz.require` cannot answer
  it: `require_internal_user_layer`, `require_no_password_change_pending_layer`
  and `require_dpop_layer`, applied to the `/webdav`, `/caldav` and `/carddav`
  nests in `main.rs`. These belong in the router. Don't "fix" them into
  services.

  `anonymous_allowlist_layer` was the fourth and is GONE — scope-gates PR 1
  folded it into `Condition::visitor_allowed()` declared at each route.

**A top-level create has no parent to `authz.require` on**, so it is a scope
question wearing a grant's clothes — and the grant rule alone yields no check
at all. `create_calendar` / `create_address_book` / `create_playlist` each
take a `caller_id`, stamp it as `owner_id` and seed the caller an Owner grant;
handler, service and router each read as though one of the others held the
gate. That is how externals could own playlists and address books over REST
while the CardDAV door to the same service method was gated all along. When
adding one:

- name the principal kinds that may call it, and gate it — in the service when
  it can resolve a user, else per-route in `routes.rs`;
- gate **every** door to that method. REST and DAV share service methods, and
  a gate on one is a hole in the other;
- pin it in `tests/api/external_users.hurl`: the refusal **and** an allowed
  caller succeeding — a gate that refuses everyone passes the refusal pin.

**So: Gate and Scope on the declaration, Grant in the service.** That is the
whole rule, and the door problem is why the declaration is keyed by
OPERATION rather than by route: a router layer can only gate the door it is
attached to, but `Op::Rest` / `Op::Dav` / `Op::Ws` / `Op::CollabFrame` can
name every door of one service method. Declaring each is the remedy —
*not* keeping the gate in the service.

A role check found inside a service is therefore misfiled, not deliberate:
`transfer_ownership`'s `caller.role != UserRole::Owner`
(`auth_application_service.rs`) is a gate in the grant layer. Still count
the doors before moving one — `git grep '<method>(' -- src/ | grep
interfaces/` — but to be sure you DECLARE them all, not to decide where the
check lives. Declaring one and deleting the service check is the
`create_calendar` bug above.

Moving a check also changes its **audit event** — e.g.
`server_owner.transfer_rejected` / `caller_not_owner` becomes an `authz.*`
event. `event` must stay stable (below), so either keep emitting the
original from the new denial path or treat it as a breaking audit change.

**Declare the policy where the route is — a central table is for what has
no route.** Route, layer and policy belong in one place, so a reader of
`routes.rs` sees all three without cross-referencing:

```rust
// per VERB — the default, and the only form that cannot widen
.route("/{id}", get(get_file).policy([Condition::visitor_allowed()]))

// per SUBTREE — one declaration for a whole nested router
router.nest("/admin", admin_router.policy([Condition::role(MinRole::Admin)]))
GatedRouter::new().policy(PUBLIC).route("/locales", get(get_locales))
```

`get`/`post`/… come from `interfaces/api/policy_router.rs`, NOT
`axum::routing` — they are call-compatible, so a file switches by changing
its import. Ours carries the verb, which is what lets `.policy()` declare
for one METHOD; axum's `MethodRouter` has forgotten it. A chained
`get(a).post(b)` has no equivalent — write one `.route()` per verb on the
same path, which axum merges.

**A subtree declaration covers every METHOD on every path beneath it**, so
a write endpoint added later inherits it silently. Use it where that is
true by construction (a router of public GETs); prefer per-verb elsewhere.

**On the SCOPE axis a leaf APPENDS, it cannot change.** A route's
declaration adds to what its prefix declared, so
`GET /api/drives/{id}/members` under a `files` prefix with a `sharing`
route declaration requires BOTH. Three consequences:

- the same area twice tightens the ACCESS by `max`;
- a MIXED subtree must declare per route, never at its prefix — a leaf
  cannot shed what the prefix imposed. `/api/groups` is the worked case:
  declaring `admin` on the nest made the share picker's `/search` require
  admin scope;
- **where you mount a route decides what it requires**, so check the
  prefix's area fits before mounting there. Adding a route under an
  existing prefix inherits silently, which is what stops it being
  `Undefined` — and also how an operation ends up requiring an area it
  has nothing to do with.

Visitors carry exactly `files:ro` (`ScopeSet::ring()`), so a
visitor-admitting operation requiring more is a generation failure. Full
rule: `docs/architecture/authorization-axes.md` § Scope APPENDS.

`policy_declarations.rs` holds only what cannot be written at a route: the
DAV operations (one `any` handler each, so no route per operation) and
per-METHOD gates, since a `MethodRouter` does not expose its methods.
Anything else there is drift — and NEVER a copy of a list that already
exists elsewhere. A duplicated list with a test cross-checking the two
copies defends the duplication instead of removing it; declare from the
original, or move the original here.

Two traps, both of which produced real holes on `feat/scopes`:

- **A path-level declaration covers every METHOD on that path.** Check
  what else the path carries before writing one. `ANONYMOUS_ALLOWLIST` — the
  GET-only table this engine replaced — is where the case came from: a
  path-level `visitor_allowed()` on `/api/files/{id}` silently granted a share
  visitor `DELETE`. The table is gone; the trap is not, because a declaration
  is still written per path unless you write it per verb.
- **A grep for `.layer(` on a `MethodRouter` does not find per-method
  gating.** Two sub-routers achieve it by ROUTING — a router holding only
  the create route, with the layer on it — so the gate is per-method while
  looking per-path.

**Which routers must be gated: the ones in the OpenAPI spec.** Anything
nested INTO the API tree must be a `GatedRouter` — `GatedRouter::nest` and
`.policy()` accept nothing else, so a bare `Router::new()` there does not
compile. Anything mounted BESIDE it on `main.rs`'s plain router need not
be, and should not pretend to:

| plain `Router` is correct | why |
|---|---|
| `/metrics`, the web pages, `magic/v1/*` | not in the spec; no operation to project a policy onto |
| WebDAV, CalDAV, CardDAV, WOPI, `/remote.php/*` | mounted beside `/api`; DAV declares by `(area, access)` in `policy_declarations` instead |
| inner routers merged into an already-gated parent | the parent carries the declaration |
| tests, benches | throwaway routers |

The test is the spec, not the path: if an operation appears in
`resources/gen/openapi.json`, a policy can be projected onto it and
`just gen-openapi` will police it. If it does not, the engine is silent about
it by construction.

**Do not write `security(...)` in `#[utoipa::path]`.** The engine derives
the spec's auth markers from the operation's policy — `x-enoiko-policy`
and the `security` array itself. A hand-written one can only agree or be
wrong, and `just gen-openapi` reports every disagreement.

`x-enoiko-policy` is `Policy` field for field, on EVERY operation, with
explicit nulls:

```json
"x-enoiko-policy": { "role": null, "principal": "user", "scope": null }
```

Keys are the struct's field names deliberately, so the published contract
evolves exactly when the Rust type does — `elevation` is already a
commented field on `Policy` and will appear here when it is uncommented.
Nothing is omitted when it equals the default: a consumer could not tell
"a user session is required" from "no requirement", which is what a
frontend needs in order to decide whether to prompt before issuing a
call.

The engine is in `docs/architecture/authorization-axes.md` (concepts) and
`docs/plan/scope-gates.md` (design and rollout).

### Audit logging for denials and rejections

**Every permission denial or auth rejection MUST emit a structured audit log line before returning the error.** Without one, security-relevant outcomes are invisible to operators and incident response loses its primary signal.

The convention:

```rust
tracing::info!(
    target: "audit",
    event = "<domain>.<outcome>",     // e.g. "authz.denied", "auth.login_rejected",
                                       //      "magic_link.redemption_rejected",
                                       //      "user_profile.rejected"
    reason = "<short_key>",            // stable machine-readable key for filtering
                                       // (e.g. "bad_password", "expired", "no_visibility_path")
    // …structured fields naming the actors / targets…
    caller_id = %caller_id,            // or subject_id, user_id, granted_by, etc.
    target_id = %target_id,            // or resource_id, subject_id, etc.
    "👮🏻‍♂️ human-readable message: …",  // helpful for live tailing, do not parse
);
```

Rules:

- **`target: "audit"`** routes the line to the audit channel (separable from operational `oxicloud::*` debug noise).
- **`event`** uses the dotted form `<domain>.<verb_past_tense>` and stays stable — log aggregators key off it.
- **`reason`** is a machine-readable enum-style key. Don't reword across releases. New denial cause → new `reason` value, never repurpose an existing one.
- **Structured fields** carry every actor/target involved (`caller_id`, `target_id`, `resource_id`, `subject_id`, role, is_external flag, etc.). Request id and client IP come from the request-scope span automatically — don't duplicate them.
- **Anti-enumeration is preserved.** Returning `NotFound` to the caller while logging the real reason internally is the canonical pattern (e.g. `user_profile.rejected` with `reason = "external_caller_no_relationship"` returns 404, never 403). Operators see the truth; the attacker sees the same response shape regardless of whether the user exists.
- **Success paths stay quiet** by default — every authorized request would otherwise flood the log. Use `tracing::debug!` with `target: "oxicloud::authz"` (or similar) when a low-volume granted-trace helps debugging. Reserve `tracing::info!(target: "audit", …)` for outcomes worth surfacing in security reviews.

Canonical examples to mirror: `authz.denied` in `application/ports/authorization_ports.rs::require`, `auth.login_rejected` and `magic_link.redemption_rejected` and `user_profile.rejected` in `application/services/auth_application_service.rs`.

# Frontend part

The frontend is a **SvelteKit** single-page app (Svelte 5 + TypeScript, Vite,
`adapter-static`) under `frontend/`. Vite builds it to `static-dist/`, which the
Rust web layer serves in release (unmatched client routes fall back to the SPA
shell); `PROFILE=dev` serves the unbuilt source.

## Frontend Build & Dev Commands

Run from `frontend/` (or via the `fe-*` justfile recipes from the repo root):

```bash
npm ci                 # install deps                     (just fe-install)
npm run dev            # Vite dev server + HMR             (just fe-dev) — backend must run on :8086
npm run build          # build the SPA → static-dist/      (just fe-build)
npm run check          # svelte-check + ESLint + Stylelint + Prettier (just fe-check)
npm run test:unit      # Vitest                            (just fe-test)
npm run format         # prettier --write .
```

`just dev` runs the backend and the Vite dev server together. CI uses **Node 26**; Node 24+ works locally.

## Frontend Architecture (`frontend/src/`)

- `routes/` — SvelteKit pages (`+page.svelte`, `+layout.svelte`), one folder per route (`files/[...path]`, `photos`, `shared`, `trash`, `admin`, `s/[token]`, …).
- `lib/components/` — reusable Svelte components (`AppShell`, `PhotoLightbox`, `ShareDialog`, `Modal`, …).
- `lib/api/` — HTTP layer: `client.ts` (`apiFetch`/`apiJson`), `csrf.ts` (`getCsrfHeaders`), `types.ts` (API DTO types — map the backend here), and `endpoints/*.ts` (one module per area: files, folders, photos, people, grants, …).
- `lib/stores/` — global reactive state as `*.svelte.ts` rune stores (`session`, `ui`, `theme`, `dialogs`).
- `lib/composables/` — reusable rune logic (`useSelection`, `useOwnerCache`).
- `lib/i18n/` — bespoke reactive i18n; `t(key, [params], fallback)` reads `frontend/static/locales/*.json` (16 locales) with `{{param}}` interpolation and an English fallback.
- `lib/icons/` — `Icon.svelte` + a generated Font Awesome `registry.ts`.
- `lib/utils/`, `lib/vendor/` — shared helpers and minimal typings/loaders for vendored libs.
- `lib/styles/` — global CSS (`app.css`, `base/`, `ported/`).
- `static/` — served at the web root: `locales/`, `vendors/` (maplibre-gl, pmtiles, hash-wasm), `workers/` (deltaWorker), optional `basemaps/`.

## Code conventions

### Svelte / TypeScript

- **Svelte 5 runes** — `$state`, `$derived`, `$props`, `$effect`, `$bindable`. No legacy `export let` for new components.
- **TypeScript everywhere** (`lang="ts"` in components). **No `any`** — `typescript-eslint` recommended is enforced; prefer precise types, `unknown` + narrowing, or a minimal declared interface for an untyped global (see `lib/vendor/maplibre.ts`).
- ES Modules; `camelCase` for variables/functions, `PascalCase` for components/classes; `const`/`let`, never `var`.
- API DTO shapes live in `lib/api/types.ts`; call the backend through `lib/api/endpoints/*` — don't bare-`fetch` `/api` from components.

### Code duplication

Never duplicate logic across modules/components. Extract shared behaviour:
- DOM/UI helpers → `lib/utils/`
- API wrappers → the relevant `lib/api/endpoints/*` module
- Cross-component state/logic → a `lib/stores/*.svelte.ts` store or a `lib/composables/*`
- Shared markup → a component (e.g. `PhotoLightbox` is shared by the photos grid, People and Places)

### CSS

- BEM methodology for class names (`.block__element--modifier`).
- Component styles live in the component's scoped `<style>`; cross-cutting tokens/styles in `lib/styles/`.
- **All colors must use `var(--*)`** — no raw hex, rgb, or named colors (Stylelint enforces `function-disallowed-list`); define tokens in `lib/styles/base/variables.css`.
- Mobile-first: media queries expand, they don't restrict.
- **Reflow on the COMPONENT's width, not the window's** — `@container` with
  `container-type: inline-size`, at one of three widths: `40rem`, `48rem`,
  `64rem` (Tailwind `sm`/`md`/`lg`, two of which this repo already uses
  most). `@media` stays for what genuinely belongs to the device. When
  space runs out: merge facts into one cell, then drop a column by
  priority, then stack into cards — in that order, because each step loses
  more than the last. Full rule, and the debt it does not yet cover:
  `docs/architecture/responsive.md`.
- Dark mode keys off `<html data-color-scheme="dark">`.
- **Product norms live in `docs/architecture/ui-conventions.md`** — where a
  card's action buttons sit, where a dialog's errors are rendered, how a
  cell stacks several facts. Read it before building a surface; add to it
  when two surfaces disagree and you have to pick.
- **A table that lists rows goes through `lib/components/DataTable.svelte`.**
  Never hand-write `<table>` in a page: card mode needs `data-area` and
  `data-label` on every cell, and writing them by hand fails silently. A new
  table is a column list plus one `grid-template-areas` block under
  `.section-table--<variant>`. The exceptions — detail tables inside an
  expanded row, a capability matrix, the log viewer — are named in
  `ui-conventions.md` § Every section table goes through `DataTable`.

## Frontend Pre-commit checks

Always run from `frontend/` before committing:

```bash
npm run check       # svelte-kit sync && svelte-check && eslint . && stylelint "src/**/*.{css,svelte}" && prettier --check .
npm run test:unit   # Vitest
```

CI runs the same `npm run check` (plus Vitest) — commits that fail will not merge.

# Taking a change from upstream OxiCloud

**Check [`docs/plan/upstream-pick-ledger.md`](docs/plan/upstream-pick-ledger.md)
before triaging an upstream PR or issue, and append to it after deciding —
including a decision to DECLINE.** Git provenance records where a commit came
from; it cannot record why we did not take the other one, and that is the
question that otherwise gets re-answered every few weeks by whoever notices the
PR next.

This repo inherited 441 commits of OxiCloud code, so a real bug there is a real
bug here until triage proves otherwise. But 210 commits have landed since the
fork, concentrated in AuthZ — `CallerKind`, the `role_grants` migration, the
scope gates — so a fix that is correct upstream may already be fixed here
differently. Cherry-picking one of those **reverts our own work with an older
patch**, which on a security change is the expensive mistake. Triage asks one
question: is this bug still present in Enoiko's current code?

When picking, run `scripts/upstream_provenance.py --fix`: it normalises the
`cherry picked from commit` trailer and rewrites bare `#123` references to
`AtalayaLabs/oxicloud#123`, which otherwise resolve to the wrong repo's issues.
Keep the upstream contributor as AUTHOR; we are the committer.

# Findings go in the repo

**If a finding is about the project, write it where the project keeps it: a
code comment, an architecture page under `docs/architecture/`, or a plan
under `docs/plan/`.** An agent's own memory or scratch notes are private to
one tool and one session — recording a project fact only there loses it for
every other contributor and every later agent, including a later run of the
same one.

The test is who needs it. "Pending login flows are in process, so
multi-instance needs sticky sessions" is a property of the system: it
belongs in `docs/architecture/auth-state-storage.md`, which is where it now
is. "Ed prefers terse docs" is about working with a person, not about the
system, and does not belong in the repo.

Pick the home by lifespan and audience:

- a constraint a reader of one module must know → **doc comment on that
  module**, as `nextcloud_login_flow_service.rs` does;
- a property spanning several modules → **`docs/architecture/`**, linked
  from `index.md` and cross-referenced from the code that depends on it;
- a decision and its rejected alternatives → **`docs/plan/`**;
- a rule for agents working here → **this file**.

Cross-link rather than duplicate. A fact in two places drifts, and the copy
a reader finds first is as likely to be the stale one.

# Credential fixtures are spelled `test-<what>`

**A password, secret, key or token used in a test is named
`test-password-…`, `test-secret-…`, `test-key-…` or `test-token-…`** —
`test-password-wrong`, `test-secret-oidc-client`. Not `same_password`, not
`s3cret-passphrase`, not `TestPassword1!`.

The reason is tooling, not taste. Most Rust tests here live in inline
`#[cfg(test)]` modules (~36 files), so their fixtures sit in `src/` beside
production code, and **no path-based exclusion can separate them** without
excluding `src/` — the one tree that matters. A recognisable prefix is the only
filter that reaches them, and `.gitleaks.toml` allowlists exactly that shape.

What the prefix does and does not buy, so nobody expects more:

| tool | effect |
|---|---|
| **gitleaks** | allowlisted by regex — the fixture stops being reported anywhere, `src/` included |
| **GitGuardian** | no pattern allowlist exists; `ignored_matches` still needs an entry, but a reviewer can tell on sight that it is a fixture rather than a live credential someone silenced |
| **CodeQL** | **no effect.** `rust/hard-coded-cryptographic-value` is a dataflow query — it flags a literal for the SINK it reaches ("this hard-coded value is used as a password"), whatever its text. Dismiss those as "Used in tests" |

Two limits worth knowing before reaching for it:

- **Format-constrained values cannot carry it.** A hex key, base64, a fixed 32
  bytes — `share_unlock_cookie.rs`'s 62-character hex secret is the worked
  case. Those stay fixtures by context, and the scanners need a per-value entry.
- **A value-shaped allowlist applies repo-wide, `src/` included.** It is safe
  only because `test-…` is not a shape anyone issues a real credential in.
  That safety belongs to the prefix, not to allowlist regexes in general —
  never relax it toward something like `[A-Za-z0-9]{32}`.

# What agents must NOT do
- Edit `Cargo.lock` or `frontend/package-lock.json` by hand
- Introduce a different JS framework (React, Vue, etc.) — the frontend is
  SvelteKit/Svelte 5. The PROJECT is not closed to changing it; an agent is, because
  the constraint is blast radius: a framework change touches every screen at once and
  its regressions surface in a browser, not a test run. It is a human decision needing
  a named problem, an incremental path and extended e2e coverage first —
  `CONTRIBUTING.md` § "Settled questions"
- Add a heavy runtime npm dependency without discussion — prefer vendoring + lazy-loading under `frontend/static/vendors/` (see maplibre-gl / pmtiles)
- Use `any` in TypeScript
- Leave debug `console.log` statements in code
- Use raw color values in CSS — always use CSS custom properties
- Commit without passing all linters (`npm run check` for the frontend; `cargo fmt` + `cargo clippy` for the backend)
- **Commit server (`src/`, `migrations/`) or frontend (`frontend/src/`) changes before the relevant tests have been validated.** The pre-commit hook triggers a build; committing speculatively to "see what happens" forces that build each time and wastes wall-clock minutes per iteration. For a code change touching server logic, run the targeted unit or integration test first (`cargo test <name>`), or hand the Hurl invocation to the maintainer and wait for the result, before `git commit`. Same for frontend: `npm run test:unit` or the relevant Playwright spec first. **Test-doc edits are exempt** — a Hurl file or a `.spec.ts` on its own has no build cost worth deferring.
