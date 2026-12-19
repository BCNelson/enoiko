# =============================================================
# Sharing a calendar, an address book and a playlist
# =============================================================
# The three resource kinds OUTSIDE the file tree. They are grantable like any
# other resource, but almost nothing exercised them: `grants.hurl` and
# `role_grants.hurl` work on folders and files, and the frontend has no screen
# that shares a calendar, so the wire contract here had no pin at all.
#
# What makes them a distinct case rather than more of the same:
#
#   * they have NO drive and NO ltree cascade. `check_inner` resolves them by a
#     direct `role_grants` lookup instead of going through `drive_of`, and
#     their Owner is an explicitly seeded grant rather than one inherited from
#     a drive. That is a branch of the engine the file-tree tests never enter.
#   * `commenter` and `contributor` are server-side-only — no UI emits them —
#     so they are the two `storage.grant_role` values a refactor can collapse
#     while every screen still looks right and every other test still passes.
#     `Role::expand` is the only place their meaning lives: Commenter is
#     Read+Comment, Contributor is Read+Create.
#   * `ResourceTypeDto` carries all six kinds, but whether the GRANTS endpoints
#     actually serve them is a separate question from whether the enum allows
#     them. This answers it.
#
# Not covered here, deliberately: `GET /api/grants/incoming/resources` filters
# by `ResourceKind`, which is File/Folder/Drive only, so a shared calendar
# cannot appear in the "Shared with me" view that hydrates content. That is a
# known UI gap (grant_handler.rs:975-1025), not a defect in these endpoints.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — Admin, plus a fresh grantee.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "nfr-grantee", "password": "NfrGrantee1!", "email": "nfr-grantee@example.com", "role": "user" }

HTTP 201
[Captures]
grantee_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nfr-grantee", "password": "NfrGrantee1!" }

HTTP 200
[Captures]
grantee_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 2 — One of each kind. All three take only a name.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/calendars
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "nfr-calendar" }

HTTP 201
[Captures]
calendar_id: jsonpath "$.id"


POST {{base_url}}/api/address-books
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "nfr-contacts" }

HTTP 201
[Captures]
book_id: jsonpath "$.id"


POST {{base_url}}/api/playlists
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "nfr-playlist" }

HTTP 201
[Captures]
playlist_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 3 — Share each, with a different role.
#
# `commenter` and `contributor` on purpose: see the header. The response
# echoes the grant, so the role is asserted at the point it is written as
# well as when it is read back — a write that silently downgraded the role
# would otherwise only show up in step 4.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",     "id": "{{grantee_id}}" },
  "resource": { "type": "calendar", "id": "{{calendar_id}}" },
  "role":     "commenter"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "commenter"
jsonpath "$.grants[0].resource.type" == "calendar"
jsonpath "$.grants[0].resource.id" == "{{calendar_id}}"
jsonpath "$.grants[0].subject.type" == "user"
jsonpath "$.grants[0].subject.id" == "{{grantee_id}}"


POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",         "id": "{{grantee_id}}" },
  "resource": { "type": "address_book", "id": "{{book_id}}" },
  "role":     "contributor"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "contributor"
jsonpath "$.grants[0].resource.type" == "address_book"


POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",     "id": "{{grantee_id}}" },
  "resource": { "type": "playlist", "id": "{{playlist_id}}" },
  "role":     "viewer"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "viewer"
jsonpath "$.grants[0].resource.type" == "playlist"


# ─────────────────────────────────────────────────────────────
# Step 4 — List the grants back, per resource.
#
# `GET /api/grants?resource_type=&resource_id=` — the question this file
# exists to answer. `resource_type` is a `ResourceTypeDto`, which carries all
# six kinds; that the HANDLER serves them is what is pinned here.
#
# Two grants per resource: the owner's, seeded when it was created, and the
# one just made. The owner grant is asserted too, because a top-level create
# that stopped seeding it would leave a resource nobody owns.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/grants?resource_type=calendar&resource_id={{calendar_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
# Two grants: the owner's, seeded at create, and the one just made.
#
# Written on the ROOT list and with `$..` recursive descent on purpose. A
# `$[?(...)]` filter that matches exactly ONE row collapses to a bare scalar,
# and `count`/`nth`/`includes` over a scalar errors with "invalid filter input
# type" — so the obvious spelling of each of these assertions fails on
# precisely the data it is meant to check.
jsonpath "$" count == 2
jsonpath "$..role" contains "commenter"
jsonpath "$..role" contains "owner"
jsonpath "$..subject.id" contains "{{grantee_id}}"
jsonpath "$..resource.type" contains "calendar"
jsonpath "$..resource.id" contains "{{calendar_id}}"


