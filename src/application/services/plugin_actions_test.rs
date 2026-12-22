//! The deprovisioning actions against a real Postgres
//! (`just test-integration`).
//!
//! Every test makes its own users, drive and links and asserts only on them
//! (AGENTS.md § DB integration tests share one database).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::plugin_actions::{PluginActionDeps, PluginActionService};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::plugin_ports::{ActionContext, PluginAction, PluginGrantPort};
use crate::application::ports::share_ports::ShareStoragePort;
use crate::application::services::drive_management_service::DriveManagementService;
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::services::authorization::{Resource, Role, Subject};
use crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::repositories::pg::{
    DrivePgRepository, SharePgRepository, SubjectGroupPgRepository, UserPgRepository,
};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::integration_test_support::test_db_url;

/// The admin's decision, switchable mid-test.
struct Grants(AtomicBool);

#[async_trait]
impl PluginGrantPort for Grants {
    async fn is_granted(&self, _plugin: &str, _permission: &str) -> Result<bool, String> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

struct Fixture {
    pool: Arc<PgPool>,
    authz: Arc<PgAclEngine>,
    shares: Arc<SharePgRepository>,
    drives: Arc<DrivePgRepository>,
    grants: Arc<Grants>,
    actions: Vec<Arc<dyn PluginAction>>,
    /// Users this test made, deleted by `cleanup`.
    users: Vec<Uuid>,
}

async fn fixture() -> Fixture {
    let pool = Arc::new(PgPool::connect(&test_db_url()).await.unwrap());
    let authz = Arc::new(PgAclEngine::new(
        pool.clone(),
        Arc::new(FolderDbRepository::new(pool.clone())),
        Arc::new(FileBlobReadRepository::new_stub()),
        Arc::new(SubjectGroupPgRepository::new(pool.clone())),
        Arc::new(AtomicBool::new(false)),
    ));
    let drives = Arc::new(DrivePgRepository::new(pool.clone()));
    let shares = Arc::new(SharePgRepository::new(pool.clone()));
    let grants = Arc::new(Grants(AtomicBool::new(true)));
    let svc = PluginActionService::new(PluginActionDeps {
        grants: grants.clone(),
        shares: shares.clone(),
        authz: authz.clone(),
        drives: Arc::new(DriveManagementService::new(
            drives.clone(),
            authz.clone(),
            Arc::new(SubjectGroupPgRepository::new(pool.clone())),
            Arc::new(UserPgRepository::new(pool.clone())),
        )),
        users: Arc::new(UserPgRepository::new(pool.clone())),
    });
    let actions = svc.actions();
    Fixture {
        pool,
        authz,
        shares,
        drives,
        grants,
        actions,
        users: Vec::new(),
    }
}

fn ctx() -> ActionContext {
    ActionContext {
        plugin_id: "test.deprovision".to_string(),
        call_id: Uuid::new_v4(),
    }
}

impl Fixture {
    async fn user(&mut self, active: bool, external: bool) -> Uuid {
        let name = format!("plugact-{}", Uuid::new_v4().simple());
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role, active, is_external)
             VALUES ($1, $1 || '@example.test', 'x', 'user', $2, $3) RETURNING id",
        )
        .bind(&name)
        .bind(active)
        .bind(external)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap();
        self.users.push(id);
        id
    }

    /// A public link `creator` made on a (fictional) file, with its token
    /// grant expiring in a day.
    async fn link(&self, creator: Uuid) -> (Uuid, String, Uuid) {
        let share = Uuid::new_v4();
        let token = Uuid::new_v4().to_string();
        let file = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO storage.shares (id, item_id, item_type, token, created_at, created_by)
             VALUES ($1, $2, 'file', $3, extract(epoch from now())::bigint, $4)",
        )
        .bind(share)
        .bind(file.to_string())
        .bind(&token)
        .bind(creator)
        .execute(self.pool.as_ref())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO storage.role_grants
                    (subject_type, subject_id, resource_type, resource_id, role, granted_by, expires_at)
             VALUES ('token', $1, 'file', $2, 'viewer', $3, now() + interval '1 day')",
        )
        .bind(share)
        .bind(file)
        .bind(creator)
        .execute(self.pool.as_ref())
        .await
        .unwrap();
        (share, token, file)
    }

    async fn call(&self, name: &str, args: Value) -> Result<Value, (String, String)> {
        let action = self.actions.iter().find(|a| a.name() == name).unwrap();
        action
            .validate(&args)
            .map_err(|m| ("invalid_args".to_string(), m))?;
        action
            .execute(&ctx(), args)
            .await
            .map_err(|f| (f.code, f.message))
    }

    async fn token_grants(&self, share: Uuid) -> (i64, i64) {
        let live: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.role_grants WHERE subject_type = 'token' AND subject_id = $1",
        )
        .bind(share)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap();
        let stashed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.disabled_link_grants WHERE share_id = $1",
        )
        .bind(share)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap();
        (live, stashed)
    }

    async fn cleanup(&self) {
        for sql in [
            "DELETE FROM storage.role_grants WHERE granted_by = ANY($1) OR subject_id = ANY($1)",
            "DELETE FROM storage.role_grants WHERE subject_type = 'token'
                AND subject_id IN (SELECT id FROM storage.shares WHERE created_by = ANY($1))",
            "DELETE FROM storage.shares WHERE created_by = ANY($1)",
            "DELETE FROM auth.users WHERE id = ANY($1)",
        ] {
            sqlx::query(sql)
                .bind(&self.users)
                .execute(self.pool.as_ref())
                .await
                .unwrap();
        }
    }
}

