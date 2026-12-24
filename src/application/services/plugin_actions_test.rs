//! The plugin actions against a real Postgres (`just test-integration`).
//!
//! Every test makes its own users, drives, folders and links and asserts
//! only on them (AGENTS.md § DB integration tests share one database).
//!
//! File rows are seeded by SQL over a placeholder blob (`Fixture::file`): a
//! move touches only the row, never the content, so no bytes are needed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::plugin_actions::{PluginActionDeps, PluginActionService};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::ports::message_bus_ports::{MessageBus, NoopReplicator};
use crate::application::ports::plugin_ports::{ActionContext, PluginAction, PluginGrantPort};
use crate::application::ports::principal_ports::{Principal, PrincipalRegistry};
use crate::application::ports::share_ports::ShareStoragePort;
use crate::application::services::drive_management_service::DriveManagementService;
use crate::application::services::external_mount_router::MountRouter;
use crate::application::services::file_lifecycle_service::FileLifecycleService;
use crate::application::services::file_management_service::FileManagementService;
use crate::application::services::folder_service::FolderService;
use crate::application::services::grant_write_service::GrantWriteService;
use crate::application::services::mount_registry::MountRegistry;
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::services::authorization::{Resource, Role, Subject};
use crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::file_blob_write_repository::FileBlobWriteRepository;
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::repositories::pg::principal_pg_repository::PrincipalPgRepository;
use crate::infrastructure::repositories::pg::{
    DrivePgRepository, SharePgRepository, SubjectGroupPgRepository, UserPgRepository,
};
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::in_process_message_bus::InProcessMessageBus;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::integration_test_support::{drop_private_database, private_database, test_db_url};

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
    principals: Arc<PrincipalPgRepository>,
    authz: Arc<PgAclEngine>,
    shares: Arc<SharePgRepository>,
    drives: Arc<DrivePgRepository>,
    folders: Arc<FolderService>,
    grants: Arc<Grants>,
    actions: Vec<Arc<dyn PluginAction>>,
    /// What this test made, deleted by `cleanup`.
    users: Vec<Uuid>,
    drive_ids: Vec<Uuid>,
    blobs: Vec<String>,
}

async fn fixture() -> Fixture {
    fixture_at(&test_db_url()).await
}

async fn fixture_at(url: &str) -> Fixture {
    let pool = Arc::new(PgPool::connect(url).await.unwrap());
    let folder_repo = Arc::new(FolderDbRepository::new(pool.clone()));
    let file_reads = Arc::new(FileBlobReadRepository::new(
        pool.clone(),
        Arc::new(BlobHandler::new_stub()),
        folder_repo.clone(),
    ));
    let authz = Arc::new(PgAclEngine::new(
        pool.clone(),
        folder_repo.clone(),
        file_reads.clone(),
        Arc::new(SubjectGroupPgRepository::new(pool.clone())),
        Arc::new(AtomicBool::new(false)),
    ));
    let drives = Arc::new(DrivePgRepository::new(pool.clone()));
    let shares = Arc::new(SharePgRepository::new(pool.clone()));
    let users = Arc::new(UserPgRepository::new(pool.clone()));
    let groups = Arc::new(SubjectGroupPgRepository::new(pool.clone()));
    let drive_svc = Arc::new(DriveManagementService::new(
        drives.clone(),
        authz.clone(),
        groups.clone(),
        users.clone(),
    ));
    let bus: Arc<dyn MessageBus> = InProcessMessageBus::with_replicator(Arc::new(NoopReplicator));
    let router = Arc::new(MountRouter::new(Arc::new(MountRegistry::empty())));
    let folders = Arc::new(
        FolderService::new(
            folder_repo.clone(),
            authz.clone(),
            Arc::new(FileLifecycleService::new()),
            router,
        )
        .with_drive_repo(drives.clone()),
    );
    let files = Arc::new(
        FileManagementService::with_trash(
            // The real repository: a move is one UPDATE on the row. Only
            // the blob handler is a stub, since a move never reads content.
            Arc::new(FileBlobWriteRepository::new(
                pool.clone(),
                Arc::new(BlobHandler::new_stub()),
                moka::sync::Cache::builder().max_capacity(16).build(),
            )),
            None,
            Some(file_reads.clone()),
            None,
            None,
            authz.clone(),
        )
        .with_drive_repo(drives.clone()),
    );
    let grants = Arc::new(Grants(AtomicBool::new(true)));
    // Registered as the manager would on load, so authorship reads its name.
    let principals = Arc::new(PrincipalPgRepository::new(pool.clone()));
    principals
        .register_plugin(&ctx().plugin_id, PLUGIN_NAME)
        .await
        .unwrap();
    let svc = PluginActionService::new(PluginActionDeps {
        grants: grants.clone(),
        principals: principals.clone(),
        shares: shares.clone(),
        authz: authz.clone(),
        grant_writes: Arc::new(GrantWriteService::new(
            authz.clone(),
            drives.clone(),
            drive_svc,
            bus,
        )),
        drive_repo: drives.clone(),
        users,
        groups,
        files,
        file_reads,
        folders: folders.clone(),
    });
    let actions = svc.actions();
    Fixture {
        pool,
        principals,
        authz,
        shares,
        drives,
        folders,
        grants,
        actions,
        users: Vec::new(),
        drive_ids: Vec::new(),
        blobs: Vec::new(),
    }
}

