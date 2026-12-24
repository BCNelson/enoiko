//! WASM plugin runtime ports (ABI v0 — M0 walking skeleton).
//!
//! This module is the *entire* contract surface the rest of the application
//! talks to. Concrete Extism types live in the infrastructure layer behind
//! [`PluginDispatchPort`], keeping the hexagonal boundary intact: nothing in
//! `application/` or `domain/` depends on the WASM runtime.
//!
//! The ABI is intentionally tiny (see the M0 spec):
//! - constant [`OXICLOUD_PLUGIN_ABI`] / namespace [`HOST_NAMESPACE`];
//! - plugin exports `abi_version` plus one handler per event it subscribes to,
//!   named `on_<event>` (see [`event_export_name`]) — e.g. `on_file_uploaded`,
//!   `on_user_login`;
//! - one host import `log` (observe-only — the only authority a plugin has).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// The newest ABI this host speaks. A breaking change bumps this and adds a
/// namespace ([`HOST_NAMESPACE_V1`], …); plugins built against a value outside
/// [`SUPPORTED_ABIS`] are rejected at load, never silently mis-run.
pub const OXICLOUD_PLUGIN_ABI: u32 = 1;

/// Every ABI a plugin may declare. v0 plugins keep working unchanged: a v0
/// handler is a v1 run that makes no host calls.
pub const SUPPORTED_ABIS: &[u32] = &[0, 1];

/// Namespace of the v0 host functions (`log`). The suffix is part of the
/// import path, so each ABI's functions are *different* symbols.
pub const HOST_NAMESPACE: &str = "oxicloud:host:v0";

/// Namespace of the v1 host functions: `log`, and the async host calls
/// (`call`, `call_status`, `call_wait`, `call_cancel`, `wake_on`,
/// `wake_cancel`), each one JSON string in and one out.
pub const HOST_NAMESPACE_V1: &str = "oxicloud:host:v1";

/// File committed (created or content-replaced). Payload is metadata only.
pub const EVENT_FILE_UPLOADED: &str = "file.uploaded";
/// A user authenticated successfully.
pub const EVENT_USER_LOGIN: &str = "user.login";
/// A call the plugin asked to be woken for (`wake_on`) finished. ABI v1.
pub const EVENT_PLUGIN_CALL_COMPLETED: &str = "plugin.call_completed";

/// Every event the host can emit. Manifest validation accepts only these — a
/// `subscribe` entry outside this set rejects the plugin at load. Adding an
/// event is purely additive (no ABI bump): append its name here, build the
/// payload in a bridge, register that bridge in DI.
pub const KNOWN_EVENTS: &[&str] = &[
    EVENT_FILE_UPLOADED,
    EVENT_USER_LOGIN,
    EVENT_PLUGIN_CALL_COMPLETED,
];

/// Every permission a manifest may declare. A manifest naming anything else
/// is rejected (`unknown_permission`), and
/// [`crate::infrastructure::services::plugins::host_calls::ActionRegistry`]
/// refuses to register an action needing a permission not listed here, so
/// this is the one declaration of what exists.
///
/// A permission is not an action: `grants.set` on a file needs
/// [`PERM_GRANTS_WRITE_FILES`], on a calendar [`PERM_GRANTS_WRITE_PIM`]
/// ([`PluginAction::required`]). Where they coincide (`links.disable`) the
/// name is shared.
///
/// The deprovisioning actions are step 6 of
/// docs/plan/plugin-actions-and-permissions.md; `test.*` exist only in
/// `test_utils` builds. Data permissions (`user.profile:read`) arrive with
/// the first lookup that honours one: a grant that changes nothing would
/// mislead the admin who gives it.
pub const KNOWN_PERMISSIONS: &[&str] = &[
    ACTION_LINKS_DISABLE,
    ACTION_LINKS_ENABLE,
    PERM_GRANTS_READ_FILES,
    PERM_GRANTS_READ_PIM,
    PERM_GRANTS_WRITE_FILES,
    PERM_GRANTS_WRITE_PIM,
    PERM_ITEMS_MOVE,
    #[cfg(feature = "test_utils")]
    "test.echo",
    #[cfg(feature = "test_utils")]
    "test.sleep",
    #[cfg(feature = "test_utils")]
    "test.fail",
];

