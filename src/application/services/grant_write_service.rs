//! The one write path for role grants, for a caller who has ALREADY been
//! authorized: a user holding `Share` (`/api/grants`), or a plugin holding
//! a `grants.write:*` permission (`plugin_actions.rs`).
//!
//! What it adds is everything a grant write must respect whoever asks:
//! - the owning drive's policies (`forbid_sharing`, `forbid_public_links`,
//!   `forbid_external_sharing`), for file and folder grants;
//! - for drive grants, the drive service: the personal-drive guard and the
//!   last-owner guard, which apply under the admin bypass too;
//! - on revoke, the live-session eviction (`AuthzChanged`), so a user who
//!   just lost access drops out of a folder or a collab session at once.
//!
//! The gates are separate steps because `POST /api/grants` must refuse
//! BEFORE it provisions an external user for an email invite, and resolves
//! the subject only after; [`GrantWriteService::set_role`] runs them all, in
//! order, for a caller that has its subject already.
//!
//! Not here: `PUT /api/grants/role` still writes without the drive policies
//! (a role change on a file in a `forbid_sharing` drive is accepted). That
//! is older than this module and is recorded in
//! docs/plan/plugin-actions-and-permissions.md § Step 6.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::message_bus_ports::{MessageBus, MessageBusEvent, Topic};
use crate::application::services::drive_management_service::DriveManagementService;
use crate::domain::entities::drive::{
    DrivePolicies, ExternalSharingGateContext, PublicLinkGateContext, SharingGateContext,
};
use crate::domain::errors::DomainError;
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::services::authorization::{Grant, Resource, Role, Subject};
use crate::infrastructure::repositories::pg::DrivePgRepository;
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
    drive_repo: Arc<DrivePgRepository>,
    drives: Arc<DriveManagementService>,
    bus: Arc<dyn MessageBus>,
}

impl GrantWriteService {
    pub fn new(
        authz: Arc<PgAclEngine>,
        drive_repo: Arc<DrivePgRepository>,
        drives: Arc<DriveManagementService>,
        bus: Arc<dyn MessageBus>,
    ) -> Self {
        Self {
            authz,
            drive_repo,
            drives,
            bus,
        }
    }

    /// The policies of the drive `resource` lives in. Calendars, address
    /// books and playlists live outside any drive: no drive policy applies
    /// to them, so they get the empty bag.
    pub async fn policies_for(&self, resource: Resource) -> Result<DrivePolicies, DomainError> {
        let r = match resource {
            Resource::File(id) => self.drive_repo.get_policies_for_file(id).await,
            Resource::Folder(id) => self.drive_repo.get_policies_for_folder(id).await,
            Resource::Drive(id) => self
                .drive_repo
                .get_by_id(id)
                .await
                .map(|d| d.drive.typed_policies()),
            Resource::Calendar(_) | Resource::AddressBook(_) | Resource::Playlist(_) => {
                Ok(DrivePolicies::default())
            }
        };
        r.map_err(|e| DomainError::internal_error("Drive", format!("drive policy lookup: {e:?}")))
    }

    /// The gates that need only the resource: `forbid_sharing` for a file
    /// or folder (a drive grant is membership, not sharing), and
    /// `forbid_public_links` for a token subject.
    pub fn refuse_early(
        policies: &DrivePolicies,
        writer: GrantWriter,
        resource: Resource,
        subject_is_token: bool,
    ) -> Result<(), DomainError> {
        if !matches!(resource, Resource::Drive(_)) {
            policies.refuse_sharing(SharingGateContext {
                caller_id: writer.id,
                resource_type: resource.type_str(),
                resource_id: resource.id(),
            })?;
        }
        if subject_is_token {
            policies.refuse_public_links(PublicLinkGateContext {
                caller_id: writer.id,
                item_type: resource.type_str(),
                item_id: resource.id(),
            })?;
        }
        Ok(())
    }

    /// `forbid_external_sharing` once the subject is known. Drive grants are
    /// checked by the drive service itself (`stage = "drive_member"`).
    pub fn refuse_external(
        policies: &DrivePolicies,
        writer: GrantWriter,
        resource: Resource,
        subject: Subject,
        subject_is_external: bool,
    ) -> Result<(), DomainError> {
        if matches!(resource, Resource::Drive(_)) || !matches!(subject, Subject::User(_)) {
            return Ok(());
        }
        policies.refuse_external_sharing(
            subject,
            subject_is_external,
            ExternalSharingGateContext {
                caller_id: writer.id,
                stage: "late_user",
                drive_id: None,
                resource_type: Some(resource.type_str()),
                resource_id: Some(resource.id()),
            },
        )
    }

    /// The write itself, after the gates. Drive grants go through the drive
    /// service, so its guards apply whichever endpoint asked.
    pub async fn write(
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
        self.authz
            .set_role(writer.id, subject, role, resource, expires_at)
            .await
    }

    /// Every gate, then the write: for a caller whose subject is resolved.
    pub async fn set_role(
        &self,
        writer: GrantWriter,
        subject: Subject,
        subject_is_external: bool,
        role: Role,
        resource: Resource,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Grant, DomainError> {
        let policies = self.policies_for(resource).await?;
        Self::refuse_early(
            &policies,
            writer,
            resource,
            matches!(subject, Subject::Token(_)),
        )?;
        Self::refuse_external(&policies, writer, resource, subject, subject_is_external)?;
        self.write(writer, subject, role, resource, expires_at)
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
