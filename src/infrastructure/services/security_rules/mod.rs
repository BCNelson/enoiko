//! Emergency security rules — signed, version-scoped request filters.
//!
//! The security team publishes a small signed bundle of rules, each tied to
//! a CVE/GHSA and to the range of Enoiko versions it affects. Instances
//! pull it in the background, keep only the rules that apply to their own
//! version, compile them, and swap the result into an [`ArcSwap`] the
//! request middleware reads. An active rule means the instance is in a
//! degraded state that an upgrade fixes; in normal operation the set is
//! empty and the middleware costs one atomic load and one length check.
//!
//! This module is the
//! pure part — no I/O, no database, no network:
//!
//! - [`bundle`] — wire types and structural validation;
//! - [`signature`] — detached P-256 ECDSA verification over the exact bytes;
//! - [`version`] — `affects` range matching against this build's version;
//! - [`request`] — the normalised request view rules evaluate against;
//! - [`engine`] — compile (with limits) and evaluate.
//!
//! The middleware lives in `interfaces::middleware::security_rules`; the
//! feed job and persistence sit next to this module.
//!
//! ## Phase
//!
//! v1: `pre_auth` rules over `method`, `path`, `query`, `headers` and
//! `client_ip`. Rules that declare `body` or `caller`, or the `post_auth`
//! phase, are dropped at load with a loud report — they need the v1.1/v2
//! engine, and evaluating them without their inputs would be wrong.

pub mod bundle;
pub mod engine;
pub mod feed;
pub mod request;
pub mod signature;
pub mod version;

use std::sync::Arc;

use arc_swap::ArcSwap;

pub use engine::{ActiveRuleSet, CompiledRule, Evaluation, RuleKey};

/// Holder for the active rule set. Always present in `AppState`; an empty
/// set is the normal state.
pub struct SecurityRules {
    active: ArcSwap<ActiveRuleSet>,
}

impl SecurityRules {
    pub fn new() -> Self {
        Self {
            active: ArcSwap::from_pointee(ActiveRuleSet::empty()),
        }
    }

    /// The hot-path read: one atomic load.
    #[inline]
    pub fn load(&self) -> arc_swap::Guard<Arc<ActiveRuleSet>> {
        self.active.load()
    }

    /// Replace the whole active set. Called by the feed job and the admin
    /// override path after a successful rebuild; never on a failed one.
    pub fn store(&self, set: ActiveRuleSet) {
        self.active.store(Arc::new(set));
    }
}

impl Default for SecurityRules {
    fn default() -> Self {
        Self::new()
    }
}