/// The plugin export the host calls for `event`: `on_<event>` with dots replaced
/// by underscores (a WASM export must be a valid identifier). A plugin handles an
/// event by exporting this symbol; the host calls exactly the export matching the
/// dispatched event. `file.uploaded` → `on_file_uploaded`; `user.login` →
/// `on_user_login`.
pub fn event_export_name(event: &str) -> String {
    format!("on_{}", event.replace('.', "_"))
}

/// Outbound port: the application asks the (infrastructure) plugin runtime to
/// dispatch an event to every subscribed plugin. Dispatch is fire-and-forget —
/// the implementation owns all isolation, timeouts, and fault handling, and the
/// caller (a lifecycle hook bridge) never awaits it.
///
/// In production "dispatch" means "enqueue a durable delivery per subscribed
/// plugin" (`plugin.deliveries`); a runner executes them with retries. A
/// producer running inside a database transaction should write its deliveries
/// in that transaction instead (the outbox: see
/// `infrastructure::services::plugins::delivery_queue::enqueue_in_tx`).
pub trait PluginDispatchPort: Send + Sync + 'static {
    /// Dispatch an event to every plugin subscribed to `event.name`.
    fn dispatch(&self, event: PluginEvent);

    /// Cheap predicate so a bridge can skip building the payload entirely when
    /// no plugin subscribes to `event`.
    fn has_subscribers(&self, event: &str) -> bool;
}

