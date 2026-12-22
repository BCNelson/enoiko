//! `plugin.toml` parsing + load-time validation (ABI v0).
//!
//! The manifest is the host's source of truth for *what to load and when to
//! call it*. Validation fails closed: unknown sections/keys, a mismatched ABI,
//! an unknown subscribed event, or any non-empty `[permissions]` (M0 grants
//! none) all reject the plugin. A rejected plugin is skipped, never fatal.

use std::collections::BTreeMap;

use crate::application::ports::plugin_ports::{
    EVENT_PLUGIN_CALL_COMPLETED, KNOWN_EVENTS, OXICLOUD_PLUGIN_ABI, SUPPORTED_ABIS,
};

/// Parsed `plugin.toml`. `#[serde(deny_unknown_fields)]` on every struct turns
/// stray keys into load errors rather than silently ignored config.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginSection,
    pub events: EventsSection,
    /// M0: must be empty. Any key here rejects the plugin (no grantable
    /// permissions exist yet). Kept as a free map so future keys are *detected*,
    /// not parsed.
    #[serde(default)]
    pub permissions: BTreeMap<String, toml::Value>,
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
        }
    }
}

/// Parse and validate a `plugin.toml` body. Does not touch the `.wasm`; the
/// caller probes `abi_version` separately after a successful parse.
pub fn parse_and_validate(toml_str: &str) -> Result<PluginManifest, ManifestError> {
    let manifest: PluginManifest =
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

    if let Some((key, _)) = manifest.permissions.iter().next() {
        return Err(ManifestError::PermissionsNotEmpty(key.clone()));
    }

    Ok(manifest)
}
