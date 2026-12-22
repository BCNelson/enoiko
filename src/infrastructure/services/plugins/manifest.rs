//! `plugin.toml` parsing + load-time validation.
//!
//! The manifest is the host's source of truth for *what to load, when to call
//! it, and what it may do*. Validation fails closed: unknown sections/keys, a
//! mismatched ABI, an unknown subscribed event, or a permission that is not in
//! [`KNOWN_PERMISSIONS`] or has no reason all reject the plugin. A rejected
//! plugin is skipped, never fatal.
//!
//! Declaring a permission grants nothing: the admin decides each one
//! (docs/plan/plugin-actions-and-permissions.md § Permissions).

use std::collections::BTreeMap;

use super::limits::{LimitKey, LimitValues};
use super::settings::{self, SettingsSchema};
use crate::application::ports::plugin_ports::{
    EVENT_PLUGIN_CALL_COMPLETED, KNOWN_EVENTS, KNOWN_PERMISSIONS, OXICLOUD_PLUGIN_ABI,
    SUPPORTED_ABIS,
};

/// Parsed `plugin.toml`. `#[serde(deny_unknown_fields)]` on every struct turns
/// stray keys into load errors rather than silently ignored config.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginSection,
    pub events: EventsSection,
    /// The `[permissions]` table as written. Kept raw until the ABI is
    /// checked, so a v0 manifest with any entry is refused as
    /// `permissions_not_empty` rather than as a parse error, whatever the
    /// entry looks like.
    #[serde(default, rename = "permissions")]
    permissions_raw: BTreeMap<String, toml::Value>,
    /// What the plugin may use, each with the author's reason. Filled by
    /// [`parse_and_validate`]; ABI v0 always has none.
    #[serde(skip)]
    pub permissions: BTreeMap<String, PermissionDecl>,
    /// The author's recommended limits (ABI ≥ 1). Raw until validated.
    #[serde(default, rename = "limits")]
    limits_raw: BTreeMap<String, toml::Value>,
    /// Filled by [`parse_and_validate`].
    #[serde(skip)]
    pub limits: LimitValues,
    /// The settings schema (ABI ≥ 1). Raw until validated.
    #[serde(default, rename = "settings")]
    settings_raw: BTreeMap<String, toml::Value>,
    /// Filled by [`parse_and_validate`].
    #[serde(skip)]
    pub settings: SettingsSchema,
}

/// One `[permissions]` entry: `"name" = { reason = "…", required = true }`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionDecl {
    /// Shown to the admin at consent. Must not be blank.
    pub reason: String,
    /// Without it the plugin stays inactive.
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSection {
    /// Reverse-DNS, unique per instance.
    pub id: String,
    pub name: String,
    /// The plugin's own semver.
    pub version: String,
    /// One of [`SUPPORTED_ABIS`].
    pub abi: u32,
    /// Path to the `.wasm`, relative to the manifest.
    pub entrypoint: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsSection {
    /// Events this plugin wants. Each must be one of `KNOWN_EVENTS`; an
    /// unknown name rejects the plugin. An entry is a name, delivered at
    /// [`DEFAULT_PRIORITY`], or `{ event = "…", priority = 0..=100 }`, so an
    /// author can rank core events against their own wake-ups.
    pub subscribe: Vec<Subscription>,
}

/// Priority of a subscription that names none, and of v0 deliveries.
pub const DEFAULT_PRIORITY: i16 = 50;

/// One `events.subscribe` entry.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum Subscription {
    Name(String),
    Ranked(RankedSubscription),
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedSubscription {
    pub event: String,
    pub priority: i16,
}

impl Subscription {
    pub fn event(&self) -> &str {
        match self {
            Subscription::Name(e) => e,
            Subscription::Ranked(r) => &r.event,
        }
    }

    pub fn priority(&self) -> i16 {
        match self {
            Subscription::Name(_) => DEFAULT_PRIORITY,
            Subscription::Ranked(r) => r.priority,
        }
    }
}

impl EventsSection {
    /// Each subscribed event with its priority.
    pub fn priorities(&self) -> std::collections::HashMap<String, i16> {
        self.subscribe
            .iter()
            .map(|s| (s.event().to_string(), s.priority()))
            .collect()
    }
}

/// Why a manifest was rejected. `reason()` yields the stable, machine-readable
/// key used in audit logs.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("failed to parse plugin.toml: {0}")]
    Parse(String),
    #[error("plugin declares ABI {got}, host speaks {want}")]
    AbiMismatch { got: u32, want: u32 },
    #[error("events.subscribe must not be empty")]
    NoEvents,
    #[error("unknown event '{0}' in events.subscribe")]
    UnknownEvent(String),
    #[error("permissions must be empty in ABI v0 (found key '{0}')")]
    PermissionsNotEmpty(String),
    #[error("event '{0}' needs ABI v1 or later")]
    EventNeedsNewerAbi(String),
    #[error("event '{0}': priority must be 0 to 100")]
    BadPriority(String),
    #[error("event '{0}' is subscribed twice")]
    DuplicateEvent(String),
    #[error("unknown permission '{0}'")]
    UnknownPermission(String),
    #[error("permission '{0}' needs a reason")]
    PermissionNeedsReason(String),
    #[error("permission '{0}' must be {{ reason = \"…\", required = true|false }}")]
    BadPermission(String),
    #[error("[{0}] needs ABI v1 or later")]
    SectionNeedsNewerAbi(&'static str),
    #[error("unknown limit '{0}'")]
    UnknownLimit(String),
    #[error("limit '{0}' must be a whole number of at least 1")]
    BadLimit(String),
    #[error("setting '{0}': {1}")]
    BadSetting(String, String),
}

impl ManifestError {
    /// Stable key for `tracing` audit lines; never reworded across releases.
    pub fn reason(&self) -> &'static str {
        match self {
            ManifestError::Parse(_) => "parse_error",
            ManifestError::AbiMismatch { .. } => "abi_mismatch",
            ManifestError::NoEvents => "no_events",
            ManifestError::UnknownEvent(_) => "unknown_event",
            ManifestError::PermissionsNotEmpty(_) => "permissions_not_empty",
            ManifestError::EventNeedsNewerAbi(_) => "event_needs_newer_abi",
            ManifestError::BadPriority(_) => "bad_priority",
            ManifestError::DuplicateEvent(_) => "duplicate_event",
            ManifestError::UnknownPermission(_) => "unknown_permission",
            ManifestError::PermissionNeedsReason(_) => "permission_needs_reason",
            ManifestError::BadPermission(_) => "bad_permission",
            ManifestError::SectionNeedsNewerAbi(_) => "section_needs_newer_abi",
            ManifestError::UnknownLimit(_) => "unknown_limit",
            ManifestError::BadLimit(_) => "bad_limit",
            ManifestError::BadSetting(..) => "bad_setting",
        }
    }
}

