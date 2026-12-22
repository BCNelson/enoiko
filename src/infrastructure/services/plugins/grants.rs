//! Where the admin's permission decisions and per-plugin upgrade modes are
//! kept (docs/plan/plugin-actions-and-permissions.md § Permissions).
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

use crate::application::ports::plugin_ports::UpgradeMode;

/// One plugin's decisions: permission → granted.
pub type Decisions = HashMap<String, bool>;

/// Everything stored for one plugin.
#[derive(Debug, Clone, Default)]
pub struct StoredGrants {
    pub decisions: Decisions,
    pub mode: Option<UpgradeMode>,
}

#[async_trait]
pub trait GrantStore: Send + Sync + 'static {
    /// Every plugin's decisions and mode.
    async fn load_all(&self) -> Result<HashMap<String, StoredGrants>, String>;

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

    /// Drop everything stored for the plugin.
    async fn forget(&self, plugin_id: &str) -> Result<(), String>;
}

/// Production: `plugin.grants` and `plugin.upgrade_modes`.
pub struct PgGrantStore {
    pool: Arc<PgPool>,
}

impl PgGrantStore {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> String {
    e.to_string()
}

#[async_trait]
impl GrantStore for PgGrantStore {
    async fn load_all(&self) -> Result<HashMap<String, StoredGrants>, String> {
        let mut out: HashMap<String, StoredGrants> = HashMap::new();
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
        Ok(out)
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
pub struct MemoryGrantStore(Mutex<HashMap<String, StoredGrants>>);

impl MemoryGrantStore {
    fn with<R>(&self, f: impl FnOnce(&mut HashMap<String, StoredGrants>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[async_trait]
impl GrantStore for MemoryGrantStore {
    async fn load_all(&self) -> Result<HashMap<String, StoredGrants>, String> {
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

    async fn forget(&self, plugin_id: &str) -> Result<(), String> {
        self.with(|m| m.remove(plugin_id));
        Ok(())
    }
}