GET {{base_url}}/api/grants?resource_type=address_book&resource_id={{book_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$..role" contains "contributor"
jsonpath "$..role" contains "owner"
jsonpath "$..subject.id" contains "{{grantee_id}}"
jsonpath "$..resource.type" contains "address_book"


GET {{base_url}}/api/grants?resource_type=playlist&resource_id={{playlist_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$..role" contains "viewer"
jsonpath "$..role" contains "owner"
jsonpath "$..subject.id" contains "{{grantee_id}}"
jsonpath "$..resource.type" contains "playlist"


# ─────────────────────────────────────────────────────────────
# Step 5 — The grantee's own view: `GET /api/grants/incoming`.
#
# This endpoint takes NO filter and returns every incoming grant whatever its
# resource kind, so all three must appear. Pinned because the obvious
# "optimisation" — restricting it to the kinds the UI can render — would make
# a shared calendar invisible to the person it was shared with, and nothing
# else would notice.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/grants/incoming
Authorization: Bearer {{grantee_token}}

HTTP 200
[Asserts]
# No count here: a fresh user also holds an Owner grant on the personal drive
# provisioned for them, so the total is not a property of this test.
jsonpath "$..resource.type" contains "calendar"
jsonpath "$..resource.type" contains "address_book"
jsonpath "$..resource.type" contains "playlist"
jsonpath "$..resource.id" contains "{{calendar_id}}"
jsonpath "$..resource.id" contains "{{book_id}}"
jsonpath "$..resource.id" contains "{{playlist_id}}"
jsonpath "$..role" contains "commenter"
jsonpath "$..role" contains "contributor"


# ─────────────────────────────────────────────────────────────
# Step 6 — The grant is not decoration: the grantee can now READ.
#
# A listing that reports a grant the engine does not honour is the failure a
# wire-shape pin alone cannot see, so each role is checked against the
# sub-resource it governs. `Commenter` and `Contributor` both include Read.
#
# There is no `GET /api/calendars/{id}`, which is why these read the
# sub-resources rather than the resource itself.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/calendars/{{calendar_id}}/events
Authorization: Bearer {{grantee_token}}

HTTP 200


GET {{base_url}}/api/address-books/{{book_id}}/contacts
Authorization: Bearer {{grantee_token}}

HTTP 200


GET {{base_url}}/api/playlists/{{playlist_id}}
Authorization: Bearer {{grantee_token}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 7 — And is bounded: none of these roles includes Delete.
#
# `Role::expand` grants Delete to Owner alone, so all three refusals are a
# property of the role rather than of the endpoint. The negative half matters
# as much as the positive: a change that widened `commenter` toward Owner
# would satisfy every assertion above.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/calendars/{{calendar_id}}
Authorization: Bearer {{grantee_token}}

HTTP 403


DELETE {{base_url}}/api/address-books/{{book_id}}
Authorization: Bearer {{grantee_token}}

HTTP 403

# The playlist behaves the same way, which the spec denied: it documented
# 204/401/404 with no 403, so this assertion was omitted on the strength of
# the documentation. The upgrade fixture's probes then recorded a plain 403
# for a viewer and 404 for a stranger — the graduated denial, identical to
# the two above. The annotation has been corrected; this is the pin.
DELETE {{base_url}}/api/playlists/{{playlist_id}}
Authorization: Bearer {{grantee_token}}

HTTP 403


# ─────────────────────────────────────────────────────────────
# Step 8 — Revoking removes it from both views.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/grants?resource_type=calendar&resource_id={{calendar_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
# Positional, not filtered: a filter matching one row yields the bare scalar,
# so `nth 0` over it is a filter-type error rather than a capture. The order
# is asserted below so a drift in it fails loudly instead of capturing the
# owner's grant id by accident.
# Index 0 is the GRANTEE and index 1 the owner — the reverse of the obvious
# guess, and established by this assertion failing on the first run rather
# than by reading the query. The discriminator asserts below are the whole
# reason positional capture is safe: if the order ever flips, they name it
# instead of letting the test quietly revoke the owner's grant and then
# "pass" the revocation check.
calendar_grant_id: jsonpath "$[0].id"
[Asserts]
jsonpath "$" count == 2
jsonpath "$[0].subject.id" == "{{grantee_id}}"
jsonpath "$[0].role" == "commenter"
jsonpath "$[1].role" == "owner"


DELETE {{base_url}}/api/grants/{{calendar_grant_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


GET {{base_url}}/api/grants?resource_type=calendar&resource_id={{calendar_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
# `count == 0` on a filter is unusable: a filter matching nothing returns "no
# value", not an empty array, and every predicate over it errors. `$..field`
# yields a flat list that IS empty, so `not contains` evaluates correctly.
jsonpath "$..subject.id" not contains "{{grantee_id}}"
# The owner grant survives a revocation of someone else's.
jsonpath "$" count == 1
jsonpath "$..role" contains "owner"


# ─────────────────────────────────────────────────────────────
# Teardown — this suite shares one database, so nothing outlives the file.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/calendars/{{calendar_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/api/address-books/{{book_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/api/playlists/{{playlist_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# 200, not 204 — user deletion returns a body. Every one of the ~35 sibling
# tests that deletes a user asserts 200, and the spec agrees; this file said
# 204 until the spec was checked against them.
DELETE {{base_url}}/api/admin/users/{{grantee_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