const PLUGIN_NAME: &str = "Test deprovisioner";

fn ctx() -> ActionContext {
    ActionContext {
        plugin_id: "test.deprovision".to_string(),
        call_id: Uuid::new_v4(),
    }
}

fn user_ref(id: Uuid) -> Value {
    json!({ "type": "user", "id": id })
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

    /// A shared drive owned by `owner`: its id and its root folder.
    async fn drive(&mut self, owner: Uuid) -> (Uuid, Uuid) {
        let d = self
            .drives
            .create_shared_drive_atomic(
                &format!("pa-{}", Uuid::new_v4().simple()),
                Subject::User(owner),
                None,
                owner,
            )
            .await
            .unwrap()
            .drive;
        self.drive_ids.push(d.id);
        (d.id, d.root_folder_id)
    }

    async fn folder(&self, parent: Uuid, name: &str) -> Uuid {
        let f = self
            .folders
            .create_folder_as_actor(&parent.to_string(), name, ctx().actor_id())
            .await
            .unwrap();
        Uuid::parse_str(&f.id).unwrap()
    }

    /// A file in `folder` of `drive`, uploaded by `owner`, over a placeholder
    /// blob of its own (deleted by `cleanup`).
    async fn file(&mut self, drive: Uuid, folder: Uuid, owner: Uuid) -> Uuid {
        let hash = format!(
            "{:032x}{:032x}",
            Uuid::new_v4().as_u128(),
            Uuid::new_v4().as_u128()
        );
        sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count, content_type) \
             VALUES ($1, 3, 1, 'text/plain')",
        )
        .bind(&hash)
        .execute(self.pool.as_ref())
        .await
        .unwrap();
        self.blobs.push(hash.clone());
        sqlx::query_scalar(
            "INSERT INTO storage.files \
               (name, folder_id, drive_id, blob_hash, size, mime_type, is_trashed, \
                created_by, updated_by) \
             VALUES ($1, $2, $3, $4, 3, 'text/plain', false, $5, $5) RETURNING id",
        )
        .bind(format!("f-{}.txt", Uuid::new_v4().simple()))
        .bind(folder)
        .bind(drive)
        .bind(&hash)
        .bind(owner)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap()
    }

    /// `(folder_id, drive_id, created_by, updated_by)` of a file.
    async fn file_row(&self, file: Uuid) -> (Uuid, Uuid, Option<Uuid>, Option<Uuid>) {
        sqlx::query_as(
            "SELECT folder_id, drive_id, created_by, updated_by FROM storage.files WHERE id = $1",
        )
        .bind(file)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap()
    }

    /// `(created_by, updated_by)` of a folder.
    async fn authors_of(&self, folder: Uuid) -> (Option<Uuid>, Option<Uuid>) {
        sqlx::query_as("SELECT created_by, updated_by FROM storage.folders WHERE id = $1")
            .bind(folder)
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap()
    }

    async fn parent_of(&self, folder: Uuid) -> Option<String> {
        self.folders
            .get_folder(&folder.to_string())
            .await
            .unwrap()
            .parent_id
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

    /// `subject`'s role on `resource`, read from the engine.
    async fn role(&self, subject: Subject, resource: Resource) -> Option<Role> {
        self.authz
            .list_grants_on_resource(resource)
            .await
            .unwrap()
            .into_iter()
            .find(|g| g.subject == subject)
            .map(|g| g.role)
    }

    async fn cleanup(&self) {
        sqlx::query("DELETE FROM storage.files WHERE blob_hash = ANY($1)")
            .bind(&self.blobs)
            .execute(self.pool.as_ref())
            .await
            .unwrap();
        sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
            .bind(&self.blobs)
            .execute(self.pool.as_ref())
            .await
            .ok();
        for sql in [
            "DELETE FROM storage.role_grants WHERE resource_type = 'drive' AND resource_id = ANY($1)",
            "DELETE FROM storage.drives WHERE id = ANY($1)",
        ] {
            sqlx::query(sql)
                .bind(&self.drive_ids)
                .execute(self.pool.as_ref())
                .await
                .ok();
        }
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

// No grant reaches the instance Owner, as a target or through what it
// owns: a plugin with every permission still cannot disable the owner's
// links, give someone its files, or move them out.
//
// In a private database: there is one Owner per instance, and seeding one
// in the shared database would collide with the auth tests that seed their
// own (`the_database_permits_exactly_one_owner`).
#[tokio::test(flavor = "multi_thread")]
async fn the_instance_owner_and_its_data_are_never_reached() {
    let (url, admin) = private_database("plugact_owner").await;
    let mut f = fixture_at(&url).await;
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO auth.users (username, email, password_hash, role)
         VALUES ('plugact-owner', 'plugact-owner@example.test', 'x', 'owner') RETURNING id",
    )
    .fetch_one(f.pool.as_ref())
    .await
    .unwrap();
    let err = f
        .call("links.disable", json!({ "user_id": owner }))
        .await
        .unwrap_err();
    assert_eq!(err.0, "target_is_owner");

    // A shared drive the Owner owns stands in for its personal one: the
    // rule is "owned by the instance Owner", whichever drive kind.
    let (drive, root) = f.drive(owner).await;
    let folder = f.folder(root, "private").await;
    let someone = f.user(true, false).await;
    let err = f
        .call(
            "grants.set",
            json!({ "resource": { "type": "folder", "id": folder },
                    "subject": user_ref(someone), "role": "viewer" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, "owner_protected");
    assert_eq!(
        f.role(Subject::User(someone), Resource::Folder(folder))
            .await,
        None
    );
    let err = f
        .call(
            "grants.list",
            json!({ "resource": { "type": "drive", "id": drive } }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, "owner_protected", "not even listed");
    let (_, elsewhere) = f.drive(someone).await;
    let err = f
        .call(
            "items.move",
            json!({ "contents_of": { "type": "drive", "id": drive }, "to": elsewhere }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, "owner_protected");
    assert_eq!(f.parent_of(folder).await, Some(root.to_string()));
    f.pool.close().await;
    drop_private_database(&admin, &url).await;
}

// grants.set / list / revoke on a folder: a recipient must be an active
// internal user, the grant is recorded as the plugin's, and a revoke of a
// grant that is not there is a no-op.
#[tokio::test(flavor = "multi_thread")]
async fn grants_set_list_and_revoke_a_folder_grant() {
    let mut f = fixture().await;
    let owner = f.user(true, false).await;
    let reader = f.user(true, false).await;
    let external = f.user(true, true).await;
    let inactive = f.user(false, false).await;
    let (_, root) = f.drive(owner).await;
    let folder = f.folder(root, "shared").await;
    let res = json!({ "type": "folder", "id": folder });

    for bad in [external, inactive] {
        let err = f
            .call(
                "grants.set",
                json!({ "resource": res, "subject": user_ref(bad), "role": "viewer" }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, "bad_recipient");
    }

    let r = f
        .call(
            "grants.set",
            json!({ "resource": res, "subject": user_ref(reader), "role": "editor" }),
        )
        .await
        .unwrap();
    assert_eq!(r["grant"]["role"], "editor");
    assert_eq!(
        r["grant"]["granted_by"],
        json!(crate::application::ports::plugin_ports::plugin_actor_id(
            "test.deprovision"
        ))
    );

    let listed = f
        .call("grants.list", json!({ "resource": res }))
        .await
        .unwrap();
    let subjects: Vec<&Value> = listed["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| &g["subject"]["id"])
        .collect();
    assert!(subjects.contains(&&json!(reader)), "{listed}");

    let r = f
        .call(
            "grants.revoke",
            json!({ "resource": res, "subject": user_ref(reader) }),
        )
        .await
        .unwrap();
    assert_eq!(r["revoked"], 1);
    assert_eq!(
        f.role(Subject::User(reader), Resource::Folder(folder))
            .await,
        None
    );
    let r = f
        .call(
            "grants.revoke",
            json!({ "resource": res, "subject": user_ref(reader) }),
        )
        .await
        .unwrap();
    assert_eq!(r["revoked"], 0, "a second revoke is a no-op");
    f.cleanup().await;
}

// A plugin's grant goes through the same drive policies as a user's: on a
// drive that forbids sharing, `grants.set` on a folder is refused and
// nothing is written.
#[tokio::test(flavor = "multi_thread")]
async fn grants_set_respects_the_drives_sharing_policy() {
    let mut f = fixture().await;
    let owner = f.user(true, false).await;
    let reader = f.user(true, false).await;
    let (drive, root) = f.drive(owner).await;
    let folder = f.folder(root, "locked").await;
    sqlx::query(
        "UPDATE storage.drives SET policies = policies || '{\"forbid_sharing\": true}' WHERE id = $1",
    )
    .bind(drive)
    .execute(f.pool.as_ref())
    .await
    .unwrap();
    let err = f
        .call(
            "grants.set",
            json!({ "resource": { "type": "folder", "id": folder },
                    "subject": user_ref(reader), "role": "viewer" }),
        )
        .await
        .unwrap_err();
    assert_ne!(err.0, "permission_denied", "{err:?}");
    assert_eq!(
        f.role(Subject::User(reader), Resource::Folder(folder))
            .await,
        None
    );
    f.cleanup().await;
}

// Handing a shared drive over is grants.set (Owner) then grants.revoke,
// and the drive is never left without an owner: revoking its sole owner
// is refused, singly and in a filter (kept, with the reason).
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_handover_never_orphans_the_drive() {
    let mut f = fixture().await;
    let leaving = f.user(true, false).await;
    let heir = f.user(true, false).await;
    let (drive, _) = f.drive(leaving).await;
    let res = json!({ "type": "drive", "id": drive });

    let err = f
        .call(
            "grants.revoke",
            json!({ "resource": res, "subject": user_ref(leaving) }),
        )
        .await
        .unwrap_err();
    assert_ne!(err.0, "permission_denied", "{err:?}");
    let r = f
        .call(
            "grants.revoke",
            json!({ "filter": { "subject": user_ref(leaving), "types": ["drive"] } }),
        )
        .await
        .unwrap();
    assert_eq!(r["revoked"], 0, "{r}");
    assert_eq!(r["kept_total"], 1, "{r}");
    assert_eq!(
        f.role(Subject::User(leaving), Resource::Drive(drive)).await,
        Some(Role::Owner)
    );

    f.call(
        "grants.set",
        json!({ "resource": res, "subject": user_ref(heir), "role": "owner" }),
    )
    .await
    .unwrap();
    let r = f
        .call(
            "grants.revoke",
            json!({ "filter": { "subject": user_ref(leaving), "types": ["drive"] } }),
        )
        .await
        .unwrap();
    assert_eq!(r["revoked"], 1, "{r}");
    assert_eq!(
        f.role(Subject::User(leaving), Resource::Drive(drive)).await,
        None
    );
    assert_eq!(
        f.role(Subject::User(heir), Resource::Drive(drive)).await,
        Some(Role::Owner)
    );
    f.cleanup().await;
}

// A filter on what a user gave: only the kinds named. Folder grants go,
// the drive membership they granted stays (types excluded it), and links
// are never grants here.
#[tokio::test(flavor = "multi_thread")]
async fn a_granted_by_filter_touches_only_the_named_kinds() {
    let mut f = fixture().await;
    let u = f.user(true, false).await;
    let other = f.user(true, false).await;
    let (drive, root) = f.drive(u).await;
    let folder = f.folder(root, "out").await;
    f.authz
        .set_role(
            u,
            Subject::User(other),
            Role::Viewer,
            Resource::Folder(folder),
            None,
        )
        .await
        .unwrap();
    f.authz
        .set_role(
            u,
            Subject::User(other),
            Role::Viewer,
            Resource::Drive(drive),
            None,
        )
        .await
        .unwrap();
    let (share, _, _) = f.link(u).await;

    let r = f
        .call(
            "grants.revoke",
            json!({ "filter": { "granted_by": u, "types": ["file", "folder"] } }),
        )
        .await
        .unwrap();
    assert_eq!(r["revoked"], 1, "{r}");
    assert_eq!(
        f.role(Subject::User(other), Resource::Folder(folder)).await,
        None
    );
    assert_eq!(
        f.role(Subject::User(other), Resource::Drive(drive)).await,
        Some(Role::Viewer),
        "drive membership was not named"
    );
    assert_eq!(f.token_grants(share).await, (1, 0), "the link is untouched");
    f.cleanup().await;
}

// A calendar's Owner grant is not changed through grants: the calendar's
// owner_id would disagree with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pim_owner_is_not_changed_through_grants() {
    let mut f = fixture().await;
    let someone = f.user(true, false).await;
    let err = f
        .call(
            "grants.set",
            json!({ "resource": { "type": "calendar", "id": Uuid::new_v4() },
                    "subject": user_ref(someone), "role": "owner" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, "pim_owner_fixed");
    f.cleanup().await;
}

// Handing a drive's contents to a successor: everything at its top level
// moves into a named folder under the destination, which a re-run reuses
// (so a recovered call does the rest, not a second copy of the folder).
#[tokio::test(flavor = "multi_thread")]
async fn items_move_hands_a_drives_contents_over() {
    let mut f = fixture().await;
    let leaving = f.user(true, false).await;
    let heir = f.user(true, false).await;
    let (from, from_root) = f.drive(leaving).await;
    let a = f.folder(from_root, "Projects").await;
    let b = f.folder(from_root, "Notes").await;
    let (_, to_root) = f.drive(heir).await;

    let args = json!({
        "contents_of": { "type": "drive", "id": from },
        "to": to_root,
        "folder_name": "From the leaver",
    });
    let r = f.call("items.move", args.clone()).await.unwrap();
    assert_eq!(r["moved"], 2, "{r}");
    assert_eq!(r["failed_total"], 0, "{r}");
    let dest = r["to"].as_str().unwrap().to_string();
    assert_eq!(f.parent_of(a).await, Some(dest.clone()));
    assert_eq!(f.parent_of(b).await, Some(dest.clone()));
    assert_eq!(
        f.parent_of(Uuid::parse_str(&dest).unwrap()).await,
        Some(to_root.to_string())
    );

    // The plugin is the author of what it did, not "unknown": the moved
    // folders' `updated_by` and the new folder's `created_by` name its
    // principal, which reads back as the plugin. These were NULL while the
    // author columns referenced auth.users, which a plugin is not in.
    let actor = ctx().actor_id();
    let dest_id = Uuid::parse_str(&dest).unwrap();
    assert_eq!(f.authors_of(a).await.1, Some(actor), "moved by the plugin");
    assert_eq!(f.authors_of(dest_id).await, (Some(actor), Some(actor)));
    match f.principals.get(actor).await.unwrap() {
        Some(Principal::Plugin(p)) => assert_eq!(p.name, PLUGIN_NAME),
        other => panic!("the author is the plugin: {other:?}"),
    }

    let again = f.call("items.move", args).await.unwrap();
    assert_eq!(again["moved"], 0, "{again}");
    assert_eq!(again["to"], json!(dest), "the same folder is reused");
    f.cleanup().await;
}

// A folder never moves into itself or below itself, whatever the call
// says: that would cut a subtree off the drive.
#[tokio::test(flavor = "multi_thread")]
async fn items_move_refuses_a_folder_into_its_own_subtree() {
    let mut f = fixture().await;
    let u = f.user(true, false).await;
    let (_, root) = f.drive(u).await;
    let top = f.folder(root, "top").await;
    let below = f.folder(top, "below").await;
    let r = f
        .call(
            "items.move",
            json!({ "items": [{ "type": "folder", "id": top }], "to": below }),
        )
        .await
        .unwrap();
    assert_eq!(r["moved"], 0, "{r}");
    assert_eq!(r["failed"][0]["code"], "refused", "{r}");
    assert_eq!(f.parent_of(top).await, Some(root.to_string()));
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
        ("grants.revoke", json!({ "subject": user_ref(Uuid::nil()) })),
        ("items.move", json!({ "to": Uuid::nil() })),
    ] {
        let err = f.call(name, args.clone()).await.unwrap_err();
        assert_eq!(err.0, "invalid_args", "{name} {args}");
    }
}

// Kept grants must not stall a plugin: a filter re-matches from the start,
// so without the `after` cursor a page full of refusals (here: the sole
// owner of two drives, one per page) would come back on every call and
// `more` would never turn false.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoke_filter_pages_past_the_grants_it_kept() {
    let mut f = fixture().await;
    let leaving = f.user(true, false).await;
    f.drive(leaving).await;
    f.drive(leaving).await;
    let filter = |after: Value| {
        json!({ "filter": {
            "subject": user_ref(leaving), "types": ["drive"], "limit": 1, "after": after
        } })
    };
    let first = f.call("grants.revoke", filter(Value::Null)).await.unwrap();
    assert_eq!(first["kept_total"], 1, "{first}");
    assert_eq!(first["more"], true, "{first}");
    let second = f
        .call("grants.revoke", filter(first["next"].clone()))
        .await
        .unwrap();
    assert_eq!(second["kept_total"], 1, "{second}");
    assert_eq!(
        second["more"], false,
        "the second page is the last: {second}"
    );
    assert_ne!(
        first["kept"][0]["grant"]["id"], second["kept"][0]["grant"]["id"],
        "each page kept a different grant"
    );
    f.cleanup().await;
}

// A file moves between drives under the plugin's permission: its folder and
// its drive change together, and its `updated_by` names the plugin while
// `created_by` still names who uploaded it. File moves had no coverage
// here because the fixture used a stub write repository that connects to
// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn items_move_moves_a_file_across_drives_as_the_plugin() {
    let mut f = fixture().await;
    let leaving = f.user(true, false).await;
    let heir = f.user(true, false).await;
    let (from, from_root) = f.drive(leaving).await;
    let (to, to_root) = f.drive(heir).await;
    let file = f.file(from, from_root, leaving).await;

    let r = f
        .call(
            "items.move",
            json!({ "items": [{ "type": "file", "id": file }], "to": to_root }),
        )
        .await
        .unwrap();
    assert_eq!(r["moved"], 1, "{r}");
    let (folder, drive, created_by, updated_by) = f.file_row(file).await;
    assert_eq!(
        (folder, drive),
        (to_root, to),
        "folder and drive move together"
    );
    assert_eq!(created_by, Some(leaving), "the uploader stays the uploader");
    assert_eq!(updated_by, Some(ctx().actor_id()), "the plugin moved it");

    // Already there: a recovered call does nothing a second time.
    let again = f
        .call(
            "items.move",
            json!({ "items": [{ "type": "file", "id": file }], "to": to_root }),
        )
        .await
        .unwrap();
    assert_eq!(again["moved"], 0, "{again}");
    assert_eq!(again["unchanged"], 1, "{again}");
    let _ = from;
    f.cleanup().await;
}
