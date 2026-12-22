# SCIM 2.0 provisioning — Users, Groups, suspend and deactivate

Status: **design**, not started.

Enoiko has SSO through OIDC ([`docs/config/oidc.md`](../config/oidc.md)).
It creates an account the first time someone signs in
(`OXICLOUD_OIDC_AUTO_PROVISION`), links accounts by verified email, and maps
admin groups at sign-in. It has no SCIM and no SAML. Because accounts are
only created at sign-in, an identity provider (Okta, Entra ID, Authentik,
Keycloak with a plugin) cannot:

- create an account before its first sign-in;
- **suspend or remove someone**, for example when they leave;
- push group membership, which drives sharing through `auth.subject_groups`.

This plan adds a SCIM 2.0 service provider (RFC 7643 / 7644) for `/Users` and
`/Groups`, and two distinct "off" states for an account. Every SCIM write goes
through the same service methods, AuthZ, lifecycle hooks and audit events as
the admin UI.

**What happens to a departed user's data is NOT in this plan.** It is decided
by a plugin, reacting to the lifecycle events this plan emits. See
[plugin actions and permissions](./plugin-actions-and-permissions.md).

## Today's behaviour

- `set_user_active(false)` (`auth_application_service.rs`) sets
  `active = false` and invalidates `user_flags_cache`. That **already cuts
  access at once**: the Bearer, Basic and cookie branches all go through
  `resolve_live_role` (`interfaces/middleware/user.rs`), which refuses
  `!flags.active`. Sessions and app passwords are kept, so reactivating
  brings them all back. That is deliberate, and pinned by
  `tests/api/auth_doors_deactivated_account.hurl`. Nothing records when or
  why the account was disabled.
- `delete_user_admin` runs `DELETE FROM auth.users`, and FK CASCADE destroys
  the personal drive with its folders and files.

## Two off-states

