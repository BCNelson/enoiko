//! The actions a plugin may `call` on users' data
//! (docs/plan/plugin-actions-and-permissions.md § Events and actions, step 6).
//!
//! They are generic on purpose: grants (`grants.list` / `.set` / `.revoke`)
//! and moves (`items.move`), plus the reversible link pause (`links.*`).
//! Deprovisioning is one plugin built from them (remove a member, hand a
//! drive's ownership over, move a personal drive's contents to a
//! successor); the SDK names those compositions, the host does not.
//!
//! **Who is acting.** A plugin, never a user and never an admin. Its
//! authority is exactly the permissions the admin granted it, re-checked
//! HERE at execution ([`PluginGrantPort`]): the host checked at submission,
//! but a call runs after the run that made it, and a revocation in between
//! must win. Where an existing service needs a caller id (`granted_by`,
//! `updated_by`, an audit line's `by`), the plugin's actor id stands in
//! ([`ActionContext::actor_id`]), which is never a row in `auth.users`.
//!
//! **Permissions are per kind of data, not per action:** `grants.set` on a
//! file needs `grants.write:files`, on a calendar `grants.write:pim`; a
//! call touching both needs both ([`required`]).
//!
//! **What is never relaxed**, whatever a plugin was granted:
//! - the instance Owner is never a target: not as a subject, not as a
//!   `granted_by` filter (`target_is_owner`);
//! - what the instance Owner owns is never granted out, listed or moved
//!   (`owner_protected`). Revoking someone ELSE's access to it is allowed:
//!   it only narrows who can read it;
//! - a subject given access is an active internal user, or a group that
//!   exists (`bad_recipient`);
//! - every write goes through the path users' own writes take
//!   ([`GrantWriteService`], the gated moves): drive policies, the quota,
//!   the personal-drive and last-owner guards;
//! - a calendar's, address book's or playlist's Owner grant is fixed
//!   (`pim_owner_fixed`): those resources also carry an `owner_id`, and a
//!   grant change alone would leave the two disagreeing. Handing them over
//!   needs its own action;
//! - links (token subjects) are not grants here: `grants.*` neither lists
//!   nor touches them. Pausing them is `links.disable`, which is
//!   reversible.
//!
//! Every mutating action is idempotent: a retried run with the same key
//! gets the same call; a re-executed call (recovered at startup) finds the
//! work done, or does the rest.

use crate::application::ports::principal_ports::PrincipalRegistry;
use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::ports::plugin_ports::{
    ACTION_GRANTS_LIST, ACTION_GRANTS_REVOKE, ACTION_GRANTS_SET, ACTION_ITEMS_MOVE,
    ACTION_LINKS_DISABLE, ACTION_LINKS_ENABLE, ActionContext, ActionFailure,
    PERM_GRANTS_READ_FILES, PERM_GRANTS_READ_PIM, PERM_GRANTS_WRITE_FILES, PERM_GRANTS_WRITE_PIM,
    PERM_ITEMS_MOVE, PluginAction, PluginGrantPort,
};
use crate::application::ports::storage_ports::FileReadPort;
use crate::application::services::file_management_service::FileManagementService;
use crate::application::services::folder_service::FolderService;
use crate::application::services::grant_write_service::{GrantWriteService, GrantWriter};
use crate::domain::entities::user::{User, UserRole};
use crate::domain::errors::{DomainError, ErrorKind};
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::repositories::subject_group_repository::SubjectGroupRepository;
use crate::domain::repositories::user_repository::UserRepository;
use crate::domain::services::authorization::{Grant, Resource, Role, Subject};
use crate::infrastructure::repositories::pg::{
    DrivePgRepository, FileBlobReadRepository, SharePgRepository, SubjectGroupPgRepository,
    UserPgRepository,
};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// Every action this service runs.
pub const ACTIONS: [&str; 6] = [
    ACTION_LINKS_DISABLE,
    ACTION_LINKS_ENABLE,
    ACTION_GRANTS_LIST,
    ACTION_GRANTS_SET,
    ACTION_GRANTS_REVOKE,
    ACTION_ITEMS_MOVE,
];

/// Most grants one `grants.list` page, or one `grants.revoke` filter call,
/// covers: the rest is the next call's (`next` / `more`), so one call's
/// work and result stay bounded whatever the user had.
const MAX_GRANTS_PER_CALL: usize = 500;
/// Most items one `items.move` call moves.
const MAX_ITEMS_PER_CALL: usize = 200;
/// Most refusals one bulk call reports individually.
const MAX_REPORTED: usize = 100;

/// What the actions run on.
pub struct PluginActionDeps {
    pub grants: Arc<dyn PluginGrantPort>,
    /// Where the plugin is an author (`auth.principals`): what it creates or
    /// moves records its actor id, which must have a row there first.
    pub principals: Arc<dyn PrincipalRegistry>,
    pub shares: Arc<SharePgRepository>,
    pub authz: Arc<PgAclEngine>,
    pub grant_writes: Arc<GrantWriteService>,
    pub drive_repo: Arc<DrivePgRepository>,
    pub users: Arc<UserPgRepository>,
    pub groups: Arc<SubjectGroupPgRepository>,
    pub files: Arc<FileManagementService>,
    pub file_reads: Arc<FileBlobReadRepository>,
    pub folders: Arc<FolderService>,
}

/// The service behind every plugin action.
pub struct PluginActionService {
    deps: PluginActionDeps,
}

// ---- wire shapes -------------------------------------------------------------

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "snake_case")]
enum ResType {
    File,
    Folder,
    Drive,
    Calendar,
    AddressBook,
    Playlist,
}

