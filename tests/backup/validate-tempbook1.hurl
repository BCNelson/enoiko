# =============================================================
# playbook1 / tempbook1 — is the RESTORE clean?
# =============================================================
# Runs against a server pointed at the RESTORED database, after
# `tests/backup/restore.sh` has rebuilt it from a bundle. Every assertion here
# is a claim about what survived the round trip.
#
# Run (the chain does this for you):
#   hurl --variables-file tests/api/test.env \
#        --variables-file tests/backup/playbook.vars \
#        --variable base_url=http://localhost:8089 \
#        --file-root tests --test tests/backup/validate-tempbook1.hurl
#
# ── Nothing from the seed is available here ──────────────────────────────
#
# A separate hurl process against a different server: no captured id, token or
# share token survives. Everything is therefore looked up by a key chosen in
# `playbook.vars` — a username, a drive or folder or file NAME — and content is
# pinned by the fixtures' real SHA-256.
#
# Those hashes are written out as LITERALS below rather than kept in
# `playbook.vars` with everything else: hurl parses a `hex,…` literal at
# compile time and will not accept a template inside one. Recompute with
#
#   shasum -a 256 tests/fixtures/{blue-image.png,doc-date.pdf,doc-date.docx}
#
#   shasum -a 256 tests/fixtures/hello.txt
#
# if a fixture is ever re-recorded.
#
# ── What each group would catch ──────────────────────────────────────────
#
#   1-4   logins     — `auth.users`, password hashes, `system_initialized`
#   5-7   structure  — drives, the ltree tree, the file rows
#   8-10  CONTENT    — the blobs. The only assertions a DB-only restore fails.
#   11    dedup      — one blob, two files, both still resolving
#   12-15 rights     — `role_grants`: editor, read-only, and a denied control
#   16-17 satellites — favourites and a public link
#   18-19 the product verifying ITSELF — every consistency detector
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — The admin can still log in.
#
# A restored instance has to be ENTERABLE. This also proves
# `auth.admin_settings.system_initialized` came back: had it not, the instance
# would be offering first-admin setup and this login would fail against an
# empty user table.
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


# ─────────────────────────────────────────────────────────────
# Steps 2-4 — So can all three seeded users, with the passwords
# `playbook.vars` documents. Verification reads the Argon2 parameters out of
# the stored hash string, so this holds even if the restoring server is
# configured with different cost parameters.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{pb_bob_username}}",
  "password": "{{pb_bob_password}}"
}

HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{pb_alice_username}}",
  "password": "{{pb_alice_password}}"
}

HTTP 200
[Captures]
alice_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{pb_john_username}}",
  "password": "{{pb_john_password}}"
}

HTTP 200
[Captures]
john_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 5 — The shared drive is back, found BY NAME.
#
# No `nth 0` after the filter: hurl returns the matched element itself when a
# `$[?(…)]` filter selects exactly one, and `nth` then fails with "invalid
# filter input type: actual string, expected list".
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
drive_id:  jsonpath "$[?(@.name=='{{pb_drive_name}}')].id"
# The drive carries its tree root: there is no wrapper folder, the drive root
# IS the tree root, so `pb-shared-folder` is a child of this id.
drive_root: jsonpath "$[?(@.name=='{{pb_drive_name}}')].root_folder_id"
[Asserts]
jsonpath "$[?(@.name=='{{pb_drive_name}}')].kind" == "shared"


# ─────────────────────────────────────────────────────────────
# Step 6 — The folder is back, inside that drive.
#
# Children come from `/{id}/resources`. `GET /api/folders` takes NO parameter
# — it is wired to `list_root_folders`, which calls the service with `None`
# unconditionally, so a `?parent_id=` there is accepted and ignored, and the
# reply is the list of drive roots.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders/{{drive_root}}/resources
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
# An item WRAPS its entity: `{resource_type, resource:{…}}`, so the name and
# the id are both one level down.
folder_id: jsonpath "$.items[?(@.resource.name=='{{pb_folder_name}}')].resource.id"


