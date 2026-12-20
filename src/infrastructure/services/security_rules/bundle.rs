//! Bundle wire format (`format: 1`) and structural validation.
//!
//! A bundle is a complete snapshot of one feed's rules; there are no
//! deltas. Validation here is structural only (shape, lengths, ids);
//! version filtering and CEL compilation happen in [`super::engine`].

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// The only bundle format this build understands.
pub const BUNDLE_FORMAT: u32 = 1;

/// Hard cap on rules that may be active from one bundle after version
/// filtering. More than this means something is wrong upstream (or the
/// signing key is compromised and someone is trying to flood the engine).
pub const MAX_ACTIVE_RULES: usize = 64;

/// Upper bound on any single CEL expression (`when` or `pre`), in bytes.
pub const MAX_EXPRESSION_BYTES: usize = 4096;

/// Upper bound on a rule id. GHSA ids are 19 chars; leave headroom.
const MAX_ID_LEN: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bundle {
    pub format: u32,
    pub feed: String,
    pub serial: u64,
    pub issued_at: String,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub revision: u32,
    pub title: String,
    /// CVE / GHSA / CWE / advisory links. Free-form: shown to admins only.
    #[serde(default)]
    pub references: Vec<serde_json::Value>,
    pub affects: String,
    pub mode: RuleMode,
    pub inputs: Vec<RuleInput>,
    #[serde(default)]
    pub phase: RulePhase,
    pub when: String,
    #[serde(default)]
    pub pre: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleMode {
    Block,
    Log,
}

impl RuleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleMode::Block => "block",
            RuleMode::Log => "log",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleInput {
    Method,
    Path,
    Query,
    Headers,
    ClientIp,
    /// v1.1 — not evaluated by this build.
    Body,
    /// v2 — not evaluated by this build.
    Caller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulePhase {
    #[default]
    PreAuth,
    /// v2 — not evaluated by this build.
    PostAuth,
}

/// Why a bundle was refused. `as_str` is the stable `reason` key on the
/// `security_rule.bundle_rejected` log event — never reword.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("bundle is not valid JSON for format {BUNDLE_FORMAT}: {0}")]
    Parse(String),
    #[error("unsupported bundle format {0}")]
    UnsupportedFormat(u32),
    #[error("signature does not verify against any trusted key")]
    BadSignature,
    #[error("bundle is for feed {got:?}, expected {expected:?}")]
    FeedMismatch { expected: String, got: String },
    #[error("bundle serial {got} is lower than accepted serial {accepted}")]
    SerialRegression { accepted: u64, got: u64 },
    #[error("invalid rule: {0}")]
    InvalidRule(String),
    #[error("{0} rules would be active; the limit is {MAX_ACTIVE_RULES}")]
    TooManyRules(usize),
    #[error("rule {0} has a constant condition")]
    ConstantRule(String),
}

impl BundleError {
    pub fn reason(&self) -> &'static str {
        match self {
            BundleError::Parse(_) => "parse_error",
            BundleError::UnsupportedFormat(_) => "unsupported_format",
            BundleError::BadSignature => "bad_signature",
            BundleError::FeedMismatch { .. } => "feed_mismatch",
            BundleError::SerialRegression { .. } => "serial_regression",
            BundleError::InvalidRule(_) => "invalid_rule",
            BundleError::TooManyRules(_) => "too_many_rules",
            BundleError::ConstantRule(_) => "constant_rule",
        }
    }
}

impl Bundle {
    /// Parse and structurally validate. Call only on bytes whose signature
    /// has already been verified — parsing attacker-controlled JSON is
    /// cheap, but there is no reason to.
    pub fn parse(bytes: &[u8]) -> Result<Self, BundleError> {
        // Peek at `format` first so a future format gets a precise reason
        // instead of a confusing field error.
        #[derive(Deserialize)]
        struct FormatOnly {
            format: u32,
        }
        let peek: FormatOnly =
            serde_json::from_slice(bytes).map_err(|e| BundleError::Parse(e.to_string()))?;
        if peek.format != BUNDLE_FORMAT {
            return Err(BundleError::UnsupportedFormat(peek.format));
        }
        let bundle: Bundle =
            serde_json::from_slice(bytes).map_err(|e| BundleError::Parse(e.to_string()))?;
        bundle.validate()?;
        Ok(bundle)
    }

