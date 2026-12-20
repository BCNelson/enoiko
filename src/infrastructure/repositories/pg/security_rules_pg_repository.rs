//! Persistence for emergency security rules: the last accepted bundle per
//! feed and admin overrides. Schema: `migrations/20261127000000_security_rules.sql`.
//!
//! Concrete (no port trait): the only consumer is the feed service in the
//! same layer, and the decisions worth unit-testing live in pure code
//! (`security_rules::feed::check_candidate`), not here.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::infrastructure::services::security_rules::engine::OverrideState;

#[derive(Debug, Clone)]
pub struct StoredBundle {
    pub feed: String,
    pub serial: u64,
    pub bundle_json: Vec<u8>,
    pub signature: Vec<u8>,
    pub etag: Option<String>,
    pub fetched_at: DateTime<Utc>,
    pub last_success_at: DateTime<Utc>,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct StoredOverride {
    pub feed: String,
    pub rule_id: String,
    pub revision: u32,
    pub state: OverrideState,
    pub reason: String,
    pub set_by: Uuid,
    pub set_at: DateTime<Utc>,
}

pub struct SecurityRulesPgRepository {
    pool: Arc<PgPool>,
}

impl SecurityRulesPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    pub async fn load_bundles(&self) -> Result<Vec<StoredBundle>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT feed, serial, bundle_json, signature, etag, fetched_at, last_success_at
               FROM security.rule_bundles",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StoredBundle {
                    feed: r.try_get("feed")?,
                    serial: u64::try_from(r.try_get::<i64, _>("serial")?).unwrap_or(0),
                    bundle_json: r.try_get("bundle_json")?,
                    signature: r.try_get("signature")?,
                    etag: r.try_get("etag")?,
                    fetched_at: r.try_get("fetched_at")?,
                    last_success_at: r.try_get("last_success_at")?,
                })
            })
            .collect()
    }

    /// Store a newly accepted bundle. The `WHERE` on the conflict branch is
    /// a second guard on serial monotonicity: even if two writers race (a
    /// poll and an admin upload), the lower serial can never overwrite the
    /// higher one. Returns `false` if the row was not written for that reason.
    pub async fn store_bundle(
        &self,
        feed: &str,
        serial: u64,
        bundle_json: &[u8],
        signature: &[u8],
        etag: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let serial = i64::try_from(serial).unwrap_or(i64::MAX);
        let res = sqlx::query(
            "INSERT INTO security.rule_bundles
                    (feed, serial, bundle_json, signature, etag, fetched_at, last_success_at)
             VALUES ($1, $2, $3, $4, $5, now(), now())
             ON CONFLICT (feed) DO UPDATE
                SET serial = EXCLUDED.serial,
                    bundle_json = EXCLUDED.bundle_json,
                    signature = EXCLUDED.signature,
                    etag = EXCLUDED.etag,
                    fetched_at = now(),
                    last_success_at = now()
              WHERE security.rule_bundles.serial < EXCLUDED.serial",
        )
        .bind(feed)
        .bind(serial)
        .bind(bundle_json)
        .bind(signature)
        .bind(etag)
        .execute(self.pool.as_ref())
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// A check that found nothing new (304, or the same serial again).
    pub async fn touch_success(&self, feed: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE security.rule_bundles SET last_success_at = now() WHERE feed = $1")
            .bind(feed)
            .execute(self.pool.as_ref())
            .await?;
        Ok(())
    }

    pub async fn load_overrides(&self) -> Result<Vec<StoredOverride>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT feed, rule_id, revision, state, reason, set_by, set_at
               FROM security.rule_overrides",
        )
        .fetch_all(self.pool.as_ref())
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let state = match r.try_get::<String, _>("state")?.as_str() {
                "disabled" => OverrideState::Disabled,
                "log" => OverrideState::Log,
                // The CHECK constraint makes this unreachable; skip rather
                // than guess, and say so.
                other => {
                    tracing::error!(state = other, "security.rule_overrides has unknown state");
                    continue;
                }
            };
            out.push(StoredOverride {
                feed: r.try_get("feed")?,
                rule_id: r.try_get("rule_id")?,
                revision: u32::try_from(r.try_get::<i32, _>("revision")?).unwrap_or(0),
                state,
                reason: r.try_get("reason")?,
                set_by: r.try_get("set_by")?,
                set_at: r.try_get("set_at")?,
            });
        }
        Ok(out)
    }

    pub async fn upsert_override(
        &self,
        feed: &str,
        rule_id: &str,
        revision: u32,
        state: OverrideState,
        reason: &str,
        set_by: Uuid,
    ) -> Result<(), sqlx::Error> {
        let state = match state {
            OverrideState::Disabled => "disabled",
            OverrideState::Log => "log",
        };
        sqlx::query(
            "INSERT INTO security.rule_overrides (feed, rule_id, revision, state, reason, set_by, set_at)
             VALUES ($1, $2, $3, $4, $5, $6, now())
             ON CONFLICT (feed, rule_id) DO UPDATE
                SET revision = EXCLUDED.revision, state = EXCLUDED.state,
                    reason = EXCLUDED.reason, set_by = EXCLUDED.set_by, set_at = now()",
        )
        .bind(feed)
        .bind(rule_id)
        .bind(i32::try_from(revision).unwrap_or(i32::MAX))
        .bind(state)
        .bind(reason)
        .bind(set_by)
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    /// Returns whether an override existed.
    pub async fn delete_override(&self, feed: &str, rule_id: &str) -> Result<bool, sqlx::Error> {
        let res =
            sqlx::query("DELETE FROM security.rule_overrides WHERE feed = $1 AND rule_id = $2")
                .bind(feed)
                .bind(rule_id)
                .execute(self.pool.as_ref())
                .await?;
        Ok(res.rows_affected() > 0)
    }
}
