# =============================================================
# fixture1-plain — the instance an upgrade is tested against
# =============================================================
# Seeds a deliberately multi-user, multi-drive instance, entirely through the
# public API. `capture.sh` then records what the API says about it and copies
# BOTH halves — the database and the storage tree — into
# `tests/upgrade/fixture1-plain/`.
#
# Run (normally via `tests/upgrade/capture.sh fixture1-plain`):
#   hurl --variables-file tests/api/test.env \
#        --variables-file tests/upgrade/fixture1-plain/fixture.vars \
#        --file-root tests --test tests/upgrade/seed.hurl
#
# ── Why this is NOT tests/backup/tempbook1.hurl ──────────────────────────
#
# That scenario is pinned to what the backup chain validates, and `playbook1`
# is a committed bundle recorded from it. Growing it to cover upgrade cases
# would force a re-record of that bundle every time this suite gained a case.
# Two seeds that overlap a little is the cheaper trade than coupling two
# fixtures that answer different questions.
#
# ── What shapes this file ────────────────────────────────────────────────
#
# The checker runs as a SEPARATE process against a DIFFERENT server — one
# booted from the committed fixture by a newer binary. So nothing captured
# here is available later: everything must be findable by a key chosen here,
# and `fixture.vars` holds those keys.
#
# Each piece earns its place:
#
#   * files in the ADMIN'S PERSONAL DRIVE — the only ones addressable at
#     `/webdav/<path>`, so the only ones that can prove REST, WebDAV and
#     NextCloud still serve the same ETag;
#   * a file in a SHARED drive — REST-only, so the absent-surface case is
#     recorded as absent rather than read as a broken surface;
#   * the byte-identical pair — one blob, ref-count two;
#   * an image — derived artifacts (thumbnails) are part of what an upgrade
#     must not break;
#   * two extra users — phase 2's authz matrix needs subjects that already
#     exist, since adding one later would mean re-recording the fixture.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — First admin. The setup endpoint works once.
#
# This fixture's OWN admin, not `test.env`'s: a committed capture must not be
# invalidated by a change to the shared test admin.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/setup
Content-Type: application/json
{
  "username": "{{up_admin_user}}",
  "email": "{{up_admin_email}}",
  "password": "{{up_admin_pass}}"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 2 — Admin session.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{up_admin_user}}",
  "password": "{{up_admin_pass}}"
}

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
# `$.user.full.user.id`, not `$.user.id`: login returns a SelfUserDto, which
# composes over FullUserDto over PublicUserDto with none of the three
# serde-flattened. A `POST /api/admin/users` response IS a FullUserDto, one
# layer shallower — hence `$.user.id` below.
admin_id: jsonpath "$.user.full.user.id"


# ─────────────────────────────────────────────────────────────
# Step 3 — Two more users, for phase 2's authz matrix.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "{{up_bob_user}}",
  "email": "{{up_bob_email}}",
  "password": "{{up_bob_pass}}",
  "role": "user"
}

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "{{up_carol_user}}",
  "email": "{{up_carol_email}}",
  "password": "{{up_carol_pass}}",
  "role": "user"
}

HTTP 201
[Captures]
carol_id: jsonpath "$.user.id"


# ─────────────────────────────────────────────────────────────
# Step 4 — The admin's personal drive root.
#
# `GET /api/folders` returns the caller's home, which IS the personal drive's
# root: there is no wrapper folder, the drive root is the tree root.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
home_folder_id: jsonpath "$[0].id"


# ─────────────────────────────────────────────────────────────
# Step 5 — A folder in the personal drive, and the files that live in it.
#
# These are the DAV-addressable ones. Everything the cross-surface ETag check
# asserts has to be here.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name":      "{{up_home_folder_name}}",
  "parent_id": "{{home_folder_id}}"
}

HTTP 201
[Captures]
home_docs_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{home_docs_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201


# The SAME bytes under a different name: one blob, ref-count two. Uploading
# one fixture twice would not work — the handler ignores a multipart `name:`
# field, so both copies would keep one name and only half the scenario would
# exist. The repo maintains a genuinely byte-identical pair for this.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{home_docs_id}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP 201


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{home_docs_id}}
file: file,fixtures/doc-date.pdf; application/pdf

