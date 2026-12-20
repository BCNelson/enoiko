//! Feeds and the pure "should we accept this bundle?" decision.
//!
//! The I/O (HTTP fetch, persistence, swapping the active set) lives in
//! `security_rules_feed_service`; everything that decides whether bytes
//! become rules lives here so it can be tested without a network or a
//! database. The same check runs for a polled bundle, a persisted bundle
//! re-loaded at startup, and an admin upload — the air-gapped path is no
//! weaker than polling.

use std::collections::HashMap;

use super::bundle::{Bundle, BundleError, is_valid_id};
use super::engine::{CompiledBundle, RuleOverride, compile_bundle};
use super::signature::TrustedKeys;
use super::version::InstanceVersion;
use crate::common::config::SecurityRulesConfig;

pub const UPSTREAM_FEED_NAME: &str = "enoiko-upstream";

/// Placeholder until the `enoiko-security-rules` repo is published.
pub const UPSTREAM_URL: &str = "https://enoiko.github.io/enoiko-security-rules/v1/bundle.json";

/// Built-in upstream signing keys (base64 SPKI DER), at most two.
///
/// Empty until the upstream signing key exists. With no key, the upstream
/// feed is skipped with one startup log line instead of polling a feed no
/// bundle could ever verify against. Operators can supply a key with
/// `OXICLOUD_SECURITY_RULES_UPSTREAM_PUBLIC_KEYS`.
pub const UPSTREAM_PUBLIC_KEYS: &[&str] = &[];

#[derive(Debug, Clone)]
pub struct Feed {
    pub name: String,
    pub url: String,
    pub keys: TrustedKeys,
}

impl Feed {
    pub fn signature_url(&self) -> String {
        format!("{}.sig", self.url)
    }
}

/// Startup notices about feed configuration, logged once.
#[derive(Debug, Default)]
pub struct FeedNotices {
    pub upstream_disabled_by_operator: bool,
    pub upstream_has_no_key: bool,
}

/// Turn config into feeds. A feed the operator configured but that can't
/// work (bad key, bad name, duplicate, non-https URL) refuses the boot —
/// the operator asked for protection and must not silently go without.
pub fn resolve_feeds(cfg: &SecurityRulesConfig) -> Result<(Vec<Feed>, FeedNotices), String> {
    let mut feeds = Vec::new();
    let mut notices = FeedNotices::default();

    if !cfg.upstream_enabled {
        notices.upstream_disabled_by_operator = true;
    } else {
        let keys: Vec<String> = match &cfg.upstream_public_keys {
            Some(k) => k.clone(),
            None => UPSTREAM_PUBLIC_KEYS.iter().map(|s| s.to_string()).collect(),
        };
        if keys.is_empty() {
            notices.upstream_has_no_key = true;
        } else {
            let url = cfg
                .upstream_url
                .clone()
                .unwrap_or_else(|| UPSTREAM_URL.into());
            feeds.push(build_feed(UPSTREAM_FEED_NAME, &url, &keys)?);
        }
    }

    for f in &cfg.extra_feeds {
        if feeds.iter().any(|x: &Feed| x.name == f.name) {
            return Err(format!(
                "security rules feed {:?} is configured twice",
                f.name
            ));
        }
        feeds.push(build_feed(&f.name, &f.url, &f.public_keys)?);
    }
    Ok((feeds, notices))
}

fn build_feed(name: &str, url: &str, keys: &[String]) -> Result<Feed, String> {
    if !is_valid_id(name) {
        return Err(format!("security rules feed name {name:?} is invalid"));
    }
    // Plain http is allowed only to loopback, for tests and local mirrors.
    // Signing makes transport integrity redundant, but not withholding:
    // https keeps an on-path attacker from serving a stale bundle forever.
    let loopback = url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]");
    if !url.starts_with("https://") && !loopback {
        return Err(format!(
            "security rules feed {name:?}: URL must be https, got {url:?}"
        ));
    }
    let keys =
        TrustedKeys::parse(keys).map_err(|e| format!("security rules feed {name:?}: {e}"))?;
    Ok(Feed {
        name: name.to_string(),
        url: url.to_string(),
        keys,
    })
}

/// The previously accepted bundle for a feed, for monotonicity checks.
pub struct Current<'a> {
    pub serial: u64,
    pub bytes: &'a [u8],
}

