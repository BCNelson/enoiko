//! `security_rules_feed` scheduled job — fetch, verify and apply emergency
//! security rule bundles; plus the admin operations that change the active
//! set (overrides, air-gapped upload).
//!
//! ## Flow
//!
//! 1. At startup [`SecurityRulesFeedService::load_persisted`] re-verifies
//!    the last accepted bundle of each configured feed from
//!    `security.rule_bundles` and applies it, so a restart is protected
//!    before the first fetch completes.
//! 2. Every poll interval (default 5 min) each feed is fetched with
//!    `If-None-Match`; a new bundle goes through
//!    [`feed::check_candidate`] (signature → parse → feed name → serial →
//!    compile), is persisted, and the active set is rebuilt and swapped.
//! 3. Admin overrides and uploads go through the same rebuild.
//!
//! ## Failure posture
//!
//! A failed fetch or a refused bundle keeps the current set — rules never
//! vanish because Pages is down. Every refusal logs
//! `security_rule.bundle_rejected` with a stable `reason`. A run in which
//! any feed failed reports failure, never success: the scheduler's run
//! history must not say "fine" while a feed is stale.
//!
//! Persisting is best-effort relative to protection: a verified bundle is
//! applied in memory even if the database write fails, and the write is
//! retried on the next poll.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::security_rules_pg_repository::{
    SecurityRulesPgRepository, StoredOverride,
};
use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs, Mutates};
use crate::infrastructure::services::security_rules::SecurityRules;
use crate::infrastructure::services::security_rules::bundle::{Bundle, BundleError};
use crate::infrastructure::services::security_rules::engine::{
    ActiveRuleSet, OverrideState, RuleOverride, RuleReport, compile_bundle,
};
use crate::infrastructure::services::security_rules::feed::{
    Candidate, Current, Feed, FeedNotices, check_candidate,
};
use crate::infrastructure::services::security_rules::version::InstanceVersion;

/// Bundles are small: 64 rules × ≤8 KiB of expressions plus metadata.
const MAX_BUNDLE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 4 * 1024;
/// Request header carrying this build's `OXICLOUD_VERSION` to the feed.
pub const VERSION_HEADER: &str = "x-enoiko-version";
/// After this long without a successful check, the admin panel warns.
pub const STALE_AFTER: chrono::Duration = chrono::Duration::hours(24);

struct Accepted {
    bundle: Bundle,
    bytes: Vec<u8>,
    signature: Vec<u8>,
    etag: Option<String>,
    accepted_at: DateTime<Utc>,
    /// `false` if the database write failed; retried on the next poll.
    persisted: bool,
}