HTTP 201


# A MULTI-CHUNK file. FastCDC splits at 64 KB–1 MB (avg 256 KB), so this 2.6 MB
# video spans at least three chunks and a `storage.chunk_manifests` row with an
# ordered list — the only file here that exercises reassembly.
#
# This is the path where every byte can be present and the file still wrong: a
# manifest whose order a migration disturbs yields a download with a 200, the
# right length, and content that is garbage. A single-chunk file cannot show
# that, because for it the manifest is a list of one.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{home_docs_id}}
file: file,fixtures/free_video_over_1MB.mp4; video/mp4

HTTP 201
[Captures]
video_id: jsonpath "$.id"


# An image, because derived artifacts are part of what an upgrade must not
# break. It also makes the instance briefly NON-quiescent while the thumbnail
# is produced, which is why `capture.sh` waits for the jobs to settle and
# refuses to record a fixture whose consistency sweep reports anything — a
# fixture born with findings is not a baseline.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{home_docs_id}}
file: file,fixtures/blue-image.png; image/png

HTTP 201
[Captures]
image_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 6 — A shared drive, so the fixture has more than one.
# ─────────────────────────────────────────────────────────────
# `owner` is required and is an object, not an id — leaving it out is a 422.
# Worth knowing while writing this: `POST /api/drives` is absent from
# `resources/gen/openapi.json`, which lists only `get` for this path, so the
# request shape cannot be read off the spec.
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind":  "shared",
  "name":  "{{up_drive_name}}",
  "owner": { "type": "user", "id": "{{admin_id}}" }
}

HTTP 201
[Captures]
drive_id:   jsonpath "$.id"
drive_root: jsonpath "$.root_folder_id"


POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name":      "{{up_folder_name}}",
  "parent_id": "{{drive_root}}"
}

HTTP 201
[Captures]
shared_folder_id: jsonpath "$.id"


# REST-only by construction: `/webdav/<path>` is rooted at the caller's
# personal drive, so this file has no DAV path. Its recorded `etags` map will
# carry `rest` alone, and a later surface APPEARING there would be as much of
# a change as one vanishing.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{shared_folder_id}}
file: file,fixtures/content-canary.txt; text/plain

HTTP 201
[Captures]
shared_file_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 7 — Grants, for phase 2's matrix.
#
# Permanent, with no `expires_at`: a dated grant in a committed fixture flips
# `allow` to `deny` as the fixture ages, failing for a reason that is not a
# regression. Expiry stays the API suite's job.
# ─────────────────────────────────────────────────────────────
# `subject` is a nested object, not a flat `subject_type`/`subject_id` pair.
# Serde would accept neither spelling silently — this is a 422 — but the flat
# shape is the intuitive wrong guess, so it is worth the line.
POST {{base_url}}/api/drives/{{drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{bob_id}}" },
  "role":    "editor"
}

HTTP 201


# A per-resource grant on the shared folder, so the fixture exercises the
# ltree cascade as well as the drive floor.
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",   "id": "{{carol_id}}" },
  "resource": { "type": "folder", "id": "{{shared_folder_id}}" },
  "role":     "viewer"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "viewer"


# ─────────────────────────────────────────────────────────────
# Step 8 — A public link, so `storage.shares` is populated.
#
# No expiry, for the reason above.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "item_id":   "{{image_id}}",
  "item_type": "file"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 8b — A PASSWORD-PROTECTED link, on a different file so both kinds
# exist side by side.
#
# The open link above proves a token still resolves. This one proves the
# password still VERIFIES, which is a different mechanism and the one that
# fails open: the share row can survive a migration intact while the stored
# verifier no longer agrees with it, and the failure mode is a protected link
# answering 200 to anyone.
#
# On `video_id` rather than the image so the two links cover different files —
# keyed by `(item_type, item_id, has_password)`, two links on ONE file would
# still be distinguishable, but a diff naming two different files reads
# faster.
#
# The password is in `fixture.vars`, which documents why these credentials are
# published on purpose. Nothing here carries an expiry, for the reason that
# file gives: a dated row in a committed fixture becomes a failure that is not
# a regression.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "item_id":   "{{video_id}}",
  "item_type": "file",
  "password":  "{{up_share_password}}"
}

