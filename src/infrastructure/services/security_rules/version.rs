//! Matching this build's version against a rule's `affects` range.
//!
//! Only a clean `X.Y.Z` (optionally `v`-prefixed) release version is
//! matched precisely. Anything else — a `git describe` string such as
//! `v0.5.1-12-gabc123-dirty`, a bare hash, a pre-release, the build
//! fallback — is treated as inside every range. That fails safe: an
//! unknown build gets every rule, and a developer can turn rules off
//! locally.
//!
//! Pre-releases are deliberately "unknown": `git describe` output parses
//! as a semver pre-release (`0.5.1-12-gabc123`), and the `semver` crate's
//! matching rules exclude pre-releases from most ranges, which would make
//! a dev build silently skip rules.

use semver::{Version, VersionReq};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceVersion {
    Release(Version),
    /// Unparseable or non-release build — affected by every rule.
    Unknown(String),
}

impl InstanceVersion {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let candidate = trimmed.strip_prefix('v').unwrap_or(trimmed);
        match Version::parse(candidate) {
            Ok(v) if v.pre.is_empty() && v.build.is_empty() => InstanceVersion::Release(v),
            _ => InstanceVersion::Unknown(raw.to_string()),
        }
    }

    /// This build, from `build.rs`.
    pub fn current() -> Self {
        Self::parse(env!("OXICLOUD_VERSION"))
    }

    pub fn is_affected(&self, range: &VersionReq) -> bool {
        match self {
            InstanceVersion::Release(v) => range.matches(v),
            InstanceVersion::Unknown(_) => true,
        }
    }

    pub fn as_display(&self) -> String {
        match self {
            InstanceVersion::Release(v) => v.to_string(),
            InstanceVersion::Unknown(s) => s.clone(),
        }
    }
}

/// Parse an `affects` string such as `">=0.4.0, <0.5.3"`.
pub fn parse_affects(raw: &str) -> Result<VersionReq, String> {
    let req = VersionReq::parse(raw).map_err(|e| format!("invalid `affects` {raw:?}: {e}"))?;
    if req.comparators.is_empty() {
        // `*` would make a rule apply forever; `affects` is what retires
        // rules, so an unbounded range is a bundle bug.
        return Err(format!("`affects` {raw:?} is unbounded"));
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_versions_match_precisely() {
        let r = parse_affects(">=0.4.0, <0.5.3").unwrap();
        assert!(InstanceVersion::parse("0.4.0").is_affected(&r));
        assert!(InstanceVersion::parse("v0.5.2").is_affected(&r));
        // Upgrading past the fixed version retires the rule.
        assert!(!InstanceVersion::parse("0.5.3").is_affected(&r));
        assert!(!InstanceVersion::parse("0.3.9").is_affected(&r));
    }

    #[test]
    fn unknown_builds_are_affected_by_everything() {
        let r = parse_affects(">=0.4.0, <0.5.3").unwrap();
        for raw in [
            "v0.9.1-12-gabc123-dirty",
            "abc1234",
            "0.0.0-unknown",
            "1.0.0-rc.1",
            "",
        ] {
            let v = InstanceVersion::parse(raw);
            assert!(matches!(v, InstanceVersion::Unknown(_)), "{raw}");
            assert!(v.is_affected(&r), "{raw}");
        }
    }

    #[test]
    fn rejects_unbounded_and_malformed_ranges() {
        assert!(parse_affects("*").is_err());
        assert!(parse_affects("not a range").is_err());
    }
}