/// Inbound port: admin management of installed plugins (list / toggle / install
/// / remove). The concrete implementation (the infrastructure
/// `ExtismPluginManager`) owns the same in-memory plugin set the dispatch port
/// reads, so a toggle or install takes effect on the live dispatch path with no
/// restart. All operations are admin-gated at the HTTP layer.
#[async_trait]
pub trait PluginManagementPort: Send + Sync + 'static {
    /// Every installed plugin, enabled or not, with its load-time metadata.
    fn list(&self) -> Vec<PluginInfo>;

    /// Enable or disable a plugin by id. The change is persisted so it survives
    /// a restart, and is reflected immediately by [`PluginDispatchPort`].
    fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), PluginMgmtError>;

    /// Validate and install a plugin from its `plugin.toml` text and `.wasm`
    /// bytes, writing it to the plugins directory and loading it (enabled). The
    /// id is taken from the manifest. A new plugin starts with every declared
    /// permission undecided, which counts as denied.
    ///
    /// The same id at a different version is an **upgrade**. One that declares
    /// no new permission activates at once; one that does follows the
    /// plugin's [`UpgradeMode`]. The same id at the same version is
    /// [`PluginMgmtError::IdExists`].
    async fn install(
        &self,
        manifest_toml: &str,
        wasm: Vec<u8>,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Install a plugin from a `.zip` bundle containing `plugin.toml` and the
    /// `.wasm` named by its `entrypoint` (both at the archive root or together
    /// under a single top-level folder). Extracts the two and delegates to
    /// [`PluginManagementPort::install`].
    async fn install_bundle(&self, zip: Vec<u8>) -> Result<PluginInfo, PluginMgmtError>;

    /// Unload a plugin, delete its directory and forget its grants.
    async fn remove(&self, id: &str) -> Result<(), PluginMgmtError>;

    /// Grant or deny one declared permission. `Rejected("not_declared")` for a
    /// name the running version does not declare.
    async fn set_permission(
        &self,
        id: &str,
        permission: &str,
        granted: bool,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Activate a held upgrade, granting the listed new permissions and
    /// denying the other new ones. `NothingHeld` when none is waiting.
    async fn approve_upgrade(
        &self,
        id: &str,
        grant: Vec<String>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Discard a held upgrade; the running version stays.
    async fn reject_upgrade(
        &self,
        id: &str,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Set (`Some`) or clear (`None`: back to the author's recommendation or
    /// the instance default) limit overrides. Keys not named are unchanged.
    async fn set_limits(
        &self,
        id: &str,
        overrides: std::collections::BTreeMap<String, Option<u64>>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Set (a value) or clear (`null`: back to the default) settings. Keys
    /// not named are unchanged; every value is checked against the schema.
    async fn set_settings(
        &self,
        id: &str,
        values: serde_json::Map<String, serde_json::Value>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Set or clear (`None`: use the instance default) what an upgrade that
    /// declares a new permission does.
    async fn set_upgrade_mode(
        &self,
        id: &str,
        mode: Option<UpgradeMode>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError>;

    /// Read a filtered, paginated page of a plugin's structured log entries
    /// (newest first). `NotFound` if no such plugin is installed.
    async fn read_logs(&self, id: &str, query: LogQuery) -> Result<LogPage, PluginMgmtError>;

    /// Delete all persisted log files for a plugin (keeps the plugin installed).
    async fn clear_logs(&self, id: &str) -> Result<(), PluginMgmtError>;

    /// The plugin's effective per-plugin retention (its on-disk override, or the
    /// configured defaults when none is set).
    async fn get_retention(&self, id: &str) -> Result<RetentionSettings, PluginMgmtError>;

    /// Persist a per-plugin retention override (age + aggregate size).
    async fn set_retention(
        &self,
        id: &str,
        settings: RetentionSettings,
    ) -> Result<(), PluginMgmtError>;

    /// Subscribe to newly-written log entries across *all* plugins, for live
    /// tailing. Callers filter by `plugin_id`. A lagging receiver loses the
    /// oldest buffered events (`RecvError::Lagged`) but never blocks the writer.
    fn subscribe_logs(&self) -> broadcast::Receiver<PluginLogEvent>;

    /// A plugin's event deliveries, newest first, optionally in one state.
    /// `NotFound` if no such plugin is installed.
    async fn list_deliveries(
        &self,
        id: &str,
        state: Option<DeliveryState>,
        limit: usize,
    ) -> Result<Vec<DeliveryInfo>, PluginMgmtError>;

    /// Queue a `stuck` or `retrying` delivery to run again now, with a fresh
    /// attempt budget. `NotFound` unless the delivery belongs to this plugin
    /// and is in one of those states.
    async fn retry_delivery(
        &self,
        id: &str,
        delivery_id: uuid::Uuid,
    ) -> Result<(), PluginMgmtError>;

    /// Cancel a delivery that has not finished (`queued`, `retrying` or
    /// `stuck`). A running one cannot be cancelled. `NotFound` otherwise.
    async fn cancel_delivery(
        &self,
        id: &str,
        delivery_id: uuid::Uuid,
    ) -> Result<(), PluginMgmtError>;

    /// The plugin's queue now: backlog, fuel bucket, and what holds it back.
    async fn queue_status(&self, id: &str) -> Result<QueueStatus, PluginMgmtError>;

    /// The plugin's per-minute rollups over the last `minutes`, oldest first.
    async fn queue_rollups(
        &self,
        id: &str,
        minutes: u32,
    ) -> Result<Vec<QueueRollup>, PluginMgmtError>;

    /// Alerts, newest first: one plugin's, or every plugin's with `None`.
    /// Unresolved only unless `include_resolved`.
    async fn alerts(
        &self,
        id: Option<&str>,
        include_resolved: bool,
    ) -> Result<Vec<PluginAlert>, PluginMgmtError>;
}

/// What one plugin's queue looks like now, for the admin UI.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct QueueStatus {
    pub depth: i64,
    pub bytes: i64,
    pub running: i64,
    pub stuck: i64,
    /// Seconds the oldest ready delivery has waited.
    pub oldest_ready_wait_s: f64,
    pub fuel_level: u64,
    pub run_fuel: u64,
    pub fuel_capacity: u64,
    pub fuel_refill_per_s: u64,
    pub fuel_refill_max_per_s: u64,
    /// What the head is waiting for, if it is held back.
    pub blocked: Option<String>,
}

/// One minute of one plugin's queue.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct QueueRollup {
    pub minute: chrono::DateTime<chrono::Utc>,
    pub max_depth: i32,
    pub max_bytes: i64,
    pub wait_p50_ms: Option<i64>,
    pub wait_p95_ms: Option<i64>,
    pub fuel_blocked_ms: i64,
    pub concurrency_blocked_ms: i64,
    pub runs: i64,
    pub fuel_used: i64,
    pub enqueued: i64,
}

/// An alert, open or past.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PluginAlert {
    pub id: uuid::Uuid,
    pub plugin_id: String,
    /// `fuel_starved` or `delivery_stuck`.
    pub kind: String,
    /// `open`, `capped` or `resolved`.
    pub state: String,
    pub delivery_id: Option<uuid::Uuid>,
    /// For `fuel_starved`: `ideal_refill_per_s`, `ceiling_refill_per_s`,
    /// `suggested_refill_per_s`, `coverage_pct`, `current_refill_per_s`,
    /// `fuel_blocked_ratio`, `ceiling_setting`.
    #[schema(value_type = Object)]
    pub detail: serde_json::Value,
    pub opened_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub resolved_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Where one event delivery to one plugin is.
/// `queued → running → done | retrying → … | stuck`, and `cancelled` from any
/// unfinished state. See the `plugin.deliveries` migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Running,
    Done,
    Retrying,
    Stuck,
    Cancelled,
}

impl DeliveryState {
    pub const ALL: [DeliveryState; 6] = [
        DeliveryState::Queued,
        DeliveryState::Running,
        DeliveryState::Done,
        DeliveryState::Retrying,
        DeliveryState::Stuck,
        DeliveryState::Cancelled,
    ];

    /// The value stored in `plugin.deliveries.state`.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryState::Queued => "queued",
            DeliveryState::Running => "running",
            DeliveryState::Done => "done",
            DeliveryState::Retrying => "retrying",
            DeliveryState::Stuck => "stuck",
            DeliveryState::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|st| st.as_str() == s)
    }
}

/// One delivery, as the admin view shows it.
#[derive(Debug, Clone)]
pub struct DeliveryInfo {
    pub id: uuid::Uuid,
    pub event: String,
    pub invocation_id: String,
    pub user_id: Option<String>,
    pub state: DeliveryState,
    pub priority: i16,
    pub attempts: i32,
    pub max_attempts: i32,
    pub next_attempt_at: chrono::DateTime<chrono::Utc>,
    /// Stable outcome key of the last failed attempt (`trap`, `timeout`, …).
    pub last_reason: Option<String>,
    pub last_error: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A single structured log entry — both the on-disk JSONL row and the unit the
/// admin viewer / live stream surfaces.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    /// RFC 3339 timestamp the entry was recorded at.
    pub ts: String,
    /// The dispatch invocation this entry belongs to (correlates lines with the
    /// outcome row of the same invocation).
    pub invocation_id: String,
    /// `"plugin"` for a line the plugin emitted via `log`, `"outcome"` for the
    /// host's record of how the invocation ended.
    pub kind: String,
    /// `debug` | `info` | `warn` | `error`.
    pub level: String,
    /// Stable outcome key (`InvokeOutcome::reason()`) for `kind = "outcome"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Human-readable message.
    pub msg: String,
}

/// Filter + pagination for [`PluginManagementPort::read_logs`].
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    /// Keep only entries at this level (exact match) when set.
    pub level: Option<String>,
    /// Keep only entries whose message contains this substring (case-insensitive).
    pub search: Option<String>,
    /// Number of newest-first entries to skip.
    pub offset: usize,
    /// Maximum number of entries to return.
    pub limit: usize,
}

/// One page of log entries plus the total number matching the filter.
#[derive(Debug, Clone)]
pub struct LogPage {
    /// Entries for this page, newest first.
    pub entries: Vec<LogEntry>,
    /// Total entries matching the filter (across all pages).
    pub total: usize,
}

/// Per-plugin log retention policy. Persisted next to the plugin's logs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RetentionSettings {
    /// Delete rotated segments older than this many days.
    pub retention_days: u32,
    /// Aggregate byte ceiling on kept segments for the plugin (oldest deleted
    /// first past this).
    pub max_bytes: u64,
}

