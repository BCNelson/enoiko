//! Where the admin's per-plugin decisions are kept: permission grants,
//! the upgrade mode, limit overrides and settings values
//! (docs/plan/plugin-actions-and-permissions.md § Permissions, § Limits,
//! § Settings).
//!
//! The manager keeps a copy in memory for the admin view and for deciding
//! whether a plugin is active. The host-call service does NOT use that copy:
//! it reads `plugin.grants` on every `call`, so a revocation stops the next
//! call without waiting for any cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use serde_json::{Map, Value};

use super::limits::LimitValues;
use super::settings::SettingKind;
use crate::application::ports::plugin_ports::UpgradeMode;

/// One plugin's decisions: permission → granted.
pub type Decisions = HashMap<String, bool>;

/// Everything stored for one plugin.
#[derive(Debug, Clone, Default)]
pub struct StoredDecisions {
    pub decisions: Decisions,
    pub mode: Option<UpgradeMode>,
    pub limits: LimitValues,
    pub settings: Map<String, Value>,
}

#[async_trait]
pub trait DecisionStore: Send + Sync + 'static {
    /// Every plugin's decisions and mode.
    async fn load_all(&self) -> Result<HashMap<String, StoredDecisions>, String>;

    /// Record decisions for one plugin, all or none.
    async fn decide(
        &self,
        plugin_id: &str,
        decisions: &[(String, bool)],
        by: Option<Uuid>,
    ) -> Result<(), String>;

    /// Set (`Some`) or clear the plugin's upgrade mode.
    async fn set_mode(
        &self,
        plugin_id: &str,
        mode: Option<UpgradeMode>,
        by: Option<Uuid>,
    ) -> Result<(), String>;

    /// Set (`Some`) or clear limit overrides, all or none.
    async fn set_limits(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<u64>)],
        by: Option<Uuid>,
    ) -> Result<(), String>;

    /// Set (`Some`) or clear settings values, all or none. Values are
    /// already checked against the schema.
    async fn set_settings(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<Value>)],
        by: Option<Uuid>,
    ) -> Result<(), String>;

    /// Whether a `user` or `group` setting names something that exists.
    async fn subject_exists(&self, kind: SettingKind, id: Uuid) -> Result<bool, String>;

    /// Drop everything stored for the plugin.
    async fn forget(&self, plugin_id: &str) -> Result<(), String>;
}

/// Production: `plugin.grants` and `plugin.upgrade_modes`.
pub struct PgDecisionStore {
    pool: Arc<PgPool>,
}

impl PgDecisionStore {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> String {
    e.to_string()
}

#[async_trait]
impl crate::application::ports::plugin_ports::PluginGrantPort for PgDecisionStore {
    async fn is_granted(&self, plugin_id: &str, permission: &str) -> Result<bool, String> {
        let granted: Option<bool> = sqlx::query_scalar(
            "SELECT granted FROM plugin.grants WHERE plugin_id = $1 AND permission = $2",
        )
        .bind(plugin_id)
        .bind(permission)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db)?;
        Ok(granted == Some(true))
    }
}

#[async_trait]
impl DecisionStore for PgDecisionStore {
    async fn load_all(&self) -> Result<HashMap<String, StoredDecisions>, String> {
        let mut out: HashMap<String, StoredDecisions> = HashMap::new();
        for row in sqlx::query("SELECT plugin_id, permission, granted FROM plugin.grants")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(db)?
        {
            out.entry(row.get("plugin_id"))
                .or_default()
                .decisions
                .insert(row.get("permission"), row.get("granted"));
        }
        for row in sqlx::query("SELECT plugin_id, mode FROM plugin.upgrade_modes")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(db)?
        {
            let mode: String = row.get("mode");
            out.entry(row.get("plugin_id")).or_default().mode = UpgradeMode::parse(&mode);
        }
        for row in sqlx::query("SELECT plugin_id, key, value FROM plugin.limit_overrides")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(db)?
        {
            let v: i64 = row.get("value");
            out.entry(row.get("plugin_id"))
                .or_default()
                .limits
                .insert(row.get("key"), v.max(1) as u64);
        }
        for row in sqlx::query("SELECT plugin_id, key, value FROM plugin.settings")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(db)?
        {
            out.entry(row.get("plugin_id"))
                .or_default()
                .settings
                .insert(row.get("key"), row.get::<Value, _>("value"));
        }
        Ok(out)
    }