#[derive(Default, Clone, Serialize, utoipa::ToSchema)]
pub struct FeedHealth {
    pub last_success_at: Option<DateTime<Utc>>,
    /// Absent once a check succeeds again.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = FeedError)]
    pub last_error: Option<FeedError>,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct FeedError {
    pub reason: String,
    pub message: String,
    pub at: DateTime<Utc>,
}

#[derive(Default)]
struct State {
    accepted: HashMap<String, Accepted>,
    overrides: Vec<StoredOverride>,
    health: HashMap<String, FeedHealth>,
}

#[derive(Debug, thiserror::Error)]
pub enum SecurityRulesError {
    #[error("unknown feed {0:?}")]
    UnknownFeed(String),
    #[error("rule {0:?} is not in the current bundle for this feed")]
    UnknownRule(String),
    #[error("a reason is required")]
    ReasonRequired,
    #[error(transparent)]
    Rejected(#[from] BundleError),
    #[error("database error: {0}")]
    Database(String),
    #[error(transparent)]
    Denied(#[from] DomainError),
}

/// What the admin panel renders.
#[derive(Serialize, utoipa::ToSchema)]
pub struct SecurityRulesStatus {
    pub instance_version: String,
    pub upstream_disabled_by_operator: bool,
    pub upstream_has_no_key: bool,
    pub active_rule_count: usize,
    /// The release that retires every active rule, as on the dashboard
    /// (`ActiveRuleSet::upgrade_target`). Absent when none can be named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_to: Option<String>,
    pub feeds: Vec<FeedStatus>,
    pub overrides: Vec<StoredOverride>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FeedStatus {
    pub name: String,
    pub url: String,
    pub key_fingerprints: Vec<String>,
    pub serial: Option<u64>,
    pub issued_at: Option<String>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub stale: bool,
    #[serde(flatten)]
    pub health: FeedHealth,
    pub rules: Vec<RuleReport>,
}

pub struct SecurityRulesFeedService {
    rules: Arc<SecurityRules>,
    feeds: Vec<Feed>,
    notices: FeedNotices,
    repo: Option<SecurityRulesPgRepository>,
    http: reqwest::Client,
    version: InstanceVersion,
    poll_interval: Duration,
    state: Mutex<State>,
}

impl SecurityRulesFeedService {
    pub const JOB_NAME: &'static str = "security_rules_feed";

    pub fn new(
        rules: Arc<SecurityRules>,
        feeds: Vec<Feed>,
        notices: FeedNotices,
        repo: Option<SecurityRulesPgRepository>,
        poll_interval: Duration,
    ) -> Self {
        // The build version goes to the feed host on every request, in its
        // own header rather than folded into the User-Agent. A static host
        // (GitHub Pages) ignores it; it is there so a feed can later count
        // versions or serve a bundle generated for the caller's version.
        // A dynamic feed that varies on it must send
        // `Vary: X-Enoiko-Version`, or a CDN will serve one version's
        // bundle to all of them. This is the only thing an instance tells
        // the feed about itself.
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(v) = reqwest::header::HeaderValue::from_str(env!("OXICLOUD_VERSION")) {
            headers.insert(VERSION_HEADER, v);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent("Enoiko security-rules")
            .default_headers(headers)
            .build()
            .unwrap_or_default();
        Self {
            rules,
            feeds,
            notices,
            repo,
            http,
            version: InstanceVersion::current(),
            poll_interval,
            state: Mutex::new(State::default()),
        }
    }

    pub async fn register(self: Arc<Self>, registry: &JobRegistry) -> Arc<Self> {
        if !self.feeds.is_empty() {
            registry
                .register(self.clone(), Some(self.poll_interval), None)
                .await;
        }
        self
    }

    fn feed(&self, name: &str) -> Option<&Feed> {
        self.feeds.iter().find(|f| f.name == name)
    }

    fn overrides_for(overrides: &[StoredOverride], feed: &str) -> HashMap<String, RuleOverride> {
        overrides
            .iter()
            .filter(|o| o.feed == feed)
            .map(|o| {
                (
                    o.rule_id.clone(),
                    RuleOverride {
                        revision: o.revision,
                        state: o.state,
                    },
                )
            })
            .collect()
    }

    // ── Startup ──────────────────────────────────────────────────────────

    /// Re-verify and apply persisted bundles, then log the startup summary.
    pub async fn load_persisted(&self) {
        if self.notices.upstream_disabled_by_operator {
            tracing::warn!(
                target: "audit",
                event = "security_rule.upstream_disabled",
                "⚠️ upstream emergency security rules feed is DISABLED by configuration \
                 (OXICLOUD_SECURITY_RULES_UPSTREAM_ENABLED=false)"
            );
        }
        if self.notices.upstream_has_no_key {
            tracing::info!(
                "security rules: no upstream signing key is built in yet; the upstream feed is \
                 skipped (set OXICLOUD_SECURITY_RULES_UPSTREAM_PUBLIC_KEYS to enable it)"
            );
        }

        let mut st = self.state.lock().await;
        if let Some(repo) = &self.repo {
            match repo.load_overrides().await {
                Ok(o) => st.overrides = o,
                Err(e) => tracing::error!(error = %e, "security rules: failed to load overrides"),
            }
            match repo.load_bundles().await {
                Ok(rows) => {
                    for row in rows {
                        let Some(feed) = self.feed(&row.feed) else {
                            continue; // feed no longer configured
                        };
                        let ov = Self::overrides_for(&st.overrides, &feed.name);
                        match check_candidate(
                            feed,
                            None,
                            &row.bundle_json,
                            &row.signature,
                            &self.version,
                            &ov,
                        ) {
                            Ok(Candidate::New { bundle, .. }) => {
                                st.health
                                    .entry(feed.name.clone())
                                    .or_default()
                                    .last_success_at = Some(row.last_success_at);
                                st.accepted.insert(
                                    feed.name.clone(),
                                    Accepted {
                                        bundle: *bundle,
                                        bytes: row.bundle_json,
                                        signature: row.signature,
                                        etag: row.etag,
                                        accepted_at: row.fetched_at,
                                        persisted: true,
                                    },
                                );
                            }
                            Ok(Candidate::Unchanged) => {}
                            Err(e) => self.log_rejected(&mut st, &feed.name, "persisted", &e),
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "security rules: failed to load persisted bundles")
                }
            }
        }
        self.rebuild(&st);
        let set = self.rules.load();
        let ids: Vec<String> = set.rules().iter().map(|r| r.key.to_string()).collect();
        tracing::info!(
            target: "audit",
            event = "security_rule.startup",
            feeds = self.feeds.len(),
            active = set.len(),
            rules = ?ids,
            "security rules: {} feed(s), {} active rule(s)",
            self.feeds.len(),
            set.len()
        );
    }

    // ── Rebuild ──────────────────────────────────────────────────────────

    /// Recompile every accepted bundle with current overrides and swap the
    /// result in. Overrides can't trigger a whole-bundle refusal (the rule
    /// cap is counted before them; constant conditions don't depend on
    /// them), so a failure here means a bug — keep the old set and say so.
    fn rebuild(&self, st: &State) {
        let mut compiled = Vec::with_capacity(self.feeds.len());
        for feed in &self.feeds {
            let Some(acc) = st.accepted.get(&feed.name) else {
                continue;
            };
            let ov = Self::overrides_for(&st.overrides, &feed.name);
            match compile_bundle(&acc.bundle, &self.version, &ov) {
                Ok(c) => compiled.push(c),
                Err(e) => {
                    tracing::error!(
                        feed = %feed.name, error = %e,
                        "security rules: rebuild failed for an accepted bundle; keeping the previous set"
                    );
                    return;
                }
            }
        }
        for c in &compiled {
            metrics::gauge!("oxicloud_security_rules_active", "feed" => c.feed.clone())
                .set(c.rules.len() as f64);
        }
        self.rules.store(ActiveRuleSet::from_bundles(compiled));
    }

    // ── Polling ──────────────────────────────────────────────────────────

    /// Poll every feed once. `Err` lists the feeds that failed.
    pub async fn poll_all(&self) -> Result<u64, Vec<String>> {
        let mut applied = 0u64;
        let mut failed = Vec::new();
        for feed in &self.feeds {
            match self.poll_feed(feed).await {
                Ok(true) => applied += 1,
                Ok(false) => {}
                Err(msg) => failed.push(format!("{}: {msg}", feed.name)),
            }
        }
        if failed.is_empty() {
            Ok(applied)
        } else {
            Err(failed)
        }
    }

    /// `Ok(true)` if a new bundle was applied.
    async fn poll_feed(&self, feed: &Feed) -> Result<bool, String> {
        let etag = {
            let st = self.state.lock().await;
            st.accepted.get(&feed.name).and_then(|a| a.etag.clone())
        };
        let mut req = self.http.get(&feed.url);
        if let Some(etag) = &etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Err(self.fetch_failed(feed, format!("fetch: {e}")).await),
        };
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            self.mark_success(feed).await;
            return Ok(false);
        }
        if !resp.status().is_success() {
            let msg = format!("fetch: HTTP {}", resp.status());
            return Err(self.fetch_failed(feed, msg).await);
        }
        let new_etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = match read_capped(resp, MAX_BUNDLE_BYTES).await {
            Ok(b) => b,
            Err(e) => return Err(self.fetch_failed(feed, format!("bundle: {e}")).await),
        };
        let sig = match self.http.get(feed.signature_url()).send().await {
            Ok(r) if r.status().is_success() => read_capped(r, MAX_SIGNATURE_BYTES).await,
            Ok(r) => Err(format!("HTTP {}", r.status())),
            Err(e) => Err(e.to_string()),
        };
        let sig = match sig {
            Ok(s) => s,
            Err(e) => return Err(self.fetch_failed(feed, format!("signature: {e}")).await),
        };
        match self.apply(&feed.name, bytes, sig, new_etag, "feed").await {
            Ok(applied) => Ok(applied),
            Err(SecurityRulesError::Rejected(e)) => Err(format!("rejected ({}): {e}", e.reason())),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn fetch_failed(&self, feed: &Feed, message: String) -> String {
        tracing::warn!(
            target: "audit",
            event = "security_rule.feed_fetch_failed",
            feed = %feed.name,
            error = %message,
            "⚠️ security rules feed fetch failed; keeping the current rule set"
        );
        let mut st = self.state.lock().await;
        st.health.entry(feed.name.clone()).or_default().last_error = Some(FeedError {
            reason: "fetch_failed".into(),
            message: message.clone(),
            at: Utc::now(),
        });
        message
    }

    async fn mark_success(&self, feed: &Feed) {
        {
            let mut st = self.state.lock().await;
            let h = st.health.entry(feed.name.clone()).or_default();
            h.last_success_at = Some(Utc::now());
            h.last_error = None;
        }
        metrics::gauge!(
            "oxicloud_security_rule_feed_last_success_timestamp",
            "feed" => feed.name.clone()
        )
        .set(Utc::now().timestamp() as f64);
        if let Some(repo) = &self.repo
            && let Err(e) = repo.touch_success(&feed.name).await
        {
            tracing::warn!(feed = %feed.name, error = %e, "security rules: failed to record feed check");
        }
    }

    fn log_rejected(&self, st: &mut State, feed: &str, source: &str, e: &BundleError) {
        tracing::warn!(
            target: "audit",
            event = "security_rule.bundle_rejected",
            reason = e.reason(),
            feed = %feed,
            source = source,
            error = %e,
            "⚠️ security rules bundle rejected; keeping the current rule set"
        );
        st.health.entry(feed.to_string()).or_default().last_error = Some(FeedError {
            reason: e.reason().into(),
            message: e.to_string(),
            at: Utc::now(),
        });
    }

    /// The single entry point for new bundle bytes (poll or upload).
    /// Returns `Ok(true)` if the active set changed.
    async fn apply(
        &self,
        feed_name: &str,
        bytes: Vec<u8>,
        signature: Vec<u8>,
        etag: Option<String>,
        source: &str,
    ) -> Result<bool, SecurityRulesError> {
        let feed = self
            .feed(feed_name)
            .ok_or_else(|| SecurityRulesError::UnknownFeed(feed_name.to_string()))?;
        let mut st = self.state.lock().await;
        let ov = Self::overrides_for(&st.overrides, feed_name);
        let current = st.accepted.get(feed_name).map(|a| Current {
            serial: a.bundle.serial,
            bytes: &a.bytes,
        });
        let candidate = match check_candidate(feed, current, &bytes, &signature, &self.version, &ov)
        {
            Ok(c) => c,
            Err(e) => {
                self.log_rejected(&mut st, feed_name, source, &e);
                return Err(e.into());
            }
        };

        let bundle = match candidate {
            Candidate::Unchanged => {
                // Retry a persist that failed earlier.
                if let Some(acc) = st.accepted.get_mut(feed_name)
                    && !acc.persisted
                    && let Some(repo) = &self.repo
                    && repo
                        .store_bundle(
                            feed_name,
                            acc.bundle.serial,
                            &acc.bytes,
                            &acc.signature,
                            acc.etag.as_deref(),
                        )
                        .await
                        .is_ok()
                {
                    acc.persisted = true;
                }
                if let Some(acc) = st.accepted.get_mut(feed_name)
                    && etag.is_some()
                {
                    acc.etag = etag;
                }
                drop(st);
                self.mark_success(feed).await;
                return Ok(false);
            }
            Candidate::New { bundle, .. } => *bundle,
        };

        let persisted = match &self.repo {
            Some(repo) => match repo
                .store_bundle(
                    feed_name,
                    bundle.serial,
                    &bytes,
                    &signature,
                    etag.as_deref(),
                )
                .await
            {
                Ok(true) => true,
                Ok(false) => {
                    // A higher serial was stored concurrently (poll racing
                    // an upload). Still apply ours in memory — it verified —
                    // and the next poll converges on the higher one.
                    tracing::warn!(feed = %feed_name, "security rules: a newer bundle was stored concurrently");
                    true
                }
                Err(e) => {
                    tracing::error!(
                        feed = %feed_name, error = %e,
                        "security rules: failed to persist accepted bundle; applied in memory, will retry"
                    );
                    false
                }
            },
            None => false,
        };

        let serial = bundle.serial;
        let rule_count = bundle.rules.len();
        st.accepted.insert(
            feed_name.to_string(),
            Accepted {
                bundle,
                bytes,
                signature,
                etag,
                accepted_at: Utc::now(),
                persisted,
            },
        );
        {
            let h = st.health.entry(feed_name.to_string()).or_default();
            h.last_success_at = Some(Utc::now());
            h.last_error = None;
        }
        self.rebuild(&st);
        tracing::info!(
            target: "audit",
            event = "security_rule.bundle_applied",
            feed = %feed_name,
            serial = serial,
            rules = rule_count,
            active = self.rules.load().len(),
            source = source,
            "security rules bundle applied"
        );
        Ok(true)
    }

    // ── Admin operations ─────────────────────────────────────────────────
    //
    // Instance-wide settings. The `/api/admin` router gates on the admin
    // role; each method also requires an admin caller itself, so a future
    // second door (CLI, another route) can't skip the check.

    /// Air-gapped install: same checks as polling.
    pub async fn upload_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        feed_name: &str,
        bytes: Vec<u8>,
        signature: Vec<u8>,
    ) -> Result<bool, SecurityRulesError> {
        users.require_admin_caller(authorization, caller_id).await?;
        tracing::info!(
            target: "audit",
            event = "security_rule.bundle_uploaded",
            caller_id = %caller_id,
            feed = %feed_name,
            "👮🏻‍♂️ security rules bundle uploaded by admin"
        );
        self.apply(feed_name, bytes, signature, None, "upload")
            .await
    }

    /// Disable a rule, or force it to log-only. Tied to the rule's current
    /// revision.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_override_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        feed_name: &str,
        rule_id: &str,
        state: OverrideState,
        reason: &str,
    ) -> Result<(), SecurityRulesError> {
        users.require_admin_caller(authorization, caller_id).await?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(SecurityRulesError::ReasonRequired);
        }
        self.feed(feed_name)
            .ok_or_else(|| SecurityRulesError::UnknownFeed(feed_name.to_string()))?;
        let mut st = self.state.lock().await;
        let revision = st
            .accepted
            .get(feed_name)
            .and_then(|a| a.bundle.rules.iter().find(|r| r.id == rule_id))
            .map(|r| r.revision)
            .ok_or_else(|| SecurityRulesError::UnknownRule(rule_id.to_string()))?;
        if let Some(repo) = &self.repo {
            repo.upsert_override(feed_name, rule_id, revision, state, reason, caller_id)
                .await
                .map_err(|e| SecurityRulesError::Database(e.to_string()))?;
        }
        st.overrides
            .retain(|o| !(o.feed == feed_name && o.rule_id == rule_id));
        st.overrides.push(StoredOverride {
            feed: feed_name.to_string(),
            rule_id: rule_id.to_string(),
            revision,
            state,
            reason: reason.to_string(),
            set_by: caller_id,
            set_at: Utc::now(),
        });
        self.rebuild(&st);
        tracing::info!(
            target: "audit",
            event = "security_rule.override_changed",
            caller_id = %caller_id,
            feed = %feed_name,
            rule_id = %rule_id,
            revision = revision,
            state = ?state,
            reason = %reason,
            "👮🏻‍♂️ emergency security rule override set"
        );
        Ok(())
    }

    /// Re-enable a rule. Returns whether an override existed.
    pub async fn clear_override_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        feed_name: &str,
        rule_id: &str,
    ) -> Result<bool, SecurityRulesError> {
        users.require_admin_caller(authorization, caller_id).await?;
        self.feed(feed_name)
            .ok_or_else(|| SecurityRulesError::UnknownFeed(feed_name.to_string()))?;
        let mut st = self.state.lock().await;
        if let Some(repo) = &self.repo {
            repo.delete_override(feed_name, rule_id)
                .await
                .map_err(|e| SecurityRulesError::Database(e.to_string()))?;
        }
        let before = st.overrides.len();
        st.overrides
            .retain(|o| !(o.feed == feed_name && o.rule_id == rule_id));
        let existed = st.overrides.len() != before;
        self.rebuild(&st);
        tracing::info!(
            target: "audit",
            event = "security_rule.override_changed",
            caller_id = %caller_id,
            feed = %feed_name,
            rule_id = %rule_id,
            state = "cleared",
            existed = existed,
            "👮🏻‍♂️ emergency security rule override cleared"
        );
        Ok(existed)
    }

    pub async fn status_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
    ) -> Result<SecurityRulesStatus, SecurityRulesError> {
        users.require_admin_caller(authorization, caller_id).await?;
        Ok(self.status().await)
    }