// links.disable must be reversible: the deactivated-vs-suspended split
// (docs/plan/scim.md) depends on links coming back exactly as they were.
// The grant is MOVED, not filtered, so the access check is untouched; this
// pins that the link stops answering (landing 404, no grant) and comes back
// with the same grant id and expiry, and that a retry is a no-op.
//
// It caught the reverse-cascade trigger deleting the link when its token
// grant moved (and the stash with it, by FK): `disabled` read (0, 0), the
// link gone for good. Migration 20261222170000 guards the trigger.
#[tokio::test(flavor = "multi_thread")]
async fn links_disable_and_enable_round_trip_without_losing_the_grant() {
    let mut f = fixture().await;
    let u = f.user(true, false).await;
    let (share, token, file) = f.link(u).await;
    let (grant_id, expiry): (Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT id, expires_at FROM storage.role_grants WHERE subject_type = 'token' AND subject_id = $1",
    )
    .bind(share)
    .fetch_one(f.pool.as_ref())
    .await
    .unwrap();
    // What the token holds, through the engine (the access check itself
    // needs a real file behind the id; the grants are what it reads).
    let read = |authz: Arc<PgAclEngine>| async move {
        authz
            .list_incoming_grants(Subject::Token(share))
            .await
            .unwrap()
            .iter()
            .any(|g| g.resource == Resource::File(file))
    };
    assert!(read(f.authz.clone()).await);

    let r = f
        .call("links.disable", json!({ "user_id": u }))
        .await
        .unwrap();
    assert_eq!(r, json!({ "disabled": 1 }));
    assert_eq!(f.token_grants(share).await, (0, 1));
    assert!(
        !read(f.authz.clone()).await,
        "a disabled link reads nothing"
    );
    assert!(
        f.shares.find_share_by_token(&token).await.is_err(),
        "its landing is gone"
    );
    let again = f
        .call("links.disable", json!({ "user_id": u }))
        .await
        .unwrap();
    assert_eq!(again, json!({ "disabled": 0 }), "a retry changes nothing");

    let r = f
        .call("links.enable", json!({ "user_id": u }))
        .await
        .unwrap();
    assert_eq!(r, json!({ "enabled": 1 }));
    assert_eq!(f.token_grants(share).await, (1, 0));
    let (back_id, back_expiry): (Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT id, expires_at FROM storage.role_grants WHERE subject_type = 'token' AND subject_id = $1",
    )
    .bind(share)
    .fetch_one(f.pool.as_ref())
    .await
    .unwrap();
    assert_eq!((back_id, back_expiry), (grant_id, expiry));
    assert!(read(f.authz.clone()).await);
    assert!(f.shares.find_share_by_token(&token).await.is_ok());
    f.cleanup().await;
}

// The host checks the grant when the call is MADE; the action runs later.
// A revocation in between must refuse it, and change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_revoked_before_execution_refuses_the_action() {
    let mut f = fixture().await;
    let u = f.user(true, false).await;
    let (share, _, _) = f.link(u).await;
    f.grants.0.store(false, Ordering::SeqCst);
    let err = f
        .call("links.disable", json!({ "user_id": u }))
        .await
        .unwrap_err();
    assert_eq!(err.0, "permission_denied");
    assert_eq!(f.token_grants(share).await, (1, 0));
    f.cleanup().await;
}

// No grant reaches the instance Owner: a plugin with every deprovisioning
// permission still cannot disable the owner's links.
#[tokio::test(flavor = "multi_thread")]
async fn the_instance_owner_is_never_a_target() {
    let f = fixture().await;
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM auth.users WHERE role = 'owner' LIMIT 1")
            .fetch_optional(f.pool.as_ref())
            .await
            .unwrap();
    // The test database may have no owner; then there is nothing to pin.
    let Some(owner) = owner else { return };
    let err = f
        .call("links.disable", json!({ "user_id": owner }))
        .await
        .unwrap_err();
    assert_eq!(err.0, "target_is_owner");
}

