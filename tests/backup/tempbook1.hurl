# =============================================================
# playbook1 / tempbook1 — the scenario a bundle is taken of
# =============================================================
# Seeds a deliberately *multi-user, multi-permission* instance so that
# restoring its bundle proves more than "the rows came back". Driven entirely
# through the public API — §4 of `docs/plan/backup-and-restore.md` requires the
# seed to use the same surface the validation will, never SQL.
#
# Run:
#   hurl --variables-file tests/api/test.env \
#        --variables-file tests/backup/playbook.vars \
#        --file-root tests --test tests/backup/tempbook1.hurl
#
# ── The constraint that shapes this file ─────────────────────────────────
#
# `validate-tempbook1.hurl` runs as a SEPARATE hurl process, against a
# DIFFERENT server (one pointed at the restored database). Hurl variables do
# not survive between runs, so the validation cannot use any id captured here.
# Everything it asserts must therefore be findable by a key chosen HERE:
# usernames, folder and file names, and file CONTENT. Server-generated handles
# (share tokens, UUIDs) can be created but never used as lookup keys.
#
# ── Why each piece earns its place ───────────────────────────────────────
#
#   * three users with three different rights — a restore that loses
#     `storage.role_grants` still passes every single-user check;
#   * real fixture bytes (images AND documents) — the only assertions a
#     DB-only restore fails are the ones that download content;
#   * the same fixture uploaded twice — dedup, so one blob carries a
#     ref-count of two and a restore must keep both files resolving;
#   * a shared drive with a member — the D-series tables;
#   * a public link — `storage.shares`, reachable without a session.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — First admin. The setup endpoint works once.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/setup
Content-Type: application/json
{
  "username": "{{username}}",
  "email": "{{email}}",
  "password": "{{password}}"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 2 — Admin session.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{username}}",
  "password": "{{password}}"
}

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
# `$.user.full.user.id`, not `$.user.id`: login returns a SelfUserDto, which
# composes over FullUserDto over PublicUserDto with none of the three
# serde-flattened. A `POST /api/admin/users` response IS a FullUserDto, one
# layer shallower — hence `$.user.id` below.
admin_id:    jsonpath "$.user.full.user.id"


# ─────────────────────────────────────────────────────────────
# Step 3 — Three users, three roles in the scenario below.
#
# Credentials come from `playbook.vars`, which the VALIDATION reads too. One
# source of truth on purpose: if the two files each spelled their own password,
# a disagreement would surface as "login failed" against a restore that worked
# perfectly, sending whoever debugs it into the restore path.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "{{pb_bob_username}}",
  "password": "{{pb_bob_password}}",
  "email":    "{{pb_bob_email}}",
  "role":     "user"
}

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "{{pb_alice_username}}",
  "password": "{{pb_alice_password}}",
  "email":    "{{pb_alice_email}}",
  "role":     "user"
}

HTTP 201
[Captures]
alice_id: jsonpath "$.user.id"


# John gets NO grant anywhere. His existence is the control: after a restore
# he must still be refused, because a restore that drops grants would let him
# through and every positive assertion would still pass.
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "{{pb_john_username}}",
  "password": "{{pb_john_password}}",
  "email":    "{{pb_john_email}}",
  "role":     "user"
}

HTTP 201
[Captures]
john_id: jsonpath "$.user.id"


# ─────────────────────────────────────────────────────────────
# Step 4 — A shared drive, owned by the admin.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind":  "shared",
  "name":  "{{pb_drive_name}}",
  "owner": { "type": "user", "id": "{{admin_id}}" }
}

HTTP 201
[Captures]
drive_id: jsonpath "$.id"
# The drive's tree root. A folder is placed in a drive by making it a child of
# this — `CreateFolderDto` has no `drive_id` field, and serde ignores an
# unknown one silently, so passing `drive_id` here put the folder (and every
# upload under it) in the admin's PERSONAL drive while this file claimed
# otherwise. The shared drive's `used_bytes` stayed 0, which is how it showed.
drive_root: jsonpath "$.root_folder_id"


# ─────────────────────────────────────────────────────────────
# Step 5 — A folder in that drive, with content.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "name":      "{{pb_folder_name}}",
  "parent_id": "{{drive_root}}"
}

HTTP 201
[Captures]
folder_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 6 — Real bytes: an image and two documents.
#
# Content is what a restore has to reproduce, so these are fixtures with known
# bytes rather than inline strings — `validate-tempbook1.hurl` downloads each
# and compares. A bundle whose blob copy failed passes every metadata
# assertion and fails exactly here.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/blue-image.png; image/png

HTTP 201
[Captures]
image_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/doc-date.pdf; application/pdf

HTTP 201
[Captures]
pdf_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/doc-date.docx; application/vnd.openxmlformats-officedocument.wordprocessingml.document

HTTP 201
[Captures]
docx_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 7 — The SAME bytes under two different names: the dedup pair.
#
# One blob, ref-count two. A restore must keep BOTH files resolving to it,
# which is the ref-counting invariant AGENTS.md calls load-bearing.
#
# `hello.txt` and `hello-copy.txt` are byte-identical fixtures the repo
# already maintains. The obvious alternative — upload one fixture twice and
# rename the second with a multipart `name:` field — does not work: the
# upload handler ignores that field, so both files keep the same name and
# only the dedup half of the scenario survives.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
hello_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP 201
[Captures]
hello_copy_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 8 — Bob is an EDITOR on the folder.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",   "id": "{{bob_id}}" },
  "resource": { "type": "folder", "id": "{{folder_id}}" },
  "role":     "editor"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "editor"


# ─────────────────────────────────────────────────────────────
# Step 9 — Alice is a VIEWER on the same folder: read-only.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",   "id": "{{alice_id}}" },
  "resource": { "type": "folder", "id": "{{folder_id}}" },
  "role":     "viewer"
}

HTTP 201
[Asserts]
jsonpath "$.grants[0].role" == "viewer"


# ─────────────────────────────────────────────────────────────
# Step 10 — Bob is also a member of the shared DRIVE.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "user",  "id": "{{bob_id}}" },
  "resource": { "type": "drive", "id": "{{drive_id}}" },
  "role":     "editor"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 11 — A public link on the PDF.
#
# Reachable with no session at all, so the validation can exercise it without
# logging in — and `storage.shares` is a table a partial restore can drop
# while everything else looks healthy.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "item_id":   "{{pdf_id}}",
  "item_type": "file"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 12 — A favourite, so a satellite table is in the picture too.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/favorites/file/{{image_id}}
Authorization: Bearer {{admin_token}}

HTTP 201