    async fn status(&self) -> SecurityRulesStatus {
        let st = self.state.lock().await;
        let set = self.rules.load();
        let now = Utc::now();
        let feeds = self
            .feeds
            .iter()
            .map(|f| {
                let acc = st.accepted.get(&f.name);
                let health = st.health.get(&f.name).cloned().unwrap_or_default();
                let stale = health.last_success_at.is_none_or(|t| now - t > STALE_AFTER);
                let rules = set
                    .feeds
                    .iter()
                    .find(|(name, _, _)| *name == f.name)
                    .map(|(_, _, reports)| reports.clone())
                    .unwrap_or_default();
                FeedStatus {
                    name: f.name.clone(),
                    url: f.url.clone(),
                    key_fingerprints: f.keys.fingerprints().to_vec(),
                    serial: acc.map(|a| a.bundle.serial),
                    issued_at: acc.map(|a| a.bundle.issued_at.clone()),
                    accepted_at: acc.map(|a| a.accepted_at),
                    stale,
                    health,
                    rules,
                }
            })
            .collect();
        SecurityRulesStatus {
            instance_version: self.version.as_display(),
            upstream_disabled_by_operator: self.notices.upstream_disabled_by_operator,
            upstream_has_no_key: self.notices.upstream_has_no_key,
            active_rule_count: set.len(),
            upgrade_to: set.upgrade_target(),
            feeds,
            overrides: st.overrides.clone(),
        }
    }
}

async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|n| n > cap as u64) {
        return Err(format!("larger than {cap} bytes"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > cap {
            return Err(format!("larger than {cap} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[async_trait]
impl JobHandler for SecurityRulesFeedService {
    fn name(&self) -> &str {
        Self::JOB_NAME
    }

    fn locks(&self, _args: &JobRunArgs) -> &'static [crate::infrastructure::scheduler::JobLock] {
        // Only `security.*` rows and the in-memory rule set: no blob bytes,
        // no backend writes, nothing another job's run could tear.
        &[]
    }

    fn description(&self) -> &'static str {
        "Fetches signed emergency security rule bundles from each configured feed, verifies \
         them, and applies the rules that affect this Enoiko version. A failed fetch or a \
         refused bundle keeps the current rules."
    }

    fn mutates(&self) -> Mutates {
        // Writes `security.rule_bundles` and swaps the live rule set.
        Mutates::Always
    }

    async fn run(&self, _args: &JobRunArgs) -> JobOutcome {
        match self.poll_all().await {
            Ok(applied) => JobOutcome::ok_with(
                applied,
                serde_json::json!({ "applied": applied, "active": self.rules.load().len() }),
            ),
            Err(failed) => JobOutcome::err(format!("security_rules_feed: {}", failed.join("; "))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::config::{SecurityRulesConfig, SecurityRulesFeedConfig};
    use crate::infrastructure::services::security_rules::feed::resolve_feeds;
    use crate::infrastructure::services::security_rules::signature::test_keys::*;
    use axum::{Router, extract::State as AxState, http::HeaderMap, routing::get};
    use std::sync::Mutex as StdMutex;

    type Seen = Arc<StdMutex<Vec<(String, HeaderMap)>>>;

    /// Serves `bundle.json` + `.sig` on loopback and records each request's
    /// path and headers.
    async fn spawn_feed(bundle: Vec<u8>, sig: Vec<u8>) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let app = Router::new()
            .route(
                "/bundle.json",
                get(
                    |AxState((s, b)): AxState<(Seen, Vec<u8>)>, h: HeaderMap| async move {
                        s.lock().unwrap().push(("/bundle.json".into(), h));
                        b
                    },
                ),
            )
            .with_state((seen.clone(), bundle))
            .merge(
                Router::new()
                    .route(
                        "/bundle.json.sig",
                        get(
                            |AxState((s, b)): AxState<(Seen, Vec<u8>)>, h: HeaderMap| async move {
                                s.lock().unwrap().push(("/bundle.json.sig".into(), h));
                                b
                            },
                        ),
                    )
                    .with_state((seen.clone(), sig)),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            format!("http://127.0.0.1:{}/bundle.json", addr.port()),
            seen,
        )
    }

    /// Pins the version header on the feed fetch: both requests (bundle and
    /// signature) carry `X-Enoiko-Version`, and the User-Agent no longer
    /// duplicates it. A dynamic feed keyed on the header, or version metrics
    /// on the host, would silently get nothing if a refactor of the client
    /// dropped `default_headers`. Lives here because only a real HTTP round
    /// trip shows what goes on the wire.
    #[tokio::test]
    async fn feed_requests_carry_the_version_header() {
        let key = signing_key(3);
        let bundle = serde_json::to_vec(&serde_json::json!({
            "format": 1, "feed": "local", "serial": 1,
            "issued_at": "2026-11-27T00:00:00Z",
            "rules": [{
                "id": "OXI-2026-001", "revision": 1, "title": "t",
                "affects": ">=0.0.1, <99999.0.0", "mode": "block",
                "inputs": ["method"], "when": "request.method == \"MOVE\"",
            }],
        }))
        .unwrap();
        let sig = sign_der(&key, &bundle);
        let (url, seen) = spawn_feed(bundle, sig).await;

        let cfg = SecurityRulesConfig {
            extra_feeds: vec![SecurityRulesFeedConfig {
                name: "local".into(),
                url,
                public_keys: vec![public_b64(&key)],
            }],
            ..Default::default()
        };
        let (feeds, notices) = resolve_feeds(&cfg).unwrap();
        let rules = Arc::new(SecurityRules::new());
        let svc = SecurityRulesFeedService::new(
            rules.clone(),
            feeds,
            notices,
            None,
            Duration::from_secs(300),
        );

        assert_eq!(svc.poll_all().await, Ok(1));
        assert_eq!(rules.load().len(), 1, "the fetched rule is active");

        let seen = seen.lock().unwrap();
        let paths: Vec<&str> = seen.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, ["/bundle.json", "/bundle.json.sig"]);
        for (path, h) in seen.iter() {
            assert_eq!(
                h.get(VERSION_HEADER).and_then(|v| v.to_str().ok()),
                Some(env!("OXICLOUD_VERSION")),
                "{path} is missing {VERSION_HEADER}"
            );
            let ua = h
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                !ua.contains(env!("OXICLOUD_VERSION")),
                "{path}: version leaked into UA"
            );
        }
    }
}
