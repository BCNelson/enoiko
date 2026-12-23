//! DTOs for the admin plugin-management API.

use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::application::ports::plugin_ports::{
    DeliveryInfo, DeliveryState, GrantState, LimitInfo, LogEntry, LogPage, PermissionInfo,
    PluginInfo, RetentionSettings, SettingInfo, UpgradeMode,
};
use std::collections::BTreeMap;

/// A single installed plugin as returned by `GET /api/admin/plugins`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginInfoDto {
    pub id: String,
    pub name: String,
    pub version: String,
    pub abi: u32,
    /// Events the plugin subscribes to (e.g. `file.uploaded`).
    pub subscriptions: Vec<String>,
    /// The admin's switch.
    pub enabled: bool,
    /// Whether events reach it: enabled, and every required permission granted.
    pub active: bool,
    /// What the running version declares, with the admin's decision on each.
    pub permissions: Vec<PluginPermissionDto>,
    /// Required permissions not granted; non-empty keeps the plugin inactive.
    pub missing_required: Vec<String>,
    /// An upgrade waiting for approval.
    pub held_upgrade: Option<PluginHeldUpgradeDto>,
    /// `hold` | `apply_denied`, or `null` for the instance default.
    pub upgrade_mode_override: Option<UpgradeMode>,
    /// The mode in force.
    pub upgrade_mode: UpgradeMode,
    /// Each limit: instance default, author's recommendation, admin
    /// override, instance ceiling, and what runs use.
    pub limits: Vec<PluginLimitDto>,
    /// The `[settings]` form, field by field.
    pub settings: Vec<PluginSettingDto>,
}

/// One limit of one plugin.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginLimitDto {
    /// `memory_pages`, `run_fuel`, `run_timeout_ms`, `action_timeout_ms`,
    /// `fuel_refill_per_s`, `fuel_capacity`, `max_concurrent`, `max_inflight`.
    pub key: String,
    pub default: u64,
    pub recommended: Option<u64>,
    #[serde(rename = "override")]
    pub override_value: Option<u64>,
    pub ceiling: u64,
    pub effective: u64,
    /// The value asked for is above the ceiling, so `effective` is lower
    /// than what the plugin should have.
    pub capped: bool,
    /// The environment variable that raises the ceiling.
    pub ceiling_setting: String,
    /// The admin's override is below the author's recommendation.
    pub below_recommendation: bool,
}

impl From<LimitInfo> for PluginLimitDto {
    fn from(l: LimitInfo) -> Self {
        Self {
            key: l.key,
            default: l.default,
            recommended: l.recommended,
            override_value: l.override_value,
            ceiling: l.ceiling,
            effective: l.effective,
            capped: l.capped,
            ceiling_setting: l.ceiling_setting,
            below_recommendation: l.below_recommendation,
        }
    }
}

/// One `[settings]` field: a schema the admin UI renders as a form, never
/// plugin-supplied markup.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginSettingDto {
    pub key: String,
    /// `string` | `integer` | `boolean` | `choice` | `user` | `group`.
    #[serde(rename = "type")]
    pub kind: String,
    pub label: String,
    /// The allowed values of a `choice`.
    pub options: Vec<String>,
    #[schema(value_type = Option<Object>)]
    pub default: Option<serde_json::Value>,
    /// What the plugin reads.
    #[schema(value_type = Object)]
    pub value: serde_json::Value,
    pub is_set: bool,
    /// The stored value no longer fits the field (an upgrade changed it).
    pub stored_invalid: bool,
}

impl From<SettingInfo> for PluginSettingDto {
    fn from(s: SettingInfo) -> Self {
        Self {
            key: s.key,
            kind: s.kind,
            label: s.label,
            options: s.options,
            default: s.default,
            value: s.value,
            is_set: s.is_set,
            stored_invalid: s.stored_invalid,
        }
    }
}

/// Request body for `PUT /api/admin/plugins/{id}/limits`: each key set to
/// a value, or to `null` to drop the override. Keys left out are unchanged.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetPluginLimitsDto {
    pub limits: BTreeMap<String, Option<u64>>,
}

/// Request body for `PUT /api/admin/plugins/{id}/settings`: each key set to
/// a value, or to `null` to return it to its default. Keys left out are
/// unchanged.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetPluginSettingsDto {
    #[schema(value_type = Object)]
    pub settings: serde_json::Map<String, serde_json::Value>,
}

/// One declared permission and the admin's decision on it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginPermissionDto {
    pub name: String,
    /// The author's explanation, shown at consent.
    pub reason: String,
    pub required: bool,
    /// `granted` | `denied` | `undecided` (counts as denied).
    pub grant: GrantState,
    /// Reaches every user's data (`grants.write:*`, `items.move`); the
    /// admin page warns beside it.
    pub broad: bool,
}

/// A stored version that is not running yet.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginHeldUpgradeDto {
    pub version: String,
    /// Only the permissions the running version does not declare.
    pub new_permissions: Vec<PluginPermissionDto>,
}

impl From<PermissionInfo> for PluginPermissionDto {
    fn from(p: PermissionInfo) -> Self {
        Self {
            name: p.name,
            reason: p.reason,
            required: p.required,
            grant: p.grant,
            broad: p.broad,
        }
    }
}

impl From<PluginInfo> for PluginInfoDto {
    fn from(p: PluginInfo) -> Self {
        Self {
            id: p.id,
            name: p.name,
            version: p.version,
            abi: p.abi,
            subscriptions: p.subscriptions,
            enabled: p.enabled,
            active: p.active,
            permissions: p.permissions.into_iter().map(Into::into).collect(),
            missing_required: p.missing_required,
            held_upgrade: p.held_upgrade.map(|h| PluginHeldUpgradeDto {
                version: h.version,
                new_permissions: h.new_permissions.into_iter().map(Into::into).collect(),
            }),
            upgrade_mode_override: p.upgrade_mode_override,
            upgrade_mode: p.upgrade_mode,
            limits: p.limits.into_iter().map(Into::into).collect(),
            settings: p.settings.into_iter().map(Into::into).collect(),
        }
    }
}

