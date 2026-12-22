//! The actions a plugin may `call` to deprovision a user
//! (docs/plan/plugin-actions-and-permissions.md § Events and actions, step 6).
//!
//! **Who is acting.** A plugin, never a user and never an admin. Its
//! authority is exactly the actions the admin granted it, re-checked HERE at
//! execution ([`PluginGrantPort`]): the host checked at submission, but a
//! call runs after the run that made it, and a revocation in between must
//! win. Where an existing service needs a caller id (`granted_by`, an audit
//! line's `by`), the plugin's actor id stands in ([`ActionContext::actor_id`]),
//! which is never a row in `auth.users`.
//!
//! **What is never relaxed**, whatever a plugin was granted:
//! - the instance Owner is never a target (`target_is_owner`);
//! - a drive is never left without an owner (the drive service's last-owner
//!   guard, which the admin bypass used here does not skip);
//! - a recipient is an active internal user (`bad_recipient`);
//! - drive-scope grants are not "shares": `shares.revoke_outgoing` touches
//!   file and folder grants only, so it cannot strip a drive's owner.
//!
//! Every action is idempotent (a retried run with the same key gets the
//! same call; a new key repeats a no-op), and reports what it changed.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::plugin_ports::{
    ACTION_DRIVE_REASSIGN_OWNER, ACTION_DRIVE_REMOVE_MEMBER, ACTION_LINKS_DISABLE,
    ACTION_LINKS_ENABLE, ACTION_SHARES_REVOKE_OUTGOING, ActionContext, ActionFailure, PluginAction,
    PluginGrantPort,
};
use crate::application::services::drive_management_service::DriveManagementService;
use crate::domain::entities::user::{User, UserRole};
use crate::domain::errors::{DomainError, ErrorKind};
use crate::domain::repositories::user_repository::UserRepository;
use crate::domain::services::authorization::{Resource, Role, Subject};
use crate::infrastructure::repositories::pg::SharePgRepository;
use crate::infrastructure::repositories::pg::UserPgRepository;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// Every action this service runs.
pub const ACTIONS: [&str; 5] = [
    ACTION_LINKS_DISABLE,
    ACTION_LINKS_ENABLE,
    ACTION_SHARES_REVOKE_OUTGOING,
    ACTION_DRIVE_REMOVE_MEMBER,
    ACTION_DRIVE_REASSIGN_OWNER,
];

/// What the deprovisioning actions run on.
pub struct PluginActionDeps {
    pub grants: Arc<dyn PluginGrantPort>,
    pub shares: Arc<SharePgRepository>,
    pub authz: Arc<PgAclEngine>,
    pub drives: Arc<DriveManagementService>,
    pub users: Arc<UserPgRepository>,
}

/// The service behind every deprovisioning action.
pub struct PluginActionService {
    deps: PluginActionDeps,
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

    // ---- authorization ----------------------------------------------------

