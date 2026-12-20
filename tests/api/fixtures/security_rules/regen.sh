#!/usr/bin/env bash
# Regenerates the signed emergency-security-rules fixture used by
# tests/api/security_rules.hurl. TEST ONLY — `test-signing-key.pem` signs
# nothing outside this test suite and its public half is trusted only by
# tests/common/server.env (feed "hurl-test").
#
# After running: paste the printed BUNDLE_B64 / SIG_B64 into the Hurl file
# and, if the key was regenerated, PUBLIC_KEY_B64 into server.env. Bump
# `serial` in bundle.json whenever its bytes change — instances (and the
# Hurl DB, which persists across runs) refuse a lower or reused serial.
set -euo pipefail
cd "$(dirname "$0")"
[[ -f test-signing-key.pem ]] || openssl ecparam -name prime256v1 -genkey -noout -out test-signing-key.pem
openssl dgst -sha256 -sign test-signing-key.pem -out bundle.json.sig bundle.json
openssl dgst -sha256 -verify <(openssl ec -in test-signing-key.pem -pubout 2>/dev/null) -signature bundle.json.sig bundle.json >/dev/null
echo "PUBLIC_KEY_B64=$(openssl ec -in test-signing-key.pem -pubout -outform DER 2>/dev/null | base64 -w0)"
echo "BUNDLE_B64=$(base64 -w0 bundle.json)"
echo "SIG_B64=$(base64 -w0 bundle.json.sig)"
