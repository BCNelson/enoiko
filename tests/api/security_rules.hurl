# =============================================================
# Enoiko — Emergency security rules (end to end)
# =============================================================
# The spec's v1 acceptance check: a signed rule blocks a matching
# request on a running instance, and disabling it in the admin
# API lets the same request through.
#
# The fixture bundle (tests/api/fixtures/security_rules/) is signed
# with a TEST-ONLY key trusted by the "hurl-test" feed in
# tests/common/server.env. It holds one rule that blocks
#   GET /api/__security_rules_probe  with  x-security-rules-probe: block
# — a path no route serves, so the rule can't touch any other
# scenario running against the same server.
#
# Idempotent: the DB persists across runs, so the upload may report
# `applied: false` (same serial already held), and step 3 clears any
# override a failed earlier run left behind.
#
# Prerequisites: setup.hurl must have run (admin user exists).
# =============================================================


# ─── 1. Admin login ──────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{username}}",
  "password": "{{password}}"
}
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─── 2. The test feed is configured and shows its key ────────
GET {{base_url}}/api/admin/security-rules
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.feeds[?(@.name == 'hurl-test')].url" == "http://127.0.0.1:9/bundle.json"
jsonpath "$.feeds[?(@.name == 'hurl-test')].key_fingerprints[0]" startsWith "sha256:"


# ─── 3. Clean slate: drop any override from an earlier run ───
DELETE {{base_url}}/api/admin/security-rules/hurl-test/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
HTTP 204


# ─── 4. A tampered bundle is refused ─────────────────────────
# Regression pin: same signature, bundle bytes changed (serial 1→2)
# — models a compromised Pages host. Must be `bad_signature`, never
# applied. Lives in Hurl because the reason key is wire-visible.
POST {{base_url}}/api/admin/security-rules/hurl-test/upload
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "bundle": "eyJmb3JtYXQiOjEsImZlZWQiOiJodXJsLXRlc3QiLCJzZXJpYWwiOjIsImlzc3VlZF9hdCI6IjIwMjYtMTEtMjdUMDA6MDA6MDBaIiwicnVsZXMiOlt7ImlkIjoiT1hJLTIwMjYtVEVTVCIsInJldmlzaW9uIjoxLCJ0aXRsZSI6Ikh1cmwgZml4dHVyZTogYmxvY2tzIGEgc2VudGluZWwgcHJvYmUgcmVxdWVzdCIsInJlZmVyZW5jZXMiOltdLCJhZmZlY3RzIjoiPj0wLjAuMSwgPDk5OTk5LjAuMCIsIm1vZGUiOiJibG9jayIsImlucHV0cyI6WyJtZXRob2QiLCJwYXRoIiwiaGVhZGVycyJdLCJwaGFzZSI6InByZV9hdXRoIiwid2hlbiI6InJlcXVlc3QubWV0aG9kID09IFwiR0VUXCIgJiYgcmVxdWVzdC5wYXRoID09IFwiL2FwaS9fX3NlY3VyaXR5X3J1bGVzX3Byb2JlXCIgJiYgaGVhZGVyKFwieC1zZWN1cml0eS1ydWxlcy1wcm9iZVwiKSA9PSBcImJsb2NrXCIiLCJwcmUiOm51bGx9XX0=",
  "signature": "MEQCIAr9VgRdFRg965qxVkn64wLPFKnlxlGPX25IhGm7h8y2AiBSiClFPNDTxs1HjE8LNDehvkP7iaMYz+qLFbkORQu3Ww=="
}
HTTP 400
[Asserts]
body contains "bad_signature"


# ─── 5. Air-gapped upload of the valid bundle ────────────────
POST {{base_url}}/api/admin/security-rules/hurl-test/upload
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "bundle": "eyJmb3JtYXQiOjEsImZlZWQiOiJodXJsLXRlc3QiLCJzZXJpYWwiOjEsImlzc3VlZF9hdCI6IjIwMjYtMTEtMjdUMDA6MDA6MDBaIiwicnVsZXMiOlt7ImlkIjoiT1hJLTIwMjYtVEVTVCIsInJldmlzaW9uIjoxLCJ0aXRsZSI6Ikh1cmwgZml4dHVyZTogYmxvY2tzIGEgc2VudGluZWwgcHJvYmUgcmVxdWVzdCIsInJlZmVyZW5jZXMiOltdLCJhZmZlY3RzIjoiPj0wLjAuMSwgPDk5OTk5LjAuMCIsIm1vZGUiOiJibG9jayIsImlucHV0cyI6WyJtZXRob2QiLCJwYXRoIiwiaGVhZGVycyJdLCJwaGFzZSI6InByZV9hdXRoIiwid2hlbiI6InJlcXVlc3QubWV0aG9kID09IFwiR0VUXCIgJiYgcmVxdWVzdC5wYXRoID09IFwiL2FwaS9fX3NlY3VyaXR5X3J1bGVzX3Byb2JlXCIgJiYgaGVhZGVyKFwieC1zZWN1cml0eS1ydWxlcy1wcm9iZVwiKSA9PSBcImJsb2NrXCIiLCJwcmUiOm51bGx9XX0=",
  "signature": "MEQCIAr9VgRdFRg965qxVkn64wLPFKnlxlGPX25IhGm7h8y2AiBSiClFPNDTxs1HjE8LNDehvkP7iaMYz+qLFbkORQu3Ww=="
}
HTTP 200
[Asserts]
jsonpath "$.applied" isBoolean


