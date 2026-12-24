//! Principals: whoever can be recorded as the author of a change.
//!
//! A user, or a plugin acting under its own permissions. Author columns
//! (`created_by`, `updated_by`, `content_modified_by` on files and folders)
//! reference `auth.principals`, not `auth.users`, so a plugin's work names
//! the plugin without the plugin ever being a user: no query that lists,
//! counts, searches or authenticates users can see one. Schema and the
//! reasons for it: `migrations/20261224120000_principals.sql`.
//!
//! A user's row is kept by triggers on `auth.users`; nothing here writes
//! one. A plugin's row is registered when the plugin loads and is never
//! deleted: an uninstall marks it removed, so history still names it.

use async_trait::async_trait;
use uuid::Uuid;

use crate::domain::errors::DomainError;

/// One author, as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// A user; their profile is `auth.users`, read through the user
    /// services and their visibility rules.
    User(Uuid),
    Plugin(PluginPrincipal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPrincipal {
    /// The plugin's actor id (`plugin_actor_id`).
    pub id: Uuid,
    /// The manifest id.
    pub plugin_id: String,
    /// The manifest name when the plugin last loaded.
    pub name: String,
    /// Uninstalled since; its past work still names it.
    pub removed: bool,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait PrincipalRegistry: Send + Sync + 'static {
    /// Record a loaded plugin under its actor id, with its current name;
    /// a reinstall of a removed id is the same principal again. Idempotent.
    /// Returns the actor id.
    async fn register_plugin(&self, plugin_id: &str, name: &str) -> Result<Uuid, DomainError>;

    /// Make sure a plugin has a row before something records it as an
    /// author, without touching one that exists (so not its name). The
    /// manager registers plugins as they load, but logs rather than fails
    /// when that write fails; this is what keeps such a plugin's writes from
    /// failing on the foreign key. A row made here is named after the
    /// plugin id until the next load renames it. Returns the actor id.
    async fn ensure_plugin(&self, plugin_id: &str) -> Result<Uuid, DomainError>;

    /// Mark a plugin uninstalled. Its row stays: author columns that name
    /// it keep naming it. No-op for an id never registered.
    async fn retire_plugin(&self, plugin_id: &str) -> Result<(), DomainError>;

    /// The principal behind an author id, or `None` for an id that is no
    /// principal (a deleted user: their author columns are NULL anyway).
    async fn get(&self, id: Uuid) -> Result<Option<Principal>, DomainError>;
}
