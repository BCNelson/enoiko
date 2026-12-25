# Cryptographic posture

Which primitive guards what, and which of them a quantum computer would
break. The short version: **everything protecting data at rest is already
quantum-safe; the elliptic-curve primitives are in authentication, where
"harvest now, decrypt later" does not apply.** The one place it will apply is
end-to-end encryption, which is not built yet — and that is the reason this
page exists.

## Inventory

| primitive | where | quantum status |
|---|---|---|
| Argon2id | password hashing; OPAQUE's KSF | **safe** — hash-based |
| BLAKE3 | content addressing, dedup, chunk manifests | **safe** |
| SHA-256 | key fingerprints, assorted digests | **safe** |
| HMAC-SHA256 (`HS256`) | JWT access/refresh tokens, WOPI tokens | **safe** — symmetric |
| AES-256-GCM | `encrypted_blob_backend` (encryption at rest) | **safe** |
| Ristretto255 OPRF + TripleDH | OPAQUE login (`opaque_service.rs`) | **vulnerable** (ECDLP) |
| P-256 ECDSA (`ES256`) | DPoP proof-of-possession (`dpop_verifier.rs`) | **vulnerable** (ECDLP) |
| `RS256` | verifying tokens from an external OIDC provider | vulnerable — the IdP's choice, not ours |
| TLS (inbound) | **terminated by the operator's reverse proxy** | the operator's choice — see below |
| TLS (outbound) | our HTTPS and SMTP clients (`tls_posture.rs`) | **hybrid** — `X25519MLKEM768` offered |

Two facts worth stating because they are easy to assume wrongly:

- **Enoiko's own JWTs are `HS256`**, signed with a shared secret
  (`EncodingKey::from_secret`), not an elliptic-curve key. The token layer has
  no quantum exposure at all.
- **Enoiko does not terminate TLS.** `src/common/tls_posture.rs` pins the
  outbound *trust store* (native certs, never bundled Mozilla roots) and says
  nothing about cipher suites or key exchange.

## Why "safe" is safe

Grover's algorithm gives a quadratic speed-up against symmetric primitives,
which costs half the effective bit strength — AES-256 behaves like a 128-bit
cipher, SHA-256 preimages like 128 bits. That is still far beyond reach, which
is why the 256-bit choices above need no migration. Shor's algorithm is the
different one: it breaks the discrete-log and factoring problems outright,
taking elliptic curves and RSA with them.

## The distinction that decides what to worry about

**Harvest-now-decrypt-later threatens confidentiality, not authentication.** An
adversary records traffic today and decrypts it once a cryptographically
relevant quantum computer exists. That is devastating for anything whose
*secrecy* must outlive the recording, and largely irrelevant for anything whose
job is to prove identity *at the moment of the request*.

Applying that to the two vulnerable entries:

**DPoP (ES256) — not a concern.** Signatures are verified live, against tokens
that expire in minutes. Breaking the key years later lets an attacker forge
proofs years later, for tokens long since expired. There is nothing worth
harvesting.

**OPAQUE — the one real exposure, and it is well defended.** OPAQUE is an
augmented PAKE: a passive observer learns nothing about the password, *under
the discrete-log assumption*. Break that assumption and a recorded transcript
becomes a password verifier, open to an offline dictionary attack. Two things
stand in the way:

1. **The exchange runs inside TLS.** Recording it means breaking the
   operator's TLS first. A proxy negotiating a PQ-hybrid key exchange already
   protects the transcript today.
2. **Argon2id is the key-stretching function** (`type Ksf = argon2::Argon2`).
   Every guess in that offline attack pays memory-hard work, which is exactly
   what the KSF is for.

## If the database is stolen

The likelier breach is not a recorded transcript but a stolen dump — SQL
injection, a leaked backup, a copied volume. It is worth separating from the
quantum question, because the answer turns on a different primitive and the
reasoning gets re-derived otherwise.

### The database alone is not enough to start