/// Request body for `PUT /api/admin/plugins/{id}/permissions/{permission}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetPluginPermissionDto {
    pub granted: bool,
}

/// Request body for `POST /api/admin/plugins/{id}/upgrade/approve`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ApprovePluginUpgradeDto {
    /// New permissions to grant; every other new one is denied.
    #[serde(default)]
    pub grant: Vec<String>,
}

/// Request body for `PUT /api/admin/plugins/{id}/upgrade-mode`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetPluginUpgradeModeDto {
    /// `hold`, `apply_denied`, or `null` to use the instance default.
    pub mode: Option<UpgradeMode>,
}

/// Request body for `PUT /api/admin/plugins/{id}/enabled`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetEnabledDto {
    pub enabled: bool,
}

/// A single structured log entry as returned by the admin log viewer / stream.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginLogEntryDto {
    /// RFC 3339 timestamp.
    pub ts: String,
    pub invocation_id: String,
    /// `"plugin"` (plugin-emitted line) or `"outcome"` (host invocation result).
    pub kind: String,
    /// `debug` | `info` | `warn` | `error`.
    pub level: String,
    /// Stable outcome key for `kind = "outcome"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub msg: String,
}

impl From<LogEntry> for PluginLogEntryDto {
    fn from(e: LogEntry) -> Self {
        Self {
            ts: e.ts,
            invocation_id: e.invocation_id,
            kind: e.kind,
            level: e.level,
            reason: e.reason,
            msg: e.msg,
        }
    }
}

/// One page of log entries, newest first.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginLogPageDto {
    pub entries: Vec<PluginLogEntryDto>,
    /// Total entries matching the filter (across all pages).
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

impl PluginLogPageDto {
    pub fn from_page(page: LogPage, limit: usize, offset: usize) -> Self {
        Self {
            entries: page
                .entries
                .into_iter()
                .map(PluginLogEntryDto::from)
                .collect(),
            total: page.total,
            limit,
            offset,
        }
    }
}

/// Query string for `GET /api/admin/plugins/{id}/logs`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct PluginLogQueryDto {
    /// Keep only entries at this level (`debug`/`info`/`warn`/`error`).
    pub level: Option<String>,
    /// Case-insensitive substring filter on the message.
    pub search: Option<String>,
    /// Max entries to return (clamped server-side).
    pub limit: Option<usize>,
    /// Newest-first entries to skip.
    pub offset: Option<usize>,
}

/// Per-plugin retention policy (request + response body).
///
/// Both limits are accepted as-is, including `0`, which means "purge all rotated
/// segments on the next sweep" (the active log file is never touched). This is
/// intentional — an operator can deliberately keep nothing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
pub struct PluginRetentionDto {
    /// Delete rotated segments older than this many days. `0` = keep none.
    pub retention_days: u32,
    /// Aggregate byte ceiling on kept segments for the plugin. `0` = keep none.
    pub max_bytes: u64,
}

impl From<RetentionSettings> for PluginRetentionDto {
    fn from(s: RetentionSettings) -> Self {
        Self {
            retention_days: s.retention_days,
            max_bytes: s.max_bytes,
        }
    }
}

impl From<PluginRetentionDto> for RetentionSettings {
    fn from(d: PluginRetentionDto) -> Self {
        Self {
            retention_days: d.retention_days,
            max_bytes: d.max_bytes,
        }
    }
}

/// One event delivery to a plugin, for the admin queue view.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginDeliveryDto {
    pub id: uuid::Uuid,
    pub event: String,
    pub invocation_id: String,
    pub user_id: Option<String>,
    /// `queued` | `running` | `done` | `retrying` | `stuck` | `cancelled`.
    pub state: DeliveryState,
    pub priority: i16,
    pub attempts: i32,
    pub max_attempts: i32,
    /// When a `queued` or `retrying` delivery may next run.
    pub next_attempt_at: chrono::DateTime<chrono::Utc>,
    /// Stable outcome key of the last failed attempt (`trap`, `timeout`, …).
    pub last_reason: Option<String>,
    pub last_error: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<DeliveryInfo> for PluginDeliveryDto {
    fn from(d: DeliveryInfo) -> Self {
        Self {
            id: d.id,
            event: d.event,
            invocation_id: d.invocation_id,
            user_id: d.user_id,
            state: d.state,
            priority: d.priority,
            attempts: d.attempts,
            max_attempts: d.max_attempts,
            next_attempt_at: d.next_attempt_at,
            last_reason: d.last_reason,
            last_error: d.last_error,
            created_at: d.created_at,
            finished_at: d.finished_at,
        }
    }
}

/// Query string for `GET /api/admin/plugins/{id}/rollups`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct PluginRollupQueryDto {
    /// How far back, in minutes (default 360, at most 43 200 = 30 days).
    pub minutes: Option<u32>,
}

/// Query string for the alert lists.
#[derive(Debug, Deserialize, IntoParams)]
pub struct PluginAlertQueryDto {
    /// Include resolved alerts (default false).
    pub include_resolved: Option<bool>,
}

/// Query string for `GET /api/admin/plugins/{id}/deliveries`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct PluginDeliveryQueryDto {
    /// Keep only deliveries in this state.
    pub state: Option<DeliveryState>,
    /// Max deliveries to return, newest first (default 50, at most 500).
    pub limit: Option<usize>,
}