/// A newly-written entry published on the live-tail broadcast channel.
#[derive(Debug, Clone)]
pub struct PluginLogEvent {
    /// The plugin the entry belongs to (subscribers filter on this).
    pub plugin_id: String,
    /// The entry itself.
    pub entry: LogEntry,
}

/// A single installed plugin's load-time metadata, as surfaced to the admin UI.
#[derive(Debug, Clone)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub abi: u32,
    pub subscriptions: Vec<String>,
    /// The admin's switch.
    pub enabled: bool,
    /// Whether events reach it: `enabled` and no required permission missing.
    pub active: bool,
    /// What the running version declares, with the admin's decision on each.
    pub permissions: Vec<PermissionInfo>,
    /// Required permissions not granted. Non-empty keeps the plugin inactive.
    pub missing_required: Vec<String>,
    /// An upgrade stored but not activated, waiting for approval.
    pub held_upgrade: Option<HeldUpgradeInfo>,
    /// The per-plugin override, if any.
    pub upgrade_mode_override: Option<UpgradeMode>,
    /// The mode in force: the override, else the instance default.
    pub upgrade_mode: UpgradeMode,
    /// Every limit with its sources and ceiling.
    pub limits: Vec<LimitInfo>,
    /// The manifest's settings with their current values.
    pub settings: Vec<SettingInfo>,
}

