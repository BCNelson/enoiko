//! `GET /api/principals/{id}`: who an author id is. See
//! `application/services/principal_service.rs`.

use serde::Serialize;
use utoipa::ToSchema;

use super::user_dto::PublicUserDto;
use crate::application::ports::principal_ports::PluginPrincipal;

/// The author behind an id from `created_by`, `updated_by` or
/// `content_modified_by`: a person, or a plugin acting under its own
/// permissions. Tagged by `kind`, so a client branches on it before reading
/// the rest.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrincipalDto {
    /// Exactly what `GET /api/users/{id}` returns, under the same rule.
    User(PublicUserDto),
    Plugin(PluginPrincipalDto),
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginPrincipalDto {
    /// The plugin's actor id: the value its author columns hold.
    pub id: String,
    /// The manifest id.
    pub plugin_id: String,
    /// The manifest name when the plugin last loaded.
    pub name: String,
    /// Uninstalled since. Its past work still names it.
    pub removed: bool,
}

impl From<PluginPrincipal> for PluginPrincipalDto {
    fn from(p: PluginPrincipal) -> Self {
        Self {
            id: p.id.to_string(),
            plugin_id: p.plugin_id,
            name: p.name,
            removed: p.removed,
        }
    }
}
