//! Detached ECDSA P-256 (SHA-256) signatures over the exact bundle bytes.
//!
//! A feed trusts at most two public keys at once so the signing key can be
//! rotated: publish with the new key only after instances that know both
//! have rolled out.
//!
//! Accepted encodings, so both `openssl dgst -sha256 -sign` output and a
//! text-safe form work:
//! - public keys: PEM (`-----BEGIN PUBLIC KEY-----`) or base64 SPKI DER;
//! - signatures: raw DER, base64 DER, raw 64-byte `r||s`, or base64 of it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;

pub const MAX_KEYS_PER_FEED: usize = 2;

#[derive(Clone)]
pub struct TrustedKeys {
    keys: Vec<VerifyingKey>,
    fingerprints: Vec<String>,
}

impl std::fmt::Debug for TrustedKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustedKeys")
            .field("count", &self.keys.len())
            .finish()
    }
}

impl TrustedKeys {
    pub fn parse<S: AsRef<str>>(encoded: &[S]) -> Result<Self, String> {
        if encoded.is_empty() {
            return Err("a feed needs at least one public key".into());
        }
        if encoded.len() > MAX_KEYS_PER_FEED {
            return Err(format!(
                "a feed trusts at most {MAX_KEYS_PER_FEED} keys, got {}",
                encoded.len()
            ));
        }
        let keys = encoded
            .iter()
            .map(|k| parse_public_key(k.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let fingerprints = keys.iter().map(fingerprint).collect();
        Ok(Self { keys, fingerprints })
    }

    /// `sha256:<hex>` of each key's SPKI DER, for the admin panel — lets an
    /// operator compare against the fingerprint published with the key.
    pub fn fingerprints(&self) -> &[String] {
        &self.fingerprints
    }

    /// `true` iff `sig` is a valid signature over `message` by any trusted key.
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> bool {
        let Some(sig) = parse_signature(sig) else {
            return false;
        };
        self.keys.iter().any(|k| k.verify(message, &sig).is_ok())
    }
}

fn fingerprint(key: &VerifyingKey) -> String {
    use p256::pkcs8::EncodePublicKey;
    use sha2::Digest;
    match key.to_public_key_der() {
        Ok(der) => format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(der.as_bytes()))
        ),
        Err(_) => "sha256:unavailable".into(),
    }
}

fn parse_public_key(s: &str) -> Result<VerifyingKey, String> {
    let s = s.trim();
    if s.starts_with("-----BEGIN") {
        return VerifyingKey::from_public_key_pem(s).map_err(|e| format!("invalid PEM key: {e}"));
    }
    let der = STANDARD
        .decode(s)
        .map_err(|e| format!("public key is neither PEM nor base64: {e}"))?;
    VerifyingKey::from_public_key_der(&der).map_err(|e| format!("invalid SPKI key: {e}"))
}

fn parse_signature(raw: &[u8]) -> Option<Signature> {
    let from_bytes = |b: &[u8]| {
        Signature::from_der(b)
            .ok()
            .or_else(|| Signature::from_slice(b).ok())
    };
    if let Some(sig) = from_bytes(raw) {
        return Some(sig);
    }
    let text = std::str::from_utf8(raw).ok()?.trim();
    from_bytes(&STANDARD.decode(text).ok()?)
}

#[cfg(test)]
pub(crate) mod test_keys {
    //! Deterministic keys for tests. Never use outside `cfg(test)`.
    use super::*;
    use p256::ecdsa::SigningKey;
    use p256::ecdsa::signature::Signer;
    use p256::pkcs8::EncodePublicKey;

    pub fn signing_key(seed: u8) -> SigningKey {
        let mut bytes = [0u8; 32];
        bytes[31] = seed.max(1);
        SigningKey::from_slice(&bytes).unwrap()
    }

    pub fn public_b64(key: &SigningKey) -> String {
        let der = key.verifying_key().to_public_key_der().unwrap();
        STANDARD.encode(der.as_bytes())
    }

    pub fn sign_der(key: &SigningKey, msg: &[u8]) -> Vec<u8> {
        let sig: Signature = key.sign(msg);
        sig.to_der().as_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::test_keys::*;
    use super::*;
    use p256::ecdsa::signature::Signer;

    #[test]
    fn verifies_der_base64_and_raw_signatures() {
        let k = signing_key(7);
        let keys = TrustedKeys::parse(&[public_b64(&k)]).unwrap();
        let msg = br#"{"format":1}"#;
        let der = sign_der(&k, msg);
        assert!(keys.verify(msg, &der));
        assert!(keys.verify(msg, STANDARD.encode(&der).as_bytes()));
        let raw: Signature = k.sign(msg);
        assert!(keys.verify(msg, &raw.to_bytes()));
    }

    #[test]
    fn rejects_tampered_bytes_wrong_key_and_garbage() {
        let k = signing_key(7);
        let keys = TrustedKeys::parse(&[public_b64(&k)]).unwrap();
        let sig = sign_der(&k, b"bundle");
        // One byte changed in the bundle — e.g. a compromised Pages host.
        assert!(!keys.verify(b"bundlE", &sig));
        let other = TrustedKeys::parse(&[public_b64(&signing_key(8))]).unwrap();
        assert!(!other.verify(b"bundle", &sig));
        assert!(!keys.verify(b"bundle", b"not a signature"));
        assert!(!keys.verify(b"bundle", b""));
    }

    #[test]
    fn rotation_accepts_either_of_two_keys() {
        let (old, new) = (signing_key(1), signing_key(2));
        let keys = TrustedKeys::parse(&[public_b64(&old), public_b64(&new)]).unwrap();
        assert!(keys.verify(b"m", &sign_der(&old, b"m")));
        assert!(keys.verify(b"m", &sign_der(&new, b"m")));
    }

    #[test]
    fn key_count_is_bounded() {
        let k = public_b64(&signing_key(1));
        assert!(TrustedKeys::parse::<String>(&[]).is_err());
        assert!(TrustedKeys::parse(&[k.clone(), k.clone(), k]).is_err());
    }
}