/// One limit: where its value comes from, and whether the ceiling cut it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitInfo {
    pub key: String,
    pub default: u64,
    /// The author's, from the manifest's `[limits]`.
    pub recommended: Option<u64>,
    /// The admin's.
    pub override_value: Option<u64>,
    pub ceiling: u64,
    /// What runs use.
    pub effective: u64,
    /// The value asked for was above the ceiling.
    pub capped: bool,
    /// The setting that raises the ceiling.
    pub ceiling_setting: String,
    /// An override below the author's (since raised) recommendation.
    pub below_recommendation: bool,
}

/// One `[settings]` field and its current value.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingInfo {
    pub key: String,
    /// `string` | `integer` | `boolean` | `choice` | `user` | `group`.
    pub kind: String,
    pub label: String,
    /// `choice` only.
    pub options: Vec<String>,
    pub default: Option<serde_json::Value>,
    /// What the plugin reads: the stored value, else the default, else null.
    pub value: serde_json::Value,
    /// The admin has set it.
    pub is_set: bool,
    /// A stored value the current schema no longer accepts (an upgrade
    /// changed the field); the default is used instead.
    pub stored_invalid: bool,
}

/// One declared permission and the admin's decision on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionInfo {
    pub name: String,
    /// The author's explanation, shown at consent.
    pub reason: String,
    pub required: bool,
    pub grant: GrantState,
    /// One of [`BROAD_PERMISSIONS`]: the admin page warns beside it.
    pub broad: bool,
}

/// No decision counts as denied: nothing is granted that an admin has not
/// granted (docs/plan/plugin-actions-and-permissions.md § Permissions).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GrantState {
    Granted,
    Denied,
    Undecided,
}

impl GrantState {
    pub fn is_granted(self) -> bool {
        self == GrantState::Granted
    }
}

/// A version stored but not running, because it declares permissions the
/// running version does not.
#[derive(Debug, Clone)]
pub struct HeldUpgradeInfo {
    pub version: String,
    /// Only the permissions the running version does not declare.
    pub new_permissions: Vec<PermissionInfo>,
}

/// What an upgrade declaring a NEW permission does.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeMode {
    /// Store it, keep running the current version, wait for an admin.
    #[default]
    Hold,
    /// Activate it with the new permissions denied.
    ApplyDenied,
}

