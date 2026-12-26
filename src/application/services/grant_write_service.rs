//! The one write path for role grants, for a caller who has ALREADY been
//! authorized some way other than the HTTP grant handlers: today a plugin
//! holding a `grants.write:*` permission (`plugin_actions.rs`).
//!
//! What it adds is everything a grant write must respect whoever asks:
//! - the owning drive's policies, through
//!   [`DriveManagementService::refuse_grant_by_policy`], the same check
//!   every `/api/grants` door runs, so a policy added there applies here;
//! - for drive grants, the drive service: the personal-drive guard and the
//!   last-owner guard, which apply under the admin bypass too;
//! - on revoke, the live-session eviction (`AuthzChanged`), so a user who
//!   just lost access drops out of a folder or a collab session at once.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::message_bus_ports::{MessageBus, MessageBusEvent, Topic};
use crate::application::services::drive_management_service::DriveManagementService;
use crate::domain::errors::DomainError;
use crate::domain::services::authorization::{Grant, Resource, Role, Subject};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// Who is writing, as the services below record it.
#[derive(Clone, Copy, Debug)]
pub struct GrantWriter {
    /// Recorded as `granted_by` and as the audit lines' `by`: a user id, or
    /// a plugin's actor id.
    pub id: Uuid,
    /// Skip the drive service's per-drive `Manage` check (the caller was
    /// authorized some other way). Never skips its guards.
    pub via_admin: bool,
}

pub struct GrantWriteService {
    authz: Arc<PgAclEngine>,
    drives: Arc<DriveManagementService>,
    bus: Arc<dyn MessageBus>,
}

impl GrantWriteService {
    pub fn new(
        authz: Arc<PgAclEngine>,
        drives: Arc<DriveManagementService>,
        bus: Arc<dyn MessageBus>,
    ) -> Self {
        Self { authz, drives, bus }
    }

    /// The drive policies, then the write. A drive grant goes through the
    /// drive service, which runs the same policy check itself before its
    /// guards, so it is not run twice.
    pub async fn set_role(
        &self,
        writer: GrantWriter,
        subject: Subject,
        role: Role,
        resource: Resource,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Grant, DomainError> {
        if let Resource::Drive(drive_id) = resource {
            return self
                .drives
                .set_member_role(
                    writer.id,
                    writer.via_admin,
                    drive_id,
                    subject,
                    role,
                    expires_at,
                )
                .await;
        }
        self.drives
            .refuse_grant_by_policy(writer.id, resource, Some(subject), expires_at)
            .await?;
        self.authz
            .set_role(writer.id, subject, role, resource, expires_at)
            .await
    }

    /// Revoke `subject`'s role on `resource`, then evict any live session
    /// that relied on it. Idempotent.
    ///
    /// A drive grant goes through the drive service FIRST, which checks
    /// `Manage` (unless `via_admin`) and the guards, and only then deletes.
    /// `DELETE /api/grants/{id}` used to delete the row before asking the
    /// drive service, so a refusal came after the grant was already gone: a
    /// drive Viewer, who can list member grant ids, could remove an Owner.
    pub async fn revoke(
        &self,
        writer: GrantWriter,
        subject: Subject,
        resource: Resource,
    ) -> Result<(), DomainError> {
        if let Resource::Drive(drive_id) = resource {
            self.drives
                .remove_member(writer.id, writer.via_admin, drive_id, subject)
                .await?;
        } else {
            self.authz.clear_role(subject, resource).await?;
        }
        self.evict(subject, resource);
        Ok(())
    }

    /// The revoke committed: a WS session that had the user subscribed to
    /// the resource gets `AuthzChanged` and drops it. Silent for groups and
    /// tokens (no live sessions to notify; group expansion is Phase-B), and
    /// for drive and PIM resources (no topic carries them). A folder revoke
    /// does not reach collab sessions on files below it.
    fn evict(&self, subject: Subject, resource: Resource) {
        let Subject::User(user) = subject else {
            return;
        };
        let (affected_folders, affected_files) = match resource {
            Resource::Folder(id) => (vec![id], vec![]),
            Resource::File(id) => (vec![], vec![id]),
            _ => return,
        };
        self.bus.publish(
            &Topic::UserAuthz(user),
            MessageBusEvent::AuthzChanged {
                affected_folders,
                affected_files,
            },
        );
    }
}