#[derive(Debug)]
pub enum Candidate {
    /// Same serial and identical bytes as what we already hold.
    Unchanged,
    New {
        bundle: Box<Bundle>,
        compiled: CompiledBundle,
    },
}

/// Every check a bundle must pass before it may replace the current set.
///
/// Order matters: signature first, so nothing about unsigned bytes is
/// trusted (or even parsed beyond what verification needs).
pub fn check_candidate(
    feed: &Feed,
    current: Option<Current<'_>>,
    bytes: &[u8],
    signature: &[u8],
    version: &InstanceVersion,
    overrides: &HashMap<String, RuleOverride>,
) -> Result<Candidate, BundleError> {
    if !feed.keys.verify(bytes, signature) {
        return Err(BundleError::BadSignature);
    }
    let bundle = Bundle::parse(bytes)?;
    if bundle.feed != feed.name {
        return Err(BundleError::FeedMismatch {
            expected: feed.name.clone(),
            got: bundle.feed,
        });
    }
    if let Some(cur) = current {
        if bundle.serial < cur.serial {
            return Err(BundleError::SerialRegression {
                accepted: cur.serial,
                got: bundle.serial,
            });
        }
        if bundle.serial == cur.serial {
            // Same serial, different bytes: two different signed bundles
            // claim the same position. Keep what we have.
            return if bytes == cur.bytes {
                Ok(Candidate::Unchanged)
            } else {
                Err(BundleError::SerialRegression {
                    accepted: cur.serial,
                    got: bundle.serial,
                })
            };
        }
    }
    let compiled = compile_bundle(&bundle, version, overrides)?;
    Ok(Candidate::New {
        bundle: Box::new(bundle),
        compiled,
    })
}

#[cfg(test)]
mod tests {
    use super::super::signature::test_keys::*;
    use super::*;
    use crate::common::config::SecurityRulesFeedConfig;

    fn feed(seed: u8) -> Feed {
        build_feed(
            "acme",
            "https://acme.test/b.json",
            &[public_b64(&signing_key(seed))],
        )
        .unwrap()
    }