// "Outgoing shares" are file and folder grants to people. A drive-scope
// grant the user made (drive membership) and a link (token) are left
// alone: revoking a drive Owner grant here would bypass the last-owner
// guard that `drive.*` enforces.
#[tokio::test(flavor = "multi_thread")]
async fn revoke_outgoing_touches_file_and_folder_grants_to_people_only() {
    let mut f = fixture().await;
    let u = f.user(true, false).await;
    let other = f.user(true, false).await;
    let file = Uuid::new_v4();
    f.authz
        .set_role(
            u,
            Subject::User(other),
            Role::Viewer,
            Resource::File(file),
            None,
        )
        .await
        .unwrap();
    let drive = f
        .drives
        .create_shared_drive_atomic(
            &format!("pa-{}", Uuid::new_v4().simple()),
            Subject::User(other),
            None,
            u,
        )
        .await
        .unwrap()
        .drive
        .id;
    let (share, _, _) = f.link(u).await;

    let r = f
        .call("shares.revoke_outgoing", json!({ "user_id": u }))
        .await
        .unwrap();
    assert_eq!(r, json!({ "revoked": 1 }));
    assert!(
        !f.authz
            .list_incoming_grants(Subject::User(other))
            .await
            .unwrap()
            .iter()
            .any(|g| g.resource == Resource::File(file)),
        "the file grant is revoked"
    );
    let drive_owner: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage.role_grants
          WHERE resource_type = 'drive' AND resource_id = $1 AND role = 'owner'",
    )
    .bind(drive)
    .fetch_one(f.pool.as_ref())
    .await
    .unwrap();
    assert_eq!(drive_owner, 1, "the drive keeps its owner");
    assert_eq!(f.token_grants(share).await, (1, 0), "the link is untouched");
    sqlx::query("DELETE FROM storage.drives WHERE id = $1")
        .bind(drive)
        .execute(f.pool.as_ref())
        .await
        .ok();
    f.cleanup().await;
}

// Reassigning a shared drive: the recipient must be an active internal
// user, the drive has an owner at every step, and the last owner cannot be
// removed by `drive.remove_member`.
#[tokio::test(flavor = "multi_thread")]
async fn reassign_owner_hands_over_and_never_orphans_the_drive() {
    let mut f = fixture().await;
    let leaving = f.user(true, false).await;
    let heir = f.user(true, false).await;
    let external = f.user(true, true).await;
    let inactive = f.user(false, false).await;
    let drive = f
        .drives
        .create_shared_drive_atomic(
            &format!("pa-{}", Uuid::new_v4().simple()),
            Subject::User(leaving),
            None,
            leaving,
        )
        .await
        .unwrap()
        .drive
        .id;

    // The sole owner cannot simply be removed.
    let err = f
        .call(
            "drive.remove_member",
            json!({ "drive_id": drive, "user_id": leaving }),
        )
        .await
        .unwrap_err();
    assert_ne!(err.0, "permission_denied", "{err:?}");

    for bad in [external, inactive] {
        let err = f
            .call(
                "drive.reassign_owner",
                json!({ "drive_id": drive, "from": leaving, "to": bad }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, "bad_recipient");
    }

    let r = f
        .call(
            "drive.reassign_owner",
            json!({ "drive_id": drive, "from": leaving, "to": heir }),
        )
        .await
        .unwrap();
    assert_eq!(r, json!({ "reassigned": true }));
    let owners: Vec<Uuid> = sqlx::query_scalar(
        "SELECT subject_id FROM storage.role_grants
          WHERE resource_type = 'drive' AND resource_id = $1 AND role = 'owner'",
    )
    .bind(drive)
    .fetch_all(f.pool.as_ref())
    .await
    .unwrap();
    assert_eq!(owners, vec![heir]);

    // `from` is no longer an owner, so a second hand-over is refused.
    let err = f
        .call(
            "drive.reassign_owner",
            json!({ "drive_id": drive, "from": leaving, "to": heir }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, "not_an_owner");
    sqlx::query(
        "DELETE FROM storage.role_grants WHERE resource_type = 'drive' AND resource_id = $1",
    )
    .bind(drive)
    .execute(f.pool.as_ref())
    .await
    .ok();
    sqlx::query("DELETE FROM storage.drives WHERE id = $1")
        .bind(drive)
        .execute(f.pool.as_ref())
        .await
        .ok();
    f.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_arguments_are_refused_at_submission() {
    let f = fixture().await;
    for (name, args) in [
        ("links.disable", json!({})),
        ("links.disable", json!({ "user_id": "nope" })),
        (
            "links.disable",
            json!({ "user_id": Uuid::nil(), "extra": 1 }),
        ),
        (
            "drive.reassign_owner",
            json!({ "drive_id": Uuid::nil(), "from": Uuid::nil() }),
        ),
    ] {
        let err = f.call(name, args.clone()).await.unwrap_err();
        assert_eq!(err.0, "invalid_args", "{name} {args}");
    }
}