HTTP 201
[Asserts]
# The one assertion worth making at seed time: a password that did not take
# would otherwise be discovered much later, as a probe recording "no password
# required" against a share the fixture believes is protected.
jsonpath "$.has_password" == true


# ─────────────────────────────────────────────────────────────
# Step 9 — A favourite, which is per-user state a migration can drop.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/favorites/file/{{image_id}}
Authorization: Bearer {{admin_token}}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 10 — The three resource kinds outside the file tree.
#
# A calendar, an address book and a playlist have NO drive and NO ltree
# cascade: `check_inner` resolves them by a direct `role_grants` lookup instead
# of going through `drive_of`, and their Owner is an explicitly seeded grant
# rather than one inherited from a drive. Nothing else in this fixture reaches
# that branch of the engine.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/calendars
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name": "{{up_calendar_name}}"
}

HTTP 201
[Captures]
calendar_id: jsonpath "$.id"


POST {{base_url}}/api/address-books
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name": "{{up_address_book_name}}"
}

HTTP 201
[Captures]
address_book_id: jsonpath "$.id"


POST {{base_url}}/api/playlists
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name": "{{up_playlist_name}}"
}

HTTP 201
[Captures]
playlist_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 11 — `commenter` and `contributor`, the roles nothing else uses.
#
# Both are server-side-only: no UI emits them, so a refactor that dropped or
# collapsed them would leave every screen looking correct and every other test
# passing. `Role::expand` is the only place their meaning lives —
# Commenter is Read+Comment, Contributor is Read+Create — and these two grants
# are the fixture's only record that the distinction exists.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",     "id": "{{carol_id}}" },
  "resource": { "type": "calendar", "id": "{{calendar_id}}" },
  "role":     "commenter"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "commenter"


POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",         "id": "{{bob_id}}" },
  "resource": { "type": "address_book", "id": "{{address_book_id}}" },
  "role":     "contributor"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "contributor"


POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",     "id": "{{carol_id}}" },
  "resource": { "type": "playlist", "id": "{{playlist_id}}" },
  "role":     "viewer"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 12 — Nested groups, and a folder that isolates them.
#
# `up-group-folder` goes in the ADMIN's personal drive, where bob has no
# access of any kind. That isolation is what gives the probe meaning: his only
# route to it is group → group → grant, so finding him able to read it proves
# the expansion ran, and finding him denied proves it stopped. Granting a group
# on the shared drive would prove nothing — his drive editor role already
# covers everything there.
#
# Two hops, not one: a single-level group would pass even if transitive
# membership were dropped entirely.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name":      "{{up_group_folder_name}}",
  "parent_id": "{{home_folder_id}}"
}

HTTP 201
[Captures]
group_folder_id: jsonpath "$.id"


POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "{{up_group_inner_name}}" }

HTTP 201
[Captures]
group_inner_id: jsonpath "$.id"


POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "{{up_group_outer_name}}" }

HTTP 201
[Captures]
group_outer_id: jsonpath "$.id"


# Bob joins the inner group...
POST {{base_url}}/api/groups/{{group_inner_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "user_id": "{{bob_id}}" }

HTTP 201


# ...and the inner group joins the outer one. `group_id` and `user_id` are a
# tagged union — exactly one per request.
POST {{base_url}}/api/groups/{{group_outer_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "group_id": "{{group_inner_id}}" }

HTTP 201


# The grant goes to the OUTER group, so reaching bob requires both hops.
# `subject.type: group` is also the fixture's third subject type, alongside
# `user` and the share link's `token`.
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "group",  "id": "{{group_outer_id}}" },
  "resource": { "type": "folder", "id": "{{group_folder_id}}" },
  "role":     "viewer"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "viewer"
jsonpath "$.grants[0].subject.type" == "group"


# The expansion, asserted at seed time as well as recorded. If
# `effective-members` does not contain bob here, the fixture would be built on
# a membership that never resolved, and every later probe would be testing the
# wrong thing.
GET {{base_url}}/api/groups/{{group_outer_id}}/effective-members
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$" contains "{{bob_id}}"
jsonpath "$" not contains "{{carol_id}}"