    fn validate(&self) -> Result<(), BundleError> {
        if !is_valid_id(&self.feed) {
            return Err(BundleError::Parse(format!(
                "invalid feed name {:?}",
                self.feed
            )));
        }
        let mut seen = HashSet::new();
        for rule in &self.rules {
            if !is_valid_id(&rule.id) {
                return Err(BundleError::InvalidRule(format!(
                    "invalid id {:?}",
                    rule.id
                )));
            }
            if !seen.insert(rule.id.as_str()) {
                return Err(BundleError::InvalidRule(format!(
                    "duplicate id {}",
                    rule.id
                )));
            }
            for (name, expr) in [("when", Some(&rule.when)), ("pre", rule.pre.as_ref())] {
                if let Some(expr) = expr
                    && expr.len() > MAX_EXPRESSION_BYTES
                {
                    return Err(BundleError::InvalidRule(format!(
                        "{}: `{name}` is {} bytes; the limit is {MAX_EXPRESSION_BYTES}",
                        rule.id,
                        expr.len()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Ids and feed names end up in log fields, metric labels and the 403
/// body, so keep them to a boring charset.
pub fn is_valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle_json(rules: &str) -> String {
        format!(
            r#"{{"format":1,"feed":"enoiko-upstream","serial":3,
                "issued_at":"2026-11-27T21:00:00Z","rules":[{rules}]}}"#
        )
    }

    const RULE: &str = r#"{"id":"GHSA-xxxx-yyyy-zzzz","revision":2,"title":"t",
        "references":["CVE-2026-1"],"affects":">=0.4.0, <0.5.3","mode":"block",
        "inputs":["method","path"],"phase":"pre_auth",
        "when":"request.method == \"MOVE\"","pre":null}"#;

    #[test]
    fn parses_spec_example_and_empty_bundle() {
        let b = Bundle::parse(bundle_json(RULE).as_bytes()).unwrap();
        assert_eq!(b.rules.len(), 1);
        assert_eq!(b.rules[0].mode, RuleMode::Block);
        assert_eq!(b.rules[0].phase, RulePhase::PreAuth);
        // An empty rule list is the normal state.
        assert!(
            Bundle::parse(bundle_json("").as_bytes())
                .unwrap()
                .rules
                .is_empty()
        );
    }

    #[test]
    fn rejects_future_format_with_precise_reason() {
        let raw = r#"{"format":2,"anything":"else"}"#;
        let err = Bundle::parse(raw.as_bytes()).unwrap_err();
        assert_eq!(err.reason(), "unsupported_format");
    }

    #[test]
    fn rejects_unknown_input_and_mode() {
        let r = RULE.replace(r#""method","path""#, r#""method","cookies""#);
        assert_eq!(
            Bundle::parse(bundle_json(&r).as_bytes())
                .unwrap_err()
                .reason(),
            "parse_error"
        );
        let r = RULE.replace(r#""mode":"block""#, r#""mode":"drop""#);
        assert_eq!(
            Bundle::parse(bundle_json(&r).as_bytes())
                .unwrap_err()
                .reason(),
            "parse_error"
        );
    }

    #[test]
    fn rejects_duplicate_ids_bad_ids_and_long_expressions() {
        let dup = format!("{RULE},{RULE}");
        assert_eq!(
            Bundle::parse(bundle_json(&dup).as_bytes())
                .unwrap_err()
                .reason(),
            "invalid_rule"
        );
        let bad = RULE.replace("GHSA-xxxx-yyyy-zzzz", "../etc");
        assert_eq!(
            Bundle::parse(bundle_json(&bad).as_bytes())
                .unwrap_err()
                .reason(),
            "invalid_rule"
        );
        let long = RULE.replace(
            r#"request.method == \"MOVE\""#,
            &format!(
                r#"request.method == \"{}\""#,
                "A".repeat(MAX_EXPRESSION_BYTES)
            ),
        );
        assert_eq!(
            Bundle::parse(bundle_json(&long).as_bytes())
                .unwrap_err()
                .reason(),
            "invalid_rule"
        );
    }
}