    /// The grant, now. The host checked it when the call was made; this is
    /// the check that counts, because the call runs later.
    async fn authorize(&self, ctx: &ActionContext, permission: &str) -> Result<(), ActionFailure> {
        match self
            .deps
            .grants
            .is_granted(&ctx.plugin_id, permission)
            .await
        {
            Ok(true) => Ok(()),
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
                Err(ActionFailure::new(
                    "permission_denied",
                    format!("'{permission}' is not granted"),
                ))
            }
            Err(e) => Err(ActionFailure::new("unavailable", e)),
        }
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
            tracing::info!(
                target: "audit",
                event = "plugin.action_denied",
                reason = "target_is_owner",
                plugin_id = %ctx.plugin_id,
                action,
                target_id = %id,
                call_id = %ctx.call_id,
                "👮🏻‍♂️ plugin action refused: the instance owner is never a target"
            );
            return Err(ActionFailure::new(
                "target_is_owner",
                "the instance owner cannot be the target of a plugin action",
            ));
        }
        Ok(user)
    }

    /// A user something is handed TO: active and internal, or nothing is
    /// handed over.
    async fn recipient(
        &self,
        ctx: &ActionContext,
        action: &str,
        id: Uuid,
    ) -> Result<(), ActionFailure> {
        let ok = match self.deps.users.get_user_by_id(id).await {
            Ok(u) => u.is_active() && !u.is_external(),
            Err(_) => false,
        };
        if ok {
            return Ok(());
        }
        tracing::info!(
            target: "audit",
            event = "plugin.action_denied",
            reason = "bad_recipient",
            plugin_id = %ctx.plugin_id,
            action,
            recipient_id = %id,
            call_id = %ctx.call_id,
            "👮🏻‍♂️ plugin action refused: the recipient is not an active internal user"
        );
        Err(ActionFailure::new(
            "bad_recipient",
            "the recipient must be an active internal user",
        ))
    }

    /// One line per change a plugin made, naming the plugin: the drive and
    /// share services' own lines record the actor id as `by`, which only
    /// this line ties back to a plugin.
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

    // ---- the actions ------------------------------------------------------

    async fn run(
        &self,
        name: &str,
        ctx: &ActionContext,
        args: Value,
    ) -> Result<Value, ActionFailure> {
        self.authorize(ctx, name).await?;
        let out = match name {
            ACTION_LINKS_DISABLE => {
                let a: UserArg = parse(args)?;
                self.target(ctx, name, a.user_id).await?;
                let n = self
                    .deps
                    .shares
                    .disable_links_of(a.user_id)
                    .await
                    .map_err(failure)?;
                json!({ "disabled": n })
            }
            ACTION_LINKS_ENABLE => {
                let a: UserArg = parse(args)?;
                self.target(ctx, name, a.user_id).await?;
                let n = self
                    .deps
                    .shares
                    .enable_links_of(a.user_id)
                    .await
                    .map_err(failure)?;
                json!({ "enabled": n })
            }
            ACTION_SHARES_REVOKE_OUTGOING => {
                let a: UserArg = parse(args)?;
                self.target(ctx, name, a.user_id).await?;
                json!({ "revoked": self.revoke_outgoing(a.user_id).await? })
            }
            ACTION_DRIVE_REMOVE_MEMBER => {
                let a: DriveUserArg = parse(args)?;
                self.target(ctx, name, a.user_id).await?;
                self.deps
                    .drives
                    .remove_member(ctx.actor_id(), true, a.drive_id, Subject::User(a.user_id))
                    .await
                    .map_err(failure)?;
                json!({ "removed": true })
            }
            ACTION_DRIVE_REASSIGN_OWNER => {
                let a: ReassignArg = parse(args)?;
                if a.from == a.to {
                    return Err(ActionFailure::new(
                        "invalid_args",
                        "from and to are the same user",
                    ));
                }
                self.target(ctx, name, a.from).await?;
                self.recipient(ctx, name, a.to).await?;
                self.reassign_owner(ctx, a).await?;
                json!({ "reassigned": true })
            }
            _ => return Err(ActionFailure::new("unknown_action", name.to_string())),
        };
        Self::executed(ctx, name, &out);
        Ok(out)
    }

    /// Revoke the file and folder grants `user` gave other users and
    /// groups. Links (token grants) are `links.*`; drive membership is
    /// `drive.*`, where the last-owner guard lives.
    async fn revoke_outgoing(&self, user: Uuid) -> Result<u64, ActionFailure> {
        let grants = self
            .deps
            .authz
            .list_outgoing_grants(user)
            .await
            .map_err(failure)?;
        let mut n = 0;
        for g in grants {
            let person = matches!(g.subject, Subject::User(_) | Subject::Group(_));
            let item = matches!(g.resource, Resource::File(_) | Resource::Folder(_));
            if person && item {
                self.deps.authz.revoke(g.id).await.map_err(failure)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// `to` becomes an owner of the drive, then `from` leaves it. In that
    /// order, so the drive has an owner at every step; both steps are
    /// idempotent, so a call interrupted between them is finished by the
    /// next.
    async fn reassign_owner(
        &self,
        ctx: &ActionContext,
        a: ReassignArg,
    ) -> Result<(), ActionFailure> {
        // The engine, not `list_members`: that one asks the CALLER for
        // `Read` on the drive, and a plugin holds no drive role.
        let members = self
            .deps
            .authz
            .list_grants_on_resource(Resource::Drive(a.drive_id))
            .await
            .map_err(failure)?;
        let from_is_owner = members
            .iter()
            .any(|g| g.subject == Subject::User(a.from) && g.role == Role::Owner);
        if !from_is_owner {
            return Err(ActionFailure::new(
                "not_an_owner",
                "from is not an owner of this drive",
            ));
        }
        self.deps
            .drives
            .set_member_role(
                ctx.actor_id(),
                true,
                a.drive_id,
                Subject::User(a.to),
                Role::Owner,
                None,
            )
            .await
            .map_err(failure)?;
        self.deps
            .drives
            .remove_member(ctx.actor_id(), true, a.drive_id, Subject::User(a.from))
            .await
            .map_err(failure)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserArg {
    user_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DriveUserArg {
    drive_id: Uuid,
    user_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReassignArg {
    drive_id: Uuid,
    from: Uuid,
    to: Uuid,
}

fn parse<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, ActionFailure> {
    serde_json::from_value(args).map_err(|e| ActionFailure::new("invalid_args", e.to_string()))
}

/// A service refusal as the plugin sees it. The codes are stable; the
/// message is the service's.
fn failure(e: DomainError) -> ActionFailure {
    let code = match e.kind {
        ErrorKind::NotFound => "not_found",
        ErrorKind::AccessDenied => "refused",
        ErrorKind::InvalidInput | ErrorKind::AlreadyExists => "refused",
        ErrorKind::UnsupportedOperation | ErrorKind::NotImplemented => "not_supported",
        ErrorKind::Timeout | ErrorKind::TransientBackend => "unavailable",
        _ => "failed",
    };
    ActionFailure::new(code, e.message)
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
        true
    }

    fn validate(&self, args: &Value) -> Result<(), String> {
        let r = match self.name {
            ACTION_DRIVE_REMOVE_MEMBER => parse::<DriveUserArg>(args.clone()).map(|_| ()),
            ACTION_DRIVE_REASSIGN_OWNER => parse::<ReassignArg>(args.clone()).map(|_| ()),
            _ => parse::<UserArg>(args.clone()).map(|_| ()),
        };
        r.map_err(|f| f.message)
    }

    async fn execute(&self, ctx: &ActionContext, args: Value) -> Result<Value, ActionFailure> {
        self.svc.run(self.name, ctx, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugins_actor_id_is_stable_and_never_a_random_users() {
        let a = crate::application::ports::plugin_ports::plugin_actor_id("com.example.a");
        assert_eq!(
            a,
            crate::application::ports::plugin_ports::plugin_actor_id("com.example.a")
        );
        assert_ne!(
            a,
            crate::application::ports::plugin_ports::plugin_actor_id("com.example.b")
        );
        // v8 (custom): never equal to a v4 or v7 user id.
        assert_eq!(a.get_version_num(), 8);
    }

    // A permission a manifest can declare but nothing executes would let an
    // admin grant something that does nothing (and every call would fail as
    // `unknown_action`). Every non-test permission is one of these actions.
    #[test]
    fn every_known_permission_has_an_action() {
        let known: Vec<&str> = crate::application::ports::plugin_ports::KNOWN_PERMISSIONS
            .iter()
            .copied()
            .filter(|p| !p.starts_with("test."))
            .collect();
        let mut ours = ACTIONS.to_vec();
        ours.sort();
        let mut known = known;
        known.sort();
        assert_eq!(ours, known);
    }

    #[test]
    fn service_errors_keep_stable_codes() {
        let nf = DomainError::not_found("Drive", "x");
        assert_eq!(failure(nf).code, "not_found");
        let ns = DomainError::operation_not_supported("Drive", "personal");
        assert_eq!(failure(ns).code, "not_supported");
    }
}