/// Parse and validate a `plugin.toml` body. Does not touch the `.wasm`; the
/// caller probes `abi_version` separately after a successful parse.
pub fn parse_and_validate(toml_str: &str) -> Result<PluginManifest, ManifestError> {
    let mut manifest: PluginManifest =
        toml::from_str(toml_str).map_err(|e| ManifestError::Parse(e.to_string()))?;

    if !SUPPORTED_ABIS.contains(&manifest.plugin.abi) {
        return Err(ManifestError::AbiMismatch {
            got: manifest.plugin.abi,
            want: OXICLOUD_PLUGIN_ABI,
        });
    }

    if manifest.events.subscribe.is_empty() {
        return Err(ManifestError::NoEvents);
    }
    let mut seen = std::collections::HashSet::new();
    for sub in &manifest.events.subscribe {
        let event = sub.event().to_string();
        if !KNOWN_EVENTS.contains(&event.as_str()) {
            return Err(ManifestError::UnknownEvent(event));
        }
        // A v0 plugin cannot make the calls this event reports on.
        if event == EVENT_PLUGIN_CALL_COMPLETED && manifest.plugin.abi < 1 {
            return Err(ManifestError::EventNeedsNewerAbi(event));
        }
        // Ranked entries are v1: a v0 host would not have parsed them.
        if matches!(sub, Subscription::Ranked(_)) && manifest.plugin.abi < 1 {
            return Err(ManifestError::EventNeedsNewerAbi(event));
        }
        if !(0..=100).contains(&sub.priority()) {
            return Err(ManifestError::BadPriority(event));
        }
        if !seen.insert(event.clone()) {
            return Err(ManifestError::DuplicateEvent(event));
        }
    }

    // v0 predates permissions: a v0 host would have rejected any.
    if manifest.plugin.abi < 1
        && let Some((key, _)) = manifest.permissions_raw.iter().next()
    {
        return Err(ManifestError::PermissionsNotEmpty(key.clone()));
    }
    for (name, raw) in std::mem::take(&mut manifest.permissions_raw) {
        let decl: PermissionDecl = raw
            .try_into()
            .map_err(|_| ManifestError::BadPermission(name.clone()))?;
        manifest.permissions.insert(name, decl);
    }
    if manifest.plugin.abi < 1 {
        if !manifest.limits_raw.is_empty() {
            return Err(ManifestError::SectionNeedsNewerAbi("limits"));
        }
        if !manifest.settings_raw.is_empty() {
            return Err(ManifestError::SectionNeedsNewerAbi("settings"));
        }
    }
    for (key, raw) in std::mem::take(&mut manifest.limits_raw) {
        if LimitKey::parse(&key).is_none() {
            return Err(ManifestError::UnknownLimit(key));
        }
        match raw.as_integer() {
            Some(v) if v >= 1 => {
                manifest.limits.insert(key, v as u64);
            }
            _ => return Err(ManifestError::BadLimit(key)),
        }
    }
    manifest.settings = settings::parse_schema(std::mem::take(&mut manifest.settings_raw))
        .map_err(|(k, why)| ManifestError::BadSetting(k, why))?;
    for (name, decl) in &manifest.permissions {
        if !KNOWN_PERMISSIONS.contains(&name.as_str()) {
            return Err(ManifestError::UnknownPermission(name.clone()));
        }
        if decl.reason.trim().is_empty() {
            return Err(ManifestError::PermissionNeedsReason(name.clone()));
        }
    }

    Ok(manifest)
}