    async fn set_limits(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<u64>)],
        by: Option<Uuid>,
    ) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for (key, value) in changes {
            match value {
                Some(v) => sqlx::query(
                    "INSERT INTO plugin.limit_overrides (plugin_id, key, value, decided_by)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (plugin_id, key) DO UPDATE
                        SET value = EXCLUDED.value,
                            decided_by = EXCLUDED.decided_by,
                            decided_at = now()",
                )
                .bind(plugin_id)
                .bind(key)
                .bind(i64::try_from(*v).unwrap_or(i64::MAX))
                .bind(by),
                None => sqlx::query(
                    "DELETE FROM plugin.limit_overrides WHERE plugin_id = $1 AND key = $2",
                )
                .bind(plugin_id)
                .bind(key),
            }
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    async fn set_settings(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<Value>)],
        by: Option<Uuid>,
    ) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for (key, value) in changes {
            match value {
                Some(v) => sqlx::query(
                    "INSERT INTO plugin.settings (plugin_id, key, value, decided_by)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (plugin_id, key) DO UPDATE
                        SET value = EXCLUDED.value,
                            decided_by = EXCLUDED.decided_by,
                            decided_at = now()",
                )
                .bind(plugin_id)
                .bind(key)
                .bind(v)
                .bind(by),
                None => {
                    sqlx::query("DELETE FROM plugin.settings WHERE plugin_id = $1 AND key = $2")
                        .bind(plugin_id)
                        .bind(key)
                }
            }
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    async fn subject_exists(&self, kind: SettingKind, id: Uuid) -> Result<bool, String> {
        let sql = match kind {
            SettingKind::User => "SELECT EXISTS (SELECT 1 FROM auth.users WHERE id = $1)",
            SettingKind::Group => "SELECT EXISTS (SELECT 1 FROM auth.subject_groups WHERE id = $1)",
            _ => return Ok(true),
        };
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(db)
    }

    async fn decide(
        &self,
        plugin_id: &str,
        decisions: &[(String, bool)],
        by: Option<Uuid>,
    ) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for (permission, granted) in decisions {
            sqlx::query(
                "INSERT INTO plugin.grants (plugin_id, permission, granted, decided_by)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (plugin_id, permission) DO UPDATE
                    SET granted = EXCLUDED.granted,
                        decided_by = EXCLUDED.decided_by,
                        decided_at = now()",
            )
            .bind(plugin_id)
            .bind(permission)
            .bind(granted)
            .bind(by)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    async fn set_mode(
        &self,
        plugin_id: &str,
        mode: Option<UpgradeMode>,
        by: Option<Uuid>,
    ) -> Result<(), String> {
        match mode {
            Some(mode) => sqlx::query(
                "INSERT INTO plugin.upgrade_modes (plugin_id, mode, decided_by)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (plugin_id) DO UPDATE
                    SET mode = EXCLUDED.mode,
                        decided_by = EXCLUDED.decided_by,
                        decided_at = now()",
            )
            .bind(plugin_id)
            .bind(mode.as_str())
            .bind(by),
            None => {
                sqlx::query("DELETE FROM plugin.upgrade_modes WHERE plugin_id = $1").bind(plugin_id)
            }
        }
        .execute(self.pool.as_ref())
        .await
        .map(|_| ())
        .map_err(db)
    }

    async fn forget(&self, plugin_id: &str) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for sql in [
            "DELETE FROM plugin.grants WHERE plugin_id = $1",
            "DELETE FROM plugin.upgrade_modes WHERE plugin_id = $1",
            "DELETE FROM plugin.limit_overrides WHERE plugin_id = $1",
            "DELETE FROM plugin.settings WHERE plugin_id = $1",
        ] {
            sqlx::query(sql)
                .bind(plugin_id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }
}

/// Without a database: decisions last as long as the process. The manager
/// starts with it, so a manager nobody wired to Postgres still fails closed
/// after a restart (every decision undecided, so denied). Unit tests use it.
#[derive(Default)]
pub struct MemoryDecisionStore(Mutex<HashMap<String, StoredDecisions>>);

impl MemoryDecisionStore {
    fn with<R>(&self, f: impl FnOnce(&mut HashMap<String, StoredDecisions>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[async_trait]
impl DecisionStore for MemoryDecisionStore {
    async fn load_all(&self) -> Result<HashMap<String, StoredDecisions>, String> {
        Ok(self.with(|m| m.clone()))
    }

    async fn decide(
        &self,
        plugin_id: &str,
        decisions: &[(String, bool)],
        _by: Option<Uuid>,
    ) -> Result<(), String> {
        self.with(|m| {
            let entry = m.entry(plugin_id.to_string()).or_default();
            for (p, g) in decisions {
                entry.decisions.insert(p.clone(), *g);
            }
        });
        Ok(())
    }

    async fn set_mode(
        &self,
        plugin_id: &str,
        mode: Option<UpgradeMode>,
        _by: Option<Uuid>,
    ) -> Result<(), String> {
        self.with(|m| m.entry(plugin_id.to_string()).or_default().mode = mode);
        Ok(())
    }

    async fn set_limits(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<u64>)],
        _by: Option<Uuid>,
    ) -> Result<(), String> {
        self.with(|m| {
            let e = m.entry(plugin_id.to_string()).or_default();
            for (k, v) in changes {
                match v {
                    Some(v) => e.limits.insert(k.clone(), *v),
                    None => e.limits.remove(k),
                };
            }
        });
        Ok(())
    }

    async fn set_settings(
        &self,
        plugin_id: &str,
        changes: &[(String, Option<Value>)],
        _by: Option<Uuid>,
    ) -> Result<(), String> {
        self.with(|m| {
            let e = m.entry(plugin_id.to_string()).or_default();
            for (k, v) in changes {
                match v {
                    Some(v) => e.settings.insert(k.clone(), v.clone()),
                    None => e.settings.remove(k),
                };
            }
        });
        Ok(())
    }

    /// No directory to check against: anything well-formed exists.
    async fn subject_exists(&self, _kind: SettingKind, _id: Uuid) -> Result<bool, String> {
        Ok(true)
    }

    async fn forget(&self, plugin_id: &str) -> Result<(), String> {
        self.with(|m| m.remove(plugin_id));
        Ok(())
    }
}