**The OPRF key is not in the database.** It arrives from
`OXICLOUD_AUTH_OPAQUE_SERVER_SETUP` (config/env, no default); the database
holds only `opaque_envelope`, the ciphersuite version and the per-envelope KSF
parameters.

Without that key an attacker cannot compute `OPRF(password_guess)`, so they
cannot *test* a guess. There is no offline dictionary attack to mount — with or
without a quantum computer. This is OPAQUE's central advantage over a classic
`argon2(password, salt)` table, where a stolen dump contains everything needed
to begin cracking immediately, and it does not depend on the curve at all.

### Database *and* configuration: bounded by the KSF, not the curve

With both, the dictionary attack becomes possible: guess → OPRF → KSF → attempt
to decrypt the envelope. The barrier is **Argon2id at 46 MiB, one iteration,
one lane** (`ksf_memory_kib: 47_104` — OWASP's recommended profile).

**A quantum computer barely helps.** Grover square-roots a search space, but
only if the function being searched is evaluated *coherently inside the quantum
circuit* — here that means 46 MiB of superposed, error-corrected memory per
guess. Memory-hard KDFs are chosen partly because they are the worst case for
Grover. Cracking stays bounded by classical Argon2id cost, which is what the
KSF is for.

### What quantum would buy: impersonation, not passwords

Breaking ECDLP against the stored client public key recovers the client's
private key, which completes the AKE as that user *without* the password. Real,
but bounded in significance: an attacker holding the whole database already
holds sessions, app passwords and grants, so they can impersonate regardless.
It does **not** yield the password — the credential users reuse elsewhere, and
the one whose exposure outlives this instance.

### The separation is therefore load-bearing

Keep `OXICLOUD_AUTH_OPAQUE_SERVER_SETUP` out of the database and out of any
archive that contains the dump. Recombining them in one place converts the
first case into the second. `docs/plan/backup-and-restore.md` § "Not in the
bundle" excludes configuration for the blob-KEK reason; this is a second,
independent reason to keep that exclusion.

**In one line: OPAQUE's resistance to database theft rests on Argon2id, not on
the curve — and Argon2id is quantum-safe.**

## What migrating OPAQUE would actually require

OPAQUE is **modular**, which matters here: it composes an *OPRF* (turning the
password into a key without revealing it) with an *AKE* (the authenticated key
exchange). The two halves can be reasoned about separately, and
[RFC 9807](https://www.rfc-editor.org/rfc/rfc9807.html) — OPAQUE was published
as an RFC from draft-18, it is no longer a draft — says so directly:

> OPAQUE may be paired with a post-quantum AKE, provided that protocol meets
> the message-flow and security requirements (KCI resistance, forward secrecy).
> The result is **not** quantum-safe unless the underlying OPRF is also
> quantum-safe.

So the position is not "nothing exists", it is:

| half | ours | post-quantum path |
|---|---|---|
| AKE | `TripleDh` over Ristretto255 | **exists in principle** — the RFC permits substituting a PQ AKE that meets its requirements |
| OPRF | `Ristretto255` | **the blocker** — post-quantum OPRFs are research-stage, with no standard and no audited implementation |

A PQ AKE alone buys forward secrecy against a future adversary but leaves the
OPRF as the weak half, which is where the password exposure lives — so it
would not make the login quantum-safe. Both halves have to move, and only one
of them can today.

`opaque-ke` offers no PQ cipher suite to select, which follows from the above
rather than being an oversight.

Retreating to password-over-TLS plus Argon2id would be strictly worse: it hands
the server the plaintext password on every login, which is the property OPAQUE
exists to remove.

Revisit when a post-quantum OPRF reaches a standard with a reviewed
implementation. Until then the mitigation is TLS, below.

**Where to ask:** the OPAQUE working area is
[cfrg/draft-irtf-cfrg-opaque](https://github.com/cfrg/draft-irtf-cfrg-opaque)
(issues are the practical venue; the CFRG mailing list is the formal one), and
the Rust implementation is [facebook/opaque-ke](https://github.com/facebook/opaque-ke).

## What to do instead

### 1. TLS — inbound is the operator's, outbound is ours

**Inbound — the highest leverage, and not in this repository.** Every
harvest-now risk against a user's session routes through the operator's reverse
proxy. Hybrid key exchange (`X25519MLKEM768`, per FIPS 203 ML-KEM) is deployed
in Chrome, Cloudflare, OpenSSL 3.5, nginx and Caddy today, and costs a line of
configuration. It protects the OPAQUE transcript, every token in flight and
every byte of file content on the wire — none of which Enoiko can do from
inside the process. This belongs in the operator-facing deployment guidance,
not in code.

**Outbound — ours, and done.** The connections Enoiko *makes* are a different
matter, and this page used to miss the distinction. Every HTTPS and SMTP client
in the process offers `X25519MLKEM768` first: `main` installs `aws-lc-rs` as the
process-wide rustls provider before anything can build a client
(`common::tls_posture::install_crypto_provider`), and the `prefer-post-quantum`
feature puts the hybrid group ahead of the classical ones. Servers without it
still negotiate X25519 or P-256, so nothing is lost against an older peer.

That covers reqwest (OIDC discovery, WOPI, webhooks, Azure, GeoIP), lettre
(SMTP) and ureq (plugin HTTP). The AWS SDK was never affected either way —
`aws-smithy-http-client` requests `prefer-post-quantum` itself, so S3 has
offered the hybrid group independently all along. `sqlx` keeps its own `ring`
provider and is the one outbound path still classical-only; it carries
credentials and query text rather than long-lived secrets, and it normally runs
on a private network rather than the open internet.

What this does *not* buy: a post-quantum **signature**. The peer's certificate
chain is still ECDSA or RSA, so an adversary who breaks those can impersonate a
server in the future — but not decrypt a handshake recorded today, which is the
harvest-now risk this page is about.

### 2. End-to-end encryption — design it with a hybrid KEM, do not retrofit

`AGENTS.md` names E2E as the target and reserves the `Vault` drive kind for
it; nothing is implemented. **This is the only part of Enoiko where
harvest-now-decrypt-later genuinely bites.** E2E means file contents encrypted
under a key exchanged between clients: an adversary who records that exchange
alongside the ciphertext can decrypt the files whenever the curve falls, and
stored ciphertext is exactly the long-lived secret the attack targets.

The remedy is cheap at design time and expensive afterwards — migrating
already-encrypted user data means re-encrypting every blob every user holds.
So the key exchange for `Vault` should be a **hybrid KEM from the outset**:
X25519 combined with ML-KEM-768, such that breaking either alone is
insufficient. Hybrid rather than PQ-only because ML-KEM is young and the
classical half is well understood; this is the same reasoning the TLS
ecosystem applied.

Symmetric content encryption needs no change — AES-256-GCM, as
`encrypted_blob_backend` already uses, is fine.

### 3. Leave the rest alone

DPoP's ES256 and the `HS256` tokens need no work. Changing them would be motion
without benefit: a change here needs a reason — a security issue or a bug — and
"post-quantum" is not one where the threat model does not apply. Both are
verified live against short-lived tokens, so there is nothing an adversary can
record today and exploit later.

## What would change this page

- an aPAKE reaching RFC with an audited Rust implementation → reconsider OPAQUE
- Enoiko terminating TLS itself → cipher-suite selection becomes ours
- `Vault` / E2E starting → the hybrid-KEM decision above stops being advice
  and becomes a design constraint
- a credible estimate of a cryptographically relevant quantum computer inside
  the lifetime of stored data → re-weigh everything, starting with E2E

## See also

- `src/infrastructure/services/opaque_service.rs` — the cipher suite
- `src/infrastructure/services/dpop_verifier.rs` — ES256 enforcement
- `src/infrastructure/services/encrypted_blob_backend.rs` — AES-256-GCM at rest
- `src/common/tls_posture.rs` — outbound crypto provider + trust store
- [Authentication model →](/architecture/auth-model)
