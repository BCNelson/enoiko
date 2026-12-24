//! `auth.principals` in Postgres. See `application/ports/principal_ports.rs`.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::ports::plugin_ports::plugin_actor_id;
use crate::application::ports::principal_ports::{PluginPrincipal, Principal, PrincipalRegistry};
use crate::domain::errors::DomainError;

pub struct PrincipalPgRepository {
    pool: Arc<PgPool>,
}

impl PrincipalPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }
}

fn db(op: &str, e: sqlx::Error) -> DomainError {
    DomainError::internal_error("Principals", format!("{op}: {e}"))
}

/// Run a plugin-row upsert, again if a concurrent one won the race.
///
/// The row has two unique indexes (`id`, `plugin_id`) and `ON CONFLICT`
/// arbitrates only one. Two writers of the same plugin inserting at once
/// (parallel tests did; two installs could) see no conflict on `id` yet,
/// and the loser fails on `principals_plugin_id_key` instead. The row is
/// the same row, derived from the plugin id, so once the winner commits a
/// retry takes the `ON CONFLICT` arm. Bounded: anything else is real.
async fn upsert_plugin_row<'q>(
    pool: &PgPool,
    op: &str,
    query: impl Fn() -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<(), DomainError> {
    let mut attempt = 0;
    loop {
        match query().execute(pool).await {
            Ok(_) => return Ok(()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() && attempt < 3 => {
                attempt += 1;
            }
            Err(e) => return Err(db(op, e)),
        }
    }
}

#[async_trait]
impl PrincipalRegistry for PrincipalPgRepository {
    async fn register_plugin(&self, plugin_id: &str, name: &str) -> Result<Uuid, DomainError> {
        let id = plugin_actor_id(plugin_id);
        // `kind = 'plugin'` in the conflict arm: the actor id is namespaced
        // away from user ids, but if a collision ever happened this updates
        // nothing rather than turning a user's row into a plugin's.
        upsert_plugin_row(&self.pool, "register plugin", || {
            sqlx::query(
                "INSERT INTO auth.principals (id, kind, plugin_id, display_name) \
                 VALUES ($1, 'plugin', $2, $3) \
                 ON CONFLICT (id) DO UPDATE \
                    SET display_name = EXCLUDED.display_name, removed_at = NULL \
                  WHERE auth.principals.kind = 'plugin'",
            )
            .bind(id)
            .bind(plugin_id)
            .bind(name)
        })
        .await?;
        Ok(id)
    }

    async fn ensure_plugin(&self, plugin_id: &str) -> Result<Uuid, DomainError> {
        let id = plugin_actor_id(plugin_id);
        upsert_plugin_row(&self.pool, "ensure plugin", || {
            sqlx::query(
                "INSERT INTO auth.principals (id, kind, plugin_id, display_name) \
                 VALUES ($1, 'plugin', $2, $2) ON CONFLICT (id) DO NOTHING",
            )
            .bind(id)
            .bind(plugin_id)
        })
        .await?;
        Ok(id)
    }

    async fn retire_plugin(&self, plugin_id: &str) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE auth.principals SET removed_at = now() \
             WHERE plugin_id = $1 AND removed_at IS NULL",
        )
        .bind(plugin_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| db("retire plugin", e))?;
        Ok(())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Principal>, DomainError> {
        let row = sqlx::query(
            "SELECT kind, plugin_id, display_name, removed_at IS NOT NULL AS removed \
             FROM auth.principals WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| db("get principal", e))?;
        Ok(row.map(|r| {
            let kind: String = r.get("kind");
            if kind == "plugin" {
                Principal::Plugin(PluginPrincipal {
                    id,
                    plugin_id: r.get("plugin_id"),
                    name: r.get("display_name"),
                    removed: r.get("removed"),
                })
            } else {
                Principal::User(id)
            }
        }))
    }
}

#[cfg(all(test, feature = "integration_tests"))]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::integration_test_support::test_db_url;

    async fn repo() -> (PrincipalPgRepository, Arc<PgPool>) {
        let pool = Arc::new(PgPool::connect(&test_db_url()).await.unwrap());
        (PrincipalPgRepository::new(pool.clone()), pool)
    }

    // A plugin's row outlives the plugin: retiring keeps it (with its name),
    // and a reinstall of the same id is the same principal again.
    #[tokio::test]
    async fn a_plugin_principal_survives_its_uninstall() {
        let (repo, pool) = repo().await;
        let plugin_id = format!("principal-test-{}", Uuid::new_v4());
        let id = repo.ensure_plugin(&plugin_id).await.unwrap();
        assert_eq!(id, plugin_actor_id(&plugin_id));
        repo.register_plugin(&plugin_id, "Old name").await.unwrap();
        // Ensuring an existing row leaves its name alone.
        repo.ensure_plugin(&plugin_id).await.unwrap();
        repo.register_plugin(&plugin_id, "Deprovisioner")
            .await
            .unwrap();
        repo.retire_plugin(&plugin_id).await.unwrap();
        let expected = |removed| {
            Some(Principal::Plugin(PluginPrincipal {
                id,
                plugin_id: plugin_id.clone(),
                name: "Deprovisioner".into(),
                removed,
            }))
        };
        assert_eq!(repo.get(id).await.unwrap(), expected(true));
        repo.register_plugin(&plugin_id, "Deprovisioner")
            .await
            .unwrap();
        assert_eq!(repo.get(id).await.unwrap(), expected(false));
        sqlx::query("DELETE FROM auth.principals WHERE id = $1")
            .bind(id)
            .execute(pool.as_ref())
            .await
            .unwrap();
    }

    // Users get and lose their principal with their account, through the
    // triggers: no write path has to remember to. The user owns a personal
    // drive with a folder they created, because that is what broke: with the
    // principal deleted AFTER the user, its SET NULL reached folders whose
    // drive the cascade had already removed, and the delete failed on the
    // drive foreign key (caught by tests/api/drive_policies.hurl).
    #[tokio::test]
    async fn concurrent_registrations_of_one_plugin_all_succeed() {
        // Parallel tests registering the same plugin failed on
        // `principals_plugin_id_key`: ON CONFLICT (id) does not arbitrate
        // the second unique index. Two installs racing would do the same.
        let (repo, pool) = repo().await;
        let plugin = format!("race-{}", Uuid::new_v4());
        let repo = Arc::new(repo);
        let runs = (0..16).map(|i| {
            let repo = repo.clone();
            let plugin = plugin.clone();
            tokio::spawn(async move {
                if i % 2 == 0 {
                    repo.register_plugin(&plugin, "Racer").await
                } else {
                    repo.ensure_plugin(&plugin).await
                }
            })
        });
        for run in futures::future::join_all(runs).await {
            run.unwrap().unwrap();
        }
        sqlx::query("DELETE FROM auth.principals WHERE plugin_id = $1")
            .bind(&plugin)
            .execute(pool.as_ref())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_user_principal_follows_the_account() {
        let (repo, pool) = repo().await;
        let tag = Uuid::new_v4();
        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role) \
             VALUES ($1, $2, 'x', 'user') RETURNING id",
        )
        .bind(format!("principal-{tag}"))
        .bind(format!("principal-{tag}@example.test"))
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
        assert_eq!(repo.get(user).await.unwrap(), Some(Principal::User(user)));
        use crate::domain::repositories::drive_repository::DriveRepository;
        let drive =
            crate::infrastructure::repositories::pg::drive_pg_repository::DrivePgRepository::new(
                pool.clone(),
            )
            .create_personal_drive_atomic(user, None)
            .await
            .unwrap();
        // The root folder records its creator, so deleting the user has an
        // author column to null on a folder the cascade is about to remove.
        sqlx::query(
            "UPDATE storage.folders SET created_by = $2, updated_by = $2 WHERE drive_id = $1",
        )
        .bind(drive.drive.id)
        .bind(user)
        .execute(pool.as_ref())
        .await
        .unwrap();
        sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(user)
            .execute(pool.as_ref())
            .await
            .unwrap();
        assert_eq!(repo.get(user).await.unwrap(), None);
    }
}