    fn bundle_bytes(feed: &str, serial: u64, when: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "format": 1, "feed": feed, "serial": serial,
            "issued_at": "2026-11-27T00:00:00Z",
            "rules": [{
                "id": "OXI-2026-001", "revision": 1, "title": "t",
                "affects": ">=0.0.1, <99.0.0", "mode": "block",
                "inputs": ["method"], "when": when,
            }],
        }))
        .unwrap()
    }

    fn check(
        f: &Feed,
        cur: Option<Current<'_>>,
        bytes: &[u8],
        sig: &[u8],
    ) -> Result<Candidate, BundleError> {
        check_candidate(
            f,
            cur,
            bytes,
            sig,
            &InstanceVersion::parse("1.0.0"),
            &HashMap::new(),
        )
    }

    const WHEN: &str = r#"request.method == "MOVE""#;

    #[test]
    fn accepts_a_valid_signed_bundle() {
        let f = feed(1);
        let b = bundle_bytes("acme", 5, WHEN);
        match check(&f, None, &b, &sign_der(&signing_key(1), &b)).unwrap() {
            Candidate::New { compiled, .. } => assert_eq!(compiled.rules.len(), 1),
            Candidate::Unchanged => panic!("expected new"),
        }
    }

    #[test]
    fn rejects_bad_signature_feed_mismatch_and_rollback() {
        let f = feed(1);
        let key = signing_key(1);

        let b = bundle_bytes("acme", 5, WHEN);
        let wrong = sign_der(&signing_key(2), &b);
        assert_eq!(
            check(&f, None, &b, &wrong).unwrap_err().reason(),
            "bad_signature"
        );

        // Validly signed for another feed — replay across feeds.
        let other = bundle_bytes("other", 5, WHEN);
        let sig = sign_der(&key, &other);
        assert_eq!(
            check(&f, None, &other, &sig).unwrap_err().reason(),
            "feed_mismatch"
        );

        // Older serial — rollback to a bundle without a newer rule.
        let old = bundle_bytes("acme", 4, WHEN);
        let sig = sign_der(&key, &old);
        let cur = Current {
            serial: 5,
            bytes: &b,
        };
        assert_eq!(
            check(&f, Some(cur), &old, &sig).unwrap_err().reason(),
            "serial_regression"
        );
    }

    #[test]
    fn same_serial_is_unchanged_only_when_bytes_match() {
        let f = feed(1);
        let key = signing_key(1);
        let b = bundle_bytes("acme", 5, WHEN);
        let sig = sign_der(&key, &b);
        let cur = Current {
            serial: 5,
            bytes: &b,
        };
        assert!(matches!(
            check(&f, Some(cur), &b, &sig).unwrap(),
            Candidate::Unchanged
        ));

        let b2 = bundle_bytes("acme", 5, r#"request.method == "COPY""#);
        let sig2 = sign_der(&key, &b2);
        let cur = Current {
            serial: 5,
            bytes: &b,
        };
        assert_eq!(
            check(&f, Some(cur), &b2, &sig2).unwrap_err().reason(),
            "serial_regression"
        );
    }

    #[test]
    fn constant_rule_is_refused_even_when_signed() {
        // Models a compromised signing key pushing `when: true`.
        let f = feed(1);
        let b = bundle_bytes("acme", 6, "true");
        let sig = sign_der(&signing_key(1), &b);
        assert_eq!(
            check(&f, None, &b, &sig).unwrap_err().reason(),
            "constant_rule"
        );
    }

    /// Regression pin: the Hurl fixture is signed by `openssl dgst -sha256
    /// -sign` (raw DER on disk) with the key trusted in
    /// `tests/common/server.env`. If either drifts — or DER parsing breaks —
    /// this fails here rather than as a confusing 400 deep in the Hurl run.
    #[test]
    fn openssl_signed_hurl_fixture_verifies() {
        const PUBKEY: &str = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAElbqS+6U6mQsRw/RNbPhXVoXPMB3/s4dOtDNjBsuebZPUUqpf+c1jPCACNo0G559JoDfeg5CF7nCvXJ+zkMxOOw==";
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/api/fixtures/security_rules"
        );
        let bytes = std::fs::read(format!("{dir}/bundle.json")).unwrap();
        let sig = std::fs::read(format!("{dir}/bundle.json.sig")).unwrap();
        let env = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/common/server.env"
        ))
        .unwrap();
        assert!(
            env.contains(PUBKEY),
            "server.env no longer trusts the fixture key"
        );
        let f = build_feed(
            "hurl-test",
            "http://127.0.0.1:9/bundle.json",
            &[PUBKEY.to_string()],
        )
        .unwrap();
        let c = check(&f, None, &bytes, &sig).unwrap();
        assert!(matches!(c, Candidate::New { ref compiled, .. } if compiled.rules.len() == 1));
    }

    #[test]
    fn resolve_feeds_skips_keyless_upstream_and_validates_extra_feeds() {
        let key = public_b64(&signing_key(1));
        let mut cfg = SecurityRulesConfig::default();
        let (feeds, notices) = resolve_feeds(&cfg).unwrap();
        assert!(feeds.is_empty(), "no built-in upstream key yet");
        assert!(notices.upstream_has_no_key);

        cfg.upstream_public_keys = Some(vec![key.clone()]);
        let (feeds, _) = resolve_feeds(&cfg).unwrap();
        assert_eq!(feeds[0].name, UPSTREAM_FEED_NAME);
        assert_eq!(feeds[0].keys.fingerprints().len(), 1);

        cfg.upstream_enabled = false;
        let (feeds, notices) = resolve_feeds(&cfg).unwrap();
        assert!(feeds.is_empty() && notices.upstream_disabled_by_operator);

        let extra = |url: &str, keys: Vec<String>| SecurityRulesFeedConfig {
            name: "acme".into(),
            url: url.into(),
            public_keys: keys,
        };
        cfg.extra_feeds = vec![extra("http://evil.test/b.json", vec![key.clone()])];
        assert!(
            resolve_feeds(&cfg).is_err(),
            "plain http to a non-loopback host"
        );
        cfg.extra_feeds = vec![extra("https://acme.test/b.json", vec!["not-a-key".into()])];
        assert!(resolve_feeds(&cfg).is_err(), "bad key");
        cfg.extra_feeds = vec![
            extra("https://acme.test/b.json", vec![key.clone()]),
            extra("https://acme.test/c.json", vec![key.clone()]),
        ];
        assert!(resolve_feeds(&cfg).is_err(), "duplicate name");
        cfg.extra_feeds = vec![extra("http://127.0.0.1:9/b.json", vec![key])];
        assert_eq!(resolve_feeds(&cfg).unwrap().0.len(), 1);
    }
}