| state | meaning | credentials | data, grants, links | back to active |
|---|---|---|---|---|
| **suspended** | a temporary pause (leave, investigation) | kept, refused per call (today's behaviour) | untouched; the user's public links answer 404 while suspended (paused, not revoked) | everything works exactly as before: sessions, sync clients, links |
| **deactivated** | the person has left | **revoked**: cutoff stamped, sessions revoked, app passwords disabled (`BulkRevokeCause::AccountDeactivated`), pending device codes dropped | untouched by core; plugins react to `user.deactivated` | allowed, but the user signs in again and re-enables or re-pairs clients |

- **Storage:** `auth.users.active` stays the single access gate. It is false
  in both off-states, so every door's existing live check stays correct.
  Add `lifecycle_state TEXT NOT NULL DEFAULT 'active' CHECK (lifecycle_state
  IN ('active','suspended','deactivated'))`, with `CHECK (active =
  (lifecycle_state = 'active'))` so the two cannot disagree. Backfill
  `active = false` → `suspended`, which is what those rows mean today.
  Also add `state_changed_at`, `state_changed_by` and `state_trigger`, so
  there is a record of when, by whom and through which door.
- **Transitions:** active ⇄ suspended; active or suspended → deactivated;
  deactivated → active. Each transition is **one service method that every
  door calls**: `suspend_user_with_perms`, `resume_user_with_perms`,
  `deactivate_user_with_perms`, `reactivate_user_with_perms`.
  `set_user_active` becomes suspend / resume.
- **Deactivation** also demotes Admin → User. **The instance Owner cannot be
  suspended or deactivated through any door**: the response is a 409 that
  tells the admin to transfer ownership first (`transfer_ownership`).
- **Events:** each transition dispatches `user.suspended`, `user.resumed`,
  `user.deactivated` or `user.reactivated` through `UserLifecycleService`,
  with `user.created` on creation. `PluginUserLifecycleHook` forwards them to
  plugins. With no plugin installed, a deactivated user's data is simply
  retained.
- **Admin UI:** separate **Suspend** and **Deactivate** actions, each with a
  confirmation that says what will and will not happen.

## SCIM mapping

- `POST /Users` → `admin_create_user`: an internal user with role `user`,
  default quota, `email_verified_at` set (the IdP vouches for the email) and
  no password. Password login is off for `provisioned_by = 'scim'` unless the
  admin enables it. `dispatch_created` provisions the personal drive through
  the existing hook. If OIDC is off, a magic-link invite can be sent
  (`magic_link_invite_service.rs`).
- `active: false` → **suspend** by default, and `DELETE /Users/{id}` →
  **deactivate**. That matches Entra (disable, then delete after 30 days)
  and Okta (suspend vs. deprovision). An instance setting can map
  `active: false` → deactivate instead. After a DELETE the SCIM resource
  answers 404 (RFC 7644 §3.6). SCIM never hard-deletes an account.
- `PATCH` ops (`add` / `replace` / `remove`) for `active`, `name`, `emails`,
  `members`. Filters: the subset IdPs actually send (`userName eq`,
  `externalId eq`, `displayName eq`). Paging: `startIndex` / `count`.
- Groups → `SubjectGroupService::create` / `rename` / `delete` /
  `add_member` / `remove_member`. Members of groups named in
  `OXICLOUD_OIDC_ADMIN_GROUPS` get Admin, so OIDC and SCIM agree; never
  Owner. Groups with `managed_by = 'scim'` refuse edits from the admin UI, so
  the two sources of truth cannot fight.
- **Linking to OIDC:** a SCIM-created user has no `federation_subject`. Their
  first OIDC sign-in links through the existing email-verified auto-link
  path (`oidc.md` § Auto-linking). SCIM together with OIDC therefore needs
  `AUTO_LINK_EMAIL_MATCH = true`, or a manual link.

## Credential and mounting

- **SCIM bearer token**, a new `CredentialKind::ScimToken`, minted by an
  admin. It is high-entropy and opaque, only its hash is stored, and the
  plaintext is shown once. It is bound to the admin who minted it, so
  `caller_id` is that admin, and its scope ceiling is `Scope::Admin` only.
  It cannot reach files, DAV or anything else. If the minting admin is
  suspended, deactivated or demoted, the token stops working.
- Mounted at `/scim/v2`, **beside `/api`** like DAV, because it has its own
  media type (`application/scim+json`) and error shape. Its gate is declared
  in `policy_declarations.rs` by `(area, access)`, as DAV's is. Behind
  `OXICLOUD_ENABLE_SCIM` (`FeaturesConfig`).
- Token management: `POST / GET / DELETE /api/admin/scim-tokens` under the
  existing `/admin` nest (`MinRole::Admin` + `Scope::Admin`), with typed
  DTOs and `just gen-openapi`, plus an admin page section using `DataTable`.

## Schema (one migration)

- `auth.users`: `lifecycle_state` with its CHECKs, `state_changed_at`,
  `state_changed_by`, `state_trigger`; `scim_external_id TEXT NULL` (unique
  where not null); `provisioned_by TEXT NULL CHECK (provisioned_by IN
  ('scim'))`.
- `auth.subject_groups`: `scim_external_id TEXT NULL` (unique),
  `display_name TEXT NULL`, `managed_by TEXT NULL CHECK (managed_by IN
  ('scim'))`. SCIM `displayName` may contain spaces, while `name` must pass
  the RFC 5321 constraint (`20260612000000_subject_groups.sql`), so `name`
  is a derived slug and the original is kept in `display_name`.
- `auth.scim_tokens`: `id`, `token_hash`, `created_by` → users,
  `created_at`, `last_used_at`, `expires_at`, `revoked_at`.

## Code layout

- `src/application/services/scim_service.rs`: a thin mapping layer with no
  AuthZ of its own. It delegates to the `_with_perms` and admin methods
  above.
- `src/interfaces/scim/`: `mod.rs` (router), `users.rs`, `groups.rs`,
  `discovery.rs` (`/ServiceProviderConfig`, `/ResourceTypes`, `/Schemas`),
  `error.rs` (SCIM error JSON with `scimType`), and an auth middleware that
  accepts only a SCIM bearer token.

## Audit

`scim.user_provisioned`, `scim.group_synced`, `user.suspended`,
`user.resumed`, `user.deactivated`, `user.reactivated`, and the rejections
`scim.auth_rejected` (`token_unknown`, `token_revoked`, `token_expired`,
`minter_not_admin`), `scim.request_rejected` (`unsupported_filter`,
`managed_group_conflict`, …) and `user.state_change_rejected`
(`target_is_owner`, `self_target`, …), following the AGENTS.md convention.

## Tests

- Unit (`scim_service.rs`): PATCH and filter parsing; display-name → slug
  collisions.
- Hurl, state split:
  - `auth_doors_deactivated_account.hurl` is reworked for deactivate: after
    reactivation, the access token, refresh token and app password issued
    before deactivation all stay dead, and a fresh login works.
  - A new `auth_doors_suspended_account.hurl`: after resume, all three work
    again; a public link answers 404 while suspended and 200 after.
  - Suspending or deactivating the Owner is refused, through REST and
    through SCIM.
- Hurl `tests/api/scim.hurl`: discovery; create / get / patch / delete for
  Users and Groups; filter by `userName`; the exact SCIM error shape and
  status codes (409 `uniqueness`, 400 `invalidFilter`). **Refusal pins:** no
  token, a revoked token, a normal JWT, an app password, and a token whose
  minter was demoted are all refused, and an allowed call succeeds.
- `tests/api/external_users.hurl`: an external user cannot mint a SCIM
  token.
- Integration: each transition emits exactly one lifecycle event, and
  `user.deactivated` reaches a subscribed plugin. Assertions are scoped to
  the test's own ids (AGENTS.md § shared DB).
- Manual: point Authentik's or Okta's SCIM test connector at
  `http://localhost:8086/scim/v2` and run a full sync.

## What happens without a plugin

Nothing beyond the state change. A deactivated user's files, shares and links
are **retained** until an admin acts or installs a deprovisioning plugin.
First-party plugins are separate downloads and are not installed by default
([plugin plan](./plugin-actions-and-permissions.md) § First-party plugins),
so "retain" is the out-of-the-box behaviour, and the safe one: nothing is
lost because a plugin was missing.