impl UpgradeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            UpgradeMode::Hold => "hold",
            UpgradeMode::ApplyDenied => "apply_denied",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hold" => Some(UpgradeMode::Hold),
            "apply_denied" => Some(UpgradeMode::ApplyDenied),
            _ => None,
        }
    }
}

/// Why a management operation failed. `reason()` yields the stable, machine
/// readable key used in audit logs and surfaced to the UI.
#[derive(Debug)]
pub enum PluginMgmtError {
    /// No plugin with that id is installed.
    NotFound,
    /// An install was attempted for an id that already exists.
    IdExists,
    /// The bundle failed manifest or runtime validation. Carries the stable
    /// reason key from `ManifestError::reason()` / `InvokeOutcome::reason()`,
    /// plus a few install-only keys (`bad_id`, `bad_entrypoint`, `bad_zip`,
    /// `no_manifest_in_zip`, `entrypoint_not_in_zip`, `too_large`).
    Rejected(&'static str),
    /// A filesystem error while writing or removing the plugin.
    Io(String),
    /// Approve or reject with no upgrade waiting.
    NothingHeld,
    /// A limit or setting value the schema refuses; the message says why.
    Invalid(String),
}

impl PluginMgmtError {
    /// Stable key for `tracing` audit lines; never reworded across releases.
    pub fn reason(&self) -> &'static str {
        match self {
            PluginMgmtError::NotFound => "not_found",
            PluginMgmtError::IdExists => "id_exists",
            PluginMgmtError::Rejected(r) => r,
            PluginMgmtError::Io(_) => "io_error",
            PluginMgmtError::NothingHeld => "nothing_held",
            PluginMgmtError::Invalid(_) => "invalid_value",
        }
    }
}

/// A single event to fan out to plugins. The `payload` JSON shape is specific to
/// each `name` and is built by that event's bridge — the runtime is event-blind
/// and never inspects it. Payloads carry metadata only, never file contents.
#[derive(Debug, Clone)]
pub struct PluginEvent {
    /// One of [`KNOWN_EVENTS`].
    pub name: &'static str,
    /// Opaque id of the user the event concerns, when known.
    pub user_id: Option<String>,
    /// Unique id minted per dispatch, correlating host logs with plugin output.
    pub invocation_id: String,
    /// Event-specific payload handed to the plugin as `PluginInput.payload`.
    pub payload: serde_json::Value,
}

// ---- Wire DTOs (ABI v0 JSON shapes, §3.4 of the spec) ----------------------

/// Serialized host → plugin and handed to `handle` as a UTF-8 JSON string.
#[derive(Debug, Clone, Serialize)]
pub struct PluginInput {
    pub abi: u32,
    pub event: String,
    pub context: PluginContext,
    pub payload: serde_json::Value,
}

/// Invocation context. `user_id` is the owner of the event; because each
/// invocation is a fresh instance, a plugin never sees two users at once.
#[derive(Debug, Clone, Serialize)]
pub struct PluginContext {
    pub plugin_id: String,
    pub user_id: Option<String>,
    pub invocation_id: String,
}

/// Returned from `handle`. M0 has no `actions` array — the plugin cannot ask the
/// host to do anything (observe-only). Unknown fields are ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct PluginOutput {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

// ---- Actions: what a plugin's `call` runs ----------------------------------

/// Pause a user's public links: reversible with [`ACTION_LINKS_ENABLE`].
pub const ACTION_LINKS_DISABLE: &str = "links.disable";
/// Restore the public links [`ACTION_LINKS_DISABLE`] paused.
pub const ACTION_LINKS_ENABLE: &str = "links.enable";
/// List role grants: those a subject holds, those someone gave, or those on
/// one resource.
pub const ACTION_GRANTS_LIST: &str = "grants.list";
/// Give a user or group a role on a resource, or change it.
pub const ACTION_GRANTS_SET: &str = "grants.set";
/// Revoke one grant, or every grant a filter matches.
pub const ACTION_GRANTS_REVOKE: &str = "grants.revoke";
/// Move files and folders into a folder, across drives too.
pub const ACTION_ITEMS_MOVE: &str = "items.move";

