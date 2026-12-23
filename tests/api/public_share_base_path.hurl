# A share link must still grant its scoped anonymous session access when the
# whole API is nested beneath OXICLOUD_BASE_PATH.
#
# Scenario by @wesleyhawes, from AtalayaLabs/oxicloud#939, which fixed this
# upstream in `ANONYMOUS_ALLOWLIST`. That table no longer exists here — scope
# gates PR 1 folded it into per-route `Condition::visitor_allowed()` — so the
# PATCH could not be taken, only the test. The bug was ours all the same:
# axum's `MatchedPath` includes `/oxi`, while the policy registry is keyed by
# the prefix-free route template, so every operation resolved as undeclared,
# compiled to `Policy::default()`'s `MinPrincipal::User`, and refused the
# visitor. Fixed here in `f47c6780`; see AtalayaLabs/OxiCloud#922.
#
# This is the ONLY wire coverage of OXICLOUD_BASE_PATH, and it is REST-only.
# DAV takes the other branch of that resolver — `dav_area()` prefix-matches
# `/webdav/`, so a prefixed DAV template fell through to `Op::Rest` — and is
# pinned only as a unit test. Enoiko#115 tracks adding a `PROPFIND` leg and the
# `{base}/` → `{base}` redirect here, to this file, since the server in this
# run is already mounted under the prefix.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

GET {{base_url}}/api/auth/me
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
owner_id: jsonpath "$.full.user.id"

GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
home_id: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "base-path-share-test", "parent_id": "{{home_id}}" }

HTTP 201
[Captures]
shared_folder_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{shared_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
shared_file_id: jsonpath "$.id"

POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "item_id": "{{shared_folder_id}}",
  "item_type": "folder"
}

HTTP 201
[Captures]
share_token: jsonpath "$.token"

# Hurl keeps the login cookies for the whole file. Clear the authenticated
# session before creating the anonymous share session, while preserving the
# separately named oxi_shares cookie that the public link will set.
POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}

HTTP 200

GET {{base_url}}/api/auth/me

HTTP 401

# The response installs the anonymous share cookie. A successful scoped read
# proves the prefixed MatchedPath is normalized before the policy gate resolves
# the operation. THIS is the request that returned 403 before the fix.
GET {{base_url}}/api/s/{{share_token}}

HTTP 200
[Asserts]
cookie "oxi_shares" exists

GET {{base_url}}/api/folders/{{shared_folder_id}}/resources

HTTP 200
[Asserts]
body contains "{{shared_file_id}}"

# Prefix normalization must not WIDEN what a visitor may reach. The strip is
# anchored at a segment boundary precisely so it cannot turn a real operation
# into a wrong key; this is that claim at the wire.
GET {{base_url}}/api/users/{{owner_id}}

HTTP 403