# ─────────────────────────────────────────────────────────────
# Step 7 — All four files are in it.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files?folder_id={{folder_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
image_id: jsonpath "$[?(@.name=='{{pb_image_name}}')].id"
pdf_id:   jsonpath "$[?(@.name=='{{pb_pdf_name}}')].id"
docx_id:  jsonpath "$[?(@.name=='{{pb_docx_name}}')].id"
hello_id:      jsonpath "$[?(@.name=='{{pb_hello_name}}')].id"
hello_copy_id: jsonpath "$[?(@.name=='{{pb_hello_copy_name}}')].id"


# ─────────────────────────────────────────────────────────────
# Steps 8-10 — THE CONTENT.
#
# `GET /api/files/{id}` is the download; `/{id}/content` is the PUT that
# REPLACES content, not a GET.
#
# `sha256` over the response body, against the hash of the fixture on disk.
# This is the group that makes the whole exercise worth running: a bundle
# whose blob copy silently failed restores every row, lists every file at the
# right size, and fails HERE — which is the exact shape of the bug the old
# `scripts/backup.sh` shipped with, a dump and no blobs at all.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{image_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
sha256 == hex,f1519d84bec21b18d1994b670e6af93d28d279dbdb3378345cc0e9c3c32a621b;


GET {{base_url}}/api/files/{{pdf_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
sha256 == hex,59b97172c659f9baa165d34bcf1e8839f8df9f8175e1eb3711a3716cdf25d6f9;


GET {{base_url}}/api/files/{{docx_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
sha256 == hex,1c746c1f876d698d6de487346c75aa812f5b7a8ac919fa197384ffb0ad9cad1e;


# ─────────────────────────────────────────────────────────────
# Step 11 — Dedup survived.
#
# `hello.txt` and `hello-copy.txt` are two files over ONE blob with a
# ref-count of two. Both must still return those bytes: a restore that
# mangled ref-counting could leave either half pointing at nothing, and
# checking only one of the pair would not notice.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{hello_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
sha256 == hex,0c69ccb9c9885f61380f0d952bb9177c182b3738074353a99a598aa0e89c25eb;


GET {{base_url}}/api/files/{{hello_copy_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
sha256 == hex,0c69ccb9c9885f61380f0d952bb9177c182b3738074353a99a598aa0e89c25eb;


# ─────────────────────────────────────────────────────────────
# Step 12 — Alice (VIEWER) can read.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{image_id}}
Authorization: Bearer {{alice_token}}

HTTP 200
[Asserts]
sha256 == hex,f1519d84bec21b18d1994b670e6af93d28d279dbdb3378345cc0e9c3c32a621b;


# ─────────────────────────────────────────────────────────────
# Step 13 — Alice cannot WRITE. Read-only has to stay read-only: a restore
# that widened a grant is as much a defect as one that lost it.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/files/{{hello_copy_id}}
Authorization: Bearer {{alice_token}}

HTTP 403


# ─────────────────────────────────────────────────────────────
# Step 14 — Bob (EDITOR) can write, proving the grant came back with the
# right ROLE rather than merely existing.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{bob_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/{{pb_bob_wrote_name}}; text/plain

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 15 — John has NO grant, and must still be refused.
#
# The control. Every positive assertion above would also pass on a restore
# that dropped `storage.role_grants` and fell back to something permissive,
# so the suite needs one caller who is supposed to fail. 404 rather than 403
# is the anti-enumeration shape: no Read grant means the resource must not
# even be admitted to exist.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{image_id}}
Authorization: Bearer {{john_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 16 — The favourite survived.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/favorites/resources
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
# Asserting the id rather than `count == 1`: a `$[?(…)]` filter that matches
# exactly one element yields that ELEMENT, not a one-item list, and `count`
# refuses an object ("expected: list, bytes or nodeset"). Same quirk that made
# `nth 0` fail on the drive lookup.
jsonpath "$.items[?(@.resource.id=='{{image_id}}')].resource.id" == "{{image_id}}"


# ─────────────────────────────────────────────────────────────
# Step 17 — The public link survived and still points at the PDF.
#
# The token was server-generated and cannot be carried across runs, so the
# share is looked up by the item it was created on and then exercised with no
# Authorization header at all.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/shares?item_id={{pdf_id}}&item_type=file
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$[0].item_type" == "file"
[Captures]
# A bare array of ShareDto when both `item_id` and `item_type` are given — the
# wrapped, paginated shape is the no-filter default.
share_token: jsonpath "$[0].token"


# Resolving the token is a LOGIN: `/api/s/{token}` enforces the password gate
# and issues the `oxi_shares` ring cookie, after which a visitor browses
# through the ordinary `/api/files/*` routes.
#
# This stops at the resolve. Fetching the PDF afterwards to "prove" visitor
# access would be vacuous here: hurl keeps one cookie jar per file, and the
# admin login at step 1 already put a session cookie in it, so the fetch would
# succeed as the admin whether or not the share grant survived. Visitor
# traversal is covered properly by `tests/api/anonymous_share_session.hurl`,
# which starts from no session at all.
GET {{base_url}}/api/s/{{share_token}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 18 — THE PRODUCT VERIFIES ITSELF.
#
# `consistency_batch` dispatches every registered `*_consistency` detector —
# blobs, manifests, files, folders, drives, drive policies, list, backend and
# satellites — so one trigger covers the lot, including the satellite files a
# hand-written assertion would never think to check.
#
# This is worth more than everything above it: those assertions check what I
# thought to name, while the detectors check every invariant the product
# itself believes in. A restore that satisfies the suite and raises a finding
# is not a clean restore.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/jobs/consistency_batch/trigger?deep=true
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.ok" == true
jsonpath "$.outcome.outcome" == "ok"
# `deep=true` is what makes this a BLAKE3 check rather than a presence check.
#
# Everything above asserts BYTE identity — `sha256` of each download against
# the fixture on disk — which catches wrong bytes under the right name. It
# cannot catch the opposite: right bytes under the WRONG name. Every download
# still succeeds, and content-addressing is silently broken, which matters
# because the name is what dedup trusts.
#
# Deep mode re-streams every object from the backend and recomputes its BLAKE3
# (`backend_consistency_service.rs::recompute_hash`), comparing it to the hash
# the row is keyed by, and records a finding carrying what the bytes NOW hash
# to. That is the product's own re-hash, at the layer that owns the invariant —
# a test that hashed the blobs itself would be prod logic in a shell script,
# and would check its own arithmetic rather than the server's.
#
# Asserted so a silent downgrade to presence-only is a failure, not a quieter
# pass.
jsonpath "$.outcome.extra.deep" == true
# No `run_id` to capture and no run to follow: `consistency_batch` is a
# DISPATCHER, not a recoverable job, so its outcome carries `per_check`, `ok`
# and `err` and nothing else. Which is also why the findings cannot be read
# from `/runs/<id>/findings` here — the findings belong to the CHILDREN's runs,
# and a query against the batch's id would come back empty however broken the
# instance is. An assertion that cannot fail is worse than none.
jsonpath "$.outcome.extra.err" == 0
# `.*` to get a NODESET out of an object — `count` cannot take the object.
# A tenth entry means a detector was added and this file has not been taught
# to check it, which is the intended forcing function.
# 10 since encryption_consistency joined: the key-coverage sweep that reads
# each object's 15-byte header. This number is a forcing function — a new
# detector fails here until somebody decides what it should say about a
# restored instance.
jsonpath "$.outcome.extra.per_check.*" count == 10
# Each child both RAN and found nothing. `outcome == "ok"` alone is not
# enough: a detector that records findings still reports ok — see
# `bug_admin_jobs_ok_despite_findings` — so `finding_count` is the assertion
# that bites, and the one a broken restore would trip.
jsonpath "$.outcome.extra.per_check.blobs_consistency.outcome" == "ok"
jsonpath "$.outcome.extra.per_check.blobs_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.manifests_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.files_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.folders_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.drives_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.drive_policies_consistency.extra.finding_count" == 0
# `list_consistency` is the odd one out: a plain `JobHandler`, not a
# recoverable one, so it has no run and therefore no `finding_count`. Its
# equivalent signal is the outcome COUNT, which for this detector is the
# number of orphaned list entries — favourites and recents pointing at rows
# that are gone. Exactly the kind of satellite a restore can drop silently.
jsonpath "$.outcome.extra.per_check.list_consistency.count" == 0
# The two that read the BACKEND rather than only the database. These are the
# ones a restore that brought the rows back without the objects lights up —
# and the reason this step is the most valuable one in the file.
jsonpath "$.outcome.extra.per_check.backend_consistency.extra.finding_count" == 0
jsonpath "$.outcome.extra.per_check.satellites_consistency.extra.finding_count" == 0