/// Read grants on files, folders and drives.
pub const PERM_GRANTS_READ_FILES: &str = "grants.read:files";
/// Read grants on calendars, address books and playlists.
pub const PERM_GRANTS_READ_PIM: &str = "grants.read:pim";
/// Change grants on files, folders and drives: close to admin power, since
/// it can give anyone access to anything stored there.
pub const PERM_GRANTS_WRITE_FILES: &str = "grants.write:files";
/// Change grants on calendars, address books and playlists.
pub const PERM_GRANTS_WRITE_PIM: &str = "grants.write:pim";
/// Move files and folders between drives.
pub const PERM_ITEMS_MOVE: &str = "items.move";

/// Permissions the admin page flags as broad: each reaches data no single
/// user's consent covers. Shown beside the author's reason at consent.
pub const BROAD_PERMISSIONS: &[&str] = &[
    PERM_GRANTS_WRITE_FILES,
    PERM_GRANTS_WRITE_PIM,
    PERM_ITEMS_MOVE,
];

/// Who is acting, for an action's audit lines and its authorization: the
/// calling plugin, never a user.
#[derive(Debug, Clone)]
pub struct ActionContext {
    pub plugin_id: String,
    pub call_id: uuid::Uuid,
}

impl ActionContext {
    /// The id this plugin is recorded under wherever an actor is
    /// (`role_grants.granted_by`, an audit line's `by`, the author columns):
    /// stable per plugin id, never a user's. Its row is in `auth.principals`,
    /// never in `auth.users` (`principal_ports.rs`). See [`plugin_actor_id`].
    pub fn actor_id(&self) -> uuid::Uuid {
        plugin_actor_id(&self.plugin_id)
    }
}

/// A plugin's stable actor id: a version-8 UUID from the BLAKE3 hash of
/// `plugin:<id>`. Deterministic, so the grants a plugin made can be found
/// again after a restart; namespaced, so it cannot equal a user's (v4/v7)
/// id.
pub fn plugin_actor_id(plugin_id: &str) -> uuid::Uuid {
    let hash = blake3::hash(format!("plugin:{plugin_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Whether the admin has granted `permission` to `plugin_id` right now.
/// Actions ask at EXECUTION, after the host asked at submission: a call
/// runs after the run that made it, and a revocation in between must win.
#[async_trait]
pub trait PluginGrantPort: Send + Sync + 'static {
    async fn is_granted(&self, plugin_id: &str, permission: &str) -> Result<bool, String>;
}

/// Why an accepted action failed. `code` is stable and machine-readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionFailure {
    pub code: String,
    pub message: String,
}

impl ActionFailure {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// One action a plugin may `call`. Adding one is additive: implement this,
/// register it in DI. Each real action is one `_with_perms` service method
/// (docs/plan/plugin-actions-and-permissions.md § Events and actions).
#[async_trait]
pub trait PluginAction: Send + Sync + 'static {
    /// The name a plugin calls it by, e.g. `links.disable`.
    fn name(&self) -> &'static str;

    /// A mutating action requires an idempotency key, so a retried run cannot
    /// act twice.
    fn mutating(&self) -> bool;

    /// Check the argument shape. Runs when the call is submitted, so a bad
    /// request is refused to the plugin at once (`invalid_args`).
    fn validate(&self, args: &serde_json::Value) -> Result<(), String>;

    /// Every permission this action can need. Each must be in
    /// [`KNOWN_PERMISSIONS`], or the action could never be granted.
    fn permissions(&self) -> Vec<&'static str> {
        vec![self.name()]
    }

    /// What THIS call needs, from its (validated) arguments: all of them
    /// must be declared and granted. A call touching files and calendars
    /// needs both write permissions.
    fn required(&self, _args: &serde_json::Value) -> Vec<&'static str> {
        self.permissions()
    }

    /// Do it. Runs on the host's async runtime, outside the plugin's run.
    async fn execute(
        &self,
        ctx: &ActionContext,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ActionFailure>;
}