impl ResType {
    fn of(r: Resource) -> Self {
        match r {
            Resource::File(_) => ResType::File,
            Resource::Folder(_) => ResType::Folder,
            Resource::Drive(_) => ResType::Drive,
            Resource::Calendar(_) => ResType::Calendar,
            Resource::AddressBook(_) => ResType::AddressBook,
            Resource::Playlist(_) => ResType::Playlist,
        }
    }

    /// Calendars, address books and playlists: personal information, not
    /// stored files.
    fn is_pim(self) -> bool {
        matches!(
            self,
            ResType::Calendar | ResType::AddressBook | ResType::Playlist
        )
    }

    fn read_permission(self) -> &'static str {
        if self.is_pim() {
            PERM_GRANTS_READ_PIM
        } else {
            PERM_GRANTS_READ_FILES
        }
    }

    fn write_permission(self) -> &'static str {
        if self.is_pim() {
            PERM_GRANTS_WRITE_PIM
        } else {
            PERM_GRANTS_WRITE_FILES
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
struct ResRef {
    #[serde(rename = "type")]
    ty: ResType,
    id: Uuid,
}

impl ResRef {
    fn resource(self) -> Resource {
        match self.ty {
            ResType::File => Resource::File(self.id),
            ResType::Folder => Resource::Folder(self.id),
            ResType::Drive => Resource::Drive(self.id),
            ResType::Calendar => Resource::Calendar(self.id),
            ResType::AddressBook => Resource::AddressBook(self.id),
            ResType::Playlist => Resource::Playlist(self.id),
        }
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum SubjType {
    User,
    Group,
}

/// A user or a group. Never a token: links are `links.*`.
#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
struct SubjRef {
    #[serde(rename = "type")]
    ty: SubjType,
    id: Uuid,
}

impl SubjRef {
    fn subject(self) -> Subject {
        match self.ty {
            SubjType::User => Subject::User(self.id),
            SubjType::Group => Subject::Group(self.id),
        }
    }
}

/// `grants.list`: exactly one of `subject` (grants it holds), `granted_by`
/// (grants that user gave) or `resource` (grants on it). The first two
/// name the `types` to cover, which decide the permissions needed.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    subject: Option<SubjRef>,
    granted_by: Option<Uuid>,
    resource: Option<ResRef>,
    #[serde(default)]
    types: Vec<ResType>,
    /// Resume after this grant id (the previous page's `next`).
    after: Option<Uuid>,
    limit: Option<usize>,
}

impl ListArgs {
    fn check(&self) -> Result<(), String> {
        let forms = [
            self.subject.is_some(),
            self.granted_by.is_some(),
            self.resource.is_some(),
        ];
        if forms.iter().filter(|f| **f).count() != 1 {
            return Err("give exactly one of subject, granted_by, resource".into());
        }
        if self.resource.is_some() && !self.types.is_empty() {
            return Err("types does not apply to a resource listing".into());
        }
        if self.resource.is_none() && self.types.is_empty() {
            return Err("name the resource types to list".into());
        }
        check_limit(self.limit)
    }

    fn types(&self) -> Vec<ResType> {
        match self.resource {
            Some(r) => vec![r.ty],
            None => self.types.clone(),
        }
    }
}

/// `grants.set`: `subject` gets `role` on `resource`.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct SetArgs {
    resource: ResRef,
    subject: SubjRef,
    role: String,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl SetArgs {
    fn check(&self) -> Result<Role, String> {
        let role = parse_role(&self.role)?;
        if let Some(at) = self.expires_at
            && at <= chrono::Utc::now()
        {
            return Err("expires_at is in the past".into());
        }
        Ok(role)
    }
}

/// `grants.revoke`: one grant (`resource` + `subject`), or every grant a
/// `filter` matches.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    resource: Option<ResRef>,
    subject: Option<SubjRef>,
    filter: Option<RevokeFilter>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct RevokeFilter {
    /// Grants this user or group holds.
    subject: Option<SubjRef>,
    /// Grants this user gave.
    granted_by: Option<Uuid>,
    types: Vec<ResType>,
    /// Only these roles; every role when empty.
    #[serde(default)]
    roles: Vec<String>,
    limit: Option<usize>,
    /// Resume after this grant id (the previous call's `next`), so a grant
    /// the host kept is not matched again.
    after: Option<Uuid>,
}

impl RevokeArgs {
    fn check(&self) -> Result<(), String> {
        match (&self.resource, &self.subject, &self.filter) {
            (Some(_), Some(_), None) => Ok(()),
            (None, None, Some(f)) => {
                if f.subject.is_none() && f.granted_by.is_none() {
                    return Err("a filter names a subject, a granted_by, or both".into());
                }
                if f.types.is_empty() {
                    return Err("a filter names the resource types to revoke on".into());
                }
                for r in &f.roles {
                    parse_role(r)?;
                }
                check_limit(f.limit)
            }
            _ => Err("give resource and subject, or a filter".into()),
        }
    }

    fn types(&self) -> Vec<ResType> {
        match (&self.resource, &self.filter) {
            (Some(r), _) => vec![r.ty],
            (_, Some(f)) => f.types.clone(),
            _ => vec![],
        }
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum ItemType {
    File,
    Folder,
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
struct ItemRef {
    #[serde(rename = "type")]
    ty: ItemType,
    id: Uuid,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum ContainerType {
    Folder,
    Drive,
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
struct ContainerRef {
    #[serde(rename = "type")]
    ty: ContainerType,
    id: Uuid,
}

/// `items.move`: `items`, or everything directly in `contents_of`, into the
/// folder `to`, or into a folder named `folder_name` inside it (made if
/// missing, reused if present, so a re-run lands in the same place).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    items: Option<Vec<ItemRef>>,
    contents_of: Option<ContainerRef>,
    to: Uuid,
    folder_name: Option<String>,
}

impl MoveArgs {
    fn check(&self) -> Result<(), String> {
        match (&self.items, &self.contents_of) {
            (Some(items), None) => {
                if items.is_empty() || items.len() > MAX_ITEMS_PER_CALL {
                    return Err(format!("items holds 1 to {MAX_ITEMS_PER_CALL} entries"));
                }
            }
            (None, Some(_)) => {}
            _ => return Err("give items or contents_of".into()),
        }
        if let Some(n) = &self.folder_name
            && n.trim().is_empty()
        {
            return Err("folder_name is empty".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserArg {
    user_id: Uuid,
}

fn check_limit(limit: Option<usize>) -> Result<(), String> {
    match limit {
        Some(n) if n == 0 || n > MAX_GRANTS_PER_CALL => {
            Err(format!("limit is 1 to {MAX_GRANTS_PER_CALL}"))
        }
        _ => Ok(()),
    }
}

fn parse_role(s: &str) -> Result<Role, String> {
    Role::parse(s).ok_or_else(|| {
        format!("unknown role '{s}' (viewer, commenter, contributor, editor, owner)")
    })
}

fn parse<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T, ActionFailure> {
    serde_json::from_value(args.clone())
        .map_err(|e| ActionFailure::new("invalid_args", e.to_string()))
}

fn invalid(m: String) -> ActionFailure {
    ActionFailure::new("invalid_args", m)
}

/// The permissions a call on these kinds needs, deduplicated and sorted.
fn kinds_need(types: &[ResType], perm: fn(ResType) -> &'static str) -> Vec<&'static str> {
    let set: BTreeSet<&'static str> = types.iter().map(|t| perm(*t)).collect();
    set.into_iter().collect()
}

/// What a call needs, from its arguments. Unparseable arguments need every
/// permission the action can use: `validate` refuses them anyway, and a
/// bad call must never be cheaper to make than a good one.
fn required(name: &str, args: &Value) -> Vec<&'static str> {
    let types = match name {
        ACTION_GRANTS_LIST => parse::<ListArgs>(args).map(|a| a.types()),
        ACTION_GRANTS_SET => parse::<SetArgs>(args).map(|a| vec![a.resource.ty]),
        ACTION_GRANTS_REVOKE => parse::<RevokeArgs>(args).map(|a| a.types()),
        _ => return all_permissions(name),
    };
    let perm = if name == ACTION_GRANTS_LIST {
        ResType::read_permission
    } else {
        ResType::write_permission
    };
    match types {
        Ok(t) if !t.is_empty() => kinds_need(&t, perm),
        _ => all_permissions(name),
    }
}

/// Every permission an action can need. For `links.*` and `items.move` the
/// permission is the action's own name.
fn all_permissions(name: &str) -> Vec<&'static str> {
    match name {
        ACTION_GRANTS_LIST => vec![PERM_GRANTS_READ_FILES, PERM_GRANTS_READ_PIM],
        ACTION_GRANTS_SET | ACTION_GRANTS_REVOKE => {
            vec![PERM_GRANTS_WRITE_FILES, PERM_GRANTS_WRITE_PIM]
        }
        ACTION_ITEMS_MOVE => vec![PERM_ITEMS_MOVE],
        ACTION_LINKS_ENABLE => vec![ACTION_LINKS_ENABLE],
        _ => vec![ACTION_LINKS_DISABLE],
    }
}

fn validate(name: &str, args: &Value) -> Result<(), String> {
    let r = match name {
        ACTION_GRANTS_LIST => parse::<ListArgs>(args).and_then(|a| a.check().map_err(invalid)),
        ACTION_GRANTS_SET => {
            parse::<SetArgs>(args).and_then(|a| a.check().map(|_| ()).map_err(invalid))
        }
        ACTION_GRANTS_REVOKE => parse::<RevokeArgs>(args).and_then(|a| a.check().map_err(invalid)),
        ACTION_ITEMS_MOVE => parse::<MoveArgs>(args).and_then(|a| a.check().map_err(invalid)),
        _ => parse::<UserArg>(args).map(|_| ()),
    };
    r.map_err(|f| f.message)
}

fn grant_json(g: &Grant) -> Value {
    json!({
        "id": g.id,
        "subject": { "type": g.subject.type_str(), "id": g.subject.id() },
        "resource": { "type": g.resource.type_str(), "id": g.resource.id() },
        "role": g.role.as_str(),
        "granted_by": g.granted_by,
        "granted_at": g.granted_at,
        "expires_at": g.expires_at,
    })
}

/// A service refusal as the plugin sees it. The codes are stable; the
/// message is the service's.
fn failure(e: DomainError) -> ActionFailure {
    let code = match e.kind {
        ErrorKind::NotFound => "not_found",
        ErrorKind::AccessDenied => "refused",
        ErrorKind::InvalidInput | ErrorKind::AlreadyExists => "refused",
        ErrorKind::QuotaExceeded => "quota_exceeded",
        ErrorKind::UnsupportedOperation | ErrorKind::NotImplemented => "not_supported",
        ErrorKind::Timeout | ErrorKind::TransientBackend => "unavailable",
        _ => "failed",
    };
    ActionFailure::new(code, e.message)
}

/// Whether a per-item failure should stop the whole call: the backend is
/// down, so every later item would fail the same way.
fn is_outage(f: &ActionFailure) -> bool {
    f.code == "unavailable"
}

impl PluginActionService {
    pub fn new(deps: PluginActionDeps) -> Arc<Self> {
        Arc::new(Self { deps })
    }

    /// Every action, ready to register.
    pub fn actions(self: &Arc<Self>) -> Vec<Arc<dyn PluginAction>> {
        ACTIONS
            .into_iter()
            .map(|name| {
                Arc::new(Action {
                    name,
                    svc: self.clone(),
                }) as Arc<dyn PluginAction>
            })
            .collect()
    }

    fn writer(ctx: &ActionContext) -> GrantWriter {
        GrantWriter {
            id: ctx.actor_id(),
            via_admin: true,
        }
    }

    // ---- authorization ----------------------------------------------------

    /// The grants, now. The host checked them when the call was made; this
    /// is the check that counts, because the call runs later.
    async fn authorize(&self, ctx: &ActionContext, needed: &[&str]) -> Result<(), ActionFailure> {
        for permission in needed {
            match self
                .deps
                .grants
                .is_granted(&ctx.plugin_id, permission)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        target: "audit",
                        event = "plugin.action_denied",
                        reason = "not_granted_at_execution",
                        plugin_id = %ctx.plugin_id,
                        permission,
                        call_id = %ctx.call_id,
                        "👮🏻‍♂️ plugin action refused: '{permission}' is no longer granted"
                    );
                    return Err(ActionFailure::new(
                        "permission_denied",
                        format!("'{permission}' is not granted"),
                    ));
                }
                Err(e) => return Err(ActionFailure::new("unavailable", e)),
            }
        }
        Ok(())
    }

    fn denied(ctx: &ActionContext, action: &str, reason: &'static str, detail: String) {
        tracing::info!(
            target: "audit",
            event = "plugin.action_denied",
            reason,
            plugin_id = %ctx.plugin_id,
            action,
            call_id = %ctx.call_id,
            detail,
            "👮🏻‍♂️ plugin action refused: {reason}"
        );
    }

    /// A user an action acts ON. Never the instance Owner: no plugin grant
    /// reaches the account that administers the administrators.
    async fn target(
        &self,
        ctx: &ActionContext,
        action: &str,
        id: Uuid,
    ) -> Result<User, ActionFailure> {
        let user = self
            .deps
            .users
            .get_user_by_id(id)
            .await
            .map_err(|_| ActionFailure::new("not_found", "no such user"))?;
        if user.role() == UserRole::Owner {
            Self::denied(ctx, action, "target_is_owner", format!("user {id}"));
            return Err(ActionFailure::new(
                "target_is_owner",
                "the instance owner cannot be the target of a plugin action",
            ));
        }
        Ok(user)
    }

    /// A subject something is given TO: an active internal user that is not
    /// the instance Owner, or a group that exists.
    async fn recipient(
        &self,
        ctx: &ActionContext,
        action: &str,
        subject: SubjRef,
    ) -> Result<(), ActionFailure> {
        let ok = match subject.ty {
            SubjType::User => {
                let user = self.target(ctx, action, subject.id).await?;
                user.is_active() && !user.is_external()
            }
            SubjType::Group => matches!(self.deps.groups.get_by_id(subject.id).await, Ok(Some(_))),
        };
        if ok {
            return Ok(());
        }
        Self::denied(ctx, action, "bad_recipient", format!("{subject:?}"));
        Err(ActionFailure::new(
            "bad_recipient",
            "the recipient must be an active internal user or an existing group",
        ))
    }

    /// Users named as a subject or a `granted_by`: never the instance Owner.
    async fn named(
        &self,
        ctx: &ActionContext,
        action: &str,
        subject: Option<SubjRef>,
        granted_by: Option<Uuid>,
    ) -> Result<(), ActionFailure> {
        if let Some(s) = subject
            && s.ty == SubjType::User
        {
            self.target(ctx, action, s.id).await?;
        }
        if let Some(u) = granted_by {
            self.target(ctx, action, u).await?;
        }
        Ok(())
    }

    /// Whether the instance Owner owns `resource`: holds Owner on it, or on
    /// the drive it lives in.
    async fn owned_by_instance_owner(&self, resource: Resource) -> Result<bool, ActionFailure> {
        let anchor = match resource {
            Resource::File(id) => Resource::Drive(
                self.deps
                    .drive_repo
                    .get_drive_id_and_policies_for_file(id)
                    .await
                    .map_err(|_| ActionFailure::new("not_found", "no such file"))?
                    .0,
            ),
            Resource::Folder(id) => Resource::Drive(
                self.deps
                    .drive_repo
                    .get_drive_id_and_policies_for_folder(id)
                    .await
                    .map_err(|_| ActionFailure::new("not_found", "no such folder"))?
                    .0,
            ),
            other => other,
        };
        let grants = self
            .deps
            .authz
            .list_grants_on_resource(anchor)
            .await
            .map_err(failure)?;
        for g in grants {
            if g.role == Role::Owner
                && let Subject::User(u) = g.subject
                && let Ok(user) = self.deps.users.get_user_by_id(u).await
                && user.role() == UserRole::Owner
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn refuse_owner_protected(
        &self,
        ctx: &ActionContext,
        action: &str,
        resource: Resource,
    ) -> Result<(), ActionFailure> {
        if !self.owned_by_instance_owner(resource).await? {
            return Ok(());
        }
        Self::denied(
            ctx,
            action,
            "owner_protected",
            format!("{} {}", resource.type_str(), resource.id()),
        );
        Err(ActionFailure::new(
            "owner_protected",
            "the instance owner's data is never granted out, listed or moved by a plugin",
        ))
    }

    /// The Owner grant on a calendar, address book or playlist stays: the
    /// resource's `owner_id` would disagree with it.
    async fn refuse_pim_owner_change(
        &self,
        ctx: &ActionContext,
        action: &str,
        resource: Resource,
        subject: Subject,
        new_role: Option<Role>,
    ) -> Result<(), ActionFailure> {
        if !ResType::of(resource).is_pim() {
            return Ok(());
        }
        let current_owner = self
            .deps
            .authz
            .list_grants_on_resource(resource)
            .await
            .map_err(failure)?
            .iter()
            .any(|g| g.subject == subject && g.role == Role::Owner);
        if current_owner || new_role == Some(Role::Owner) {
            Self::denied(
                ctx,
                action,
                "pim_owner_fixed",
                format!("{} {}", resource.type_str(), resource.id()),
            );
            return Err(ActionFailure::new(
                "pim_owner_fixed",
                "the owner of a calendar, address book or playlist is not changed through grants",
            ));
        }
        Ok(())
    }

    /// One line per change a plugin made, naming the plugin: the services'
    /// own lines record the actor id as `by`, which only this line ties
    /// back to a plugin.
    fn executed(ctx: &ActionContext, action: &str, detail: &Value) {
        tracing::info!(
            target: "audit",
            event = "plugin.action_executed",
            reason = "granted",
            plugin_id = %ctx.plugin_id,
            actor_id = %ctx.actor_id(),
            action,
            call_id = %ctx.call_id,
            detail = %detail,
            "🔌 plugin action executed"
        );
    }

    // ---- dispatch ---------------------------------------------------------

    async fn run(
        &self,
        name: &str,
        ctx: &ActionContext,
        args: Value,
    ) -> Result<Value, ActionFailure> {
        validate(name, &args).map_err(invalid)?;
        self.authorize(ctx, &required(name, &args)).await?;
        match name {
            // A read: quiet on success, like every other read.
            ACTION_GRANTS_LIST => self.grants_list(ctx, parse(&args)?).await,
            ACTION_LINKS_DISABLE | ACTION_LINKS_ENABLE => {
                let a: UserArg = parse(&args)?;
                self.target(ctx, name, a.user_id).await?;
                let out = if name == ACTION_LINKS_DISABLE {
                    let n = self
                        .deps
                        .shares
                        .disable_links_of(a.user_id)
                        .await
                        .map_err(failure)?;
                    json!({ "disabled": n })
                } else {
                    let n = self
                        .deps
                        .shares
                        .enable_links_of(a.user_id)
                        .await
                        .map_err(failure)?;
                    json!({ "enabled": n })
                };
                Self::executed(ctx, name, &out);
                Ok(out)
            }
            ACTION_GRANTS_SET => {
                let out = self.grants_set(ctx, parse(&args)?).await?;
                Self::executed(ctx, name, &out["grant"]);
                Ok(out)
            }
            ACTION_GRANTS_REVOKE => {
                let out = self.grants_revoke(ctx, parse(&args)?).await?;
                Self::executed(
                    ctx,
                    name,
                    &json!({ "revoked": out["revoked"], "args": args }),
                );
                Ok(out)
            }
            ACTION_ITEMS_MOVE => {
                let out = self.items_move(ctx, parse(&args)?).await?;
                Self::executed(
                    ctx,
                    name,
                    &json!({ "moved": out["moved"], "to": out["to"], "args": args }),
                );
                Ok(out)
            }
            _ => Err(ActionFailure::new("unknown_action", name.to_string())),
        }
    }

    // ---- grants -----------------------------------------------------------

    /// The grants a listing or a revoke filter covers: users' and groups'
    /// only, on the named kinds, by id.
    async fn matching(
        &self,
        subject: Option<SubjRef>,
        granted_by: Option<Uuid>,
        types: &[ResType],
    ) -> Result<Vec<Grant>, ActionFailure> {
        let all = match (subject, granted_by) {
            (Some(s), _) => self
                .deps
                .authz
                .list_incoming_grants(s.subject())
                .await
                .map_err(failure)?,
            (None, Some(u)) => self
                .deps
                .authz
                .list_outgoing_grants(u)
                .await
                .map_err(failure)?,
            (None, None) => vec![],
        };
        let mut out: Vec<Grant> = all
            .into_iter()
            .filter(|g| matches!(g.subject, Subject::User(_) | Subject::Group(_)))
            .filter(|g| granted_by.is_none_or(|u| g.granted_by == u))
            .filter(|g| types.contains(&ResType::of(g.resource)))
            .collect();
        out.sort_by_key(|g| g.id);
        Ok(out)
    }

    async fn grants_list(&self, ctx: &ActionContext, a: ListArgs) -> Result<Value, ActionFailure> {
        self.named(ctx, ACTION_GRANTS_LIST, a.subject, a.granted_by)
            .await?;
        let mut grants = match a.resource {
            Some(r) => {
                let resource = r.resource();
                self.refuse_owner_protected(ctx, ACTION_GRANTS_LIST, resource)
                    .await?;
                let mut g: Vec<Grant> = self
                    .deps
                    .authz
                    .list_grants_on_resource(resource)
                    .await
                    .map_err(failure)?
                    .into_iter()
                    .filter(|g| matches!(g.subject, Subject::User(_) | Subject::Group(_)))
                    .collect();
                g.sort_by_key(|g| g.id);
                g
            }
            None => self.matching(a.subject, a.granted_by, &a.types).await?,
        };
        if let Some(after) = a.after {
            grants.retain(|g| g.id > after);
        }
        let limit = a.limit.unwrap_or(MAX_GRANTS_PER_CALL);
        let next = (grants.len() > limit).then(|| grants[limit - 1].id);
        grants.truncate(limit);
        Ok(json!({
            "grants": grants.iter().map(grant_json).collect::<Vec<_>>(),
            "next": next,
        }))
    }

    async fn grants_set(&self, ctx: &ActionContext, a: SetArgs) -> Result<Value, ActionFailure> {
        let role = a.check().map_err(invalid)?;
        let resource = a.resource.resource();
        let subject = a.subject.subject();
        self.recipient(ctx, ACTION_GRANTS_SET, a.subject).await?;
        self.refuse_owner_protected(ctx, ACTION_GRANTS_SET, resource)
            .await?;
        self.refuse_pim_owner_change(ctx, ACTION_GRANTS_SET, resource, subject, Some(role))
            .await?;
        // `recipient` refused external users, so the late external gate
        // has nothing to catch; it still runs, with the true answer.
        let grant = self
            .deps
            .grant_writes
            .set_role(
                Self::writer(ctx),
                subject,
                false,
                role,
                resource,
                a.expires_at,
            )
            .await
            .map_err(failure)?;
        Ok(json!({ "grant": grant_json(&grant) }))
    }

    async fn grants_revoke(
        &self,
        ctx: &ActionContext,
        a: RevokeArgs,
    ) -> Result<Value, ActionFailure> {
        if let (Some(r), Some(s)) = (a.resource, a.subject) {
            let resource = r.resource();
            let subject = s.subject();
            self.named(ctx, ACTION_GRANTS_REVOKE, Some(s), None).await?;
            let existed = self
                .deps
                .authz
                .list_grants_on_resource(resource)
                .await
                .map_err(failure)?
                .iter()
                .any(|g| g.subject == subject);
            if !existed {
                return Ok(json!({ "revoked": 0, "kept": [], "kept_total": 0, "more": false }));
            }
            self.refuse_pim_owner_change(ctx, ACTION_GRANTS_REVOKE, resource, subject, None)
                .await?;
            self.deps
                .grant_writes
                .revoke(Self::writer(ctx), subject, resource)
                .await
                .map_err(failure)?;
            return Ok(json!({ "revoked": 1, "kept": [], "kept_total": 0, "more": false }));
        }

        let Some(f) = a.filter else {
            return Err(invalid("give resource and subject, or a filter".into()));
        };
        self.named(ctx, ACTION_GRANTS_REVOKE, f.subject, f.granted_by)
            .await?;
        let roles: Vec<Role> = f.roles.iter().filter_map(|r| Role::parse(r)).collect();
        let limit = f.limit.unwrap_or(MAX_GRANTS_PER_CALL);
        let grants: Vec<Grant> = self
            .matching(f.subject, f.granted_by, &f.types)
            .await?
            .into_iter()
            .filter(|g| roles.is_empty() || roles.contains(&g.role))
            .filter(|g| f.after.is_none_or(|a| g.id > a))
            .collect();

        // A refusal (the last owner of a drive, a personal drive, a PIM
        // owner) keeps that grant and goes on: it is the answer for that
        // grant, not a failure of the call. Kept grants count against
        // `limit` too, so one call's work is bounded, and the next call
        // resumes after `next`: without the cursor a page of kept grants
        // would be matched again forever.
        let mut revoked = 0usize;
        let mut kept = Vec::new();
        let mut kept_total = 0usize;
        let more = grants.len() > limit;
        let next = more.then(|| grants[limit - 1].id);
        for g in grants.into_iter().take(limit) {
            let outcome = match self
                .refuse_pim_owner_change(ctx, ACTION_GRANTS_REVOKE, g.resource, g.subject, None)
                .await
            {
                Err(e) => Err(e),
                Ok(()) => self
                    .deps
                    .grant_writes
                    .revoke(Self::writer(ctx), g.subject, g.resource)
                    .await
                    .map_err(failure),
            };
            match outcome {
                Ok(()) => revoked += 1,
                Err(e) if is_outage(&e) => return Err(e),
                Err(e) => {
                    kept_total += 1;
                    if kept.len() < MAX_REPORTED {
                        kept.push(json!({
                            "grant": grant_json(&g),
                            "code": e.code,
                            "message": e.message,
                        }));
                    }
                }
            }
        }
        Ok(json!({
            "revoked": revoked,
            "kept": kept,
            "kept_total": kept_total,
            "more": more,
            "next": next,
        }))
    }

    // ---- moves ------------------------------------------------------------

    /// Whether `folder` is `ancestor` or below it.
    async fn is_within(&self, folder: Uuid, ancestor: Uuid) -> Result<bool, ActionFailure> {
        let mut cur = Some(folder.to_string());
        let ancestor = ancestor.to_string();
        // Bounded: a corrupt parent chain cannot loop this forever.
        for _ in 0..1024 {
            let Some(id) = cur else {
                return Ok(false);
            };
            if id == ancestor {
                return Ok(true);
            }
            cur = self
                .deps
                .folders
                .get_folder(&id)
                .await
                .map_err(failure)?
                .parent_id;
        }
        Err(ActionFailure::new("failed", "folder chain too deep"))
    }

    /// The folder items go into: `to`, or its child named `name` (made if
    /// missing, reused if present).
    async fn destination(
        &self,
        ctx: &ActionContext,
        to: Uuid,
        name: Option<&str>,
    ) -> Result<Uuid, ActionFailure> {
        let Some(name) = name else {
            return Ok(to);
        };
        let to_s = to.to_string();
        let existing = self
            .deps
            .folders
            .list_folders(Some(&to_s))
            .await
            .map_err(failure)?
            .into_iter()
            .find(|f| f.name == name);
        let folder = match existing {
            Some(f) => f,
            None => self
                .deps
                .folders
                .create_folder_as_actor(&to_s, name, ctx.actor_id())
                .await
                .map_err(failure)?,
        };
        Uuid::parse_str(&folder.id).map_err(|_| ActionFailure::new("failed", "bad folder id"))
    }

    /// What `contents_of` holds directly: folders first, then files, at
    /// most one call's worth, and whether more remain.
    async fn contents(&self, c: ContainerRef) -> Result<(Vec<ItemRef>, bool), ActionFailure> {
        let folder = match c.ty {
            ContainerType::Folder => c.id,
            ContainerType::Drive => {
                self.deps
                    .drive_repo
                    .get_by_id(c.id)
                    .await
                    .map_err(|_| ActionFailure::new("not_found", "no such drive"))?
                    .drive
                    .root_folder_id
            }
        };
        let folder_s = folder.to_string();
        let mut items: Vec<ItemRef> = Vec::new();
        for f in self
            .deps
            .folders
            .list_folders(Some(&folder_s))
            .await
            .map_err(failure)?
        {
            if let Ok(id) = Uuid::parse_str(&f.id) {
                items.push(ItemRef {
                    ty: ItemType::Folder,
                    id,
                });
            }
        }
        for f in self
            .deps
            .file_reads
            .list_files(Some(&folder_s))
            .await
            .map_err(failure)?
        {
            if let Ok(id) = Uuid::parse_str(f.id()) {
                items.push(ItemRef {
                    ty: ItemType::File,
                    id,
                });
            }
        }
        let more = items.len() > MAX_ITEMS_PER_CALL;
        items.truncate(MAX_ITEMS_PER_CALL);
        Ok((items, more))
    }

    async fn items_move(&self, ctx: &ActionContext, a: MoveArgs) -> Result<Value, ActionFailure> {
        // The moved rows' `updated_by` (and a created folder's `created_by`)
        // will name the plugin: its principal row must exist first.
        self.deps
            .principals
            .ensure_plugin(&ctx.plugin_id)
            .await
            .map_err(failure)?;
        let (items, more) = match (&a.items, a.contents_of) {
            (Some(items), _) => (items.clone(), false),
            (None, Some(c)) => {
                let anchor = match c.ty {
                    ContainerType::Folder => Resource::Folder(c.id),
                    ContainerType::Drive => Resource::Drive(c.id),
                };
                self.refuse_owner_protected(ctx, ACTION_ITEMS_MOVE, anchor)
                    .await?;
                self.contents(c).await?
            }
            (None, None) => return Err(invalid("give items or contents_of".into())),
        };
        let dest = self
            .destination(ctx, a.to, a.folder_name.as_deref())
            .await?;
        let dest_s = dest.to_string();

        // Like a bulk revoke: a refused item (a name taken, the quota, a
        // drive policy) is reported and the rest go on.
        // An item already at the destination is `unchanged`, not `moved`: a
        // recovered call re-runs what it had done, and counting that as a
        // move told the plugin it had moved things twice.
        let mut moved = 0usize;
        let mut unchanged = 0usize;
        let mut failed = Vec::new();
        let mut failed_total = 0usize;
        for item in items {
            match self.move_one(ctx, item, dest, &dest_s).await {
                Ok(true) => moved += 1,
                Ok(false) => unchanged += 1,
                Err(e) if is_outage(&e) => return Err(e),
                Err(e) => {
                    failed_total += 1;
                    if failed.len() < MAX_REPORTED {
                        let ty = match item.ty {
                            ItemType::File => "file",
                            ItemType::Folder => "folder",
                        };
                        failed.push(json!({
                            "type": ty,
                            "id": item.id,
                            "code": e.code,
                            "message": e.message,
                        }));
                    }
                }
            }
        }
        Ok(json!({
            "moved": moved,
            "unchanged": unchanged,
            "failed": failed,
            "failed_total": failed_total,
            "more": more,
            "to": dest,
        }))
    }

    async fn move_one(
        &self,
        ctx: &ActionContext,
        item: ItemRef,
        dest: Uuid,
        dest_s: &str,
    ) -> Result<bool, ActionFailure> {
        // `true` when this call moved it, `false` when it was already there.
        let id = item.id.to_string();
        match item.ty {
            ItemType::File => {
                self.refuse_owner_protected(ctx, ACTION_ITEMS_MOVE, Resource::File(item.id))
                    .await?;
                // Already there: a re-run of a call that got this far.
                let current = self.deps.file_reads.get_file(&id).await.map_err(failure)?;
                if current.folder_id() == Some(dest_s) {
                    return Ok(false);
                }
                self.deps
                    .files
                    .move_file_as_actor(&id, ctx.actor_id(), dest_s.to_string())
                    .await
                    .map(|_| true)
                    .map_err(failure)
            }
            ItemType::Folder => {
                self.refuse_owner_protected(ctx, ACTION_ITEMS_MOVE, Resource::Folder(item.id))
                    .await?;
                let current = self.deps.folders.get_folder(&id).await.map_err(failure)?;
                if current.parent_id.as_deref() == Some(dest_s) {
                    return Ok(false);
                }
                if self.is_within(dest, item.id).await? {
                    return Err(ActionFailure::new(
                        "refused",
                        "a folder cannot move into itself or below itself",
                    ));
                }
                self.deps
                    .folders
                    .move_folder_as_actor(&id, ctx.actor_id(), dest_s.to_string())
                    .await
                    .map(|_| true)
                    .map_err(failure)
            }
        }
    }
}

/// One registered action: its name and the shared service.
struct Action {
    name: &'static str,
    svc: Arc<PluginActionService>,
}

#[async_trait]
impl PluginAction for Action {
    fn name(&self) -> &'static str {
        self.name
    }

    fn mutating(&self) -> bool {
        self.name != ACTION_GRANTS_LIST
    }

    fn validate(&self, args: &Value) -> Result<(), String> {
        validate(self.name, args)
    }

    fn permissions(&self) -> Vec<&'static str> {
        all_permissions(self.name)
    }

    fn required(&self, args: &Value) -> Vec<&'static str> {
        required(self.name, args)
    }

    async fn execute(&self, ctx: &ActionContext, args: Value) -> Result<Value, ActionFailure> {
        self.svc.run(self.name, ctx, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::plugin_ports::{KNOWN_PERMISSIONS, plugin_actor_id};

    #[test]
    fn a_plugins_actor_id_is_stable_and_never_a_random_users() {
        let a = plugin_actor_id("com.example.a");
        assert_eq!(a, plugin_actor_id("com.example.a"));
        assert_ne!(a, plugin_actor_id("com.example.b"));
        // v8 (custom): never equal to a v4 or v7 user id.
        assert_eq!(a.get_version_num(), 8);
    }

    // A permission a manifest can declare but no action needs would let an
    // admin grant something that does nothing. Every non-test permission is
    // needed by some action here, and every one an action needs is known.
    #[test]
    fn every_known_permission_is_needed_by_an_action() {
        let mut known: Vec<&str> = KNOWN_PERMISSIONS
            .iter()
            .copied()
            .filter(|p| !p.starts_with("test."))
            .collect();
        known.sort();
        let needed: Vec<&str> = ACTIONS
            .iter()
            .flat_map(|a| all_permissions(a))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(needed, known);
    }

    // The split by kind is the admin's lever: a plugin granted files only
    // must not reach calendars through the same action, and a call spanning
    // both needs both.
    #[test]
    fn a_call_needs_the_permission_of_every_kind_it_touches() {
        let set_file = json!({
            "resource": { "type": "file", "id": Uuid::nil() },
            "subject": { "type": "user", "id": Uuid::nil() },
            "role": "viewer"
        });
        assert_eq!(
            required(ACTION_GRANTS_SET, &set_file),
            vec![PERM_GRANTS_WRITE_FILES]
        );
        let set_cal = json!({
            "resource": { "type": "calendar", "id": Uuid::nil() },
            "subject": { "type": "user", "id": Uuid::nil() },
            "role": "viewer"
        });
        assert_eq!(
            required(ACTION_GRANTS_SET, &set_cal),
            vec![PERM_GRANTS_WRITE_PIM]
        );
        let both = json!({ "filter": {
            "granted_by": Uuid::nil(), "types": ["folder", "playlist", "file"]
        }});
        assert_eq!(
            required(ACTION_GRANTS_REVOKE, &both),
            vec![PERM_GRANTS_WRITE_FILES, PERM_GRANTS_WRITE_PIM]
        );
        let list = json!({ "subject": { "type": "group", "id": Uuid::nil() }, "types": ["drive"] });
        assert_eq!(
            required(ACTION_GRANTS_LIST, &list),
            vec![PERM_GRANTS_READ_FILES]
        );
        // Garbage needs everything: it is refused anyway, never cheaper.
        assert_eq!(
            required(ACTION_GRANTS_SET, &json!({ "nope": 1 })),
            vec![PERM_GRANTS_WRITE_FILES, PERM_GRANTS_WRITE_PIM]
        );
    }

    #[test]
    fn argument_shapes_are_checked_at_submission() {
        let ok = |n, v: Value| validate(n, &v).is_ok();
        // One form, never two.
        assert!(!ok(
            ACTION_GRANTS_LIST,
            json!({ "granted_by": Uuid::nil(), "resource": { "type": "file", "id": Uuid::nil() } })
        ));
        // A listing by person names its kinds.
        assert!(!ok(
            ACTION_GRANTS_LIST,
            json!({ "granted_by": Uuid::nil() })
        ));
        // Tokens are links, not grants.
        assert!(!ok(
            ACTION_GRANTS_SET,
            json!({ "resource": { "type": "file", "id": Uuid::nil() },
                    "subject": { "type": "token", "id": Uuid::nil() }, "role": "viewer" })
        ));
        assert!(!ok(
            ACTION_GRANTS_SET,
            json!({ "resource": { "type": "file", "id": Uuid::nil() },
                    "subject": { "type": "user", "id": Uuid::nil() }, "role": "admin" })
        ));
        assert!(!ok(
            ACTION_GRANTS_REVOKE,
            json!({ "filter": { "types": ["file"] } })
        ));
        assert!(!ok(
            ACTION_ITEMS_MOVE,
            json!({ "items": [], "to": Uuid::nil() })
        ));
        assert!(ok(
            ACTION_ITEMS_MOVE,
            json!({ "contents_of": { "type": "drive", "id": Uuid::nil() },
                    "to": Uuid::nil(), "folder_name": "From Alice" })
        ));
    }

    #[test]
    fn service_errors_keep_stable_codes() {
        let nf = DomainError::not_found("Drive", "x");
        assert_eq!(failure(nf).code, "not_found");
        let ns = DomainError::operation_not_supported("Drive", "personal");
        assert_eq!(failure(ns).code, "not_supported");
    }
}
