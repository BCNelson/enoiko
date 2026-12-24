//! Who an author id is: `GET /api/principals/{id}`.
//!
//! An author column holds a principal id (`application/ports/principal_ports.rs`),
//! which is a user or a plugin. The UI resolves every author through here,
//! so a plugin's work shows the plugin instead of "unknown".
//!
//! Visibility:
//! - **a user** follows `AuthApplicationService::get_user_profile`
//!   unchanged; this service only decides that the id is a user;
//! - **a plugin** is visible to internal users. An external caller gets the
//!   same 404 as for an id that does not exist: which plugins an instance
//!   runs is the operator's business, and an external user's own files are
//!   never written by one without an internal owner having shared them;
//! - **anything else** (a deleted user, a random id): 404.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::principal_dto::PrincipalDto;
use crate::application::ports::principal_ports::{Principal, PrincipalRegistry};
use crate::application::services::auth_application_service::AuthApplicationService;
use crate::domain::errors::DomainError;

pub struct PrincipalService {
    registry: Arc<dyn PrincipalRegistry>,
    auth: Arc<AuthApplicationService>,
}

fn not_found() -> DomainError {
    DomainError::not_found("Principal", "not found")
}

impl PrincipalService {
    pub fn new(registry: Arc<dyn PrincipalRegistry>, auth: Arc<AuthApplicationService>) -> Self {
        Self { registry, auth }
    }

    pub async fn get_principal_with_perms(
        &self,
        caller_id: Uuid,
        id: Uuid,
        expose_system_users: bool,
        pool: &sqlx::PgPool,
    ) -> Result<PrincipalDto, DomainError> {
        match self.registry.get(id).await? {
            Some(Principal::User(user)) => self
                .auth
                .get_user_profile(caller_id, user, expose_system_users, pool)
                .await
                .map(PrincipalDto::User),
            Some(Principal::Plugin(plugin)) => {
                if self.auth.get_user_flags(caller_id).await?.is_external {
                    tracing::info!(
                        target: "audit",
                        event = "principal_profile.rejected",
                        reason = "external_caller_plugin",
                        caller_id = %caller_id,
                        target_id = %id,
                        "👮🏻‍♂️ principal lookup refused: an external caller asked for a plugin"
                    );
                    return Err(not_found());
                }
                Ok(PrincipalDto::Plugin(plugin.into()))
            }
            None => {
                tracing::info!(
                    target: "audit",
                    event = "principal_profile.rejected",
                    reason = "no_such_principal",
                    caller_id = %caller_id,
                    target_id = %id,
                    "👮🏻‍♂️ principal lookup refused: no such principal"
                );
                Err(not_found())
            }
        }
    }
}

#[cfg(all(test, feature = "integration_tests"))]
#[allow(dead_code)]
mod tests {
    use std::path::PathBuf;

    use sqlx::PgPool;

    use super::*;
    use crate::infrastructure::repositories::pg::principal_pg_repository::PrincipalPgRepository;
    use crate::infrastructure::repositories::pg::{SessionPgRepository, UserPgRepository};
    use crate::infrastructure::services::jwt_service::JwtTokenService;
    use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
    use crate::integration_test_support::test_db_url;

    async fn service() -> (PrincipalService, Arc<PrincipalPgRepository>, Arc<PgPool>) {
        let pool = Arc::new(PgPool::connect(&test_db_url()).await.unwrap());
        let auth = AuthApplicationService::new(
            Arc::new(UserPgRepository::new(pool.clone())),
            Arc::new(SessionPgRepository::new(pool.clone())),
            Arc::new(Argon2PasswordHasher::new(8, 1, 1)),
            Arc::new(JwtTokenService::new(
                "test-secret-do-not-use-in-prod-minimum-32-chars".to_string(),
                3600,
                86400,
            )),
            PathBuf::from("/tmp"),
        );
        let registry = Arc::new(PrincipalPgRepository::new(pool.clone()));
        (
            PrincipalService::new(registry.clone(), Arc::new(auth)),
            registry,
            pool,
        )
    }

    async fn user(pool: &PgPool, external: bool) -> Uuid {
        let tag = Uuid::new_v4();
        sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role, is_external) \
             VALUES ($1, $2, 'x', 'user', $3) RETURNING id",
        )
        .bind(format!("principal-svc-{tag}"))
        .bind(format!("principal-svc-{tag}@example.test"))
        .bind(external)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn is_not_found(r: Result<PrincipalDto, DomainError>) -> bool {
        matches!(r, Err(e) if e.kind == crate::domain::errors::ErrorKind::NotFound)
    }

    // A plugin's author id resolves to the plugin for an internal user, and
    // to the same 404 as a random id for an external one: which plugins run
    // here is the operator's business. A user id still goes through the
    // user-profile rule (here the self case).
    #[tokio::test]
    async fn an_author_id_resolves_to_a_user_or_a_plugin() {
        let (svc, registry, pool) = service().await;
        let internal = user(&pool, false).await;
        let external = user(&pool, true).await;
        let plugin_id = format!("principal-svc-{}", Uuid::new_v4());
        let actor = registry
            .register_plugin(&plugin_id, "Deprovisioner")
            .await
            .unwrap();

        match svc
            .get_principal_with_perms(internal, actor, false, &pool)
            .await
            .unwrap()
        {
            PrincipalDto::Plugin(p) => {
                assert_eq!(p.name, "Deprovisioner");
                assert_eq!(p.plugin_id, plugin_id);
                assert!(!p.removed);
            }
            other => panic!("a plugin: {other:?}"),
        }
        assert!(is_not_found(
            svc.get_principal_with_perms(external, actor, false, &pool)
                .await
        ));
        assert!(is_not_found(
            svc.get_principal_with_perms(internal, Uuid::new_v4(), false, &pool)
                .await
        ));
        match svc
            .get_principal_with_perms(internal, internal, false, &pool)
            .await
            .unwrap()
        {
            PrincipalDto::User(u) => assert_eq!(u.id, internal.to_string()),
            other => panic!("a user: {other:?}"),
        }

        sqlx::query("DELETE FROM auth.users WHERE id = ANY($1)")
            .bind(vec![internal, external])
            .execute(pool.as_ref())
            .await
            .unwrap();
        sqlx::query("DELETE FROM auth.principals WHERE id = $1")
            .bind(actor)
            .execute(pool.as_ref())
            .await
            .unwrap();
    }
}