# ─── 6. The rule blocks — before any auth layer ──────────────
# No Authorization header: a pre_auth rule must answer 403 before
# auth would answer 401.
GET {{base_url}}/api/__security_rules_probe
x-security-rules-probe: block
HTTP 403
[Asserts]
jsonpath "$.error" == "blocked_by_security_rule"
jsonpath "$.rule" == "hurl-test/OXI-2026-TEST"
jsonpath "$.request_id" isString


# ─── 6b. An active rule raises the admin emergency banner ────
# The banner is driven by these dashboard fields; a regression that
# dropped them, or counted from the wrong set, would leave an instance
# with a known vulnerability looking healthy. The fixture rule's
# `affects` is `<99999.0.0`, so that is the release that retires it.
# Files run with --jobs 1 and no other scenario loads rules, so the
# count is this file's alone.
GET {{base_url}}/api/admin/dashboard
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.security_rules_active" == 1
jsonpath "$.security_rules_upgrade_to" == "99999.0.0"

GET {{base_url}}/api/admin/security-rules
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.active_rule_count" == 1
jsonpath "$.upgrade_to" == "99999.0.0"


# ─── 7. Encoding tricks fold to the same path ────────────────
# Regression pin: rules see the NORMALISED path. `%2e%2e` and `//`
# must not walk around a path match.
GET {{base_url}}/api/x/%2e%2e/__security_rules_probe
x-security-rules-probe: block
HTTP 403

GET {{base_url}}/api//__security_rules_probe
x-security-rules-probe: block
HTTP 403


# ─── 8. Narrow: the neighbouring request is untouched ────────
GET {{base_url}}/api/__security_rules_probe
x-security-rules-probe: allow
HTTP *
[Asserts]
status != 403


# ─── 9. Disabling requires a reason ──────────────────────────
PUT {{base_url}}/api/admin/security-rules/hurl-test/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "state": "disabled", "reason": "   " }
HTTP 400


# ─── 10. Disable → the same request passes through ───────────
PUT {{base_url}}/api/admin/security-rules/hurl-test/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "state": "disabled", "reason": "hurl: false positive drill" }
HTTP 204

GET {{base_url}}/api/__security_rules_probe
x-security-rules-probe: block
HTTP *
[Asserts]
status != 403

GET {{base_url}}/api/admin/security-rules
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.feeds[?(@.name == 'hurl-test')].rules[?(@.key.id == 'OXI-2026-TEST')].status" == "disabled"
jsonpath "$.overrides[?(@.rule_id == 'OXI-2026-TEST')].reason" == "hurl: false positive drill"
# A disabled rule protects nothing, so it must not keep the banner up
# or name an upgrade.
jsonpath "$.active_rule_count" == 0
jsonpath "$.upgrade_to" not exists

GET {{base_url}}/api/admin/dashboard
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.security_rules_active" == 0


# ─── 11. Force log-only → matches but doesn't block ──────────
PUT {{base_url}}/api/admin/security-rules/hurl-test/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "state": "log", "reason": "hurl: watch before enforcing" }
HTTP 204

GET {{base_url}}/api/__security_rules_probe
x-security-rules-probe: block
HTTP *
[Asserts]
status != 403


# ─── 12. Re-enable → blocking again ──────────────────────────
DELETE {{base_url}}/api/admin/security-rules/hurl-test/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
HTTP 204

GET {{base_url}}/api/__security_rules_probe
x-security-rules-probe: block
HTTP 403


# ─── 13. Unknown feed / rule → 404 ───────────────────────────
PUT {{base_url}}/api/admin/security-rules/no-such-feed/rules/OXI-2026-TEST/override
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "state": "disabled", "reason": "x" }
HTTP 404

PUT {{base_url}}/api/admin/security-rules/hurl-test/rules/NO-SUCH-RULE/override
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "state": "disabled", "reason": "x" }
HTTP 404
