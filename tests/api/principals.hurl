# =============================================================
# Enoiko — GET /api/principals/{id}: who an author id is
# =============================================================
# Author columns (`created_by`, `updated_by`, `content_modified_by`)
# hold principal ids: a user, or a plugin acting under its own
# permissions. The UI resolves every author through this endpoint
# (`resolveUser`, `resolveOwnerName`), so its USER shape is load-
# bearing for every author cell and share chip in the app: it must
# carry `kind: "user"` plus exactly the `GET /api/users/{id}` fields.
#
# Regression it pins: plugin writes recorded NULL authors (the FK
# pointed at auth.users), and switching the resolver to this endpoint
# must not change what a PERSON resolves to.
#
# The plugin branch and the external-caller refusal are pinned in
# `src/application/services/principal_service.rs` (a plugin principal
# cannot be created through the API).
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_id: jsonpath "$.user.full.user.id"


# A user id answers as a user, field for field as /api/users/{id}.
GET {{base_url}}/api/principals/{{admin_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.kind" == "user"
jsonpath "$.id" == "{{admin_id}}"
jsonpath "$.username" == "{{username}}"
jsonpath "$.is_external" == false
jsonpath "$.role" exists


# No such principal: the same 404 as a profile the caller cannot see.
GET {{base_url}}/api/principals/00000000-0000-4000-8000-000000000000
Authorization: Bearer {{admin_token}}

HTTP 404

